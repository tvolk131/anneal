//! The `cargo_workspace` rule — wraps a Cargo workspace as a coarse outer target
//! (§13.4). Cargo remains the **opaque inner engine** (§3.2): this rule does not
//! model rustc invocations; it emits a handful of coarse actions and lets Cargo own
//! the inner loop.
//!
//! # Actions emitted
//!
//! * One coarse **`build`** action (`cargo build --workspace`), declaring each
//!   member library's `.rlib` and each member binary executable as outputs and
//!   providers.
//! * Per `(crate, test_type)` (§12.2), for the types a crate has:
//!   * **unit** (`--lib`) and **bin unit** (`--bin <name>`): a **compile/run split**
//!     (§12.3). The compile action runs `cargo test --no-run --message-format=json`,
//!     extracts the test binary, and copies it to a stable logical `test-bin` output.
//!     The run action consumes that binary (an action-graph edge) and executes it,
//!     recording `results.txt` with `ANNEAL_TEST_EXIT`. Because the run action's cache
//!     key is the *content* of the binary, an unrelated edit busts the compile cache
//!     but the run still **hits** — tests don't re-run when the binary is unchanged.
//!   * **doc** (`--doc`): a single action capturing `results.txt` with
//!     `ANNEAL_TEST_EXIT`. Doc tests produce no reusable binary (§12.3), so they are
//!     not split.
//!   * **integration** (`--tests`): a single action capturing `results.txt` with
//!     `ANNEAL_TEST_EXIT` (multi-binary split deferred).
//!
//! All cargo actions are **snapshot based** (§8.2): Cargo's `target/` is restored
//! before and saved after, so compilation is incremental across runs. They share one
//! snapshot key (toolchain, lockfile, triple, profile). `CARGO_INCREMENTAL=0` keeps
//! builds reproducible (rustc incremental codegen is not bit-stable), a precondition
//! for the §1.4 correctness-neutral invariant.
//!
//! # Dependency acquisition: pre-vendored, or hash-pinned fetch (§FOD)
//!
//! Two ways the workspace's crates.io dependencies reach the sealed `--offline` build:
//!
//! * **Pre-vendored** — a committed `vendor/` + `.cargo/config.toml` (from `cargo
//!   vendor`); `source_tree` materializes them and cargo reads them offline. No fetch.
//! * **Fetch mode** — no committed `vendor/`, but a `Cargo.lock` lists crates.io deps.
//!   Each crate becomes a **fixed-output fetch** (`CachePolicy::FixedOutput`) pinned to
//!   its lockfile checksum, and the compiling actions assemble a vendor tree from the
//!   fetched `.crate` blobs in-sandbox before building. The build is keyed on the
//!   workspace sources + the `.crate` digests (= the lockfile checksums), **not** on
//!   thousands of individual vendored files — so a committed `vendor/` isn't required and
//!   the per-build input-handling cost is O(workspace sources), not O(vendored files).
//!
//! # Native libraries (`native_libs`)
//!
//! A workspace that links a prebuilt native library (`libpq`, `openssl`, `zlib`, …
//! via a `-sys` crate) names it in `native_libs`, by toolchain-manifest key. Each
//! resolves to a native-lib toolchain whose closure mounts read-only and whose env
//! (`PKG_CONFIG_PATH`, …) + `pkg-config` bin dir join the compiling actions, so the
//! `-sys` build script discovers it; its roots also mount on the test-run action
//! (dynamic libs are needed at runtime). The library is declared, not inferred — no
//! auto-mapping of `-sys` crates to nixpkgs attrs (§Q3). Bundled-C crates (`ring`)
//! need none of this; they compile their own C with the toolchain.
//!
//! The `lto`/`debug_info`/`sanitizer`/`coverage` axes map into `RUSTFLAGS` via
//! [`CargoWorkspace::axis_flags`] (§13.6); `opt_level` rides the Cargo profile.
//!
//! Deferred: integration multi-binary split, separately-addressable test targets;
//! `opt_level` as a typed map entry rather than the explicit `extra_consumed` (a
//! `FlagSink::CliArg` for `--release`); in fetch mode, git/`path`-registry deps and
//! non-crates.io registries (vendor those), and a generated lockfile (needs the
//! staged-graph pass).

