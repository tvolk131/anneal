//! End-to-end onboarding tests for `anneal init`:
//! - Offline-locked `python_workspace` scaffolding + real `check` / `test`
//! - Local/offline constraint enforcement for Python (`uv.lock` registry/sdist/missing wheels/pytest)
//! - Safe `pnpm_workspace` script detection (`check`, `typecheck`, `test`) + real `check` / `test`
//! - Safe `cargo_workspace` discovery (nested members, escaping path deps, inheritance, invalid dirs, nested `anneal.toml`)
//! - Strict preservation of existing user files and symlinks
//! - Collision-free target naming in mixed directories and exact `uv` toolchain hint detection

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output};

fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn assert_ok(out: &Output, ctx: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{ctx} failed (status {:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    stdout
}

#[test]
fn config_only_init_explains_missing_targets_and_preserves_existing_builds() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    fs::write(root.join("pyproject.toml"), "[project]\nname='demo'\n").unwrap();
    fs::write(
        root.join("uv.lock"),
        "[[package]]\nname='dep'\nsource={registry='https://pypi.org/simple'}\n",
    )
    .unwrap();
    let out = assert_ok(&anneal(root, &["describe"]), "empty workspace");
    assert!(out.contains("anneal init --dry-run"), "{out}");
    for args in [&["init", "--dry-run"][..], &["init"]] {
        let out = assert_ok(&anneal(root, args), "config only");
        assert!(out.contains("unsupported `registry` source"), "{out}");
        assert!(out.contains("no new BUILD targets"), "{out}");
        assert!(
            out.contains("local wheels") && !out.contains("init ok"),
            "{out}"
        );
        assert_eq!(root.join("anneal.toml").exists(), args.len() == 1);
        assert!(!root.join("BUILD").exists());
    }
    fs::write(root.join("BUILD"), "filegroup(name='sources', srcs=[])").unwrap();
    let out = assert_ok(&anneal(root, &["init"]), "existing build");
    assert!(out.contains("anneal describe"), "{out}");
}

#[test]
fn init_scaffolds_offline_python_workspace_and_runs_check_and_test() {
    let ws = tempfile::tempdir().unwrap();
    let py = ws.path().join("py");
    fs::create_dir_all(py.join("src/demo")).unwrap();
    fs::create_dir_all(py.join("tests")).unwrap();
    // Reserved directories must never enter `srcs`.
    fs::create_dir_all(py.join(".venv")).unwrap();
    fs::create_dir_all(py.join("dist")).unwrap();
    fs::create_dir_all(py.join(".anneal-python")).unwrap();
    fs::write(py.join(".venv/ignored.py"), "x = 1\n").unwrap();
    fs::write(py.join("dist/ignored.py"), "x = 1\n").unwrap();
    fs::write(py.join(".anneal-python/ignored.py"), "x = 1\n").unwrap();

    fs::write(py.join("README.md"), "# Demo\n").unwrap();
    fs::write(py.join("src/demo/py.typed"), "").unwrap();
    fs::write(py.join("src/demo/types.pyi"), "ANSWER: int").unwrap();
    fs::write(py.join("src/demo/__init__.py"), "ANSWER = 42\n").unwrap();
    fs::write(
        py.join("tests/test_demo.py"),
        r#"import demo, unittest

class DemoTest(unittest.TestCase):
    def test_answer(self):
        self.assertEqual(demo.ANSWER, 42)
"#,
    )
    .unwrap();
    fs::write(
        py.join("pyproject.toml"),
        r#"[project]
name = "demo"
version = "1.0.0"
readme = "README.md"
requires-python = ">=3.10"
"#,
    )
    .unwrap();
    fs::write(
        py.join("uv.lock"),
        r#"version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "demo"
version = "1.0.0"
source = { virtual = "." }
"#,
    )
    .unwrap();

    // Dry run previews without touching the workspace.
    let dry = assert_ok(&anneal(ws.path(), &["init", "--dry-run"]), "init --dry-run");
    assert!(dry.contains("would create  py/BUILD"), "{dry}");
    assert!(!py.join("BUILD").exists());
    assert!(!ws.path().join("anneal.toml").exists());

    // Real init writes py/BUILD and anneal.toml.
    let real = assert_ok(&anneal(ws.path(), &["init"]), "init");
    assert!(
        real.contains("python_workspace targets require both `python` (`python3`) and `uv` (`uv`)"),
        "{real}"
    );
    let py_build = fs::read_to_string(py.join("BUILD")).unwrap();
    assert!(
        real.contains("wheel = ") && real.contains("--out FILE"),
        "{real}"
    );
    assert!(
        py_build.contains("src/demo/py.typed") && py_build.contains("src/demo/types.pyi"),
        "{py_build}"
    );
    assert!(py_build.contains("python_workspace("), "{py_build}");
    assert!(py_build.contains("name = \"demo\""), "{py_build}");
    assert!(py_build.contains("\"README.md\""), "{py_build}");
    assert!(py_build.contains("\"src/demo/__init__.py\""), "{py_build}");
    assert!(py_build.contains("\"tests/test_demo.py\""), "{py_build}");
    assert!(
        py_build.contains("test = [\"-m\", \"unittest\", \"discover\", \"-s\", \"tests\"]"),
        "{py_build}"
    );
    // Automatic inputs and reserved paths must never appear in `srcs`.
    assert!(!py_build.contains("\"pyproject.toml\""), "{py_build}");
    assert!(!py_build.contains("\"uv.lock\""), "{py_build}");
    assert!(!py_build.contains(".venv"), "{py_build}");
    assert!(!py_build.contains("dist/"), "{py_build}");
    assert!(!py_build.contains(".anneal-python"), "{py_build}");
    assert!(!py_build.contains("wheel ="), "{py_build}");

    // End-to-end verification: doctor, check, and test all succeed on the scaffolded target.
    assert_ok(&anneal(ws.path(), &["doctor", "//py:demo"]), "doctor");
    assert_ok(&anneal(ws.path(), &["check", "//py:demo"]), "check");
    let test_out = assert_ok(&anneal(ws.path(), &["test", "//py:demo"]), "test");
    assert!(test_out.contains("1 passed, 0 failed"), "{test_out}");
}

#[test]
fn init_respects_python_offline_constraints_and_skips_unsupported() {
    let ws = tempfile::tempdir().unwrap();

    // A. pyproject.toml without uv.lock -> skipped with note.
    let no_lock = ws.path().join("no_lock");
    fs::create_dir_all(&no_lock).unwrap();
    fs::write(
        no_lock.join("pyproject.toml"),
        "[project]\nname = \"nolock\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    // B. uv.lock with PyPI registry dependency -> skipped with note.
    let pypi = ws.path().join("pypi");
    fs::create_dir_all(&pypi).unwrap();
    fs::write(
        pypi.join("pyproject.toml"),
        "[project]\nname = \"pypi\"\nversion = \"0.1.0\"\ndependencies = [\"requests\"]\n",
    )
    .unwrap();
    fs::write(
        pypi.join("uv.lock"),
        r#"version = 1
revision = 3

[[package]]
name = "pypi"
version = "0.1.0"
source = { virtual = "." }

[[package]]
name = "requests"
version = "2.32.0"
source = { registry = "https://pypi.org/simple" }
"#,
    )
    .unwrap();

    // C. uv.lock with non-wheel local path (sdist) -> skipped with note.
    let sdist = ws.path().join("sdist");
    fs::create_dir_all(sdist.join("vendor")).unwrap();
    fs::write(sdist.join("vendor/pkg-1.0.0.tar.gz"), b"fake").unwrap();
    fs::write(
        sdist.join("pyproject.toml"),
        "[project]\nname = \"sdist\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        sdist.join("uv.lock"),
        r#"version = 1
revision = 3

[[package]]
name = "sdist"
version = "0.1.0"
source = { virtual = "." }

[[package]]
name = "pkg"
version = "1.0.0"
source = { path = "vendor/pkg-1.0.0.tar.gz" }
"#,
    )
    .unwrap();

    // D. uv.lock referencing a missing local wheel -> skipped with note.
    let missing_whl = ws.path().join("missing_whl");
    fs::create_dir_all(&missing_whl).unwrap();
    fs::write(
        missing_whl.join("pyproject.toml"),
        "[project]\nname = \"missing-whl\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        missing_whl.join("uv.lock"),
        r#"version = 1
revision = 3

[[package]]
name = "missing-whl"
version = "0.1.0"
source = { virtual = "." }

[[package]]
name = "dep"
version = "1.0.0"
source = { path = "vendor/dep-1.0.0-py3-none-any.whl" }
"#,
    )
    .unwrap();

    // E. Offline uv.lock with pytest test file (pytest NOT locked) -> scaffolds check-only target, omits test.
    let pytest_proj = ws.path().join("pytest_proj");
    fs::create_dir_all(pytest_proj.join("tests")).unwrap();
    fs::write(
        pytest_proj.join("tests/test_app.py"),
        "import pytest\n\ndef test_ok():\n    assert True\n",
    )
    .unwrap();
    fs::write(
        pytest_proj.join("pyproject.toml"),
        "[project]\nname = \"pytest-proj\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        pytest_proj.join("uv.lock"),
        r#"version = 1
revision = 3

[[package]]
name = "pytest-proj"
version = "0.1.0"
source = { virtual = "." }
"#,
    )
    .unwrap();

    // F. Multi-member uv workspace + checked-in local wheel -> single BUILD, member manifest + wheel in srcs.
    let uv_ws = ws.path().join("uv_ws");
    fs::create_dir_all(uv_ws.join("sub")).unwrap();
    fs::create_dir_all(uv_ws.join("vendor")).unwrap();
    fs::write(uv_ws.join("vendor/helper-1.0.0-py3-none-any.whl"), b"PK").unwrap();
    fs::write(
        uv_ws.join("pyproject.toml"),
        "[project]\nname = \"uv-ws\"\nversion = \"0.1.0\"\n\n[tool.uv.workspace]\nmembers = [\"sub\"]\n",
    )
    .unwrap();
    fs::write(
        uv_ws.join("sub/pyproject.toml"),
        "[project]\nname = \"sub\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(uv_ws.join("sub/mod.py"), "X = 1\n").unwrap();
    fs::write(
        uv_ws.join("uv.lock"),
        r#"version = 1
revision = 3

[[package]]
name = "uv-ws"
version = "0.1.0"
source = { virtual = "." }

[[package]]
name = "sub"
version = "0.1.0"
source = { editable = "sub" }

[[package]]
name = "helper"
version = "1.0.0"
source = { path = "vendor/helper-1.0.0-py3-none-any.whl" }
"#,
    )
    .unwrap();

    let out = assert_ok(&anneal(ws.path(), &["init"]), "init");

    assert!(!no_lock.join("BUILD").exists());
    assert!(!pypi.join("BUILD").exists());
    assert!(!sdist.join("BUILD").exists());
    assert!(!missing_whl.join("BUILD").exists());
    assert!(out.contains("without uv.lock"), "{out}");
    assert!(out.contains("unsupported `registry` source"), "{out}");
    assert!(out.contains("not a `.whl` file"), "{out}");
    assert!(out.contains("missing local wheel"), "{out}");

    // pytest_proj gets a check-only python_workspace (no `test =`).
    let pytest_build = fs::read_to_string(pytest_proj.join("BUILD")).unwrap();
    assert!(pytest_build.contains("python_workspace("), "{pytest_build}");
    assert!(!pytest_build.contains("test ="), "{pytest_build}");
    assert!(out.contains("appear to use pytest"), "{out}");

    // uv_ws gets one BUILD including member manifest and wheel; nested sub/ does not get a second BUILD.
    let uv_ws_build = fs::read_to_string(uv_ws.join("BUILD")).unwrap();
    assert!(
        uv_ws_build.contains("\"sub/pyproject.toml\""),
        "{uv_ws_build}"
    );
    assert!(
        uv_ws_build.contains("\"vendor/helper-1.0.0-py3-none-any.whl\""),
        "{uv_ws_build}"
    );
    assert!(uv_ws_build.contains("\"sub/mod.py\""), "{uv_ws_build}");
    assert!(!uv_ws.join("sub/BUILD").exists());

    // Whole workspace loads cleanly.
    assert_ok(&anneal(ws.path(), &["doctor"]), "doctor");
}

#[test]
fn init_detects_pnpm_check_typecheck_and_test_scripts_safely() {
    let ws = tempfile::tempdir().unwrap();

    // 1. All supported safe scripts plus build/dev/postinstall.
    let web_check = ws.path().join("web_check");
    fs::create_dir_all(&web_check).unwrap();
    fs::write(
        web_check.join("package.json"),
        r#"{
  "name": "@org/web-check",
  "scripts": {
    "check": "node -e 'process.exit(0)'",
    "typecheck": "node -e 'process.exit(0)'",
    "test": "node -e 'process.exit(0)'",
    "build": "vite build --outDir custom-out",
    "dev": "vite",
    "postinstall": "echo nope"
  }
}
"#,
    )
    .unwrap();
    fs::write(web_check.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();

    // 2. Real executable pnpm workspace with `typecheck` + `test` (no external deps).
    let web_tc = ws.path().join("web_tc");
    fs::create_dir_all(&web_tc).unwrap();
    fs::write(
        web_tc.join("package.json"),
        r#"{
  "name": "web-tc",
  "scripts": {
    "typecheck": "node -e \"if (1 + 1 !== 2) process.exit(1)\"",
    "test": "node -e \"console.log('ok')\""
  }
}
"#,
    )
    .unwrap();
    fs::write(
        web_tc.join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    )
    .unwrap();

    // 3. Monorepo pnpm workspace with a nested member package: member must not get its own BUILD.
    let web_mono = ws.path().join("web_mono");
    fs::create_dir_all(web_mono.join("pkg")).unwrap();
    fs::write(web_mono.join("pnpm-workspace.yaml"), "packages:\n  - pkg\n").unwrap();
    fs::write(
        web_mono.join("package.json"),
        "{\"name\":\"mono\",\"scripts\":{\"check\":\"true\"}}\n",
    )
    .unwrap();
    fs::write(web_mono.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    fs::write(
        web_mono.join("pkg/package.json"),
        "{\"name\":\"pkg\",\"scripts\":{\"test\":\"true\"}}\n",
    )
    .unwrap();
    fs::write(
        web_mono.join("pkg/pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )
    .unwrap();

    // 4. Unlocked pnpm workspace (pnpm-workspace.yaml without pnpm-lock.yaml) -> skipped with note.
    let unlocked = ws.path().join("web_unlocked");
    fs::create_dir_all(&unlocked).unwrap();
    fs::write(unlocked.join("pnpm-workspace.yaml"), "packages:\n  - app\n").unwrap();
    fs::write(unlocked.join("package.json"), "{\"name\":\"unlocked\"}\n").unwrap();

    let out = assert_ok(&anneal(ws.path(), &["init"]), "init");

    let check_build = fs::read_to_string(web_check.join("BUILD")).unwrap();
    assert!(
        check_build.contains("name = \"web-check\""),
        "{check_build}"
    );
    assert!(
        check_build.contains("\"check\": {\"kind\": \"build\"}"),
        "{check_build}"
    );
    assert!(
        check_build.contains("\"typecheck\": {\"kind\": \"build\"}"),
        "{check_build}"
    );
    assert!(
        check_build.contains("\"test\": {\"kind\": \"test\"}"),
        "{check_build}"
    );
    // Must not blindly guess `output_dirs: ["dist"]` or auto-wire `dev`/`postinstall`.
    assert!(!check_build.contains("\"build\":"), "{check_build}");
    assert!(!check_build.contains("\"dist\""), "{check_build}");
    assert!(!check_build.contains("\"dev\""), "{check_build}");
    assert!(!check_build.contains("postinstall"), "{check_build}");
    assert!(out.contains("defines a `build` script"), "{out}");

    assert!(web_mono.join("BUILD").is_file());
    assert!(!web_mono.join("pkg/BUILD").exists());
    assert!(!unlocked.join("BUILD").exists());
    assert!(out.contains("without pnpm-lock.yaml"), "{out}");

    // End-to-end verification: `anneal check` runs `typecheck` via `[check]`, and `anneal test` runs `test`.
    let tc_build = fs::read_to_string(web_tc.join("BUILD")).unwrap();
    assert!(
        tc_build.contains("\"typecheck\": {\"kind\": \"build\"}"),
        "{tc_build}"
    );
    assert!(
        tc_build.contains("\"test\": {\"kind\": \"test\"}"),
        "{tc_build}"
    );
    assert_ok(
        &anneal(ws.path(), &["check", "//web_tc:web-tc"]),
        "pnpm check",
    );
    let test_out = assert_ok(
        &anneal(ws.path(), &["test", "//web_tc:web-tc"]),
        "pnpm test",
    );
    assert!(test_out.contains("1 passed, 0 failed"), "{test_out}");
}

#[test]
fn init_cargo_discovery_is_safe() {
    let ws = tempfile::tempdir().unwrap();

    // 1. Subdirectory Cargo workspace with sibling path dependency inside the workspace.
    let rust = ws.path().join("rust");
    fs::create_dir_all(rust.join("api/src")).unwrap();
    fs::create_dir_all(rust.join("core/src")).unwrap();
    fs::write(
        rust.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"api\", \"core\"]\n",
    )
    .unwrap();
    fs::write(
        rust.join("core/Cargo.toml"),
        "[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        rust.join("core/src/lib.rs"),
        "pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();
    fs::write(
        rust.join("api/Cargo.toml"),
        "[package]\nname = \"demo-api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndemo-core = { path = \"../core\" }\n",
    )
    .unwrap();
    fs::write(
        rust.join("api/src/lib.rs"),
        "pub fn double() -> u32 { demo_core::answer() * 2 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_works() { assert_eq!(super::double(), 84); }\n}\n",
    )
    .unwrap();
    fs::write(
        rust.join("Cargo.lock"),
        r#"version = 3

[[package]]
name = "demo-api"
version = "0.1.0"
dependencies = [
 "demo-core",
]

[[package]]
name = "demo-core"
version = "0.1.0"
"#,
    )
    .unwrap();

    // 2. Standalone crate with an escaping path dependency -> skipped safely.
    let escaping = ws.path().join("escaping");
    fs::create_dir_all(&escaping).unwrap();
    fs::write(
        escaping.join("Cargo.toml"),
        "[package]\nname = \"esc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../shared\" }\n",
    )
    .unwrap();

    // 3. Standalone crate using `workspace = true` inheritance without an enclosing workspace -> skipped safely.
    let inherited = ws.path().join("inherited");
    fs::create_dir_all(&inherited).unwrap();
    fs::write(
        inherited.join("Cargo.toml"),
        "[package]\nname = \"inh\"\nversion.workspace = true\nedition = \"2021\"\n",
    )
    .unwrap();

    // 4. Malformed Cargo.toml and empty virtual workspace -> skipped safely.
    let broken = ws.path().join("broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join("Cargo.toml"), "[package\nnot valid toml").unwrap();

    let empty_ws = ws.path().join("empty_ws");
    fs::create_dir_all(&empty_ws).unwrap();
    fs::write(empty_ws.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();

    // 5. Invalid Anneal package segment directory name -> skipped safely.
    let bad_dir = ws.path().join("bad.dir");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(
        bad_dir.join("Cargo.toml"),
        "[package]\nname = \"baddir\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    // 6. Nested standalone Anneal workspace -> skipped safely (never written inside).
    let nested = ws.path().join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("anneal.toml"), "[toolchains]\n").unwrap();
    fs::write(
        nested.join("Cargo.toml"),
        "[package]\nname = \"nested\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    let out = assert_ok(&anneal(ws.path(), &["init"]), "init");

    // Only `rust/BUILD` should be created; members and unsafe Cargo dirs must be skipped.
    let rust_build = fs::read_to_string(rust.join("BUILD")).unwrap();
    assert_eq!(rust_build, "cargo_workspace(name = \"rust\")\n");
    assert!(!rust.join("api/BUILD").exists());
    assert!(!rust.join("core/BUILD").exists());
    assert!(!escaping.join("BUILD").exists());
    assert!(!inherited.join("BUILD").exists());
    assert!(!broken.join("BUILD").exists());
    assert!(!empty_ws.join("BUILD").exists());
    assert!(!bad_dir.join("BUILD").exists());
    assert!(!nested.join("BUILD").exists());

    assert!(out.contains("escapes the package directory"), "{out}");
    assert!(out.contains("workspace = true"), "{out}");
    assert!(out.contains("invalid TOML"), "{out}");
    assert!(out.contains("has no members"), "{out}");
    assert!(out.contains("not a valid Anneal package segment"), "{out}");
    assert!(out.contains("skipped nested Anneal workspace"), "{out}");

    // Whole workspace loads cleanly and real Cargo check + test pass.
    assert_ok(&anneal(ws.path(), &["doctor"]), "doctor");
    assert_ok(&anneal(ws.path(), &["check", "//rust:rust"]), "cargo check");
    let test_out = assert_ok(&anneal(ws.path(), &["test", "//rust:rust"]), "cargo test");
    assert!(test_out.contains("passed"), "{test_out}");
}

#[test]
fn init_root_virtual_cargo_workspace_in_dot_prefixed_tempdir_is_loadable() {
    // `tempfile::tempdir()` creates a `.tmpXXXXXX` directory name starting with `.`.
    // Virtual Cargo workspaces at root must still get a valid Anneal target name.
    let ws = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("crates/lib/src")).unwrap();
    fs::write(
        ws.path().join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("crates/lib/Cargo.toml"),
        "[package]\nname = \"lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(ws.path().join("crates/lib/src/lib.rs"), "").unwrap();

    assert_ok(&anneal(ws.path(), &["init"]), "init");
    let root_build = fs::read_to_string(ws.path().join("BUILD")).unwrap();
    assert!(
        root_build.contains("cargo_workspace(name = \"workspace\")"),
        "expected safe fallback target name, got:\n{root_build}"
    );
    assert!(!ws.path().join("crates/lib/BUILD").exists());
    assert_ok(&anneal(ws.path(), &["doctor"]), "doctor");
}

#[test]
fn init_preserves_existing_user_files_and_symlinks() {
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("must-not-be-created");

    // Existing root Cargo workspace + user-authored BUILD, anneal.toml, .gitignore.
    fs::create_dir_all(ws.path().join("crates/member")).unwrap();
    fs::write(
        ws.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/member\"]\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("crates/member/Cargo.toml"),
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let custom_build =
        "# user-owned root BUILD\nfilegroup(name = \"keep\", srcs = [\"Cargo.toml\"])\n";
    let custom_toml = "# user-owned anneal.toml\n[toolchains]\n";
    let custom_gitignore = "target/\n";
    fs::write(ws.path().join("BUILD"), custom_build).unwrap();
    fs::write(ws.path().join("anneal.toml"), custom_toml).unwrap();
    fs::write(ws.path().join(".gitignore"), custom_gitignore).unwrap();

    // Existing subdir BUILD with a Nickel file.
    fs::create_dir_all(ws.path().join("cfg")).unwrap();
    fs::write(ws.path().join("cfg/a.ncl"), "{ a = 1 }\n").unwrap();
    let custom_cfg_build = "# custom cfg BUILD\n";
    fs::write(ws.path().join("cfg/BUILD"), custom_cfg_build).unwrap();

    // Dangling symlink at `linkdir/BUILD` pointing outside the workspace.
    fs::create_dir_all(ws.path().join("linkdir")).unwrap();
    fs::write(ws.path().join("linkdir/a.ncl"), "{ a = 1 }\n").unwrap();
    symlink(&sentinel, ws.path().join("linkdir/BUILD")).unwrap();

    let out = assert_ok(&anneal(ws.path(), &["init"]), "init");
    assert!(out.contains("skipped  BUILD (already exists)"), "{out}");
    assert!(
        out.contains("skipped  anneal.toml (already exists)"),
        "{out}"
    );
    assert!(out.contains("skipped  cfg/BUILD (already exists)"), "{out}");
    assert!(
        out.contains("skipped  linkdir/BUILD (already exists)"),
        "{out}"
    );

    assert_eq!(
        fs::read_to_string(ws.path().join("BUILD")).unwrap(),
        custom_build
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("anneal.toml")).unwrap(),
        custom_toml
    );
    assert_eq!(
        fs::read_to_string(ws.path().join(".gitignore")).unwrap(),
        custom_gitignore
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("cfg/BUILD")).unwrap(),
        custom_cfg_build
    );
    // Dangling symlink must remain untouched and must NOT create the outside sentinel file.
    assert!(!sentinel.exists());
    assert!(fs::symlink_metadata(ws.path().join("linkdir/BUILD")).is_ok());
    // Existing root Cargo workspace must still prevent scaffolding member crate BUILD files.
    assert!(!ws.path().join("crates/member/BUILD").exists());
}

#[test]
fn init_avoids_target_name_collisions_and_detects_uv_hint() {
    let ws = tempfile::tempdir().unwrap();

    // Single directory hosting Cargo, pnpm, Python, and Nickel all named `app`.
    fs::write(
        ws.path().join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("package.json"),
        "{\"name\":\"app\",\"scripts\":{\"check\":\"true\"}}\n",
    )
    .unwrap();
    fs::write(ws.path().join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    fs::write(
        ws.path().join("pyproject.toml"),
        "[project]\nname = \"app\"\nversion = \"0.1.0\"\n\n[tool.uv]\nrequired-version = \"==0.11.16\"\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("uv.lock"),
        "version = 1\nrevision = 3\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\nsource = { virtual = \".\" }\n",
    )
    .unwrap();
    fs::write(ws.path().join("app.ncl"), "{ ok = true }\n").unwrap();

    let out = assert_ok(&anneal(ws.path(), &["init"]), "init");
    assert!(
        out.contains("anneal toolchain add uv 0.11.16"),
        "expected exact uv hint:\n{out}"
    );

    let build = fs::read_to_string(ws.path().join("BUILD")).unwrap();
    assert!(build.contains("cargo_workspace(name = \"app\")"), "{build}");
    assert!(build.contains("name = \"app_web\""), "{build}");
    assert!(build.contains("name = \"app_python\""), "{build}");
    assert!(build.contains("name = \"app_ncl\""), "{build}");

    // Doctor must load all 4 distinct targets with zero errors.
    let doc = assert_ok(&anneal(ws.path(), &["doctor"]), "doctor");
    assert!(doc.contains("targets  4"), "{doc}");
}

#[test]
fn pinning_refuses_redirected_config_before_scaffolding() {
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    symlink(outside.path(), ws.path().join("anneal.toml")).unwrap();
    fs::write(ws.path().join("sample.ncl"), "{}").unwrap();
    let out = anneal(ws.path(), &["init", "--pin-toolchains"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlink"));
    assert!(!ws.path().join("BUILD").exists());
    assert!(fs::read(outside.path()).unwrap().is_empty());
}
