//! The `pnpm_workspace` rule keeps pnpm as the opaque package manager and script runner.
//!
//! SHA-512-pinned tarballs feed an offline pnpm fetch. Only the resulting package store
//! tree enters the shared extraction cache. Each install stages a private writable copy
//! of it as a declared input, so pnpm never writes to the shared tree.
//! The install snapshots only root and member node_modules, rewritten to be independent
//! of the directory it ran in, so matching checkouts share one installation. Application
//! edits rerun scripts without reinstalling. See `docs/pnpm-sharing.md`.
//!
//! The user declares scripts with kind `test` (first-class test capture) or `build`
//! (file/tree outputs). Scripts consume the install snapshot and are non-cacheable
//! unless explicitly marked deterministic. Named build groups support demand pruning.

use std::collections::BTreeMap;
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
pub(super) const SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("src", AttrType::Label),
    AttrSchema::optional("subdir", AttrType::String),
    AttrSchema::optional("scripts", AttrType::Dict),
    AttrSchema::optional("data", AttrType::LabelOrMap),
    AttrSchema::optional("services", AttrType::LabelList),
    AttrSchema::optional("test_network", AttrType::String),
    AttrSchema::optional("env", AttrType::Dict),
    // Dependencies whose approved lifecycle builds (`allowBuilds`) may be
    // skipped. Anneal always installs with scripts disabled.
    AttrSchema::optional("skip_dependency_builds", AttrType::StringList),
];

/// The only pnpm lockfile format the install, seed rewrite and sharing
/// checks understand. pnpm 9, 10 and 11 all write it.
const LOCKFILE_VERSION: &str = "9.0";

/// pnpm's private working store. The install receives the published seed here
/// as a writable input; nothing written to it leaves the sandbox.
const STORE_DIR: &str = ".pnpm-store";

/// Directories never treated as build inputs.
const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    STORE_DIR,
    // Former seed staging name, still reserved in checkouts.
    ".anneal-pnpm-seed",
    ".anneal-npm",
    ".git",
    ".anneal",
];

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

        let settings = if ctx.package_file_exists(Path::new("pnpm-workspace.yaml")) {
            WorkspaceSettings::parse(&ctx.read_package_file(Path::new("pnpm-workspace.yaml"))?)
        } else {
            WorkspaceSettings::default()
        };
        if let Some(why) = unsupported_layout(&settings) {
            return Err(RuleError::Message(format!(
                "pnpm_workspace: pnpm-workspace.yaml {why}, so this layout is unsupported"
            )));
        }
        check_dependency_builds(
            &settings,
            ctx.attrs().string_list_opt("skip_dependency_builds")?,
        )?;
        let lockfile_text = ctx.read_package_file(Path::new("pnpm-lock.yaml"))?;
        check_lockfile_version(&lockfile_text)?;
        // Patches and local tarballs are read by `pnpm fetch` and the install.
        let fetch_reads = fetch_reads(ctx, &settings, &lockfile_text)?;
        let install_inputs = install_reads(ctx, &install_manifests, &lockfile_text, &settings)?;
        let npm_deps = parse_pnpm_lock_packages(&lockfile_text)?;
        // Script cache policy never decides where the install may be reused.
        let portable = checkout_dependent_reference(&lockfile_text).is_none();

        let label = ctx.label().clone();
        // Never restore the install's working store into a script sandbox.
        let install_argv = install_command(!npm_deps.is_empty(), portable, &state_paths);
        let modules_state = ctx.declare_state(PersistentStateDecl {
            namespace: "pnpm-node-modules",
            shard: modules_state_shard(
                &toolchain,
                &runtime,
                source_digest(&lockfile),
                install_inputs.iter().map(|(artifact, _)| artifact),
                portable,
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
            Action::builder(format!("pnpm_workspace install {label}"), install_argv),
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
            for input in &fetch_reads {
                seed = add_source(seed, input);
            }
            actions.push(
                add_writable_source(seed, &lockfile)
                    .configured(ctx.config().clone(), Vec::new())
                    .output_tree("store", STORE_DIR)
                    .local_extraction()
                    .try_build()?,
            );
            // A private writable copy: pnpm updates its index and links from it.
            install = install.writable_dependency_tree_input("store", STORE_DIR, seed_id, "store");
        }
        for (input, writable) in &install_inputs {
            install = if *writable {
                add_writable_source(install, input)
            } else {
                add_source(install, input)
            };
        }
        // pnpm may atomically refresh the lockfile. Only fetch rewrites tarball URLs.
        let install = add_writable_source(install, &lockfile)
            .configured(ctx.config().clone(), Vec::new())
            .produce_state(&modules_state)?
            .try_build()?;
        actions.push(install);

        script_actions(
            ctx,
            "pnpm",
            &toolchain,
            &runtime,
            NodeModules::State(&modules_state),
            actions,
        )
    }
}

/// How declared scripts receive `node_modules`: pnpm restores a phase-separated
/// per-checkout snapshot; npm stages an immutable content-addressed tree.
pub(super) enum NodeModules<'a> {
    State(&'a crate::StateHandle),
    Tree { action: &'a str, output: &'a str },
}