mod lockfile;
mod metadata;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anneal_action::{Action, ActionBuilder, Toolchain};
use anneal_core::{Axis, Coverage, DebugInfo, ExecMode, Lto, OptLevel, Sanitizer, ALL_AXES};

use self::lockfile::{assembly_prelude, fetch_action, fetch_plan, vendor_state_shard, with_crates};
use self::metadata::workspace_crates;
use crate::axis::{configure_axis_action, AxisFlagMap, FlagSink};
use crate::context::RuleContext;
use crate::diagnostics;
use crate::providers::{route_data_inputs, Artifact, ArtifactSource, FileSet, ProviderSet};
use crate::rule::{Analysis, Rule, RuleError};
use crate::schema::{AttrSchema, AttrType};
use crate::state::{Attestation, Concurrency, PersistentStateDecl, StateActionExt, StateKind};
use crate::toolchain::{
    resolve_base_runtime, resolve_named_toolchain, resolve_toolchain, resolve_toolchain_env,
};

/// Directories never treated as build inputs.
const IGNORED_DIRS: &[&str] = &["target", ".git", ".anneal"];

/// In fetch mode we also ignore a committed `.cargo/` — the rule generates a fresh
/// `.cargo/config.toml` (the vendored-source replacement) in the sandbox, and a
/// materialized read-only copy would block that write.
const FETCH_IGNORED_DIRS: &[&str] = &["target", ".git", ".anneal", ".cargo"];

