//! Real sandbox failures are classified with evidence and a suggestion anchored
//! to the target and path, and ordinary tool errors are left alone. Expected
//! confidence differs by platform where bubblewrap and Seatbelt report the
//! same mistake with different errno values.
mod common;
use common::write_file as put;

use serde_json::Value;
use std::path::Path;

fn anneal(root: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = common::workspace_command(root, "local")
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    (out.status.code(), stdout)
}

/// `verify --full --json` diagnostics of the only action.
fn diagnostics(build: &str, files: &[(&str, &str)]) -> Vec<Value> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "app/BUILD", build);
    for (path, text) in files {
        put(root, path, text);
    }
    let (code, stdout) = anneal(root, &["verify", "--full", "--json"]);
    assert_eq!(code, Some(1), "{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    report["actions"][0]["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn sandbox(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|d| {
            d["code"] == "possible_undeclared_input"
                || d["code"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("sandbox_"))
        })
        .collect()
}

fn only<'a>(rows: &'a [Value], code: &str) -> &'a Value {
    let found = sandbox(rows);
    assert_eq!(found.len(), 1, "{rows:#?}");
    assert_eq!(found[0]["code"], code, "{rows:#?}");
    found[0]
}

#[test]
fn undeclared_input_present_in_the_checkout_is_likely_and_anchored() {
    let rows = diagnostics(
        r#"command_test(name="check", cmd="cat fixtures/case.txt")"#,
        &[("app/fixtures/case.txt", "x")],
    );
    let row = only(&rows, "possible_undeclared_input");
    assert_eq!(row["kind"], "inaccessible_input");
    assert_eq!(row["workspace_file"], "app/fixtures/case.txt");
    assert_eq!(row["file"], "fixtures/case.txt");
    assert_eq!(row["confidence"], "likely", "{row}");
    let message = row["message"].as_str().unwrap();
    assert!(message.contains("//app:check"), "{message}");
    assert!(message.contains("srcs"), "{message}");
    assert!(message.contains("exists in the checkout"), "{message}");
    assert!(!message.contains("typo"), "{message}");
    assert!(row["evidence"][0]
        .as_str()
        .unwrap()
        .contains("fixtures/case.txt: No such file or directory"));
    // Declared, the same command passes: nothing was granted behind the scenes.
    let tmp = tempfile::tempdir().unwrap();
    put(
        tmp.path(),
        "app/BUILD",
        r#"command_test(name="check", srcs=["fixtures/case.txt"], cmd="cat fixtures/case.txt")"#,
    );
    put(tmp.path(), "app/fixtures/case.txt", "x");
    assert_eq!(
        anneal(tmp.path(), &["verify", "--full", "--json"]).0,
        Some(0)
    );
}

#[test]
fn a_typo_stays_possible() {
    let rows = diagnostics(
        r#"command_test(name="check", cmd="cat fixturs/case.txt")"#,
        &[],
    );
    let row = only(&rows, "possible_undeclared_input");
    assert_eq!(row["confidence"], "possible");
    assert!(row["message"].as_str().unwrap().contains("typo"));
}

