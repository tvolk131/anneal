//! A locked `uv` Python workspace with hash-pinned wheel dependencies.
//!
//! External registry wheels pinned in `uv.lock` are downloaded through Anneal's
//! native SHA-256 fixed-output fetcher (`CachePolicy::FixedOutput`). A dedicated
//! offline `env` action builds a relocatable `.venv` tree cached locally
//! (`local_extraction`), which `check`, `generate`, `build`, and `test` actions
//! reuse without re-syncing on source edits or touching the network. Sibling or
//! cross-package targets can also reuse an existing target's `[env]` tree via
//! `venv = "//pkg:env"`.

mod uv_lock;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ActionBuilder, ArtifactKind, CachePolicy, InputSource, QuerySpec};

use crate::providers::{resolve_routed_deps, route_data_inputs};
use crate::rules::validate_user_env;
use crate::toolchain::{resolve_executable, resolve_toolchain_env};
use crate::{
    Analysis, Artifact, ArtifactSource, AttrSchema, AttrType, FileSet, ProviderSet, Rule,
    RuleContext, RuleError,
};

use self::uv_lock::{
    parse_uv_lock, parse_uv_sync_plan, select_registry_wheels, PythonTarget, SelectedWheel,
};

const DRIVER_PY: &str = include_str!("python_workspace.py");

const PROBE_PYTHON: &str = r#"import json, platform, sys, sysconfig
print(json.dumps({
    "major": sys.version_info.major,
    "minor": sys.version_info.minor,
    "impl": sys.implementation.name,
    "sys_platform": sys.platform,
    "machine": platform.machine(),
    "mac_ver": platform.mac_ver()[0],
    "libc_ver": list(platform.libc_ver()),
    "host_gnu_type": sysconfig.get_config_var("HOST_GNU_TYPE") or "",
    "gil_disabled": bool(sysconfig.get_config_var("Py_GIL_DISABLED")),
}))"#;

const RESERVED_DIRS: &[&str] = &[".venv", ".anneal-python", ".anneal-services", "dist"];

pub struct PythonWorkspace;

impl Rule for PythonWorkspace {
    fn kind(&self) -> &'static str {
        "python_workspace"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        const SCHEMA: &[AttrSchema] = &[
            AttrSchema::optional("src", AttrType::Label),
            AttrSchema::optional("subdir", AttrType::String),
            AttrSchema::required("srcs", AttrType::StringList),
            AttrSchema::optional("deps", AttrType::LabelOrMap),
            AttrSchema::optional("venv", AttrType::Label),
            AttrSchema::optional("test", AttrType::StringList),
            AttrSchema::optional("writable_test_srcs", AttrType::StringList),
            AttrSchema::optional("services", AttrType::LabelList),
            AttrSchema::optional("test_network", AttrType::String),
            AttrSchema::optional("wheel", AttrType::String),
            AttrSchema::optional("generate", AttrType::StringList),
            AttrSchema::optional("outs", AttrType::StringList),
            AttrSchema::optional("out_dirs", AttrType::StringList),
            AttrSchema::optional("env", AttrType::Dict),
            AttrSchema::optional("deterministic", AttrType::Bool),
        ];
        SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let attrs = ctx.attrs();
        let test = attrs.string_list_opt("test")?;
        if attrs.get("test").is_some() && (test.is_empty() || test[0].is_empty()) {
            return Err(RuleError::Message(
                "python_workspace: test must supply Python arguments, e.g. [\"-m\", \"pytest\", \"-q\"]"
                    .into(),
            ));
        }

        let wheel = attrs.string_opt("wheel")?;
        if let Some(name) = wheel {
            if !name.ends_with(".whl") || Path::new(name).file_name() != Some(name.as_ref()) {
                return Err(RuleError::Message(
                    "python_workspace: wheel must be a .whl filename without a directory".into(),
                ));
            }
        }

