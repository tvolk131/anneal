//! Regression scenarios derived from the onboarding, pricing and contract trials.
mod common;
use common::{commit_seed as commit, local_json as run, write_file as put};

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn dirty_graph_unions_dependencies_and_retries_blocked_consumers() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let original =
        r#"genrule(name="api", outs=["types"], cmd="echo foo > $(OUTS)", deterministic=True)"#;
    put(root, "api/BUILD", original);
    for dir in ["web", "release"] {
        put(
            root,
            &format!("{dir}/BUILD"),
            r#"command_test(name="ok",deps=["//api:api"],cmd="test -s types",deterministic=True)"#,
        );
    }
    put(
        root,
        "other/BUILD",
        r#"command_test(name="unrelated",cmd="exit 1")"#,
    );
    commit(root);
    let clean = run(root, &["verify"], 0);
    assert_eq!(clean["actions"], json!([]));
    assert_eq!(clean["complete"], false);
    put(
        root,
        "api/BUILD",
        &original.replace("echo foo > $(OUTS)", "echo bad >&2; exit 1"),
    );
    let failed = run(root, &["verify", "--base", "HEAD"], 1);
    assert_eq!(failed["summary"]["executed"], 1);
    assert_eq!(failed["summary"]["skipped"], 2);
    let cause = failed["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["code"] == "action_failed")
        .unwrap();
    assert_eq!(cause["blocked_count"], 2);
    assert_eq!(
        run(root, &["failures"], 0)["failures"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    put(root, "api/BUILD", original);
    let retry = run(root, &["retry"], 0);
    assert_eq!(retry["actions"].as_array().unwrap().len(), 3);
    assert_eq!(retry["complete"], false);
    put(root, "outside", "global dirty input");
    let all = run(root, &["verify"], 1);
    assert_eq!(all["scope"]["workspace_wide"], true);
    assert_eq!(all["actions"].as_array().unwrap().len(), 4);
}

#[cfg(target_os = "macos")]
#[test]
fn committing_a_warm_edit_cannot_quarantine_debug_libraries() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\ntarget/\n"),
        ("BUILD", "cargo_workspace(name='suite')"),
        (
            "Cargo.toml",
            "[workspace]\nmembers=['a','b']\nresolver='2'\n",
        ),
    ]);
    let root = tmp.path();
    let mut lock = "version=4\n".to_owned();
    for name in ["a", "b"] {
        let package = format!("name='{name}'\nversion='0.1.0'\n");
        put(
            root,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\n{package}edition='2021'\n"),
        );
        lock.push_str(&format!("[[package]]\n{package}"));
        put(
            root,
            &format!("{name}/src/lib.rs"),
            "pub fn value() -> i32 { 1 }",
        );
    }
    put(root, "Cargo.lock", &lock);
    commit(root);
    run(root, &["--debug-info", "full", "verify", "--full"], 0);
    put(root, "a/src/lib.rs", "pub fn value() -> i32 { 2 }");
    run(root, &["--debug-info", "full", "verify"], 0);
    commit(root);
    for _ in 0..2 {
        let report = run(root, &["--debug-info", "full", "verify", "--full"], 0);
        assert_eq!(report["ok"], true, "{report}");
    }
}

#[test]
fn warm_workspace_build_script_tracks_reads_missing_from_rerun_directives() {
    let tmp = common::workspace(&[
        ("BUILD", "cargo_workspace(name='ws')"),
        (
            "Cargo.toml",
            "[package]\nname='gen'\nversion='0.1.0'\nedition='2021'\n",
        ),
        (
            "Cargo.lock",
            "version=4\n[[package]]\nname='gen'\nversion='0.1.0'\n",
        ),
        (
            "build.rs",
            r#"fn main() {
        println!("cargo:rerun-if-changed=build.rs");
        let value = std::fs::read_to_string("schema.txt").unwrap();
        println!("cargo:rustc-env=VALUE={value}");
    }"#,
        ),
        (
            "src/lib.rs",
            r#"#[test] fn current() {
        assert_eq!(env!("VALUE"), include_str!("../schema.txt"));
    }"#,
        ),
    ]);
    let root = tmp.path();
    for value in ["old", "new", "end"] {
        put(root, "schema.txt", value);
        let report = run(root, &["--exec-mode", "incremental", "test", "//:ws"], 0);
        assert_eq!(report["ok"], true, "{report}");
    }
}

#[test]
fn cargo_member_suggestions_cannot_skip_a_cross_member_include() {
    let tmp = common::workspace(&[
        ("BUILD", "cargo_workspace(name='suite')"),
        (
            "Cargo.toml",
            "[workspace]\nmembers=['prices','consumer']\nresolver='2'\n",
        ),
    ]);
    let root = tmp.path();
    let mut lock = "version=4\n".to_owned();
    for name in ["consumer", "prices"] {
        let package = format!("name='{name}'\nversion='0.1.0'\n");
        put(
            root,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\n{package}edition='2021'\n"),
        );
        lock.push_str(&format!("[[package]]\n{package}"));
    }
    put(root, "Cargo.lock", &lock);
    // There is no edge in Cargo.toml. Only the compiler sees this dependency.
    put(
        root,
        "consumer/src/lib.rs",
        r#"
        #[test] fn embedded_price() {
            assert!(include_str!("../../prices/src/lib.rs").contains("= 1;"));
        }
    "#,
    );
    let price = |value| {
        put(
            root,
            "prices/src/lib.rs",
            &format!(
                "pub const PRICE: u32 = {value};\n#[test] fn valid() {{ assert!(PRICE > 0); }}"
            ),
        )
    };
    price(1);
    commit(root);
    run(root, &["verify", "--full"], 0);
    price(2);
    let quick = run(root, &["verify", "--quick"], 0);
    assert_eq!(quick["complete"], false);
    assert!(!quick["scope"]["deferred"].as_array().unwrap().is_empty());
    for args in [&["verify"][..], &["verify", "--full"]] {
        let report = run(root, args, 1);
        assert!(
            report["actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|action| action["code"] == "test_failed" && action["cases"]["failed"] == 1),
            "{report}"
        );
    }
}

