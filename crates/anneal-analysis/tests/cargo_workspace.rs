//! Phase 3, increment 1: a `cargo_workspace` builds hermetically through the
//! sandbox and is content-addressed on its sources + toolchain + profile.
//!
//! Uses a dependency-free Cargo workspace so `cargo build --offline` needs no
//! network (Milestone 1 is scoped to public-/no-dependency workflows; vendoring is
//! a later increment).

use anneal_action::Action;
use anneal_analysis::{ActionGraph, Analyzer};
use anneal_core::{AxisValues, Configuration, OptLevel, Platform};
use anneal_exec::{Executor, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

/// The coarse `build` action of a `cargo_workspace` (now one of several emitted).
fn build_action(graph: &ActionGraph) -> Action {
    graph
        .actions()
        .find(|a| a.name().starts_with("cargo_workspace build"))
        .expect("a build action")
        .clone()
}

fn config(opt: OptLevel) -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: opt,
            ..Default::default()
        },
    )
}

/// Create a dependency-free Cargo workspace under `<tmp>/ws` with a `BUILD` file,
/// and generate its `Cargo.lock` (so `--locked` is satisfied).
fn cargo_fixture() -> tempfile::TempDir {
    cargo_fixture_build("cargo_workspace(name = \"ws\")\n")
}

/// A dependency-free Cargo workspace under `<tmp>/ws` with the given `BUILD` body.
fn cargo_fixture_build(build: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), build).unwrap();

    let status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws)
        .status()
        .expect("cargo must be available to set up the fixture");
    assert!(status.success(), "cargo generate-lockfile failed");
    tmp
}

/// macOS regression for the SDK groundwork: the rust toolchain's declared env
/// (`DEVELOPER_DIR`, the pinned apple-sdk store path) must be threaded onto the
/// cargo **compiling** action — without it, `xcrun`/rustc can't resolve the SDK
/// in the scrubbed sandbox. Analysis-only (no execution), so it needs neither
/// network nor a working linker; it pins that the manifest env reaches the
/// action, the link most likely to regress in a `cargo_builder` refactor.
#[test]
#[cfg(target_os = "macos")]
fn cargo_compiling_actions_carry_the_rust_toolchain_developer_dir() {
    let tmp = cargo_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let cfg = config(OptLevel::Debug);
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&anneal_core::Label::parse("//ws:ws").unwrap())
        .unwrap();

    let action = build_action(&g);
    assert!(
        action
            .env()
            .get("DEVELOPER_DIR")
            .is_some_and(|d| d.starts_with("/nix/store/")),
        "cargo build action must carry DEVELOPER_DIR (a /nix/store SDK path) on macOS; got env {:?}",
        action.env()
    );
}

/// `native_libs = ["zlib"]` attaches the zlib native-lib toolchain (declared in
/// the flake's manifest) to the cargo actions: its `PKG_CONFIG_PATH` env and its
/// bin dir merge onto the *compiling* action, its closure mounts read-only on both
/// the compiling **and** run actions (so a dynamically-linked test binary finds the
/// lib at runtime). Analysis-only (no network, no execution) — pins the attachment
/// wiring, the link most likely to regress. Runs on every platform (zlib is in the
/// manifest unconditionally, unlike the macOS-only DEVELOPER_DIR).
#[test]
fn native_libs_attach_toolchain_roots_and_env_to_cargo_actions() {
    let tmp = cargo_fixture_build("cargo_workspace(name = \"ws\", native_libs = [\"zlib\"])\n");
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let g = Analyzer::new(
        &graph,
        &registry,
        &config(OptLevel::Debug),
        root,
        exec.cas(),
    )
    .analyze(&anneal_core::Label::parse("//ws:ws").unwrap())
    .unwrap();

    let build = build_action(&g);
    // Env merged in: zlib's PKG_CONFIG_PATH so a `-sys` build script can discover it.
    assert!(
        build
            .env()
            .get("PKG_CONFIG_PATH")
            .is_some_and(|p| p.contains("zlib")),
        "compile action should carry zlib's PKG_CONFIG_PATH; got {:?}",
        build.env().get("PKG_CONFIG_PATH")
    );
    // Roots mounted: the zlib toolchain (its closure) is a declared input.
    let zlib_root_mounted = |action: &anneal_action::Action| {
        action.toolchains().get("zlib").is_some_and(|t| {
            t.read_only_roots()
                .iter()
                .any(|r| r.to_string_lossy().contains("zlib"))
        })
    };
    assert!(
        zlib_root_mounted(&build),
        "compile action mounts zlib's closure"
    );

    // The run action mounts zlib's roots too (dynamic lib needed at test runtime),
    // even though it carries none of the compile env.
    let run = g
        .actions()
        .find(|a| a.name().starts_with("cargo_workspace test-run"))
        .expect("a unit test-run action");
    assert!(
        zlib_root_mounted(run),
        "run action must mount zlib's closure for a dynamically-linked test binary"
    );
}

#[test]
fn cargo_workspace_builds_hermetically_and_caches() {
    let tmp = cargo_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let cfg = config(OptLevel::Debug);
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    let analyzer = Analyzer::new(&graph, &registry, &cfg, root, exec.cas());
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let g = analyzer.analyze(&label).unwrap();
    let action = build_action(&g);

    // First build: real, hermetic cargo build through the sandbox.
    let first = exec.execute(&action).unwrap();
    assert!(
        first.success(),
        "cargo build should succeed (exit {})",
        first.exit_code
    );
    assert!(!first.cache_hit);

    // Identical inputs → cache hit, no rebuild.
    let second = exec.execute(&action).unwrap();
    assert!(
        second.cache_hit,
        "identical workspace should hit the action cache"
    );
}

