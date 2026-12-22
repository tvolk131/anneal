//! Exercise the real locked uv path with no ambient venv or wheel cache,
//! including SHA-256-pinned registry wheel fetches, relocatable cached `.venv`
//! reuse across `check`, `generate`, `build`, and `test`, and routed generated
//! data dependencies.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use anneal_action::Action;
use anneal_analysis::{demanded_actions, ActionGraph, Analyzer};
use anneal_core::{AxisValues, Configuration, Digest, Label, Platform};
use anneal_exec::{ActionResult, LocalExecutor};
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

fn analyze_with_exec(
    root: &Path,
    exec: &LocalExecutor,
    label: &Label,
) -> Result<ActionGraph, String> {
    let rules = builtin_rules();
    let graph = load_closure(root, label, &rules).map_err(|e| e.to_string())?;
    let cfg = Configuration::new(Platform::new("host", "host"), AxisValues::default());
    Analyzer::new(&graph, &rules, &cfg, root, exec.cas())
        .with_executor(exec)
        .analyze(label)
        .map_err(|e| e.to_string())
}

fn find_result<'a>(
    actions: &[Action],
    results: &'a [ActionResult],
    needle: &str,
) -> &'a ActionResult {
    actions
        .iter()
        .zip(results.iter())
        .find(|(a, _)| a.name().contains(needle))
        .map(|(_, r)| r)
        .unwrap_or_else(|| {
            let names: Vec<_> = actions.iter().map(|a| a.name()).collect();
            panic!("action matching {needle:?} not found in {names:?}");
        })
}

/// Minimal single-threaded HTTP file server on `127.0.0.1` for testing real
/// SHA-256 fixed-output wheel downloads without external network access.
struct LocalWheelServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalWheelServer {
    fn start(files: BTreeMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if let Some(body) = files.get(path) {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(body);
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for LocalWheelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Build a real wheel using `python_workspace` and return `(bytes, sha256_hex)`.
fn build_real_wheel(
    name: &str,
    version: &str,
    init_py: &str,
    main_py: Option<&str>,
    script_entry: Option<(&str, &str)>,
) -> (Vec<u8>, String) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pkg = root.join("pkg");
    fs::create_dir_all(pkg.join("src").join(name)).unwrap();
    let wheel_name = format!("{name}-{version}-py3-none-any.whl");
    let mut srcs = vec![format!("\"src/{name}/__init__.py\"")];
    fs::write(pkg.join("src").join(name).join("__init__.py"), init_py).unwrap();
    if let Some(code) = main_py {
        fs::write(pkg.join("src").join(name).join("__main__.py"), code).unwrap();
        srcs.push(format!("\"src/{name}/__main__.py\""));
    }
    fs::write(
        pkg.join("BUILD"),
        format!(
            r#"python_workspace(
    name = "pkg",
    srcs = [{}],
    wheel = "{wheel_name}",
    deterministic = True,
)"#,
            srcs.join(", ")
        ),
    )
    .unwrap();
    let scripts_toml = match script_entry {
        Some((cmd, target)) => format!("\n[project.scripts]\n{cmd} = \"{target}\"\n"),
        None => String::new(),
    };
    fs::write(
        pkg.join("pyproject.toml"),
        format!(
            r#"[project]
name = "{name}"
version = "{version}"
requires-python = ">=3.10"
{scripts_toml}
[build-system]
requires = ["uv_build>=0.9,<0.12"]
build-backend = "uv_build"
"#
        ),
    )
    .unwrap();
    fs::write(
        pkg.join("uv.lock"),
        format!(
            r#"version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "{name}"
version = "{version}"
source = {{ editable = "." }}
"#
        ),
    )
    .unwrap();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//pkg:pkg").unwrap();
    let graph = analyze_with_exec(root, &exec, &label).unwrap();
    let actions = demanded_actions(&graph, &label, false);
    let results = exec.execute_graph(&actions).unwrap();
    assert!(results.iter().all(|r| r.success()), "{results:#?}");
    let digest = find_result(&actions, &results, "python_workspace build").outputs["wheel"];
    let bytes = exec.cas().get(&digest).unwrap().unwrap();
    let sha = Digest::of(&bytes).to_hex();
    (bytes, sha)
}

#[test]
fn offline_check_test_and_reproducible_wheel() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//lib:lib").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let env_label = Label::parse("//lib:lib[env]").unwrap();
    let check = Label::parse("//lib:lib[check]").unwrap();
    assert_eq!(demanded_actions(&graph, &env_label, false).len(), 1);
    assert_eq!(demanded_actions(&graph, &check, false).len(), 2);
    assert_eq!(demanded_actions(&graph, &label, false).len(), 3);
    let actions = demanded_actions(&graph, &label, true);
    assert_eq!(actions.len(), 4);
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
    assert_eq!(
        find_result(&actions, &first, "python_workspace test").test_exit_code,
        Some(0),
        "{first:#?}"
    );
    let wheel = find_result(&actions, &first, "python_workspace build").outputs["wheel"];
    assert!(exec.cas().get(&wheel).unwrap().unwrap().starts_with(b"PK"));
    let warm = exec.execute_graph(&actions).unwrap();
    assert!(find_result(&actions, &warm, "python_workspace env").cache_hit);
    assert!(find_result(&actions, &warm, "python_workspace check").cache_hit);
    assert!(find_result(&actions, &warm, "python_workspace build").cache_hit);
    assert!(!find_result(&actions, &warm, "python_workspace test").cache_hit);