#[test]
fn quick_feedback_includes_downstream_invoice_test_and_marks_deferred_work() {
    let tmp = common::workspace(&[
        ("BUILD", "cargo_workspace(name='suite')"),
        (
            "Cargo.toml",
            "[workspace]\nmembers=['prices','report','clock']\nresolver='2'\n",
        ),
    ]);
    let root = tmp.path();
    let mut lock = "version=4\n".to_string();
    for name in ["clock", "prices", "report"] {
        let pkg = format!("name='{name}'\nversion='0.1.0'\n");
        let (deps, requires) = if name == "report" {
            (
                "[dependencies]\nprices={path='../prices'}\n",
                "dependencies=['prices']\n",
            )
        } else {
            ("", "")
        };
        put(
            root,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\n{pkg}edition='2021'\n{deps}"),
        );
        lock.push_str(&format!("[[package]]\n{pkg}{requires}"));
    }
    put(root, "Cargo.lock", &lock);
    put(
        root,
        "clock/src/lib.rs",
        "#[test] fn unrelated(){panic!(\"clock\")}",
    );
    put(root, "prices/src/lib.rs", "pub fn dollars()->u32{1}");
    put(
        root,
        "report/src/lib.rs",
        "pub fn invoice()->u32{ prices::dollars() }",
    );
    put(
        root,
        "report/tests/invoice.rs",
        "#[test] fn invoice(){assert_eq!(report::invoice(),1)}",
    );
    commit(root);
    run(root, &["baseline", "create"], 1);
    put(root, "prices/src/lib.rs", "pub fn dollars()->u32{2}");
    let focused = run(root, &["tests-for", "prices/src/lib.rs"], 0);
    let invoice = "//:suite[test:integration:report:invoice]";
    assert!(focused["focused"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["argv"] == json!(["anneal", "test", invoice])));
    let quick = run(root, &["verify", "--quick", "--compare", "baseline"], 1);
    let missed = quick["unverified_baseline_failures"].as_array().unwrap();
    assert_eq!(missed.len(), 1);
    assert!(missed[0].as_str().unwrap().contains("clock"));
    let failed = quick["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["code"] == "test_failed")
        .unwrap();
    assert_eq!(
        failed["diagnostics"][0]["location"]["workspace_file"],
        "report/tests/invoice.rs"
    );
    assert_eq!(failed["retry"], json!([["anneal", "test", invoice]]));
    assert_eq!(quick["complete"], false);
    assert!(quick["scope"]["deferred"].as_array().unwrap().len() >= 2);
    assert!(quick["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"]
            .as_str()
            .unwrap()
            .contains("[test:integration:report:invoice]")
            && a["code"] == "test_failed"));
    put(
        root,
        "report/tests/invoice.rs",
        "#[test] fn invoice(){assert_eq!(report::invoice(),2)}",
    );
    let retry = run(root, &["retry"], 0);
    assert_eq!(retry["actions"].as_array().unwrap().len(), 1);
    let report = run(root, &["verify", "--compare", "baseline"], 1);
    let failures: Vec<_> = report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["code"] != "ok")
        .collect();
    assert_eq!(failures.len(), 1, "{report}");
    assert_eq!(failures[0]["comparison"], "same_failure", "{report}");
    assert_eq!(failures[0]["cases"]["failed"], 1);
    assert_eq!(run(root, &["failures", "--new"], 0)["failures"], json!([]));
    put(
        root,
        "clock/src/lib.rs",
        r#"#[test] fn unrelated(){panic!("different")}"#,
    );
    run(root, &["verify", "--full", "--compare", "baseline"], 1);
    assert_eq!(
        run(root, &["failures", "--new"], 0)["failures"][0]["comparison"],
        "changed_failure"
    );
}

#[test]
fn missing_and_incompatible_baselines_are_errors_and_history_omits_logs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(
        root,
        "BUILD",
        r#"command_test(name="a",cmd="echo private-log-marker; exit 1")"#,
    );
    run(root, &["verify", "--full", "--compare", "baseline"], 2);
    run(root, &["baseline", "create"], 1);
    run(
        root,
        &[
            "verify",
            "--full",
            "--compare",
            "baseline",
            "--opt-level",
            "release",
        ],
        2,
    );
    assert!(
        !fs::read_to_string(root.join(".anneal/local/verification-v1.json"))
            .unwrap()
            .contains("private-log-marker")
    );
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .args(["test", "//:a"])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!text.contains("ok  command_test"), "{text}");
}

#[test]
fn build_exports_an_independent_file_and_never_clobbers_a_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(
        root,
        "BUILD",
        r#"genrule(name="file", outs=["artifact"], cmd="printf verified > $(OUTS)", deterministic=True)"#,
    );
    assert_eq!(run(root, &["explain"], 0)["targets"], json!([]));
    assert!(!root.join(".anneal").exists());
    let export = |dest: &str, code: i32| run(root, &["build", "//:file", "--out", dest], code);
    export("dist/nested/copy", 0);
    assert_eq!(
        fs::read(root.join("dist/nested/copy")).unwrap(),
        b"verified"
    );
    export("copy", 0);
    assert_eq!(fs::read(root.join("copy")).unwrap(), b"verified");
    put(root, "copy", "edited");
    export("copy", 2);
    assert_eq!(fs::read(root.join("copy")).unwrap(), b"edited");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();
        export("dangling", 2);
        assert!(!root.join("missing").exists());
    }
    assert_eq!(export("again", 0)["actions"][0]["cache"], "local");
    assert_eq!(fs::read(root.join("again")).unwrap(), b"verified");
    assert_eq!(run(root, &["explain"], 0)["targets"], json!(["//:file"]));
    run(root, &["build", "//...", "--out", "bad"], 2);
    assert!(!root.join("bad").exists());
}

#[test]
fn dirty_affected_and_compact_subcommand_help_are_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(
        root,
        "pkg/BUILD",
        r#"command_test(name="suite",cmd="true")"#,
    );
    commit(root);
    put(root, "pkg/new", "edit");
    let cli = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let affected: Value =
        serde_json::from_str(&cli(&["affected", "--explain", "--format", "json"])).unwrap();
    assert_eq!(affected["targets"], json!(["//pkg:suite"]));
    assert_eq!(affected["changed_files"], json!(["pkg/new"]));
    let help = cli(&["test", "--help"]);
    assert!(
        help.contains("[test:integration:")
            && help.contains("--case")
            && help.contains("anneal --help")
    );
    assert!(!help.contains("--machine-jobs"));
    assert!(cli(&["--help"]).contains("--machine-jobs"));
    assert!(!root.join(".anneal").exists());
}

