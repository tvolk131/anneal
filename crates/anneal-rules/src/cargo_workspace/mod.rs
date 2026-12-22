//! The `cargo_workspace` rule — wraps a Cargo workspace as a coarse outer target
//! (§13.4). Cargo remains the **opaque inner engine** (§3.2): this rule does not
//! model rustc invocations; it emits a handful of coarse actions and lets Cargo own
//! the inner loop.
//!
//! # Actions emitted
//!
//! * One coarse **`build`** action (`cargo build --workspace`), declaring each
//!   member library (`.rlib`, `cdylib`, `dylib`, `staticlib`) and each member
//!   binary executable under `target/<profile>/` as outputs and providers.
//!   The executor copies each from the file Cargo's JSON messages report for
//!   that target, so the contract never depends on Cargo uplifting it.
//! * The **`[check]`** group runs `cargo check --workspace --all-targets`
//!   and exposes a success stamp. Default build and test skip this action.
//! * Explicit **`[test:…]`** selections run a single Cargo test target by
//!   package and kind. Whole-workspace tests retain the shared actions below.
//! * **Unit & bin-unit tests (`--lib`, `--bin`):** **one coarse `test-compile`**
//!   action per workspace (`cargo test --workspace --lib/--bins --no-run`) that
//!   compiles shared dependencies once and extracts every unit-test binary to its
//!   declared output, fanning out to parallel per-binary **`test-run`** actions.
//!   Because each `test-run` action's cache key is the *content* of its compiled
//!   binary, an unrelated edit busts `test-compile` while unchanged `test-run`
//!   actions still **hit** (early cutoff).
//! * **Doc tests (`--doc`):** one coarse `cargo test --workspace --doc` action
//!   capturing `results.txt` with `ANNEAL_TEST_EXIT` when any crate has doctests.
//! * **Integration tests:** select the integration binaries with `--test`.
//!   Where Cargo must resolve eligibility, a single native invocation covers
//!   units and integrations together. Both paths preserve Cargo fixture paths.
//!
//! Only builds, checks and unit test compilation attach `cargo-target` in
//! `ExecMode::Incremental`. Actions that run test code get fresh sandboxes.
//! Only opted-in debug test selectors can use rustc incremental compilation.
//! Build outputs and hermetic actions retain `CARGO_INCREMENTAL=0`.
//!
//! # Dependency acquisition: pre-vendored, or hash-pinned fetch (§FOD)
//!
//! Two ways the workspace's dependencies reach the sealed `--offline` build:
//!
//! * **Pre-vendored** — a committed `vendor/` + `.cargo/config.toml` (from `cargo
//!   vendor`); `source_tree` materializes them and cargo reads them offline. No fetch.
//! * **Fetch mode** — no committed `vendor/`, but a `Cargo.lock` lists crates.io or Git deps.
//!   Each archive becomes a target-scoped **fixed-output fetch** (`CachePolicy::FixedOutput`)
//!   pinned to its lockfile checksum or `git_sources` SHA-256, and an independently cacheable
//!   extraction action. Cargo receives immutable package trees under `vendor/`
//!   and a separate merged `.cargo/config.toml` input.
//!
//! # Native libraries (`native_libs`)
//!
//! A workspace that links a prebuilt native library (`libpq`, `openssl`, `zlib`, …
//! via a `-sys` crate) names it in `native_libs`, by toolchain-manifest key. Each
//! resolves to a native-lib toolchain whose closure mounts read-only and whose env
//! (`PKG_CONFIG_PATH`, …) + `pkg-config` bin dir join the compiling actions; its
//! roots also mount on unit `test-run` actions (dynamic libs are needed at runtime).

mod lockfile;
mod metadata;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ActionBuilder, Toolchain};
use anneal_core::{Axis, Coverage, DebugInfo, ExecMode, Lto, OptLevel, Sanitizer, ALL_AXES};

use self::lockfile::{fetch_action, fetch_plan, merged_cargo_config_digest, unpack_action};
use self::metadata::workspace_crates;
use crate::axis::{configure_axis_action, AxisFlagMap, FlagSink};
use crate::context::RuleContext;
use crate::diagnostics;
use crate::http::shell_single_quote;
use crate::providers::{
    resolve_routed_deps, route_data_inputs, Artifact, ArtifactSource, FileSet, ProviderSet,
};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};
use crate::state::{Attestation, Concurrency, PersistentStateDecl, StateActionExt, StateKind};
use crate::toolchain::{
    resolve_base_runtime, resolve_named_toolchain, resolve_toolchain, resolve_toolchain_env,
};

/// Directories never treated as build inputs.
const IGNORED_DIRS: &[&str] = &["target", ".git", ".anneal"];
// Retire results and warm trees built before tracking custom compilers
// and workspace wrappers as full-input consumers.
const CARGO_BUILD_EPOCH: u32 = 5;

/// Fetch mode stages a single merged config alongside the package trees.
const FETCH_IGNORED_DIRS: &[&str] = &["target", ".git", ".anneal", ".cargo"];

const SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("src", AttrType::Label),
    AttrSchema::optional("subdir", AttrType::String),
    AttrSchema::optional("warm_tests", AttrType::Bool),
    AttrSchema::optional("incremental_tests", AttrType::Bool),
    AttrSchema::optional("reuse_test_dependencies", AttrType::Bool),
    AttrSchema::optional("data", AttrType::LabelOrMap),
    AttrSchema::optional("git_sources", AttrType::Dict),
    AttrSchema::optional("proc_macro_inputs", AttrType::StringList),
    AttrSchema::optional("vendor_proc_macro_inputs", AttrType::StringList),
    AttrSchema::optional("native_libs", AttrType::StringList),
    AttrSchema::optional("test_toolchains", AttrType::StringList),
    AttrSchema::optional("exclude", AttrType::StringList),
    AttrSchema::optional("clippy", AttrType::Bool),
    AttrSchema::optional("clippy_args", AttrType::StringList),
    AttrSchema::optional("rustfmt", AttrType::Bool),
    AttrSchema::optional("doctests", AttrType::Bool),
    AttrSchema::optional("exclude_integration_tests", AttrType::StringList),
    AttrSchema::optional("features", AttrType::StringList),
    AttrSchema::optional("all_features", AttrType::Bool),
    AttrSchema::optional("no_default_features", AttrType::Bool),
    AttrSchema::optional("env", AttrType::Dict),
    AttrSchema::optional("services", AttrType::LabelList),
    AttrSchema::optional("test_network", AttrType::String),
];

pub struct CargoWorkspace;

