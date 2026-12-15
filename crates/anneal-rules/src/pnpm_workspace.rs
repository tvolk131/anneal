//! The `pnpm_workspace` rule keeps pnpm as the opaque package manager and script runner.
//!
//! SHA-512-pinned tarballs feed an offline pnpm fetch. Only the resulting package store
//! tree enters the shared extraction cache. Each install gets its own writable copy.
//! The install snapshots only root and member node_modules for that checkout and target.
//! Application edits rerun scripts without reinstalling. See `docs/pnpm-sharing.md`.
//!
//! The user declares scripts with kind `test` (first-class test capture) or `build`
//! (file/tree outputs). Scripts consume the install snapshot and are non-cacheable
//! unless explicitly marked deterministic. Named build groups support demand pruning.

use std::path::{Path, PathBuf};

use anneal_action::{Action, ActionBuilder, ArtifactKind, CachePolicy, Toolchain};
use anneal_core::{Digest, Sha512Digest};

use crate::attrs::AttrValue;
use crate::context::RuleContext;
use crate::providers::{
    resolve_routed_deps, route_data_inputs, Artifact, ArtifactSource, FileSet, ProviderSet,
};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};
use crate::state::{PersistentStateDecl, StateActionExt, StateKind};
use crate::toolchain::{resolve_base_runtime, resolve_toolchain};

/// `scripts` is an optional table; the rule validates its structure. `data` routes other
/// targets' file outputs into the workspace — plain-path (§4 of `docs/pnpm-workspace.md`):
/// `{ "//pkg:t": "dest/path" }` materializes the dep's file at `dest/path`, a direct input
/// to the consuming scripts, which read it by relative path.
const SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("scripts", AttrType::Dict),
    AttrSchema::optional("data", AttrType::LabelOrMap),
];

/// The seed is a read-only input. pnpm only ever opens a private working store.
const SEED_DIR: &str = ".anneal-pnpm-seed";
const STORE_DIR: &str = ".pnpm-store";

/// Directories never treated as build inputs.
const IGNORED_DIRS: &[&str] = &["node_modules", STORE_DIR, SEED_DIR, ".git", ".anneal"];

pub struct PnpmWorkspace;

impl Rule for PnpmWorkspace {
    fn kind(&self) -> &'static str {
        "pnpm_workspace"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let toolchain = resolve_toolchain(ctx, "node", &["pnpm", "node"])?;
        let runtime = resolve_base_runtime(ctx)?;

        // --- install inputs: manifests + lockfile only (not the source tree) ---
        if !ctx.package_file_exists(Path::new("package.json")) {
            return Err(RuleError::Message(
                "pnpm_workspace: no package.json found in the package".to_owned(),
            ));
        }
        let lockfile = ctx
            .source_artifact(Path::new("pnpm-lock.yaml"))
            .map_err(|_| {
                RuleError::Message(
                    "pnpm_workspace: pnpm-lock.yaml not found; run `pnpm install` first \
                 (we install with --frozen-lockfile)"
                        .to_owned(),
                )
            })?;
        let package_json = ctx.source_artifact(Path::new("package.json"))?;
        let mut install_manifests = vec![package_json];
        let mut state_paths = vec![PathBuf::from("node_modules")];
        if ctx.package_file_exists(Path::new("pnpm-workspace.yaml")) {
            install_manifests.push(ctx.source_artifact(Path::new("pnpm-workspace.yaml"))?);
            let member_manifests =
                ctx.source_tree_filtered(Path::new("."), IGNORED_DIRS, |rel| {
                    rel != Path::new("package.json")
                        && rel.file_name() == Some(std::ffi::OsStr::new("package.json"))
                })?;
            for manifest in member_manifests {
                if let Some(member_dir) = manifest.path.parent() {
                    if !member_dir.as_os_str().is_empty() {
                        let nm = member_dir.join("node_modules");
                        if !state_paths.contains(&nm) {
                            state_paths.push(nm);
                        }
                    }
                }
                install_manifests.push(manifest);
            }
        }

        let lockfile_text = ctx.read_package_file(Path::new("pnpm-lock.yaml"))?;
        let npm_deps = parse_pnpm_lock_packages(&lockfile_text)?;

