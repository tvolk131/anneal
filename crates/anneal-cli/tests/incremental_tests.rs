//! CLI integration tests for `cargo_workspace(name = "ws", incremental_tests = True)`.
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

const SEL: &str = "//:ws[test:unit:pkg]";
const BUILD: &str = "cargo_workspace(name = \"ws\", incremental_tests = True)\n";
const WS_TOML: &str = "[workspace]\nmembers = [\"pkg\"]\nresolver = \"2\"\n";
const LOCK: &str = "version = 4\n[[package]]\nname = \"pkg\"\nversion = \"0.1.0\"\n";
const PKG_TOML: &str = "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
const BUILD_RS: &str = r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs\ncargo:rerun-if-changed=data.txt");
    let p = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    assert!(!p.join("pkg-marker").exists() && !p.parent().unwrap().join("target/test-marker").exists());
}"#;

fn anneal(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anneal"));
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| {
            k.starts_with("ANNEAL_")
                && k != "ANNEAL_TOOLCHAIN_MANIFEST"
                && k != "ANNEAL_RUSTC_WRAPPER"
        }) {
            command.env_remove(key);
        }
    }
    command
        .current_dir(root)
        .env_remove("CI")
        .env("ANNEAL_STORE_DIR", "local")
        .env("XDG_CONFIG_HOME", root.join(".anneal/personal"));
    command
}

fn run(root: &Path, args: &[&str], code: i32) -> Value {
    let out = anneal(root)
        .args(args)
        .args(["--exec-mode", "incremental", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let report: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_eq!(report["version"], 1, "{report}");
    assert_eq!(report["ok"], code == 0, "{report}");
    report
}

fn test_row(report: &Value) -> &Value {
    let mut rows = report["actions"].as_array().unwrap().iter();
    let row = rows.find(|a| !a["test_exit"].is_null());
    assert!(!rows.any(|a| !a["test_exit"].is_null()), "{report}");
    row.unwrap_or_else(|| panic!("{report}"))
}

fn pass(root: &Path, case: &str) {
    let report = run(root, &["test", SEL, "--case", case], 0);
    assert_eq!(test_row(&report)["test_exit"], 0, "{report}");
}

fn lib_src(answer: i32, expected: &str) -> String {
    format!(
        r#"pub const DATA: &str = include_str!("../data.txt");
pub fn answer() -> i32 {{ {answer} }}
#[cfg(test)] fn setup() -> (std::path::PathBuf, std::path::PathBuf) {{
    use std::{{fs, path::PathBuf}};
    let c = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let r = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    assert_eq!(c.file_name().unwrap(), "pkg"); assert_eq!(r.file_name().unwrap(), "pkg");
    for d in [&c, &r, &PathBuf::from(".")] {{
        assert_eq!(fs::read_to_string(d.join("fixture.txt")).unwrap(), "fixture");
    }}
    let target = r.parent().unwrap().join("target");
    assert!(!r.join("pkg-marker").exists() && !target.join("test-marker").exists());
    (r, target)
}}
#[test] fn dirty() {{
    let (pkg, target) = setup();
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("test-marker"), "dirty").unwrap();
    std::fs::write(pkg.join("pkg-marker"), "dirty").unwrap();
    assert_eq!(answer(), 42, "answer={{}}", answer());
    assert_eq!(DATA, "{expected}", "include_str={{}}", DATA);
}}
#[test] fn clean() {{ setup(); assert_eq!(DATA, "{expected}", "include_str={{}}", DATA); }}"#
    )
}

fn workspace() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("pkg/src")).unwrap();
    for (p, s) in [
        ("BUILD", BUILD),
        ("Cargo.toml", WS_TOML),
        ("Cargo.lock", LOCK),
        ("pkg/Cargo.toml", PKG_TOML),
        ("pkg/fixture.txt", "fixture"),
        ("pkg/data.txt", "good"),
        ("pkg/build.rs", BUILD_RS),
    ] {
        fs::write(root.join(p), s).unwrap();
    }
    fs::write(root.join("pkg/src/lib.rs"), lib_src(42, "good")).unwrap();
    tmp
}

fn fail_and_retry(root: &Path, rel: &str, broken: &str, fixed: &str, needle: &str) {
    fs::write(root.join(rel), broken).unwrap();
    let failed = run(root, &["test", SEL, "--case", "dirty"], 1);
    let row = test_row(&failed);
    assert_eq!(row["code"], "test_failed", "{row}");
    assert_eq!(row["failed_cases"][0]["name"], "dirty", "{row}");
    assert!(row["message"].as_str().unwrap().contains(needle), "{row}");
    fs::write(root.join(rel), fixed).unwrap();
    let retry = run(root, &["test", "--failed"], 0);
    let r = test_row(&retry);
    assert_eq!((&r["test_exit"], &r["cache"]), (&json!(0), &json!("none")));
    assert_eq!(run(root, &["test", "--failed"], 0)["actions"], json!([]));
}

#[test]
fn case_switch_markers_manifest_paths_and_build_check_isolation() {
    let tmp = workspace();
    let root = tmp.path();
    run(root, &["build", "//:ws"], 0);
    run(root, &["check", "//:ws"], 0);
    for case in ["dirty", "clean", "dirty"] {
        pass(root, case);
    }
    assert!(!root.join("target/test-marker").exists() && !root.join("pkg/pkg-marker").exists());
    for (op, data) in [("build", "v2"), ("check", "v3")] {
        fs::write(root.join("pkg/data.txt"), data).unwrap();
        fs::write(root.join("pkg/src/lib.rs"), lib_src(42, data)).unwrap();
        assert_eq!(run(root, &[op, "//:ws"], 0)["actions"][0]["cache"], "none");
        pass(root, "dirty");
    }
    assert!(!root.join("target/test-marker").exists() && !root.join("pkg/pkg-marker").exists());
}