        let generate = attrs.string_list_opt("generate")?;
        let has_generate = attrs.get("generate").is_some();
        if has_generate && (generate.is_empty() || generate[0].is_empty()) {
            return Err(RuleError::Message(
                "python_workspace: generate must supply Python arguments, e.g. [\"-c\", \"...\"]"
                    .into(),
            ));
        }
        let outs = attrs.string_list_opt("outs")?;
        let out_dirs = attrs.string_list_opt("out_dirs")?;
        if has_generate && outs.is_empty() && out_dirs.is_empty() {
            return Err(RuleError::Message(
                "python_workspace: generate requires at least one output in `outs` or `out_dirs`"
                    .into(),
            ));
        }
        if !has_generate && (!outs.is_empty() || !out_dirs.is_empty()) {
            return Err(RuleError::Message(
                "python_workspace: `outs` and `out_dirs` require `generate`".into(),
            ));
        }
        if has_generate && wheel.is_some() {
            return Err(RuleError::Message(
                "python_workspace: cannot set both `wheel` and `generate` on the same target; \
                 use separate targets (they can share an environment via `venv`)"
                    .into(),
            ));
        }

        let user_env = attrs.string_map_opt("env")?;
        validate_user_env("python_workspace", &user_env)?;
        validate_python_user_env(&user_env)?;

        let service_graph =
            crate::service::resolve_service_graph(ctx, "services", "python_workspace")?;
        if service_graph.is_some() && test.is_empty() {
            return Err(RuleError::Message(
                "python_workspace: `services` requires `test`".into(),
            ));
        }
        let loopback = crate::service::test_loopback(ctx, "python_workspace")?;
        if loopback && test.is_empty() {
            return Err(RuleError::Message(
                "python_workspace: `test_network` requires `test`".into(),
            ));
        }

        let shared_venv = if attrs.get("venv").is_some() {
            Some(resolve_shared_venv(ctx, attrs.label("venv")?)?)
        } else {
            None
        };

        let mut inputs = Vec::new();
        let uv_lock = if shared_venv.is_none() {
            inputs.push(ctx.source_artifact(Path::new("pyproject.toml"))?);
            inputs.push(ctx.source_artifact(Path::new("uv.lock"))?);
            let lock_text = ctx.read_package_file(Path::new("uv.lock"))?;
            Some(parse_uv_lock(&lock_text)?)
        } else {
            if wheel.is_some() {
                inputs.push(ctx.source_artifact(Path::new("pyproject.toml"))?);
                if ctx.package_file_exists(Path::new("uv.lock")) {
                    inputs.push(ctx.source_artifact(Path::new("uv.lock"))?);
                }
            }
            None
        };

        // Only explicitly listed source files can have a private writable
        // copy in the test sandbox. Never promote a dependency or manifest.
        let srcs = attrs.string_list("srcs")?;
        let mut writable = BTreeMap::new();
        let requested: BTreeSet<_> = attrs
            .string_list_opt("writable_test_srcs")?
            .iter()
            .collect();
        for src in srcs {
            let artifact = ctx.source_artifact(Path::new(src))?;
            if requested.contains(src) {
                if let (ArtifactSource::Source(digest), ArtifactKind::File) =
                    (&artifact.source, artifact.kind)
                {
                    writable.insert(artifact.path.clone(), *digest);
                }
            }
            inputs.push(artifact);
        }
        if requested.len() != writable.len() || (!requested.is_empty() && test.is_empty()) {
            return Err(RuleError::Message(
                "python_workspace: writable_test_srcs requires a test and regular files listed in srcs".into(),
            ));
        }
        if attrs.get("deps").is_some() {
            inputs.extend(resolve_routed_deps(ctx, "deps", self.kind())?);
        }

        // route_data_inputs uses the path as the input key. Reject collisions
        // before a dependency can silently replace a manifest or source.
        let mut seen = BTreeSet::new();
        for input in &inputs {
            let path = &input.path;
            if RESERVED_DIRS.iter().any(|p| path.starts_with(p)) || !seen.insert(path.clone()) {
                return Err(RuleError::Message(format!(
                    "python_workspace: duplicate or reserved input path `{}`",
                    path.display()
                )));
            }
        }

        let validated_outs = validate_outputs(outs, out_dirs, &seen)?;