        let label = ctx.label().clone();
        // Never restore the install's working store into a script sandbox.
        let modules_state = ctx.declare_state(PersistentStateDecl {
            namespace: "pnpm-node-modules",
            shard: modules_state_shard(
                &toolchain,
                &runtime,
                source_digest(&lockfile),
                &install_manifests,
                ctx,
            )?,
            kind: StateKind::PhaseSeparated,
            paths: state_paths,
        })?;

        let mut actions = Vec::new();

        // --- fixed-output fetch actions for external npm tarballs (SHA-512 SRI pinned) ---
        // Scoped by `label` so two `pnpm_workspace` targets sharing a package never collide
        // on action name in the scheduler.
        for dep in &npm_deps {
            let package_key = Digest::of(dep.pkg_id.as_bytes()).to_hex();
            let fetch = Action::builder(fetch_action_name(&label, dep), Vec::<String>::new())
                .output("tgz", format!(".anneal/fetch/npm-{package_key}.tgz"))
                .platform_independent()
                .fetch_sha512(dep.url.clone(), dep.integrity)
                .try_build()?;
            actions.push(fetch);
        }

        let mut install = with_env(
            Action::builder(
                format!("pnpm_workspace install {label}"),
                install_command(!npm_deps.is_empty()),
            ),
            &toolchain,
            &runtime,
        );
        if !npm_deps.is_empty() {
            // The scheduler resolves fetch references to blob digests before keying
            // this extraction, so labels can differ. Workspace config can affect
            // platform/optional dependency selection during fetch.
            let seed_id = format!("pnpm_workspace store-seed {label}");
            let mut seed = with_env(
                Action::builder(seed_id.clone(), seed_command(&npm_deps)),
                &toolchain,
                &runtime,
            );
            for (idx, dep) in npm_deps.iter().enumerate() {
                seed = seed.dependency_input(
                    format!("npm:{idx}"),
                    format!(".anneal-npm/{idx}.tgz"),
                    fetch_action_name(&label, dep),
                    "tgz",
                );
            }
            if let Some(workspace) = install_manifests
                .iter()
                .find(|a| a.path == Path::new("pnpm-workspace.yaml"))
            {
                seed = add_source(seed, workspace);
            }
            actions.push(
                add_writable_source(seed, &lockfile)
                    .configured(ctx.config().clone(), Vec::new())
                    .output_tree("store", STORE_DIR)
                    .local_extraction()
                    .try_build()?,
            );
            install = install.dependency_tree_input("store", SEED_DIR, seed_id, "store");
        }
        for manifest in &install_manifests {
            install = add_source(install, manifest);
        }
        // pnpm may atomically refresh the lockfile. Only fetch rewrites tarball URLs.
        let install = add_writable_source(install, &lockfile)
            .configured(ctx.config().clone(), Vec::new())
            .produce_state(&modules_state)?
            .try_build()?;
        actions.push(install);