#[test]
fn status_compares_content_even_for_dirty_and_newly_committed_edits() {
    let temp = common::workspace(&[
        (
            "BUILD",
            r#"command_test(name="t",srcs=["input.sh"],cmd="sh input.sh")"#,
        ),
        ("input.sh", "exit 1"),
        (".gitignore", "ignored\n"),
    ]);
    let root = temp.path();
    commit(root);
    put(root, "input.sh", "exit 0");
    let report = run(root, &["verify"], 0);
    assert_eq!(report["warnings"], json!([]));
    let state = || run(root, &["status"], 0)["freshness"].clone();
    put(root, "ignored", "text");
    assert_eq!(state()["state"], "current");
    put(root, "input.sh", "exit 2");
    put(root, "tests/new.py", "unconsumed");
    assert_eq!(
        state(),
        json!({"state":"stale","count":2,"changed_files":["input.sh","tests/new.py"]})
    );
    fs::remove_file(root.join("tests/new.py")).unwrap();
    let failed = run(root, &["verify"], 1);
    assert_eq!(failed["ok"], false);
    assert_eq!(state()["state"], "current");
    put(root, ".gitignore", "ignored\n.anneal/\n");
    put(root, "input.sh", "exit 0");
    commit(root);
    assert_eq!(state()["state"], "stale");
    run(root, &["verify", "--full"], 0);
    fs::remove_file(root.join("input.sh")).unwrap();
    assert_eq!(state()["changed_files"], json!(["input.sh"]));
    let path = root.join(".anneal/local/verification-v1.json");
    let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("snapshot");
    fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(state()["state"], "unknown");
}

#[test]
fn lost_test_discovery_and_unconsumed_source_are_advisory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let write = |n: u32| {
        put(
            root,
            "BUILD",
            &format!(r#"command_test(name="suite",cmd="echo 'Ran {n} tests in 0s'; echo OK")"#),
        )
    };
    write(0);
    commit(root);
    let first = run(root, &["verify", "--full"], 0);
    assert_eq!(first["warnings"], json!([]));
    assert_eq!(first["zero_case_actions"].as_array().unwrap().len(), 1);
    write(2);
    run(root, &["verify"], 0);
    write(0);
    put(root, "test_lost.py", "assert False");
    let current = run(root, &["verify"], 0);
    assert_eq!(current["ok"], true);
    assert_eq!(current["warnings"], run(root, &["status"], 0)["warnings"]);
    let warnings = current["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["code"] == "lost_test_cases" && w["previous"] == 2),
        "{current}"
    );
    assert!(warnings
        .iter()
        .any(|w| w["code"] == "no_direct_input" && w["path"] == "test_lost.py"));
}

fn run_human(root: &Path, args: &[&str], exit: i32) -> String {
    let out = common::workspace_command(root, "local")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(exit), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn partial_adoption_fastapi_python_npm_surfaces_native_commands_by_scope() {
    let tmp = common::workspace(&[
        (
            "backend/pyproject.toml",
            "[project]\nname = \"app\"\n[dependency-groups]\ndev = [\"pytest>=8.0\"]\n",
        ),
        (
            "backend/uv.lock",
            "[[package]]\nname = \"fastapi\"\nsource = { registry = \"https://pypi.org/simple\" }\n",
        ),
        ("backend/app/models.py", "class Item: pass\n"),
        ("backend/app/tests/test_models.py", "def test_item(): pass\n"),
        (
            "backend/BUILD",
            r#"command_test(name="schema_check", srcs=["app/models.py"], cmd="true")"#,
        ),
        (
            "frontend/package.json",
            r#"{"name":"frontend","scripts":{"dev":"vite","build":"tsc -b && vite build","prebuild":"touch RAN"}}"#,
        ),
        ("frontend/package-lock.json", "{}"),
        ("frontend/src/App.tsx", "export const App = 1;\n"),
        (
            "frontend/BUILD",
            r#"command_test(name="client_check", srcs=["src/App.tsx"], cmd="true")"#,
        ),
    ]);
    let root = tmp.path();
    commit(root);

    // Full verification surfaces both uncovered native projects without executing them.
    let full = run(root, &["verify", "--full"], 0);
    assert_eq!(full["ok"], true);
    assert_eq!(full["warnings"], json!([]));
    let native = full["native"].as_array().unwrap();
    assert_eq!(native.len(), 2, "{full}");
    assert_eq!(native[0]["manifest"], "backend/pyproject.toml");
    assert_eq!(native[0]["scope"], "full");
    assert_eq!(native[0]["tests"][0]["command"], "(cd backend && pytest)");
    assert_eq!(native[0]["tests"][0]["kind"], "test");
    assert_eq!(native[1]["manifest"], "frontend/package.json");
    assert_eq!(native[1]["scope"], "full");
    assert_eq!(
        native[1]["tests"][0]["command"],
        "(cd frontend && npm run build)"
    );
    assert_eq!(native[1]["tests"][0]["kind"], "build");

    let human = run_human(root, &["verify", "--full"], 0);
    assert!(human.contains("full scope"), "{human}");
    assert!(human.contains("unless covered by custom checks"), "{human}");
    assert!(human.contains("(cd backend && pytest)"), "{human}");
    assert!(human.contains("(cd frontend && npm run build)"), "{human}");

    // Focused target verification only surfaces the selected package's native project.
    let focused = run(root, &["verify", "//backend:schema_check"], 0);
    let focused_native = focused["native"].as_array().unwrap();
    assert_eq!(focused_native.len(), 1, "{focused}");
    assert_eq!(focused_native[0]["manifest"], "backend/pyproject.toml");
    assert_eq!(focused_native[0]["scope"], "focused");

    // Affected verification scopes to the edited project and surfaces focused + full tests.
    put(
        root,
        "backend/app/tests/test_models.py",
        "def test_item(): assert True\n",
    );
    let affected = run(root, &["verify"], 0);
    let affected_native = affected["native"].as_array().unwrap();
    assert_eq!(affected_native.len(), 1, "{affected}");
    assert_eq!(affected_native[0]["manifest"], "backend/pyproject.toml");
    assert_eq!(affected_native[0]["scope"], "affected");
    assert_eq!(
        affected_native[0]["tests"][0]["command"],
        "(cd backend && pytest app/tests/test_models.py)"
    );
    assert_eq!(affected_native[0]["tests"][0]["scope"], "focused");
    assert_eq!(
        affected_native[0]["tests"][1]["command"],
        "(cd backend && pytest)"
    );
    assert_eq!(affected_native[0]["tests"][1]["scope"], "full");

    let quick = run(root, &["verify", "--quick"], 0);
    assert_eq!(quick["native"][0]["scope"], "focused");

    // Exit status is never altered by native suggestions when a managed check fails.
    put(
        root,
        "backend/BUILD",
        r#"command_test(name="schema_check", srcs=["app/models.py"], cmd="exit 1")"#,
    );
    let failed = run(root, &["verify", "//backend:schema_check"], 1);
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["native"][0]["manifest"], "backend/pyproject.toml");

    assert!(!root.join("frontend/RAN").exists());
}

