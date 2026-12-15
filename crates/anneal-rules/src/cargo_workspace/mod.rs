//! The `cargo_workspace` rule — wraps a Cargo workspace as a coarse outer target
//! (§13.4). Cargo remains the **opaque inner engine** (§3.2): this rule does not
//! model rustc invocations; it emits a handful of coarse actions and lets Cargo own
//! the inner loop.
//!
//! # Actions emitted
//!
//! * One coarse **`build`** action (`cargo build --workspace`), declaring each
//!   member library (`.rlib`, `cdylib`, `dylib`, `staticlib`) and each member
//!   binary executable as outputs and providers.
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
use std::path::{Path, PathBuf};

use anneal_action::{Action, ActionBuilder, Toolchain};
use anneal_core::{Axis, Coverage, DebugInfo, ExecMode, Lto, OptLevel, Sanitizer, ALL_AXES};

use self::lockfile::{fetch_action, fetch_plan, merged_cargo_config_digest, unpack_action};
use self::metadata::workspace_crates;
use crate::axis::{configure_axis_action, AxisFlagMap, FlagSink};
use crate::context::RuleContext;
use crate::diagnostics;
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
// Retire warm trees and cached results that may contain writes from test runs.
const CARGO_BUILD_EPOCH: u32 = 4;

/// Fetch mode stages a single merged config alongside the package trees.
const FETCH_IGNORED_DIRS: &[&str] = &["target", ".git", ".anneal", ".cargo"];

const SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("warm_tests", AttrType::Bool),
    AttrSchema::optional("incremental_tests", AttrType::Bool),
    AttrSchema::optional("reuse_test_dependencies", AttrType::Bool),
    AttrSchema::optional("data", AttrType::LabelOrMap),
    AttrSchema::optional("git_sources", AttrType::Dict),
    AttrSchema::optional("proc_macro_inputs", AttrType::StringList),
    AttrSchema::optional("vendor_proc_macro_inputs", AttrType::StringList),
    AttrSchema::optional("native_libs", AttrType::StringList),
    AttrSchema::optional("features", AttrType::StringList),
    AttrSchema::optional("all_features", AttrType::Bool),
    AttrSchema::optional("no_default_features", AttrType::Bool),
    AttrSchema::optional("env", AttrType::Dict),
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
        let toolchain =
            diagnostics::time("cargo_workspace.toolchain.rust", || rust_toolchain(ctx))?;
        let runtime = diagnostics::time("cargo_workspace.toolchain.runtime", || {
            resolve_base_runtime(ctx)
        })?;

        // Fetch mode (§FOD) assembles the locked dependencies from pinned archives.
        let fetch_deps = diagnostics::time("cargo_workspace.fetch_plan", || fetch_plan(ctx))?;
        let ignored = if fetch_deps.is_some() {
            FETCH_IGNORED_DIRS
        } else {
            IGNORED_DIRS
        };
        let sources = diagnostics::time("cargo_workspace.source_tree", || {
            ctx.source_tree(Path::new("."), ignored)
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

        let user_env = ctx.attrs().string_map_opt("env")?;
        crate::rules::validate_user_env("cargo_workspace", &user_env)?;
        for reserved in [
            "CARGO_INCREMENTAL",
            "RUSTFLAGS",
            "ANNEAL_CARGO_BUILD_EPOCH",
            "ANNEAL_TEST_VENDOR",
            "ANNEAL_TEST_VENDOR_LIBS",
            "ANNEAL_TEST_DEPENDENCIES",
            "ANNEAL_TEST_SEED",
            "ANNEAL_INCREMENTAL_TEST",
            "ANNEAL_TEST_LAUNCH_VERSION",
            "ANNEAL_SHARED_TEST_ARTIFACTS",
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

        let merged_config = fetch_deps
            .as_ref()
            .map(|deps| merged_cargo_config_digest(ctx, deps))
            .transpose()?;
        let incremental = ctx.config().axes().exec_mode == ExecMode::Incremental;
        let target_state = if !incremental {
            None
        } else {
            Some(ctx.declare_state(PersistentStateDecl {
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
            })?)
        };
        let label = ctx.label().clone();

        let data: Vec<Artifact> = diagnostics::time("cargo_workspace.data_deps", || {
            resolve_routed_deps(ctx, "data", "cargo_workspace")
        })?;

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
        let incremental_test = incremental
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
        let seed_tests = incremental
            && options.seed_test_target.unwrap_or(warm_tests)
            && cfg!(target_os = "linux")
            && !incremental_test;
        let reuse_vendor = incremental
            && options.reuse_vendor.unwrap_or(warm_tests)
            && cfg!(target_os = "macos")
            && !vendor.is_empty();
        let reuse_dependencies = reuse_dependencies
            && (!vendor.is_empty() || sources.iter().any(|a| a.path.starts_with("vendor")));
        let test_action = |name, command| {
            workspace_action(name, command)
                .mutate_state_opt(target_state.as_ref().filter(|_| seed_tests))
                .map(|builder| {
                    // Mutate-state grants are excluded from action identity.
                    // A private target can be visible to a test, so partition
                    // verdicts from tests requiring an empty starting target.
                    let builder = if seed_tests {
                        builder.env("ANNEAL_TEST_SEED", "1")
                    } else if reuse_vendor {
                        builder.env("ANNEAL_TEST_VENDOR", "1")
                    } else {
                        builder
                    };
                    // Version the changed macro environment and separate
                    // these verdicts and checkpoints from pre-reuse runs.
                    let builder =
                        if incremental_test && env.contains_key("ANNEAL_VENDOR_MACRO_INPUTS") {
                            builder.env("ANNEAL_TEST_VENDOR_LIBS", "1")
                        } else {
                            builder
                        };
                    let builder = if incremental_test {
                        let mut builder = builder
                            .env("CARGO_INCREMENTAL", "1")
                            .env("ANNEAL_INCREMENTAL_TEST", "1")
                            .env("ANNEAL_TEST_LAUNCH_VERSION", "1");
                        if reuse_dependencies {
                            builder = builder.env("ANNEAL_TEST_DEPENDENCIES", "1");
                        }
                        if cfg!(target_os = "linux") && options.shared_test_artifacts {
                            builder.env("ANNEAL_SHARED_TEST_ARTIFACTS", "1")
                        } else {
                            builder
                        }
                    } else {
                        builder
                    };
                    builder.test_action()
                })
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
                let mut bin_artifacts: Vec<Artifact> = Vec::new();
                let mut lib_artifacts: Vec<Artifact> = Vec::new();
                for c in &crates {
                    let mut crate_libs: Vec<Artifact> = Vec::new();
                    if let Some(lib_name) = &c.rlib_name {
                        let out_rel = format!("target/{profile_dir}/lib{lib_name}.rlib");
                        declared_outputs
                            .push((PathBuf::from(&out_rel), anneal_action::ArtifactKind::File));
                        crate_libs.push(Artifact {
                            path: PathBuf::from(format!("lib{lib_name}.rlib")),
                            source: ArtifactSource::Output {
                                action: build_id.clone(),
                                name: out_rel,
                            },
                            kind: anneal_action::ArtifactKind::File,
                        });
                    }
                    for extra in &c.extra_lib_files {
                        let out_rel = format!("target/{profile_dir}/{extra}");
                        declared_outputs
                            .push((PathBuf::from(&out_rel), anneal_action::ArtifactKind::File));
                        crate_libs.push(Artifact {
                            path: PathBuf::from(extra),
                            source: ArtifactSource::Output {
                                action: build_id.clone(),
                                name: out_rel,
                            },
                            kind: anneal_action::ArtifactKind::File,
                        });
                    }
                    if !crate_libs.is_empty() {
                        lib_artifacts.extend(crate_libs.iter().cloned());
                        groups.insert(format!("lib:{}", c.name), FileSet { files: crate_libs });
                    }
                    for bin in &c.bins {
                        let out_rel = format!("target/{profile_dir}/{}", bin.name);
                        declared_outputs.push((
                            PathBuf::from(&out_rel),
                            anneal_action::ArtifactKind::Executable,
                        ));
                        let bin_art = Artifact {
                            path: PathBuf::from(&bin.name),
                            source: ArtifactSource::Output {
                                action: build_id.clone(),
                                name: out_rel,
                            },
                            kind: anneal_action::ArtifactKind::Executable,
                        };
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
                    cargo_args("build", None, None, release_flag, &feature_cfg)
                };

                let mut build = compile_action(build_id.clone(), build_cmd)?;
                // Darwin's linker embeds absolute object paths in Mach-O debug maps,
                // even when rustc remaps source paths. Keep those results local to
                // the checkout. Stamps and portable compiler inputs can still share.
                if cfg!(target_os = "macos")
                    && ctx.config().axes().debug_info != DebugInfo::None
                    && !groups.is_empty()
                {
                    let root = ctx.workspace_root().canonicalize().map_err(|error| {
                        RuleError::Message(format!("cannot resolve Cargo workspace root: {error}"))
                    })?;
                    build = build
                        .result_scope(anneal_core::Digest::of(root.as_os_str().as_encoded_bytes()));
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
        groups.insert(
            "check".to_owned(),
            FileSet {
                files: vec![Artifact {
                    path: stamp.into(),
                    source: ArtifactSource::Output {
                        action: check_id,
                        name: stamp.into(),
                    },
                    kind: anneal_action::ArtifactKind::File,
                }],
            },
        );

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
                if ctx.requested_subtarget() == Some("check") {
                    return Ok(());
                }

                // Explicit --test names apply to every selected package, including
                // disabled siblings, and error if required features are inactive.
                // In those cases let Cargo resolve eligibility and run both kinds
                // once, preserving workspace feature unification and target cfgs.
                let tests = || crates.iter().flat_map(|c| &c.integration_tests);
                let names: BTreeSet<_> = tests().filter(|t| t.testable).map(|t| &t.name).collect();
                let combined = tests().any(|t| {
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
                    let body = workspace_unit_compile_body(
                        &unit_targets,
                        release_flag,
                        &feature_shell_flags,
                    );
                    let mut compile = compile_action(compile_id.clone(), shell_cmd(&body))?;
                    for t in &unit_targets {
                        compile = compile.output_executable(t.out_name.clone(), t.bin_path.clone());
                    }
                    actions.push(compile.try_build()?);

                    for t in &unit_targets {
                        actions.push(build_unit_test_run(&compile_id, t, &setup, ctx.config())?);
                    }
                }

                // Doc tests: one coarse workspace action when any crate has doctests.
                if crates.iter().any(|c| c.has_lib_doctests) {
                    let doc = test_action(
                        format!("cargo_workspace test {label} doc"),
                        cargo_args("test", None, Some("--doc"), release_flag, &feature_cfg),
                    );
                    actions.push(doc?.try_build()?);
                }

                if !names.is_empty() {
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
    target_name: String,
    src_rel: String,
    out_name: String,
    bin_path: PathBuf,
    run_id: String,
}

/// Build the per-binary `test-run` action for one unit/bin-unit test executable.
fn build_unit_test_run(
    compile_id: &str,
    target: &UnitTestTarget,
    setup: &CargoActionEnv<'_>,
    config: &anneal_core::Configuration,
) -> Result<Action, RuleError> {
    let mut run = Action::builder(target.run_id.clone(), vec!["./test-bin".to_owned()])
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
    Ok(run.configured(config.clone(), Vec::new()).try_build()?)
}

/// Shell body for the single coarse workspace unit `test-compile` action:
/// compiles all workspace `--lib` and/or `--bins` test targets in one Cargo
/// invocation and extracts each target's exact executable from
/// `--message-format=json` using package ID, target name, kind, and relative
/// `src_path`.
fn workspace_unit_compile_body(
    targets: &[UnitTestTarget],
    release_flag: &str,
    feature_shell_flags: &str,
) -> String {
    let any_lib = targets.iter().any(|t| !t.is_bin);
    let any_bin = targets.iter().any(|t| t.is_bin);
    let selectors = match (any_lib, any_bin) {
        (true, true) => "--lib --bins",
        (true, false) => "--lib",
        (false, true) => "--bins",
        (false, false) => unreachable!("targets is non-empty"),
    };

    let mut body = format!(
        "cargo test --workspace {selectors} --no-run --offline --locked{release_flag}{feature_shell_flags} --message-format=json > artifacts.json\n"
    );
    for t in targets {
        let pkg_re = regex_escape_ere(&t.pkg);
        let kind_filter = if t.is_bin {
            "grep -F '\"kind\":[\"bin\"]'"
        } else {
            "grep -E '\"kind\":\\[[^]]*\"(lib|rlib|cdylib|dylib|staticlib|proc-macro)\"'"
        };
        let src_filter = if t.src_rel.is_empty() {
            String::new()
        } else {
            format!(
                " | grep -F {}",
                shell_single_quote(&format!("/{}\"", t.src_rel))
            )
        };
        let name_filter = shell_single_quote(&format!("\"name\":\"{}\"", t.target_name));
        let pkg_filter =
            shell_single_quote(&format!("\"package_id\":\"[^\"]*(#|/|\"){pkg_re}(#|@| )"));
        let parent = t
            .bin_path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_owned());

        body.push_str(&format!(
            "bin=$(grep -F '\"reason\":\"compiler-artifact\"' artifacts.json \
             | grep -F '\"test\":true' \
             | grep -F '\"executable\":\"/' \
             | grep -E {pkg_filter} \
             | grep -F {name_filter} \
             | {kind_filter}{src_filter} \
             | grep -o '\"executable\":\"[^\"]*\"' | head -1 \
             | sed 's/^\"executable\":\"//; s/\"$//')\n\
             test -n \"$bin\"\n\
             mkdir -p {parent}\n\
             cp \"$bin\" {}\n",
            t.bin_path.display()
        ));
    }
    body
}

/// Escape characters that are special in POSIX Extended Regular Expressions (`grep -E`).
fn regex_escape_ere(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(
            ch,
            '.' | '[' | ']' | '{' | '}' | '(' | ')' | '*' | '+' | '?' | '|' | '^' | '$' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Safely wrap a literal string in POSIX single quotes (`'` → `'\''`).
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

struct CargoActionEnv<'a> {
    vendor: &'a [(PathBuf, String)],
    toolchain: &'a Toolchain,
    runtime: &'a Toolchain,
    native_libs: &'a [Toolchain],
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

#[cfg(test)]
mod tests {
    use super::{merge_toolchain_env, CargoWorkspace};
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
    fn shared_test_artifacts_env_and_action_key_follow_eligibility_and_platform() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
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
}