    let cold = LocalExecutor::new(root.join("cold")).unwrap();
    let graph = analyze(root, &cold, &label).unwrap();
    let cold_actions = demanded_actions(&graph, &label, false);
    let rebuilt = cold.execute_graph(&cold_actions).unwrap();
    let rebuilt_wheel = find_result(&cold_actions, &rebuilt, "python_workspace build");
    assert!(!rebuilt_wheel.cache_hit);
    assert_eq!(rebuilt_wheel.outputs["wheel"], wheel);
    assert!(!root.join("lib/.venv").exists());

    // Editing a `.py` file must reuse the cached `.venv` while rerunning check/build/test.
    fs::write(root.join("lib/src/demo/__init__.py"), "value = 41\n").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let changed_actions = demanded_actions(&graph, &label, true);
    let changed = exec.execute_graph(&changed_actions).unwrap();
    assert!(find_result(&changed_actions, &changed, "python_workspace env").cache_hit);
    assert!(!find_result(&changed_actions, &changed, "python_workspace check").cache_hit);
    assert_ne!(
        find_result(&changed_actions, &changed, "python_workspace build").outputs["wheel"],
        wheel
    );
    assert_eq!(
        find_result(&changed_actions, &changed, "python_workspace test").test_exit_code,
        Some(1)
    );
}

#[test]
fn routed_wheel_is_installed_and_missing_wheel_fails_closed() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let lib = Label::parse("//lib:lib").unwrap();
    let graph = analyze(root, &exec, &lib).unwrap();
    let lib_actions = demanded_actions(&graph, &lib, false);
    let built = exec.execute_graph(&lib_actions).unwrap();
    assert!(built.iter().all(|r| r.success()), "{built:#?}");
    let hash =
        find_result(&lib_actions, &built, "python_workspace build").outputs["wheel"].to_hex();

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
    let app_actions = demanded_actions(&graph, &label, true);
    let results = exec.execute_graph(&app_actions).unwrap();
    assert!(results.iter().all(|r| r.success()), "{results:#?}");
    assert_eq!(
        find_result(&app_actions, &results, "python_workspace test").test_exit_code,
        Some(0)
    );

    let lock = app.join("uv.lock");
    let original = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, original.replace(&hash, &"0".repeat(64))).unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let bad_actions = demanded_actions(&graph, &label, false);
    let results = exec.execute_graph(&bad_actions).unwrap();
    let env_res = find_result(&bad_actions, &results, "python_workspace env //app:app");
    assert!(
        env_res
            .failure_output
            .as_deref()
            .unwrap()
            .contains("Hash mismatch"),
        "{results:#?}"
    );
    assert!(
        find_result(&bad_actions, &results, "python_workspace check //app:app")
            .skipped_dependency
            .is_some()
    );

    fs::write(&lock, original).unwrap();
    fs::write(
        app.join("BUILD"),
        "python_workspace(name = \"app\", srcs = [\"smoke.py\"])",
    )
    .unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let missing_actions = demanded_actions(&graph, &label, false);
    let results = exec.execute_graph(&missing_actions).unwrap();
    assert!(
        !find_result(&missing_actions, &results, "python_workspace env //app:app").success(),
        "{results:#?}"
    );
}