        let (python, python_bin) = resolve_executable(ctx, "python", "python3")?;
        let (uv, uv_bin) = resolve_executable(ctx, "uv", "uv")?;
        let label = ctx.label();
        // Manylinux extension modules may dynamically link libstdc++. Only
        // propagate the pinned toolchain's search path, never the host's.
        let python_env = resolve_toolchain_env(ctx, "python")?;
        let isolated = |builder| {
            let mut builder = apply_isolation_env(builder);
            for name in ["LD_LIBRARY_PATH", "ANNEAL_PYTHON_ELF_INTERPRETER"] {
                if let Some(path) = python_env.get(name) {
                    builder = builder.env(name, path);
                }
            }
            builder
        };

        let make_driver_action = |phase: &str, name: String, args: &[String]| -> ActionBuilder {
            let mut command = vec![
                python_bin.clone(),
                "-I".into(),
                "-S".into(),
                "-B".into(),
                "-c".into(),
                DRIVER_PY.into(),
                uv_bin.clone(),
                phase.into(),
            ];
            command.extend_from_slice(args);
            isolated(Action::builder(name, command))
                .toolchain(python.clone())
                .toolchain(uv.clone())
                .configured(ctx.config().clone(), [])
        };

        // Files that choose the interpreter or the uv version. Only the
        // environment build reads them, so editing them never reruns consumers.
        let env_settings: Vec<Artifact> = if shared_venv.is_none() {
            [".python-version", "uv.toml"]
                .into_iter()
                .filter(|path| ctx.package_file_exists(Path::new(path)))
                .map(|path| ctx.source_artifact(Path::new(path)))
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };

        // Either reuse an upstream `[env]` tree or fetch locked wheels and build one.
        let (venv_action_id, venv_output_name, venv_output_path, mut own_env_actions) =
            if let Some((action_id, out_name, path)) = shared_venv {
                (action_id, out_name, path, Vec::new())
            } else {
                let uv_lock = uv_lock
                    .as_ref()
                    .expect("uv_lock parsed when venv is omitted");
                let member_manifests = uv_lock.member_manifests();
                let local_path_deps = uv_lock.local_path_deps();

                // Collect only the manifest / local-wheel inputs needed to create `.venv`.
                // Application `.py` files and non-wheel generated data inputs are excluded
                // so editing code or generated data never invalidates the cached `.venv`.
                let mut env_inputs: Vec<&Artifact> = Vec::new();
                for input in &inputs {
                    let is_root_manifest = input.path == Path::new("pyproject.toml")
                        || input.path == Path::new("uv.lock");
                    let is_member_manifest = member_manifests.contains(&input.path)
                        || input.path.file_name() == Some(std::ffi::OsStr::new("pyproject.toml"));
                    let is_local_dep = local_path_deps.contains(&input.path);
                    if is_root_manifest || is_member_manifest || is_local_dep {
                        env_inputs.push(input);
                    }
                }
                env_inputs.extend(&env_settings);

                // Resolve locked external registry wheels (if any).
                let selected_wheels = if uv_lock.has_remote_packages() {
                    let target = resolve_python_target(ctx, &python, &python_bin)?;
                    let planned = plan_uv_sync_packages(
                        ctx,
                        &python,
                        &python_bin,
                        &uv,
                        &uv_bin,
                        &env_inputs,
                        &local_path_deps,
                    )?;
                    select_registry_wheels(uv_lock, &target, planned.as_ref())?
                } else {
                    Vec::new()
                };

                // 1. Fixed-output SHA-256 wheel fetches (native, platform-independent).
                let mut env_actions = Vec::with_capacity(1 + selected_wheels.len());
                let mut wheel_map: BTreeMap<String, String> = BTreeMap::new();
                let mut staged_wheels: Vec<(usize, String, String)> =
                    Vec::with_capacity(selected_wheels.len());
                let mut fetch_actions = Vec::with_capacity(selected_wheels.len());
                for (idx, w) in selected_wheels.iter().enumerate() {
                    let fetch_id = fetch_action_name(label, w, idx);
                    let fetch = Action::builder(fetch_id.clone(), Vec::<String>::new())
                        .output(
                            "whl",
                            format!(
                                ".anneal/fetch/py-{}-{}.whl",
                                label.target(),
                                w.sha256.to_hex()
                            ),
                        )
                        .platform_independent()
                        .fetch(w.url.clone(), w.sha256)
                        .try_build()?;
                    fetch_actions.push(fetch);

                    let staged_rel = format!(".anneal-python/wheels/{idx}/{}", w.filename);
                    wheel_map.insert(w.url.clone(), staged_rel.clone());
                    staged_wheels.push((idx, staged_rel, fetch_id));
                }

                // 2. Relocatable `.venv` builder action (cached locally).
                // Keep the output path target-independent so identical locked
                // environments hit the local extraction cache across differently
                // named targets and worktrees; sibling targets in the same
                // package share one graph action via `venv = "//pkg:target[env]"`.
                let env_id = format!("python_workspace env {label}");
                let venv_out = ".anneal-python/venv".to_owned();
                let mut env_args = vec![venv_out.clone()];
                if !wheel_map.is_empty() {
                    env_args.push(".anneal-python/wheel-map.json".to_owned());
                }
                let mut env_builder = make_driver_action("env", env_id.clone(), &env_args);
                for input in &env_inputs {
                    env_builder = add_env_input(env_builder, input);
                }
                for (idx, staged_rel, fetch_id) in &staged_wheels {
                    env_builder = env_builder.dependency_input(
                        format!("pywheel:{idx}"),
                        staged_rel,
                        fetch_id,
                        "whl",
                    );
                }
                if !wheel_map.is_empty() {
                    let map_bytes = serde_json::to_vec(&wheel_map).map_err(|e| {
                        RuleError::Message(format!("python_workspace: serializing wheel map: {e}"))
                    })?;
                    let map_digest = ctx.put_bytes(&map_bytes)?;
                    env_builder = env_builder.source_input(
                        ".anneal-python/wheel-map.json",
                        ".anneal-python/wheel-map.json",
                        map_digest,
                    );
                }
                let env_action = env_builder
                    .output_tree("venv", &venv_out)
                    .local_extraction()
                    .try_build()?;
                env_actions.push(env_action);
                env_actions.extend(fetch_actions);
                (
                    env_id,
                    "venv".to_owned(),
                    PathBuf::from(venv_out),
                    env_actions,
                )
            };