impl Rule for CargoWorkspace {
    fn kind(&self) -> &'static str {
        "cargo_workspace"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        SCHEMA
    }

    /// cargo maps four axes into `RUSTFLAGS` (§13.6). The framework derives `consumed_axes`
    /// from this map (∪ the explicit non-flag `OptLevel` at each call site) and renders the
    /// flags per node. `exec_mode` is deliberately absent: it gates a state grant, not a
    /// flag, and is correctness-neutral.
    fn axis_flags(&self) -> AxisFlagMap {
        AxisFlagMap::empty()
            .lto(FlagSink::EnvVar("RUSTFLAGS"), |lto| match lto {
                Lto::Off => None,
                Lto::Thin => Some("-Clto=thin".to_owned()),
                Lto::Full => Some("-Clto=fat".to_owned()),
            })
            .debug_info(
                FlagSink::EnvVar("RUSTFLAGS"),
                |debug_info| match debug_info {
                    DebugInfo::Full => None,
                    DebugInfo::LineTablesOnly => Some("-Cdebuginfo=1".to_owned()),
                    DebugInfo::None => Some("-Cdebuginfo=0".to_owned()),
                },
            )
            .sanitizer(FlagSink::EnvVar("RUSTFLAGS"), |sanitizer| match sanitizer {
                Sanitizer::None => None,
                Sanitizer::Address => Some("-Zsanitizer=address".to_owned()),
                Sanitizer::Thread => Some("-Zsanitizer=thread".to_owned()),
                Sanitizer::Memory => Some("-Zsanitizer=memory".to_owned()),
                Sanitizer::Undefined => Some("-Zsanitizer=undefined".to_owned()),
            })
            .coverage(FlagSink::EnvVar("RUSTFLAGS"), |coverage| match coverage {
                Coverage::On => Some("-Cinstrument-coverage".to_owned()),
                Coverage::Off => None,
            })
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        if ctx.attrs().get("src").is_some() && !ctx.package_file_exists(Path::new("Cargo.lock")) {
            return Err(RuleError::Message(
                "external cargo_workspace requires Cargo.lock in the selected tree. Supply a reviewed lockfile with overlay_tree if upstream omits it.".into(),
            ));
        }
        let toolchain =
            diagnostics::time("cargo_workspace.toolchain.rust", || rust_toolchain(ctx))?;
        let runtime = diagnostics::time("cargo_workspace.toolchain.runtime", || {
            resolve_base_runtime(ctx)
        })?;

        let exclude_paths = parse_exclude_paths(ctx.attrs().string_list_opt("exclude")?)?;
        let clippy = ctx.attrs().bool_opt("clippy")?.unwrap_or(false);
        let clippy_args = ctx.attrs().string_list_opt("clippy_args")?;
        if !clippy && !clippy_args.is_empty() {
            return Err(RuleError::Message(
                "cargo_workspace: `clippy_args` requires `clippy = True`".to_owned(),
            ));
        }
        let rustfmt = ctx.attrs().bool_opt("rustfmt")?.unwrap_or(false);

        // Fetch mode (§FOD) assembles the locked dependencies from pinned archives.
        let fetch_deps = diagnostics::time("cargo_workspace.fetch_plan", || fetch_plan(ctx))?;
        let ignored = if fetch_deps.is_some() {
            FETCH_IGNORED_DIRS
        } else {
            IGNORED_DIRS
        };
        let sources = diagnostics::time("cargo_workspace.source_tree", || {
            ctx.source_tree_filtered(Path::new("."), ignored, |rel| {
                !is_excluded_path(rel, &exclude_paths)
            })
        })?;
        if sources.is_empty() {
            return Err(RuleError::Message(
                "cargo_workspace: no source files found in the package".to_owned(),
            ));
        }
        let opt_level = ctx.config().axes().opt_level;
        let (profile_dir, release) = match opt_level {
            OptLevel::Debug => ("debug", false),
            OptLevel::Release | OptLevel::ReleaseWithDebugInfo => ("release", true),
        };
        let release_flag = if release { " --release" } else { "" };

        let feature_cfg = FeatureConfig::from_attrs(ctx)?;
        let feature_shell_flags = feature_cfg.shell_flags();

        // Workspace `native_libs`: extra Nix/configured native libraries this workspace links.
        let native_lib_names = ctx.attrs().string_list_opt("native_libs")?;
        let mut native_libs: Vec<Toolchain> = Vec::with_capacity(native_lib_names.len());
        let mut env = resolve_toolchain_env(ctx, "rust")?;
        for name in native_lib_names {
            let (tc, lib_env) = resolve_named_toolchain(ctx, name)?;
            native_libs.push(tc);
            merge_toolchain_env(&mut env, lib_env, name)?;
        }

        // Extra named toolchains mounted only on test execution actions (e.g. `git`).
        let test_toolchain_names = ctx.attrs().string_list_opt("test_toolchains")?;
        let mut test_toolchains: Vec<Toolchain> = Vec::with_capacity(test_toolchain_names.len());
        let mut test_toolchain_env: BTreeMap<String, String> = BTreeMap::new();
        let mut combined_test_env = env.clone();
        for name in test_toolchain_names {
            let (tc, tc_env) = resolve_named_toolchain(ctx, name)?;
            test_toolchains.push(tc);
            merge_toolchain_env(&mut combined_test_env, tc_env.clone(), name)?;
            merge_toolchain_env(&mut test_toolchain_env, tc_env, name)?;
        }
        let clippy_toolchain = if clippy {
            Some(resolve_toolchain(
                ctx,
                "clippy",
                &["cargo-clippy", "clippy-driver"],
            )?)
        } else {
            None
        };
        let rustfmt_toolchain = if rustfmt {
            Some(resolve_toolchain(
                ctx,
                "rustfmt",
                &["cargo-fmt", "rustfmt"],
            )?)
        } else {
            None
        };

        let user_env = ctx.attrs().string_map_opt("env")?;
        crate::rules::validate_user_env("cargo_workspace", &user_env)?;
        for reserved in [
            "CARGO_INCREMENTAL",
            "RUSTFLAGS",
            "ANNEAL_CARGO_BUILD_EPOCH",
            "ANNEAL_CARGO_REMAP_BUILD_ROOT",
            "ANNEAL_TEST_VENDOR",
            "ANNEAL_TEST_VENDOR_LIBS",
            "ANNEAL_TEST_DEPENDENCIES",
            "ANNEAL_TEST_SEED",
            "ANNEAL_INCREMENTAL_TEST",
            "ANNEAL_TEST_LAUNCH_VERSION",
            "ANNEAL_SHARED_TEST_ARTIFACTS",
            "ANNEAL_COMPILER_CONTEXT",
            "ANNEAL_MACRO_CONTEXT",
            "ANNEAL_VENDOR_MACRO_CONTEXT",
            "ANNEAL_VENDOR_MACRO_INPUTS",
            "ANNEAL_PROC_MACRO_INPUTS",
        ] {
            if user_env.contains_key(reserved) {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: `env` may not set reserved key `{reserved}`"
                )));
            }
        }
        for (k, v) in &user_env {
            env.insert(k.clone(), v.clone());
        }

        // Cargo's `--release` profile defaults to `debug = 0`, whereas
        // `OptLevel::ReleaseWithDebugInfo` + `DebugInfo::Full` explicitly requests
        // release optimizations *with* full debug info. Setting
        // `CARGO_PROFILE_RELEASE_DEBUG=2` enables it cleanly without altering
        // default debug/release builds (and `LineTablesOnly`/`None` override via RUSTFLAGS).
        if opt_level == OptLevel::ReleaseWithDebugInfo
            && ctx.config().axes().debug_info == DebugInfo::Full
        {
            env.insert("CARGO_PROFILE_RELEASE_DEBUG".to_owned(), "2".to_owned());
        }

        let axis_map = self.axis_flags();

        let crates = diagnostics::time("cargo_workspace.workspace_crates", || {
            workspace_crates(ctx, &toolchain, &env, &sources)
        })?;
        let excluded_integration_tests = parse_excluded_integration_tests(
            ctx.attrs().string_list_opt("exclude_integration_tests")?,
            &crates,
        )?;

        let merged_config = fetch_deps
            .as_ref()
            .map(|deps| merged_cargo_config_digest(ctx, deps))
            .transpose()?;
        let incremental = ctx.config().axes().exec_mode == ExecMode::Incremental;
        // The wrapper remaps only portable builds. Cargo cannot see flags
        // added outside its process, so those builds must never pick up a
        // library compiled by an unremapped test or check in the same target.
        let portable_build =
            cfg!(target_os = "macos") && ctx.config().axes().debug_info == DebugInfo::None;
        let (target_state, build_state) = if !incremental {
            (None, None)
        } else {
            let mut decl = PersistentStateDecl {
                namespace: "cargo-target",
                shard: diagnostics::time("cargo_workspace.state_shard", || {
                    let mut shard = target_state_shard(
                        &toolchain,
                        &runtime,
                        &native_libs,
                        &sources,
                        &feature_cfg,
                        &user_env,
                        ctx,
                    );
                    if let Some(digest) = merged_config {
                        shard.push(format!("vendor-config={digest}"));
                    }
                    shard
                }),
                kind: StateKind::Interleaved {
                    concurrency: Concurrency::Exclusive,
                    attestation: Attestation {
                        epoch: CARGO_BUILD_EPOCH,
                        rationale: "cargo fingerprint reuse is sound under --locked, a \
                                pinned toolchain, CARGO_INCREMENTAL=0, and warm-reuse \
                                content sync; epoch bumped on cargo soundness-class \
                                advisories (cf. the 1.52.0 incremental emergency)",
                    },
                },
                paths: vec![PathBuf::from("target")],
            };
            let shared = ctx.declare_state(decl.clone())?;
            let build = if portable_build {
                decl.shard.push("remap-build-root-v1".into());
                ctx.declare_state(decl)?
            } else {
                shared.clone()
            };
            (Some(shared), Some(build))
        };
        let label = ctx.label().clone();

        let data: Vec<Artifact> = diagnostics::time("cargo_workspace.data_deps", || {
            resolve_routed_deps(ctx, "data", "cargo_workspace")
        })?;

        let service_graph =
            crate::service::resolve_service_graph(ctx, "services", "cargo_workspace")?;
        let service_supervisor = if service_graph.is_some() {
            if let Some(conflict) = sources
                .iter()
                .chain(&data)
                .find(|a| a.path.starts_with(".anneal-services"))
            {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: input path `{}` uses reserved `.anneal-services` directory \
                     when `services` are declared",
                    conflict.path.display()
                )));
            }
            Some(crate::service::prepare_supervisor(ctx)?)
        } else {
            None
        };

        let policy = match (ctx.attrs().get("vendor_proc_macro_inputs"), ctx.attrs().get("proc_macro_inputs")) {
            (Some(_), Some(_)) => return Err(RuleError::Message(
                "cargo_workspace: choose either proc_macro_inputs (all consumers) or vendor_proc_macro_inputs (vendored consumers only)".into()
            )),
            (Some(_), None) => Some(("vendor_proc_macro_inputs", "ANNEAL_VENDOR_MACRO_INPUTS")),
            (None, Some(_)) => Some(("proc_macro_inputs", "ANNEAL_PROC_MACRO_INPUTS")),
            _ => None,
        };
        if let Some((attr, key)) = policy {
            let mut inputs: BTreeSet<_> = data.iter().map(|artifact| &artifact.path).collect();
            for path in ctx.attrs().string_list(attr)? {
                let artifact = sources.iter().chain(&data)
                    .find(|artifact| artifact.path.as_os_str() == path.as_str())
                    .ok_or_else(|| RuleError::Message(format!(
                        "cargo_workspace: {attr} entry {path:?} must match a staged file or data path"
                    )))?;
                inputs.insert(&artifact.path);
            }
            let encoded = serde_json::to_string(&inputs)
                .map_err(|error| RuleError::Message(format!("{attr}: {error}")))?;
            env.insert(key.to_owned(), encoded);
        }
        let reuse_dependencies = ctx
            .attrs()
            .bool_opt("reuse_test_dependencies")?
            .unwrap_or(false);
        if reuse_dependencies && !env.contains_key("ANNEAL_VENDOR_MACRO_INPUTS") {
            return Err(RuleError::Message(
                "cargo_workspace: reuse_test_dependencies requires vendor_proc_macro_inputs covering all additional workspace files read by registry dependencies, including build scripts".into(),
            ));
        }
        // Dependencies have separate graph edges and cache keys. The merged
        // config belongs to this workspace and never enters an unpack key.
        let fmt_sources = if rustfmt { Some(sources.clone()) } else { None };
        let mut actions = Vec::new();
        let mut vendor = Vec::new();
        let mut sources = sources;
        if let (Some(deps), Some(config)) = (fetch_deps, merged_config) {
            // The old state attachment reserved these paths. Preserve that
            // boundary so routed data cannot shadow a package or the config.
            if let Some(input) = data
                .iter()
                .find(|a| a.path.starts_with("vendor") || a.path.starts_with(".cargo"))
            {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: data path {} overlaps the offline vendor tree or Cargo configuration", input.path.display()
                )));
            }
            sources.push(Artifact {
                path: ".cargo/config.toml".into(),
                source: ArtifactSource::Source(config),
                kind: anneal_action::ArtifactKind::File,
            });
            diagnostics::time(
                "cargo_workspace.fetch_actions",
                || -> Result<(), RuleError> {
                    for dep in deps {
                        actions.push(fetch_action(&label, &dep)?);
                        let unpack = unpack_action(&label, &dep, &runtime)?;
                        vendor.push((
                            unpack.outputs()["package"].clone(),
                            unpack.name().to_owned(),
                        ));
                        actions.push(unpack);
                    }
                    Ok(())
                },
            )?;
        }
        let setup = CargoActionEnv {
            vendor: &vendor,
            toolchain: &toolchain,
            runtime: &runtime,
            native_libs: &native_libs,
            test_toolchains: &test_toolchains,
            test_toolchain_env: &test_toolchain_env,
            env: &env,
        };

        // Every Cargo invocation sees the same declared inputs and configuration.
        let workspace_action = |name, command| {
            let action = route_data_inputs(
                with_sources(cargo_builder(name, command, &setup), &sources),
                &data,
            );
            configure_axis_action(action, ctx.config(), &axis_map, &[Axis::OptLevel])
        };
        // Linux keeps a stable /work path across sandboxes. For opted-in
        // tests the executor treats this grant as a private seed only.
        let warm_tests = ctx.attrs().bool_opt("warm_tests")?.unwrap_or(false);
        let options = ctx.cargo_tests;
        let incremental_test = service_graph.is_none()
            && incremental
            && !release
            && options
                .incremental_tests
                .or(ctx.attrs().bool_opt("incremental_tests")?)
                .unwrap_or(false)
            && ctx
                .requested_subtarget()
                .is_some_and(|s| s.starts_with("test:"));
        // Selected incremental tests own a separate compiler cache. Never
        // import the build target or grant these tests access to its state.
        let seed_tests = service_graph.is_none()
            && incremental
            && options.seed_test_target.unwrap_or(warm_tests)
            && cfg!(target_os = "linux")
            && !incremental_test;
        let reuse_vendor = incremental
            && options.reuse_vendor.unwrap_or(warm_tests)
            && cfg!(target_os = "macos")
            && !vendor.is_empty();
        let reuse_dependencies = reuse_dependencies
            && (!vendor.is_empty() || sources.iter().any(|a| a.path.starts_with("vendor")));
        let loopback = crate::service::test_loopback(ctx, "cargo_workspace")?;
        let test_action = |name, command: Vec<String>| -> Result<ActionBuilder, RuleError> {
            let outer_command = service_supervisor
                .as_ref()
                .map(|(_, sup_cmd)| sup_cmd.clone())
                .unwrap_or_else(|| command.clone());
            let mut builder = workspace_action(name, outer_command)
                .mutate_state_opt(target_state.as_ref().filter(|_| seed_tests))?;
            for tc in setup.test_toolchains {
                builder = builder.toolchain(tc.clone());
            }
            for (key, value) in setup.test_toolchain_env {
                builder = builder.env(key, value);
            }
            // Mutate-state grants are excluded from action identity.
            // A private target can be visible to a test, so partition
            // verdicts from tests requiring an empty starting target.
            builder = if seed_tests {
                builder.env("ANNEAL_TEST_SEED", "1")
            } else if reuse_vendor && service_graph.is_none() {
                builder.env("ANNEAL_TEST_VENDOR", "1")
            } else {
                builder
            };
            // Version the changed macro environment and separate
            // these verdicts and checkpoints from pre-reuse runs.
            if incremental_test && env.contains_key("ANNEAL_VENDOR_MACRO_INPUTS") {
                builder = builder.env("ANNEAL_TEST_VENDOR_LIBS", "1");
            }
            if incremental_test {
                builder = builder
                    .env("CARGO_INCREMENTAL", "1")
                    .env("ANNEAL_INCREMENTAL_TEST", "1")
                    .env("ANNEAL_TEST_LAUNCH_VERSION", "1");
                if reuse_dependencies {
                    builder = builder.env("ANNEAL_TEST_DEPENDENCIES", "2");
                }
                if cfg!(target_os = "linux") && options.shared_test_artifacts {
                    builder = builder.env("ANNEAL_SHARED_TEST_ARTIFACTS", "1");
                }
            }
            builder = builder.test_action();
            if let (Some(graph), Some((sup_python, _))) =
                (service_graph.as_ref(), service_supervisor.as_ref())
            {
                builder = crate::service::attach_services(
                    ctx,
                    builder,
                    sup_python.clone(),
                    graph,
                    command,
                    &user_env,
                    "cargo_workspace",
                )?;
            }
            if loopback {
                builder = crate::service::allow_loopback(builder);
            }
            Ok(builder)
        };
        // Darwin debug libraries and test executables embed object paths.
        // A commit switches the same sources from a warm directory to a
        // transient sandbox. Comparing those bytes under one key would
        // quarantine legitimate results, even within the same checkout.
        let debug_scope =
            if cfg!(target_os = "macos") && ctx.config().axes().debug_info != DebugInfo::None {
                let root = ctx.workspace_root().canonicalize().map_err(|error| {
                    RuleError::Message(format!("cannot resolve Cargo workspace root: {error}"))
                })?;
                let mut scope = anneal_core::DigestHasher::new();
                scope.update(b"darwin-cargo-debug-v2\0");
                scope.update(&[u8::from(incremental)]);
                scope.update(root.as_os_str().as_encoded_bytes());
                Some(scope.finalize())
            } else {
                None
            };
        let compile_action =
            |name, command| workspace_action(name, command).mutate_state_opt(target_state.as_ref());

        // --- coarse build action ---
        let mut provided: Vec<Artifact> = Vec::new();
        let mut groups: BTreeMap<String, FileSet> = BTreeMap::new();
        diagnostics::time(
            "cargo_workspace.build_action",
            || -> Result<(), RuleError> {
                let build_id = format!("cargo_workspace build {label}");

                let mut declared_outputs: Vec<(PathBuf, anneal_action::ArtifactKind)> = Vec::new();
                // Cargo reports where it wrote each artifact; the executor copies
                // it to the declared output (see `workspace_artifacts_cmd`).
                let mut request: Vec<ArtifactRequest> = Vec::new();
                let mut bin_artifacts: Vec<Artifact> = Vec::new();
                let mut lib_artifacts: Vec<Artifact> = Vec::new();
                let output = |file: &str| -> (String, Artifact) {
                    let out_rel = format!("target/{profile_dir}/{file}");
                    let artifact = Artifact {
                        path: PathBuf::from(file),
                        source: ArtifactSource::Output {
                            action: build_id.clone(),
                            name: out_rel.clone(),
                        },
                        kind: anneal_action::ArtifactKind::File,
                    };
                    (out_rel, artifact)
                };
                for c in &crates {
                    let lib_files: Vec<String> = c
                        .rlib_name
                        .iter()
                        .map(|stem| format!("lib{stem}.rlib"))
                        .chain(c.extra_lib_files.iter().cloned())
                        .collect();
                    let mut crate_libs: Vec<Artifact> = Vec::new();
                    for file in &lib_files {
                        let (Some(target), Some(src)) = (&c.lib_target_name, &c.lib_src_rel) else {
                            return Err(RuleError::Message(format!(
                                "cargo_workspace: package {:?} declares library file {file} \
                                 without a library target",
                                c.name
                            )));
                        };
                        let (out_rel, artifact) = output(file);
                        request.push(ArtifactRequest {
                            package: c.name.clone(),
                            target: target.clone(),
                            is_bin: false,
                            src: src.clone(),
                            output: out_rel.clone(),
                            test: false,
                        });
                        declared_outputs
                            .push((PathBuf::from(out_rel), anneal_action::ArtifactKind::File));
                        crate_libs.push(artifact);
                    }
                    if !crate_libs.is_empty() {
                        lib_artifacts.extend(crate_libs.iter().cloned());
                        groups.insert(format!("lib:{}", c.name), FileSet { files: crate_libs });
                    }
                    for bin in &c.bins {
                        let (out_rel, mut bin_art) = output(&bin.name);
                        bin_art.kind = anneal_action::ArtifactKind::Executable;
                        request.push(ArtifactRequest {
                            package: c.name.clone(),
                            target: bin.name.clone(),
                            is_bin: true,
                            src: bin.src_rel.clone(),
                            output: out_rel.clone(),
                            test: false,
                        });
                        declared_outputs.push((
                            PathBuf::from(out_rel),
                            anneal_action::ArtifactKind::Executable,
                        ));
                        groups.insert(
                            format!("bin:{}", bin.name),
                            FileSet {
                                files: vec![bin_art.clone()],
                            },
                        );
                        bin_artifacts.push(bin_art);
                    }
                }
                if !bin_artifacts.is_empty() {
                    groups.insert(
                        "bins".to_owned(),
                        FileSet {
                            files: bin_artifacts,
                        },
                    );
                }
                if !lib_artifacts.is_empty() {
                    groups.insert(
                        "libs".to_owned(),
                        FileSet {
                            files: lib_artifacts,
                        },
                    );
                }

                // A workspace with only proc-macro crates produces no top-level file in
                // `target/<profile>/` (Cargo keeps proc-macros under `deps/`). Emit a stamp
                // so `anneal build` still demands and executes the build action.
                let build_cmd = if declared_outputs.is_empty() {
                    let stamp = PathBuf::from("target/.anneal-build.ok");
                    declared_outputs.push((stamp.clone(), anneal_action::ArtifactKind::File));
                    shell_cmd(&format!(
                        "cargo build --offline --locked --workspace{release_flag}{feature_shell_flags}\n\
                         mkdir -p target\n\
                         printf 'ok\\n' > {}\n",
                        stamp.display()
                    ))
                } else {
                    // Two packages may name the same file; Cargo reports an output
                    // collision and the first declaration wins, as below.
                    let mut seen = BTreeSet::new();
                    request.retain(|r| seen.insert(r.output.clone()));
                    let mut cargo = cargo_args("build", None, None, release_flag, &feature_cfg);
                    cargo.splice(2..2, EMBED_METADATA.map(str::to_owned));
                    workspace_artifacts_cmd(cargo, &request)
                };

                let mut build = workspace_action(build_id.clone(), build_cmd)
                    .mutate_state_opt(build_state.as_ref())?;
                // Even a no-debug rlib embeds the compiler working directory
                // and source locations. Key this change on the build itself.
                // Keep test invocations live-sandbox scoped.
                if portable_build {
                    build = build.env("ANNEAL_CARGO_REMAP_BUILD_ROOT", "1");
                }
                if let Some(scope) = debug_scope.filter(|_| !groups.is_empty()) {
                    build = build.result_scope(scope);
                }
                let mut seen_outputs = BTreeSet::new();
                for (out, kind) in declared_outputs {
                    let name = out.to_string_lossy().into_owned();
                    if !seen_outputs.insert(name.clone()) {
                        continue;
                    }
                    build = match kind {
                        anneal_action::ArtifactKind::Executable => {
                            build.output_executable(name.clone(), out.clone())
                        }
                        _ => build.output(name.clone(), out.clone()),
                    };
                    provided.push(Artifact {
                        path: out,
                        source: ArtifactSource::Output {
                            action: build_id.clone(),
                            name,
                        },
                        kind,
                    });
                }
                actions.push(build.try_build()?);
                Ok(())
            },
        )?;

        // Only the named group exposes the stamp, never the default providers.
        let check_id = format!("cargo_workspace check {label}");
        let stamp = "target/.anneal-check.ok";
        let check_cmd = shell_cmd(&format!(
            "cargo check --offline --locked --workspace --all-targets{release_flag}{feature_shell_flags}\n\
             mkdir -p target\n\
             printf 'ok\\n' > {stamp}\n"
        ));
        actions.push(
            compile_action(check_id.clone(), check_cmd)?
                .output(stamp, stamp)
                .try_build()?,
        );
        let mut check_files = vec![Artifact {
            path: stamp.into(),
            source: ArtifactSource::Output {
                action: check_id,
                name: stamp.into(),
            },
            kind: anneal_action::ArtifactKind::File,
        }];
        if let Some(clippy_tc) = clippy_toolchain {
            let clippy_id = format!("cargo_workspace clippy {label}");
            let clippy_stamp = "target/.anneal-clippy.ok";
            let clippy_args_shell = if clippy_args.is_empty() {
                String::new()
            } else {
                format!(
                    " -- {}",
                    clippy_args
                        .iter()
                        .map(|arg| shell_single_quote(arg))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            };
            let clippy_cmd = shell_cmd(&format!(
                "cargo clippy --offline --locked --workspace --all-targets{release_flag}{feature_shell_flags}{clippy_args_shell}\n\
                 mkdir -p target\n\
                 printf 'ok\\n' > {clippy_stamp}\n"
            ));
            actions.push(
                // Clippy uses its own driver and a fresh target directory.
                workspace_action(clippy_id.clone(), clippy_cmd)
                    .toolchain(clippy_tc)
                    .output(clippy_stamp, clippy_stamp)
                    .try_build()?,
            );
            let clippy_artifact = Artifact {
                path: clippy_stamp.into(),
                source: ArtifactSource::Output {
                    action: clippy_id,
                    name: clippy_stamp.into(),
                },
                kind: anneal_action::ArtifactKind::File,
            };
            groups.insert(
                "clippy".to_owned(),
                FileSet {
                    files: vec![clippy_artifact.clone()],
                },
            );
            check_files.push(clippy_artifact);
        }
        if let Some(rustfmt_tc) = rustfmt_toolchain {
            let fmt_id = format!("cargo_workspace fmt {label}");
            let fmt_stamp = "target/.anneal-fmt.ok";
            let fmt_cmd = shell_cmd(&format!(
                "cargo fmt --all --check\n\
                 mkdir -p target\n\
                 printf 'ok\\n' > {fmt_stamp}\n"
            ));
            let fmt_builder = route_data_inputs(
                with_sources(
                    Action::builder(fmt_id.clone(), fmt_cmd)
                        .toolchain(toolchain.clone())
                        .toolchain(runtime.clone())
                        .toolchain(rustfmt_tc)
                        .env("CARGO_TERM_COLOR", "never"),
                    fmt_sources.as_deref().unwrap_or(&sources),
                ),
                &data,
            )
            .output(fmt_stamp, fmt_stamp)
            .configured(ctx.config().clone(), Vec::new());
            actions.push(fmt_builder.try_build()?);
            let fmt_artifact = Artifact {
                path: fmt_stamp.into(),
                source: ArtifactSource::Output {
                    action: fmt_id,
                    name: fmt_stamp.into(),
                },
                kind: anneal_action::ArtifactKind::File,
            };
            groups.insert(
                "fmt".to_owned(),
                FileSet {
                    files: vec![fmt_artifact.clone()],
                },
            );
            check_files.push(fmt_artifact);
        }
        groups.insert("check".to_owned(), FileSet { files: check_files });

        diagnostics::time(
            "cargo_workspace.test_actions",
            || -> Result<(), RuleError> {
                // Test groups have no build artifacts. Specialize only the requested
                // root's test action, avoiding a copy of all sources and vendored
                // inputs for every integration test in a large workspace.
                let mut selected = None;
                let mut register = |group: String, pkg: &str, flag: &str, name: Option<&str>| {
                    if ctx.requested_subtarget() == Some(&group) {
                        let mut args =
                            cargo_args("test", Some(pkg), None, release_flag, &feature_cfg);
                        args.push(flag.to_owned());
                        if let Some(name) = name {
                            args.push(name.to_owned());
                        }
                        selected = Some((format!("cargo_workspace test {label}[{group}]"), args));
                    }
                    groups.insert(group, FileSet::default());
                };
                for c in &crates {
                    if c.has_lib_unit_tests {
                        register(format!("test:unit:{}", c.name), &c.name, "--lib", None);
                    }
                    for bin in c.bins.iter().filter(|b| b.testable) {
                        register(
                            format!("test:bin:{}:{}", c.name, bin.name),
                            &c.name,
                            "--bin",
                            Some(&bin.name),
                        );
                    }
                    for test in c.integration_tests.iter().filter(|t| t.testable) {
                        register(
                            format!("test:integration:{}:{}", c.name, test.name),
                            &c.name,
                            "--test",
                            Some(&test.name),
                        );
                    }
                }
                if let Some((name, args)) = selected {
                    actions.push(test_action(name, args)?.try_build()?);
                    return Ok(());
                }
                if matches!(ctx.requested_subtarget(), Some("check" | "clippy" | "fmt")) {
                    return Ok(());
                }

                // Explicit --test names apply to every selected package, including
                // disabled siblings, and error if required features are inactive.
                // In those cases let Cargo resolve eligibility and run both kinds
                // once, preserving workspace feature unification and target cfgs.
                let tests = || crates.iter().flat_map(|c| &c.integration_tests);
                let names: BTreeSet<_> = tests().filter(|t| t.testable).map(|t| &t.name).collect();
                let combined = excluded_integration_tests.is_empty()
                    && tests().any(|t| {
                        (t.testable && !t.required_features.is_empty())
                            || (!t.testable && names.contains(&t.name))
                    });

                // Collect unit and binary tests for the normal split path.
                let mut unit_targets = Vec::new();
                for c in &crates {
                    if c.has_lib_unit_tests {
                        let target_name = c
                            .lib_target_name
                            .clone()
                            .unwrap_or_else(|| c.name.replace('-', "_"));
                        unit_targets.push(UnitTestTarget {
                            pkg: c.name.clone(),
                            is_bin: false,
                            is_proc_macro: c.is_proc_macro,
                            target_name,
                            src_rel: c.lib_src_rel.clone().unwrap_or_default(),
                            out_name: format!("unit:{}", c.name),
                            bin_path: PathBuf::from(format!(
                                "target/anneal-tests/{}/test-bin",
                                c.name
                            )),
                            run_id: format!("cargo_workspace test-run {label} {} unit", c.name),
                        });
                    }
                    for bin in c.bins.iter().filter(|b| b.testable) {
                        unit_targets.push(UnitTestTarget {
                            pkg: c.name.clone(),
                            is_bin: true,
                            is_proc_macro: false,
                            target_name: bin.name.clone(),
                            src_rel: bin.src_rel.clone(),
                            out_name: format!("bin:{}:{}", c.name, bin.name),
                            bin_path: PathBuf::from(format!(
                                "target/anneal-tests/{}/bin-{}/test-bin",
                                c.name, bin.name
                            )),
                            run_id: format!(
                                "cargo_workspace test-run {label} {} bin {}",
                                c.name, bin.name
                            ),
                        });
                    }
                }

                // Emit ONE coarse unit `test-compile` action → parallel per-binary `test-run`
                // actions (1x dependency compilation in Hermetic mode + binary early-cutoff).
                if !combined && !unit_targets.is_empty() {
                    let compile_id = format!("cargo_workspace test-compile {label} unit");
                    let command =
                        workspace_unit_compile_cmd(&unit_targets, release_flag, &feature_cfg);
                    let mut compile = compile_action(compile_id.clone(), command)?;
                    if let Some(scope) = debug_scope {
                        compile = compile.result_scope(scope);
                    }
                    for t in &unit_targets {
                        compile = compile.output_executable(t.out_name.clone(), t.bin_path.clone());
                    }
                    actions.push(compile.try_build()?);

                    for t in &unit_targets {
                        actions.push(build_unit_test_run(
                            ctx,
                            &compile_id,
                            t,
                            &setup,
                            service_graph.as_ref(),
                            service_supervisor.as_ref(),
                            &user_env,
                        )?);
                    }
                }

                // Doc tests: one coarse workspace action when any crate has doctests.
                if ctx.attrs().bool_opt("doctests")?.unwrap_or(true)
                    && crates.iter().any(|c| c.has_lib_doctests)
                {
                    let doc = test_action(
                        format!("cargo_workspace test {label} doc"),
                        cargo_args("test", None, Some("--doc"), release_flag, &feature_cfg),
                    );
                    actions.push(doc?.try_build()?);
                }

                if !excluded_integration_tests.is_empty() {
                    // Run remaining integration tests per package so same-named tests
                    // in excluded packages (e.g. `crash`) cannot leak in via `--workspace`.
                    for c in &crates {
                        let included: Vec<&metadata::IntegrationTestTarget> = c
                            .integration_tests
                            .iter()
                            .filter(|t| {
                                t.testable
                                    && !excluded_integration_tests
                                        .contains(&(c.name.clone(), t.name.clone()))
                            })
                            .collect();
                        if included.is_empty() {
                            continue;
                        }
                        if included.iter().any(|t| !t.required_features.is_empty()) {
                            return Err(RuleError::Message(format!(
                                "cargo_workspace: package {:?} has non-excluded integration tests \
                                 with required-features; cannot combine with exclude_integration_tests",
                                c.name
                            )));
                        }
                        let mut cmd = cargo_args(
                            "test",
                            Some(&c.name),
                            Some("--no-fail-fast"),
                            release_flag,
                            &feature_cfg,
                        );
                        for test in included {
                            cmd.extend(["--test".to_owned(), test.name.clone()]);
                        }
                        actions.push(
                            test_action(
                                format!("cargo_workspace test {label} integration {}", c.name),
                                cmd,
                            )?
                            .try_build()?,
                        );
                    }
                } else if !names.is_empty() {
                    let mut cmd = cargo_args(
                        "test",
                        None,
                        Some("--no-fail-fast"),
                        release_flag,
                        &feature_cfg,
                    );
                    let kind = if combined {
                        cmd.push("--tests".into());
                        "unit+integration"
                    } else {
                        for name in names {
                            cmd.extend(["--test".to_owned(), name.clone()]);
                        }
                        "integration"
                    };
                    actions.push(
                        test_action(format!("cargo_workspace test {label} {kind}"), cmd)?
                            .try_build()?,
                    );
                }
                Ok(())
            },
        )?;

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
}

