//! Exercise the real locked uv path with no registry, ambient venv or wheel cache.

use std::fs;
use std::path::Path;

use anneal_analysis::{demanded_actions, ActionGraph, Analyzer};
use anneal_core::{AxisValues, Configuration, Label, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_closure;
use anneal_rules::builtin_rules;

const BUILD: &str = r#"python_workspace(
    name = "lib",
    srcs = ["src/demo/__init__.py", "test_demo.py"],
    test = ["-m", "unittest", "test_demo"],
    wheel = "demo-1.0.0-py3-none-any.whl",
    deterministic = True,
)"#;

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let lib = root.path().join("lib");
    fs::create_dir_all(lib.join("src/demo")).unwrap();
    fs::write(lib.join("BUILD"), BUILD).unwrap();
    fs::write(lib.join("src/demo/__init__.py"), "value = 42\n").unwrap();
    fs::write(
        lib.join("test_demo.py"),
        r#"
import demo, sys, unittest
from pathlib import Path

class Demo(unittest.TestCase):
    def test_answer(self):
        self.assertNotEqual(sys.prefix, sys.base_prefix)
        self.assertFalse(Path("undeclared.py").exists())
        self.assertEqual(demo.value, 42)
"#,
    )
    .unwrap();
    fs::write(lib.join("undeclared.py"), "invalid syntax!").unwrap();
    fs::write(
        lib.join("pyproject.toml"),
        r#"
[project]
name = "demo"
version = "1.0.0"
requires-python = ">=3.10"

[build-system]
requires = ["uv_build>=0.9,<0.12"]
build-backend = "uv_build"
"#,
    )
    .unwrap();
    fs::write(
        lib.join("uv.lock"),
        r#"
version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "demo"
version = "1.0.0"
source = { editable = "." }
"#,
    )
    .unwrap();
    root
}

fn analyze(root: &Path, exec: &LocalExecutor, label: &Label) -> Result<ActionGraph, String> {
    let rules = builtin_rules();
    let graph = load_closure(root, label, &rules).map_err(|e| e.to_string())?;
    let cfg = Configuration::new(Platform::new("host", "host"), AxisValues::default());
    Analyzer::new(&graph, &rules, &cfg, root, exec.cas())
        .analyze(label)
        .map_err(|e| e.to_string())
}

#[test]
fn offline_check_test_and_reproducible_wheel() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//lib:lib").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let check = Label::parse("//lib:lib[check]").unwrap();
    assert_eq!(demanded_actions(&graph, &check, false).len(), 1);
    assert_eq!(demanded_actions(&graph, &label, false).len(), 2);
    let actions = demanded_actions(&graph, &label, true);
    assert_eq!(actions.len(), 3);
    for action in &actions {
        assert!(!action.allows_network());
        assert_eq!(action.env()["UV_OFFLINE"], "1");
        assert_eq!(action.env()["UV_PYTHON_DOWNLOADS"], "never");
        assert!(action.toolchains().contains_key("python"));
        assert!(action.toolchains().contains_key("uv"));
        assert!(!action.inputs().contains_key("undeclared.py"));
    }
    let first = exec.execute_graph(&actions).unwrap();
    assert!(first.iter().all(|r| r.success()), "{first:#?}");
    assert_eq!(first[2].test_exit_code, Some(0), "{first:#?}");
    let wheel = first[1].outputs["wheel"];
    assert!(exec.cas().get(&wheel).unwrap().unwrap().starts_with(b"PK"));
    let warm = exec.execute_graph(&actions).unwrap();
    assert!(warm[0].cache_hit && warm[1].cache_hit && !warm[2].cache_hit);
    let cold = LocalExecutor::new(root.join("cold")).unwrap();
    let graph = analyze(root, &cold, &label).unwrap();
    let rebuilt = cold
        .execute_graph(&demanded_actions(&graph, &label, false))
        .unwrap();
    assert!(!rebuilt[1].cache_hit);
    assert_eq!(rebuilt[1].outputs["wheel"], wheel);
    assert!(!root.join("lib/.venv").exists());

    fs::write(root.join("lib/src/demo/__init__.py"), "value = 41\n").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let changed = exec
        .execute_graph(&demanded_actions(&graph, &label, true))
        .unwrap();
    assert!(!changed[0].cache_hit);
    assert_ne!(changed[1].outputs["wheel"], wheel);
    assert_eq!(changed[2].test_exit_code, Some(1));
}

