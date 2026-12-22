//! End-to-end sealed execution tests for `cargo_workspace` self-hosting features:
//! `exclude`, `clippy` / `clippy_args`, `rustfmt`, `test_toolchains`, and
//! `exclude_integration_tests`.

use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{AxisValues, Configuration, Label, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_package;
use anneal_rules::builtin_rules;
use std::path::Path;

fn config() -> Configuration {
    Configuration::new(Platform::new("host", "host"), AxisValues::default())
}

fn generate_lockfile(dir: &Path) {
    let status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(dir)
        .status()
        .expect("cargo must be available to set up the fixture");
    assert!(status.success(), "cargo generate-lockfile failed");
}

#[test]
fn clippy_and_rustfmt_run_sealed_under_check_and_catch_regressions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("app/src")).unwrap();
    std::fs::create_dir_all(ws.join("spikes/nested/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    )
    .unwrap();
    // Nested unrelated Cargo workspace that must be excluded.
    std::fs::write(
        ws.join("spikes/Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"nested\"]\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("spikes/nested/Cargo.toml"),
        "[package]\nname = \"nested\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("spikes/nested/src/lib.rs"),
        "BROKEN RUST SYNTAX !!!\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("BUILD"),
        r#"cargo_workspace(
    name = "ws",
    exclude = ["spikes"],
    clippy = True,
    clippy_args = ["-D", "warnings"],
    rustfmt = True,
)
"#,
    )
    .unwrap();
    generate_lockfile(&ws);

    let registry = builtin_rules();
    let cfg = config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let check_label = Label::parse("//ws:ws[check]").unwrap();

    // 1. Clean workspace passes check + clippy + fmt inside the sealed sandbox.
    let graph = load_package(root, "ws", &registry).unwrap();
    let analyzed = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&check_label)
        .unwrap();
    let actions = demanded_actions(&analyzed, &check_label, false);
    assert_eq!(actions.len(), 3, "expected check + clippy + fmt actions");
    let results = exec.execute_graph(&actions).unwrap();
    for (action, res) in actions.iter().zip(&results) {
        assert!(
            res.success(),
            "action {} failed: {:?}",
            action.name(),
            res.failure_output
        );
    }

    // 2. Editing the excluded nested workspace does NOT bust check/clippy/fmt cache.
    std::fs::write(
        ws.join("spikes/nested/src/lib.rs"),
        "STILL EXCLUDED AND CHANGED\n",
    )
    .unwrap();
    let analyzed2 = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&check_label)
        .unwrap();
    let actions2 = demanded_actions(&analyzed2, &check_label, false);
    let results2 = exec.execute_graph(&actions2).unwrap();
    assert!(
        results2.iter().all(|r| r.cache_hit),
        "editing excluded nested workspace must not invalidate check/clippy/fmt"
    );

    // 3. Introducing a formatting regression fails [fmt].
    std::fs::write(
        ws.join("app/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {   a + b }\n",
    )
    .unwrap();
    let fmt_label = Label::parse("//ws:ws[fmt]").unwrap();
    let analyzed_fmt = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&fmt_label)
        .unwrap();
    let fmt_results = exec
        .execute_graph(&demanded_actions(&analyzed_fmt, &fmt_label, false))
        .unwrap();
    assert!(
        !fmt_results[0].success(),
        "unformatted code must fail cargo fmt --all --check"
    );

    // 4. Introducing a clippy warning fails [clippy] under `-D warnings`.
    std::fs::write(
        ws.join("app/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    return a + b;\n}\n",
    )
    .unwrap();
    let clippy_label = Label::parse("//ws:ws[clippy]").unwrap();
    let analyzed_clippy = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&clippy_label)
        .unwrap();
    let clippy_results = exec
        .execute_graph(&demanded_actions(&analyzed_clippy, &clippy_label, false))
        .unwrap();
    assert!(
        !clippy_results[0].success(),
        "clippy warning must fail under clippy_args = [\"-D\", \"warnings\"]"
    );
}

#[test]
fn test_toolchains_and_exclude_integration_tests_execute_sealed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("a/src")).unwrap();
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
    std::fs::write(
        ws.join("a/src/lib.rs"),
        r#"#[test]
fn unit_uses_git_toolchain() {
    let out = std::process::Command::new("git")
        .arg("--version")
        .output()
        .expect("git should be available via test_toolchains");
    assert!(out.status.success());
}
"#,
    )
    .unwrap();
    std::fs::write(
        ws.join("a/tests/crash.rs"),
        "#[test]\nfn crash_a_passes() { assert_eq!(2 + 2, 4); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("b/Cargo.toml"),
        "[package]\nname = \"pkg-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("b/src/lib.rs"),
        "#[test]\nfn unit_b_passes() { assert_eq!(1 + 1, 2); }\n",
    )
    .unwrap();
    // Same integration test filename `crash.rs` in an excluded package, designed to fail if run.
    std::fs::write(
        ws.join("b/tests/crash.rs"),
        "#[test]\nfn crash_b_must_stay_excluded() { panic!(\"excluded test ran\"); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("BUILD"),
        r#"cargo_workspace(
    name = "ws",
    test_toolchains = ["git"],
    exclude_integration_tests = ["pkg-b:*"],
)
"#,
    )
    .unwrap();
    generate_lockfile(&ws);

    let registry = builtin_rules();
    let cfg = config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &registry).unwrap();
    let analyzed = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();

    let test_actions: Vec<_> = analyzed
        .actions()
        .filter(|a| a.is_test() || a.name().contains("test-compile"))
        .cloned()
        .collect();
    assert!(
        test_actions
            .iter()
            .any(|a| a.name() == "cargo_workspace test //ws:ws integration pkg-a"),
        "expected per-package integration test action for pkg-a"
    );
    assert!(
        !test_actions
            .iter()
            .any(|a| a.name().contains("integration pkg-b")),
        "pkg-b integration tests must be excluded"
    );
    let results = exec.execute_graph(&test_actions).unwrap();
    for (action, res) in test_actions.iter().zip(&results) {
        assert!(
            res.success(),
            "action {} failed: {:?}",
            action.name(),
            res.failure_output
        );
    }
}