fn rust_toolchain(ctx: &RuleContext) -> Result<Toolchain, RuleError> {
    #[cfg(target_os = "macos")]
    {
        resolve_toolchain(ctx, "rust", &["cargo", "rustc", "cc", "xcrun"])
    }

    #[cfg(not(target_os = "macos"))]
    {
        resolve_toolchain(ctx, "rust", &["cargo", "rustc", "cc"])
    }
}

struct UnitTestTarget {
    pkg: String,
    is_bin: bool,
    is_proc_macro: bool,
    target_name: String,
    src_rel: String,
    out_name: String,
    bin_path: PathBuf,
    run_id: String,
}

/// Build the per-binary `test-run` action for one unit/bin-unit test executable.
fn build_unit_test_run(
    ctx: &RuleContext,
    compile_id: &str,
    target: &UnitTestTarget,
    setup: &CargoActionEnv<'_>,
    service_graph: Option<&crate::service::ResolvedServiceGraph>,
    service_supervisor: Option<&(Toolchain, Vec<String>)>,
    user_env: &BTreeMap<String, String>,
) -> Result<Action, RuleError> {
    // Cargo normally supplies the compiler's dynamic stdlib search path.
    // Split proc-macro unit tests run outside Cargo. Resolve it using the
    // declared compiler inside the sandbox and preserve literal test arguments.
    let inner_cmd = if target.is_proc_macro {
        let key = if cfg!(target_os = "macos") {
            "DYLD_FALLBACK_LIBRARY_PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        vec![
            "sh".into(),
            "-ec".into(),
            format!(
                r#"libdir=$(rustc --print target-libdir)
export {key}="$libdir"
exec ./test-bin "$@""#
            ),
            "test-bin".into(),
        ]
    } else {
        vec!["./test-bin".to_owned()]
    };
    let outer_cmd = service_supervisor
        .map(|(_, sup_cmd)| sup_cmd.clone())
        .unwrap_or_else(|| inner_cmd.clone());
    let mut run = Action::builder(target.run_id.clone(), outer_cmd)
        .dependency_executable_input(
            "test-bin",
            "test-bin",
            compile_id.to_owned(),
            target.out_name.clone(),
        )
        .test_action()
        .toolchain(setup.toolchain.clone())
        .toolchain(setup.runtime.clone());
    for lib in setup.native_libs {
        run = run.toolchain(lib.clone());
    }
    for tc in setup.test_toolchains {
        run = run.toolchain(tc.clone());
    }
    for (key, value) in setup.test_toolchain_env {
        run = run.env(key, value);
    }
    run = run.configured(ctx.config().clone(), Vec::new());
    if let (Some(graph), Some((sup_python, _))) = (service_graph, service_supervisor) {
        run = crate::service::attach_services(
            ctx,
            run,
            sup_python.clone(),
            graph,
            inner_cmd,
            user_env,
            "cargo_workspace",
        )?;
    }
    if crate::service::test_loopback(ctx, "cargo_workspace")? {
        run = crate::service::allow_loopback(run);
    }
    Ok(run.try_build()?)
}

