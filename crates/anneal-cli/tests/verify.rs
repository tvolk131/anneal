//! Regression scenarios derived from the onboarding, pricing and contract trials.
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

fn run(root: &Path, args: &[&str], exit: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env("XDG_CONFIG_HOME", root.join(".anneal/user"))
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(exit), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn put(root: &Path, path: &str, text: &str) {
    let p = root.join(path);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn commit(root: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec!["commit", "-qm", "seed"],
    ] {
        assert!(Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false"
            ])
            .args(args)
            .status()
            .unwrap()
            .success());
    }
}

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

#[test]
fn quick_feedback_includes_downstream_invoice_test_and_marks_deferred_work() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "BUILD", "cargo_workspace(name='suite')");
    put(
        root,
        "Cargo.toml",
        "[workspace]\nmembers=['prices','report','clock']\nresolver='2'\n",
    );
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
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    put(
        root,
        "BUILD",
        r#"command_test(name="t",srcs=["input.sh"],cmd="sh input.sh")"#,
    );
    put(root, "input.sh", "exit 1");
    put(root, ".gitignore", "ignored\n");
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
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env("XDG_CONFIG_HOME", root.join(".anneal/user"))
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(exit), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn partial_adoption_fastapi_python_npm_surfaces_native_commands_by_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(
        root,
        "backend/pyproject.toml",
        "[project]\nname = \"app\"\n[dependency-groups]\ndev = [\"pytest>=8.0\"]\n",
    );
    put(
        root,
        "backend/uv.lock",
        "[[package]]\nname = \"fastapi\"\nsource = { registry = \"https://pypi.org/simple\" }\n",
    );
    put(root, "backend/app/models.py", "class Item: pass\n");
    put(
        root,
        "backend/app/tests/test_models.py",
        "def test_item(): pass\n",
    );
    put(
        root,
        "backend/BUILD",
        r#"command_test(name="schema_check", srcs=["app/models.py"], cmd="true")"#,
    );
    put(
        root,
        "frontend/package.json",
        r#"{"name":"frontend","scripts":{"dev":"vite","build":"tsc -b && vite build","prebuild":"touch RAN"}}"#,
    );
    put(root, "frontend/package-lock.json", "{}");
    put(root, "frontend/src/App.tsx", "export const App = 1;\n");
    put(
        root,
        "frontend/BUILD",
        r#"command_test(name="client_check", srcs=["src/App.tsx"], cmd="true")"#,
    );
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
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(
        root,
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
    );
    put(root, "yarn.lock", "");
    put(
        root,
        "packages/base/package.json",
        r#"{"name":"@jupyter-widgets/base","scripts":{"build":"tsc -b","test":"karma start"}}"#,
    );
    put(
        root,
        "packages/controls/package.json",
        r#"{"name":"@jupyter-widgets/controls","scripts":{"build":"tsc -b"}}"#,
    );
    put(
        root,
        "python/ipywidgets/pyproject.toml",
        "[project]\nname = \"ipywidgets\"\n[project.optional-dependencies]\ntest = [\"pytest>=7\"]\n",
    );
    put(
        root,
        "python/ipywidgets/ipywidgets/widgets/tests/test_widget.py",
        "def test_w(): pass\n",
    );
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
fn managed_repos_without_gaps_stay_quiet_in_verify() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "BUILD", "cargo_workspace(name='app')\n");
    put(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    put(
        root,
        "Cargo.lock",
        "version = 4\n[[package]]\nname = 'app'\nversion = '0.1.0'\n",
    );
    put(root, "src/lib.rs", "#[test] fn ok() {}\n");
    commit(root);

    let report = run(root, &["verify", "--full"], 0);
    assert!(report.get("native").is_none(), "{report}");
    let human = run_human(root, &["verify", "--full"], 0);
    assert!(!human.contains("Native project commands"), "{human}");
}

#[test]
fn declared_host_checks_are_opt_in_uncached_and_recorded_without_output() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, ".gitignore", ".anneal/\nbackend/runs\n");
    put(
        root,
        "BUILD",
        "command_test(name='syntax', cmd='true', deterministic=True)",
    );
    put(root, "backend/version", "2.1");
    put(
        root,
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
    );
    commit(root);
    let plan = run(root, &["plan"], 0);
    assert_eq!(plan["native_checks"], json!(["protocol", "client"]));
    assert!(!root.join(".anneal").exists());
    let managed = run(root, &["verify", "--full"], 0);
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
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "BUILD", "command_test(name='syntax', cmd='exit 3')");
    put(
        root,
        "anneal.toml",
        "[[verify.native]]\nname='blocked'\ncwd='.'\nargv=['touch','ran']",
    );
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
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "BUILD", "command_test(name='syntax', cmd='true')");
    put(root, "anneal.toml", "");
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
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "BUILD", "command_test(name='syntax', cmd='true')");
    put(
        root,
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
    );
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
filegroup(name='routed', srcs=['data'])
command_test(name='check', srcs=['input'], deps={'//pkg:routed':'renamed'}, cmd='test -f renamed')
"#;
    put(root, "pkg/BUILD", build);
    for name in ["input", "data", "unused"] {
        put(root, &format!("pkg/{name}"), "identical contents");
    }
    let full = run(root, &["verify", "--full"], 0);
    assert_eq!(full["complete"], true, "{full}");
    assert_eq!(
        full["scope"]["input_groups"],
        json!(["//pkg:direct", "//pkg:routed"])
    );
    put(
        root,
        "pkg/BUILD",
        &format!("{build}\nfilegroup(name='partial',srcs=['input','unused'])"),
    );
    let partial = run(root, &["verify", "--full"], 0);
    assert_eq!(partial["complete"], false);
    assert_eq!(partial["scope"]["unsupported"], json!(["//pkg:partial"]));
}
