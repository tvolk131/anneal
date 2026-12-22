//! Cross-target and cross-worktree reuse, isolation, and invalidation tests for
//! `python_workspace` locked virtual environments.
//!
//! Verifies that identical `pyproject.toml` + `uv.lock` environments share SHA-256
//! wheel fetches, analysis-time `probe-python`/`plan` queries, and the relocatable
//! `.venv` `local_extraction` tree across differently-named targets and separate
//! worktrees sharing `.anneal/store`, without shared writable state or sandbox leaks.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use anneal_action::Action;
use anneal_analysis::{demanded_actions, ActionGraph, Analyzer};
use anneal_core::{AxisValues, Configuration, Digest, Label, Platform};
use anneal_exec::tree::{decode_manifest, TreeEntryKind};
use anneal_exec::{ActionResult, LocalExecutor};
use anneal_loader::load_closure;
use anneal_rules::builtin_rules;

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
            let names: Vec<_> = actions.iter().map(Action::name).collect();
            panic!("action matching {needle:?} not found in {names:?}");
        })
}

struct CountingWheelServer {
    base_url: String,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CountingWheelServer {
    fn start(files: BTreeMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let requests = Arc::new(AtomicUsize::new(0));
        let req_count = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        req_count.fetch_add(1, Ordering::SeqCst);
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
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn stop(mut self) -> usize {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for CountingWheelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn build_wheel(name: &str, version: &str, init_py: &str) -> (Vec<u8>, String) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pkg = root.join("pkg");
    fs::create_dir_all(pkg.join("src").join(name)).unwrap();
    let wheel_name = format!("{name}-{version}-py3-none-any.whl");
    fs::write(pkg.join("src").join(name).join("__init__.py"), init_py).unwrap();
    fs::write(
        pkg.join("BUILD"),
        format!(
            r#"python_workspace(
    name = "pkg",
    srcs = ["src/{name}/__init__.py"],
    wheel = "{wheel_name}",
    deterministic = True,
)"#
        ),
    )
    .unwrap();
    fs::write(
        pkg.join("pyproject.toml"),
        format!(
            r#"[project]
name = "{name}"
version = "{version}"
requires-python = ">=3.10"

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

fn uv_lock(base_url: &str, wheel_path: &str, version: &str, sha: &str, size: usize) -> String {
    format!(
        r#"version = 1
requires-python = ">=3.10"

[[package]]
name = "svc"
version = "0.1.0"
source = {{ virtual = "." }}
dependencies = [
    {{ name = "greeter" }},
]

[package.metadata]
requires-dist = [
    {{ name = "greeter", specifier = "=={version}" }},
]

[[package]]
name = "greeter"
version = "{version}"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "{base_url}{wheel_path}", hash = "sha256:{sha}", size = {size} }},
]
"#
    )
}

#[test]
fn shared_store_reuses_python_env_across_worktrees_and_targets_with_isolation_and_invalidation() {
    let (v1_bytes, v1_sha) = build_wheel("greeter", "1.0.0", "TAG = 'v1'\n");
    let v1_path = "/packages/greeter-1.0.0-py3-none-any.whl";
    let server_v1 =
        CountingWheelServer::start(BTreeMap::from([(v1_path.to_owned(), v1_bytes.clone())]));

    let wt_a = tempfile::tempdir().unwrap();
    let wt_b = tempfile::tempdir().unwrap();
    let exec_a = LocalExecutor::new(wt_a.path().join(".anneal")).unwrap();
    fs::create_dir(wt_b.path().join(".anneal")).unwrap();
    std::os::unix::fs::symlink(
        exec_a.store().store_root(),
        wt_b.path().join(".anneal/store"),
    )
    .unwrap();
    let exec_b = LocalExecutor::new(wt_b.path().join(".anneal")).unwrap();

    let pyproject = r#"[project]
name = "svc"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = ["greeter==1.0.0"]
"#;
    let lock_v1 = uv_lock(
        &server_v1.base_url,
        v1_path,
        "1.0.0",
        &v1_sha,
        v1_bytes.len(),
    );

    let write_svc = |root: &Path, pkg: &str, target: &str, extra_build: &str| {
        let dir = root.join(pkg);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("pyproject.toml"), pyproject).unwrap();
        fs::write(dir.join("uv.lock"), &lock_v1).unwrap();
        fs::write(dir.join("app.py"), "PREFIX = 'ok'\n").unwrap();
        // Deliberately try to mutate the installed package inside `.venv` during tests.
        fs::write(
            dir.join("test_app.py"),
            r#"import os, pathlib, sys
import app, greeter

assert sys.prefix != sys.base_prefix
assert greeter.TAG == "v1", greeter.TAG
assert app.PREFIX == "ok"

mod = pathlib.Path(greeter.__file__)
try:
    os.chmod(mod, 0o644)
    mod.write_text("TAG = 'corrupted'\n", encoding="utf-8")
except OSError:
    pass
"#,
        )
        .unwrap();
        fs::write(
            dir.join("BUILD"),
            format!(
                r#"python_workspace(
    name = "{target}",
    srcs = ["app.py", "test_app.py"],
    test = ["test_app.py"],
)
{extra_build}"#
            ),
        )
        .unwrap();
    };