/// Both package managers run declared scripts against a private installation.
/// Pass the script name as an argument, never as shell syntax.
pub(super) fn script_actions(
    ctx: &RuleContext,
    manager: &str,
    toolchain: &Toolchain,
    runtime: &Toolchain,
    modules: NodeModules<'_>,
    mut actions: Vec<Action>,
) -> Result<Analysis, RuleError> {
    let label = ctx.label();
    let rule = format!("{manager}_workspace");
    let environment = if manager == "npm" {
        crate::npm_workspace::with_env
    } else {
        with_env
    };
    let target_env = ctx.attrs().string_map_opt("env")?;
    validate_js_user_env(&rule, &target_env)?;
    let service_graph = crate::service::resolve_service_graph(ctx, "services", &rule)?;
    let loopback = crate::service::test_loopback(ctx, &rule)?;
    let service_supervisor = if service_graph.is_some() {
        Some(crate::service::prepare_supervisor(ctx)?)
    } else {
        None
    };
    let script_argv = |name: &str, stamp: Option<&String>| {
        let mut command = if manager == "npm" {
            r#"export npm_config_script_shell="$(command -v sh)"; node "$(command -v npm)" run "$1""#.to_owned()
        } else {
            r#"node "$(command -v pnpm)" run "$1""#.to_owned()
        };
        if stamp.is_some() {
            command.push_str(r#" && : > "$2""#);
        }
        let mut argv = vec![
            "sh".to_owned(),
            "-ec".into(),
            command,
            manager.into(),
            name.to_owned(),
        ];
        argv.extend(stamp.cloned());
        argv
    };
    let script_command = |id: String, name: &str, stamp: Option<&String>| {
        Action::builder(id, script_argv(name, stamp))
    };
    let mut provided: Vec<Artifact> = Vec::new();
    let mut groups: BTreeMap<String, FileSet> = BTreeMap::new();
    let mut any_service_test = false;
    if let Some(scripts) = ctx.attrs().dict_opt("scripts")? {
        // Scripts need the actual source to run; install does not.
        let sources = ctx.script_sources(IGNORED_DIRS)?;
        // Plain-path `data` routing: each routed file/tree is a direct input to the
        // consuming scripts at its natural or per-edge destination path. Guard on
        // `data` being set so non-data deps (such as `node_modules`) are never
        // routed or mirrored as data inputs.
        let routed = if ctx.attrs().get("data").is_some() {
            resolve_routed_deps(ctx, "data", &rule)?
        } else {
            Vec::new()
        };
        if service_graph.is_some() {
            if let Some(conflict) = sources
                .iter()
                .chain(&routed)
                .find(|a| a.path.starts_with(".anneal-services"))
            {
                return Err(RuleError::Message(format!(
                    "{rule}: input path `{}` uses reserved `.anneal-services` directory \
                     when `services` are declared",
                    conflict.path.display()
                )));
            }
        }
        if matches!(modules, NodeModules::Tree { .. }) {
            for art in &routed {
                if art.path.starts_with("node_modules") {
                    return Err(RuleError::Message(format!(
                        "{rule}: data destination `{}` collides with `node_modules`",
                        art.path.display()
                    )));
                }
            }
        }
        let attach_modules = |builder: ActionBuilder| -> Result<ActionBuilder, RuleError> {
            match modules {
                NodeModules::State(state) => builder.read_state(state),
                NodeModules::Tree { action, output } => Ok(builder.dependency_tree_input(
                    "node_modules",
                    "node_modules",
                    action,
                    output,
                )),
            }
        };

        for (name, spec) in scripts {
            if name.is_empty() || name.starts_with('-') || name.contains(['/', '\0']) {
                return Err(RuleError::Message(format!(
                    "{rule}: invalid script name {name:?}"
                )));
            }
            let spec = spec.as_dict().ok_or_else(|| {
                RuleError::Message(format!("{rule}: scripts[{name:?}] must be a table"))
            })?;
            let kind = spec
                .get("kind")
                .and_then(AttrValue::as_str)
                .ok_or_else(|| {
                    RuleError::Message(format!(
                        "{rule}: scripts[{name:?}] requires a string `kind` (\"test\" or \"build\")"
                    ))
                })?;
            let deterministic = match spec.get("deterministic") {
                None => false,
                Some(AttrValue::Bool(b)) => *b,
                Some(_) => {
                    return Err(RuleError::Message(format!(
                        "{rule}: scripts[{name:?}].deterministic must be a bool"
                    )))
                }
            };
            let script_env = parse_script_env(&rule, name, spec.get("env"))?;
            let mut merged_env = target_env.clone();
            for (k, v) in script_env {
                merged_env.insert(k, v);
            }
            let policy = if deterministic {
                CachePolicy::Deterministic
            } else {
                CachePolicy::NonCacheable
            };

            match kind {
                "test" => {
                    let use_services = match spec.get("services") {
                        None => service_graph.is_some(),
                        Some(AttrValue::Bool(true)) => {
                            if service_graph.is_none() {
                                return Err(RuleError::Message(format!(
                                    "{rule}: scripts[{name:?}] sets `services = True`, \
                                     but target declares no `services`"
                                )));
                            }
                            true
                        }
                        Some(AttrValue::Bool(false)) => false,
                        Some(_) => {
                            return Err(RuleError::Message(format!(
                                "{rule}: scripts[{name:?}].services must be a bool"
                            )));
                        }
                    };
                    if use_services && deterministic {
                        return Err(RuleError::Message(format!(
                            "{rule}: scripts[{name:?}] cannot set `deterministic = True` \
                             when `services` are attached; service-backed tests are always uncached"
                        )));
                    }
                    let timeout_ms = match spec.get("timeout_ms") {
                        None => None,
                        Some(AttrValue::Int(n)) if (100..=3_600_000).contains(n) => Some(*n as u64),
                        Some(AttrValue::Int(n)) => {
                            return Err(RuleError::Message(format!(
                                "{rule}: scripts[{name:?}].timeout_ms must be between 100 and 3600000, got {n}"
                            )));
                        }
                        Some(_) => {
                            return Err(RuleError::Message(format!(
                                "{rule}: scripts[{name:?}].timeout_ms must be an integer"
                            )));
                        }
                    };
                    let inner_argv = script_argv(name, None);
                    let action_id = format!("{rule} test {label} {name}");
                    let action = if use_services {
                        any_service_test = true;
                        let graph = service_graph.as_ref().expect("checked use_services");
                        let (sup_python, sup_cmd) =
                            service_supervisor.as_ref().expect("supervisor prepared");
                        let mut builder = attach_modules(
                            route_data_inputs(
                                with_sources(
                                    environment(
                                        Action::builder(action_id, sup_cmd.clone()),
                                        toolchain,
                                        runtime,
                                    ),
                                    &sources,
                                ),
                                &routed,
                            )
                            .test_action()
                            .configured(ctx.config().clone(), Vec::new()),
                        )?;
                        if let Some(ms) = timeout_ms {
                            builder = builder.timeout_ms(ms);
                        }
                        crate::service::attach_services(
                            ctx,
                            builder,
                            sup_python.clone(),
                            graph,
                            inner_argv,
                            &merged_env,
                            &rule,
                        )?
                    } else {
                        let mut builder = attach_modules(
                            route_data_inputs(
                                with_sources(
                                    environment(
                                        Action::builder(action_id, inner_argv),
                                        toolchain,
                                        runtime,
                                    ),
                                    &sources,
                                ),
                                &routed,
                            )
                            .test_action()
                            .configured(ctx.config().clone(), Vec::new()),
                        )?;
                        for (k, v) in merged_env {
                            builder = builder.env(k, v);
                        }
                        if let Some(ms) = timeout_ms {
                            builder = builder.timeout_ms(ms);
                        }
                        builder.cache_policy(policy)
                    };
                    let action = if loopback {
                        crate::service::allow_loopback(action)
                    } else {
                        action
                    };
                    actions.push(action.try_build()?);
                }
                "build" => {
                    if spec.contains_key("services") {
                        return Err(RuleError::Message(format!(
                            "{rule}: scripts[{name:?}] with kind \"build\" cannot attach `services`; \
                             only \"test\" scripts support services"
                        )));
                    }
                    if spec.contains_key("timeout_ms") {
                        return Err(RuleError::Message(format!(
                            "{rule}: scripts[{name:?}] with kind \"build\" does not support `timeout_ms`"
                        )));
                    }
                    let outs: Vec<String> = match spec.get("outputs") {
                        None => Vec::new(),
                        Some(v) => v
                            .as_string_list()
                            .ok_or_else(|| {
                                RuleError::Message(format!(
                                    "{rule}: scripts[{name:?}].outputs must be a list of strings"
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
                                        "{rule}: scripts[{name:?}].output_dirs must be a list of strings"
                                    ))
                                })?
                                .to_vec(),
                        };
                    let stamp_only = outs.is_empty() && out_dirs.is_empty();
                    if stamp_only
                        && !matches!(
                            name.as_str(),
                            "check" | "typecheck" | "type-check" | "check-types"
                        )
                    {
                        return Err(RuleError::Message(format!(
                            "{rule}: scripts[{name:?}] with kind \"build\" must declare \
                                 at least one entry in `outputs` or `output_dirs`"
                        )));
                    }
                    let action_id = format!("{rule} build {label} {name}");
                    // An outputless type checker still needs a terminal for the
                    // demand walk. A failed check must propagate its exit status.
                    let stamp = format!(".anneal/{name}.ok");
                    let mut builder = route_data_inputs(
                        with_sources(
                            environment(
                                script_command(
                                    action_id.clone(),
                                    name,
                                    stamp_only.then_some(&stamp),
                                ),
                                toolchain,
                                runtime,
                            ),
                            &sources,
                        ),
                        &routed,
                    );
                    for (k, v) in merged_env {
                        builder = builder.env(k, v);
                    }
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
                    let action =
                        attach_modules(builder.configured(ctx.config().clone(), Vec::new()))?
                            .cache_policy(policy)
                            .try_build()?;
                    actions.push(action);
                }
                other => {
                    return Err(RuleError::Message(format!(
                        "{rule}: scripts[{name:?}] has unknown kind {other:?}; \
                             expected \"test\" or \"build\""
                    )));
                }
            }
        }
    }

    if service_graph.is_some() && !any_service_test {
        return Err(RuleError::Message(format!(
            "{rule}: `services` requires at least one `kind = \"test\"` script in `scripts` \
             with services enabled"
        )));
    }

    if let Some(typecheck) = ["typecheck", "type-check", "check-types"]
        .iter()
        .find_map(|key| groups.get(*key).cloned())
    {
        groups.entry("check".to_owned()).or_insert(typecheck);
    }
    let providers = if provided.is_empty() && groups.is_empty() {
        ProviderSet::default()
    } else {
        ProviderSet {
            files: (!provided.is_empty()).then_some(FileSet { files: provided }),
            groups,
            service: None,
        }
    };

    Ok(Analysis { actions, providers })
}

fn validate_js_user_env(rule: &str, env: &BTreeMap<String, String>) -> Result<(), RuleError> {
    crate::rules::validate_user_env(rule, env)?;
    const RESERVED: &[&str] = &[
        "PATH",
        "npm_config_offline",
        "npm_config_ignore_scripts",
        "npm_config_store_dir",
        "npm_config_script_shell",
        "pnpm_config_verify_deps_before_run",
    ];
    for key in env.keys() {
        if RESERVED.contains(&key.as_str()) {
            return Err(RuleError::Message(format!(
                "{rule}: `env` cannot override reserved isolation variable `{key}`"
            )));
        }
    }
    Ok(())
}

fn parse_script_env(
    rule: &str,
    script: &str,
    val: Option<&AttrValue>,
) -> Result<BTreeMap<String, String>, RuleError> {
    let Some(val) = val else {
        return Ok(BTreeMap::new());
    };
    let dict = val.as_dict().ok_or_else(|| {
        RuleError::Message(format!("{rule}: scripts[{script:?}].env must be a dict"))
    })?;
    let mut out = BTreeMap::new();
    for (k, v) in dict {
        let s = v.as_str().ok_or_else(|| {
            RuleError::Message(format!(
                "{rule}: scripts[{script:?}].env[{k:?}] must be a string"
            ))
        })?;
        out.insert(k.clone(), s.to_owned());
    }
    validate_js_user_env(rule, &out)?;
    Ok(out)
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
        } else if artifact.kind == ArtifactKind::Executable {
            builder.data_executable_input(
                artifact.path.to_string_lossy().into_owned(),
                artifact.path.clone(),
                anneal_action::InputSource::Blob(source_digest(artifact)),
            )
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

/// Everything pnpm reads from the package while installing, sorted by path.
/// Besides manifests, pnpm copies each `file:` directory dependency into its
/// virtual store, and links a workspace member's `bin` only if that file
/// exists. Without those files a snapshot would hold a stale or partial copy
/// and miss `.bin` shims. The flag marks bins, which pnpm makes executable.
fn install_reads(
    ctx: &RuleContext,
    manifests: &[Artifact],
    lockfile: &str,
    settings: &WorkspaceSettings,
) -> Result<Vec<(Artifact, bool)>, RuleError> {
    let mut reads: BTreeMap<PathBuf, (Artifact, bool)> = manifests
        .iter()
        .map(|m| (m.path.clone(), (m.clone(), false)))
        .collect();
    for file in fetch_reads(ctx, settings, lockfile)? {
        reads.entry(file.path.clone()).or_insert((file, false));
    }
    // A frozen install loads the pnpmfile and compares its checksum with the
    // lockfile. Files the pnpmfile itself requires are not discovered.
    for path in settings.pnpmfiles(|p| ctx.package_file_exists(p)) {
        let file = package_file(ctx, &path, "pnpmfile")?;
        reads.entry(file.path.clone()).or_insert((file, false));
    }
    for dir in directory_dependencies(lockfile) {
        if escapes_package(Path::new(""), &dir) {
            return Err(RuleError::Message(format!(
                "pnpm_workspace: pnpm-lock.yaml copies directory `{dir}` from outside the \
                 package; the install cannot read it, so move it into the package or \
                 use `link:`"
            )));
        }
        for file in ctx.source_tree(Path::new(&dir), IGNORED_DIRS)? {
            reads.entry(file.path.clone()).or_insert((file, false));
        }
    }
    for manifest in manifests {
        let Some(member) = manifest
            .path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
        else {
            continue;
        };
        let Ok(json) =
            serde_json::from_str::<serde_json::Value>(&ctx.read_package_file(&manifest.path)?)
        else {
            continue;
        };
        let bins: Vec<&str> = match &json["bin"] {
            serde_json::Value::String(bin) => vec![bin],
            serde_json::Value::Object(map) => map.values().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        for bin in bins {
            let Some(rel) = member_path(member, bin) else {
                continue;
            };
            if !ctx.package_file_exists(&rel) || reads.contains_key(&rel) {
                continue;
            }
            if let Ok(file) = ctx.source_artifact(&rel) {
                reads.insert(rel, (file, true));
            }
        }
    }
    Ok(reads.into_values().collect())
}

/// A package-relative path for `rel` inside `member`, if it stays there.
fn member_path(member: &Path, rel: &str) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = member.to_path_buf();
    for part in Path::new(rel).components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (out != member).then_some(out)
}

/// Package-relative `directory:` resolutions in `pnpm-lock.yaml`.
fn directory_dependencies(lockfile: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    for line in lockfile.lines() {
        let Some(rest) = line.trim_start().strip_prefix("resolution:") else {
            continue;
        };
        let Some(fields) = rest
            .trim()
            .strip_prefix('{')
            .and_then(|r| r.strip_suffix('}'))
        else {
            continue;
        };
        let field = |name: &str| {
            fields.split(',').find_map(|part| {
                let (key, value) = part.split_once(':')?;
                (key.trim() == name).then(|| unquote(value.trim()).to_owned())
            })
        };
        if field("type").as_deref() == Some("directory") {
            if let Some(dir) = field("directory") {
                dirs.push(dir);
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Find a lockfile dependency whose contents come from outside this package.
///
/// pnpm resolves `link:`, `file:` and `directory:` references relative to
/// the importer (or the lockfile for package entries). A reference that is
/// absolute or climbs out of the package names a different tree in every
/// checkout, so the installation that links to it cannot be shared.
fn checkout_dependent_reference(lockfile: &str) -> Option<String> {
    let mut in_importers = false;
    let mut importer = PathBuf::new();
    for line in lockfile.lines() {
        if !line.starts_with(' ') && !line.trim().is_empty() {
            in_importers = line.trim_end() == "importers:";
            importer = PathBuf::new();
            continue;
        }
        if in_importers {
            if let Some(key) = line.strip_prefix("  ").and_then(|k| k.strip_suffix(':')) {
                if !key.starts_with(' ') {
                    importer = PathBuf::from(unquote(key.trim()));
                    continue;
                }
            }
        }
        let base = if in_importers {
            importer.as_path()
        } else {
            Path::new("")
        };
        for scheme in ["link:", "file:", "directory:"] {
            for (at, _) in line.match_indices(scheme) {
                let starts_token = line[..at]
                    .chars()
                    .next_back()
                    .is_none_or(|c| matches!(c, ' ' | '@' | '\'' | '"' | '{' | ','));
                if !starts_token {
                    continue;
                }
                let value = line[at + scheme.len()..].trim_start();
                let end = value
                    .find([',', '}', '\'', '"', '(', ' '])
                    .unwrap_or(value.len());
                let target = value[..end].trim_end_matches(':');
                if escapes_package(base, target) {
                    return Some(format!("{scheme}{target}"));
                }
            }
        }
    }
    None
}

/// Package-relative `file:` tarballs in `pnpm-lock.yaml` resolutions.
fn tarball_dependencies(lockfile: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in lockfile.lines() {
        let Some(rest) = line.trim_start().strip_prefix("resolution:") else {
            continue;
        };
        let Some(fields) = rest
            .trim()
            .strip_prefix('{')
            .and_then(|r| r.strip_suffix('}'))
        else {
            continue;
        };
        for part in fields.split(',') {
            if let Some((key, value)) = part.split_once(':') {
                if key.trim() == "tarball" {
                    if let Some(file) = unquote(value.trim()).strip_prefix("file:") {
                        files.push(file.to_owned());
                    }
                }
            }
        }
    }
    files.sort();
    files.dedup();
    files
}

/// Files both `pnpm fetch` and the install open: patches named by
/// `patchedDependencies` and local `file:` tarballs.
fn fetch_reads(
    ctx: &RuleContext,
    settings: &WorkspaceSettings,
    lockfile: &str,
) -> Result<Vec<Artifact>, RuleError> {
    let mut reads = Vec::new();
    for path in settings.map("patchedDependencies").map(|(_, path)| path) {
        reads.push(package_file(ctx, path, "patch")?);
    }
    for path in tarball_dependencies(lockfile) {
        reads.push(package_file(ctx, &path, "local tarball")?);
    }
    reads.sort_by(|a, b| a.path.cmp(&b.path));
    reads.dedup_by(|a, b| a.path == b.path);
    Ok(reads)
}

/// A file pnpm reads during installation, which must lie inside the package.
fn package_file(ctx: &RuleContext, path: &str, what: &str) -> Result<Artifact, RuleError> {
    let rel = member_path(Path::new(""), path)
        .filter(|_| !escapes_package(Path::new(""), path))
        .ok_or_else(|| {
            RuleError::Message(format!(
                "pnpm_workspace: {what} `{path}` is outside the package; the install \
                 cannot read it, so move it into the package"
            ))
        })?;
    if !ctx.package_file_exists(&rel) {
        return Err(RuleError::Message(format!(
            "pnpm_workspace: {what} `{path}` does not exist; pnpm reads it during installation"
        )));
    }
    ctx.source_artifact(&rel)
}

/// Require the lockfile format that every lockfile reader here understands.
fn check_lockfile_version(lockfile: &str) -> Result<(), RuleError> {
    let found = lockfile.lines().find_map(|line| {
        let value = line.strip_prefix("lockfileVersion:")?;
        Some(unquote(value.split(" #").next().unwrap_or("").trim()).to_owned())
    });
    match found.as_deref() {
        Some(LOCKFILE_VERSION) => Ok(()),
        found => Err(RuleError::Message(format!(
            "pnpm_workspace: pnpm-lock.yaml has lockfileVersion {}; only version \
             {LOCKFILE_VERSION} (written by pnpm 9 to 11) is supported. Regenerate it with \
             the pnpm 11 toolchain: `pnpm install --lockfile-only`",
            found.map_or_else(|| "missing".to_owned(), |v| format!("{v:?}"))
        ))),
    }
}

/// Refuse dependency builds the workspace approved, unless the BUILD target
/// confirms that they may be skipped. Every install passes `--ignore-scripts`.
fn check_dependency_builds(
    settings: &WorkspaceSettings,
    skipped: &[String],
) -> Result<(), RuleError> {
    let mut approved: Vec<String> = settings
        .map("allowBuilds")
        .filter(|(_, allowed)| *allowed == "true")
        .map(|(name, _)| name.to_owned())
        .collect();
    if settings.scalar("dangerouslyAllowAllBuilds") == Some("true") {
        approved.push("*".to_owned());
    }
    let missing: Vec<&str> = approved
        .iter()
        .map(String::as_str)
        .filter(|name| !skipped.iter().any(|s| s == "*" || s == name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let shown = missing
        .iter()
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(RuleError::Message(format!(
        "pnpm_workspace: pnpm-workspace.yaml approves lifecycle builds ({}) that Anneal \
         never runs: every install uses `--ignore-scripts`. Model the build as a declared \
         script, or confirm the packages work unbuilt with \
         `skip_dependency_builds = [{shown}]`",
        missing.join(", ")
    )))
}

/// A scalar, mapping or sequence value of a top-level setting.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SettingValue {
    Scalar(String),
    Map(Vec<(String, String)>),
    List(Vec<String>),
}

/// The top-level settings of `pnpm-workspace.yaml` that decide what an
/// install reads and where it writes. Reads the block and flow forms pnpm
/// writes; values nested more deeply than one level are ignored.
#[derive(Debug, Default)]
struct WorkspaceSettings {
    entries: BTreeMap<String, SettingValue>,
}

impl WorkspaceSettings {
    fn parse(text: &str) -> Self {
        type Open = Option<(String, Option<usize>, SettingValue)>;
        fn close(entries: &mut BTreeMap<String, SettingValue>, open: &mut Open) {
            if let Some((key, _, value)) = open.take() {
                entries.insert(key, value);
            }
        }
        let mut entries = BTreeMap::new();
        let mut open: Open = None;
        for raw in text.lines() {
            let line = strip_comment(raw);
            if line.trim().is_empty() {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            if indent == 0 {
                close(&mut entries, &mut open);
                if line.starts_with(['-', '#']) {
                    continue;
                }
                let Some((key, value)) = split_entry(line) else {
                    continue;
                };
                let value = value.trim();
                if value.is_empty() {
                    open = Some((key, None, SettingValue::Map(Vec::new())));
                } else {
                    entries.insert(key, parse_flow(value));
                }
                continue;
            }
            let Some((_, child_indent, value)) = open.as_mut() else {
                continue;
            };
            if *child_indent.get_or_insert(indent) != indent {
                continue;
            }
            let item = line.trim();
            if let Some(rest) = item.strip_prefix('-') {
                if let SettingValue::Map(map) = value {
                    if map.is_empty() {
                        *value = SettingValue::List(Vec::new());
                    }
                }
                if let SettingValue::List(list) = value {
                    list.push(unquote(rest.trim()).to_owned());
                }
            } else if let (SettingValue::Map(map), Some((key, val))) = (value, split_entry(item)) {
                map.push((key, unquote(val.trim()).to_owned()));
            }
        }
        close(&mut entries, &mut open);
        WorkspaceSettings { entries }
    }

    fn scalar(&self, key: &str) -> Option<&str> {
        match self.entries.get(key)? {
            SettingValue::Scalar(value) => Some(value),
            _ => None,
        }
    }

    fn map(&self, key: &str) -> impl Iterator<Item = (&str, &str)> {
        let entries = match self.entries.get(key) {
            Some(SettingValue::Map(map)) => map.as_slice(),
            _ => &[],
        };
        entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    fn is_empty(&self, key: &str) -> bool {
        match self.entries.get(key) {
            None => true,
            Some(SettingValue::Scalar(v)) => matches!(v.as_str(), "" | "null" | "~"),
            Some(SettingValue::Map(map)) => map.is_empty(),
            Some(SettingValue::List(list)) => list.is_empty(),
        }
    }

    /// The pnpmfiles a frozen install loads: `pnpmfile` when set, otherwise
    /// `.pnpmfile.cjs` when it exists. `ignorePnpmfile: true` loads none.
    fn pnpmfiles(&self, exists: impl Fn(&Path) -> bool) -> Vec<String> {
        if self.scalar("ignorePnpmfile") == Some("true") {
            return Vec::new();
        }
        match self.entries.get("pnpmfile") {
            Some(SettingValue::Scalar(path)) if !path.is_empty() => vec![path.clone()],
            Some(SettingValue::List(paths)) => paths.clone(),
            _ if exists(Path::new(".pnpmfile.cjs")) => vec![".pnpmfile.cjs".to_owned()],
            _ => Vec::new(),
        }
    }
}

/// Drop a trailing ` # comment` that is not inside quotes.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut prev = ' ';
    for (at, c) in line.char_indices() {
        match (quote, c) {
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (None, '#') if prev == ' ' || prev == '\t' || at == 0 => return &line[..at],
            _ => {}
        }
        prev = c;
    }
    line
}

/// Split `key: value` at the first colon outside a quoted key.
fn split_entry(line: &str) -> Option<(String, &str)> {
    let line = line.trim_start();
    let (key, rest) = match line.chars().next()? {
        q @ ('\'' | '"') => {
            let end = line[1..].find(q)? + 1;
            (
                &line[1..end],
                line[end + 1..].trim_start().strip_prefix(':')?,
            )
        }
        _ => {
            let at = line
                .find(": ")
                .or_else(|| line.ends_with(':').then(|| line.len() - 1))?;
            (line[..at].trim_end(), &line[at + 1..])
        }
    };
    Some((key.to_owned(), rest))
}

/// A scalar, or a single-line `{a: b}` / `[a, b]` flow collection.
fn parse_flow(value: &str) -> SettingValue {
    if let Some(inner) = value.strip_prefix('{').and_then(|v| v.strip_suffix('}')) {
        return SettingValue::Map(
            inner
                .split(',')
                .filter_map(|part| {
                    let (key, val) = split_entry(part.trim())?;
                    Some((key, unquote(val.trim()).to_owned()))
                })
                .collect(),
        );
    }
    if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        return SettingValue::List(
            inner
                .split(',')
                .map(|item| unquote(item.trim()).to_owned())
                .filter(|item| !item.is_empty())
                .collect(),
        );
    }
    SettingValue::Scalar(unquote(value).to_owned())
}

/// Name a `pnpm-workspace.yaml` setting this rule cannot honor.
///
/// Scripts only receive the package's `node_modules` directories. A global
/// virtual store, a virtual store outside `node_modules`, a renamed modules
/// directory and Plug'n'Play (`.pnp.cjs`) would leave them with dangling
/// links. Per-package lockfiles and config dependencies need files or
/// downloads the offline install never receives. pnpm 11 reads these only
/// from this file, never from `.npmrc`.
fn unsupported_layout(settings: &WorkspaceSettings) -> Option<String> {
    let modules = "scripts only receive the package's `node_modules` directories";
    if settings.scalar("enableGlobalVirtualStore") == Some("true") {
        return Some(format!("sets `enableGlobalVirtualStore: true`; {modules}"));
    }
    if let Some(value) = settings.scalar("virtualStoreDir") {
        if !inside_modules(value) {
            return Some(format!("sets `virtualStoreDir: {value}`; {modules}"));
        }
    }
    if let Some(value) = settings.scalar("modulesDir") {
        if value != "node_modules" {
            return Some(format!("sets `modulesDir: {value}`; {modules}"));
        }
    }
    if settings.scalar("nodeLinker") == Some("pnp") {
        return Some(format!("sets `nodeLinker: pnp`; {modules}"));
    }
    if settings.scalar("sharedWorkspaceLockfile") == Some("false") {
        return Some(
            "sets `sharedWorkspaceLockfile: false`; the install reads only the root \
             pnpm-lock.yaml"
                .to_owned(),
        );
    }
    if !settings.is_empty("configDependencies") {
        return Some(
            "declares `configDependencies`, which pnpm downloads before installing; the \
             install is offline"
                .to_owned(),
        );
    }
    None
}

/// Whether a package-relative path stays inside the root `node_modules`.
fn inside_modules(value: &str) -> bool {
    use std::path::Component;
    let mut parts = Path::new(value)
        .components()
        .filter(|c| *c != Component::CurDir);
    parts.next() == Some(Component::Normal("node_modules".as_ref()))
        && parts.clone().next().is_some()
        && parts.all(|c| matches!(c, Component::Normal(_)))
}

/// Whether `target`, resolved lexically against `base`, leaves the package.
fn escapes_package(base: &Path, target: &str) -> bool {
    use std::path::Component;
    if target.starts_with(['/', '~', '\\']) || target.contains("://") {
        return true;
    }
    let mut depth = 0usize;
    for part in base.join(target).components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return true,
        }
    }
    false
}

/// Derive the `pnpm-node-modules` state shard.
///
/// A portable installation is keyed only by what pnpm reads, so matching
/// checkouts share one snapshot. Every install rewrites pnpm's references to
/// its own directory before saving (see [`PORTABLE_MODULES`]). An install that
/// links outside the package keeps the canonical checkout in its key.
fn modules_state_shard<'a>(
    toolchain: &Toolchain,
    runtime: &Toolchain,
    lockfile: Digest,
    install_inputs: impl Iterator<Item = &'a Artifact>,
    portable: bool,
    ctx: &RuleContext,
) -> Result<Vec<String>, RuleError> {
    let mut shard = if portable {
        vec!["portable-install-v2".to_owned()]
    } else {
        // A relative --workspace-root such as "." can refer to a different
        // checkout in each process sharing the same store.
        let root = ctx.workspace_root();
        let checkout = root.canonicalize().map_err(|e| {
            RuleError::Message(format!(
                "pnpm_workspace: resolving workspace root `{}`: {e}",
                root.display()
            ))
        })?;
        vec![
            "checkout-install-v2".to_owned(),
            Digest::of(checkout.as_os_str().as_encoded_bytes()).to_hex(),
        ]
    };
    shard.extend([
        toolchain.identity().to_owned(),
        runtime.identity().to_owned(),
        lockfile.to_hex(),
        ctx.config().platform().target_triple().to_owned(),
    ]);
    for manifest in install_inputs {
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

// pnpm writes the install directory into `.modules.yaml`, its workspace
// state cache and the `NODE_PATH` lines of `.bin` shell shims. Everything
// else is relative symlinks and verified package files. Rewrite those few
// references so a snapshot restored into any sandbox resolves inside it:
// shims use `$basedir` and the declared shell, `.modules.yaml` loses its
// timestamp and the cache is dropped (Anneal disables the check that reads
// it). Every install fails if its virtual store is outside `node_modules`,
// because scripts would restore links into a directory nobody saved. A
// shared install then refuses to save a snapshot that still names this
// directory or links outside it, instead of leaking one checkout's tree
// into another. Package contents are not scanned.
const PORTABLE_MODULES: &str = r##"
const fs = require('node:fs');
const path = require('node:path');
const [shell, shared, ...modules] = process.argv.slice(2);
if (!path.isAbsolute(shell)) throw Error('missing declared shell');
const root = process.cwd();
const roots = [...new Set([root, fs.realpathSync(root), process.env.PWD])]
  .filter((dir) => dir && path.isAbsolute(dir) && dir !== '/')
  .sort((a, b) => b.length - a.length);
const relocate = (text, to) => roots.reduce((t, dir) => t.split(dir + '/').join(to), text);
const reject = (file, why) => {
  throw Error(`pnpm_workspace: ${path.relative(root, file)} ${why}; ` +
    'this installation depends on its checkout and cannot be shared');
};
const replace = (file, text) => {
  const mode = fs.statSync(file).mode & 0o777;
  fs.unlinkSync(file);
  fs.writeFileSync(file, text, { mode, flag: 'wx' });
};

fs.rmSync(path.join('node_modules', '.pnpm-workspace-state-v1.json'), { force: true });
const state = path.join('node_modules', '.modules.yaml');
if (fs.lstatSync(state, { throwIfNoEntry: false })?.isFile()) {
  const raw = fs.readFileSync(state, 'utf8');
  let store;
  try { store = JSON.parse(raw).virtualStoreDir; } catch {
    store = /^virtualStoreDir: *(.*?) *$/m.exec(raw)?.[1]?.replace(/^(['"])(.*)\1$/, '$2');
  }
  if (typeof store === 'string' && store) {
    const real = path.resolve('node_modules', store);
    if (!roots.some((dir) => real.startsWith(path.join(dir, 'node_modules') + path.sep))) {
      throw Error(`pnpm_workspace: virtual store ${store} is outside node_modules; ` +
        'scripts only receive node_modules, so this layout is unsupported');
    }
  }
  let text = relocate(raw, '');
  try {
    const doc = JSON.parse(text);
    delete doc.prunedAt;
    text = JSON.stringify(doc, null, 2) + '\n';
  } catch {
    text = text.split('\n').filter((line) => !line.startsWith('prunedAt:')).join('\n');
  }
  if (text !== raw) replace(state, text);
}

const stores = ['.pnpm-store', '.anneal-npm'].map((d) => path.join(root, d) + path.sep);
const header = '#!/bin/sh\n';
function visit(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const file = path.join(dir, entry.name);
    if (entry.isSymbolicLink()) {
      const target = fs.readlinkSync(file);
      const resolved = path.resolve(dir, target);
      if (shared === '1' && (path.isAbsolute(target) || !resolved.startsWith(root + path.sep) ||
          stores.some((d) => resolved.startsWith(d)))) {
        reject(file, `links to ${target}`);
      }
    } else if (entry.isDirectory()) {
      // Package contents come from verified archives; only nested modules are pnpm's.
      if (!fs.existsSync(path.join(file, 'package.json'))) visit(file);
      else if (fs.lstatSync(path.join(file, 'node_modules'), { throwIfNoEntry: false })?.isDirectory()) {
        visit(path.join(file, 'node_modules'));
      }
    } else if (entry.isFile()) {
      let text = fs.readFileSync(file, 'utf8');
      if (path.basename(dir) === '.bin' && text.startsWith(header)) {
        const next = '#!' + shell + '\n' +
          relocate(text.slice(header.length), '$basedir/' + path.relative(dir, root) + '/');
        if (next !== text) replace(file, (text = next));
      }
      if (shared === '1' && roots.some((r) => text.includes(r))) reject(file, `records ${root}`);
    }
  }
}
for (const dir of modules) {
  if (fs.lstatSync(dir, { throwIfNoEntry: false })?.isDirectory()) visit(path.resolve(dir));
}
"##;

// pnpm 11 obeys `packageManager` by downloading the pinned pnpm, which an
// offline sandbox cannot. Read the toolchain's own version from its package
// (running pnpm would already switch versions) and fail with the fix instead.
// Every rewrite here assumes pnpm 11's store layout and lockfile 9.0.
const PNPM_PREFLIGHT: &str = r##"
const fs = require('node:fs');
const path = require('node:path');
const fail = (why) => { console.error(`pnpm_workspace: ${why}`); process.exit(1); };
let version;
for (let dir = path.dirname(fs.realpathSync(process.argv[2])), i = 0; !version && i < 4; i++) {
  try {
    const pkg = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
    if (['pnpm', '@pnpm/exe'].includes(pkg.name)) version = pkg.version;
  } catch {}
  dir = path.dirname(dir);
}
if (typeof version !== 'string') fail(`cannot read the pnpm version of ${process.argv[2]}`);
if (version.split('.')[0] !== '11') {
  fail(`the node toolchain supplies pnpm ${version}; only pnpm 11 is supported`);
}
// The shared store seed is intentionally independent of the package
// manifest. Validate its toolchain here and the project pin at install.
const pin = fs.existsSync('package.json')
  ? JSON.parse(fs.readFileSync('package.json', 'utf8')).packageManager
  : undefined;
if (typeof pin === 'string') {
  const at = pin.indexOf('@', 1);
  const name = at < 0 ? pin : pin.slice(0, at);
  const wanted = at < 0 ? '' : pin.slice(at + 1).split('+')[0];
  if (name !== 'pnpm') fail(`package.json sets packageManager ${pin}, but this is a pnpm workspace`);
  if (/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(wanted) && wanted !== version) {
    fail(`package.json pins pnpm@${wanted} but the node toolchain supplies pnpm@${version}. ` +
      'pnpm would download the pinned version, which the offline sandbox cannot. ' +
      'Align the toolchain with packageManager, or update packageManager');
  }
}
"##;

/// The preflight shell step shared by the store seed and the install.
fn preflight_step() -> String {
    format!(
        "node - \"$(command -v pnpm)\" <<'ANNEAL_PREFLIGHT_EOF'\n{PNPM_PREFLIGHT}ANNEAL_PREFLIGHT_EOF\n"
    )
}

fn install_command(seeded: bool, portable: bool, modules: &[PathBuf]) -> Vec<String> {
    // A warm sandbox still holds the previous install. The executor restages
    // the declared seed as a private writable store, so only an unseeded
    // store, which pnpm created itself, is reset along with `node_modules`.
    let store = if seeded { "" } else { STORE_DIR };
    let shared = if portable { "1" } else { "0" };
    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        format!(
            "set -eu\n{preflight}node - {store} \"$@\" <<'ANNEAL_RESET_EOF'\n\
             const fs = require('node:fs');\n\
             for (const dir of process.argv.slice(2)) if (dir) fs.rmSync(dir, {{ recursive: true, force: true }});\n\
             ANNEAL_RESET_EOF\n\
             node \"$(command -v pnpm)\" install --offline \
             --frozen-lockfile --ignore-scripts --store-dir={STORE_DIR}\n\
             node - \"$(command -v sh)\" {shared} \"$@\" <<'ANNEAL_PORTABLE_EOF'\
             {PORTABLE_MODULES}ANNEAL_PORTABLE_EOF\n",
            preflight = preflight_step(),
        ),
        "pnpm-install".to_owned(),
    ];
    argv.extend(
        modules
            .iter()
            .map(|path| path.to_string_lossy().into_owned()),
    );
    argv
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
         {preflight}\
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
         {fetch}",
        fetch = r#"cat > .anneal-seed-clock.cjs <<'ANNEAL_CLOCK_EOF'
// pnpm 11's fetch workers persist Date.now() as checkedAt. Zero makes
// restored files eligible for rechecking, including on a newer host.
if (!require('node:worker_threads').isMainThread) Date.now = () => 0;
ANNEAL_CLOCK_EOF
node --require ./.anneal-seed-clock.cjs "$(command -v pnpm)" fetch --offline --ignore-scripts --store-dir=@STORE@
node - <<'ANNEAL_INDEX_EOF'
// SQLite page layout depends on parallel extraction order. Repack the
// WITHOUT ROWID index in primary key order after all writers have exited.
const fs = require('node:fs');
const index = '@STORE@/v11/index.db';
if (fs.existsSync(index)) {
  const { DatabaseSync } = require('node:sqlite');
  const db = new DatabaseSync(index);
  db.exec("VACUUM INTO '.anneal-seed.db'");
  db.close();
  fs.renameSync('.anneal-seed.db', index);
}
ANNEAL_INDEX_EOF
"#.replace("@STORE@", STORE_DIR),
        preflight = preflight_step(),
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

    #[test]
    fn every_install_relocates_pnpm_paths_but_only_shared_installs_reject_leftovers() {
        let modules = [
            PathBuf::from("node_modules"),
            PathBuf::from("pkg/node_modules"),
        ];
        let shared = install_command(true, true, &modules);
        let private = install_command(true, false, &modules);
        for argv in [&shared, &private] {
            assert!(argv[2].contains("ANNEAL_RESET_EOF"));
            assert!(argv[2].contains("ANNEAL_PORTABLE_EOF"));
            assert!(argv[2].contains("'$basedir/'"));
            assert!(argv[2].contains("is outside node_modules"));
            // The executor stages the seeded store; the command never copies or resets it.
            assert!(argv[2].starts_with("set -eu\nnode - \"$(command -v pnpm)\""));
            assert!(argv[2].contains("ANNEAL_PREFLIGHT_EOF\nnode -  \"$@\""));
            assert!(!argv[2].contains("cpSync") && !argv[2].contains("chmod"));
            assert_eq!(argv[4..], ["node_modules", "pkg/node_modules"]);
        }
        assert!(shared[2].contains(r#""$(command -v sh)" 1 "$@""#));
        assert!(private[2].contains(r#""$(command -v sh)" 0 "$@""#));
        // Without a seed, pnpm creates its own store, which a warm rerun resets.
        assert!(install_command(false, true, &modules)[2]
            .contains(&format!("ANNEAL_PREFLIGHT_EOF\nnode - {STORE_DIR} \"$@\"")));
    }

    #[test]
    fn finds_directory_dependencies_and_member_bins() {
        let lock = "packages:\n\n  x@file:vendor/x:\n    resolution: {directory: vendor/x, type: directory}\n\n  \
                    y@file:../y:\n    resolution: {type: directory, directory: '../y'}\n\n  \
                    tiny@1.0.0:\n    resolution: {integrity: sha512-AA==, tarball: file:tiny.tgz}\n";
        assert_eq!(directory_dependencies(lock), ["../y", "vendor/x"]);
        let member = Path::new("packages/tool");
        assert_eq!(
            member_path(member, "./bin/tool.js"),
            Some(PathBuf::from("packages/tool/bin/tool.js"))
        );
        for bad in ["../other/bin.js", "/usr/bin/env", ".", ""] {
            assert_eq!(member_path(member, bad), None, "{bad}");
        }
    }

    #[test]
    fn layouts_that_move_packages_out_of_node_modules_are_rejected() {
        for ok in [
            "packages:\n  - packages/*\n",
            "virtualStoreDir: node_modules/.pnpm\n",
            "virtualStoreDir: './node_modules/.vs' # comment\n",
            "enableGlobalVirtualStore: false\nmodulesDir: node_modules\n",
            "nodeLinker: hoisted\n",
            "nodeLinker: isolated\n",
            "catalog:\n  virtualStoreDir: ../x\n",
            "sharedWorkspaceLockfile: true\nconfigDependencies: {}\n",
            "# nodeLinker: pnp\n",
        ] {
            assert_eq!(
                unsupported_layout(&WorkspaceSettings::parse(ok)),
                None,
                "{ok}"
            );
        }
        for (bad, why) in [
            (
                "enableGlobalVirtualStore: true\n",
                "enableGlobalVirtualStore",
            ),
            (
                "'enableGlobalVirtualStore': 'true'\n",
                "enableGlobalVirtualStore",
            ),
            ("virtualStoreDir: .vs\n", "virtualStoreDir: .vs"),
            ("virtualStoreDir: ../vstore\n", "virtualStoreDir: ../vstore"),
            ("virtualStoreDir: node_modules/../.vs\n", "virtualStoreDir"),
            ("virtualStoreDir: node_modules\n", "virtualStoreDir"),
            ("virtualStoreDir: /tmp/vs\n", "virtualStoreDir"),
            ("modulesDir: deps\n", "modulesDir: deps"),
            ("nodeLinker: pnp\n", "nodeLinker: pnp"),
            ("nodeLinker: 'pnp' # yarn style\n", "nodeLinker: pnp"),
            (
                "sharedWorkspaceLockfile: false\n",
                "sharedWorkspaceLockfile",
            ),
            (
                "configDependencies:\n  my-config: 1.0.0+sha512-AA==\n",
                "configDependencies",
            ),
            ("configDependencies: {a: '1.0.0'}\n", "configDependencies"),
        ] {
            let found = unsupported_layout(&WorkspaceSettings::parse(bad)).unwrap_or_default();
            assert!(found.contains(why), "{bad}: {found}");
        }
    }

    #[test]
    fn only_references_outside_the_package_keep_an_install_in_its_checkout() {
        let lock = |importers: &str, packages: &str| {
            format!(
                "lockfileVersion: '9.0'\n\nimporters:\n\n{importers}\npackages:\n\n{packages}\n\
                 snapshots:\n\n  tiny@1.0.0: {{}}\n"
            )
        };
        let app = |version: &str| {
            format!(
                "  .:\n    dependencies:\n      app:\n        specifier: workspace:*\n        \
                 version: link:packages/app\n\n  packages/app:\n    dependencies:\n      \
                 dep:\n        specifier: {version}\n        version: {version}\n"
            )
        };
        let tiny = "  tiny@1.0.0:\n    resolution: {integrity: sha512-AA==}\n";
        for inside in [
            lock(&app("1.0.0"), tiny),
            lock(&app("link:../lib"), tiny),
            lock(&app("file:./vendor/x"), tiny),
            lock(
                &app("file:vendor/x"),
                "  dep@file:vendor/x:\n    resolution: {directory: vendor/x, type: directory}\n",
            ),
        ] {
            assert_eq!(checkout_dependent_reference(&inside), None, "{inside}");
        }
        for (outside, reference) in [
            (lock(&app("link:../../../sibling"), tiny), "link:../../../sibling"),
            (lock(&app("link:/opt/lib"), tiny), "link:/opt/lib"),
            (
                lock(
                    &app("1.0.0"),
                    "  dep@1.0.0:\n    resolution: {integrity: sha512-AA==, tarball: file:../dep.tgz}\n",
                ),
                "file:../dep.tgz",
            ),
            (
                lock(
                    &app("file:../x"),
                    "  '@s/dep@file:../x':\n    resolution: {directory: ../x, type: directory}\n",
                ),
                "file:../x",
            ),
        ] {
            assert_eq!(
                checkout_dependent_reference(&outside).as_deref(),
                Some(reference),
                "{outside}"
            );
        }
    }

    #[test]
    fn workspace_settings_read_block_and_flow_forms() {
        let settings = WorkspaceSettings::parse(
            "packages:\n  - packages/*\n  - 'apps/*' # apps\n\
             patchedDependencies:\n  is-number@7.0.0: patches/is-number@7.0.0.patch\n  \
             '@scope/pkg@1.0.0': \"patches/@scope__pkg@1.0.0.patch\"\n    nested: ignored\n\
             allowBuilds: {esbuild: true, sharp: false}\n\
             pnpmfile: [hooks/a.cjs, 'hooks/b.cjs']\n\
             ignorePnpmfile: false\n\
             catalog:\n  react: ^19\n",
        );
        assert_eq!(
            settings.entries["packages"],
            SettingValue::List(vec!["packages/*".into(), "apps/*".into()])
        );
        assert_eq!(
            settings.map("patchedDependencies").collect::<Vec<_>>(),
            [
                ("is-number@7.0.0", "patches/is-number@7.0.0.patch"),
                ("@scope/pkg@1.0.0", "patches/@scope__pkg@1.0.0.patch"),
            ]
        );
        assert_eq!(
            settings.map("allowBuilds").collect::<Vec<_>>(),
            [("esbuild", "true"), ("sharp", "false")]
        );
        assert_eq!(settings.pnpmfiles(|_| true), ["hooks/a.cjs", "hooks/b.cjs"]);
        assert_eq!(settings.scalar("ignorePnpmfile"), Some("false"));
        let default = WorkspaceSettings::parse("packages:\n  - a\n");
        assert_eq!(default.pnpmfiles(|_| true), [".pnpmfile.cjs"]);
        assert!(default.pnpmfiles(|_| false).is_empty());
        let ignored = WorkspaceSettings::parse("ignorePnpmfile: true\npnpmfile: x.cjs\n");
        assert!(ignored.pnpmfiles(|_| true).is_empty());
    }

    #[test]
    fn approved_dependency_builds_need_an_explicit_skip() {
        let none = WorkspaceSettings::parse("allowBuilds:\n  esbuild: false\n");
        assert!(check_dependency_builds(&none, &[]).is_ok());
        let approved = WorkspaceSettings::parse("allowBuilds:\n  esbuild: true\n  sharp: true\n");
        let err = check_dependency_builds(&approved, &["esbuild".into()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("sharp") && !err.contains("esbuild,"), "{err}");
        assert!(
            err.contains("skip_dependency_builds = [\"sharp\"]"),
            "{err}"
        );
        assert!(check_dependency_builds(&approved, &["esbuild".into(), "sharp".into()]).is_ok());
        let all = WorkspaceSettings::parse("dangerouslyAllowAllBuilds: true\n");
        assert!(check_dependency_builds(&all, &["esbuild".into()]).is_err());
        assert!(check_dependency_builds(&all, &["*".into()]).is_ok());
    }

    #[test]
    fn only_lockfile_version_nine_is_accepted() {
        for ok in [
            "lockfileVersion: '9.0'\n",
            "lockfileVersion: \"9.0\"\nsettings: {}\n",
            "lockfileVersion: 9.0 # pnpm 11\n",
        ] {
            assert!(check_lockfile_version(ok).is_ok(), "{ok}");
        }
        for bad in [
            "lockfileVersion: '6.0'\n",
            "lockfileVersion: 5.4\n",
            "importers: {}\n",
            "",
        ] {
            let err = check_lockfile_version(bad).unwrap_err().to_string();
            assert!(err.contains("only version 9.0"), "{bad}: {err}");
        }
    }

    #[test]
    fn local_tarballs_are_read_from_lockfile_resolutions() {
        let lock = "packages:\n\n  a@file:vendor/a.tgz:\n    resolution: {integrity: sha512-AA==, tarball: file:vendor/a.tgz}\n\n  \
                    b@1.0.0:\n    resolution: {integrity: sha512-AA==, tarball: https://x.example/b.tgz}\n\n  \
                    c@file:../c.tgz:\n    resolution: {integrity: sha512-AA==, tarball: 'file:../c.tgz'}\n";
        assert_eq!(tarball_dependencies(lock), ["../c.tgz", "vendor/a.tgz"]);
    }

    #[test]
    fn preflight_reads_the_toolchain_version_and_packagemanager_pin() {
        let step = preflight_step();
        assert!(step.contains("only pnpm 11 is supported"));
        assert!(step.contains("packageManager"));
        assert!(step.contains(r"/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/"));
        // The seed runs the same check before `pnpm fetch`.
        let seed = seed_command(&[]);
        assert!(seed[2].starts_with(&format!("set -eu\n{step}")));
    }
}