#[test]
fn partial_adoption_ipywidgets_yarn_python_avoids_workspace_member_noise() {
    let tmp = common::workspace(&[
        (
            "package.json",
            r#"{
            "private": true,
            "packageManager": "yarn@3.6.4",
            "workspaces": ["packages/*"],
            "scripts": {
                "build": "tsc -b",
                "test": "karma start --single-run",
                "pretest": "touch RAN"
            }
        }"#,
        ),
        ("yarn.lock", ""),
        (
            "packages/base/package.json",
            r#"{"name":"@jupyter-widgets/base","scripts":{"build":"tsc -b","test":"karma start"}}"#,
        ),
        (
            "packages/controls/package.json",
            r#"{"name":"@jupyter-widgets/controls","scripts":{"build":"tsc -b"}}"#,
        ),
        (
            "python/ipywidgets/pyproject.toml",
            "[project]\nname = \"ipywidgets\"\n[project.optional-dependencies]\ntest = [\"pytest>=7\"]\n",
        ),
        ("python/ipywidgets/ipywidgets/widgets/tests/test_widget.py", "def test_w(): pass\n"),
    ]);
    let root = tmp.path();
    // Unsupported or scriptless manifests should be ignored without errors or noise.
    put(root, "misc/pyproject.toml", "[project]\nname = \"misc\"\n");
    put(root, "native_c/CMakeLists.txt", "project(demo)\n");
    put(
        root,
        "BUILD",
        r#"command_test(name="version_check", cmd="true")"#,
    );
    commit(root);

    let full = run(root, &["verify", "--full"], 0);
    let native = full["native"].as_array().unwrap();
    assert_eq!(native.len(), 2, "{full}");
    assert_eq!(native[0]["manifest"], "package.json");
    assert_eq!(native[0]["tests"][0]["command"], "yarn run test");
    assert_eq!(native[0]["tests"][1]["command"], "yarn run build");
    assert_eq!(native[1]["manifest"], "python/ipywidgets/pyproject.toml");
    assert_eq!(
        native[1]["tests"][0]["command"],
        "(cd python/ipywidgets && pytest)"
    );
    assert!(!root.join("RAN").exists());

    // Clean affected verify runs nothing and stays quiet.
    let clean = run(root, &["verify"], 0);
    assert!(clean.get("native").is_none(), "{clean}");

    // Some Yarn roots have a build script and keep tests in member packages.
    put(
        root,
        "package.json",
        r#"{"workspaces":["packages/*"],"scripts":{"build":"tsc -b"}}"#,
    );
    let report = run(root, &["verify", "--full"], 0);
    let commands = &report["native"][1]["tests"];
    assert_eq!(commands.as_array().unwrap().len(), 1);
    assert_eq!(
        commands[0]["command"],
        "(cd packages/base && yarn run test)"
    );
}

#[test]
fn feature_variants_can_share_private_cargo_paths_and_fail_independently() {
    let tmp = common::workspace(&[
        (
            "BUILD",
            "cargo_workspace(name='base')\ncargo_workspace(name='extra', features=['extra'])\n",
        ),
        (
            "Cargo.toml",
            "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n[features]\nextra=[]\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n[[package]]\nname='demo'\nversion='0.1.0'\n",
        ),
        ("src/lib.rs", "#[test] fn ok() {}\n"),
    ]);
    let root = tmp.path();
    commit(root);
    let clean = run(root, &["verify", "--full"], 0);
    for target in ["//:base", "//:extra"] {
        assert_eq!(clean["test_suites"][target]["non_skipped_cases"], 1);
    }
    put(
        root,
        "src/lib.rs",
        "#[test] fn ok() { assert!(!cfg!(feature = \"extra\")); }\n",
    );
    let broken = run(root, &["verify"], 1);
    assert_eq!(broken["test_suites"]["//:base"]["unsuccessful_actions"], 0);
    assert_eq!(broken["test_suites"]["//:extra"]["unsuccessful_actions"], 1);
}

#[test]
fn managed_repos_without_gaps_stay_quiet_in_verify() {
    let tmp = common::workspace(&[
        ("BUILD", "cargo_workspace(name='app')\n"),
        (
            "Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n[[package]]\nname = 'app'\nversion = '0.1.0'\n",
        ),
        ("src/lib.rs", "#[test] fn ok() {}\n"),
    ]);
    let root = tmp.path();
    commit(root);

    let report = run(root, &["verify", "--full"], 0);
    assert!(report.get("native").is_none(), "{report}");
    let human = run_human(root, &["verify", "--full"], 0);
    assert!(!human.contains("Native project commands"), "{human}");
}

#[test]
fn declared_host_checks_are_opt_in_uncached_and_recorded_without_output() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\nbackend/runs\n"),
        (
            "BUILD",
            "command_test(name='syntax', cmd='true', deterministic=True)",
        ),
        ("backend/version", "2.1"),
        (
            "anneal.toml",
            r#"
[[verify.native]]
name="protocol"
cwd="backend"
argv=["sh","-c","echo PRIVATE_OUTPUT; echo test >> runs; test $(cat version) = 2.2 || exit 7","PRIVATE_ARGUMENT"]
[[verify.native]]
name="client"
cwd="."
argv=["sh","-c","test -s backend/runs"]
"#,
        ),
    ]);
    let root = tmp.path();
    commit(root);
    let plan = run(root, &["plan"], 0);
    assert_eq!(plan["native_checks"], json!(["protocol", "client"]));
    assert!(!root.join(".anneal").exists());
    let managed = run(root, &["verify", "--full"], 1);
    assert_eq!(managed["ok"], false);
    assert_eq!(managed["managed_ok"], true);
    assert_eq!(managed["complete"], false);
    assert_eq!(managed["native_checks"][0]["status"], "pending");
    assert!(!root.join("backend/runs").exists());
    let combined = run(root, &["verify", "--with-native"], 1);
    assert_eq!(combined["managed_ok"], true);
    assert_eq!(combined["ok"], false);
    assert_eq!(combined["summary"]["local_hits"], 1);
    assert_eq!(
        combined["native_checks"][0],
        json!({"name":"protocol","status":"failed","exit":7})
    );
    assert_eq!(combined["native_checks"][1]["status"], "passed");
    assert_eq!(combined["run"]["native_failed"], 1);
    let status = run(root, &["status"], 0);
    assert_eq!(status["run"]["ok"], false);
    assert_eq!(status["run"]["native_checks"], combined["native_checks"]);
    assert_eq!(
        run(root, &["failures"], 0)["failures"][0]["action"],
        "native protocol"
    );
    let dir = root.join(".anneal/local/verification-v1.json");
    for text in [
        fs::read_to_string(dir).unwrap(),
        combined.to_string(),
        status.to_string(),
    ] {
        assert!(!text.contains("PRIVATE_"));
    }
    assert!(run(root, &["retry"], 2)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--with-native"));
    put(root, "backend/version", "2.2");
    let pass = run(root, &["verify", "--full", "--with-native"], 0);
    assert_eq!(pass["complete"], true);
    assert_eq!(pass["run"]["native_failed"], 0);
    assert_eq!(run(root, &["failures"], 0)["failures"], json!([]));
    assert_eq!(
        fs::read_to_string(root.join("backend/runs")).unwrap(),
        "test\ntest\n"
    );
}