#[test]
fn routed_wheel_is_installed_and_missing_wheel_fails_closed() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let lib = Label::parse("//lib:lib").unwrap();
    let graph = analyze(root, &exec, &lib).unwrap();
    let built = exec
        .execute_graph(&demanded_actions(&graph, &lib, false))
        .unwrap();
    assert!(built[1].success(), "{built:#?}");
    let hash = built[1].outputs["wheel"].to_hex();

    let app = root.join("app");
    fs::create_dir(&app).unwrap();
    let build = r#"python_workspace(
    name = "app",
    srcs = ["smoke.py"],
    deps = {"//lib:lib[wheel]": "vendor/demo-1.0.0-py3-none-any.whl"},
    test = ["smoke.py"],
)"#;
    fs::write(app.join("BUILD"), build).unwrap();
    fs::write(
        app.join("smoke.py"),
        "import demo\nassert demo.value == 42\n",
    )
    .unwrap();
    fs::write(
        app.join("pyproject.toml"),
        r#"
[project]
name = "app"
version = "1.0.0"
requires-python = ">=3.10"
dependencies = ["demo==1.0.0"]

[tool.uv.sources]
demo = { path = "vendor/demo-1.0.0-py3-none-any.whl" }
"#,
    )
    .unwrap();
    fs::write(
        app.join("uv.lock"),
        format!(
            r#"
version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "app"
version = "1.0.0"
source = {{ virtual = "." }}
dependencies = [{{ name = "demo" }}]

[package.metadata]
requires-dist = [{{ name = "demo", path = "vendor/demo-1.0.0-py3-none-any.whl" }}]

[[package]]
name = "demo"
version = "1.0.0"
source = {{ path = "vendor/demo-1.0.0-py3-none-any.whl" }}
wheels = [{{ filename = "demo-1.0.0-py3-none-any.whl", hash = "sha256:{hash}" }}]
"#
        ),
    )
    .unwrap();
    let label = Label::parse("//app:app").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let results = exec
        .execute_graph(&demanded_actions(&graph, &label, true))
        .unwrap();
    assert!(results.iter().all(|r| r.success()), "{results:#?}");
    assert_eq!(results.last().unwrap().test_exit_code, Some(0));

    let lock = app.join("uv.lock");
    let original = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, original.replace(&hash, &"0".repeat(64))).unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let results = exec
        .execute_graph(&demanded_actions(&graph, &label, false))
        .unwrap();
    assert!(
        results
            .last()
            .unwrap()
            .failure_output
            .as_deref()
            .unwrap()
            .contains("Hash mismatch"),
        "{results:#?}"
    );
    fs::write(&lock, original).unwrap();
    fs::write(
        app.join("BUILD"),
        "python_workspace(name = \"app\", srcs = [\"smoke.py\"])",
    )
    .unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let results = exec
        .execute_graph(&demanded_actions(&graph, &label, false))
        .unwrap();
    assert!(!results[0].success(), "{results:#?}");
}

#[test]
fn invalid_python_and_stale_locks_stop_the_build() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//lib:lib").unwrap();
    let fails = || {
        let graph = analyze(root, &exec, &label).unwrap();
        let results = exec
            .execute_graph(&demanded_actions(&graph, &label, true))
            .unwrap();
        assert!(!results[0].success(), "{results:#?}");
        assert!(results[1..].iter().all(|r| r.skipped_dependency.is_some()));
        results[0].failure_output.clone().unwrap()
    };
    fs::write(root.join("lib/test_demo.py"), "def broken(\n").unwrap();
    assert!(fails().contains("SyntaxError"));
    fs::write(root.join("lib/test_demo.py"), "").unwrap();
    let lock = root.join("lib/uv.lock");
    fs::write(
        &lock,
        fs::read_to_string(&lock).unwrap().replace("1.0.0", "0.1.0"),
    )
    .unwrap();
    assert!(fails().contains("lock"));
    fs::remove_file(lock).unwrap();
    assert!(analyze(root, &exec, &label)
        .err()
        .unwrap()
        .contains("uv.lock"));
}

