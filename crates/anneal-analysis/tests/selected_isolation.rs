//! Integration coverage for selected Cargo library and binary test isolation:
//! package-relative fixtures, compile-time `env!("CARGO_MANIFEST_DIR")`,
//! declared/runtime environment variables, separate-sandbox isolation across
//! selections, and absence of test side effects on subsequent builds and checks.

use std::fs;
use std::path::Path;
use std::process::Command;

use anneal_action::Action;
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{AxisValues, Configuration, ExecMode, Label, OptLevel, Platform};
use anneal_exec::{ActionResult, Executor, LocalExecutor, TEST_RESULT_OUTPUT};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn incremental_debug_config() -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            exec_mode: ExecMode::Incremental,
            ..Default::default()
        },
    )
}

fn gen_lockfile(ws: &Path) {
    let status = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(ws)
        .status()
        .expect("cargo must be available to generate lockfile");
    assert!(status.success(), "cargo generate-lockfile --offline failed");
}

/// Offline, dependency-free workspace with a nested member `crates/app`
/// defining both a library (`app`) and a separately named binary (`tool`).
fn app_fixture(
    build_file: &str,
    fixture_payload: &str,
    lib_rs: &str,
    bin_rs: &str,
) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let app = ws.join("crates/app");
    fs::create_dir_all(app.join("src/bin")).unwrap();
    fs::create_dir_all(app.join("fixtures")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [[bin]]\nname = \"tool\"\npath = \"src/bin/tool.rs\"\n",
    )
    .unwrap();
    fs::write(app.join("fixtures/sample.txt"), fixture_payload).unwrap();
    fs::write(app.join("src/lib.rs"), lib_rs).unwrap();
    fs::write(app.join("src/bin/tool.rs"), bin_rs).unwrap();
    fs::write(ws.join("BUILD"), build_file).unwrap();
    gen_lockfile(&ws);
    tmp
}

fn analyze_demanded(
    root: &Path,
    exec: &LocalExecutor,
    cfg: &Configuration,
    target: &str,
    include_tests: bool,
) -> Vec<Action> {
    let registry = builtin_rules();
    let graph = load_package(root, "ws", &registry).unwrap();
    let label = Label::parse(target).unwrap();
    let analyzed = Analyzer::new(&graph, &registry, cfg, root, exec.cas())
        .with_executor(exec)
        .analyze(&label)
        .unwrap();
    demanded_actions(&analyzed, &label, include_tests)
}

fn single_action(root: &Path, exec: &LocalExecutor, cfg: &Configuration, target: &str) -> Action {
    let mut actions = analyze_demanded(root, exec, cfg, target, false);
    assert_eq!(actions.len(), 1, "expected one action for {target}");
    actions.pop().unwrap()
}

/// Analyze and execute a selected test group (`test:unit:...` or `test:bin:...`),
/// supporting both single-action and compile+run split graphs while asserting
/// that the test-executing action never attaches persistent state.
fn run_selected_test(
    root: &Path,
    exec: &LocalExecutor,
    cfg: &Configuration,
    selector: &str,
) -> (ActionResult, String) {
    let target = format!("//ws:ws[{selector}]");
    let actions = analyze_demanded(root, exec, cfg, &target, true);
    let test_indices: Vec<usize> = actions
        .iter()
        .enumerate()
        .filter_map(|(idx, a)| a.is_test().then_some(idx))
        .collect();
    assert_eq!(
        test_indices.len(),
        1,
        "expected exactly one test-executing action for {selector}; got {:?}",
        actions.iter().map(Action::name).collect::<Vec<_>>()
    );
    let test_idx = test_indices[0];
    let test_action = &actions[test_idx];
    assert!(
        test_action.states().is_empty(),
        "selected test runner {selector} must not attach persistent state"
    );
    assert!(
        !test_action.has_interleaved_mutation(),
        "selected test runner {selector} must not mutate warm state"
    );

    let results = exec.execute_graph(&actions).unwrap();
    for (action, res) in actions.iter().zip(&results) {
        assert!(
            res.success(),
            "action {} failed unexpectedly: {:?}",
            action.name(),
            res.failure_output
        );
    }

    let test_res = results[test_idx].clone();
    let digest = test_res
        .outputs
        .get(TEST_RESULT_OUTPUT)
        .unwrap_or_else(|| panic!("missing {TEST_RESULT_OUTPUT} for {selector}"));
    let output = String::from_utf8(exec.cas().get(digest).unwrap().unwrap()).unwrap();
    (test_res, output)
}