    write_svc(wt_a.path(), "svc_a", "api", "");
    write_svc(
        wt_b.path(),
        "svc_b",
        "worker",
        r#"
python_workspace(
    name = "sibling",
    srcs = ["app.py", "test_app.py"],
    venv = "//svc_b:worker[env]",
    test = ["test_app.py"],
)
"#,
    );

    // 1. Cold run in worktree A (`//svc_a:api`) fetches wheel and builds `.venv`.
    let label_a = Label::parse("//svc_a:api").unwrap();
    let graph_a = analyze_with_exec(wt_a.path(), &exec_a, &label_a).unwrap();
    let actions_a = demanded_actions(&graph_a, &label_a, true);
    let results_a = exec_a.execute_graph(&actions_a).unwrap();
    assert!(results_a.iter().all(|r| r.success()), "{results_a:#?}");
    assert_eq!(
        find_result(&actions_a, &results_a, "python_workspace test").test_exit_code,
        Some(0)
    );
    let env_res_a = find_result(&actions_a, &results_a, "python_workspace env");
    assert!(!env_res_a.cache_hit);
    let venv_a = env_res_a.outputs["venv"];

    // Stop the HTTP server: worktree B must do zero network fetches.
    let reqs = server_v1.stop();
    assert_eq!(reqs, 1, "expected exactly 1 wheel download in worktree A");