#[test]
fn vendor_reuse_requires_an_explicit_audit_of_staged_files() {
    for (attrs, expected) in [
        (r#"vendor_proc_macro_inputs = ["scheam.txt"]"#, "scheam.txt"),
        ("reuse_test_dependencies = True", "reuse_test_dependencies"),
        (
            "reuse_test_dependencies = True, proc_macro_inputs = []",
            "reuse_test_dependencies",
        ),
    ] {
        let tmp = cargo_fixture_build(&format!(r#"cargo_workspace(name = "ws", {attrs})"#));
        let root = tmp.path();
        let registry = builtin_rules();
        let graph = load_package(root, "ws", &registry).unwrap();
        let cfg = config(OptLevel::Debug);
        let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
        let error = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .with_host_toolchains(std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none())
            .analyze(&anneal_core::Label::parse("//ws:ws").unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("vendor_proc_macro_inputs") && error.contains(expected),
            "{error}"
        );
    }
}

#[test]
fn editing_a_source_busts_the_cache() {
    let tmp = cargo_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = config(OptLevel::Debug);
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = anneal_core::Label::parse("//ws:ws").unwrap();

    // Build once.
    let g1 = {
        let graph = load_package(root, "ws", &registry).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .analyze(&label)
            .unwrap()
    };
    let first = exec.execute(&build_action(&g1)).unwrap();
    assert!(first.success());

    // Edit a source file, re-analyze (new content digest), rebuild.
    std::fs::write(
        root.join("ws/mylib/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn sub(a: i32, b: i32) -> i32 { a - b }\n",
    )
    .unwrap();
    let g2 = {
        let graph = load_package(root, "ws", &registry).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .analyze(&label)
            .unwrap()
    };
    let after_edit = exec.execute(&build_action(&g2)).unwrap();
    assert!(after_edit.success());
    assert!(
        !after_edit.cache_hit,
        "a source edit must bust the build cache"
    );
}

#[test]
fn profile_axis_changes_the_build() {
    // Debug vs release are distinct configured builds (different cache keys).
    let tmp = cargo_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();

    let debug_action = build_action(
        &Analyzer::new(
            &graph,
            &registry,
            &config(OptLevel::Debug),
            root,
            exec.cas(),
        )
        .analyze(&label)
        .unwrap(),
    );
    let release_action = build_action(
        &Analyzer::new(
            &graph,
            &registry,
            &config(OptLevel::Release),
            root,
            exec.cas(),
        )
        .analyze(&label)
        .unwrap(),
    );

    assert!(exec.execute(&debug_action).unwrap().success());
    // Release is a different action; first run is a miss, not served from debug's cache.
    let release = exec.execute(&release_action).unwrap();
    assert!(release.success());
    assert!(
        !release.cache_hit,
        "release build must not reuse the debug cache entry"
    );
}

/// Generate `Cargo.lock` for a workspace fixture so `--locked` is satisfied.
fn gen_lockfile(ws: &std::path::Path) {
    let ok = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(ws)
        .status()
        .expect("cargo available")
        .success();
    assert!(ok, "cargo generate-lockfile failed");
}

fn build_and_outputs(
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, anneal_core::Digest> {
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let action = build_action(
        &Analyzer::new(
            &graph,
            &registry,
            &config(OptLevel::Debug),
            root,
            exec.cas(),
        )
        .analyze(&anneal_core::Label::parse("//ws:ws").unwrap())
        .unwrap(),
    );
    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "build failed (exit {})", result.exit_code);
    result.outputs
}

#[test]
fn proc_macro_member_does_not_break_the_build() {
    // A proc-macro member has `src/lib.rs` but produces a *dylib*, not an rlib. We must
    // detect `[lib] proc-macro = true` and NOT declare its `lib<name>.rlib` output — else
    // the build action fails with a spurious MissingOutput.
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
    std::fs::create_dir_all(ws.join("mymacro/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\", \"mymacro\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(ws.join("mylib/src/lib.rs"), "pub fn f() -> i32 { 1 }\n").unwrap();
    // A trivial proc-macro — needs only the built-in `proc_macro` crate, so still offline.
    std::fs::write(
        ws.join("mymacro/Cargo.toml"),
        "[package]\nname = \"mymacro\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mymacro/src/lib.rs"),
        "use proc_macro::TokenStream;\n#[proc_macro]\npub fn noop(_: TokenStream) -> TokenStream { TokenStream::new() }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let outputs = build_and_outputs(tmp.path());
    assert!(
        outputs.keys().any(|k| k.contains("libmylib.rlib")),
        "the normal lib's rlib should be declared+captured; got {:?}",
        outputs.keys().collect::<Vec<_>>()
    );
    assert!(
        !outputs.keys().any(|k| k.contains("mymacro")),
        "the proc-macro member must NOT have a declared rlib output; got {:?}",
        outputs.keys().collect::<Vec<_>>()
    );
}

#[test]
fn glob_members_are_expanded() {
    // `members = ["crates/*"]` must enumerate each subcrate (we previously skipped globs).
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::write(
        ws_path(&ws, "Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["alpha", "beta"] {
        std::fs::create_dir_all(ws.join(format!("crates/{name}/src"))).unwrap();
        std::fs::write(
            ws.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(
            ws.join(format!("crates/{name}/src/lib.rs")),
            "pub fn f() {}\n",
        )
        .unwrap();
    }
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let outputs = build_and_outputs(tmp.path());
    for name in ["alpha", "beta"] {
        assert!(
            outputs
                .keys()
                .any(|k| k.contains(&format!("lib{name}.rlib"))),
            "glob member {name} should be enumerated and its rlib captured; got {:?}",
            outputs.keys().collect::<Vec<_>>()
        );
    }
}

/// Create `<ws>/<rel>`'s parent and return the full path (small helper for the glob test).
fn ws_path(ws: &std::path::Path, rel: &str) -> std::path::PathBuf {
    std::fs::create_dir_all(ws).unwrap();
    ws.join(rel)
}

/// Demand pruning over a real rule: `build` demands no test actions;
/// `test` demands the target's own test actions (unit, doc, integration).
#[test]
fn build_demands_no_test_actions_test_demands_the_test_run() {
    let tmp = cargo_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let cfg = config(OptLevel::Debug);
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    let build_set = anneal_analysis::demanded_actions(&g, &label, false);
    assert!(
        build_set
            .iter()
            .any(|a| a.name().starts_with("cargo_workspace build")),
        "the build action must be demanded"
    );
    assert!(
        build_set.iter().all(|a| !a.name().contains("test")),
        "build must demand no test actions: {:?}",
        build_set.iter().map(|a| a.name()).collect::<Vec<_>>()
    );
    assert!(
        build_set.len() < g.actions().count(),
        "build must prune test actions"
    );

    let test_set = anneal_analysis::demanded_actions(&g, &label, true);
    assert!(
        test_set
            .iter()
            .any(|a| a.name().starts_with("cargo_workspace test-run")),
        "test must demand the target's unit test-run action"
    );
    assert!(
        test_set.iter().any(|a| a.name().ends_with(" doc")),
        "test must demand the target's doc test action: {:?}",
        test_set.iter().map(|a| a.name()).collect::<Vec<_>>()
    );
    assert!(test_set.len() > build_set.len());
}

#[test]
fn binary_only_workspace_builds_demands_and_runs_bin_unit_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("app/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [[bin]]\nname = \"custom-app\"\npath = \"src/main.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { println!(\"ok\"); }\n\
         #[cfg(test)]\nmod tests {\n\
             #[test] fn works() { assert_eq!(2 + 2, 4); }\n\
         }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    // Binary-only workspace must expose its binary as a provider so `build` demands it.
    let build_set = anneal_analysis::demanded_actions(&g, &label, false);
    assert_eq!(
        build_set.len(),
        1,
        "binary-only build must demand the build action, got {:?}",
        build_set.iter().map(|a| a.name()).collect::<Vec<_>>()
    );
    let build_results = exec.execute_graph(&build_set).unwrap();
    assert!(build_results[0].success());
    assert!(
        build_results[0]
            .outputs
            .keys()
            .any(|k| k == "target/debug/custom-app"),
        "build must capture custom-app binary; got {:?}",
        build_results[0].outputs.keys().collect::<Vec<_>>()
    );

    // `test` must demand the binary unit-test compile/run split and capture results.txt.
    let test_set = anneal_analysis::demanded_actions(&g, &label, true);
    assert!(
        test_set
            .iter()
            .any(|a| a.name().contains("test-run") && a.name().contains("bin custom-app")),
        "test must demand bin unit test-run; got {:?}",
        test_set.iter().map(|a| a.name()).collect::<Vec<_>>()
    );
    let test_results = exec.execute_graph(&test_set).unwrap();
    let run_idx = test_set
        .iter()
        .position(|a| a.name().contains("test-run") && a.name().contains("bin custom-app"))
        .unwrap();
    assert!(test_results[run_idx].success());
    let digest = test_results[run_idx]
        .outputs
        .get("results.txt")
        .expect("bin test-run captures results.txt");
    let text = String::from_utf8(exec.cas().get(digest).unwrap().unwrap()).unwrap();
    assert_eq!(
        test_results[run_idx].test_exit_code,
        Some(0),
        "expected passing bin unit test; got:\n{text}"
    );
}

#[test]
fn partial_feature_configuration_can_omit_only_doctests() {
    let tmp = cargo_fixture_build(
        r#"cargo_workspace(name="ws", no_default_features=True, doctests=False)"#,
    );
    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();
    let tests = anneal_analysis::demanded_actions(&g, &label, true);
    assert!(tests.iter().any(|a| a.name().contains("test-run")));
    assert!(!tests.iter().any(|a| a.name().ends_with(" doc")));
}

#[test]
fn doc_and_integration_tests_are_demanded_and_capture_results() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
    std::fs::create_dir_all(ws.join("mylib/tests")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/src/lib.rs"),
        "/// ```\n/// assert_eq!(mylib::add(1, 2), 3);\n/// ```\n\
         pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/tests/integ.rs"),
        "#[test] fn it_adds() { assert_eq!(mylib::add(2, 3), 5); }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    let test_set = anneal_analysis::demanded_actions(&g, &label, true);
    let names: Vec<&str> = test_set.iter().map(|a| a.name()).collect();
    assert!(names.iter().any(|n| n.ends_with(" doc")), "got {names:?}");
    assert!(
        names.iter().any(|n| n.ends_with(" integration")),
        "expected coarse workspace integration test action; got {names:?}"
    );
    assert_eq!(
        names.iter().filter(|n| n.contains("test-compile")).count(),
        1,
        "expected a single coarse unit test-compile action; got {names:?}"
    );
    let build = build_action(&g);
    assert!(build.has_interleaved_mutation());
    for action in &test_set {
        if action.is_test() {
            assert!(action.states().is_empty(), "{}", action.name());
        } else if action.name().contains("test-compile") {
            assert_eq!(action.states(), build.states());
        }
    }

    let results = exec.execute_graph(&test_set).unwrap();
    for suffix in [" unit", " doc", " integration"] {
        let idx = test_set
            .iter()
            .position(|a| a.name().ends_with(suffix) && !a.name().contains("test-compile"))
            .unwrap_or_else(|| panic!("missing test action ending with {suffix:?}"));
        assert!(results[idx].success(), "{} failed", test_set[idx].name());
        let digest = results[idx]
            .outputs
            .get("results.txt")
            .expect("results.txt captured");
        let text = String::from_utf8(exec.cas().get(digest).unwrap().unwrap()).unwrap();
        assert_eq!(
            results[idx].test_exit_code,
            Some(0),
            "{} should pass; got:\n{text}",
            test_set[idx].name()
        );
    }

    // Break the integration test: action still exits 0 and records non-zero ANNEAL_TEST_EXIT.
    std::fs::write(
        ws.join("mylib/tests/integ.rs"),
        "#[test] fn it_breaks() { assert_eq!(mylib::add(2, 3), 99); }\n",
    )
    .unwrap();
    let g2 = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();
    let test_set2 = anneal_analysis::demanded_actions(&g2, &label, true);
    let results2 = exec.execute_graph(&test_set2).unwrap();
    let integ_idx = test_set2
        .iter()
        .position(|a| a.name().ends_with(" integration"))
        .unwrap();
    assert!(
        results2[integ_idx].success(),
        "failing integration test must record results.txt instead of failing the action"
    );
    let digest = results2[integ_idx]
        .outputs
        .get("results.txt")
        .expect("results.txt captured on failure");
    let text = String::from_utf8(exec.cas().get(digest).unwrap().unwrap()).unwrap();
    assert!(
        matches!(results2[integ_idx].test_exit_code, Some(c) if c != 0),
        "expected non-zero test_exit_code; got {:?}, output:\n{text}",
        results2[integ_idx].test_exit_code
    );
}

#[test]
fn cargo_metadata_query_handles_nested_globs_and_custom_lib_paths() {
    // Multi-level glob (`nested/*/pkg`) and custom `[lib] name/path` cannot be
    // discovered by the simple fallback; authoritative `cargo metadata` via QuerySpec
    // resolves them accurately.
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("nested/group/pkg/custom")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"nested/*/pkg\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("nested/group/pkg/Cargo.toml"),
        "[package]\nname = \"nested-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\nname = \"renamed_lib\"\npath = \"custom/entry.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("nested/group/pkg/custom/entry.rs"),
        "pub fn answer() -> i32 { 42 }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    let action = build_action(&g);
    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "build failed (exit {})", result.exit_code);
    assert!(
        result
            .outputs
            .keys()
            .any(|k| k == "target/debug/librenamed_lib.rlib"),
        "expected renamed_lib rlib from cargo metadata; got {:?}",
        result.outputs.keys().collect::<Vec<_>>()
    );
}

#[test]
fn cargo_metadata_query_hits_cache_across_rs_edits_and_reruns_on_new_targets() {
    use anneal_action::{QueryError, QueryResult, QueryRunner, QuerySpec};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingRunner<'a> {
        inner: &'a LocalExecutor,
        misses: AtomicUsize,
        hits: AtomicUsize,
    }
    impl QueryRunner for CountingRunner<'_> {
        fn run_query(&self, spec: &QuerySpec) -> Result<QueryResult, QueryError> {
            let res = self
                .inner
                .run_query(spec)
                .map_err(|e| QueryError(e.to_string()))?;
            if res.cache_hit {
                self.hits.fetch_add(1, Ordering::Relaxed);
            } else {
                self.misses.fetch_add(1, Ordering::Relaxed);
            }
            Ok(res)
        }
    }

    let tmp = cargo_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let runner = CountingRunner {
        inner: &exec,
        misses: AtomicUsize::new(0),
        hits: AtomicUsize::new(0),
    };
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();

    // First analysis: runs `cargo metadata` (1 miss).
    let _ = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&runner)
        .analyze(&label)
        .unwrap();
    assert_eq!(runner.misses.load(Ordering::Relaxed), 1);
    assert_eq!(runner.hits.load(Ordering::Relaxed), 0);

    // Edit Rust source inside an existing file: structural `.rs` existence is
    // unchanged, so the `cargo metadata` query is a cache hit.
    std::fs::write(
        root.join("ws/mylib/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b + 1 }\n",
    )
    .unwrap();
    let _ = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&runner)
        .analyze(&label)
        .unwrap();
    assert_eq!(runner.misses.load(Ordering::Relaxed), 1);
    assert_eq!(runner.hits.load(Ordering::Relaxed), 1);

    // Add a new binary file (`src/main.rs`): query key changes, re-runs `cargo metadata`,
    // and discovers the new binary target.
    std::fs::write(root.join("ws/mylib/src/main.rs"), "fn main() {}\n").unwrap();
    let g3 = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&runner)
        .analyze(&label)
        .unwrap();
    assert_eq!(runner.misses.load(Ordering::Relaxed), 2);
    assert!(
        build_action(&g3)
            .outputs()
            .keys()
            .any(|k| k == "target/debug/mylib"),
        "new src/main.rs must be discovered after query re-run"
    );
}

#[test]
fn integration_test_can_exec_cargo_bin_exe_and_read_manifest_dir_fixtures() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("cli/src")).unwrap();
    std::fs::create_dir_all(ws.join("cli/tests/fixtures")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("cli/Cargo.toml"),
        "[package]\nname = \"demo-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("cli/src/main.rs"),
        "fn main() { println!(\"hello-from-bin\"); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("cli/tests/fixtures/expected.txt"),
        "hello-from-bin\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("cli/tests/e2e.rs"),
        r#"
use std::path::Path;
use std::process::Command;

#[test]
fn bin_matches_fixture() {
    let out = Command::new(env!("CARGO_BIN_EXE_demo-cli"))
        .output()
        .expect("exec demo-cli");
    assert!(out.status.success());
    let fixture = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/expected.txt"),
    )
    .expect("read fixture");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), fixture);
}
"#,
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    let test_set = anneal_analysis::demanded_actions(&g, &label, true);
    let results = exec.execute_graph(&test_set).unwrap();
    let integ_idx = test_set
        .iter()
        .position(|a| a.name().ends_with(" integration"))
        .expect("integration test action");
    assert!(results[integ_idx].success());
    let digest = results[integ_idx].outputs.get("results.txt").unwrap();
    let text = String::from_utf8(exec.cas().get(digest).unwrap().unwrap()).unwrap();
    assert!(
        results[integ_idx].test_exit_code == Some(0) && text.contains("bin_matches_fixture ... ok"),
        "expected CARGO_BIN_EXE + CARGO_MANIFEST_DIR integration test to pass; got:\n{text}"
    );
}