        // --- per-script actions: read node_modules; NonCacheable unless deterministic=True ---
        let mut provided: Vec<Artifact> = Vec::new();
        let mut groups: std::collections::BTreeMap<String, FileSet> =
            std::collections::BTreeMap::new();
        if let Some(scripts) = ctx.attrs().dict_opt("scripts")? {
            // Scripts need the actual source to run; install does not.
            let sources = ctx.source_tree(Path::new("."), IGNORED_DIRS)?;
            // Plain-path `data` routing: each routed file/tree is a direct input to the
            // consuming scripts at its natural or per-edge destination path.
            let routed = resolve_routed_deps(ctx, "data", "pnpm_workspace")?;

            for (name, spec) in scripts {
                let spec = spec.as_dict().ok_or_else(|| {
                    RuleError::Message(format!("pnpm_workspace: scripts[{name:?}] must be a table"))
                })?;
                let kind = spec.get("kind").and_then(AttrValue::as_str).ok_or_else(|| {
                    RuleError::Message(format!(
                        "pnpm_workspace: scripts[{name:?}] requires a string `kind` (\"test\" or \"build\")"
                    ))
                })?;
                let deterministic = match spec.get("deterministic") {
                    None => false,
                    Some(AttrValue::Bool(b)) => *b,
                    Some(_) => {
                        return Err(RuleError::Message(format!(
                            "pnpm_workspace: scripts[{name:?}].deterministic must be a bool"
                        )))
                    }
                };
                let policy = if deterministic {
                    CachePolicy::Deterministic
                } else {
                    CachePolicy::NonCacheable
                };

                match kind {
                    "test" => {
                        let action = route_data_inputs(
                            with_sources(
                                with_env(
                                    Action::builder(
                                        format!("pnpm_workspace test {label} {name}"),
                                        vec![
                                            "sh".to_owned(),
                                            "-c".to_owned(),
                                            format!("exec node \"$(command -v pnpm)\" run {name}"),
                                        ],
                                    ),
                                    &toolchain,
                                    &runtime,
                                ),
                                &sources,
                            ),
                            &routed,
                        )
                        .test_action()
                        .configured(ctx.config().clone(), Vec::new())
                        .read_state(&modules_state)?
                        .cache_policy(policy)
                        .try_build()?;
                        actions.push(action);
                    }
                    "build" => {
                        let outs: Vec<String> = match spec.get("outputs") {
                            None => Vec::new(),
                            Some(v) => v
                                .as_string_list()
                                .ok_or_else(|| {
                                    RuleError::Message(format!(
                                        "pnpm_workspace: scripts[{name:?}].outputs must be a list of strings"
                                    ))
                                })?
                                .to_vec(),
                        };
                        let out_dirs: Vec<String> = match spec.get("output_dirs") {
                            None => Vec::new(),
                            Some(v) => v
                                .as_string_list()
                                .ok_or_else(|| {
                                    RuleError::Message(format!(
                                        "pnpm_workspace: scripts[{name:?}].output_dirs must be a list of strings"
                                    ))
                                })?
                                .to_vec(),
                        };
                        let stamp_only = outs.is_empty() && out_dirs.is_empty();
                        if stamp_only && !matches!(name.as_str(), "check" | "typecheck") {
                            return Err(RuleError::Message(format!(
                                "pnpm_workspace: scripts[{name:?}] with kind \"build\" must declare \
                                 at least one entry in `outputs` or `output_dirs`"
                            )));
                        }
                        let action_id = format!("pnpm_workspace build {label} {name}");
                        // An outputless type checker still needs a terminal for the
                        // demand walk. A failed check must propagate its exit status.
                        let stamp = format!(".anneal/{name}.ok");
                        let command = if stamp_only {
                            format!("node \"$(command -v pnpm)\" run {name} && : > {stamp}")
                        } else {
                            format!("exec node \"$(command -v pnpm)\" run {name}")
                        };
                        let mut builder = route_data_inputs(
                            with_sources(
                                with_env(
                                    Action::builder(
                                        action_id.clone(),
                                        vec!["sh".to_owned(), "-c".to_owned(), command],
                                    ),
                                    &toolchain,
                                    &runtime,
                                ),
                                &sources,
                            ),
                            &routed,
                        );
                        let mut script_provided = Vec::new();
                        if stamp_only {
                            builder = builder.output("stamp", &stamp);
                            script_provided.push(Artifact {
                                path: stamp.into(),
                                source: ArtifactSource::Output {
                                    action: action_id.clone(),
                                    name: "stamp".to_owned(),
                                },
                                kind: ArtifactKind::File,
                            });
                        }
                        for out in &outs {
                            builder = builder.output(out.clone(), PathBuf::from(out));
                            let art = Artifact {
                                path: PathBuf::from(out),
                                source: ArtifactSource::Output {
                                    action: action_id.clone(),
                                    name: out.clone(),
                                },
                                kind: ArtifactKind::File,
                            };
                            script_provided.push(art.clone());
                            provided.push(art);
                        }
                        for dir in &out_dirs {
                            builder = builder.output_tree(dir.clone(), PathBuf::from(dir));
                            let art = Artifact {
                                path: PathBuf::from(dir),
                                source: ArtifactSource::Output {
                                    action: action_id.clone(),
                                    name: dir.clone(),
                                },
                                kind: ArtifactKind::Tree,
                            };
                            script_provided.push(art.clone());
                            provided.push(art);
                        }
                        groups.insert(
                            name.clone(),
                            FileSet {
                                files: script_provided,
                            },
                        );
                        let action = builder
                            .configured(ctx.config().clone(), Vec::new())
                            .read_state(&modules_state)?
                            .cache_policy(policy)
                            .try_build()?;
                        actions.push(action);
                    }
                    other => {
                        return Err(RuleError::Message(format!(
                            "pnpm_workspace: scripts[{name:?}] has unknown kind {other:?}; \
                             expected \"test\" or \"build\""
                        )));
                    }
                }
            }
        }

