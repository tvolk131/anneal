//! Cargo state grants and action identity across execution modes. Only
//! path-sensitive Darwin debug outputs need separate result scopes.

use anneal_action::{action_digest, Action};
use anneal_analysis::{ActionGraph, Analyzer};
use anneal_core::{AxisValues, Configuration, DebugInfo, ExecMode, Label, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn config(exec_mode: ExecMode, debug_info: DebugInfo) -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            exec_mode,
            debug_info,
            ..Default::default()
        },
    )
}

fn build_action(graph: &ActionGraph) -> Action {
    graph
        .actions()
        .find(|a| a.name().starts_with("cargo_workspace build"))
        .expect("a build action")
        .clone()
}

fn fixture() -> tempfile::TempDir {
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
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    let status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws)
        .status()
        .expect("cargo available");
    assert!(status.success());
    tmp
}

fn build_action_for(
    root: &std::path::Path,
    mode: ExecMode,
    debug_info: DebugInfo,
    exec: &LocalExecutor,
) -> Action {
    let registry = builtin_rules();
    let cfg = config(mode, debug_info);
    let graph = load_package(root, "ws", &registry).unwrap();
    build_action(
        &Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .analyze(&Label::parse("//ws:ws").unwrap())
            .unwrap(),
    )
}

#[test]
fn hermetic_arm_takes_no_state_grant() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    for info in [DebugInfo::Full, DebugInfo::None] {
        let incremental = build_action_for(root, ExecMode::Incremental, info, &exec);
        assert!(
            incremental.has_interleaved_mutation(),
            "incremental cargo mutates warm target/ state"
        );

        let hermetic = build_action_for(root, ExecMode::Hermetic, info, &exec);
        assert!(
            !hermetic.has_interleaved_mutation(),
            "hermetic cargo takes no interleaved state grant — cold and promotable"
        );

        // A mutation grant alone does not partition reusable results. Debug
        // archives on Darwin embed different warm and transient paths.
        assert_eq!(
            action_digest(&incremental) != action_digest(&hermetic),
            cfg!(target_os = "macos") && info != DebugInfo::None
        );
    }
}
