//! Real CLI selections and retry history across workspace edits.
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

fn test(root: &Path, selection: &str, code: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS")
        .args(["test", selection, "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], code == 0, "{report}");
    report
}

#[test]
fn cargo_test_selector_follows_alias_chain_and_retries_the_selected_binary() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("BUILD"),
        r#"
cargo_workspace(name="rust")
alias(name="first", actual="//:rust")
alias(name="suite", actual="//:first")
"#,
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='app'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("tests")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "#[test] fn selected() { panic!() }",
    )
    .unwrap();
    fs::write(
        root.join("tests/unrelated.rs"),
        r#"compile_error!("wrong test");"#,
    )
    .unwrap();

    let report = test(root, "//:suite[test:unit:app]", 1);
    assert_eq!(report["actions"].as_array().unwrap().len(), 1);
    let selected = &report["actions"][0];
    assert_eq!(
        selected["action"],
        "cargo_workspace test //:rust[test:unit:app]"
    );
    assert_eq!(selected["code"], "test_failed");
    assert!(
        selected["failed_cases"].to_string().contains("selected"),
        "{selected}"
    );

    // The actual owner and its selector survive removal of the aliases.
    fs::write(root.join("BUILD"), "cargo_workspace(name='rust')").unwrap();
    fs::write(root.join("src/lib.rs"), "#[test] fn selected() {}").unwrap();
    let retry = test(root, "--failed", 0);
    assert_eq!(retry["actions"].as_array().unwrap().len(), 1);
    assert_eq!(retry["actions"][0]["action"], selected["action"]);
}

#[test]
fn retry_only_loads_remaining_failed_targets_and_their_dependencies() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for package in ["a", "b", "other"] {
        fs::create_dir(root.join(package)).unwrap();
    }
    let suite = |code| {
        fs::write(
            root.join("a/BUILD"),
            format!(r#"command_test(name="one", cmd="exit {code}")"#),
        )
        .unwrap()
    };
    suite(1);
    fs::write(
        root.join("b/BUILD"),
        r#"
command_test(name="two", cmd="exit 1")
command_test(name="passing", cmd="exit 0")
"#,
    )
    .unwrap();
    fs::write(
        root.join("other/BUILD"),
        r#"command_test(name="good", cmd="exit 0")"#,
    )
    .unwrap();
    assert_eq!(
        test(root, "//...", 1)["actions"].as_array().unwrap().len(),
        4
    );

    // Removed passing target in a failed package and unrelated broken package.
    suite(0);
    fs::write(
        root.join("b/BUILD"),
        r#"command_test(name="two", cmd="exit 1")"#,
    )
    .unwrap();
    fs::write(root.join("other/BUILD"), "syntax error!").unwrap();
    let retry = test(root, "--failed", 1);
    assert_eq!(retry["actions"].as_array().unwrap().len(), 2);
    fs::remove_file(root.join("a/BUILD")).unwrap();
    fs::write(
        root.join("b/BUILD"),
        r#"command_test(name="two", cmd="exit 0")"#,
    )
    .unwrap();
    let fixed = test(root, "--failed", 0);
    assert_eq!(fixed["actions"].as_array().unwrap().len(), 1);
    assert!(fixed["actions"][0]["action"]
        .as_str()
        .unwrap()
        .contains("//b:two"));
    assert_eq!(test(root, "--failed", 0)["actions"], serde_json::json!([]));
}

#[test]
fn blocked_test_rebuilds_its_dependency_on_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("dep")).unwrap();
    fs::write(
        root.join("BUILD"),
        r#"command_test(name="consumer", deps=["//dep:generate"], cmd="test -s $(SRCS)")"#,
    )
    .unwrap();
    let generator = |cmd| {
        fs::write(
            root.join("dep/BUILD"),
            format!(r#"genrule(name="generate", outs=["data"], cmd="{cmd}")"#),
        )
        .unwrap()
    };
    generator("exit 1");
    let failed = test(root, "//:consumer", 1);
    assert!(failed["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|action| action["code"] == "dependency_failed"));

    generator("echo ready > $(OUTS)");
    let retry = test(root, "--failed", 0);
    assert_eq!(retry["actions"].as_array().unwrap().len(), 2);
    assert!(retry["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|action| action["test_exit"] == 0));
}

#[test]
fn concurrent_isolated_cargo_tests_share_success_but_retry_and_failure_execute() {
    use std::process::Stdio;

    let tmp = tempfile::tempdir().unwrap();
    let roots = ["a", "b"].map(|name| tmp.path().join(name));
    for root in &roots {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("BUILD"), "cargo_workspace(name='app')").unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n[[package]]\nname='app'\nversion='0.1.0'\n",
        )
        .unwrap();
    }
    let launch = |root: &Path, selection: &str| {
        Command::new(env!("CARGO_BIN_EXE_anneal"))
            .current_dir(root)
            .env("ANNEAL_STORE_DIR", tmp.path().join("shared"))
            .env_remove("ANNEAL_REMOTE_CACHE")
            .env("ANNEAL_MACHINE_JOBS", "1")
            .args(["test", selection, "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let verdict = |child: std::process::Child, code: i32| {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            report["actions"][0]["code"],
            if code == 0 { "ok" } else { "test_failed" },
            "{report}"
        );
        report["summary"]["executed"].as_u64().unwrap()
    };
    let source = |passes: bool| {
        format!(
            r#"
        #[test] fn probe() {{
            std::thread::sleep(std::time::Duration::from_millis(250));
            assert!({passes});
        }}
    "#
        )
    };
    let race = |passes: bool| {
        for root in &roots {
            fs::write(root.join("src/lib.rs"), source(passes)).unwrap();
        }
        let children = roots
            .each_ref()
            .map(|root| launch(root, "//:app[test:unit:app]"));
        children
            .into_iter()
            .map(|child| verdict(child, i32::from(!passes)))
            .sum::<u64>()
    };
    assert_eq!(race(true), 1);
    assert_eq!(race(false), 2);
    // Restore the cached passing source. A retry must run it again.
    fs::write(roots[0].join("src/lib.rs"), source(true)).unwrap();
    assert_eq!(verdict(launch(&roots[0], "--failed"), 0), 1);
}