#[test]
fn host_checks_do_not_run_when_managed_verification_fails_or_during_retry() {
    let tmp = common::workspace(&[
        ("BUILD", "command_test(name='syntax', cmd='exit 3')"),
        (
            "anneal.toml",
            "[[verify.native]]\nname='blocked'\ncwd='.'\nargv=['touch','ran']",
        ),
    ]);
    let root = tmp.path();
    let fail = run(root, &["verify", "--with-native"], 1);
    assert_eq!(fail["native_checks"][0]["status"], "blocked");
    assert_eq!(fail["complete"], false);
    put(root, "BUILD", "command_test(name='syntax', cmd='true')");
    assert_eq!(
        run(root, &["retry"], 0)["native_checks"][0]["status"],
        "pending"
    );
    assert!(!root.join("ran").exists());
}

#[test]
fn combined_verification_allows_nested_setup_and_rejects_recursion() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "BUILD", "command_test(name='syntax', cmd='true')");
    put(
        root,
        "anneal.toml",
        &format!(
            r#"
[[verify.native]]
name='setup'
cwd='.'
argv=['{}','setup']
timeout_seconds=5
[[verify.native]]
name='recursive'
cwd='.'
argv=['{}','verify','--with-native']
timeout_seconds=5
"#,
            env!("CARGO_BIN_EXE_anneal"),
            env!("CARGO_BIN_EXE_anneal")
        ),
    );
    let fail = run(root, &["verify", "--with-native"], 1);
    assert_eq!(fail["native_checks"][0]["exit"], 0);
    assert_eq!(fail["native_checks"][1]["exit"], 2);
}

#[test]
fn host_checks_validate_all_commands_and_respect_execution_policy() {
    let tmp = common::workspace(&[
        ("BUILD", "command_test(name='syntax', cmd='true')"),
        ("anneal.toml", ""),
    ]);
    let root = tmp.path();
    run(root, &["verify", "--with-native"], 2);
    let good = "[[verify.native]]\nname='check'\ncwd='.'\nargv=['touch','ran']\n";
    put(root, "anneal.toml", good);
    run(root, &["--require-enforced", "verify", "--with-native"], 2);
    std::os::unix::fs::symlink(root, root.join("link")).unwrap();
    for bad in [
        "name='check'\ncwd='.'\nargv=['true']",
        "name='invalid name'\ncwd='.'\nargv=['true']",
        "name='test'\ncwd='link'\nargv=['true']",
        "name='test'\ncwd='..'\nargv=['true']",
        "name='test'\ncwd='/'\nargv=['true']",
        "name='test'\ncwd='.'\nargv=[]",
        "name='test'\ncwd='.'\nargv=['true']\ntimeout_seconds=0",
    ] {
        put(
            root,
            "anneal.toml",
            &format!("{good}[[verify.native]]\n{bad}"),
        );
        run(root, &["verify", "--with-native"], 2);
    }
    assert!(!root.join("ran").exists());
}

#[test]
fn native_timeout_and_missing_executable_fail_even_with_a_green_graph() {
    let tmp = common::workspace(&[
        ("BUILD", "command_test(name='syntax', cmd='true')"),
        (
            "anneal.toml",
            r#"
[[verify.native]]
name='missing'
cwd='.'
argv=['./missing-executable']
[[verify.native]]
name='slow'
cwd='.'
argv=['sh','-c','sleep 20']
timeout_seconds=1
"#,
        ),
    ]);
    let root = tmp.path();
    let fail = run(root, &["verify", "--with-native"], 1);
    assert_eq!(fail["managed_ok"], true);
    assert_eq!(fail["run"]["native_failed"], 2);
    assert_eq!(fail["native_checks"][1]["exit"], Value::Null);
}

#[test]
fn combined_verification_keeps_unrelated_suite_suggestions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "BUILD", "command_test(name='syntax', cmd='true')");
    for dir in ["api", "web", "lib"] {
        put(
            root,
            &format!("{dir}/pyproject.toml"),
            "[project]\nname='sample'\n[project.optional-dependencies]\ntest=['pytest']\n",
        );
        put(
            root,
            &format!("{dir}/tests/test_sample.py"),
            "def test_sample(): pass",
        );
    }
    put(
        root,
        "anneal.toml",
        r#"
[[verify.native]]
name = "api"
cwd = "api"
argv = ["pytest"]
[[verify.native]]
name = "web-focused"
cwd = "web"
argv = ["pytest", "tests/test_sample.py"]
"#,
    );
    put(root, "bin/pytest", "#!/bin/sh\nexit 0\n");
    fs::set_permissions(root.join("bin/pytest"), fs::Permissions::from_mode(0o755)).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .args(["verify", "--with-native", "--json"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let suggestions = report["native"].as_array().unwrap();
    let dirs: Vec<_> = suggestions
        .iter()
        .map(|p| p["cwd"].as_str().unwrap())
        .collect();
    assert_eq!(dirs, ["lib", "web"]);
}

#[test]
fn filegroups_are_inputs_only_when_all_their_sources_are_staged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let build = r#"
filegroup(name='direct', srcs=['input'])
filegroup(name='manual', srcs=['manual.1'])
tar_pkg(name='docs', deps={'//pkg:manual':'share/man/manual.1'}, out='manual.tar.gz')
filegroup(name='routed', srcs=['data'])
command_test(name='check', srcs=['input'], deps={'//pkg:routed':'renamed'}, cmd='test -f renamed')
"#;
    put(root, "pkg/BUILD", build);
    for name in ["input", "data", "unused", "manual.1"] {
        put(root, &format!("pkg/{name}"), "identical contents");
    }
    let full = run(root, &["verify", "--full"], 0);
    assert_eq!(full["complete"], true, "{full}");
    assert_eq!(
        full["scope"]["input_groups"],
        json!(["//pkg:direct", "//pkg:manual", "//pkg:routed"])
    );
    put(
        root,
        "pkg/BUILD",
        &format!("{build}\nfilegroup(name='partial',srcs=['input','unused'])"),
    );
    let partial = run(root, &["verify", "--full"], 1);
    assert_eq!(partial["ok"], false);
    assert_eq!(partial["complete"], false);
    assert_eq!(partial["scope"]["unsupported"], json!(["//pkg:partial"]));
}

