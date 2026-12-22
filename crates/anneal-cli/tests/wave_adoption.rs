//! End-to-end tests for wave adoption discovery and first-verification guidance:
//! - Single-package Cargo `[package].exclude` + `.gitignore` `Cargo.lock` guidance + end-to-end verify
//! - Conventional JS/TS script discovery (`type-check`, `check-types`, `test:run`, `test:ci`) + wrapper watch guard
//! - Workspace-wide `anneal doctor` pnpm mismatch detection, missing lockfile warnings, and unconfigured next_steps
//! - Conventional Python metadata (`[project].license`, `tox.ini` `[pytest]`) + sdist-only explanation
//! - Strict safety invariants: never auto-authorizes host toolchains, never invents coverage, never weakens safe writes

mod common;
use common::assert_ok;

use common::write_file;
use std::fs;
use std::path::Path;
use std::process::Command;

fn anneal_cmd(root: &Path, args: &[&str]) -> Command {
    let mut cmd = common::anneal_local(root, args);
    common::prefer_host_toolchains(&mut cmd);
    cmd
}

fn run_ok(root: &Path, args: &[&str]) -> String {
    let out = anneal_cmd(root, args).output().expect("run anneal");
    assert_ok(&out, &format!("anneal {}", args.join(" ")))
}

#[test]
fn single_package_cargo_excludes_independent_subcrates_and_guides_ignored_lockfile() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Mimic a conventional Rust library crate like BurntSushi/aho-corasick:
    // - `.gitignore` ignores `build` and `/Cargo.lock`
    // - `[package].exclude` lists independent subcrates (`/sub-cli`, `/benchmarks`),
    //   a standard `tests` directory (MUST NOT be excluded!), and a local path dep (`/local-dep`, MUST NOT be excluded!)
    write_file(root, ".gitignore", "target/\nbuild\n/Cargo.lock\n");
    write_file(
        root,
        "Cargo.toml",
        r#"[package]
name = "fast-search"
version = "0.1.0"
edition = "2021"
exclude = ["/sub-cli", "/benchmarks", "/tests", "/local-dep", "/nonexistent"]

[dependencies]
local-dep = { path = "local-dep" }
"#,
    );
    write_file(
        root,
        "src/lib.rs",
        "pub fn hit(x: u32) -> u32 { local_dep::inc(x) }\n",
    );
    write_file(
        root,
        "tests/basic.rs",
        "#[test]\nfn works() { assert_eq!(fast_search::hit(41), 42); }\n",
    );
    write_file(
        root,
        "local-dep/Cargo.toml",
        "[package]\nname = \"local-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        root,
        "local-dep/src/lib.rs",
        "pub fn inc(x: u32) -> u32 { x + 1 }\n",
    );

    // Independent subcrates that should be excluded from the outer cargo_workspace.
    write_file(
        root,
        "sub-cli/Cargo.toml",
        "[package]\nname = \"sub-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nfast-search = { path = \"..\" }\n",
    );
    write_file(root, "sub-cli/src/main.rs", "fn main() {}\n");
    write_file(
        root,
        "benchmarks/shared/Cargo.toml",
        "[package]\nname = \"bench-shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(root, "benchmarks/shared/src/lib.rs", "");

    // Unconfigured `anneal doctor --json` exits 1, writes nothing, and suggests the detected starter target.
    let pre_doc = anneal_cmd(root, &["doctor", "--json"])
        .output()
        .expect("run doctor");
    assert_eq!(pre_doc.status.code(), Some(1));
    let pre_val: serde_json::Value = serde_json::from_slice(&pre_doc.stdout).unwrap();
    assert_eq!(pre_val["ok"], false);
    assert_eq!(pre_val["targets"], 0);
    assert!(
        pre_val["next_steps"].to_string().contains("//:fast-search"),
        "expected detected starter target in unconfigured doctor next_steps: {pre_val}"
    );
    assert!(!root.join("BUILD.anneal").exists());
    assert!(!root.join("anneal.toml").exists());

    // `anneal init` creates BUILD.anneal (due to `.gitignore` `build`) with safe excludes
    // and prints ordered next steps mentioning `Cargo.lock` + `.gitignore`.
    let init_out = run_ok(root, &["init"]);
    assert!(init_out.contains("created  BUILD.anneal"), "{init_out}");
    assert!(
        init_out.contains("`.gitignore` currently ignores `Cargo.lock`"),
        "{init_out}"
    );
    assert!(init_out.contains("next steps:"), "{init_out}");
    let lock_pos = init_out.find("cargo generate-lockfile").unwrap();
    let doc_pos = init_out.find("anneal doctor //:fast-search").unwrap();
    let ver_pos = init_out.find("anneal verify //:fast-search").unwrap();
    assert!(lock_pos < doc_pos && doc_pos < ver_pos, "{init_out}");

    let build = fs::read_to_string(root.join("BUILD.anneal")).unwrap();
    assert!(build.contains("\"sub-cli\""), "{build}");
    assert!(build.contains("\"benchmarks\""), "{build}");
    assert!(
        !build.contains("\"tests\""),
        "must never auto-exclude standard tests/ directory:\n{build}"
    );
    assert!(
        !build.contains("\"local-dep\""),
        "must never auto-exclude local path dependency:\n{build}"
    );
    assert!(!build.contains("\"nonexistent\""), "{build}");

    // Workspace-wide `anneal doctor --json` stays exit 0 on loadable graph,
    // surfaces missing Cargo.lock + .gitignore warning, and gives concrete next_steps.
    let doc_json = run_ok(root, &["doctor", "--json"]);
    let doc_val: serde_json::Value = serde_json::from_str(&doc_json).unwrap();
    assert_eq!(doc_val["ok"], true);
    assert_eq!(doc_val["targets"], 1);
    let warnings = doc_val["warnings"].to_string();
    assert!(
        warnings.contains("missing Cargo.lock") && warnings.contains(".gitignore"),
        "{doc_val}"
    );

    // Provide a valid Cargo.lock and verify end-to-end (`doctor` -> `verify`).
    write_file(
        root,
        "Cargo.lock",
        r#"version = 3

[[package]]
name = "fast-search"
version = "0.1.0"
dependencies = [
 "local-dep",
]

[[package]]
name = "local-dep"
version = "0.1.0"
"#,
    );
    let targeted_doc = run_ok(root, &["doctor", "//:fast-search"]);
    assert!(
        targeted_doc.contains("next: Run managed verification: `anneal verify //:fast-search`"),
        "{targeted_doc}"
    );
    let verify_out = run_ok(root, &["verify", "//:fast-search", "--json"]);
    let verify_val: serde_json::Value = serde_json::from_str(&verify_out).unwrap();
    assert_eq!(verify_val["ok"], true, "{verify_val}");
}

