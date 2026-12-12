//! The `pnpm_workspace` rule — wraps a pnpm workspace as a coarse outer target
//! (§13.4). Like `cargo_workspace`, pnpm remains the **opaque inner engine** (§3.2).
//! Full design and the decisions behind this rule live in `docs/pnpm-workspace.md`.
//!
//! # Two layers
//!
//! pnpm is a *package manager + script runner*, not a toolchain, so the rule splits
//! into a layer it **infers** and a layer the user **declares** (`docs/rules.md` §3):
//!
//! * **`install`** — the deterministic, inferred core: `pnpm install --offline
//!   --frozen-lockfile --ignore-scripts`, **sealed**, **`SnapshotBased`** (it owns and
//!   saves the `node_modules` + store snapshot, keyed `(platform, toolchain, lockfile)`;
//!   Node version deliberately absent — §6 of the doc). Declares only the manifests and
//!   lockfile as inputs, so editing application source does not reinstall.
//!
//! * **per-script actions** — the open-ended layer the user declares via the `scripts`
//!   attribute: `scripts = { "test": { "kind": "test" }, "build": { "kind": "build",
//!   "outputs": ["dist"] } }`. The rule *discovers* nothing automatically — the user
//!   names which scripts become actions and of what `kind` (explicit; no name
//!   convention). Each script action is **`SnapshotConsuming`**: it shares `install`'s
//!   snapshot key to **restore `node_modules` read-only** so the script can run, but is
//!   **never action-cached** (an opaque script's output is not trusted reproducible —
//!   `docs/rules.md` §4–5). There is **no `cacheable` knob**: graduation to a real cache
//!   is a system action after verification, never a consumer assertion.
//!
//! Two `kind`s:
//! * **`test`** — captures the run to `results.txt` and **always exits 0**, so a test
//!   *failure* is recorded data, not a lost action (the `cargo_workspace` test-run idiom).
//! * **`build`** — runs the script, declares its `outputs`, and exposes them as a
//!   provider for downstream consumers.
//!
//! Deferred (see `docs/pnpm-workspace.md` §8): the `data` routing (plain-path for M1 — a
//! generated file as a direct relative-path input to the consumer; name-resolution is a
//! gated enhancement, §4); the axis mapping (scripts consume no axes yet); a script's *own*
//! build-incremental snapshot (`.tsbuildinfo`, a second snapshot under a different key — one
//! `snapshot_key` per action today); the sealed+reproducibility-gated cache opt-in.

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

/// The sandbox-relative pnpm store directory, kept inside the sandbox (rather than a
/// scrubbed `$HOME`) so the install is hermetic and the store can be snapshotted.
const STORE_DIR: &str = ".pnpm-store";

/// Directories never treated as build inputs.
const IGNORED_DIRS: &[&str] = &["node_modules", STORE_DIR, ".git", ".anneal"];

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
        let mut state_paths = vec![PathBuf::from("node_modules"), PathBuf::from(STORE_DIR)];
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
        // node_modules (+ member node_modules) + store is **phase-separated** state:
        // produced by exactly one action (install), consumed read-only by every
        // script.
        let modules_state = ctx.declare_state(PersistentStateDecl {
            namespace: "pnpm-node-modules",
            shard: modules_state_shard(
                &toolchain,
                &runtime,
                source_digest(&lockfile),
                &install_manifests,
                ctx,
            ),
            kind: StateKind::PhaseSeparated,
            paths: state_paths.clone(),
        })?;

        let mut actions = Vec::new();

        // --- fixed-output fetch actions for external npm tarballs (SHA-512 SRI pinned) ---
        // Scoped by `label` so two `pnpm_workspace` targets sharing a package never collide
        // on action name in the scheduler; the constant output path keeps their FOD cache
        // keys identical so the downloaded tarball is shared across targets.
        for dep in &npm_deps {
            let fetch = Action::builder(fetch_action_name(&label, dep), Vec::<String>::new())
                .output("tgz", PathBuf::from(".anneal/fetch/npm.tgz"))
                .platform_independent()
                .fetch_sha512(dep.url.clone(), dep.integrity)
                .try_build()?;
            actions.push(fetch);
        }

        // --- install action: produces the phase-separated node_modules + store state ---
        let install_cmd = install_command(&npm_deps);
        let mut install = with_env(
            Action::builder(format!("pnpm_workspace install {label}"), install_cmd),
            &toolchain,
            &runtime,
        );
        for (idx, dep) in npm_deps.iter().enumerate() {
            install = install.dependency_input(
                format!("npm:{idx}"),
                format!(".anneal-npm/{idx}.tgz"),
                fetch_action_name(&label, dep),
                "tgz",
            );
        }
        for manifest in &install_manifests {
            install = add_source(install, manifest);
        }
        // pnpm may atomically refresh the lockfile (and in fetch mode we rewrite the
        // sandbox copy to point `tarball` at the fetched local `.tgz` blobs). Give it a
        // private writable copy while keeping the lockfile digest in the action key.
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
                        if outs.is_empty() && out_dirs.is_empty() {
                            return Err(RuleError::Message(format!(
                                "pnpm_workspace: scripts[{name:?}] with kind \"build\" must declare \
                                 at least one entry in `outputs` or `output_dirs`"
                            )));
                        }
                        let action_id = format!("pnpm_workspace build {label} {name}");
                        let mut builder = route_data_inputs(
                            with_sources(
                                with_env(
                                    Action::builder(
                                        action_id.clone(),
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
                        );
                        let mut script_provided = Vec::new();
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
                        if !script_provided.is_empty() {
                            groups.insert(
                                name.clone(),
                                FileSet {
                                    files: script_provided,
                                },
                            );
                        }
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

/// The `pnpm-node-modules` state shard — `(toolchain, runtime, pnpm-lock.yaml,
/// install manifests, platform)` (§6 of the pnpm doc). The toolchain term is the
/// canonical `/nix/store/...` identity for pnpm/node. **Node version is intentionally
/// not a separate term**: with `--ignore-scripts` there is no install-time native
/// compilation, so `node_modules` content does not depend on it.
fn modules_state_shard(
    toolchain: &Toolchain,
    runtime: &Toolchain,
    lockfile: Digest,
    install_manifests: &[Artifact],
    ctx: &RuleContext,
) -> Vec<String> {
    let mut shard = vec![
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
    shard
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

/// Build the `pnpm install` command. When external npm tarballs were fetched via FOD,
/// rewrites the sandbox's private writable `pnpm-lock.yaml` to point each package's
/// `resolution.tarball` at its fetched `.anneal-npm/<idx>.tgz` file before running
/// `pnpm install --offline --frozen-lockfile --ignore-scripts`.
fn install_command(deps: &[NpmDep]) -> Vec<String> {
    // Run pnpm through the toolchain's own `node` binary (instead of whatever Node
    // version the pnpm package's shebang points at) so execution uses the declared
    // Node toolchain deterministically.
    let base_install = format!(
        "node \"$(command -v pnpm)\" install --offline --frozen-lockfile \
         --ignore-scripts --store-dir={STORE_DIR}"
    );
    if deps.is_empty() {
        return vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("exec {base_install}"),
        ];
    }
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
         {base_install}\n"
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