#[test]
fn multi_crate_workspace_uses_one_coarse_unit_compile_and_parallel_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("alpha/src")).unwrap();
    std::fs::create_dir_all(ws.join("beta/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("alpha/Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("alpha/src/lib.rs"),
        "pub fn one() -> i32 { 1 }\n\
         #[cfg(test)] #[test] fn test_one() { assert_eq!(one(), 1); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("beta/Cargo.toml"),
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nalpha = { path = \"../alpha\" }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("beta/src/lib.rs"),
        "pub fn two() -> i32 { alpha::one() + 1 }\n\
         #[cfg(test)] #[test] fn test_two() { assert_eq!(two(), 2); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("beta/src/main.rs"),
        "fn main() { println!(\"{}\", beta::two()); }\n\
         #[cfg(test)] #[test] fn test_bin() { assert_eq!(beta::two(), 2); }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    let test_set = anneal_analysis::demanded_actions(&g, &label, true);
    let compiles: Vec<_> = test_set
        .iter()
        .filter(|a| a.name().contains("test-compile"))
        .collect();
    let runs: Vec<_> = test_set
        .iter()
        .filter(|a| a.name().contains("test-run"))
        .collect();
    assert_eq!(
        compiles.len(),
        1,
        "must emit a single coarse unit test-compile across all crates"
    );
    assert_eq!(
        runs.len(),
        3,
        "expected 3 parallel test-run actions (alpha unit, beta unit, beta bin); got {:?}",
        runs.iter().map(|a| a.name()).collect::<Vec<_>>()
    );

    let results = exec.execute_graph(&test_set).unwrap();
    for (action, res) in test_set.iter().zip(&results) {
        assert!(res.success(), "{} failed", action.name());
        if action.name().contains("test-run") {
            let digest = res.outputs.get("results.txt").unwrap();
            let text = String::from_utf8(exec.cas().get(digest).unwrap().unwrap()).unwrap();
            assert_eq!(
                res.test_exit_code,
                Some(0),
                "{} did not pass:\n{text}",
                action.name()
            );
        }
    }
}

#[test]
fn release_with_debug_info_enables_cargo_profile_release_debug() {
    let tmp = cargo_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = anneal_core::Label::parse("//ws:ws").unwrap();

    let rel = config(OptLevel::Release);
    let rel_dbg = config(OptLevel::ReleaseWithDebugInfo);
    let g_rel = Analyzer::new(&graph, &registry, &rel, root, exec.cas())
        .analyze(&label)
        .unwrap();
    let g_rel_dbg = Analyzer::new(&graph, &registry, &rel_dbg, root, exec.cas())
        .analyze(&label)
        .unwrap();

    let b_rel = build_action(&g_rel);
    let b_rel_dbg = build_action(&g_rel_dbg);
    assert_eq!(b_rel.env().get("CARGO_PROFILE_RELEASE_DEBUG"), None);
    assert_eq!(
        b_rel_dbg
            .env()
            .get("CARGO_PROFILE_RELEASE_DEBUG")
            .map(String::as_str),
        Some("2")
    );
    assert_ne!(
        anneal_action::action_digest(&b_rel),
        anneal_action::action_digest(&b_rel_dbg),
        "Release and ReleaseWithDebugInfo must have distinct action keys"
    );
}

#[test]
fn cdylib_staticlib_and_proc_macro_only_workspaces_export_valid_build_outputs() {
    // 1. cdylib + staticlib crate exposes platform dylib + .a as outputs/providers.
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("clib/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"clib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("clib/Cargo.toml"),
        "[package]\nname = \"clib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\ncrate-type = [\"cdylib\", \"staticlib\"]\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("clib/src/lib.rs"),
        "#[no_mangle] pub extern \"C\" fn answer() -> i32 { 42 }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    let demanded = anneal_analysis::demanded_actions(&g, &label, false);
    assert_eq!(demanded.len(), 1);
    let results = exec.execute_graph(&demanded).unwrap();
    assert!(results[0].success());
    let expected_dylib = if cfg!(target_os = "macos") {
        "target/debug/libclib.dylib"
    } else {
        "target/debug/libclib.so"
    };
    assert!(
        results[0].outputs.contains_key(expected_dylib),
        "expected {expected_dylib}; got {:?}",
        results[0].outputs.keys().collect::<Vec<_>>()
    );
    assert!(
        results[0].outputs.contains_key("target/debug/libclib.a"),
        "expected staticlib libclib.a; got {:?}",
        results[0].outputs.keys().collect::<Vec<_>>()
    );

    // 2. proc-macro-only workspace must still demand and execute `build` via stamp.
    let tmp_pm = tempfile::tempdir().unwrap();
    let ws_pm = tmp_pm.path().join("ws");
    std::fs::create_dir_all(ws_pm.join("pm/src")).unwrap();
    std::fs::write(
        ws_pm.join("Cargo.toml"),
        "[workspace]\nmembers = [\"pm\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws_pm.join("pm/Cargo.toml"),
        "[package]\nname = \"pm\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\nproc-macro = true\n",
    )
    .unwrap();
    std::fs::write(
        ws_pm.join("pm/src/lib.rs"),
        "extern crate proc_macro;\n\
         use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn id(input: TokenStream) -> TokenStream { input }\n#[test] fn unit_runs() { assert!(!proc_macro::is_available()); }\n",
    )
    .unwrap();
    std::fs::write(ws_pm.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    gen_lockfile(&ws_pm);

    let root_pm = tmp_pm.path();
    let exec_pm = LocalExecutor::new(root_pm.join(".anneal")).unwrap();
    let graph_pm = load_package(root_pm, "ws", &registry).unwrap();
    let g_pm = Analyzer::new(&graph_pm, &registry, &cfg, root_pm, exec_pm.cas())
        .with_executor(&exec_pm)
        .analyze(&label)
        .unwrap();
    let demanded_pm = anneal_analysis::demanded_actions(&g_pm, &label, false);
    assert_eq!(
        demanded_pm.len(),
        1,
        "proc-macro-only workspace must not prune its build action"
    );
    let results_pm = exec_pm.execute_graph(&demanded_pm).unwrap();
    assert!(results_pm[0].success());
    assert!(results_pm[0]
        .outputs
        .contains_key("target/.anneal-build.ok"));
    let tests = anneal_analysis::demanded_actions(&g_pm, &label, true);
    let index = tests
        .iter()
        .position(|a| a.name().contains("test-run"))
        .unwrap();
    let results = exec_pm.execute_graph(&tests).unwrap();
    assert_eq!(results[index].test_exit_code, Some(0));
}

#[test]
fn cargo_workspace_feature_flags_compile_test_and_bust_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [features]\n\
         default = [\"alpha\"]\n\
         alpha = []\n\
         beta = []\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/src/lib.rs"),
        "pub fn enabled() -> &'static str {\n\
             if cfg!(feature = \"beta\") && !cfg!(feature = \"alpha\") {\n\
                 \"beta-only\"\n\
             } else if cfg!(feature = \"alpha\") && cfg!(feature = \"beta\") {\n\
                 \"both\"\n\
             } else {\n\
                 \"default\"\n\
             }\n\
         }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn check_beta_only() {\n\
                 assert_eq!(super::enabled(), \"beta-only\");\n\
             }\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("BUILD"),
        "cargo_workspace(\n\
             name = \"ws\",\n\
             no_default_features = True,\n\
             features = [\"beta\"],\n\
         )\n\
         cargo_workspace(\n\
             name = \"ws_all\",\n\
             all_features = True,\n\
         )\n\
         cargo_workspace(\n\
             name = \"ws_invalid\",\n\
             all_features = True,\n\
             features = [\"beta\"],\n\
         )\n",
    )
    .unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let graph = load_package(root, "ws", &registry).unwrap();

    // 1. Conflicting `all_features = True` + `features` is rejected at analysis time.
    let err = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&anneal_core::Label::parse("//ws:ws_invalid").unwrap())
        .unwrap_err();
    assert!(
        err.to_string().contains("all_features"),
        "expected conflict error for all_features + features, got: {err}"
    );

    // 2. `no_default_features = True` + `features = ["beta"]` passes the unit test asserting beta-only.
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();
    let test_actions = anneal_analysis::demanded_actions(&g, &label, true);
    let test_res = exec.execute_graph(&test_actions).unwrap();
    for (a, r) in test_actions.iter().zip(&test_res) {
        assert!(
            r.success(),
            "action {} failed (exit {}): {:?}",
            a.name(),
            r.exit_code,
            r.failure_output
        );
    }
    let run_idx = test_actions
        .iter()
        .position(|a| a.name().starts_with("cargo_workspace test-run"))
        .expect("unit test-run");
    let results_txt = String::from_utf8(
        exec.cas()
            .get(test_res[run_idx].outputs.get("results.txt").unwrap())
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        test_res[run_idx].test_exit_code,
        Some(0),
        "expected beta-only unit test to pass; results:\n{results_txt}"
    );

    // 3. `all_features = True` produces a distinct build cache key from `no_default_features + beta`.
    let g_all = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&anneal_core::Label::parse("//ws:ws_all").unwrap())
        .unwrap();
    let b1 = exec.execute(&build_action(&g)).unwrap();
    assert!(b1.success());
    let b2 = exec.execute(&build_action(&g_all)).unwrap();
    assert!(b2.success());
    assert!(
        !b2.cache_hit,
        "all_features build must not reuse the beta-only build cache entry"
    );
}