#[test]
fn conventional_js_scripts_watch_wrapper_guard_and_doctor_pnpm_mismatch() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Conventional Vite/Vue-style repo:
    // - `"type-check"` (a stamp-only check)
    // - `"test"` invokes bare vitest via `pnpm exec vitest` (watch mode -> MUST be skipped!)
    // - `"test:run"` is a safe one-shot test command
    // - `packageManager` pins an exact older pnpm version
    write_file(
        root,
        "package.json",
        r#"{
  "name": "modern-web",
  "packageManager": "pnpm@9.12.3",
  "scripts": {
    "type-check": "node -e \"console.log('types ok')\"",
    "test": "pnpm exec vitest",
    "test:run": "node -e \"console.log('tests ok')\""
  }
}"#,
    );
    write_file(
        root,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );

    let init_out = run_ok(root, &["init"]);
    assert!(
        init_out.contains("skipped `test` script (bare `vitest` defaults to watch mode"),
        "{init_out}"
    );
    let build = fs::read_to_string(root.join("BUILD")).unwrap();
    assert!(
        build.contains("\"test:run\": {\"kind\": \"test\"}"),
        "{build}"
    );
    assert!(
        build.contains("\"type-check\": {\"kind\": \"build\"}"),
        "{build}"
    );
    assert!(!build.contains("\"test\":"), "{build}");

    // When ANNEAL_TOOLCHAIN_MANIFEST provides a different pnpm version (e.g. Nix pnpm@11.1.2),
    // workspace-wide `anneal doctor` (without target arg!) detects and warns BEFORE building.
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_some() {
        let doc_json = run_ok(root, &["doctor", "--json"]);
        let doc_val: serde_json::Value = serde_json::from_str(&doc_json).unwrap();
        assert!(
            doc_val["warnings"].to_string().contains("pnpm@9.12.3"),
            "expected workspace-wide doctor to warn on pnpm version mismatch: {doc_val}"
        );
    }

    // Clear mismatched packageManager pin and run full managed verification.
    write_file(
        root,
        "package.json",
        r#"{
  "name": "modern-web",
  "scripts": {
    "type-check": "node -e \"console.log('types ok')\"",
    "test": "pnpm exec vitest",
    "test:run": "node -e \"console.log('tests ok')\""
  }
}"#,
    );
    run_ok(root, &["doctor", "//:modern-web"]);
    run_ok(root, &["build", "//:modern-web[check]"]);
    let verify_out = run_ok(root, &["verify", "//:modern-web", "--json"]);
    let verify_val: serde_json::Value = serde_json::from_str(&verify_out).unwrap();
    assert_eq!(verify_val["ok"], true, "{verify_val}");
}