#[test]
fn source_and_include_str_edits_fail_and_recover_via_failed_retry() {
    let tmp = workspace();
    let root = tmp.path();
    pass(root, "dirty");
    let ok = lib_src(42, "good");
    fail_and_retry(root, "pkg/src/lib.rs", &lib_src(0, "good"), &ok, "answer=0");
    fail_and_retry(root, "pkg/data.txt", "bad", "good", "include_str=bad");
}

#[test]
fn integration_binary_tracks_rust_edits_and_keeps_release_and_hermetic_cold() {
    let tmp = workspace();
    let root = tmp.path();
    fs::create_dir(root.join("pkg/tests")).unwrap();
    fs::write(
        root.join("pkg/src/main.rs"),
        "fn main() { println!(\"{}\", pkg::answer()); }",
    )
    .unwrap();
    fs::write(
        root.join("pkg/tests/cli.rs"),
        r#"
#[test]
fn cli() {
    let exe = env!("CARGO_BIN_EXE_pkg");
    let output = std::process::Command::new(exe).output().unwrap();
    assert_eq!(output.stdout, format!("{}\n", pkg::answer()).as_bytes());
}
"#,
    )
    .unwrap();
    let check = |mode: &str, opt: &str, expected: Option<&str>| {
        let out = anneal(root)
            .args([
                "--exec-mode",
                mode,
                "--opt-level",
                opt,
                "test",
                "//:ws[test:integration:pkg:cli]",
                "--case",
                "cli",
                "-v",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let actual = stdout
            .lines()
            .find_map(|l| l.trim().strip_prefix("Cargo test state: "));
        assert_eq!(actual, expected, "{stdout}");
        assert_eq!(
            stdout.contains("Cargo test launch: direct"),
            expected.is_some(),
            "{stdout}"
        );
        assert_eq!(
            stdout.contains("Cargo compile "),
            expected.is_some(),
            "{stdout}"
        );
        if expected.is_some() {
            assert!(
                stdout.contains("  checkpoint ") && stdout.contains("  Cargo test "),
                "{stdout}"
            );
        }
    };
    check("incremental", "debug", Some("cold"));
    fs::write(root.join("pkg/src/lib.rs"), lib_src(43, "good")).unwrap();
    check("incremental", "debug", Some("incremental"));
    check("incremental", "release", None);
    check("hermetic", "debug", None);
}

#[test]
fn local_preferences_override_legacy_attributes_and_partition_verdicts() {
    let tmp = workspace();
    let root = tmp.path();
    let lib = root.join("pkg/src/lib.rs");
    fs::write(
        lib,
        r#"#[test] fn mode() { assert_eq!(env!("CARGO_INCREMENTAL"), "1"); }"#,
    )
    .unwrap();
    let test = ["test", SEL, "--case", "mode"];
    pass(root, "mode");
    let local = root.join(".anneal/config.toml");
    fs::write(&local, "[cargo]\nincremental_tests=false\n").unwrap();
    assert_eq!(test_row(&run(root, &test, 1))["cache"], "none");
    fs::write(&local, "[cargo]\nincremental_tests=true\n").unwrap();
    assert_eq!(test_row(&run(root, &test, 0))["cache"], "local");
    fs::write(root.join("BUILD"), "cargo_workspace(name='ws')\n").unwrap();
    pass(root, "mode");
    fs::write(
        root.join("anneal.toml"),
        "[policy]\nallow_incremental_tests=false\n",
    )
    .unwrap();
    run(
        root,
        &["test", SEL, "--case", "mode", "--incremental-tests", "true"],
        1,
    );
}

#[test]
fn checkpoint_budget_drops_only_test_compiler_state() {
    let tmp = workspace();
    let root = tmp.path();
    run(root, &["build", "//:ws"], 0);
    pass(root, "clean");
    let warm = root.join(".anneal/local/warm");
    let slots = || {
        fs::read_dir(&warm)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect::<Vec<_>>()
    };
    let test = slots()
        .into_iter()
        .find(|p| p.join("incremental").is_dir())
        .unwrap();
    let build = slots()
        .into_iter()
        .find(|p| p != &test && p.join("target").is_dir())
        .unwrap();
    // Make the checkpoint old enough even on hosts with a recency grace period.
    let record = root
        .join(".anneal/local/warm-meta")
        .join(test.file_name().unwrap())
        .join("inputs");
    fs::File::open(record)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(172800))
        .unwrap();
    let again = run(
        root,
        &[
            "test",
            SEL,
            "--case",
            "clean",
            "--auto-gc-test-max-bytes",
            "1",
        ],
        0,
    );
    assert_eq!(test_row(&again)["cache"], "local");
    assert!(!test.exists());
    assert!(build.join("target").is_dir());
    pass(root, "dirty");
    assert!(test.join("incremental").is_dir());
}

#[test]
fn verifying_declared_vendor_inputs_executes_even_after_a_cached_pass() {
    let tmp = workspace();
    let root = tmp.path();
    fs::write(
        root.join("BUILD"),
        r#"cargo_workspace(name="ws", incremental_tests=True, vendor_proc_macro_inputs=[])"#,
    )
    .unwrap();
    let args = ["test", SEL, "--case", "clean"];
    pass(root, "clean");
    assert_eq!(test_row(&run(root, &args, 0))["cache"], "local");
    let verified = run(
        root,
        &["test", SEL, "--case", "clean", "--verify-macro-inputs"],
        0,
    );
    assert_eq!(test_row(&verified)["cache"], "none");
    assert_eq!(verified["rustc"]["hits"], 0);
}