#[test]
fn invalid_python_and_stale_locks_stop_the_build() {
    let tmp = fixture();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//lib:lib").unwrap();

    fs::write(root.join("lib/test_demo.py"), "def broken(\n").unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let actions = demanded_actions(&graph, &label, true);
    let results = exec.execute_graph(&actions).unwrap();
    let check_res = find_result(&actions, &results, "python_workspace check");
    assert!(!check_res.success(), "{results:#?}");
    assert!(check_res
        .failure_output
        .as_deref()
        .unwrap()
        .contains("SyntaxError"));
    assert!(find_result(&actions, &results, "python_workspace build")
        .skipped_dependency
        .is_some());
    assert!(find_result(&actions, &results, "python_workspace test")
        .skipped_dependency
        .is_some());

    fs::write(root.join("lib/test_demo.py"), "").unwrap();
    let lock = root.join("lib/uv.lock");
    fs::write(
        &lock,
        fs::read_to_string(&lock).unwrap().replace("1.0.0", "0.1.0"),
    )
    .unwrap();
    let graph = analyze(root, &exec, &label).unwrap();
    let actions = demanded_actions(&graph, &label, true);
    let results = exec.execute_graph(&actions).unwrap();
    let env_res = find_result(&actions, &results, "python_workspace env");
    assert!(!env_res.success(), "{results:#?}");
    assert!(env_res.failure_output.as_deref().unwrap().contains("lock"));
    assert!(find_result(&actions, &results, "python_workspace check")
        .skipped_dependency
        .is_some());
    assert!(find_result(&actions, &results, "python_workspace build")
        .skipped_dependency
        .is_some());
    assert!(find_result(&actions, &results, "python_workspace test")
        .skipped_dependency
        .is_some());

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
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], generate = [])"#.to_owned(),
            "Python arguments",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], generate = ["-c", "pass"])"#
                .to_owned(),
            "at least one output",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], outs = ["out.json"])"#
                .to_owned(),
            "require `generate`",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], wheel = "demo-1.0.0-py3-none-any.whl", generate = ["-c", "pass"], outs = ["out.json"])"#
                .to_owned(),
            "cannot set both `wheel` and `generate`",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], generate = ["-c", "pass"], outs = [".venv/bad.txt"])"#
                .to_owned(),
            "reserved directory",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], generate = ["-c", "pass"], outs = ["test_demo.py"])"#
                .to_owned(),
            "collides with an input",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], generate = ["-c", "pass"], outs = ["gen/a.json"], out_dirs = ["gen"])"#
                .to_owned(),
            "overlapping output",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], env = {"UV_OFFLINE": "0"})"#
                .to_owned(),
            "reserved isolation variable",
        ),
        (
            r#"python_workspace(name = "lib", srcs = ["test_demo.py"], env = {"PYTHONPATH": "/tmp"})"#
                .to_owned(),
            "reserved isolation variable",
        ),
    ] {
        fs::write(root.join("lib/BUILD"), build).unwrap();
        let error = analyze(root, &exec, &label).err().unwrap();
        assert!(error.contains(message), "expected {message:?} in {error}");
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
    // This test exercises ancestor discovery with a compatible interpreter.
    fs::write(root.join(".python-version"), "3\n").unwrap();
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
    assert_eq!(
        find_result(&actions, &results, "python_workspace test").test_exit_code,
        Some(0),
        "{results:#?}"
    );
    let wheel = find_result(&actions, &results, "python_workspace build").outputs["wheel"];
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
    let sub_actions = demanded_actions(&sub_graph, &sub_label, true);
    let sub_results = exec.execute_graph(&sub_actions).unwrap();
    assert!(sub_results.iter().all(|r| r.success()), "{sub_results:#?}");
    assert_eq!(
        find_result(&sub_actions, &sub_results, "python_workspace test").test_exit_code,
        Some(0)
    );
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
    let actions = demanded_actions(&graph, &label, true);
    let results = exec.execute_graph(&actions).unwrap();
    assert!(results.iter().all(|r| r.success()), "{results:#?}");
    assert_eq!(
        find_result(&actions, &results, "python_workspace test").test_exit_code,
        Some(0)
    );
}