#[test]
fn input_and_output_contract_is_validated_before_execution() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//lib:lib").unwrap();
    for (build, message) in [
        (BUILD.replace("test_demo.py", "uv.lock"), "duplicate"),
        (BUILD.replace("demo-1.0.0", "../demo-1.0.0"), "filename"),
        (
            BUILD.replace(r#"["-m", "unittest", "test_demo"]"#, "[]"),
            "Python arguments",
        ),
    ] {
        fs::write(root.join("lib/BUILD"), build).unwrap();
        let error = analyze(root, &exec, &label).err().unwrap();
        assert!(error.contains(message), "{error}");
    }
}

#[test]
fn configured_executables_keep_their_filenames() {
    if std::env::var_os("ANNEAL_TEST_PYTHON_TOOLS").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "configured_executables_keep_their_filenames"])
            .env("ANNEAL_TEST_PYTHON_TOOLS", "1")
            .env_remove("ANNEAL_TOOLCHAIN_MANIFEST")
            .env_remove("ANNEAL_HOST_TOOLCHAINS")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let tmp = fixture();
    let root = tmp.path();
    let bin = root.join("tools/bin");
    fs::create_dir_all(&bin).unwrap();
    // The unversioned siblings must never replace the configured tools.
    for name in ["python3.13", "python3", "uv-0.11", "uv"] {
        fs::write(bin.join(name), name).unwrap();
    }
    fs::write(
        root.join("anneal.toml"),
        r#"
[toolchains.python]
root = "tools"
tools = { python3 = "bin/python3.13" }

[toolchains.uv]
root = "tools"
tools = { uv = "bin/uv-0.11" }
"#,
    )
    .unwrap();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//lib:lib").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let bin = bin.canonicalize().unwrap();
    for action in graph.actions() {
        assert_eq!(Path::new(&action.command()[0]), bin.join("python3.13"));
        assert_eq!(Path::new(&action.command()[6]), bin.join("uv-0.11"));
    }
}

#[test]
fn no_implicit_host_fallback() {
    // Use a separate process so the suite's manifest and host flags are untouched.
    if std::env::var_os("ANNEAL_TEST_NO_PYTHON").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "no_implicit_host_fallback"])
            .env("ANNEAL_TEST_NO_PYTHON", "1")
            .env_remove("ANNEAL_TOOLCHAIN_MANIFEST")
            .env_remove("ANNEAL_HOST_TOOLCHAINS")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//lib:lib").unwrap();
    fs::write(root.join("anneal.toml"), "[toolchains]\n").unwrap();
    let error = analyze(root, &exec, &label).err().unwrap();
    assert!(
        error.contains("does not declare toolchain `python`"),
        "{error}"
    );
}