#[test]
fn selected_lib_and_bin_tests_preserve_fixtures_manifest_dir_and_env_in_separate_sandboxes() {
    let build_v1 = r#"cargo_workspace(name = "ws", env = {"APP_TOKEN": "tok-v1", "EXPECTED_FIXTURE": "fixture-v1"})"#;
    let lib_rs = r#"
pub const COMPILE_TOKEN: &str = env!("APP_TOKEN");

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn lib_isolation_checks() {
        assert_eq!(super::COMPILE_TOKEN, "tok-v1");
        assert_eq!(std::env::var("APP_TOKEN").expect("APP_TOKEN env"), "tok-v1");
        let expected = std::env::var("EXPECTED_FIXTURE").expect("EXPECTED_FIXTURE env");

        assert!(Path::new("Cargo.toml").is_file(), "cwd must be package dir");
        let via_rel = std::fs::read_to_string("fixtures/sample.txt").expect("relative fixture");
        assert_eq!(via_rel, expected);

        let via_compile_manifest = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/sample.txt"),
        )
        .expect("fixture via env!(CARGO_MANIFEST_DIR)");
        assert_eq!(via_compile_manifest, expected);

        let runtime_manifest =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR runtime env");
        let via_runtime_manifest =
            std::fs::read_to_string(Path::new(&runtime_manifest).join("fixtures/sample.txt"))
                .expect("fixture via runtime CARGO_MANIFEST_DIR");
        assert_eq!(via_runtime_manifest, expected);

        assert!(
            !Path::new("bin-marker.txt").exists(),
            "binary test writes must not leak into library test sandbox"
        );
        std::fs::write("lib-marker.txt", "from-lib").unwrap();
    }
}
"#;
    let bin_rs = r#"
fn main() {
    println!("{}", app::COMPILE_TOKEN);
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn bin_isolation_checks() {
        assert_eq!(env!("APP_TOKEN"), "tok-v1");
        assert_eq!(std::env::var("APP_TOKEN").expect("APP_TOKEN env"), "tok-v1");
        let expected = std::env::var("EXPECTED_FIXTURE").expect("EXPECTED_FIXTURE env");

        assert!(Path::new("Cargo.toml").is_file(), "cwd must be package dir");
        let via_rel = std::fs::read_to_string("fixtures/sample.txt").expect("relative fixture");
        assert_eq!(via_rel, expected);

        let via_compile_manifest = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/sample.txt"),
        )
        .expect("fixture via env!(CARGO_MANIFEST_DIR)");
        assert_eq!(via_compile_manifest, expected);

        let runtime_manifest =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR runtime env");
        let via_runtime_manifest =
            std::fs::read_to_string(Path::new(&runtime_manifest).join("fixtures/sample.txt"))
                .expect("fixture via runtime CARGO_MANIFEST_DIR");
        assert_eq!(via_runtime_manifest, expected);

        assert!(
            !Path::new("lib-marker.txt").exists(),
            "library test writes must not leak into binary test sandbox"
        );
        std::fs::write("bin-marker.txt", "from-bin").unwrap();
    }
}
"#;

    let tmp = app_fixture(build_v1, "fixture-v1", lib_rs, bin_rs);
    let root = tmp.path();
    let cfg = incremental_debug_config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    for (selector, case) in [
        ("test:unit:app", "lib_isolation_checks"),
        ("test:bin:app:tool", "bin_isolation_checks"),
    ] {
        let (first, text) = run_selected_test(root, &exec, &cfg, selector);
        assert!(!first.cache_hit, "{selector} should execute on first run");
        assert_eq!(first.test_exit_code, Some(0), "{selector}:\n{text}");
        assert!(
            text.contains(&format!("{case} ... ok")),
            "{selector}:\n{text}"
        );

        let (cached, _) = run_selected_test(root, &exec, &cfg, selector);
        assert!(
            cached.cache_hit,
            "{selector} should cache-hit when unchanged"
        );
    }

    // Editing a package-relative fixture must invalidate selected test runs and be
    // observed immediately (causing a mismatch against EXPECTED_FIXTURE).
    fs::write(root.join("ws/crates/app/fixtures/sample.txt"), "fixture-v2").unwrap();
    for selector in ["test:unit:app", "test:bin:app:tool"] {
        let (res, text) = run_selected_test(root, &exec, &cfg, selector);
        assert!(!res.cache_hit, "{selector} must rerun after fixture edit");
        assert_ne!(
            res.test_exit_code,
            Some(0),
            "{selector} should fail on fixture/env mismatch:\n{text}"
        );
    }

    // Updating only the declared runtime env (without editing .rs sources) must
    // invalidate and pass, proving both relative fixtures and env!(CARGO_MANIFEST_DIR)
    // read the live sandbox tree with updated env.
    fs::write(
        root.join("ws/BUILD"),
        r#"cargo_workspace(name = "ws", env = {"APP_TOKEN": "tok-v1", "EXPECTED_FIXTURE": "fixture-v2"})"#,
    )
    .unwrap();
    for (selector, case) in [
        ("test:unit:app", "lib_isolation_checks"),
        ("test:bin:app:tool", "bin_isolation_checks"),
    ] {
        let (res, text) = run_selected_test(root, &exec, &cfg, selector);
        assert!(!res.cache_hit, "{selector} must rerun after env edit");
        assert_eq!(res.test_exit_code, Some(0), "{selector}:\n{text}");
        assert!(
            text.contains(&format!("{case} ... ok")),
            "{selector}:\n{text}"
        );
    }

    // Scratch markers written by tests must never leak into the host workspace.
    for leaked in ["lib-marker.txt", "bin-marker.txt"] {
        assert!(
            !root.join("ws/crates/app").join(leaked).exists(),
            "{leaked}"
        );
    }
}