#[test]
fn check_is_opt_in_cached_and_rechecks_changed_test_sources_in_warm_state() {
    let tmp = cargo_fixture_build(
        r#"cargo_workspace(name = "ws", features = ["api"], env = {"APP_NAME": "demo"})"#,
    );
    let root = tmp.path();
    let member = root.join("ws/mylib");
    std::fs::write(
        member.join("Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\napi = []\n",
    )
    .unwrap();
    std::fs::create_dir(member.join("tests")).unwrap();
    let test = member.join("tests/api.rs");
    std::fs::write(
        &test,
        r#"#[cfg(not(feature = "api"))] compile_error!("feature missing");
           const NAME: &str = env!("APP_NAME");
           #[test] fn only_checked() { panic!("{NAME} must not run"); }"#,
    )
    .unwrap();

    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let cfg = config(OptLevel::Debug);
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &cfg, root, exec.cas()).with_executor(&exec);
    let base = anneal_core::Label::parse("//ws:ws").unwrap();
    let label = anneal_core::Label::parse("//ws:ws[check]").unwrap();
    let check = || {
        let g = analyzer.analyze(&label).unwrap();
        let mut actions = anneal_analysis::demanded_actions(&g, &label, false);
        assert_eq!(actions.len(), 1);
        let check = actions.pop().unwrap();
        assert_eq!(check.name(), "cargo_workspace check //ws:ws");
        assert!(!check.is_test());
        assert!(check.has_interleaved_mutation());
        assert_eq!(check.states(), build_action(&g).states());
        check
    };
    let g = analyzer.analyze(&base).unwrap();
    for include_tests in [false, true] {
        let normal = anneal_analysis::demanded_actions(&g, &base, include_tests);
        assert!(normal.iter().all(|a| !a.name().contains(" check ")));
        assert_eq!(
            normal.iter().any(|a| a.name().ends_with(" integration")),
            include_tests
        );
    }

    let good = check();
    let first = exec.execute(&good).unwrap();
    assert!(first.success(), "{:?}", first.failure_output);
    assert!(!first.cache_hit);
    assert_eq!(first.outputs.len(), 1);
    assert!(first.outputs.contains_key("target/.anneal-check.ok"));
    assert!(exec.execute(&check()).unwrap().cache_hit);

    // Keep the same target directory. A previous success stamp must never mask
    // a compiler error in a target that an ordinary cargo build skips.
    std::fs::write(&test, "#[test] fn broken() { let _: u8 = false; }").unwrap();
    let bad = check();
    let failed = exec.run_warm_uncached(&bad, false).unwrap();
    assert!(!failed.success());
    assert!(failed.failure_output.unwrap().contains("mismatched types"));
    assert!(failed.outputs.is_empty());
    let build = build_action(&analyzer.analyze(&base).unwrap());
    assert!(exec.execute(&build).unwrap().success());
}