#[test]
fn requirements_select_real_graph_steps_and_fail_closed_on_missing_targets() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/"),
        (
            "api/BUILD",
            "genrule(name='schema',srcs=['input'],outs=['out'],cmd='cp input out')",
        ),
        ("api/input", "v1"),
        ("other/BUILD", "command_test(name='unrelated',cmd='true')"),
        ("other/input", "v1"),
        ("tests/BUILD", "command_test(name='compat',cmd='exit 42')"),
    ]);
    let root = tmp.path();
    let policy =
        "[[verify.required]]\ntarget='//tests:compat'\nkind='test'\nwhen=['//api:schema']\n";
    put(root, "anneal.toml", policy);
    commit(root);
    put(root, "other/input", "v2");
    assert_eq!(
        run(root, &["verify"], 0)["scope"]["targets"],
        json!(["//other:unrelated"])
    );
    put(root, "api/input", "v2");
    let plan = run(root, &["plan"], 0);
    assert_eq!(
        plan["required"],
        json!([{"target":"//tests:compat","kind":"test"}])
    );
    let quick = run(root, &["verify", "--quick"], 0);
    assert_eq!(quick["scope"]["deferred"], plan["required"]);
    assert_eq!(quick["complete"], false);
    let fail = run(root, &["verify"], 1);
    assert_eq!(fail["scope"]["required"], plan["required"]);
    assert_eq!(fail["run"]["failed"], 1);
    put(
        root,
        "tests/BUILD",
        "command_test(name='compat',cmd='true')",
    );
    assert_eq!(run(root, &["retry"], 0)["ok"], true);
    let pass = run(root, &["verify"], 0);
    assert_eq!(pass["complete"], true);
    assert_eq!(pass["actions"].as_array().unwrap().len(), 3);
    for bad in [
        policy.replace("compat", "missing"),
        policy.replace("test'", "build'"),
        policy.replace("schema", "unknown"),
    ] {
        put(root, "anneal.toml", &bad);
        assert!(run(root, &["verify"], 2)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("verify.required"));
    }
}

#[test]
fn verify_reuses_the_graph_to_protect_generated_trees_without_writing() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\nweb/client/\n"),
        ("api/input", "v1"),
        (
            "api/BUILD",
            r#"genrule(name='schema',srcs=['input'],out_dirs=['client'],cmd='mkdir -p client && cp input client/types.ts',deterministic=True)"#,
        ),
        (
            "web/BUILD",
            r#"command_test(name='types',deps={'//api:schema':'client'},cmd='test -s client/types.ts')"#,
        ),
    ]);
    let root = tmp.path();
    let policy = "[[materialize]]\ntarget='//web:types'\n";
    put(root, "anneal.toml", policy);
    commit(root);
    put(root, "api/input", "v2");
    let ok = run(root, &["verify"], 0);
    assert_eq!(ok["complete"], true);
    assert_eq!(ok["actions"].as_array().unwrap().len(), 2);
    assert!(!root.join("web/client").exists());
    assert!(Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .arg("setup")
        .status()
        .unwrap()
        .success());
    put(root, "api/input", "v3");
    assert_eq!(run(root, &["verify"], 0)["ok"], true);
    let path = "web/client/types.ts";
    fs::remove_file(root.join(path)).unwrap();
    put(root, path, "edited");
    let edited = run(root, &["verify"], 1);
    assert_eq!(edited["generated_issues"][0]["code"], "edited_generated");
    assert_eq!(run(root, &["failures"], 0)["failures"][0]["path"], path);
    assert_eq!(fs::read_to_string(root.join(path)).unwrap(), "edited");
    assert!(Command::new("git")
        .current_dir(root)
        .args(["add", "-f", path])
        .status()
        .unwrap()
        .success());
    assert_eq!(
        run(root, &["verify"], 1)["generated_issues"][0]["code"],
        "tracked_generated"
    );
    fs::remove_dir_all(root.join(".anneal")).unwrap();
    // Routing alone opts into the generated-output invariant.
    fs::remove_file(root.join("anneal.toml")).unwrap();
    assert_eq!(
        run(root, &["verify"], 1)["generated_issues"][0]["code"],
        "tracked_generated"
    );
    put(root, "anneal.toml", &format!("{policy}tracked=['{path}']"));
    assert_eq!(
        run(root, &["verify"], 1)["generated_issues"][0]["code"],
        "stale_generated"
    );
    put(root, path, "v3");
    assert_eq!(run(root, &["verify"], 0)["ok"], true);
}

#[test]
fn required_test_cannot_pass_with_only_skipped_cases() {
    let tmp = common::workspace(&[
        (
            "anneal.toml",
            "[[verify.required]]\ntarget='//:suite'\nkind='test'",
        ),
        (
            "BUILD",
            r#"command_test(name="suite",cmd="echo '2 skipped in 0.02s'")"#,
        ),
    ]);
    let root = tmp.path();
    let report = run(root, &["verify", "--full"], 1);
    assert_eq!(report["complete"], false);
    assert_eq!(report["actions"][0]["code"], "empty_required_suite");
    assert_eq!(run(root, &["retry"], 1)["ok"], false);
    put(
        root,
        "BUILD",
        r#"command_test(name="suite",cmd="echo '1 passed, 1 skipped in 0.02s'")"#,
    );
    assert_eq!(run(root, &["verify", "--full"], 0)["complete"], true);
}

#[test]
fn api_client_example_verifies_the_generated_decoder_on_clean_and_edited_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/api-client");
    for path in [
        ".gitignore",
        "anneal.toml",
        "api/BUILD.anneal",
        "api/schema.py",
        "api/pyproject.toml",
        "api/uv.lock",
        "codegen/BUILD.anneal",
        "codegen/generate.mjs",
        "codegen/package-lock.json",
        "codegen/package.json",
        "web/BUILD.anneal",
        "web/item.test.mjs",
        "web/package-lock.json",
        "web/package.json",
    ] {
        put(root, path, &fs::read_to_string(example.join(path)).unwrap());
    }
    commit(root);
    // Runner cwd changes must not invalidate TMPDIR or other sandbox paths.
    let first = run(
        root.parent().unwrap(),
        &[
            "--workspace-root",
            root.file_name().unwrap().to_str().unwrap(),
            "verify",
            "--full",
        ],
        0,
    );
    assert_eq!(first["complete"], true);
    let generated = root.join("web/client/item.mjs");
    assert!(!generated.exists());
    assert!(Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .arg("setup")
        .status()
        .unwrap()
        .success());
    let original = fs::read_to_string(&generated).unwrap();
    let schema = fs::read_to_string(root.join("api/schema.py")).unwrap();
    put(
        root,
        "api/schema.py",
        &schema.replace("title: str", "title: int"),
    );
    let broken = run(root, &["verify"], 1);
    assert_eq!(
        broken["scope"]["targets"],
        json!(["//api:schema", "//codegen:client", "//web:app"])
    );
    assert!(broken["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["code"] == "test_failed"
            && row["message"].as_str().unwrap().contains("Invalid title")));
    assert_eq!(fs::read_to_string(&generated).unwrap(), original);
    put(root, "api/schema.py", &schema);
    assert_eq!(run(root, &["verify", "--full"], 0)["complete"], true);
}