        if let Some(typecheck) = groups.get("typecheck").cloned() {
            groups.entry("check".to_owned()).or_insert(typecheck);
        }
        let providers = if provided.is_empty() && groups.is_empty() {
            ProviderSet::default()
        } else {
            ProviderSet {
                files: (!provided.is_empty()).then_some(FileSet { files: provided }),
                groups,
            }
        };

        Ok(Analysis { actions, providers })
    }
}

/// Apply the shared environment: the toolchains (whose bin dirs compose into PATH at
/// build — see `ActionBuilder`), an in-sandbox pnpm store, and the update notifier
/// disabled (no network reach).
fn with_env(builder: ActionBuilder, toolchain: &Toolchain, runtime: &Toolchain) -> ActionBuilder {
    builder
        .toolchain(toolchain.clone())
        .toolchain(runtime.clone())
        .env("npm_config_store_dir", STORE_DIR)
        .env("npm_config_update_notifier", "false")
        .env("pnpm_config_verify_deps_before_run", "false")
}

/// Add every resolved source artifact as a content-addressed input at its own path.
fn with_sources(mut builder: ActionBuilder, sources: &[Artifact]) -> ActionBuilder {
    for artifact in sources {
        builder = if is_pnpm_lockfile(&artifact.path) {
            add_writable_source(builder, artifact)
        } else {
            add_source(builder, artifact)
        };
    }
    builder
}

/// Add a single resolved source artifact as a content-addressed input at its own path.
fn add_source(builder: ActionBuilder, artifact: &Artifact) -> ActionBuilder {
    let name = artifact.path.to_string_lossy().into_owned();
    builder.source_input(name, artifact.path.clone(), source_digest(artifact))
}

/// Add a source artifact as a private writable input while preserving its digest identity.
fn add_writable_source(builder: ActionBuilder, artifact: &Artifact) -> ActionBuilder {
    let name = artifact.path.to_string_lossy().into_owned();
    builder.writable_source_input(name, artifact.path.clone(), source_digest(artifact))
}

fn is_pnpm_lockfile(path: &Path) -> bool {
    path == Path::new("pnpm-lock.yaml")
}

/// Extract the CAS digest of a resolved source artifact. `source_artifact`/`source_tree`
/// always yield [`ArtifactSource::Source`], so the `Output` arm is unreachable.
fn source_digest(artifact: &Artifact) -> Digest {
    match &artifact.source {
        ArtifactSource::Source(digest) => *digest,
        ArtifactSource::Output { .. } => {
            unreachable!("source artifacts are always a Source")
        }
    }
}

/// pnpm records absolute sandbox paths in node_modules/.modules.yaml. Even
/// identically named targets in different checkouts need separate snapshot slots.
/// The rule context also namespaces this state by target label.
fn modules_state_shard(
    toolchain: &Toolchain,
    runtime: &Toolchain,
    lockfile: Digest,
    install_manifests: &[Artifact],
    ctx: &RuleContext,
) -> Result<Vec<String>, RuleError> {
    // A relative --workspace-root such as "." can refer to a different
    // checkout in each process sharing the same store.
    let root = ctx.workspace_root();
    let checkout = root.canonicalize().map_err(|e| {
        RuleError::Message(format!(
            "pnpm_workspace: resolving workspace root `{}`: {e}",
            root.display()
        ))
    })?;
    let mut shard = vec![
        "private-install-v1".to_owned(),
        Digest::of(checkout.as_os_str().as_encoded_bytes()).to_hex(),
        toolchain.identity().to_owned(),
        runtime.identity().to_owned(),
        lockfile.to_hex(),
        ctx.config().platform().target_triple().to_owned(),
    ];
    for manifest in install_manifests {
        shard.push(format!(
            "{}={}",
            manifest.path.to_string_lossy(),
            source_digest(manifest).to_hex()
        ));
    }
    Ok(shard)
}