/// Marker naming the executor's structured Cargo artifact collector
/// (`anneal-exec`'s `cargo_artifacts`). Keep in sync with
/// `anneal_exec::CARGO_UNIT_ARTIFACTS_MARKER`; bump both together.
const ARTIFACTS_MARKER: &str = "anneal-cargo-artifacts-v3";

/// Declared `.rlib` outputs must stand alone. Nightly Cargo passes rustc
/// `-Z embed-metadata=no`, which leaves only a metadata stub in each rlib and
/// the metadata in a sibling `.rmeta` that the build contract does not
/// include. Ask Cargo to embed it. Stable Cargo ignores the `[unstable]`
/// table (1.88 through 1.100 checked), and the executor still verifies each
/// delivered rlib against the `.rmeta` Cargo reports. Passed on the command
/// line, not in the environment, so rustc cache keys are unaffected.
const EMBED_METADATA: [&str; 2] = ["--config", "unstable.embed-metadata=true"];

/// One workspace target whose Cargo artifact the executor copies to a
/// declared output: the unit-test harness (`test`) or the build artifact.
struct ArtifactRequest {
    package: String,
    target: String,
    is_bin: bool,
    src: String,
    output: String,
    test: bool,
}

/// Run `cargo` with JSON messages on stdout, which stay with the executor.
/// It resolves each requested target to exactly one artifact by member
/// package, target name, kind, profile and source path, and copies it to
/// the declared output, wherever Cargo's layout put it (see `anneal-exec`'s
/// `cargo_artifacts`). The request rides as positional arguments the script
/// drops, so it is part of the action's identity without entering Cargo's
/// or rustc's environment.
fn workspace_artifacts_cmd(cargo: Vec<String>, request: &[ArtifactRequest]) -> Vec<String> {
    let request: Vec<serde_json::Value> = request
        .iter()
        .map(|r| {
            serde_json::json!({
                "package": r.package,
                "target": r.target,
                "kind": if r.is_bin { "bin" } else { "lib" },
                "src": r.src,
                "output": r.output,
                "test": r.test,
            })
        })
        .collect();
    let mut cmd = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        "set -eu\nshift\nexec \"$@\" --message-format=json\n".to_owned(),
        ARTIFACTS_MARKER.to_owned(),
        serde_json::Value::Array(request).to_string(),
    ];
    cmd.extend(cargo);
    cmd
}