#[test]
fn selected_test_writes_are_invisible_to_warm_and_cold_checks() {
    let tmp = cargo_fixture();
    let root = tmp.path();
    let lib = root.join("ws/mylib/src/lib.rs");
    std::fs::write(
        &lib,
        r#"#[test] fn write_files() {
            std::fs::write("test-only.txt", "scratch").unwrap();
            std::fs::write("../target/test-output.txt", "scratch").unwrap();
        }"#,
    )
    .unwrap();

    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let cfg = config(OptLevel::Debug);
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &cfg, root, exec.cas()).with_executor(&exec);
    let action = |group: &str, tests| {
        let label = anneal_core::Label::parse(&format!("//ws:ws[{group}]")).unwrap();
        let g = analyzer.analyze(&label).unwrap();
        let mut actions = anneal_analysis::demanded_actions(&g, &label, tests);
        assert_eq!(actions.len(), 1);
        actions.pop().unwrap()
    };

    let initial = action("check", false);
    assert!(exec.execute(&initial).unwrap().success());
    let test = action("test:unit:mylib", true);
    let result = exec.execute(&test).unwrap();
    assert_eq!(result.test_exit_code, Some(0));

    std::fs::write(
        &lib,
        r#"pub const SOURCE: &str = include_str!("../test-only.txt");
           pub const TARGET: &str = include_str!("../../target/test-output.txt");"#,
    )
    .unwrap();
    let check = action("check", false);
    assert_eq!(check.states(), initial.states());
    for fresh in [false, true] {
        let result = exec.run_warm_uncached(&check, fresh).unwrap();
        assert!(!result.success(), "check succeeded with fresh={fresh}");
        let errors = result.failure_output.unwrap();
        for file in ["test-only.txt", "test-output.txt"] {
            assert!(
                errors
                    .lines()
                    .any(|line| line.contains(file) && line.contains("No such file")),
                "fresh={fresh}: {errors}"
            );
        }
    }
}

#[test]
fn selected_test_binary_skips_sibling_tests_and_reports_its_own_result() {
    let tmp = cargo_fixture();
    let root = tmp.path();
    let member = root.join("ws/mylib");
    std::fs::write(member.join("src/lib.rs"), "#[test] fn library_case() {}").unwrap();
    std::fs::write(
        member.join("src/main.rs"),
        "fn main() {}\n#[test] fn binary_case() { panic!(\"selected failure\"); }",
    )
    .unwrap();
    std::fs::create_dir(member.join("tests")).unwrap();
    std::fs::write(
        member.join("tests/smoke.rs"),
        r#"#[test] fn integration_case() {
            assert!(std::path::Path::new(env!("CARGO_BIN_EXE_mylib")).exists());
            assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/smoke.rs").exists());
        }"#,
    )
    .unwrap();
    std::fs::write(
        member.join("tests/unrelated.rs"),
        r#"compile_error!("unrelated test must not even compile");"#,
    )
    .unwrap();
    // Cargo permits integration targets with the same name in different packages.
    let ws = root.join("ws");
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\", \"other\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(ws.join("other/tests")).unwrap();
    std::fs::write(
        ws.join("other/Cargo.toml"),
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("other/tests/smoke.rs"),
        r#"compile_error!("wrong package");"#,
    )
    .unwrap();
    gen_lockfile(&ws);

    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let cfg = config(OptLevel::Debug);
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &cfg, root, exec.cas()).with_executor(&exec);
    for (selector, case, passes) in [
        ("test:unit:mylib", "library_case", true),
        ("test:bin:mylib:mylib", "binary_case", false),
        ("test:integration:mylib:smoke", "integration_case", true),
    ] {
        let label = anneal_core::Label::parse(&format!("//ws:ws[{selector}]")).unwrap();
        let g = analyzer.analyze(&label).unwrap();
        let actions = anneal_analysis::demanded_actions(&g, &label, true);
        assert_eq!(actions.len(), 1);
        let action = &actions[0];
        assert!(action.is_test());
        assert!(action.states().is_empty(), "{selector}");
        let result = exec.execute(action).unwrap();
        let digest = result.outputs[anneal_exec::TEST_RESULT_OUTPUT];
        let text = String::from_utf8(exec.cas().get(&digest).unwrap().unwrap()).unwrap();
        assert!(text.contains(case), "{selector}: {text}");
        assert_eq!(result.test_exit_code.unwrap() == 0, passes, "{text}");
        if passes {
            assert!(exec.execute(action).unwrap().cache_hit);
        }
    }

    let unknown = anneal_core::Label::parse("//ws:ws[test:integration:mylib:missing]").unwrap();
    let error = analyzer.analyze(&unknown).unwrap_err().to_string();
    assert!(error.contains("test:integration:mylib:smoke"), "{error}");
    assert!(error.contains("test:integration:other:smoke"), "{error}");
}