/// `data` consumes other targets' file outputs — a `nickel_eval`'s generated JSON, or
/// a `filegroup`'s plain source files — materializing them into the workspace tree as
/// package-local inputs the Rust code reads at build time (`include_str!`, `build.rs`,
/// …; §14.1, §14.6). This is the inner-tool-only case: Cargo/rustc read the content at
/// execution; Anneal never introspects it at analysis. (A generated `Cargo.toml`, which
/// the rule *would* parse at analysis, is the §14.6 staged-pass case, not an edge.)
/// `native_libs` names extra Nix-provided native libraries this workspace links —
/// `libpq`, `openssl`, `zlib`, … — by their **toolchain-manifest key** (declared in
/// the consuming flake, e.g. via `mkNativeLibToolchain`), *not* a label. Each
/// contributes read-only roots (the library's closure, mounted into the build) and
/// env (PATH / `PKG_CONFIG_PATH` / link flags) to the compiling actions, so a `-sys`
/// crate's build script finds the library. An unknown name is an analysis error; an
/// env-var collision across two libraries is a hard error (compose them into one
/// toolchain in the flake). This is the declared-not-inferred path (no auto-mapping
/// of `-sys` crates to nixpkgs attrs).
const SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("data", AttrType::LabelList),
    AttrSchema::optional("native_libs", AttrType::StringList),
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
    /// flags per node — replacing the hand-written `rustflags_for` + `ALL_AXES`-consumed
    /// pair, and dropping `exec_mode` (correctness-neutral; it gates a state grant, not a
    /// flag) from the output key. Each renderer takes only its own axis's value, so it
    /// cannot read another field — the consumed set and the real flag dependencies are
    /// guaranteed equal. The match arms are the rustc spellings (the rule's knowledge).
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

        // Fetch mode (§FOD): no committed vendor/, but a lockfile with crates.io deps →
        // hash-pin-fetch each crate and assemble a vendor tree in-sandbox. Decided first
        // because it changes which directories count as build inputs.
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

        // Workspace `native_libs`: extra Nix-provided native libraries this
        // workspace links (libpq, openssl, …), each named by manifest toolchain
        // key. Resolved to toolchains whose roots mount into the build and whose
        // env joins the compiling actions; their bin dirs (e.g. `pkg-config`)
        // also join PATH. Unknown name → analysis error.
        let native_lib_names = ctx.attrs().string_list_opt("native_libs")?;
        let mut native_libs: Vec<Toolchain> = Vec::with_capacity(native_lib_names.len());
        let mut env = resolve_toolchain_env(ctx, "rust")?;
        for name in native_lib_names {
            let (tc, lib_env) = resolve_named_toolchain(ctx, name)?;
            native_libs.push(tc);
            merge_toolchain_env(&mut env, lib_env, name)?;
        }

        // Axis→flag mapping (§13.6): the framework renders RUSTFLAGS from this map and
        // derives each compiling action's consumed_axes from it (∪ OptLevel — a non-flag
        // axis that still changes the binary, see `configure_axis_action` calls below).
        // exec_mode is deliberately absent: it gates a state grant, not a flag, and is
        // correctness-neutral, so it must not enter the output cache key.
        let axis_map = self.axis_flags();

        // The shared environment every compiling/linking cargo action runs with.
        // Built once; only the action name and command vary per action.
        let setup = CargoActionEnv {
            toolchain: &toolchain,
            runtime: &runtime,
            native_libs: &native_libs,
            env: &env,
        };

        let crates = diagnostics::time("cargo_workspace.workspace_crates", || {
            workspace_crates(ctx, &toolchain, &sources)
        })?;
        // The typed form of the old coarse snapshot key (DESIGN.md §2.1 /
        // Appendix A ruling 4): `target/` is **interleaved** state — mutated by
        // the very actions that read it — so declaring it carries the
        // attestation, and the epoch folds into the state key so a discovered
        // cargo-soundness bug revokes every warm tree derived under it.
        // Declared only under `ExecMode::Incremental` (§4.4): the Hermetic arm
        // of this rule emits the same actions with no state grant — cold,
        // deterministic, promotable under full enforcement. That asymmetry is
        // the §2.4 dev-loop/shared-cache reconciliation, per-rule-interpreted.
        let incremental = ctx.config().axes().exec_mode == ExecMode::Incremental;
        let target_state = if !incremental {
            None
        } else {
            Some(ctx.declare_state(PersistentStateDecl {
                namespace: "cargo-target",
                shard: diagnostics::time("cargo_workspace.state_shard", || {
                    target_state_shard(&toolchain, &runtime, &native_libs, &sources, ctx)
                }),
                kind: StateKind::Interleaved {
                    concurrency: Concurrency::Exclusive,
                    attestation: Attestation {
                        epoch: 1,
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

        // Inputs from `data` deps (§14.6, inner-tool-only): every file a dependency
        // provides — generated output or plain source — is materialized into the build
        // tree at its path, as a content-addressed input. Added to every *compiling*
        // action (the test-run action only executes a binary, so it needs nothing here).
        let data: Vec<Artifact> = diagnostics::time("cargo_workspace.data_deps", || {
            ctx.deps()
                .iter()
                .filter_map(|dep| dep.providers.files.as_ref())
                .flat_map(|file_set| file_set.files.iter().cloned())
                .collect()
        });

        let mut actions = Vec::new();

        // --- fixed-output fetch actions + phase-separated vendor assembly (fetch mode) ---
        // Each crates.io dep becomes a native FixedOutput fetch; a single phase-separated
        // `vendor` action unpacks every `.crate` tarball ONCE into `["vendor", ".cargo"]`,
        // and all compiling actions read that state instead of re-untarring per action.
        let mut vendor_state = None;
        diagnostics::time(
            "cargo_workspace.fetch_actions",
            || -> Result<(), RuleError> {
                if let Some(deps) = &fetch_deps {
                    for dep in deps {
                        actions.push(fetch_action(dep)?);
                    }
                    let state = ctx.declare_state(PersistentStateDecl {
                        namespace: "cargo-vendor",
                        shard: vendor_state_shard(&runtime, deps),
                        kind: StateKind::PhaseSeparated,
                        paths: vec![PathBuf::from("vendor"), PathBuf::from(".cargo")],
                    })?;
                    let vendor = with_crates(
                        Action::builder(
                            format!("cargo_workspace vendor {label}"),
                            shell_cmd(&assembly_prelude(deps)),
                        )
                        .toolchain(runtime.clone())
                        .platform_independent()
                        .configured(ctx.config().clone(), Vec::new()),
                        deps,
                    )
                    .produce_state(&state)?
                    .try_build()?;
                    actions.push(vendor);
                    vendor_state = Some(state);
                }
                Ok(())
            },
        )?;

        // --- coarse build action ---
        // The workspace's exposed artifacts, collected while building the
        // build action below.
        let mut provided: Vec<Artifact> = Vec::new();
        diagnostics::time(
            "cargo_workspace.build_action",
            || -> Result<(), RuleError> {
                let build_cmd = cargo_args("build", None, None, release_flag);
                let build_id = format!("cargo_workspace build {label}");
                let mut build = route_data_inputs(
                    with_sources(cargo_builder(build_id.clone(), build_cmd, &setup), &sources),
                    &data,
                );
                for c in &crates {
                    if let Some(lib_name) = &c.rlib_name {
                        let lib = format!("lib{lib_name}.rlib");
                        let out = PathBuf::from(format!("target/{profile_dir}/{lib}"));
                        let name = out.to_string_lossy().into_owned();
                        build = build.output(name.clone(), out.clone());
                        // The workspace's exposed interface: its compiled libs and
                        // binaries. Providers are how demand selection (and
                        // dependents) find the build's outputs.
                        provided.push(Artifact {
                            path: out,
                            source: ArtifactSource::Output {
                                action: build_id.clone(),
                                name,
                            },
                            kind: anneal_action::ArtifactKind::File,
                        });
                    }
                    for bin in &c.bins {
                        let out = PathBuf::from(format!("target/{profile_dir}/{}", bin.name));
                        let name = out.to_string_lossy().into_owned();
                        build = build.output(name.clone(), out.clone());
                        provided.push(Artifact {
                            path: out,
                            source: ArtifactSource::Output {
                                action: build_id.clone(),
                                name,
                            },
                            kind: anneal_action::ArtifactKind::File,
                        });
                    }
                }
                actions.push(
                    configure_axis_action(build, ctx.config(), &axis_map, &[Axis::OptLevel])
                        .read_state_opt(vendor_state.as_ref())?
                        .mutate_state_opt(target_state.as_ref())?
                        .try_build()?,
                );
                Ok(())
            },
        )?;

        // --- per-(crate, test_type) actions ---
        diagnostics::time(
            "cargo_workspace.test_actions",
            || -> Result<(), RuleError> {
                for c in &crates {
                    if c.has_lib_unit_tests {
                        // unit (--lib): compile/run split.
                        let compile_id =
                            format!("cargo_workspace test-compile {label} {} unit", c.name);
                        let run_id = format!("cargo_workspace test-run {label} {} unit", c.name);
                        let test_bin_path =
                            PathBuf::from(format!("target/anneal-tests/{}/test-bin", c.name));
                        let results_path =
                            PathBuf::from(format!("target/anneal-tests/{}/results.txt", c.name));
                        emit_test_compile_run_split(
                            &mut actions,
                            TestSplitSpec {
                                pkg: &c.name,
                                target_selector: "--lib",
                                compile_id,
                                run_id,
                                test_bin_path,
                                results_path,
                                release_flag,
                                setup: &setup,
                                sources: &sources,
                                data: &data,
                                axis_map: &axis_map,
                                config: ctx.config(),
                                vendor_state: vendor_state.as_ref(),
                                target_state: target_state.as_ref(),
                            },
                        )?;
                    }

                    for bin in c.bins.iter().filter(|b| b.testable) {
                        // bin unit (--bin <name>): compile/run split.
                        let compile_id = format!(
                            "cargo_workspace test-compile {label} {} bin {}",
                            c.name, bin.name
                        );
                        let run_id = format!(
                            "cargo_workspace test-run {label} {} bin {}",
                            c.name, bin.name
                        );
                        let test_bin_path = PathBuf::from(format!(
                            "target/anneal-tests/{}/bin-{}/test-bin",
                            c.name, bin.name
                        ));
                        let results_path = PathBuf::from(format!(
                            "target/anneal-tests/{}/bin-{}/results.txt",
                            c.name, bin.name
                        ));
                        let selector = format!("--bin {}", bin.name);
                        emit_test_compile_run_split(
                            &mut actions,
                            TestSplitSpec {
                                pkg: &c.name,
                                target_selector: &selector,
                                compile_id,
                                run_id,
                                test_bin_path,
                                results_path,
                                release_flag,
                                setup: &setup,
                                sources: &sources,
                                data: &data,
                                axis_map: &axis_map,
                                config: ctx.config(),
                                vendor_state: vendor_state.as_ref(),
                                target_state: target_state.as_ref(),
                            },
                        )?;
                    }

                    if c.has_lib_doctests {
                        // doc: single action capturing results.txt (no reusable binary, §12.3).
                        let results_path = PathBuf::from(format!(
                            "target/anneal-tests/{}/doc-results.txt",
                            c.name
                        ));
                        let doc = route_data_inputs(
                            with_sources(
                                cargo_builder(
                                    format!("cargo_workspace test {label} {} doc", c.name),
                                    shell_cmd(&cargo_test_capture_body(
                                        &c.name,
                                        "--doc",
                                        release_flag,
                                        &results_path,
                                    )),
                                    &setup,
                                ),
                                &sources,
                            ),
                            &data,
                        )
                        .output("results.txt", results_path);
                        let doc =
                            configure_axis_action(doc, ctx.config(), &axis_map, &[Axis::OptLevel])
                                .read_state_opt(vendor_state.as_ref())?
                                .mutate_state_opt(target_state.as_ref())?;
                        actions.push(doc.try_build()?);
                    }

                    for test_name in &c.integration_tests {
                        // Per-integration-binary compile/run split: changing one
                        // integration test only re-runs that binary, and unrelated
                        // edits hit the run cache when the test binary is unchanged.
                        let compile_id = format!(
                            "cargo_workspace test-compile {label} {} test:{test_name}",
                            c.name
                        );
                        let run_id = format!(
                            "cargo_workspace test-run {label} {} test:{test_name}",
                            c.name
                        );
                        let test_bin_path = PathBuf::from(format!(
                            "target/anneal-tests/{}/test-{test_name}-bin",
                            c.name
                        ));
                        let results_path = PathBuf::from(format!(
                            "target/anneal-tests/{}/test-{test_name}-results.txt",
                            c.name
                        ));
                        let selector = format!("--test {test_name}");
                        emit_test_compile_run_split(
                            &mut actions,
                            TestSplitSpec {
                                pkg: &c.name,
                                target_selector: &selector,
                                compile_id,
                                run_id,
                                test_bin_path,
                                results_path,
                                release_flag,
                                setup: &setup,
                                sources: &sources,
                                data: &data,
                                axis_map: &axis_map,
                                config: ctx.config(),
                                vendor_state: vendor_state.as_ref(),
                                target_state: target_state.as_ref(),
                            },
                        )?;
                    }
                }
                Ok(())
            },
        )?;

        // The routed-data view (what `anneal materialize` parks) is derived by the analyzer from
        // the `data` inputs `route_data_inputs` flagged `mirror_to_tree`; no separate field.
        let providers = if provided.is_empty() {
            ProviderSet::default()
        } else {
            ProviderSet {
                files: Some(FileSet { files: provided }),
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

struct TestSplitSpec<'a> {
    pkg: &'a str,
    target_selector: &'a str,
    compile_id: String,
    run_id: String,
    test_bin_path: PathBuf,
    results_path: PathBuf,
    release_flag: &'a str,
    setup: &'a CargoActionEnv<'a>,
    sources: &'a [Artifact],
    data: &'a [Artifact],
    axis_map: &'a AxisFlagMap,
    config: &'a anneal_core::Configuration,
    vendor_state: Option<&'a crate::state::StateHandle>,
    target_state: Option<&'a crate::state::StateHandle>,
}

/// Emit the compile/run split for a single unit-test target (`--lib` or `--bin <name>`).
fn emit_test_compile_run_split(
    actions: &mut Vec<Action>,
    spec: TestSplitSpec<'_>,
) -> Result<(), RuleError> {
    let compile = route_data_inputs(
        with_sources(
            cargo_builder(
                spec.compile_id.clone(),
                shell_cmd(&unit_compile_body(
                    spec.pkg,
                    spec.target_selector,
                    spec.release_flag,
                    &spec.test_bin_path,
                )),
                spec.setup,
            ),
            spec.sources,
        ),
        spec.data,
    )
    .output("test-bin", spec.test_bin_path);
    let compile = configure_axis_action(compile, spec.config, spec.axis_map, &[Axis::OptLevel])
        .read_state_opt(spec.vendor_state)?
        .mutate_state_opt(spec.target_state)?;
    actions.push(compile.try_build()?);

    // run depends on the compiled binary (an action-graph edge); its cache
    // key is the binary's content, so it hits when the binary is unchanged.
    // It captures the framework output to `results.txt` and always exits 0
    // so a *test failure* is a recorded result (parsed into structured
    // form by anneal-test), not a lost action error.
    // `test-bin` is a declared input and Linux sealed mode mounts inputs
    // read-only, so copy it before restoring the executable bit.
    let run_script = format!(
        "cp test-bin test-bin.run\n\
         chmod u+x test-bin.run\n\
         ./test-bin.run > {} 2>&1; code=$?\n\
         printf 'ANNEAL_TEST_EXIT=%s\\n' \"$code\" >> {}\n",
        spec.results_path.display(),
        spec.results_path.display()
    );
    let mut run = Action::builder(
        spec.run_id,
        vec!["sh".to_owned(), "-c".to_owned(), run_script],
    )
    .dependency_input("test-bin", "test-bin", spec.compile_id, "test-bin")
    .output("results.txt", spec.results_path)
    // PATH composes from these toolchains' bin dirs at build (+ the
    // native-lib bin dirs added just below) — see ActionBuilder.
    .toolchain(spec.setup.toolchain.clone())
    .toolchain(spec.setup.runtime.clone());
    // Native-lib roots mount into the run too: a dynamically-linked
    // test binary needs its libraries present at *runtime* (its
    // RUNPATH points at the mounted store paths). Env is not needed
    // here — the run compiles nothing.
    for lib in spec.setup.native_libs {
        run = run.toolchain(lib.clone());
    }
    let run = run.configured(spec.config.clone(), Vec::new());
    actions.push(run.try_build()?);
    Ok(())
}

/// The shared environment every `cargo` compiling/linking action runs with:
/// the toolchains whose roots mount into the build (rust + posix runtime + any
/// workspace `native_libs`) — their bin dirs compose into PATH at build — and their merged
/// env. The axis-derived `RUSTFLAGS` is *not* here; `configure_axis_action` adds it per
/// action. Built once per analysis; only the action name and command vary across the
/// build/compile/doc/integration actions.
struct CargoActionEnv<'a> {
    toolchain: &'a Toolchain,
    runtime: &'a Toolchain,
    native_libs: &'a [Toolchain],
    env: &'a BTreeMap<String, String>,
}

/// Build a base `cargo` action builder with the shared [`CargoActionEnv`]: every
/// toolchain attached (roots mounted), the merged env applied, and the axis-derived
/// `RUSTFLAGS`. `command` is the full argv.
fn cargo_builder(name: String, command: Vec<String>, setup: &CargoActionEnv) -> ActionBuilder {
    let mut builder = Action::builder(name, command)
        .toolchain(setup.toolchain.clone())
        .toolchain(setup.runtime.clone());
    // Native-lib toolchains: their closures mount read-only so the linker/build
    // scripts find the libraries (their env joined `setup.env` already).
    for lib in setup.native_libs {
        builder = builder.toolchain(lib.clone());
    }
    // PATH composes from the attached toolchains' bin dirs at build (see ActionBuilder).
    builder = builder
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_INCREMENTAL", "0");
    // The merged toolchain env (DEVELOPER_DIR on macOS, native-lib PATH/pkg-config/
    // link flags). Each value is a store path, so it enters the action cache key.
    for (key, value) in setup.env {
        builder = builder.env(key, value);
    }
    // RUSTFLAGS is NOT set here — `configure_axis_action` renders it from the axis map at
    // each call site (and only when an axis actually changes a flag, so a default-config
    // build is byte-for-byte what plain `cargo` produces).
    builder
}

/// Merge `additions` into `base`, erroring on a true conflict (same key set to a
/// *different* value); same key + same value is idempotent. This layers a native
/// lib's env onto the rust toolchain's. Path-like vars (`NIX_LDFLAGS`,
/// `PKG_CONFIG_PATH`) that two libraries both set must be composed into a single
/// toolchain in the flake — silently half-dropping one would be a subtle build
/// breakage, so it fails loudly instead.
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

/// Add every source file as a content-addressed input.
fn with_sources(mut builder: ActionBuilder, sources: &[Artifact]) -> ActionBuilder {
    for artifact in sources {
        if let ArtifactSource::Source(digest) = &artifact.source {
            let name = artifact.path.to_string_lossy().into_owned();
            builder = builder.source_input(name, artifact.path.clone(), *digest);
        }
    }
    builder
}

/// `cargo <sub> [--package <pkg>] [<type_flag>] --offline --locked [--release] [--workspace]`.
fn cargo_args(
    sub: &str,
    pkg: Option<&str>,
    type_flag: Option<&str>,
    release_flag: &str,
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
    // These are simple, space-free tokens.
    s.split(' ').map(str::to_owned).collect()
}

/// The shell **body** for a unit-test **compile** action (`--lib` or `--bin <name>`):
/// compile the test binary without running it, then copy it to the stable declared output
/// path. The `set -eu` and any fetch-mode vendor prelude are added by [`shell_cmd`].
fn unit_compile_body(
    pkg: &str,
    target_selector: &str,
    release_flag: &str,
    output_path: &Path,
) -> String {
    format!(
        "cargo test --package {pkg} {target_selector} --no-run --offline --locked{release_flag} --message-format=json > artifacts.json\n\
         bin=$(grep '\"test\":true' artifacts.json | grep -o '\"executable\":\"[^\"]*\"' | head -1 | sed 's/^\"executable\":\"//; s/\"$//')\n\
         test -n \"$bin\"\n\
         cp \"$bin\" {}\n",
        output_path.display()
    )
}

/// The shell **body** for a single-action Cargo test (`--doc` or `--tests`): run Cargo,
/// capture combined stdout+stderr to `results_path`, and record `ANNEAL_TEST_EXIT` while
/// exiting 0 so demand pruning and `anneal test` summarize the outcome cleanly (even under
/// `set -eu` from [`shell_cmd`]).
fn cargo_test_capture_body(
    pkg: &str,
    type_flag: &str,
    release_flag: &str,
    results_path: &Path,
) -> String {
    format!(
        "code=0\n\
         cargo test --offline --locked --package {pkg} {type_flag}{release_flag} > {} 2>&1 || code=$?\n\
         printf 'ANNEAL_TEST_EXIT=%s\\n' \"$code\" >> {}\n",
        results_path.display(),
        results_path.display()
    )
}

/// Wrap a shell `body` as a sandbox command with `set -eu`.
fn shell_cmd(body: &str) -> Vec<String> {
    vec!["sh".to_owned(), "-c".to_owned(), format!("set -eu\n{body}")]
}

/// The `cargo-target` state shard: `(toolchain, runtime, lockfile, target_triple,
/// all axis values)` (§8.2). Including the axis values gives each configuration its
/// own `target/` tree, so a debug, a release, and a coverage build don't thrash one
/// another's. Formerly the hand-rolled snapshot-key digest; the typed state layer
/// derives the key from this shard plus rule scope, kind, and attestation epoch.
fn target_state_shard(
    toolchain: &Toolchain,
    runtime: &Toolchain,
    native_libs: &[Toolchain],
    sources: &[Artifact],
    ctx: &RuleContext,
) -> Vec<String> {
    let mut shard = vec![
        toolchain.identity().to_owned(),
        runtime.identity().to_owned(),
    ];
    // Native libs change what links into `target/`, so they must re-key the warm
    // tree (else switching libpq versions could restore a stale, wrong-linked
    // `target/` — §8.2). Sorted so list reordering in BUILD isn't a spurious bust.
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
    shard
}

#[cfg(test)]
mod tests {
    use super::{merge_toolchain_env, CargoWorkspace};
    use crate::Rule;
    use anneal_core::{Axis, AxisValues, Coverage, DebugInfo, Lto, Sanitizer};
    use std::collections::BTreeMap;

    /// The RUSTFLAGS cargo's axis map renders for `axes` (empty string if no axis
    /// contributes) — the through-the-map equivalent of the old `rustflags_for`.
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
        // The desync closure: the consumed set IS the map's key set. cargo maps the four
        // RUSTFLAGS axes; exec_mode (a state-grant gate, correctness-neutral) and opt_level
        // (a profile/CLI axis, declared explicitly at the call site) are NOT in the map.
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
        // Same key, same value from another lib is fine (idempotent), not a conflict.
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
}