#[test]
fn conventional_python_license_tox_srcs_sdist_note_and_host_toolchain_safety() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // 1. Offline uv Python project with `[project].license = { file = "LICENSE.txt" }` and `tox.ini` `[pytest]`.
    write_file(root, "py/LICENSE.txt", "MIT License\n");
    write_file(root, "py/README.md", "# Py Demo\n");
    write_file(root, "py/tox.ini", "[pytest]\naddopts = -q\n");
    write_file(
        root,
        "py/pyproject.toml",
        r#"[project]
name = "py-demo"
version = "0.1.0"
requires-python = ">=3.10"
readme = "README.md"
license = { file = "LICENSE.txt" }
"#,
    );
    write_file(
        root,
        "py/uv.lock",
        r#"version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "py-demo"
version = "0.1.0"
source = { virtual = "." }
"#,
    );
    write_file(root, "py/src/py_demo/__init__.py", "VALUE = 7\n");
    write_file(
        root,
        "py/tests/test_py_demo.py",
        r#"import pathlib, unittest, py_demo

class TestPyDemo(unittest.TestCase):
    def test_value_and_license(self):
        self.assertEqual(py_demo.VALUE, 7)
        self.assertTrue(pathlib.Path("LICENSE.txt").is_file())
        self.assertTrue(pathlib.Path("tox.ini").is_file())
"#,
    );

    // 2. Sibling sdist-only uv project must still be skipped safely with clear `--no-build` explanation.
    write_file(
        root,
        "sdist_py/pyproject.toml",
        "[project]\nname = \"sdist-only\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "sdist_py/uv.lock",
        r#"version = 1
revision = 3

[[package]]
name = "sdist-only"
version = "0.1.0"
source = { virtual = "." }

[[package]]
name = "pure-sdist"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://files.pythonhosted.org/pure-sdist-1.0.0.tar.gz", hash = "sha256:0000000000000000000000000000000000000000000000000000000000000000" }
"#,
    );

    // `anneal describe` on unconfigured multi-project repo points to `anneal init --dry-run`.
    let desc = run_ok(root, &["describe"]);
    assert!(desc.contains("anneal init --dry-run"), "{desc}");

    let init_out = run_ok(root, &["init"]);
    assert!(
        init_out.contains("no SHA-256 pinned binary wheels in uv.lock"),
        "{init_out}"
    );
    assert!(!root.join("sdist_py/BUILD").exists());

    let py_build = fs::read_to_string(root.join("py/BUILD")).unwrap();
    assert!(py_build.contains("\"LICENSE.txt\""), "{py_build}");
    assert!(py_build.contains("\"tox.ini\""), "{py_build}");

    // Safety check: `anneal.toml` MUST NEVER auto-authorize `provider = "host"`.
    let toml_text = fs::read_to_string(root.join("anneal.toml")).unwrap();
    assert!(
        !toml_text.lines().any(|l| l.trim() == "provider = \"host\""),
        "init must never uncomment provider = \"host\":\n{toml_text}"
    );

    // Safety check: without ANNEAL_TOOLCHAIN_MANIFEST and without --host-toolchains,
    // `anneal doctor` warns about missing toolchains instead of auto-authorizing host tools.
    let no_tc_doc = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_TOOLCHAIN_MANIFEST")
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .arg("--workspace-root")
        .arg(root)
        .args(["doctor", "--json"])
        .output()
        .expect("run doctor without toolchains");
    let no_tc_out = assert_ok(&no_tc_doc, "doctor without toolchains");
    let no_tc_val: serde_json::Value = serde_json::from_str(&no_tc_out).unwrap();
    assert!(
        no_tc_val["warnings"]
            .to_string()
            .contains("No toolchain manifest"),
        "expected unconfigured toolchain warning: {no_tc_val}"
    );

    // End-to-end verification of `//py:py-demo` (verifying LICENSE.txt + tox.ini are staged in sandbox!).
    run_ok(root, &["doctor", "//py:py-demo"]);
    let verify_out = run_ok(root, &["verify", "//py:py-demo", "--json"]);
    let verify_val: serde_json::Value = serde_json::from_str(&verify_out).unwrap();
    assert_eq!(verify_val["ok"], true, "{verify_val}");
}