        let consumer_action = |phase: &str, args: &[String]| -> ActionBuilder {
            let builder =
                make_driver_action(phase, format!("python_workspace {phase} {label}"), args)
                    .dependency_tree_input("venv", ".venv", &venv_action_id, &venv_output_name);
            route_data_inputs(builder, &inputs)
        };

        // 3. Check action: placed at index 0 so advisory input inspection
        //    (`python_inputs::python`) observes all declared `srcs` and `deps`.
        //    The scheduler orders execution by data dependencies (`fetches -> env -> check`).
        let stamp = format!(".anneal-python/{}.ok", label.target());
        let check = consumer_action("check", std::slice::from_ref(&stamp))
            .output("check", &stamp)
            .try_build()?;
        let check_id = check.name().to_owned();

        let mut actions = Vec::with_capacity(1 + own_env_actions.len() + 2);
        actions.push(check);
        actions.append(&mut own_env_actions);

        let mut providers = ProviderSet::default();
        let single_file = |path: PathBuf, action: &str, name: &str, kind: ArtifactKind| FileSet {
            files: vec![Artifact {
                path,
                source: ArtifactSource::Output {
                    action: action.into(),
                    name: name.into(),
                },
                kind,
            }],
        };

        let env_tree = single_file(
            venv_output_path,
            &venv_action_id,
            &venv_output_name,
            ArtifactKind::Tree,
        );
        providers.groups.insert("env".into(), env_tree);

        let checked = single_file(
            PathBuf::from(&stamp),
            &check_id,
            "check",
            ArtifactKind::File,
        );
        providers.groups.insert("check".into(), checked.clone());
        providers.files = Some(checked);

        let deterministic = attrs.bool_opt("deterministic")?.unwrap_or(false);

        if let Some(wheel) = wheel {
            let output = format!("dist/{wheel}");
            let mut build = consumer_action("build", &[])
                .dependency_input(&stamp, &stamp, &check_id, "check")
                .output("wheel", &output);
            if !deterministic {
                build = build.cache_policy(CachePolicy::NonCacheable);
            }
            let build = build.try_build()?;
            let built = single_file(
                PathBuf::from(&output),
                build.name(),
                "wheel",
                ArtifactKind::File,
            );
            providers.groups.insert("wheel".into(), built.clone());
            providers.files = Some(built);
            actions.push(build);
        }