#[test]
fn whole_suite_integration_skips_unit_tests_and_avoids_double_counting() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("alpha/src")).unwrap();
    std::fs::create_dir_all(ws.join("alpha/tests")).unwrap();
    std::fs::create_dir_all(ws.join("beta/src")).unwrap();
    std::fs::create_dir_all(ws.join("beta/tests")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("alpha/Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("alpha/src/lib.rs"),
        "pub fn val() -> i32 { 7 }\n\
         #[cfg(test)]\nmod tests {\n\
             #[test] fn alpha_unit_ok() { assert_eq!(super::val(), 7); }\n\
             #[test] fn alpha_unit_fails() { panic!(\"unrelated lib unit failure\"); }\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("alpha/src/main.rs"),
        "fn main() { println!(\"alpha-bin-ok\"); }\n\
         #[cfg(test)]\nmod tests {\n\
             #[test] fn alpha_bin_unit_fails() { panic!(\"unrelated bin unit failure\"); }\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("alpha/tests/smoke.rs"),
        r#"use std::path::Path;
use std::process::Command;

#[test]
fn alpha_smoke() {
    let out = Command::new(env!("CARGO_BIN_EXE_alpha")).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "alpha-bin-ok");
    let data = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../routed.txt"),
    )
    .unwrap();
    assert_eq!(data.trim(), "routed-payload");
}
"#,
    )
    .unwrap();
    std::fs::write(
        ws.join("beta/Cargo.toml"),
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("beta/src/lib.rs"),
        "#[test] fn beta_unit_ok() { assert_eq!(1 + 1, 2); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("beta/tests/smoke.rs"),
        "#[test] fn beta_smoke() { assert!(true); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("beta/tests/extra.rs"),
        "#[test] fn beta_extra() { assert!(true); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("BUILD"),
        "genrule(name = \"payload\", outs = [\"routed.txt\"], cmd = \"printf 'routed-payload\\n' > $(OUTS)\")\n\
         cargo_workspace(name = \"ws\", data = [\"//ws:payload\"])\n",
    )
    .unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let analyzer = Analyzer::new(&graph, &registry, &cfg, root, exec.cas()).with_executor(&exec);
    let g = analyzer.analyze(&label).unwrap();

    let test_set = anneal_analysis::demanded_actions(&g, &label, true);
    let integ_idx = test_set
        .iter()
        .position(|a| a.name().ends_with(" integration"))
        .expect("integration test action");
    let integ_action = &test_set[integ_idx];
    assert!(integ_action.states().is_empty());
    let cmd = integ_action.command();
    assert!(
        !cmd.iter().any(|arg| arg == "--tests"),
        "integration action must not use --tests: {cmd:?}"
    );
    assert!(
        cmd.iter().any(|arg| arg == "--workspace")
            && cmd.windows(2).any(|w| w == ["--test", "smoke"])
            && cmd.windows(2).any(|w| w == ["--test", "extra"]),
        "expected --workspace and explicit --test selection: {cmd:?}"
    );

    let results = exec.execute_graph(&test_set).unwrap();

    // Failing unit & bin-unit tests record non-zero test exit codes.
    let alpha_unit_idx = test_set
        .iter()
        .position(|a| a.name().ends_with(" alpha unit") && a.name().contains("test-run"))
        .unwrap();
    assert!(matches!(
        results[alpha_unit_idx].test_exit_code,
        Some(c) if c != 0
    ));
    let alpha_bin_idx = test_set
        .iter()
        .position(|a| a.name().ends_with(" alpha bin alpha") && a.name().contains("test-run"))
        .unwrap();
    assert!(matches!(
        results[alpha_bin_idx].test_exit_code,
        Some(c) if c != 0
    ));
    let beta_unit_idx = test_set
        .iter()
        .position(|a| a.name().ends_with(" beta unit") && a.name().contains("test-run"))
        .unwrap();
    assert_eq!(results[beta_unit_idx].test_exit_code, Some(0));

    // Integration action still runs and passes without repeating any unit tests.
    assert!(results[integ_idx].success());
    let digest = results[integ_idx]
        .outputs
        .get(anneal_exec::TEST_RESULT_OUTPUT)
        .unwrap();
    let text = String::from_utf8(exec.cas().get(digest).unwrap().unwrap()).unwrap();
    assert_eq!(
        results[integ_idx].test_exit_code,
        Some(0),
        "failing unit tests must not stop independent integration tests:\n{text}"
    );
    for expected in [
        "alpha_smoke ... ok",
        "beta_smoke ... ok",
        "beta_extra ... ok",
    ] {
        assert!(text.contains(expected), "missing {expected} in:\n{text}");
    }
    for forbidden in [
        "alpha_unit_ok",
        "alpha_unit_fails",
        "alpha_bin_unit_fails",
        "beta_unit_ok",
    ] {
        assert!(
            !text.contains(forbidden),
            "unit test {forbidden} must not be repeated in integration output:\n{text}"
        );
    }

    // Release profile flag is preserved on the integration action.
    let rel_cfg = config(OptLevel::Release);
    let g_rel = Analyzer::new(&graph, &registry, &rel_cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();
    let rel_integ = anneal_analysis::demanded_actions(&g_rel, &label, true)
        .into_iter()
        .find(|a| a.name().ends_with(" integration"))
        .unwrap();
    assert!(
        rel_integ.command().iter().any(|arg| arg == "--release"),
        "expected --release on release integration action: {:?}",
        rel_integ.command()
    );

    // Existing individual integration selector still targets only one binary (plus its data dep).
    let sel_label = anneal_core::Label::parse("//ws:ws[test:integration:beta:smoke]").unwrap();
    let g_sel = analyzer.analyze(&sel_label).unwrap();
    let sel_actions = anneal_analysis::demanded_actions(&g_sel, &sel_label, true);
    let sel_test_idx = sel_actions
        .iter()
        .position(|a| a.is_test())
        .expect("selected integration test action");
    assert_eq!(sel_actions.iter().filter(|a| a.is_test()).count(), 1);
    let sel_results = exec.execute_graph(&sel_actions).unwrap();
    let sel_res = &sel_results[sel_test_idx];
    assert_eq!(sel_res.test_exit_code, Some(0));
    let sel_text = String::from_utf8(
        exec.cas()
            .get(&sel_res.outputs[anneal_exec::TEST_RESULT_OUTPUT])
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(sel_text.contains("beta_smoke ... ok"), "{sel_text}");
    assert!(!sel_text.contains("alpha_smoke"), "{sel_text}");
}

#[test]
fn whole_suite_integration_respects_features_required_features_and_disabled_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("core_lib/src")).unwrap();
    std::fs::create_dir_all(ws.join("app/src")).unwrap();
    std::fs::create_dir_all(ws.join("app/tests")).unwrap();
    std::fs::create_dir_all(ws.join("other/src")).unwrap();
    std::fs::create_dir_all(ws.join("other/tests")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core_lib\", \"app\", \"other\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [features]\nextra = []\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("core_lib/src/lib.rs"),
        "pub fn has_extra() -> bool { cfg!(feature = \"extra\") }\n\
         #[test] fn broken_core_unit() { panic!(\"unit failure in core_lib\"); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n\
         [features]\napp_gate = []\n\
         [[test]]\nname = \"gated\"\npath = \"tests/gated.rs\"\nrequired-features = [\"app_gate\"]\n",
    )
    .unwrap();
    std::fs::write(ws.join("app/src/lib.rs"), "").unwrap();
    std::fs::write(
        ws.join("app/tests/feat_it.rs"),
        "#[test] fn app_feat_it() { assert!(core_lib::has_extra()); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/tests/gated.rs"),
        "#[cfg(not(feature = \"app_gate\"))] compile_error!(\"missing app_gate\");\n\
         #[test] fn app_gated() { assert!(core_lib::has_extra()); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/tests/app_only.rs"),
        "#[test] fn app_only_case() { assert!(core_lib::has_extra()); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("other/Cargo.toml"),
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [[test]]\nname = \"feat_it\"\npath = \"tests/feat_it.rs\"\ntest = false\n",
    )
    .unwrap();
    std::fs::write(ws.join("other/src/lib.rs"), "").unwrap();
    std::fs::write(
        ws.join("other/tests/feat_it.rs"),
        "compile_error!(\"disabled sibling integration test must not compile\");\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("other/tests/other_it.rs"),
        "#[test] fn other_case() { assert!(true); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("BUILD"),
        "cargo_workspace(name = \"ws_feat\", features = [\"extra\"])\n\
         cargo_workspace(name = \"ws_all\", all_features = True)\n",
    )
    .unwrap();
    gen_lockfile(&ws);

    let root = tmp.path();
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = config(OptLevel::Debug);
    let analyzer = Analyzer::new(&graph, &registry, &cfg, root, exec.cas()).with_executor(&exec);

    // 1. `features = ["extra"]`: enables `core_lib/extra` across workspace, skips `app`'s
    //    `gated` target (missing `app_gate`), and avoids `other`'s disabled `feat_it` target.
    let feat_label = anneal_core::Label::parse("//ws:ws_feat").unwrap();
    let g_feat = analyzer.analyze(&feat_label).unwrap();
    let feat_actions = anneal_analysis::demanded_actions(&g_feat, &feat_label, true);
    let combined = |actions: &[anneal_action::Action]| {
        assert!(!actions.iter().any(|a| a.name().contains("test-run")));
        let action = actions
            .iter()
            .find(|a| a.name().ends_with(" unit+integration"))
            .unwrap();
        let result = exec.execute(action).unwrap();
        let text = String::from_utf8(
            exec.cas()
                .get(&result.outputs[anneal_exec::TEST_RESULT_OUTPUT])
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_ne!(result.test_exit_code, Some(0), "{text}");
        assert_eq!(
            text.matches("broken_core_unit ... FAILED").count(),
            1,
            "{text}"
        );
        for case in [
            "app_feat_it ... ok",
            "app_only_case ... ok",
            "other_case ... ok",
        ] {
            assert!(text.contains(case), "{text}");
        }
        text
    };
    let feat_text = combined(&feat_actions);
    assert!(!feat_text.contains("app_gated"), "{feat_text}");

    // With every feature active, Cargo should now run the gated case too.
    let all_label = anneal_core::Label::parse("//ws:ws_all").unwrap();
    let g_all = analyzer.analyze(&all_label).unwrap();
    let all_text = combined(&anneal_analysis::demanded_actions(&g_all, &all_label, true));
    assert!(all_text.contains("app_gated ... ok"), "{all_text}");
}