#[test]
fn registry_wheels_generate_data_deps_and_cached_env_reuse() {
    let (greeter_bytes, greeter_sha) = build_real_wheel(
        "greeter",
        "1.0.0",
        "def greet(who, env):\n    return f'hello {who} [{env}]'\n\ndef cli():\n    import sys\n    print(greet(sys.argv[1], 'cli'))\n",
        None,
        Some(("greeter-cli", "greeter:cli")),
    );
    let (runner_bytes, runner_sha) = build_real_wheel(
        "minipytest",
        "0.2.0",
        "",
        Some("import importlib, sys\n\nmod = importlib.import_module(sys.argv[1])\nran = 0\nfor name in sorted(dir(mod)):\n    if name.startswith('test_'):\n        getattr(mod, name)()\n        ran += 1\nassert ran > 0\nprint(f'{ran} passed')\n"),
        None,
    );
    let greeter_path = "/packages/greeter-1.0.0-py3-none-any.whl";
    let runner_path = "/packages/minipytest-0.2.0-py3-none-any.whl";
    let server = LocalWheelServer::start(BTreeMap::from([
        (greeter_path.to_owned(), greeter_bytes.clone()),
        (runner_path.to_owned(), runner_bytes.clone()),
    ]));

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Upstream generated data dependency (mirrors `//spec:py_constants` in FastAPI).
    fs::create_dir_all(root.join("spec")).unwrap();
    fs::write(root.join("spec/value.txt"), "world-v1").unwrap();
    fs::write(
        root.join("spec/BUILD"),
        r#"genrule(
    name = "py_constants",
    srcs = ["value.txt"],
    outs = ["generated_constants.py"],
    cmd = "printf 'TARGET = \"%s\"\\n' \"$(cat value.txt)\" > generated_constants.py",
    deterministic = True,
)"#,
    )
    .unwrap();

    // Python backend package with locked registry deps, a `generate` target, and
    // a sibling test target that shares the cached `.venv`.
    let backend = root.join("backend");
    fs::create_dir_all(backend.join("app/core")).unwrap();
    fs::write(backend.join("app/__init__.py"), "").unwrap();
    fs::write(backend.join("app/core/__init__.py"), "").unwrap();
    fs::write(
        backend.join("app/main.py"),
        r#"import json, os
import greeter
from app.core.generated_constants import TARGET

def build_schema():
    return {
        "greeting": greeter.greet(TARGET, os.environ["APP_ENV"]),
        "target": TARGET,
    }
"#,
    )
    .unwrap();
    fs::write(
        backend.join("export_schema.py"),
        r#"import json
from pathlib import Path
from app.main import build_schema

data = build_schema()
Path("schema.json").write_text(json.dumps(data, sort_keys=True) + "\n", encoding="utf-8")
out_dir = Path("bundle")
out_dir.mkdir(parents=True, exist_ok=True)
(out_dir / "summary.txt").write_text(data["greeting"] + "\n", encoding="utf-8")
"#,
    )
    .unwrap();
    fs::write(
        backend.join("test_backend.py"),
        r#"import json, os, shutil, subprocess, sys
from pathlib import Path
from app.main import build_schema

def test_schema_and_relocatable_venv():
    assert sys.prefix != sys.base_prefix
    assert build_schema()["greeting"] == "hello world-v1 [test]"
    # Verify generated default outputs from sibling `//backend:openapi` were routed in.
    routed_schema = json.loads(Path("generated/schema.json").read_text(encoding="utf-8"))
    assert routed_schema["greeting"] == "hello world-v1 [production]"
    routed_summary = Path("generated/bundle/summary.txt").read_text(encoding="utf-8").strip()
    assert routed_summary == "hello world-v1 [production]"
    # Verify relocatable console script in `.venv/bin` executes cleanly.
    cli = shutil.which("greeter-cli")
    assert cli is not None
    out = subprocess.check_output([cli, "sandbox"], text=True).strip()
    assert out == "hello sandbox [cli]"
"#,
    )
    .unwrap();
    fs::write(
        backend.join("pyproject.toml"),
        r#"[project]
name = "backend"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = ["greeter==1.0.0"]

[tool.uv]
dev-dependencies = ["minipytest==0.2.0"]
"#,
    )
    .unwrap();
    let greeter_size = greeter_bytes.len();
    let runner_size = runner_bytes.len();
    fs::write(
        backend.join("uv.lock"),
        format!(
            r#"version = 1
requires-python = ">=3.10"

[[package]]
name = "backend"
version = "0.1.0"
source = {{ virtual = "." }}
dependencies = [
    {{ name = "greeter" }},
]

[package.dev-dependencies]
dev = [
    {{ name = "minipytest" }},
]

[package.metadata]
requires-dist = [
    {{ name = "greeter", specifier = "==1.0.0" }},
]

[package.metadata.requires-dev]
dev = [
    {{ name = "minipytest", specifier = "==0.2.0" }},
]

[[package]]
name = "greeter"
version = "1.0.0"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "{base}{greeter_path}", hash = "sha256:{greeter_sha}", size = {greeter_size} }},
]