/// Command for the single coarse workspace unit `test-compile` action: one
/// Cargo invocation compiles all workspace `--lib` and/or `--bins` test
/// targets, and the executor extracts each test executable.
fn workspace_unit_compile_cmd(
    targets: &[UnitTestTarget],
    release_flag: &str,
    features: &FeatureConfig,
) -> Vec<String> {
    let any_lib = targets.iter().any(|t| !t.is_bin);
    let any_bin = targets.iter().any(|t| t.is_bin);
    let selectors = match (any_lib, any_bin) {
        (true, true) => "--lib --bins --no-run",
        (true, false) => "--lib --no-run",
        (false, true) => "--bins --no-run",
        (false, false) => unreachable!("targets is non-empty"),
    };
    let request: Vec<ArtifactRequest> = targets
        .iter()
        .map(|t| ArtifactRequest {
            package: t.pkg.clone(),
            target: t.target_name.clone(),
            is_bin: t.is_bin,
            src: t.src_rel.clone(),
            output: t.out_name.clone(),
            test: true,
        })
        .collect();
    workspace_artifacts_cmd(
        cargo_args("test", None, Some(selectors), release_flag, features),
        &request,
    )
}

struct CargoActionEnv<'a> {
    vendor: &'a [(PathBuf, String)],
    toolchain: &'a Toolchain,
    runtime: &'a Toolchain,
    native_libs: &'a [Toolchain],
    test_toolchains: &'a [Toolchain],
    test_toolchain_env: &'a BTreeMap<String, String>,
    env: &'a BTreeMap<String, String>,
}

fn cargo_builder(name: String, command: Vec<String>, setup: &CargoActionEnv) -> ActionBuilder {
    let mut builder = Action::builder(name, command)
        .toolchain(setup.toolchain.clone())
        .toolchain(setup.runtime.clone());
    for (path, producer) in setup.vendor {
        builder = builder.dependency_tree_input(path.to_string_lossy(), path, producer, "package");
    }
    for lib in setup.native_libs {
        builder = builder.toolchain(lib.clone());
    }
    builder = builder
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_INCREMENTAL", "0");
    for (key, value) in setup.env {
        builder = builder.env(key, value);
    }
    builder.env("ANNEAL_CARGO_BUILD_EPOCH", CARGO_BUILD_EPOCH.to_string())
}

fn merge_toolchain_env(
    base: &mut BTreeMap<String, String>,
    additions: BTreeMap<String, String>,
    source: &str,
) -> Result<(), RuleError> {
    for (key, value) in additions {
        match base.get(&key) {
            Some(existing) if *existing != value => {
                return Err(RuleError::Message(format!(
                    "cargo_workspace native_libs env conflict on {key:?}: {source:?} sets it to \
                     {value:?} but another toolchain set {existing:?}; compose these libraries \
                     into a single toolchain in your flake so their values merge correctly"
                )));
            }
            _ => {
                base.insert(key, value);
            }
        }
    }
    Ok(())
}

fn with_sources(mut builder: ActionBuilder, sources: &[Artifact]) -> ActionBuilder {
    for artifact in sources {
        if let ArtifactSource::Source(digest) = &artifact.source {
            let name = artifact.path.to_string_lossy().into_owned();
            builder = builder.source_input(name, artifact.path.clone(), *digest);
        }
    }
    builder
}