        if has_generate {
            let mut gen_builder = consumer_action("generate", generate)
                .dependency_input(&stamp, &stamp, &check_id, "check");
            for (k, v) in &user_env {
                gen_builder = gen_builder.env(k, v);
            }
            let gen_action_id = format!("python_workspace generate {label}");
            let mut provided = Vec::with_capacity(validated_outs.len());
            for (path, kind) in &validated_outs {
                let key = path.to_string_lossy().into_owned();
                gen_builder = match kind {
                    ArtifactKind::File => gen_builder.output(key.clone(), path.clone()),
                    ArtifactKind::Tree => gen_builder.output_tree(key.clone(), path.clone()),
                    ArtifactKind::Executable => {
                        gen_builder.output_executable(key.clone(), path.clone())
                    }
                };
                provided.push(Artifact {
                    path: path.clone(),
                    source: ArtifactSource::Output {
                        action: gen_action_id.clone(),
                        name: key,
                    },
                    kind: *kind,
                });
            }
            if !deterministic {
                gen_builder = gen_builder.cache_policy(CachePolicy::NonCacheable);
            }
            let gen_action = gen_builder.try_build()?;
            let generated = FileSet { files: provided };
            providers
                .groups
                .insert("generate".into(), generated.clone());
            providers.files = Some(generated);
            actions.push(gen_action);
        }

        if !test.is_empty() {
            // Replace only the source entries after normal routing and
            // collision checks. Every other phase still sees immutable inputs.
            let private_fixtures = |mut builder: ActionBuilder| {
                for (path, digest) in &writable {
                    builder = builder.writable_source_input(path.to_string_lossy(), path, *digest);
                }
                builder
            };
            let test_action = if let Some(ref graph) = service_graph {
                let (sup_python, sup_cmd) = crate::service::prepare_supervisor(ctx)?;
                let mut inner_cmd = vec![
                    python_bin.clone(),
                    "-I".into(),
                    "-S".into(),
                    "-B".into(),
                    "-c".into(),
                    DRIVER_PY.into(),
                    uv_bin.clone(),
                    "test".into(),
                ];
                inner_cmd.extend_from_slice(test);
                let test_builder = isolated(Action::builder(
                    format!("python_workspace test {label}"),
                    sup_cmd,
                ))
                .toolchain(python.clone())
                .toolchain(uv.clone())
                .configured(ctx.config().clone(), [])
                .dependency_tree_input(
                    "venv",
                    ".venv",
                    &venv_action_id,
                    &venv_output_name,
                );
                let test_builder = private_fixtures(route_data_inputs(test_builder, &inputs))
                    .dependency_input(&stamp, &stamp, &check_id, "check")
                    .test_action();
                crate::service::attach_services(
                    ctx,
                    test_builder,
                    sup_python,
                    graph,
                    inner_cmd,
                    &user_env,
                    "python_workspace",
                )?
            } else {
                let mut test_builder = private_fixtures(consumer_action("test", test))
                    .dependency_input(&stamp, &stamp, &check_id, "check")
                    .test_action()
                    .cache_policy(CachePolicy::NonCacheable);
                for (k, v) in &user_env {
                    test_builder = test_builder.env(k, v);
                }
                test_builder
            };
            let test_action = if loopback {
                crate::service::allow_loopback(test_action)
            } else {
                test_action
            };
            actions.push(test_action.try_build()?);
        }

        Ok(Analysis { actions, providers })
    }
}

fn resolve_shared_venv(
    ctx: &RuleContext,
    venv_label: &anneal_core::Label,
) -> Result<(String, String, PathBuf), RuleError> {
    let dep = ctx
        .deps()
        .iter()
        .find(|d| &d.label == venv_label)
        .ok_or_else(|| {
            RuleError::Message(format!(
                "python_workspace: `venv` dependency {venv_label} was not resolved"
            ))
        })?;
    let files = dep
        .providers
        .groups
        .get("env")
        .or(dep.providers.files.as_ref())
        .map(|fs| fs.files.as_slice())
        .unwrap_or(&[]);
    match files {
        [art] if art.kind == ArtifactKind::Tree => match &art.source {
            ArtifactSource::Output { action, name } => {
                Ok((action.clone(), name.clone(), art.path.clone()))
            }
            ArtifactSource::Source(_) => Err(RuleError::Message(format!(
                "python_workspace: `venv` dependency {venv_label} must be a produced virtual environment tree"
            ))),
        },
        _ => Err(RuleError::Message(format!(
            "python_workspace: `venv` dependency {venv_label} must expose a single virtual environment tree (e.g. a python_workspace target or its `[env]` group)"
        ))),
    }
}