fn fetch_action_name(label: &anneal_core::Label, dep: &NpmDep) -> String {
    format!("pnpm_workspace fetch {label} {}", dep.pkg_id)
}

/// One external npm package pinned in `pnpm-lock.yaml`'s `packages:` section.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NpmDep {
    /// Lockfile package key (unquoted), e.g. `tiny@1.0.0` or `@scope/pkg@2.1.0`.
    pkg_id: String,
    /// Download URL (explicit `tarball:` or default npm registry tarball URL).
    url: String,
    /// Expected SHA-512 SRI integrity digest.
    integrity: Sha512Digest,
}

fn install_command(seeded: bool) -> Vec<String> {
    // A warm sandbox can already contain a working store. Always start from the
    // published seed. Copy-on-write is an optimization, never use hardlinks here.
    let prepare = if seeded {
        format!(
            r#"node - <<'ANNEAL_COPY_EOF'
const fs = require('node:fs');
fs.rmSync('{STORE_DIR}', {{ recursive: true, force: true }});
fs.cpSync('{SEED_DIR}', '{STORE_DIR}', {{ recursive: true, mode: fs.constants.COPYFILE_FICLONE }});
ANNEAL_COPY_EOF
chmod -R u+w {STORE_DIR}
"#
        )
    } else {
        String::new()
    };
    vec![
        "sh".to_owned(),
        "-c".to_owned(),
        format!(
            "set -eu\n{prepare}exec node \"$(command -v pnpm)\" install --offline \
             --frozen-lockfile --ignore-scripts --store-dir={STORE_DIR}"
        ),
    ]
}

/// Redirect registry resolutions to the verified local .tgz inputs in a private
/// lockfile. pnpm fetch ignores package manifests and builds a disposable virtual
/// store alongside the package store. Only the latter is a declared tree output.
fn seed_command(deps: &[NpmDep]) -> Vec<String> {
    let mapping: std::collections::BTreeMap<&str, String> = deps
        .iter()
        .enumerate()
        .map(|(idx, dep)| (dep.pkg_id.as_str(), format!("file:.anneal-npm/{idx}.tgz")))
        .collect();
    let mapping_json = serde_json::to_string(&mapping).expect("serializing npm map");
    let script = format!(
        "set -eu\n\
         node - <<'ANNEAL_REWRITE_EOF'\n\
         const fs = require('fs');\n\
         const map = {mapping_json};\n\
         const lines = fs.readFileSync('pnpm-lock.yaml', 'utf8').split(/\\r?\\n/);\n\
         let inPackages = false;\n\
         let curPkg = null;\n\
         let inResBlock = false;\n\
         let wroteBlockTarball = false;\n\
         const out = [];\n\
         for (let i = 0; i < lines.length; i++) {{\n\
           const line = lines[i];\n\
           if (/^[^\\s#]/.test(line)) {{\n\
             if (inResBlock && !wroteBlockTarball && curPkg && map[curPkg]) {{\n\
               out.push('      tarball: ' + map[curPkg]);\n\
             }}\n\
             inResBlock = false;\n\
             curPkg = null;\n\
             inPackages = line.trim() === 'packages:';\n\
             out.push(line);\n\
             continue;\n\
           }}\n\
           if (!inPackages) {{ out.push(line); continue; }}\n\
           const pkgMatch = line.match(/^  ([^\\s].*):\\s*$/);\n\
           if (pkgMatch) {{\n\
             if (inResBlock && !wroteBlockTarball && curPkg && map[curPkg]) {{\n\
               out.push('      tarball: ' + map[curPkg]);\n\
             }}\n\
             inResBlock = false;\n\
             wroteBlockTarball = false;\n\
             let k = pkgMatch[1].trim();\n\
             if ((k.startsWith(\"'\") && k.endsWith(\"'\")) || (k.startsWith('\"') && k.endsWith('\"'))) {{\n\
               k = k.slice(1, -1);\n\
             }}\n\
             curPkg = k;\n\
             out.push(line);\n\
             continue;\n\
           }}\n\
           if (curPkg && map[curPkg]) {{\n\
             const inline = line.match(/^    resolution:\\s*\\{{(.*)\\}}\\s*$/);\n\
             if (inline) {{\n\
               const parts = inline[1].split(',').map(s => s.trim()).filter(s => s && !s.startsWith('tarball:'));\n\
               parts.push('tarball: ' + map[curPkg]);\n\
               out.push('    resolution: {{' + parts.join(', ') + '}}');\n\
               continue;\n\
             }}\n\
             if (/^    resolution:\\s*$/.test(line)) {{\n\
               inResBlock = true;\n\
               wroteBlockTarball = false;\n\
               out.push(line);\n\
               continue;\n\
             }}\n\
             if (inResBlock) {{\n\
               if (/^      /.test(line)) {{\n\
                 if (/^      tarball:/.test(line)) {{\n\
                   out.push('      tarball: ' + map[curPkg]);\n\
                   wroteBlockTarball = true;\n\
                   continue;\n\
                 }}\n\
                 out.push(line);\n\
                 continue;\n\
               }} else if (line.trim() !== '') {{\n\
                 if (!wroteBlockTarball) {{ out.push('      tarball: ' + map[curPkg]); }}\n\
                 inResBlock = false;\n\
               }}\n\
             }}\n\
           }}\n\
           out.push(line);\n\
         }}\n\
         if (inResBlock && !wroteBlockTarball && curPkg && map[curPkg]) {{\n\
           out.push('      tarball: ' + map[curPkg]);\n\
         }}\n\
         fs.writeFileSync('pnpm-lock.yaml', out.join('\\n'));\n\
         ANNEAL_REWRITE_EOF\n\
         exec node \"$(command -v pnpm)\" fetch --offline --ignore-scripts --store-dir={STORE_DIR}\n"
    );
    vec!["sh".to_owned(), "-c".to_owned(), script]
}