struct FeatureConfig {
    features: Vec<String>,
    all_features: bool,
    no_default_features: bool,
}

impl FeatureConfig {
    fn from_attrs(ctx: &RuleContext) -> Result<Self, RuleError> {
        let all_features = ctx.attrs().bool_opt("all_features")?.unwrap_or(false);
        let no_default_features = ctx
            .attrs()
            .bool_opt("no_default_features")?
            .unwrap_or(false);
        let raw_features = ctx.attrs().string_list_opt("features")?;
        if all_features && (no_default_features || !raw_features.is_empty()) {
            return Err(RuleError::Message(
                "cargo_workspace: `all_features = True` cannot be combined with `features` or \
                 `no_default_features = True`"
                    .to_owned(),
            ));
        }
        let mut features = Vec::with_capacity(raw_features.len());
        for feat in raw_features {
            if feat.is_empty()
                || feat
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == ',')
            {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: invalid feature name {feat:?}"
                )));
            }
            features.push(feat.clone());
        }
        Ok(Self {
            features,
            all_features,
            no_default_features,
        })
    }

    fn push_args(&self, args: &mut Vec<String>) {
        if self.no_default_features {
            args.push("--no-default-features".to_owned());
        }
        if self.all_features {
            args.push("--all-features".to_owned());
        }
        if !self.features.is_empty() {
            args.push("--features".to_owned());
            args.push(self.features.join(","));
        }
    }

    fn shell_flags(&self) -> String {
        let mut out = String::new();
        if self.no_default_features {
            out.push_str(" --no-default-features");
        }
        if self.all_features {
            out.push_str(" --all-features");
        }
        if !self.features.is_empty() {
            out.push_str(" --features ");
            out.push_str(&shell_single_quote(&self.features.join(",")));
        }
        out
    }

    fn push_shard_entries(&self, shard: &mut Vec<String>) {
        if self.no_default_features {
            shard.push("no_default_features=true".to_owned());
        }
        if self.all_features {
            shard.push("all_features=true".to_owned());
        }
        if !self.features.is_empty() {
            let mut sorted: Vec<&str> = self.features.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            sorted.dedup();
            shard.push(format!("features={}", sorted.join(",")));
        }
    }
}

fn cargo_args(
    sub: &str,
    pkg: Option<&str>,
    type_flag: Option<&str>,
    release_flag: &str,
    features: &FeatureConfig,
) -> Vec<String> {
    let mut s = format!("cargo {sub} --offline --locked");
    match pkg {
        Some(p) => s.push_str(&format!(" --package {p}")),
        None => s.push_str(" --workspace"),
    }
    if let Some(flag) = type_flag {
        s.push(' ');
        s.push_str(flag);
    }
    s.push_str(release_flag);
    let mut args: Vec<String> = s.split(' ').map(str::to_owned).collect();
    features.push_args(&mut args);
    args
}

fn shell_cmd(body: &str) -> Vec<String> {
    vec!["sh".to_owned(), "-c".to_owned(), format!("set -eu\n{body}")]
}

fn target_state_shard(
    toolchain: &Toolchain,
    runtime: &Toolchain,
    native_libs: &[Toolchain],
    sources: &[Artifact],
    features: &FeatureConfig,
    user_env: &BTreeMap<String, String>,
    ctx: &RuleContext,
) -> Vec<String> {
    let mut shard = vec![
        toolchain.identity().to_owned(),
        runtime.identity().to_owned(),
    ];
    let mut lib_identities: Vec<String> = native_libs
        .iter()
        .map(|t| t.identity().to_owned())
        .collect();
    lib_identities.sort();
    shard.extend(lib_identities);
    shard.push(
        match sources
            .iter()
            .find(|a| a.path == Path::new("Cargo.lock"))
            .map(|a| &a.source)
        {
            Some(ArtifactSource::Source(lock)) => lock.to_hex(),
            _ => "no-lockfile".to_owned(),
        },
    );
    shard.push(ctx.config().platform().target_triple().to_owned());
    let all_axes = BTreeSet::from(ALL_AXES);
    for (name, value) in ctx.config().axes().consumed(&all_axes) {
        shard.push(format!("{name}={value}"));
    }
    features.push_shard_entries(&mut shard);
    for (k, v) in user_env {
        shard.push(format!("env:{k}={v}"));
    }
    shard
}

fn parse_exclude_paths(raw: &[String]) -> Result<Vec<PathBuf>, RuleError> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.strip_suffix('/').unwrap_or(entry);
        if trimmed.is_empty() || trimmed.contains('\\') {
            return Err(RuleError::Message(format!(
                "cargo_workspace: invalid exclude path {entry:?}"
            )));
        }
        let path = Path::new(trimmed);
        if path.is_absolute() {
            return Err(RuleError::Message(format!(
                "cargo_workspace: exclude path {entry:?} must be package-relative"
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
                        "cargo_workspace: exclude path {entry:?} contains invalid path component"
                    )));
                }
            }
        }
        if normalized == Path::new("Cargo.toml") || normalized == Path::new("Cargo.lock") {
            return Err(RuleError::Message(format!(
                "cargo_workspace: exclude may not omit root manifest {entry:?}"
            )));
        }
        out.push(normalized);
    }
    Ok(out)
}

fn is_excluded_path(rel: &Path, excludes: &[PathBuf]) -> bool {
    excludes
        .iter()
        .any(|prefix| rel == prefix || rel.starts_with(prefix))
}

fn parse_excluded_integration_tests(
    raw: &[String],
    crates: &[metadata::CrateInfo],
) -> Result<BTreeSet<(String, String)>, RuleError> {
    let mut excluded = BTreeSet::new();
    for entry in raw {
        let Some((pkg, test_name)) = entry.split_once(':') else {
            return Err(RuleError::Message(format!(
                "cargo_workspace: exclude_integration_tests entry {entry:?} must be `<package>:<test>` or `<package>:*`"
            )));
        };
        if pkg.is_empty() || test_name.is_empty() || test_name.contains(':') {
            return Err(RuleError::Message(format!(
                "cargo_workspace: invalid exclude_integration_tests entry {entry:?}"
            )));
        }
        let Some(krate) = crates.iter().find(|c| c.name == pkg) else {
            return Err(RuleError::Message(format!(
                "cargo_workspace: exclude_integration_tests entry {entry:?} references unknown workspace package {pkg:?}"
            )));
        };
        if test_name == "*" {
            let mut matched = false;
            for t in krate.integration_tests.iter().filter(|t| t.testable) {
                excluded.insert((pkg.to_owned(), t.name.clone()));
                matched = true;
            }
            if !matched {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: exclude_integration_tests entry {entry:?} matches no testable integration tests in package {pkg:?}"
                )));
            }
        } else {
            let found = krate
                .integration_tests
                .iter()
                .any(|t| t.testable && t.name == test_name);
            if !found {
                return Err(RuleError::Message(format!(
                    "cargo_workspace: exclude_integration_tests entry {entry:?} matches no testable integration test {test_name:?} in package {pkg:?}"
                )));
            }
            excluded.insert((pkg.to_owned(), test_name.to_owned()));
        }
    }
    Ok(excluded)
}

#[cfg(test)]
mod tests {
    use super::{
        merge_toolchain_env, workspace_unit_compile_cmd, CargoWorkspace, FeatureConfig,
        UnitTestTarget, ARTIFACTS_MARKER,
    };
    use crate::{AttrValue, Attrs, CargoTestOptions, Rule, TestContext};
    use anneal_action::action_digest;
    use anneal_cas::Cas;
    use anneal_core::{
        Axis, AxisValues, Configuration, Coverage, DebugInfo, ExecMode, Label, Lto, OptLevel,
        Platform, Sanitizer,
    };
    use std::collections::BTreeMap;