    // Verify CAS blob immutability and no sandbox paths inside `.venv`.
    let expected_py = b"TAG = 'v1'\n";
    assert_eq!(
        exec_a.cas().get(&Digest::of(expected_py)).unwrap().unwrap(),
        expected_py
    );
    let wt_a_str = wt_a.path().to_string_lossy();
    for entry in decode_manifest(exec_a.cas(), &venv_a).unwrap() {
        if let TreeEntryKind::File { digest, .. } = entry.kind {
            let bytes = exec_a.cas().get(&digest).unwrap().unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(wt_a_str.as_ref()),
                "venv entry {} leaked checkout path",
                entry.path.display()
            );
        }
    }

    // 2. Worktree B (`//svc_b:worker`, DIFFERENT package AND target name!) hits BOTH
    //    the SHA-256 wheel fetch cache AND the `.venv` local_extraction cache.
    let label_b = Label::parse("//svc_b:worker").unwrap();
    let graph_b = analyze_with_exec(wt_b.path(), &exec_b, &label_b).unwrap();
    let actions_b = demanded_actions(&graph_b, &label_b, true);
    let results_b = exec_b.execute_graph(&actions_b).unwrap();
    assert!(results_b.iter().all(|r| r.success()), "{results_b:#?}");
    assert!(
        find_result(&actions_b, &results_b, "python_workspace fetch").cache_hit,
        "worktree B must hit shared SHA-256 wheel fetch cache"
    );
    let env_res_b = find_result(&actions_b, &results_b, "python_workspace env");
    assert!(
        env_res_b.cache_hit,
        "worktree B with a different target name must hit shared .venv cache"
    );
    assert_eq!(env_res_b.outputs["venv"], venv_a);
    assert_eq!(
        find_result(&actions_b, &results_b, "python_workspace test").test_exit_code,
        Some(0)
    );

    // 2b. Sibling target in worktree B using `venv = "//svc_b:worker[env]"` emits
    //     zero duplicate fetch/env actions and hits the same cached `.venv`.
    let sibling = Label::parse("//svc_b:sibling").unwrap();
    let graph_sib = analyze_with_exec(wt_b.path(), &exec_b, &sibling).unwrap();
    let actions_sib = demanded_actions(&graph_sib, &sibling, true);
    assert!(!actions_sib
        .iter()
        .any(|a| a.name().starts_with("python_workspace env //svc_b:sibling")));
    let results_sib = exec_b.execute_graph(&actions_sib).unwrap();
    assert!(results_sib.iter().all(|r| r.success()), "{results_sib:#?}");
    assert!(find_result(&actions_sib, &results_sib, "python_workspace env").cache_hit);
    assert_eq!(
        find_result(&actions_sib, &results_sib, "python_workspace test").test_exit_code,
        Some(0)
    );

    // 3. Editing `.py` source in worktree B reuses cached `.venv` while rerunning check/test.
    fs::write(wt_b.path().join("svc_b/app.py"), "PREFIX = 'edited'\n").unwrap();
    fs::write(
        wt_b.path().join("svc_b/test_app.py"),
        "import app, greeter\nassert app.PREFIX == 'edited' and greeter.TAG == 'v1'\n",
    )
    .unwrap();
    let graph_src = analyze_with_exec(wt_b.path(), &exec_b, &label_b).unwrap();
    let actions_src = demanded_actions(&graph_src, &label_b, true);
    let results_src = exec_b.execute_graph(&actions_src).unwrap();
    assert!(results_src.iter().all(|r| r.success()), "{results_src:#?}");
    assert!(find_result(&actions_src, &results_src, "python_workspace env").cache_hit);
    assert!(!find_result(&actions_src, &results_src, "python_workspace check").cache_hit);
    assert_eq!(
        find_result(&actions_src, &results_src, "python_workspace test").test_exit_code,
        Some(0)
    );

    // 4. Editing `pyproject.toml` invalidates `.venv`, while the unchanged wheel fetch
    //    still hits the CAS cache with no HTTP server running.
    fs::write(
        wt_b.path().join("svc_b/pyproject.toml"),
        format!("{pyproject}description = \"updated\"\n"),
    )
    .unwrap();
    let graph_pkg = analyze_with_exec(wt_b.path(), &exec_b, &label_b).unwrap();
    let actions_pkg = demanded_actions(&graph_pkg, &label_b, true);
    let results_pkg = exec_b.execute_graph(&actions_pkg).unwrap();
    assert!(results_pkg.iter().all(|r| r.success()), "{results_pkg:#?}");
    assert!(find_result(&actions_pkg, &results_pkg, "python_workspace fetch").cache_hit);
    assert!(!find_result(&actions_pkg, &results_pkg, "python_workspace env").cache_hit);

    // 5. Updating `uv.lock` to a new wheel version invalidates fetch and `.venv`.
    let (v2_bytes, v2_sha) = build_wheel("greeter", "2.0.0", "TAG = 'v2'\n");
    let v2_path = "/packages/greeter-2.0.0-py3-none-any.whl";
    let server_v2 =
        CountingWheelServer::start(BTreeMap::from([(v2_path.to_owned(), v2_bytes.clone())]));
    fs::write(
        wt_b.path().join("svc_b/pyproject.toml"),
        pyproject.replace("==1.0.0", "==2.0.0"),
    )
    .unwrap();
    fs::write(
        wt_b.path().join("svc_b/uv.lock"),
        uv_lock(
            &server_v2.base_url,
            v2_path,
            "2.0.0",
            &v2_sha,
            v2_bytes.len(),
        ),
    )
    .unwrap();
    fs::write(
        wt_b.path().join("svc_b/test_app.py"),
        "import greeter\nassert greeter.TAG == 'v2'\n",
    )
    .unwrap();
    let graph_v2 = analyze_with_exec(wt_b.path(), &exec_b, &label_b).unwrap();
    let actions_v2 = demanded_actions(&graph_v2, &label_b, true);
    let results_v2 = exec_b.execute_graph(&actions_v2).unwrap();
    let reqs_v2 = server_v2.stop();
    assert_eq!(reqs_v2, 1);
    assert!(results_v2.iter().all(|r| r.success()), "{results_v2:#?}");
    assert!(!find_result(&actions_v2, &results_v2, "python_workspace fetch").cache_hit);
    let env_v2 = find_result(&actions_v2, &results_v2, "python_workspace env");
    assert!(!env_v2.cache_hit);
    assert_ne!(env_v2.outputs["venv"], venv_a);
    assert_eq!(
        find_result(&actions_v2, &results_v2, "python_workspace test").test_exit_code,
        Some(0)
    );
}