/// Parse external npm packages from `pnpm-lock.yaml`'s `packages:` section.
fn parse_pnpm_lock_packages(lockfile: &str) -> Result<Vec<NpmDep>, RuleError> {
    let mut deps = Vec::new();
    let mut in_packages = false;
    let mut cur_pkg: Option<String> = None;
    let mut cur_integrity: Option<String> = None;
    let mut cur_tarball: Option<String> = None;
    let mut in_resolution = false;

    let flush = |pkg: &mut Option<String>,
                 integrity: &mut Option<String>,
                 tarball: &mut Option<String>,
                 out: &mut Vec<NpmDep>|
     -> Result<(), RuleError> {
        let Some(pkg_id) = pkg.take() else {
            return Ok(());
        };
        let integrity = integrity.take();
        let tarball = tarball.take();
        if let Some(ref tb) = tarball {
            if tb.starts_with("file:") || tb.starts_with("directory:") {
                return Ok(());
            }
        }
        let Some(sri) = integrity else {
            return Ok(());
        };
        let digest = Sha512Digest::from_sri(&sri).map_err(|e| {
            RuleError::Message(format!(
                "pnpm_workspace: invalid integrity for {pkg_id:?} in pnpm-lock.yaml: {e}"
            ))
        })?;
        let url = match tarball {
            Some(tb) => tb,
            None => default_npm_tarball_url(&pkg_id).ok_or_else(|| {
                RuleError::Message(format!(
                    "pnpm_workspace: cannot derive npm registry URL for package key {pkg_id:?}"
                ))
            })?,
        };
        out.push(NpmDep {
            pkg_id,
            url,
            integrity: digest,
        });
        Ok(())
    };

    for raw_line in lockfile.lines() {
        let line = raw_line.trim_end();
        if line.is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') {
            flush(
                &mut cur_pkg,
                &mut cur_integrity,
                &mut cur_tarball,
                &mut deps,
            )?;
            in_resolution = false;
            in_packages = line == "packages:";
            continue;
        }
        if !in_packages {
            continue;
        }
        // Package entry at 2-space indent (`  foo@1.0.0:` or `  '@scope/foo@1.0.0':`).
        if let Some(rest) = line.strip_prefix("  ") {
            if !rest.starts_with(' ') && rest.ends_with(':') {
                flush(
                    &mut cur_pkg,
                    &mut cur_integrity,
                    &mut cur_tarball,
                    &mut deps,
                )?;
                in_resolution = false;
                let key = unquote(rest.trim_end_matches(':').trim());
                cur_pkg = Some(key.to_owned());
                continue;
            }
        }
        if cur_pkg.is_none() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("    ") {
            if !rest.starts_with(' ') {
                in_resolution = false;
                if let Some(res_val) = rest.strip_prefix("resolution:") {
                    let res_val = res_val.trim();
                    if let Some(inner) = res_val.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
                    {
                        for part in inner.split(',') {
                            if let Some((k, v)) = part.split_once(':') {
                                match k.trim() {
                                    "integrity" => {
                                        cur_integrity = Some(unquote(v.trim()).to_owned())
                                    }
                                    "tarball" => cur_tarball = Some(unquote(v.trim()).to_owned()),
                                    _ => {}
                                }
                            }
                        }
                    } else if res_val.is_empty() {
                        in_resolution = true;
                    }
                }
                continue;
            }
        }
        if in_resolution {
            if let Some(rest) = line.strip_prefix("      ") {
                if let Some((k, v)) = rest.split_once(':') {
                    match k.trim() {
                        "integrity" => cur_integrity = Some(unquote(v.trim()).to_owned()),
                        "tarball" => cur_tarball = Some(unquote(v.trim()).to_owned()),
                        _ => {}
                    }
                }
            }
        }
    }
    flush(
        &mut cur_pkg,
        &mut cur_integrity,
        &mut cur_tarball,
        &mut deps,
    )?;
    Ok(deps)
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| s.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(s)
}