    fn rustflags(axes: &AxisValues) -> String {
        CargoWorkspace
            .axis_flags()
            .lower(axes)
            .env
            .get("RUSTFLAGS")
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn default_config_emits_no_rustflags() {
        assert_eq!(rustflags(&AxisValues::default()), "");
    }

    #[test]
    fn consumed_axes_are_derived_from_the_map_and_exclude_exec_mode() {
        let mapped = CargoWorkspace.axis_flags().mapped_axes();
        assert!(mapped.contains(&Axis::Lto));
        assert!(mapped.contains(&Axis::DebugInfo));
        assert!(mapped.contains(&Axis::Sanitizer));
        assert!(mapped.contains(&Axis::Coverage));
        assert!(
            !mapped.contains(&Axis::ExecMode),
            "exec_mode is correctness-neutral and maps to no flag — must not be consumed"
        );
        assert!(
            !mapped.contains(&Axis::OptLevel),
            "opt_level is a profile/CLI axis, consumed via the explicit call-site list"
        );
    }

    #[test]
    fn env_merge_layers_distinct_keys_and_is_idempotent() {
        let mut base = BTreeMap::from([("DEVELOPER_DIR".to_owned(), "/sdk".to_owned())]);
        merge_toolchain_env(
            &mut base,
            BTreeMap::from([("PKG_CONFIG_PATH".to_owned(), "/zlib/pc".to_owned())]),
            "zlib",
        )
        .unwrap();
        merge_toolchain_env(
            &mut base,
            BTreeMap::from([("PKG_CONFIG_PATH".to_owned(), "/zlib/pc".to_owned())]),
            "zlib-again",
        )
        .unwrap();
        assert_eq!(base["DEVELOPER_DIR"], "/sdk");
        assert_eq!(base["PKG_CONFIG_PATH"], "/zlib/pc");
    }

    fn unit_target(pkg: &str, name: &str, is_bin: bool, src: &str) -> UnitTestTarget {
        UnitTestTarget {
            pkg: pkg.into(),
            is_bin,
            is_proc_macro: false,
            target_name: name.into(),
            src_rel: src.into(),
            out_name: format!("{}:{pkg}:{name}", if is_bin { "bin" } else { "unit" }),
            bin_path: format!("target/anneal-tests/{pkg}/{name}/test-bin").into(),
            run_id: String::new(),
        }
    }

    #[test]
    fn unit_compile_carries_a_structured_artifact_request() {
        assert_eq!(ARTIFACTS_MARKER, anneal_exec::CARGO_UNIT_ARTIFACTS_MARKER);
        let targets = [
            unit_target("foo", "foo", false, "foo/src/lib.rs"),
            unit_target("foo", "foo", true, "foo/src/we'ird \"bin\".rs"),
        ];
        let features = FeatureConfig {
            features: vec!["a".into(), "b".into()],
            all_features: false,
            no_default_features: false,
        };
        let cmd = workspace_unit_compile_cmd(&targets, "", &features);
        assert_eq!(cmd[..2], ["sh", "-c"]);
        assert_eq!(
            cmd[2],
            "set -eu\nshift\nexec \"$@\" --message-format=json\n"
        );
        assert_eq!(cmd[3], ARTIFACTS_MARKER);
        // Cargo's arguments are literal argv entries, never shell text.
        assert_eq!(
            cmd[5..],
            [
                "cargo",
                "test",
                "--offline",
                "--locked",
                "--workspace",
                "--lib",
                "--bins",
                "--no-run",
                "--features",
                "a,b"
            ]
        );
        let request: serde_json::Value = serde_json::from_str(&cmd[4]).unwrap();
        assert_eq!(
            request,
            serde_json::json!([
                {"package":"foo","target":"foo","kind":"lib","src":"foo/src/lib.rs",
                 "output":"unit:foo:foo","test":true},
                {"package":"foo","target":"foo","kind":"bin",
                 "src":"foo/src/we'ird \"bin\".rs","output":"bin:foo:foo","test":true},
            ])
        );
        // The request is part of the command and therefore the action identity.
        let fewer = workspace_unit_compile_cmd(&targets[..1], "", &features);
        assert_ne!(fewer, cmd);
        assert_eq!(fewer[5..8], ["cargo", "test", "--offline"]);
        assert!(fewer.iter().any(|arg| arg == "--lib"));
        assert!(!fewer.iter().any(|arg| arg == "--bins"));
        let renamed = [
            unit_target("foo", "foo", false, "foo/src/lib.rs"),
            unit_target("foo", "foo", true, "foo/src/main.rs"),
        ];
        assert_ne!(workspace_unit_compile_cmd(&renamed, "", &features), cmd);
    }

    #[test]
    fn env_merge_conflict_on_different_value_is_a_hard_error() {
        let mut base = BTreeMap::from([("PKG_CONFIG_PATH".to_owned(), "/openssl/pc".to_owned())]);
        let err = merge_toolchain_env(
            &mut base,
            BTreeMap::from([("PKG_CONFIG_PATH".to_owned(), "/libpq/pc".to_owned())]),
            "postgresql",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("PKG_CONFIG_PATH"), "names the key: {msg}");
        assert!(msg.contains("conflict"), "calls it a conflict: {msg}");
    }

    #[test]
    fn lto_debuginfo_and_coverage_map_to_codegen_flags() {
        let axes = AxisValues {
            lto: Lto::Thin,
            debug_info: DebugInfo::None,
            coverage: Coverage::On,
            ..Default::default()
        };
        assert_eq!(
            rustflags(&axes),
            "-Clto=thin -Cdebuginfo=0 -Cinstrument-coverage"
        );
    }

    #[test]
    fn line_tables_and_full_lto() {
        let axes = AxisValues {
            lto: Lto::Full,
            debug_info: DebugInfo::LineTablesOnly,
            ..Default::default()
        };
        assert_eq!(rustflags(&axes), "-Clto=fat -Cdebuginfo=1");
    }

    #[test]
    fn sanitizer_maps_to_unstable_flag() {
        let axes = AxisValues {
            sanitizer: Sanitizer::Address,
            ..Default::default()
        };
        assert_eq!(rustflags(&axes), "-Zsanitizer=address");
    }

    #[test]
    fn only_remapped_builds_need_a_separate_warm_target() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "#[test]\nfn ok() {}\n").unwrap();
        std::fs::write(ws.join("tests/it.rs"), "#[test]\nfn it() {}\n").unwrap();

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let label = Label::parse("//:ws").unwrap();