#[test]
fn selected_lib_and_bin_test_writes_are_invisible_to_subsequent_builds_and_checks() {
    let lib_rs = r#"
pub fn value() -> u32 { 1 }

#[cfg(test)]
#[test]
fn lib_writes_scratch() {
    std::fs::write("lib-pkg.txt", "scratch").unwrap();
    std::fs::write("../../ws-lib.txt", "scratch").unwrap();
    std::fs::create_dir_all("../../target").unwrap();
    std::fs::write("../../target/lib-target.txt", "scratch").unwrap();
}
"#;
    let bin_rs = r#"
fn main() {
    println!("{}", app::value());
}

#[cfg(test)]
#[test]
fn bin_writes_scratch() {
    std::fs::write("bin-pkg.txt", "scratch").unwrap();
    std::fs::write("../../ws-bin.txt", "scratch").unwrap();
    std::fs::create_dir_all("../../target").unwrap();
    std::fs::write("../../target/bin-target.txt", "scratch").unwrap();
}
"#;

    let tmp = app_fixture("cargo_workspace(name = \"ws\")\n", "unused", lib_rs, bin_rs);
    let root = tmp.path();
    let cfg = incremental_debug_config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    // Populate the shared warm target/ state with both a check and a build first.
    let initial_check = single_action(root, &exec, &cfg, "//ws:ws[check]");
    let initial_build = single_action(root, &exec, &cfg, "//ws:ws");
    assert!(initial_check.has_interleaved_mutation());
    assert_eq!(initial_check.states(), initial_build.states());
    assert!(exec.execute(&initial_check).unwrap().success());
    assert!(exec.execute(&initial_build).unwrap().success());

    // Run both selected library and binary tests; each writes into pkg, workspace,
    // and target/ paths inside its own sandbox.
    for selector in ["test:unit:app", "test:bin:app:tool"] {
        let (res, text) = run_selected_test(root, &exec, &cfg, selector);
        assert_eq!(res.test_exit_code, Some(0), "{selector}:\n{text}");
    }

    for host_path in [
        "ws/crates/app/lib-pkg.txt",
        "ws/crates/app/bin-pkg.txt",
        "ws/ws-lib.txt",
        "ws/ws-bin.txt",
        "ws/target/lib-target.txt",
        "ws/target/bin-target.txt",
    ] {
        assert!(!root.join(host_path).exists(), "host leaked {host_path}");
    }

    // Attempt to include every file written by the tests in subsequent checks and
    // builds (both warm reuse and fresh cold runs) sharing the same state shard.
    fs::write(
        root.join("ws/crates/app/src/lib.rs"),
        r#"
pub fn value() -> u32 { 1 }
pub const LIB_PKG: &str = include_str!("../lib-pkg.txt");
pub const BIN_PKG: &str = include_str!("../bin-pkg.txt");
pub const WS_LIB: &str = include_str!("../../../ws-lib.txt");
pub const WS_BIN: &str = include_str!("../../../ws-bin.txt");
pub const TARGET_LIB: &str = include_str!("../../../target/lib-target.txt");
pub const TARGET_BIN: &str = include_str!("../../../target/bin-target.txt");
"#,
    )
    .unwrap();

    let next_check = single_action(root, &exec, &cfg, "//ws:ws[check]");
    let next_build = single_action(root, &exec, &cfg, "//ws:ws");
    assert_eq!(next_check.states(), initial_check.states());
    assert_eq!(next_build.states(), initial_build.states());

    let scratch_names = [
        "lib-pkg.txt",
        "bin-pkg.txt",
        "ws-lib.txt",
        "ws-bin.txt",
        "lib-target.txt",
        "bin-target.txt",
    ];
    for (kind, action) in [("check", &next_check), ("build", &next_build)] {
        for fresh in [false, true] {
            let result = exec.run_warm_uncached(action, fresh).unwrap();
            assert!(
                !result.success(),
                "{kind} unexpectedly saw test side effects with fresh={fresh}"
            );
            let errors = result.failure_output.unwrap_or_default();
            for file in scratch_names {
                assert!(
                    errors
                        .lines()
                        .any(|line| line.contains(file) && line.contains("No such file")),
                    "{kind} fresh={fresh} missing expected error for {file}:\n{errors}"
                );
            }
        }
    }

    // Restoring valid sources keeps both warm check and build healthy.
    fs::write(
        root.join("ws/crates/app/src/lib.rs"),
        "pub fn value() -> u32 { 2 }\n",
    )
    .unwrap();
    let recovered_check = single_action(root, &exec, &cfg, "//ws:ws[check]");
    let recovered_build = single_action(root, &exec, &cfg, "//ws:ws");
    assert!(exec.execute(&recovered_check).unwrap().success());
    assert!(exec.execute(&recovered_build).unwrap().success());
}