fn default_npm_tarball_url(pkg_id: &str) -> Option<String> {
    // Strip optional peer-dep suffix (`pkg@1.0.0(peer@2.0.0)` → `pkg@1.0.0`).
    let base = pkg_id.split('(').next()?;
    let at = base.rfind('@')?;
    if at == 0 {
        return None;
    }
    let name = &base[..at];
    let version = &base[at + 1..];
    if name.is_empty() || version.is_empty() {
        return None;
    }
    let short_name = name.rsplit('/').next()?;
    Some(format!(
        "https://registry.npmjs.org/{name}/-/{short_name}-{version}.tgz"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unscoped_scoped_and_explicit_tarball_packages() {
        let sri_a = "sha512-m3HSJL1i83hdltRq0+o9czGb+8KJDKra4t/3JRlnPKcjI8PZm6XBHXx6zG4UuMXaDEZjR1wuXDre9G9zvN7AQw==";
        let lock = format!(
            concat!(
                "lockfileVersion: '9.0'\n\n",
                "packages:\n\n",
                "  tiny@1.0.0:\n",
                "    resolution: {{integrity: {sri}}}\n\n",
                "  '@scope/util@2.3.4':\n",
                "    resolution:\n",
                "      integrity: {sri}\n\n",
                "  custom@0.1.0:\n",
                "    resolution: {{integrity: {sri}, tarball: https://mirror.example/custom-0.1.0.tgz}}\n\n",
                "  local@0.0.1:\n",
                "    resolution: {{integrity: {sri}, tarball: file:local.tgz}}\n\n",
                "snapshots:\n",
                "  tiny@1.0.0: {{}}\n",
            ),
            sri = sri_a,
        );
        let deps = parse_pnpm_lock_packages(&lock).unwrap();
        assert_eq!(deps.len(), 3);
        assert_eq!(deps[0].pkg_id, "tiny@1.0.0");
        assert_eq!(
            deps[0].url,
            "https://registry.npmjs.org/tiny/-/tiny-1.0.0.tgz"
        );
        assert_eq!(deps[1].pkg_id, "@scope/util@2.3.4");
        assert_eq!(
            deps[1].url,
            "https://registry.npmjs.org/@scope/util/-/util-2.3.4.tgz"
        );
        assert_eq!(deps[2].pkg_id, "custom@0.1.0");
        assert_eq!(deps[2].url, "https://mirror.example/custom-0.1.0.tgz");
    }
}