        let attrs = Attrs::builder().build();
        for debug_info in [DebugInfo::Full, DebugInfo::None] {
            let config = Configuration::new(
                Platform::new("host", "host"),
                AxisValues {
                    exec_mode: ExecMode::Incremental,
                    debug_info,
                    ..Default::default()
                },
            );
            let tc = TestContext::new().host_toolchains(true);
            let ctx = tc.context(label.clone(), &attrs, &config, &ws, &cas, &[]);
            let plan = CargoWorkspace.analyze(&ctx).unwrap();
            let state = |prefix: &str| {
                plan.actions
                    .iter()
                    .find(|a| a.name().starts_with(prefix))
                    .unwrap()
                    .state_owner()
                    .unwrap()
                    .key
            };
            assert_eq!(
                state("cargo_workspace build ") != state("cargo_workspace check "),
                cfg!(target_os = "macos") && debug_info == DebugInfo::None
            );
        }
    }

    /// Only the build action delivers rlibs, so only it asks Cargo to embed
    /// metadata, as a Cargo argument rather than environment that rustc and
    /// the compiler cache would see.
    #[test]
    fn only_the_build_requests_embedded_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "#[test]\nfn ok() {}\n").unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let label = Label::parse("//:ws").unwrap();
        let attrs = Attrs::builder().build();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());
        let tc = TestContext::new().host_toolchains(true);
        let ctx = tc.context(label, &attrs, &config, &ws, &cas, &[]);
        let plan = CargoWorkspace.analyze(&ctx).unwrap();
        for action in &plan.actions {
            let command = action.command();
            let flagged = command
                .windows(2)
                .any(|w| w[0] == "--config" && w[1].starts_with("unstable.embed-metadata"));
            let build = action.name().starts_with("cargo_workspace build ");
            assert_eq!(flagged, build, "{}: {command:?}", action.name());
            if build {
                assert_eq!(command[3], ARTIFACTS_MARKER);
                assert_eq!(
                    command[5..9],
                    ["cargo", "build", "--config", "unstable.embed-metadata=true"]
                );
            }
            assert!(!action.env().keys().any(|k| k.starts_with("CARGO_UNSTABLE")));
        }
    }

    #[test]
    fn shared_test_artifacts_env_and_action_key_follow_eligibility_and_platform() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "#[test]\nfn ok() {}\n").unwrap();
        std::fs::write(ws.join("tests/it.rs"), "#[test]\nfn it() {}\n").unwrap();

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let label = Label::parse("//:ws").unwrap();

        let analyze = |exec_mode: ExecMode,
                       opt_level: OptLevel,
                       attrs: &Attrs,
                       subtarget: Option<&str>,
                       options: CargoTestOptions| {
            let config = Configuration::new(
                Platform::new("host", "host"),
                AxisValues {
                    opt_level,
                    exec_mode,
                    ..Default::default()
                },
            );
            let tc = TestContext::new().host_toolchains(true);
            let ctx = tc
                .context(label.clone(), attrs, &config, &ws, &cas, &[])
                .with_requested_subtarget(subtarget)
                .with_cargo_tests(options);
            CargoWorkspace.analyze(&ctx)
        };

        let attrs = Attrs::builder()
            .value("incremental_tests", AttrValue::Bool(true))
            .build();
        let selected = Some("test:unit:app");
        for (mode, profile, selector, preference, eligible) in [
            (ExecMode::Incremental, OptLevel::Debug, selected, None, true),
            (
                ExecMode::Incremental,
                OptLevel::Debug,
                selected,
                Some(true),
                true,
            ),
            (
                ExecMode::Incremental,
                OptLevel::Debug,
                selected,
                Some(false),
                false,
            ),
            (ExecMode::Hermetic, OptLevel::Debug, selected, None, false),
            (
                ExecMode::Incremental,
                OptLevel::Release,
                selected,
                None,
                false,
            ),
            (ExecMode::Incremental, OptLevel::Debug, None, None, false),
        ] {
            let run = |shared_test_artifacts| {
                analyze(
                    mode,
                    profile,
                    &attrs,
                    selector,
                    CargoTestOptions {
                        incremental_tests: preference,
                        shared_test_artifacts,
                        ..Default::default()
                    },
                )
                .unwrap()
            };
            let (off, on) = (run(false), run(true));
            assert_eq!(off.actions.len(), on.actions.len());
            assert!(on.actions.iter().any(|a| a.is_test()));
            for (a, b) in off.actions.iter().zip(&on.actions) {
                let shared = eligible && cfg!(target_os = "linux") && b.is_test();
                assert!(!a.env().contains_key("ANNEAL_SHARED_TEST_ARTIFACTS"));
                assert_eq!(b.env().contains_key("ANNEAL_SHARED_TEST_ARTIFACTS"), shared);
                assert_eq!(action_digest(a) != action_digest(b), shared);
            }
        }

        let forged_env = Attrs::builder()
            .value(
                "env",
                AttrValue::Dict(BTreeMap::from([(
                    "ANNEAL_SHARED_TEST_ARTIFACTS".to_owned(),
                    AttrValue::String("1".to_owned()),
                )])),
            )
            .build();
        let err = analyze(
            ExecMode::Incremental,
            OptLevel::Debug,
            &forged_env,
            Some("test:unit:app"),
            CargoTestOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("ANNEAL_SHARED_TEST_ARTIFACTS"),
            "expected reserved env error, got: {err}"
        );
    }

    #[test]
    fn exclude_omits_nested_workspaces_and_validates_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::create_dir_all(ws.join("spikes/sub/src")).unwrap();
        std::fs::create_dir_all(ws.join("docs/benchmarks")).unwrap();
        std::fs::create_dir_all(ws.join("docs/guide")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(
            ws.join("spikes/Cargo.toml"),
            "[workspace]\nmembers = [\"sub\"]\n",
        )
        .unwrap();
        std::fs::write(ws.join("spikes/sub/src/lib.rs"), "pub fn spike() {}\n").unwrap();
        std::fs::write(ws.join("docs/benchmarks/data.jsonl"), "{}\n").unwrap();
        std::fs::write(ws.join("docs/guide/intro.md"), "# Guide\n").unwrap();

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let label = Label::parse("//:ws").unwrap();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());

        let attrs = Attrs::builder()
            .strings("exclude", ["spikes", "docs/benchmarks/"])
            .build();
        let tc = TestContext::new().host_toolchains(true);
        let ctx = tc.context(label.clone(), &attrs, &config, &ws, &cas, &[]);
        let analysis = CargoWorkspace.analyze(&ctx).unwrap();
        let build = analysis
            .actions
            .iter()
            .find(|a| a.name() == "cargo_workspace build //:ws")
            .unwrap();
        let inputs: std::collections::BTreeSet<&str> =
            build.inputs().keys().map(String::as_str).collect();
        assert!(inputs.contains("Cargo.toml"));
        assert!(inputs.contains("src/lib.rs"));
        assert!(inputs.contains("docs/guide/intro.md"));
        assert!(!inputs.contains("spikes/Cargo.toml"));
        assert!(!inputs.contains("spikes/sub/src/lib.rs"));
        assert!(!inputs.contains("docs/benchmarks/data.jsonl"));

        for bad in ["", "../outside", "/abs", "Cargo.toml", "Cargo.lock"] {
            let bad_attrs = Attrs::builder().strings("exclude", [bad]).build();
            let tc = TestContext::new().host_toolchains(true);
            let ctx = tc.context(label.clone(), &bad_attrs, &config, &ws, &cas, &[]);
            assert!(
                CargoWorkspace.analyze(&ctx).is_err(),
                "expected invalid exclude {bad:?} to fail"
            );
        }
    }

    #[test]
    fn clippy_and_rustfmt_extend_check_group_and_validate_args() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let label = Label::parse("//:ws").unwrap();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());

        // clippy_args without clippy = True is rejected.
        let bad_attrs = Attrs::builder()
            .strings("clippy_args", ["-D", "warnings"])
            .build();
        let tc = TestContext::new().host_toolchains(true);
        let ctx = tc.context(label.clone(), &bad_attrs, &config, &ws, &cas, &[]);
        let err = CargoWorkspace.analyze(&ctx).unwrap_err();
        assert!(err.to_string().contains("clippy_args"), "{err}");

        // With clippy and rustfmt enabled, [check] includes check, clippy, and fmt stamps.
        let attrs = Attrs::builder()
            .value("clippy", AttrValue::Bool(true))
            .strings("clippy_args", ["-D", "warnings"])
            .value("rustfmt", AttrValue::Bool(true))
            .build();
        let tc = TestContext::new().host_toolchains(true);
        let ctx = tc
            .context(label.clone(), &attrs, &config, &ws, &cas, &[])
            .with_requested_subtarget(Some("check"));
        let analysis = CargoWorkspace.analyze(&ctx).unwrap();

        let check_group = analysis.providers.groups.get("check").unwrap();
        let check_paths: std::collections::BTreeSet<_> = check_group
            .files
            .iter()
            .map(|f| f.path.to_string_lossy().into_owned())
            .collect();
        assert!(check_paths.contains("target/.anneal-check.ok"));
        assert!(check_paths.contains("target/.anneal-clippy.ok"));
        assert!(check_paths.contains("target/.anneal-fmt.ok"));
        assert!(analysis.providers.groups.contains_key("clippy"));
        assert!(analysis.providers.groups.contains_key("fmt"));

        let clippy = analysis
            .actions
            .iter()
            .find(|a| a.name() == "cargo_workspace clippy //:ws")
            .unwrap();
        assert!(clippy.command()[2].contains(
            "cargo clippy --offline --locked --workspace --all-targets -- '-D' 'warnings'"
        ));
        assert!(clippy.toolchains().contains_key("clippy"));

        let fmt = analysis
            .actions
            .iter()
            .find(|a| a.name() == "cargo_workspace fmt //:ws")
            .unwrap();
        assert!(fmt.command()[2].contains("cargo fmt --all --check"));
        assert!(fmt.toolchains().contains_key("rustfmt"));
        assert!(!fmt.has_interleaved_mutation());
    }

    #[test]
    fn test_network_reaches_every_test_run_and_no_compile() {
        use anneal_action::{CachePolicy, LocalIpc};
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "#[test]\nfn unit() {}\n").unwrap();
        std::fs::write(ws.join("tests/it.rs"), "#[test]\nfn it() {}\n").unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());
        let analyze = |attrs: &Attrs| {
            let tc = TestContext::new().host_toolchains(true);
            let label = Label::parse("//:ws").unwrap();
            let ctx = tc.context(label, attrs, &config, &ws, &cas, &[]);
            CargoWorkspace.analyze(&ctx).map(|a| a.actions)
        };
        let plain = analyze(&Attrs::default()).unwrap();
        assert!(plain.iter().all(|a| a.local_ipc() == LocalIpc::None));

        let looped = Attrs::builder().string("test_network", "loopback").build();
        let (tests, others): (Vec<_>, Vec<_>) = analyze(&looped)
            .unwrap()
            .into_iter()
            .partition(|a| a.is_test());
        assert!(tests.iter().any(|a| a.name().contains("test-run")));
        assert!(tests.iter().any(|a| a.name().contains("integration")));
        for action in &tests {
            assert!(!action.allows_network());
            if cfg!(target_os = "macos") {
                assert_eq!(action.local_ipc(), LocalIpc::HostLoopback);
                assert_eq!(action.cache_policy(), CachePolicy::NonCacheable);
            } else {
                assert_eq!(action.local_ipc(), LocalIpc::PrivateLoopback);
                assert_eq!(action.cache_policy(), CachePolicy::Deterministic);
            }
        }
        assert!(others.iter().any(|a| a.name().contains("test-compile")));
        for action in &others {
            assert_eq!(action.local_ipc(), LocalIpc::None, "{}", action.name());
            assert_eq!(action.cache_policy(), CachePolicy::Deterministic);
        }

        let bad = Attrs::builder().string("test_network", "host").build();
        assert!(analyze(&bad).unwrap_err().to_string().contains("loopback"));
    }

    #[test]
    fn exclude_integration_tests_scopes_per_package_and_validates_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("a/src")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::create_dir_all(ws.join("a/tests")).unwrap();
        std::fs::create_dir_all(ws.join("b/src")).unwrap();
        std::fs::create_dir_all(ws.join("b/tests")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"a\", \"b\"]\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("a/Cargo.toml"),
            "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("a/src/lib.rs"), "#[test]\nfn unit_a() {}\n").unwrap();
        std::fs::write(ws.join("a/tests/crash.rs"), "#[test]\nfn crash_a() {}\n").unwrap();
        std::fs::write(ws.join("a/tests/sandbox.rs"), "#[test]\nfn sb_a() {}\n").unwrap();
        std::fs::write(
            ws.join("b/Cargo.toml"),
            "[package]\nname = \"pkg-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("b/src/lib.rs"), "#[test]\nfn unit_b() {}\n").unwrap();
        std::fs::write(ws.join("b/tests/crash.rs"), "#[test]\nfn crash_b() {}\n").unwrap();

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let label = Label::parse("//:ws").unwrap();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());

        // Exclude `pkg-a:sandbox` and all of `pkg-b:*`; `pkg-a:crash` remains
        // and runs with `--package pkg-a --test crash` so `pkg-b:crash` never leaks in.
        let attrs = Attrs::builder()
            .strings("exclude_integration_tests", ["pkg-a:sandbox", "pkg-b:*"])
            .build();
        let tc = TestContext::new().host_toolchains(true);
        let ctx = tc.context(label.clone(), &attrs, &config, &ws, &cas, &[]);
        let analysis = CargoWorkspace.analyze(&ctx).unwrap();

        let integ: Vec<_> = analysis
            .actions
            .iter()
            .filter(|a| a.name().contains("integration"))
            .collect();
        assert_eq!(integ.len(), 1);
        assert_eq!(
            integ[0].name(),
            "cargo_workspace test //:ws integration pkg-a"
        );
        assert!(integ[0]
            .command()
            .windows(2)
            .any(|w| w == ["--package", "pkg-a"]));
        assert!(integ[0]
            .command()
            .windows(2)
            .any(|w| w == ["--test", "crash"]));
        assert!(!integ[0].command().iter().any(|arg| arg == "sandbox"));
        // Explicit subtargets remain addressable even when excluded from whole-workspace test.
        assert!(analysis
            .providers
            .groups
            .contains_key("test:integration:pkg-b:crash"));

        // Invalid entries fail loudly.
        for bad in [
            "no-colon",
            "missing-pkg:*",
            "pkg-a:nonexistent",
            "pkg-a:a:b",
        ] {
            let bad_attrs = Attrs::builder()
                .strings("exclude_integration_tests", [bad])
                .build();
            let tc = TestContext::new().host_toolchains(true);
            let ctx = tc.context(label.clone(), &bad_attrs, &config, &ws, &cas, &[]);
            assert!(
                CargoWorkspace.analyze(&ctx).is_err(),
                "expected invalid exclude_integration_tests {bad:?} to fail"
            );
        }
    }

    #[test]
    fn test_toolchains_attach_only_to_test_execution_actions() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        crate::toolchain::seed_analysis_tools(&ws);
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "#[test]\nfn ok() {}\n").unwrap();
        std::fs::write(ws.join("tests/it.rs"), "#[test]\nfn it() {}\n").unwrap();

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let label = Label::parse("//:ws").unwrap();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());
        let attrs = Attrs::builder().strings("test_toolchains", ["git"]).build();
        let tc = TestContext::new().host_toolchains(true);
        let ctx = tc.context(label, &attrs, &config, &ws, &cas, &[]);
        let analysis = CargoWorkspace.analyze(&ctx).unwrap();

        for action in &analysis.actions {
            let has_git = action.toolchains().contains_key("git");
            assert_eq!(
                has_git,
                action.is_test(),
                "action {} test={} should match has_git={}",
                action.name(),
                action.is_test(),
                has_git
            );
        }
    }
}