/// Write `files` (relative path, contents) under `<tmp>/ws` with a default
/// `BUILD`, generate the lockfile, and analyze `//ws:ws`'s test actions.
fn unit_artifact_fixture(
    files: &[(&str, &str)],
) -> (tempfile::TempDir, LocalExecutor, Vec<Action>) {
    artifact_fixture(files, true)
}

/// A workspace from `files`, analyzed with an executor, and the actions
/// demanded by `anneal build` (or `anneal test` when `tests`).
fn artifact_fixture(
    files: &[(&str, &str)],
    tests: bool,
) -> (tempfile::TempDir, LocalExecutor, Vec<Action>) {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    for (rel, body) in files {
        let path = ws.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    std::fs::write(
        ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", doctests = False)\n",
    )
    .unwrap();
    gen_lockfile(&ws);
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let actions = demanded(tmp.path(), &exec, tests);
    (tmp, exec, actions)
}

fn demanded(root: &std::path::Path, exec: &LocalExecutor, tests: bool) -> Vec<Action> {
    let registry = builtin_rules();
    let cfg = config(OptLevel::Debug);
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(exec)
        .analyze(&label)
        .unwrap();
    anneal_analysis::demanded_actions(&g, &label, tests)
}

fn unit_compile_index(tests: &[Action]) -> usize {
    let compile = tests
        .iter()
        .position(|a| a.name().contains("test-compile") && a.name().ends_with(" unit"))
        .expect("a unit test-compile action");
    let command = tests[compile].command();
    assert!(
        !command
            .iter()
            .any(|arg| arg.contains("grep") || arg.contains("sed ")),
        "unit test-compile must not scrape Cargo JSON in the shell: {command:?}"
    );
    compile
}

/// A package whose lib and bin share its name, and a bin whose package lives
/// under a directory with a space and whose source name needs JSON escaping.
/// Each `test-run` must receive exactly its own executable.
#[test]
fn unit_test_executables_resolve_from_structured_cargo_messages() {
    let (_tmp, exec, tests) = unit_artifact_fixture(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"foo\", \"we ird/bar\"]\nresolver = \"2\"\n",
        ),
        (
            "foo/Cargo.toml",
            "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("foo/src/lib.rs", "#[test] fn lib_unit_marker() {}\n"),
        (
            "foo/src/main.rs",
            "fn main() {}\n#[test] fn bin_unit_marker() {}\n",
        ),
        (
            "we ird/bar/Cargo.toml",
            "[package]\nname = \"bar\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [[bin]]\nname = \"bar-tool\"\npath = \"src/it's \\\"bin\\\".rs\"\n",
        ),
        (
            "we ird/bar/src/it's \"bin\".rs",
            "fn main() {}\n#[test] fn quoted_bin_marker() {}\n",
        ),
    ]);
    unit_compile_index(&tests);
    let results = exec.execute_graph(&tests).unwrap();
    let run_text = |suffix: &str| {
        let index = tests
            .iter()
            .position(|a| a.name().contains("test-run") && a.name().ends_with(suffix))
            .unwrap_or_else(|| {
                panic!(
                    "no test-run ending {suffix:?} in {:?}",
                    tests.iter().map(|a| a.name()).collect::<Vec<_>>()
                )
            });
        let result = &results[index];
        assert!(result.success(), "{suffix}: {:?}", result.failure_output);
        let text = String::from_utf8(
            exec.cas()
                .get(&result.outputs[anneal_exec::TEST_RESULT_OUTPUT])
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(result.test_exit_code, Some(0), "{text}");
        text
    };
    let lib = run_text(" foo unit");
    assert!(
        lib.contains("lib_unit_marker ... ok") && !lib.contains("bin_unit_marker"),
        "{lib}"
    );
    let bin = run_text(" foo bin foo");
    assert!(
        bin.contains("bin_unit_marker ... ok") && !bin.contains("lib_unit_marker"),
        "{bin}"
    );
    let quoted = run_text(" bar bin bar-tool");
    assert!(quoted.contains("quoted_bin_marker ... ok"), "{quoted}");
}

/// A procedural macro can write to Cargo's stdout. A forged artifact record
/// for a requested target makes it ambiguous, and the compile fails closed.
#[test]
fn forged_cargo_artifact_messages_fail_the_unit_compile_closed() {
    let (_tmp, exec, tests) = unit_artifact_fixture(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"forger\", \"victim\"]\nresolver = \"2\"\n",
        ),
        (
            "forger/Cargo.toml",
            "[package]\nname = \"forger\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [lib]\nproc-macro = true\ntest = false\n",
        ),
        (
            "forger/src/lib.rs",
            r#"use proc_macro::TokenStream;
#[proc_macro]
pub fn forge(_: TokenStream) -> TokenStream {
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.display();
    println!(
        "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file://{cwd}/victim#0.1.0\",\
\"target\":{{\"kind\":[\"lib\"],\"name\":\"victim\",\"src_path\":\"{cwd}/victim/src/lib.rs\"}},\
\"profile\":{{\"test\":true}},\"filenames\":[\"{cwd}/target/debug/deps/forged\"],\
\"executable\":\"{cwd}/target/debug/deps/forged\"}}"
    );
    TokenStream::new()
}
"#,
        ),
        (
            "victim/Cargo.toml",
            "[package]\nname = \"victim\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nforger = { path = \"../forger\" }\n",
        ),
        (
            "victim/src/lib.rs",
            "#[cfg(test)]\nforger::forge!();\n#[test] fn victim_unit() {}\n",
        ),
    ]);
    let compile = unit_compile_index(&tests);
    let results = exec.execute_graph(&tests).unwrap();
    let result = &results[compile];
    assert!(!result.success(), "forged record must fail the compile");
    let report = result.failure_output.as_deref().unwrap_or_default();
    assert!(report.contains("ambiguous"), "{report}");
    assert!(result.outputs.is_empty());
}