#[test]
fn passing_check_does_not_hide_a_separately_declared_typecheck() {
    let tmp = common::workspace(&[
        (
            "web/package.json",
            r#"{"name":"web","scripts":{"check":"exit 0","typecheck":"echo 'tsc --noEmit' >&2; echo 'src/client.ts(12,5): error TS2339: Property id does not exist.'; exit 3"}}"#,
        ),
        (
            "web/package-lock.json",
            r#"{"lockfileVersion":3,"packages":{"":{"name":"web"}}}"#,
        ),
        (
            "web/BUILD",
            r#"npm_workspace(name="web",scripts={"check":{"kind":"build"},"typecheck":{"kind":"build"}})"#,
        ),
    ]);
    let root = tmp.path();
    let failed = run(root, &["verify", "--full"], 1);
    let actions = failed["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 3, "shared installation and both checks");
    let row = actions
        .iter()
        .find(|a| a["action"] == "npm_workspace build //web:web typecheck")
        .unwrap();
    assert_eq!(row["code"], "action_failed");
    assert_eq!(row["diagnostics"][0]["code"], "TS2339", "{row}");
    assert_eq!(
        row["diagnostics"][0]["location"]["workspace_file"],
        "web/src/client.ts"
    );
    assert_eq!(row["diagnostics"][0]["location"]["line"], 12);
    assert!(row["message"].as_str().unwrap().contains("tsc --noEmit"));
    assert!(actions
        .iter()
        .any(|a| a["action"] == "npm_workspace build //web:web check" && a["code"] == "ok"));
}

#[test]
fn declared_coverage_and_explanations_distinguish_required_from_reachable() {
    let temp = common::workspace(&[
        (".gitignore", ".anneal/\nignored.py\n"),
        (
            "api/BUILD",
            r#"genrule(name="schema",srcs=["src.py"],outs=["schema"],cmd="cp src.py schema")"#,
        ),
        ("api/src.py", "a"),
        (
            "web/BUILD",
            r#"command_test(name="decoder",deps=["//api:schema"],cmd="test -s schema")"#,
        ),
        (
            "compat/BUILD",
            r#"command_test(name="suite",cmd="echo 'Ran 3 tests in 0s'; echo OK")"#,
        ),
        (
            "other/BUILD",
            r#"command_test(name="independent",cmd="exit 1")"#,
        ),
        (
            "anneal.toml",
            r#"[[verify.required]]
target="//compat:suite"
kind="test"
when=["//api:schema"]
min_cases=3
"#,
        ),
    ]);
    let root = temp.path();
    commit(root);
    assert_eq!(
        run(root, &["why-not", "//web:decoder"], 0)["reason"],
        "no_changes"
    );
    put(root, "api/src.py", "b");
    put(root, "ignored.py", "ignored");
    let coverage = run(root, &["coverage"], 0);
    assert_eq!(coverage["summary"]["sources"], 1);
    assert_eq!(coverage["files"][0]["tests"], json!(["//web:decoder"]));
    let consumer = run(root, &["why-not", "//web:decoder"], 0);
    assert_eq!(
        consumer["explanation"]["path"],
        json!(["//web:decoder", "//api:schema"])
    );
    let suite = run(root, &["why-not", "//compat:suite"], 0);
    assert_eq!(suite["reason"], "required");
    assert_eq!(suite["explanation"]["triggers"], json!(["//api:schema"]));
    assert_eq!(
        run(root, &["why-not", "//compat:suite", "--quick"], 0)["reason"],
        "deferred"
    );
    assert_eq!(
        run(root, &["why-not", "//other:independent"], 0)["reason"],
        "outside_affected_graph"
    );
    assert!(!root.join(".anneal").exists());
    let verified = run(root, &["verify", "--explain"], 0);
    assert_eq!(
        verified["scope"]["explanations"].as_array().unwrap().len(),
        3
    );
    assert!(verified["actions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["requested_by"].is_array()));
    assert_eq!(verified["complete"], true);
}

#[test]
fn missing_sources_block_strict_verification_even_on_cache_hits() {
    let temp = common::workspace(&[
        (
            "BUILD",
            r#"command_test(name="suite",srcs=["ok.py"],cmd="test -s ok.py",deterministic=True)"#,
        ),
        ("ok.py", "same"),
        ("anneal.toml", "[verify]\nstrict=true\n"),
    ]);
    let root = temp.path();
    commit(root);
    run(root, &["verify", "--full"], 0);
    // Equal file content must not disguise a missing declaration.
    put(root, "new.py", "same");
    let audit = run(root, &["audit", "--strict"], 1);
    assert_eq!(audit["coverage"]["uncovered"], 1);
    assert_eq!(
        run(root, &["coverage", "--gaps"], 0)["files"][0]["path"],
        "new.py"
    );
    let report = run(root, &["verify"], 1);
    assert_eq!(report["summary"]["local_hits"], 1);
    assert_eq!(report["blockers"][0]["code"], "uncovered_sources");
    assert_eq!(run(root, &["status"], 0)["run"]["ok"], false);
    assert_eq!(
        run(root, &["failures"], 0)["failures"][0]["code"],
        "uncovered_sources"
    );
    put(
        root,
        "BUILD",
        r#"command_test(name="suite",srcs=["ok.py","new.py"],cmd="test -s new.py")"#,
    );
    run(root, &["verify"], 0);
}

#[test]
fn lost_discovery_is_sticky_in_strict_mode_and_minimum_counts_survive_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let suite = |summary: &str| {
        put(
            root,
            "BUILD",
            &format!(r#"command_test(name="suite",cmd="echo '{summary}'")"#),
        )
    };
    suite("5 passed in 0.01s");
    run(root, &["verify", "--full", "--strict"], 0);
    suite("3 passed, 2 skipped in 0.01s");
    // Cross the 20-run journal limit without losing the last passing count.
    for _ in 0..21 {
        let report = run(root, &["verify", "--full", "--strict"], 1);
        assert_eq!(report["warnings"][0]["code"], "lost_test_cases");
        assert_eq!(report["warnings"][0]["previous"], 5);
        assert_eq!(report["warnings"][0]["current"], 3);
    }
    put(
        root,
        "anneal.toml",
        "[[verify.required]]\ntarget='//:suite'\nkind='test'\nmin_cases=4\n",
    );
    assert_eq!(
        run(root, &["verify", "--full"], 1)["actions"][0]["code"],
        "insufficient_test_cases"
    );
    suite("unparsed runner output");
    assert_eq!(
        run(root, &["retry"], 1)["actions"][0]["code"],
        "insufficient_test_cases"
    );
    suite("5 passed in 0.01s");
    run(root, &["verify", "--full", "--strict"], 0);
}

#[test]
fn ci_gaps_are_scoped_to_literal_commands_and_working_directories() {
    let tmp = common::workspace(&[
        (
            "api/BUILD",
            r#"command_test(name="suite",cmd="python3 -m pytest")"#,
        ),
        (
            ".github/workflows/checks.yml",
            r#"
jobs:
  tests:
    steps:
      - name: cargo clippy (comment only)
        working-directory: api
        run: python3 -m pytest
      - run: |
          # ctest
          uv run pytest -q
          npm run typecheck -- --token PRIVATE_VALUE
        working-directory: other
"#,
        ),
    ]);
    let root = tmp.path();
    let result = run(root, &["audit", "--strict"], 1);
    let gap = result["heuristics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["code"] == "ci_workflow_gap")
        .unwrap();
    assert_eq!(gap["evidence"].as_array().unwrap().len(), 2);
    assert!(gap.to_string().contains("other"));
    assert!(!result.to_string().contains("PRIVATE_VALUE"));
    assert!(!root.join(".anneal").exists());
}

#[test]
fn missing_input_hint_uses_only_relative_paths_from_failed_opens() {
    let tmp = common::workspace(&[
        ("app/config.txt", "expected"),
        (
            "app/BUILD",
            r#"command_test(name="test",cmd="cat config.txt")"#,
        ),
    ]);
    let root = tmp.path();
    let result = run(root, &["verify", "--full"], 1);
    let hint = &result["actions"][0]["diagnostics"][0];
    assert_eq!(hint["code"], "possible_undeclared_input", "{result}");
    assert_eq!(hint["workspace_file"], "app/config.txt");
    put(
        root,
        "app/BUILD",
        r#"command_test(name="test",srcs=["config.txt"],cmd="cat config.txt")"#,
    );
    run(root, &["verify", "--full"], 0);
    put(
        root,
        "app/BUILD",
        r#"command_test(name="test",cmd="echo 'cat: ../unsafe: No such file or directory'; exit 1")"#,
    );
    let result = run(root, &["verify", "--full"], 1);
    assert!(!result["actions"][0]["diagnostics"]
        .to_string()
        .contains("possible_undeclared_input"));
}

#[test]
fn strict_full_detects_removed_suite_without_flagging_focused_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let one = r#"command_test(name="a",cmd="echo '1 passed in 0.01s'")"#;
    let two = r#"command_test(name="b",cmd="echo '2 passed in 0.01s'")"#;
    put(root, "BUILD", &format!("{one}\n{two}\n"));
    run(root, &["verify", "--full", "--strict"], 0);
    run(root, &["verify", "//:a", "--strict"], 0);
    put(root, "BUILD", one);
    let report = run(root, &["verify", "--full", "--strict"], 1);
    assert_eq!(report["warnings"][0]["code"], "lost_test_cases");
    assert_eq!(report["warnings"][0]["previous"], 2);
    assert!(report["warnings"][0]["action"]
        .as_str()
        .unwrap()
        .contains("//:b"));
}

#[test]
fn strict_rejects_confirmed_empty_suites_on_first_run_even_alongside_passing_tests() {
    for summary in [
        "echo 'Ran 0 tests in 0s'; echo OK",
        "echo '2 skipped in 0.01s'",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        put(
            root,
            "BUILD",
            &format!(
                r#"
command_test(name="empty",cmd="{summary}")
command_test(name="ok",cmd="echo '2 passed, 1 skipped in 0.01s'")
command_test(name="opaque",cmd="echo success")
"#
            ),
        );
        let strict = run(root, &["verify", "--full", "--strict"], 1);
        assert_eq!(strict["complete"], false);
        assert_eq!(
            strict["blockers"],
            json!([{"code":"empty_test_suite","subject":"//:empty"}])
        );
        assert_eq!(strict["test_suites"]["//:ok"]["non_skipped_cases"], 2);
        assert_eq!(strict["test_suites"]["//:ok"]["skipped_cases"], 1);
        assert_eq!(strict["test_suites"]["//:opaque"]["unknown_counts"], 1);
        assert_eq!(run(root, &["verify", "--full"], 0)["ok"], true);
        put(root, "anneal.toml", "[verify]\nstrict=true\n");
        assert!(run_human(root, &["verify", "--full"], 1).contains("empty_test_suite"));
        run(root, &["verify", "//:ok"], 0);
    }
}

#[test]
fn scope_audit_widens_on_missing_evidence_and_changes_outside_the_diff() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    put(root, ".gitignore", ".anneal/\n");
    for name in ["a", "b"] {
        put(
            root,
            &format!("{name}/BUILD"),
            r#"command_test(name="ok",srcs=["flag"],cmd="test -s flag")"#,
        );
        put(root, &format!("{name}/flag"), "ok");
    }
    commit(root);
    let audit = ["verify", "--audit-scope", "--since", "HEAD"];
    let first = run(root, &audit, 0);
    assert_eq!(first["mode"], "full");
    assert_eq!(first["scope"]["audit"]["reason"], "no local baseline");
    run(root, &["baseline", "create"], 0);
    put(root, "a/flag", "still ok");
    let limited = run(root, &audit, 0);
    assert_eq!(limited["scope"]["targets"], json!(["//a:ok"]), "{limited}");
    assert!(limited["scope"]["audit"]["reason"].is_null());
    put(root, "b/flag", "");
    commit(root);
    let missed = run(root, &audit, 1);
    assert_eq!(missed["mode"], "full");
    assert_eq!(
        missed["scope"]["audit"]["changed_outside_scope"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        missed["scope"]["audit"]["reason"],
        "action changed outside selection (//a:ok)"
    );
}

#[test]
fn ignored_and_symlink_declared_sources_stay_selected_on_clean_git() {
    use std::os::unix::fs::symlink;
    let tmp = common::workspace(&[
        (".gitignore", "local.cfg\n.anneal/\n"),
        (
            "p/BUILD",
            r#"command_test(name="link",srcs=["linked"],cmd="test -s linked")
command_test(name="ignored",srcs=["local.cfg"],cmd="test -s local.cfg")
command_test(name="unrelated",cmd="exit 1")"#,
        ),
        ("q/flag", "ok"),
    ]);
    let root = tmp.path();
    symlink("../q/flag", root.join("p/linked")).unwrap();
    put(root, "p/local.cfg", "ok");
    commit(root);
    let plan = run(root, &["plan"], 0);
    assert_eq!(plan["changed_files"], json!([]));
    assert_eq!(plan["targets"], json!(["//p:ignored", "//p:link"]));
    put(root, "p/local.cfg", "");
    let failure = run(root, &["verify", "--since", "HEAD"], 1);
    assert_eq!(failure["scope"]["targets"], plan["targets"]);
}