#[test]
fn host_paths_outside_the_sandbox_are_named() {
    // Linux mounts no host /etc; Seatbelt denies the read.
    let rows = diagnostics(r#"command_test(name="check", cmd="cat /etc/hosts")"#, &[]);
    let row = only(&rows, "sandbox_inaccessible_input");
    assert_eq!(row["subject"], "/etc/hosts");
    assert_eq!(row["confidence"], "likely", "{row}");
    assert!(row["message"].as_str().unwrap().contains("host path"));
    assert!(row.get("workspace_file").is_none());
}

#[test]
fn missing_executable_names_the_tool_and_declared_toolchains() {
    let rows = diagnostics(
        r#"command_test(name="check", cmd="anneal_no_such_tool_xyz --version")"#,
        &[],
    );
    let row = only(&rows, "sandbox_missing_executable");
    assert_eq!(row["subject"], "anneal_no_such_tool_xyz");
    assert_eq!(row["confidence"], "likely");
    let message = row["message"].as_str().unwrap();
    assert!(message.contains("toolchain"), "{message}");
    assert!(message.contains("//app:check"), "{message}");
}

#[test]
fn writing_a_declared_input_is_a_read_only_write() {
    let rows = diagnostics(
        r#"command_test(name="check", srcs=["config.json"], cmd="echo changed > config.json")"#,
        &[("app/config.json", "{}")],
    );
    let row = only(&rows, "sandbox_read_only_write");
    assert_eq!(row["declared_input"], true);
    assert_eq!(row["workspace_file"], "app/config.json");
    assert_eq!(row["confidence"], "likely");
    assert!(row["message"].as_str().unwrap().contains("$TMPDIR"));
    // The input in the checkout is untouched.
}

#[test]
fn ordinary_tool_errors_get_no_sandbox_hint() {
    let rows = diagnostics(
        r#"command_test(name="check", cmd="echo 'src/a.ts(1,1): error TS2307: Cannot find module x'; echo 'value not found'; echo \"E   AssertionError: 'Permission denied' != 'ok'\"; exit 1")"#,
        &[],
    );
    assert!(sandbox(&rows).is_empty(), "{rows:#?}");
}

#[test]
fn denied_network_is_reported_without_enabling_it() {
    let rows = diagnostics(
        r#"command_test(name="check", srcs=["net.py"], toolchains=["python"], cmd="python3 -I net.py")"#,
        &[(
            "app/net.py",
            "import socket\nsocket.getaddrinfo('example.com', 443)\n",
        )],
    );
    let row = only(&rows, "sandbox_network_denied");
    assert_eq!(row["confidence"], "likely");
    let message = row["message"].as_str().unwrap();
    assert!(message.contains("pinned fetch"), "{message}");
    assert!(message.contains("does not enable network"), "{message}");
}

#[test]
fn build_failures_carry_the_human_hint_with_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(
        root,
        "pkg/BUILD",
        r#"genrule(name = "gen", outs = ["out.txt"], cmd = "cat data/seed.txt > $(OUTS)")"#,
    );
    let (code, stdout) = anneal(root, &["build", "//pkg:gen"]);
    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        stdout.contains("hint: sealed action failed under"),
        "{stdout}"
    );
    assert!(
        stdout.contains("possible inaccessible input `data/seed.txt`"),
        "{stdout}"
    );
    assert!(stdout.contains("pkg/data/seed.txt"), "{stdout}");
    assert!(stdout.contains("evidence: cat: data/seed.txt"), "{stdout}");
    assert!(stdout.contains("never widens"), "{stdout}");

    put(
        root,
        "pkg/BUILD",
        r#"genrule(name = "gen", outs = ["out.txt"], cmd = "echo 'error: value not found' >&2; exit 3")"#,
    );
    let (code, stdout) = anneal(root, &["build", "//pkg:gen"]);
    assert_eq!(code, Some(1), "{stdout}");
    assert!(!stdout.contains("hint: sealed action"), "{stdout}");
}

#[test]
fn sense_confirms_an_undeclared_read_with_observation() {
    let tmp = common::workspace(&[
        (
            "BUILD",
            r#"command_test(name="check", srcs=["test.py"], toolchains=["python"], cmd="python3 -I test.py")"#,
        ),
        ("test.py", "open('golden.txt').read()\n"),
        ("golden.txt", "expected"),
    ]);
    let root = tmp.path();
    let (code, stdout) = anneal(root, &["sense", "//:check", "--json"]);
    assert_eq!(code, Some(1), "{stdout}");
    let data: Value = serde_json::from_str(&stdout).unwrap();
    let rows = data["failure_findings"].as_array().unwrap();
    let row = only(rows, "possible_undeclared_input");
    assert_eq!(row["confidence"], "likely", "{row}");
    assert!(row["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e.as_str().unwrap().starts_with("observed:")));
    assert_eq!(data["undeclared_reads"][0], "golden.txt");
}