[[package]]
name = "minipytest"
version = "0.2.0"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "{base}{runner_path}", hash = "sha256:{runner_sha}", size = {runner_size} }},
]
"#,
            base = server.base_url,
        ),
    )
    .unwrap();
    fs::write(
        backend.join("BUILD"),
        r#"BACKEND_SRCS = [
    "app/__init__.py",
    "app/core/__init__.py",
    "app/main.py",
]

python_workspace(
    name = "openapi",
    srcs = BACKEND_SRCS + ["export_schema.py"],
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
    },
    generate = ["export_schema.py"],
    outs = ["schema.json"],
    out_dirs = ["bundle"],
    env = {"APP_ENV": "production"},
    deterministic = True,
)

python_workspace(
    name = "tests",
    srcs = BACKEND_SRCS + ["test_backend.py"],
    venv = "//backend:openapi[env]",
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
        "//backend:openapi": "generated",
    },
    test = ["-m", "minipytest", "test_backend"],
    env = {"APP_ENV": "test"},
)

python_workspace(
    name = "standalone",
    srcs = BACKEND_SRCS,
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
    },
)"#,
    )
    .unwrap();

    // Downstream non-Python consumer verifying default outputs of `generate`.
    fs::create_dir_all(root.join("consumer")).unwrap();
    fs::write(
        root.join("consumer/BUILD"),
        r#"genrule(
    name = "check_schema",
    deps = {"//backend:openapi": "in"},
    outs = ["verified.txt"],
    cmd = "cat in/bundle/summary.txt > verified.txt",
    deterministic = True,
)"#,
    )
    .unwrap();

    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    // 1. Build `//backend:openapi` and verify FOD fetches + offline sandbox actions.
    let gen_label = Label::parse("//backend:openapi").unwrap();
    let gen_graph = analyze_with_exec(root, &exec, &gen_label).unwrap();
    let gen_actions = demanded_actions(&gen_graph, &gen_label, false);
    let fetch_count = gen_actions
        .iter()
        .filter(|a| a.name().starts_with("python_workspace fetch "))
        .count();
    assert_eq!(fetch_count, 2, "expected 2 FOD wheel fetches");
    for action in &gen_actions {
        if action.name().starts_with("python_workspace fetch ") {
            assert!(action.allows_network());
            assert!(action.fetch_url().is_some());
        } else {
            assert!(
                !action.allows_network(),
                "action {} must be offline",
                action.name()
            );
            if action.name().starts_with("python_workspace ") {
                assert_eq!(action.env()["UV_OFFLINE"], "1");
            }
        }
    }
    let gen_results = exec.execute_graph(&gen_actions).unwrap();
    assert!(gen_results.iter().all(|r| r.success()), "{gen_results:#?}");
    let schema_digest =
        find_result(&gen_actions, &gen_results, "python_workspace generate").outputs["schema.json"];
    let schema_text = String::from_utf8(exec.cas().get(&schema_digest).unwrap().unwrap()).unwrap();
    assert!(
        schema_text.contains("hello world-v1 [production]"),
        "{schema_text}"
    );

    // 2. Run sibling `//backend:tests`: reusing `venv = "//backend:openapi[env]"`
    //    emits zero duplicate fetch/env actions and hits the cached `.venv`!
    let test_label = Label::parse("//backend:tests").unwrap();
    let test_graph = analyze_with_exec(root, &exec, &test_label).unwrap();
    let test_actions = demanded_actions(&test_graph, &test_label, true);
    assert!(
        !test_actions
            .iter()
            .any(|a| a.name().starts_with("python_workspace env //backend:tests")),
        "target using `venv` should reuse upstream env action instead of creating a new one"
    );
    let test_results = exec.execute_graph(&test_actions).unwrap();
    assert!(
        test_results.iter().all(|r| r.success()),
        "{test_results:#?}"
    );
    assert!(
        find_result(
            &test_actions,
            &test_results,
            "python_workspace env //backend:openapi"
        )
        .cache_hit,
        "shared relocatable .venv should be a cache hit for sibling test target"
    );
    let test_res = find_result(
        &test_actions,
        &test_results,
        "python_workspace test //backend:tests",
    );
    let test_log = test_res
        .outputs
        .get("results.txt")
        .and_then(|d| exec.cas().get(d).ok().flatten())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    assert_eq!(test_res.test_exit_code, Some(0), "test log:\n{test_log}");

    // 2b. A standalone sibling target in the same package without `venv` also
    //     analyzes and executes cleanly with zero output path collisions.
    let standalone_label = Label::parse("//backend:standalone").unwrap();
    let standalone_graph = analyze_with_exec(root, &exec, &standalone_label).unwrap();
    let standalone_actions = demanded_actions(&standalone_graph, &standalone_label, false);
    let standalone_results = exec.execute_graph(&standalone_actions).unwrap();
    assert!(
        standalone_results.iter().all(|r| r.success()),
        "{standalone_results:#?}"
    );

    // 3. Downstream genrule consumes `//backend:openapi`'s default outputs.
    let cons_label = Label::parse("//consumer:check_schema").unwrap();
    let cons_graph = analyze_with_exec(root, &exec, &cons_label).unwrap();
    let cons_actions = demanded_actions(&cons_graph, &cons_label, false);
    let cons_results = exec.execute_graph(&cons_actions).unwrap();
    assert!(
        cons_results.iter().all(|r| r.success()),
        "{cons_results:#?}"
    );
    let verified = find_result(
        &cons_actions,
        &cons_results,
        "genrule //consumer:check_schema",
    )
    .outputs["verified.txt"];
    assert_eq!(
        String::from_utf8(exec.cas().get(&verified).unwrap().unwrap()).unwrap(),
        "hello world-v1 [production]\n"
    );

    // 4. Editing the upstream generated data dependency invalidates generate,
    //    NOT the cached `.venv`!
    fs::write(root.join("spec/value.txt"), "world-v2").unwrap();
    let gen_graph2 = analyze_with_exec(root, &exec, &gen_label).unwrap();
    let gen_actions2 = demanded_actions(&gen_graph2, &gen_label, false);
    let gen_results2 = exec.execute_graph(&gen_actions2).unwrap();
    assert!(
        gen_results2.iter().all(|r| r.success()),
        "{gen_results2:#?}"
    );
    assert!(
        find_result(
            &gen_actions2,
            &gen_results2,
            "python_workspace env //backend:openapi"
        )
        .cache_hit,
        "editing generated data dependency must not rebuild .venv"
    );
    let schema_digest2 = find_result(&gen_actions2, &gen_results2, "python_workspace generate")
        .outputs["schema.json"];
    assert_ne!(schema_digest2, schema_digest);
    let schema_text2 =
        String::from_utf8(exec.cas().get(&schema_digest2).unwrap().unwrap()).unwrap();
    assert!(
        schema_text2.contains("hello world-v2 [production]"),
        "{schema_text2}"
    );
}