#[test]
fn root_ancestor_pyproject_does_not_leak_into_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(root.join("BUILD"), BUILD).unwrap();
    fs::write(root.join("src/demo/__init__.py"), "value = 42\n").unwrap();
    fs::write(
        root.join("test_demo.py"),
        r#"
import demo, sys, unittest
from pathlib import Path

class Demo(unittest.TestCase):
    def test_root_isolated(self):
        self.assertNotEqual(sys.prefix, sys.base_prefix)
        self.assertFalse(Path("undeclared.py").exists())
        self.assertFalse(Path(".anneal-python/_uv_boundary").exists())
        self.assertEqual(demo.value, 42)
"#,
    )
    .unwrap();
    fs::write(root.join("undeclared.py"), "invalid syntax!").unwrap();
    fs::write(root.join(".python-version"), "3.11\n").unwrap();
    fs::write(root.join("uv.toml"), "offline = false\n").unwrap();
    fs::write(
        root.join("pyproject.toml"),
        r#"
[project]
name = "demo"
version = "1.0.0"
requires-python = ">=3.10"

[build-system]
requires = ["uv_build>=0.9,<0.12"]
build-backend = "uv_build"
"#,
    )
    .unwrap();
    fs::write(
        root.join("uv.lock"),
        r#"
version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "demo"
version = "1.0.0"
source = { editable = "." }
"#,
    )
    .unwrap();

    // Staging actions under `<root>/.anneal` places `<root>/pyproject.toml`
    // in the ancestor chain of the sandbox working directory. On macOS
    // Seatbelt, uv's upward workspace discovery would otherwise fail with
    // `Operation not permitted (os error 1)` when reading `<root>/pyproject.toml`.
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//:lib").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let actions = demanded_actions(&graph, &label, true);
    let results = exec.execute_graph(&actions).unwrap();
    assert!(results.iter().all(|r| r.success()), "{results:#?}");
    assert_eq!(results[2].test_exit_code, Some(0), "{results:#?}");
    let wheel = results[1].outputs["wheel"];
    assert!(exec.cas().get(&wheel).unwrap().unwrap().starts_with(b"PK"));

    // A subpackage under a repo whose root also has a pyproject.toml must stay
    // isolated from the host root manifest as well.
    let sub = root.join("sub");
    fs::create_dir_all(sub.join("src/subpkg")).unwrap();
    fs::write(
        sub.join("BUILD"),
        r#"python_workspace(
    name = "sub",
    srcs = ["src/subpkg/__init__.py", "test_sub.py"],
    test = ["-m", "unittest", "test_sub"],
)"#,
    )
    .unwrap();
    fs::write(sub.join("src/subpkg/__init__.py"), "tag = 'sub'\n").unwrap();
    fs::write(
        sub.join("test_sub.py"),
        "import subpkg, unittest\nclass T(unittest.TestCase):\n    def test_tag(self): self.assertEqual(subpkg.tag, 'sub')\n",
    )
    .unwrap();
    fs::write(
        sub.join("pyproject.toml"),
        r#"
[project]
name = "subpkg"
version = "0.1.0"
requires-python = ">=3.10"
"#,
    )
    .unwrap();
    fs::write(
        sub.join("uv.lock"),
        r#"
version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "subpkg"
version = "0.1.0"
source = { virtual = "." }
"#,
    )
    .unwrap();

    let sub_label = Label::parse("//sub:sub").unwrap();
    let sub_graph = analyze(root, &exec, &sub_label).unwrap();
    let sub_results = exec
        .execute_graph(&demanded_actions(&sub_graph, &sub_label, true))
        .unwrap();
    assert!(sub_results.iter().all(|r| r.success()), "{sub_results:#?}");
    assert_eq!(sub_results.last().unwrap().test_exit_code, Some(0));
}

#[test]
fn declared_uv_workspace_with_members_works_under_root_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("members/a/src/a")).unwrap();
    fs::write(
        root.join("BUILD"),
        r#"python_workspace(
    name = "ws",
    srcs = ["members/a/pyproject.toml", "members/a/src/a/__init__.py", "test_ws.py"],
    test = ["test_ws.py"],
)"#,
    )
    .unwrap();
    fs::write(root.join("members/a/src/a/__init__.py"), "x = 7\n").unwrap();
    fs::write(
        root.join("members/a/pyproject.toml"),
        r#"
[project]
name = "a"
version = "0.1.0"
requires-python = ">=3.10"
"#,
    )
    .unwrap();
    fs::write(
        root.join("pyproject.toml"),
        r#"
[project]
name = "ws"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = ["a"]

[tool.uv.sources]
a = { workspace = true }

[tool.uv.workspace]
members = ["members/*"]
"#,
    )
    .unwrap();
    fs::write(
        root.join("uv.lock"),
        r#"
version = 1
revision = 3
requires-python = ">=3.10"

[manifest]
members = [
    "a",
    "ws",
]

[[package]]
name = "a"
version = "0.1.0"
source = { editable = "members/a" }

[[package]]
name = "ws"
version = "0.1.0"
source = { virtual = "." }
dependencies = [
    { name = "a" },
]

[package.metadata]
requires-dist = [{ name = "a", editable = "members/a" }]
"#,
    )
    .unwrap();
    fs::write(
        root.join("test_ws.py"),
        "import pathlib\nassert pathlib.Path('members/a/src/a/__init__.py').is_file()\n",
    )
    .unwrap();

    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//:ws").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let results = exec
        .execute_graph(&demanded_actions(&graph, &label, true))
        .unwrap();
    assert!(results.iter().all(|r| r.success()), "{results:#?}");
    assert_eq!(results.last().unwrap().test_exit_code, Some(0));
}