fn apply_isolation_env(builder: ActionBuilder) -> ActionBuilder {
    builder
        .env("UV_OFFLINE", "1")
        .env("UV_NO_INDEX", "1")
        .env("UV_NO_CACHE", "1")
        .env("UV_NO_CONFIG", "1")
        .env("UV_NO_MANAGED_PYTHON", "1")
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("PYTHONNOUSERSITE", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONHASHSEED", "0")
        .env("SOURCE_DATE_EPOCH", "315532800")
}

fn add_env_input(builder: ActionBuilder, artifact: &Artifact) -> ActionBuilder {
    let name = artifact.path.to_string_lossy().into_owned();
    match (&artifact.source, artifact.kind) {
        (ArtifactSource::Source(digest), ArtifactKind::File) => {
            builder.source_input(name, artifact.path.clone(), *digest)
        }
        (ArtifactSource::Output { action, name: out }, ArtifactKind::File) => {
            builder.dependency_input(name, artifact.path.clone(), action, out)
        }
        (ArtifactSource::Output { action, name: out }, ArtifactKind::Executable) => {
            builder.dependency_executable_input(name, artifact.path.clone(), action, out)
        }
        (ArtifactSource::Output { action, name: out }, ArtifactKind::Tree) => {
            builder.dependency_tree_input(name, artifact.path.clone(), action, out)
        }
        (ArtifactSource::Source(digest), ArtifactKind::Executable) => {
            builder.data_executable_input(name, artifact.path.clone(), InputSource::Blob(*digest))
        }
        (ArtifactSource::Source(digest), ArtifactKind::Tree) => {
            builder.data_tree_input(name, artifact.path.clone(), InputSource::Blob(*digest))
        }
    }
}

fn fetch_action_name(label: &anneal_core::Label, wheel: &SelectedWheel, idx: usize) -> String {
    format!(
        "python_workspace fetch {label} {}=={} #{idx}",
        wheel.pkg_name, wheel.pkg_version
    )
}

fn resolve_python_target(
    ctx: &RuleContext,
    python: &anneal_action::Toolchain,
    python_bin: &str,
) -> Result<PythonTarget, RuleError> {
    if !ctx.has_executor() {
        return Ok(PythonTarget::from_platform_and_bin(
            ctx.config().platform().target_triple(),
            python_bin,
        ));
    }
    let spec = QuerySpec::builder(
        "python_workspace probe-python",
        vec![
            python_bin.to_owned(),
            "-I".into(),
            "-S".into(),
            "-B".into(),
            "-c".into(),
            PROBE_PYTHON.into(),
        ],
    )
    .toolchain(python.clone())
    .env("PYTHONNOUSERSITE", "1")
    .env("PYTHONDONTWRITEBYTECODE", "1")
    .build()?;
    let stdout = ctx.query(&spec)?;
    PythonTarget::from_probe_json(&stdout)
}

fn plan_uv_sync_packages(
    ctx: &RuleContext,
    python: &anneal_action::Toolchain,
    python_bin: &str,
    uv: &anneal_action::Toolchain,
    uv_bin: &str,
    env_inputs: &[&Artifact],
    local_path_deps: &BTreeSet<PathBuf>,
) -> Result<Option<BTreeSet<(String, String)>>, RuleError> {
    if !ctx.has_executor() {
        return Ok(None);
    }
    // If any local `path` dependency in uv.lock is missing or produced by an
    // upstream action (not yet materialized at analysis time), skip the dry-run
    // query and let PEP 425 wheel selection + execution-time `uv sync --locked`
    // validate everything once upstream outputs exist.
    for local_dep in local_path_deps {
        let available_as_source = env_inputs
            .iter()
            .any(|art| art.path == *local_dep && matches!(art.source, ArtifactSource::Source(_)));
        if !available_as_source {
            return Ok(None);
        }
    }

    let mut builder = QuerySpec::builder(
        format!("python_workspace plan {}", ctx.label()),
        vec![
            python_bin.to_owned(),
            "-I".into(),
            "-S".into(),
            "-B".into(),
            "-c".into(),
            DRIVER_PY.into(),
            uv_bin.to_owned(),
            "plan".into(),
        ],
    )
    .toolchain(python.clone())
    .toolchain(uv.clone())
    .env("UV_OFFLINE", "1")
    .env("UV_NO_INDEX", "1")
    .env("UV_NO_CACHE", "1")
    .env("UV_NO_CONFIG", "1")
    .env("UV_NO_MANAGED_PYTHON", "1")
    .env("UV_PYTHON_DOWNLOADS", "never")
    .env("PYTHONNOUSERSITE", "1")
    .env("PYTHONDONTWRITEBYTECODE", "1")
    .env("PYTHONHASHSEED", "0");

    for art in env_inputs {
        if let ArtifactSource::Source(digest) = &art.source {
            let name = art.path.to_string_lossy().into_owned();
            builder = builder.input(name, art.path.clone(), *digest);
        }
    }

    let spec = builder.build()?;
    let stdout = ctx.query(&spec).map_err(|e| {
        RuleError::Message(format!(
            "python_workspace: locked dependency planning failed (uv sync --locked --dry-run --no-build): {e}"
        ))
    })?;
    Ok(Some(parse_uv_sync_plan(&stdout)?))
}

fn validate_python_user_env(env: &BTreeMap<String, String>) -> Result<(), RuleError> {
    const RESERVED_KEYS: &[&str] = &[
        "PATH",
        "VIRTUAL_ENV",
        "PYTHONPATH",
        "PYTHONNOUSERSITE",
        "PYTHONDONTWRITEBYTECODE",
        "PYTHONHOME",
        "PYTHONSTARTUP",
        "PYTHONUSERBASE",
    ];
    for key in env.keys() {
        if key.starts_with("UV_") || RESERVED_KEYS.contains(&key.as_str()) {
            return Err(RuleError::Message(format!(
                "python_workspace: `env` cannot override reserved isolation variable `{key}`"
            )));
        }
    }
    Ok(())
}

fn validate_outputs(
    outs: &[String],
    out_dirs: &[String],
    inputs: &BTreeSet<PathBuf>,
) -> Result<Vec<(PathBuf, ArtifactKind)>, RuleError> {
    let mut validated: Vec<(PathBuf, ArtifactKind)> =
        Vec::with_capacity(outs.len() + out_dirs.len());
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();

    for (raw, kind) in outs
        .iter()
        .map(|s| (s.as_str(), ArtifactKind::File))
        .chain(out_dirs.iter().map(|s| (s.as_str(), ArtifactKind::Tree)))
    {
        let path = clean_output_path(raw)?;
        if RESERVED_DIRS.iter().any(|r| path.starts_with(r)) {
            return Err(RuleError::Message(format!(
                "python_workspace: output path `{}` uses a reserved directory",
                path.display()
            )));
        }
        if inputs
            .iter()
            .any(|inp| inp == &path || inp.starts_with(&path) || path.starts_with(inp))
        {
            return Err(RuleError::Message(format!(
                "python_workspace: output path `{}` collides with an input path",
                path.display()
            )));
        }
        if seen
            .iter()
            .any(|other| other == &path || other.starts_with(&path) || path.starts_with(other))
        {
            return Err(RuleError::Message(format!(
                "python_workspace: duplicate or overlapping output path `{}`",
                path.display()
            )));
        }
        seen.insert(path.clone());
        validated.push((path, kind));
    }

    Ok(validated)
}

fn clean_output_path(raw: &str) -> Result<PathBuf, RuleError> {
    if raw.is_empty() {
        return Err(RuleError::Message(
            "python_workspace: output path must not be empty".into(),
        ));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(RuleError::Message(format!(
            "python_workspace: output path `{raw}` must be relative"
        )));
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => normalized.push(seg),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(RuleError::Message(format!(
                    "python_workspace: output path `{raw}` must be a clean relative path"
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(RuleError::Message(format!(
            "python_workspace: output path `{raw}` must not be empty"
        )));
    }
    Ok(normalized)
}