#[test]
fn registry_wheel_hash_mismatch_fails_closed() {
    let (wheel_bytes, _real_sha) = build_real_wheel("pinnedpkg", "1.0.0", "X = 1\n", None, None);
    let wheel_path = "/packages/pinnedpkg-1.0.0-py3-none-any.whl";
    let server = LocalWheelServer::start(BTreeMap::from([(
        wheel_path.to_owned(),
        wheel_bytes.clone(),
    )]));

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let app = root.join("app");
    fs::create_dir(&app).unwrap();
    fs::write(
        app.join("BUILD"),
        r#"python_workspace(name = "app", srcs = ["main.py"])"#,
    )
    .unwrap();
    fs::write(app.join("main.py"), "import pinnedpkg\n").unwrap();
    fs::write(
        app.join("pyproject.toml"),
        r#"[project]
name = "app"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = ["pinnedpkg==1.0.0"]
"#,
    )
    .unwrap();
    let wrong_sha = "0".repeat(64);
    fs::write(
        app.join("uv.lock"),
        format!(
            r#"version = 1
requires-python = ">=3.10"

[[package]]
name = "app"
version = "0.1.0"
source = {{ virtual = "." }}
dependencies = [{{ name = "pinnedpkg" }}]

[package.metadata]
requires-dist = [{{ name = "pinnedpkg", specifier = "==1.0.0" }}]

[[package]]
name = "pinnedpkg"
version = "1.0.0"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "{}{wheel_path}", hash = "sha256:{wrong_sha}", size = {} }},
]
"#,
            server.base_url,
            wheel_bytes.len()
        ),
    )
    .unwrap();

    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//app:app").unwrap();
    let graph = analyze_with_exec(root, &exec, &label).unwrap();
    let actions = demanded_actions(&graph, &label, false);
    let err = exec.execute_graph(&actions).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("mismatch") || msg.contains("fixed-output") || msg.contains(&wrong_sha[..8]),
        "{msg}"
    );
}

