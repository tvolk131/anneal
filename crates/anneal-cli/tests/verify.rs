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