/// On a Cargo failure the rendered compiler error (Cargo's JSON stdout) and
/// Cargo's stderr summary must both reach the failure report.
#[test]
fn unit_compile_failure_reports_rendered_compiler_errors() {
    let (_tmp, exec, tests) = unit_artifact_fixture(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"broken\"]\nresolver = \"2\"\n",
        ),
        (
            "broken/Cargo.toml",
            "[package]\nname = \"broken\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "broken/src/lib.rs",
            "#[cfg(test)]\nmod t {\n    #[test] fn bad() { let _x: u32 = \"not a number\"; }\n}\n",
        ),
    ]);
    let compile = unit_compile_index(&tests);
    let results = exec.execute_graph(&tests).unwrap();
    let result = &results[compile];
    assert!(!result.success());
    let report = result.failure_output.as_deref().unwrap_or_default();
    assert!(report.contains("mismatched types"), "{report}");
    assert!(report.contains("broken/src/lib.rs"), "{report}");
    assert!(report.contains("could not compile"), "{report}");
    assert!(!report.contains("\"reason\""), "{report}");
}

const BUILD_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = [\"core\", \"app\"]\nresolver = \"2\"\n",
    ),
    (
        "core/Cargo.toml",
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\nname = \"core_lib\"\n\n[features]\nhost = []\n",
    ),
    (
        "core/src/lib.rs",
        "pub fn answer() -> u32 { if cfg!(feature = \"host\") { 7 } else { 42 } }\n",
    ),
    (
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncore-lib = { path = \"../core\" }\n\n\
         [build-dependencies]\ncore-lib = { path = \"../core\", features = [\"host\"] }\n\n\
         [[bin]]\nname = \"app\"\npath = \"src/main.rs\"\n\n\
         [[bin]]\nname = \"tool\"\npath = \"src/tool.rs\"\n",
    ),
    (
        "app/build.rs",
        "fn main() { println!(\"cargo:rustc-env=HOST_ANSWER={}\", core_lib::answer()); }\n",
    ),
    (
        "app/src/main.rs",
        "fn main() { println!(\"{} {}\", env!(\"HOST_ANSWER\"), core_lib::answer()); }\n",
    ),
    ("app/src/tool.rs", "fn main() { println!(\"tool\"); }\n"),
];

/// Run a built executable output and return its stdout.
fn run_output(exec: &LocalExecutor, digest: &anneal_core::Digest, dir: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(format!("bin-{}", digest.to_hex()));
    std::fs::write(&path, exec.cas().get(digest).unwrap().unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = std::process::Command::new(&path).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// `cargo_workspace build` copies every declared library and binary from the
/// file Cargo's JSON messages report for that target, so the contract never
/// depends on Cargo uplifting it into `target/<profile>/`. The member
/// library is also a build dependency with another feature set, so Cargo
/// builds it twice; only the workspace's own unit satisfies the output.
#[test]
fn build_outputs_resolve_from_structured_cargo_messages() {
    let (tmp, exec, actions) = artifact_fixture(BUILD_FILES, false);
    assert_eq!(
        actions.len(),
        1,
        "{:?}",
        actions.iter().map(|a| a.name()).collect::<Vec<_>>()
    );
    let build = &actions[0];
    let command = build.command();
    assert_eq!(command[..2], ["sh", "-c"]);
    assert_eq!(command[3], anneal_exec::CARGO_UNIT_ARTIFACTS_MARKER);
    for arg in ["cargo", "build", "--offline", "--locked", "--workspace"] {
        assert!(command[5..].iter().any(|a| a == arg), "{command:?}");
    }
    assert!(!command
        .iter()
        .any(|arg| arg.contains("grep") || arg.contains("sed ")));
    // Each declared output names its target, kind and source; none is a
    // test harness. (Field order follows serde_json's sorted maps.)
    for entry in [
        r#"{"kind":"bin","output":"target/debug/app","package":"app","src":"app/src/main.rs","target":"app","test":false}"#,
        r#"{"kind":"bin","output":"target/debug/tool","package":"app","src":"app/src/tool.rs","target":"tool","test":false}"#,
        r#"{"kind":"lib","output":"target/debug/libcore_lib.rlib","package":"core-lib","src":"core/src/lib.rs","target":"core_lib","test":false}"#,
    ] {
        assert!(command[4].contains(entry), "{entry} not in {}", command[4]);
    }
    assert_eq!(
        command[4].matches("\"output\"").count(),
        3,
        "{}",
        command[4]
    );

    let first = exec.execute(build).unwrap();
    assert!(first.success(), "{:?}", first.failure_output);
    let outputs = &first.outputs;
    let mut keys: Vec<_> = outputs.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "target/debug/app",
            "target/debug/libcore_lib.rlib",
            "target/debug/tool"
        ]
    );
    let rlib = exec
        .cas()
        .get(&outputs["target/debug/libcore_lib.rlib"])
        .unwrap()
        .unwrap();
    assert!(rlib.starts_with(b"!<arch>\n"), "an rlib is an ar archive");
    assert_eq!(
        run_output(&exec, &outputs["target/debug/app"], tmp.path()),
        "7 42\n"
    );
    assert_eq!(
        run_output(&exec, &outputs["target/debug/tool"], tmp.path()),
        "tool\n"
    );

    // A cached result and a warm rerun where every Cargo unit is fresh
    // deliver the same artifacts.
    let cached = exec.execute(build).unwrap();
    assert!(cached.cache_hit);
    assert_eq!(&cached.outputs, outputs);
    let fresh = exec.run_warm_uncached(build, false).unwrap();
    assert!(fresh.success(), "{:?}", fresh.failure_output);
    assert_eq!(&fresh.outputs, outputs);
}

/// A failed build reports the rendered compiler error and Cargo's summary,
/// never raw JSON messages.
#[test]
fn build_failure_reports_rendered_compiler_errors() {
    let mut files = BUILD_FILES.to_vec();
    files.retain(|(rel, _)| *rel != "core/src/lib.rs");
    files.push((
        "core/src/lib.rs",
        "pub fn answer() -> u32 { \"not a number\" }\n",
    ));
    let (_tmp, exec, actions) = artifact_fixture(&files, false);
    let result = exec.execute(&actions[0]).unwrap();
    assert!(!result.success());
    let report = result.failure_output.as_deref().unwrap_or_default();
    assert!(report.contains("mismatched types"), "{report}");
    assert!(report.contains("core/src/lib.rs"), "{report}");
    assert!(report.contains("could not compile"), "{report}");
    assert!(!report.contains("\"reason\""), "{report}");
    assert!(result.outputs.is_empty());
}