#[test]
fn unsupported_git_and_missing_binary_wheel_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let app = root.join("app");
    fs::create_dir(&app).unwrap();
    fs::write(
        app.join("BUILD"),
        r#"python_workspace(name = "app", srcs = ["main.py"])"#,
    )
    .unwrap();
    fs::write(app.join("main.py"), "pass\n").unwrap();
    fs::write(
        app.join("pyproject.toml"),
        r#"[project]
name = "app"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = ["onlywin==1.0.0"]
"#,
    )
    .unwrap();
    let sha = "a".repeat(64);
    fs::write(
        app.join("uv.lock"),
        format!(
            r#"version = 1
requires-python = ">=3.10"

[[package]]
name = "app"
version = "0.1.0"
source = {{ virtual = "." }}
dependencies = [{{ name = "onlywin" }}]

[package.metadata]
requires-dist = [{{ name = "onlywin", specifier = "==1.0.0" }}]

[[package]]
name = "onlywin"
version = "1.0.0"
source = {{ registry = "https://pypi.org/simple" }}
sdist = {{ url = "https://example.invalid/onlywin-1.0.0.tar.gz", hash = "sha256:{sha}", size = 100 }}
wheels = [
    {{ url = "https://example.invalid/onlywin-1.0.0-cp310-cp310-win32.whl", hash = "sha256:{sha}", size = 100 }},
]
"#
        ),
    )
    .unwrap();

    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//app:app").unwrap();
    let err = analyze_with_exec(root, &exec, &label).err().unwrap();
    assert!(
        err.contains("--no-build")
            || err.contains("no binary distribution")
            || err.contains("no compatible wheel"),
        "{err}"
    );
}
