//! End-to-end tests for `service(...)` targets, nested service graphs,
//! readiness/health probes, service log surfacing, timeouts/cleanup, private
//! per-test state, Cargo `[bin:...]` executables, `python_workspace` services,
//! and fail-closed network isolation (no host network fallback).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use anneal_action::LocalIpc;
use anneal_core::{AxisValues, Configuration, Label, Platform};
#[cfg(target_os = "macos")]
use anneal_exec::SandboxError;
use anneal_exec::{ExecError, Executor, LocalExecutor, TEST_RESULT_OUTPUT};
use anneal_rules::{
    Alias, AttrValue, Attrs, CargoWorkspace, CommandTest, FileGroup, PythonWorkspace, ResolvedDep,
    Rule, Service, TestContext,
};

fn host_config() -> Configuration {
    Configuration::new(Platform::new("host", "host"), AxisValues::default())
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    exec: LocalExecutor,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            exec,
        }
    }

    fn pkg(&self, name: &str) -> PathBuf {
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(&self, pkg: &str, rel: &str, contents: &str) {
        let path = self.pkg(pkg).join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    fn test_log(&self, result: &anneal_exec::ActionResult) -> String {
        let digest = result
            .outputs
            .get(TEST_RESULT_OUTPUT)
            .expect("test action must emit results.txt");
        let bytes = self.exec.cas().get(digest).unwrap().unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn dict(pairs: impl IntoIterator<Item = (&'static str, AttrValue)>) -> AttrValue {
    let mut map = BTreeMap::new();
    for (k, v) in pairs {
        map.insert(k.to_owned(), v);
    }
    AttrValue::Dict(map)
}

fn s(val: &str) -> AttrValue {
    AttrValue::String(val.to_owned())
}

/// Simple Unix-socket HTTP KV "database" server storing state strictly in
/// `$ANNEAL_SERVICE_STATE_DIR/kv.json`.
const DB_SERVER_PY: &str = r#"
import http.server, json, os, socketserver, sys
from pathlib import Path

sock_path = os.environ["ANNEAL_SERVICE_SOCK"]
state_file = Path(os.environ["ANNEAL_SERVICE_STATE_DIR"]) / "kv.json"
if not state_file.exists():
    state_file.write_text("{}", encoding="utf-8")

print(f"db-boot sock={sock_path} state={state_file}", flush=True)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        sys.stderr.write("db-req: " + (fmt % args) + "\n")
        sys.stderr.flush()

    def do_GET(self):
        if self.path == "/health":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"db-ok")
            return
        if self.path.startswith("/kv/"):
            key = self.path[4:]
            data = json.loads(state_file.read_text(encoding="utf-8"))
            val = data.get(key)
            if val is None:
                self.send_response(404)
                self.end_headers()
                self.wfile.write(b"missing")
            else:
                self.send_response(200)
                self.end_headers()
                self.wfile.write(val.encode("utf-8"))
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        if self.path.startswith("/kv/"):
            key = self.path[4:]
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length).decode("utf-8")
            data = json.loads(state_file.read_text(encoding="utf-8"))
            data[key] = body
            state_file.write_text(json.dumps(data), encoding="utf-8")
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"stored")
            return
        self.send_response(404)
        self.end_headers()

class UnixServer(socketserver.UnixStreamServer):
    allow_reuse_address = True

if os.path.exists(sock_path):
    os.unlink(sock_path)
with UnixServer(sock_path, Handler) as srv:
    srv.serve_forever()
"#;

/// API server depending on the `db` service over `DB_SOCK`. Fails immediately at
/// startup if `db` is not already reachable, proving topological startup order.
const API_SERVER_PY: &str = r#"
import http.client, http.server, os, socket, socketserver, sys

db_sock = os.environ["DB_SOCK"]
api_sock = os.environ["ANNEAL_SERVICE_SOCK"]

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=2.0)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(self.timeout)
        s.connect(self._path)
        self.sock = s

def db_call(method, path, body=None):
    c = UnixHTTP(db_sock)
    try:
        headers = {"Content-Length": str(len(body))} if body is not None else {}
        c.request(method, path, body=body, headers=headers)
        r = c.getresponse()
        return r.status, r.read().decode("utf-8")
    finally:
        c.close()

# Verify upstream DB is already ready before API binds its own socket.
st, body = db_call("GET", "/health")
if st != 200 or body != "db-ok":
    sys.stderr.write(f"upstream db not ready: {st} {body!r}\n")
    sys.exit(2)
print("api-boot upstream-db=ready", flush=True)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        sys.stderr.write("api-req: " + (fmt % args) + "\n")
        sys.stderr.flush()

    def do_GET(self):
        if self.path == "/ready":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"api-ready")
            return
        if self.path.startswith("/item/"):
            key = self.path[6:]
            st, val = db_call("GET", f"/kv/{key}")
            self.send_response(st)
            self.end_headers()
            self.wfile.write(val.encode("utf-8"))
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        if self.path.startswith("/item/"):
            key = self.path[6:]
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            st, val = db_call("POST", f"/kv/{key}", body=body)
            self.send_response(st)
            self.end_headers()
            self.wfile.write(val.encode("utf-8"))
            return
        self.send_response(404)
        self.end_headers()

class UnixServer(socketserver.UnixStreamServer):
    allow_reuse_address = True

if os.path.exists(api_sock):
    os.unlink(api_sock)
with UnixServer(api_sock, Handler) as srv:
    srv.serve_forever()
"#;

#[test]
fn nested_service_graph_runs_uncached_with_private_per_test_state_and_clean_teardown() {
    let fx = Fixture::new();
    fx.write("db", "db_server.py", DB_SERVER_PY);
    fx.write("api", "api_server.py", API_SERVER_PY);
    fx.write(
        "e2e",
        "check_e2e.py",
        r#"
import http.client, os, socket, sys

assert os.environ["ANNEAL_SERVICES"] == "db,api", os.environ["ANNEAL_SERVICES"]
assert os.environ["API_ENDPOINT"] == os.environ["ANNEAL_SERVICE_API_SOCK"]
api_sock = os.environ["ANNEAL_SERVICE_API_SOCK"]
print("PIDS:", os.environ["ANNEAL_SERVICE_DB_PID"], os.environ["ANNEAL_SERVICE_API_PID"])

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=2.0)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(self.timeout)
        s.connect(self._path)
        self.sock = s

def call(method, path, body=None):
    c = UnixHTTP(api_sock)
    try:
        headers = {"Content-Length": str(len(body))} if body is not None else {}
        c.request(method, path, body=body, headers=headers)
        r = c.getresponse()
        return r.status, r.read().decode("utf-8")
    finally:
        c.close()

# Fresh private state on every run: key must not exist yet.
st, _ = call("GET", "/item/greeting")
assert st == 404, f"expected clean private state (404), got {st}"

st, body = call("POST", "/item/greeting", b"hello-anneal")
assert st == 200 and body == "stored", (st, body)

st, body = call("GET", "/item/greeting")
assert st == 200 and body == "hello-anneal", (st, body)

# Verify TCP loopback is still blocked in unix-socket mode.
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    s.close()
    # On Linux bwrap --unshare-net, private lo is inside the isolated netns;
    # on macOS Seatbelt, TCP bind must fail with EPERM.
    if sys.platform == "darwin":
        raise AssertionError("macOS unix-socket service sandbox unexpectedly allowed TCP bind")
except OSError:
    pass

print("E2E_OK")
"#,
    );

    let cfg = host_config();
    let tc = TestContext::new();

    // 1. Analyze `//db:db`
    let db_label = Label::parse("//db:db").unwrap();
    let db_attrs = Attrs::builder()
        .strings("srcs", ["db_server.py"])
        .strings("toolchains", ["python"])
        .string("cmd", "python3 -u db_server.py")
        .value(
            "export_env",
            dict([("DB_SOCK", s("${ANNEAL_SERVICE_SOCK}"))]),
        )
        .value(
            "readiness",
            dict([
                ("kind", s("http")),
                ("path", s("/health")),
                ("expect_body", s("db-ok")),
            ]),
        )
        .build();
    let db_dir = fx.pkg("db");
    let db_ctx = tc.context(
        db_label.clone(),
        &db_attrs,
        &cfg,
        &db_dir,
        fx.exec.cas(),
        &[],
    );
    let db_analysis = Service.analyze(&db_ctx).unwrap();
    assert!(db_analysis.actions.is_empty());
    assert!(db_analysis.providers.service.is_some());

    // 2. Analyze `//api:api` depending on `//db:db` (via an `alias` to test forwarding too!)
    let db_alias_label = Label::parse("//db:primary").unwrap();
    let alias_attrs = Attrs::builder().label("actual", db_label.clone()).build();
    let alias_deps = [ResolvedDep {
        label: db_label.clone(),
        providers: db_analysis.providers.clone(),
    }];
    let alias_ctx = tc.context(
        db_alias_label.clone(),
        &alias_attrs,
        &cfg,
        &db_dir,
        fx.exec.cas(),
        &alias_deps,
    );
    let alias_analysis = Alias.analyze(&alias_ctx).unwrap();
    assert!(alias_analysis.providers.service.is_some());

    let api_label = Label::parse("//api:api").unwrap();
    let api_attrs = Attrs::builder()
        .strings("srcs", ["api_server.py"])
        .strings("toolchains", ["python"])
        .string("cmd", "python3 -u api_server.py")
        .value(
            "services",
            AttrValue::LabelList(vec![db_alias_label.clone()]),
        )
        .value(
            "readiness",
            dict([
                ("kind", s("http")),
                ("path", s("/ready")),
                ("status", AttrValue::Int(200)),
                ("expect_body", s("api-ready")),
            ]),
        )
        .build();
    let api_deps = [ResolvedDep {
        label: db_alias_label,
        providers: alias_analysis.providers.clone(),
    }];
    let api_dir = fx.pkg("api");
    let api_ctx = tc.context(
        api_label.clone(),
        &api_attrs,
        &cfg,
        &api_dir,
        fx.exec.cas(),
        &api_deps,
    );
    let api_analysis = Service.analyze(&api_ctx).unwrap();

    // 3. Analyze `//e2e:e2e` depending on `//api:api`
    let e2e_label = Label::parse("//e2e:e2e").unwrap();
    let e2e_attrs = Attrs::builder()
        .strings("srcs", ["check_e2e.py"])
        .strings("toolchains", ["python"])
        .value("services", AttrValue::LabelList(vec![api_label.clone()]))
        .value(
            "env",
            dict([("API_ENDPOINT", s("${ANNEAL_SERVICE_API_SOCK}"))]),
        )
        .string("cmd", "python3 check_e2e.py")
        .build();
    let e2e_deps = [ResolvedDep {
        label: api_label,
        providers: api_analysis.providers.clone(),
    }];
    let e2e_dir = fx.pkg("e2e");
    let e2e_ctx = tc.context(
        e2e_label,
        &e2e_attrs,
        &cfg,
        &e2e_dir,
        fx.exec.cas(),
        &e2e_deps,
    );
    let e2e_analysis = CommandTest.analyze(&e2e_ctx).unwrap();
    assert_eq!(e2e_analysis.actions.len(), 1);
    let action = &e2e_analysis.actions[0];
    assert_eq!(action.local_ipc(), LocalIpc::UnixSockets);
    assert!(!action.allows_network());
    assert_eq!(
        action.cache_policy(),
        anneal_action::CachePolicy::NonCacheable
    );

    // Run twice: both must execute uncached and see clean private per-test state!
    for run_idx in 0..2 {
        let res = fx.exec.execute(action).unwrap();
        let log = fx.test_log(&res);
        assert!(
            !res.cache_hit,
            "service-backed test must never cache (run {run_idx})"
        );
        assert_eq!(res.test_exit_code, Some(0), "run {run_idx} failed:\n{log}");
        assert!(log.contains("E2E_OK"), "missing E2E_OK:\n{log}");

        // Verify background service PIDs are terminated after completion (on macOS where
        // PIDs are in the host PID namespace; on Linux PIDs are in a destroyed PID ns).
        #[cfg(target_os = "macos")]
        {
            let pid_line = log.lines().find(|l| l.starts_with("PIDS:")).unwrap();
            for pid_str in pid_line.trim_start_matches("PIDS:").split_whitespace() {
                let alive = std::process::Command::new("/bin/kill")
                    .args(["-0", pid_str])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|st| st.success())
                    .unwrap_or(false);
                assert!(!alive, "service pid {pid_str} leaked after test completed");
            }
        }
    }
}

#[test]
fn cargo_bin_executable_runs_as_service_under_command_test() {
    let fx = Fixture::new();
    let ws_dir = fx.pkg("ws");
    std::fs::create_dir_all(ws_dir.join("echo-svc/src")).unwrap();
    std::fs::write(
        ws_dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"echo-svc\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws_dir.join("echo-svc/Cargo.toml"),
        "[package]\nname = \"echo-svc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws_dir.join("echo-svc/src/main.rs"),
        r#"
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let sock = args.get(2).expect("expected --sock <path>");
    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock).expect("bind unix socket");
    eprintln!("cargo-echo-ready at {sock}");
    for stream in listener.incoming() {
        if let Ok(mut s) = stream {
            let mut buf = [0u8; 64];
            if let Ok(n) = s.read(&mut buf) {
                if n > 0 {
                    let mut resp = b"echo:".to_vec();
                    resp.extend_from_slice(&buf[..n]);
                    let _ = s.write_all(&resp);
                }
            }
        }
    }
}
"#,
    )
    .unwrap();

    let lock_status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws_dir)
        .status()
        .expect("cargo generate-lockfile");
    assert!(lock_status.success());

    let cfg = host_config();
    let tc = TestContext::new();

    // 1. Analyze `//ws:ws` (`cargo_workspace`)
    let ws_label = Label::parse("//ws:ws").unwrap();
    let ws_attrs = Attrs::default();
    let ws_ctx = tc.context(
        ws_label.clone(),
        &ws_attrs,
        &cfg,
        &ws_dir,
        fx.exec.cas(),
        &[],
    );
    let ws_analysis = CargoWorkspace.analyze(&ws_ctx).unwrap();
    let bin_providers = ws_analysis
        .providers
        .select("bin:echo-svc")
        .expect("cargo_workspace must expose bin:echo-svc");

    // 2. Analyze `//ws:echo` (`service(executable = "//ws:ws[bin:echo-svc]", ...)`)
    let bin_label = Label::parse("//ws:ws[bin:echo-svc]").unwrap();
    let svc_label = Label::parse("//ws:echo").unwrap();
    let svc_attrs = Attrs::builder()
        .label("executable", bin_label.clone())
        .strings("args", ["--sock", "${ANNEAL_SERVICE_SOCK}"])
        .value("readiness", dict([("kind", s("unix_socket"))]))
        .build();
    let svc_deps = [ResolvedDep {
        label: bin_label,
        providers: bin_providers,
    }];
    let svc_ctx = tc.context(
        svc_label.clone(),
        &svc_attrs,
        &cfg,
        &ws_dir,
        fx.exec.cas(),
        &svc_deps,
    );
    let svc_analysis = Service.analyze(&svc_ctx).unwrap();

    // 3. Analyze `//ws:test_echo` (`command_test`)
    let test_label = Label::parse("//ws:test_echo").unwrap();
    let test_attrs = Attrs::builder()
        .strings("toolchains", ["python"])
        .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
        .string(
            "cmd",
            r#"python3 -c '
import os, socket
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(os.environ["ANNEAL_SERVICE_ECHO_SOCK"])
s.sendall(b"ping")
reply = s.recv(64)
s.close()
assert reply == b"echo:ping", reply
print("CARGO_SVC_OK")
'"#,
        )
        .build();
    let test_deps = [ResolvedDep {
        label: svc_label,
        providers: svc_analysis.providers,
    }];
    let test_ctx = tc.context(
        test_label,
        &test_attrs,
        &cfg,
        &ws_dir,
        fx.exec.cas(),
        &test_deps,
    );
    let test_analysis = CommandTest.analyze(&test_ctx).unwrap();

    let mut actions = ws_analysis.actions;
    actions.extend(test_analysis.actions);
    let results = fx.exec.execute_graph(&actions).unwrap();
    let test_res = results.last().unwrap();
    let log = fx.test_log(test_res);
    assert_eq!(
        test_res.test_exit_code,
        Some(0),
        "cargo service test failed:\n{log}"
    );
    assert!(log.contains("CARGO_SVC_OK"), "missing CARGO_SVC_OK:\n{log}");
}

#[test]
fn service_logs_surface_on_startup_crash_readiness_timeout_mid_test_crash_and_test_failure() {
    let fx = Fixture::new();
    let fail_dir = fx.pkg("fail");
    let cfg = host_config();
    let tc = TestContext::new();

    // A. Startup crash fails fast (well before 10s startup_timeout_ms) and dumps log.
    {
        let svc_label = Label::parse("//fail:crash_early").unwrap();
        let svc_attrs = Attrs::builder()
            .string("cmd", "echo 'FATAL_BOOT_DIAGNOSTIC' >&2; exit 42")
            .value("readiness", dict([("kind", s("unix_socket"))]))
            .value("startup_timeout_ms", AttrValue::Int(10_000))
            .build();
        let svc_ctx = tc.context(
            svc_label.clone(),
            &svc_attrs,
            &cfg,
            &fail_dir,
            fx.exec.cas(),
            &[],
        );
        let svc_analysis = Service.analyze(&svc_ctx).unwrap();

        let t_label = Label::parse("//fail:t_crash_early").unwrap();
        let t_attrs = Attrs::builder()
            .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
            .string("cmd", "echo should-not-run")
            .build();
        let deps = [ResolvedDep {
            label: svc_label,
            providers: svc_analysis.providers,
        }];
        let t_ctx = tc.context(t_label, &t_attrs, &cfg, &fail_dir, fx.exec.cas(), &deps);
        let t_action = CommandTest.analyze(&t_ctx).unwrap().actions.pop().unwrap();

        let start = Instant::now();
        let res = fx.exec.execute(&t_action).unwrap();
        let elapsed = start.elapsed();
        let log = fx.test_log(&res);
        assert_ne!(res.test_exit_code, Some(0));
        assert!(
            elapsed.as_secs() < 5,
            "crash should fail fast, took {elapsed:?}"
        );
        assert!(log.contains("exited prematurely with status 42"), "{log}");
        assert!(log.contains("FATAL_BOOT_DIAGNOSTIC"), "{log}");
        assert!(!log.contains("should-not-run"), "{log}");
    }

    // B. Readiness timeout fails after configured timeout and dumps log + last probe error.
    {
        let svc_label = Label::parse("//fail:never_ready").unwrap();
        let svc_attrs = Attrs::builder()
            .strings("toolchains", ["python"])
            .string("cmd", "python3 -u -c 'import time; print(\"STILL_WARMING_UP\", flush=True); time.sleep(30)'")
            .value(
                "readiness",
                dict([
                    ("kind", s("file")),
                    ("path", s("${ANNEAL_SERVICE_STATE_DIR}/ready.flag")),
                    ("timeout_ms", AttrValue::Int(350)),
                    ("interval_ms", AttrValue::Int(25)),
                ]),
            )
            .build();
        let svc_ctx = tc.context(
            svc_label.clone(),
            &svc_attrs,
            &cfg,
            &fail_dir,
            fx.exec.cas(),
            &[],
        );
        let svc_analysis = Service.analyze(&svc_ctx).unwrap();

        let t_label = Label::parse("//fail:t_timeout").unwrap();
        let t_attrs = Attrs::builder()
            .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
            .string("cmd", "echo should-not-run")
            .build();
        let deps = [ResolvedDep {
            label: svc_label,
            providers: svc_analysis.providers,
        }];
        let t_ctx = tc.context(t_label, &t_attrs, &cfg, &fail_dir, fx.exec.cas(), &deps);
        let t_action = CommandTest.analyze(&t_ctx).unwrap().actions.pop().unwrap();

        let res = fx.exec.execute(&t_action).unwrap();
        let log = fx.test_log(&res);
        assert_ne!(res.test_exit_code, Some(0));
        assert!(log.contains("failed readiness check"), "{log}");
        assert!(log.contains("STILL_WARMING_UP"), "{log}");
    }

    // C. Mid-test crash fails the test even if the test command exits 0, and dumps logs.
    {
        let svc_label = Label::parse("//fail:mid_crash").unwrap();
        let svc_attrs = Attrs::builder()
            .strings("toolchains", ["python"])
            .string(
                "cmd",
                "python3 -u -c 'import os, pathlib, sys, time; \
                 pathlib.Path(os.environ[\"ANNEAL_SERVICE_STATE_DIR\"], \"ok\").write_text(\"ready\"); \
                 print(\"MID_CRASH_LOG_MARKER\", flush=True); \
                 time.sleep(0.15); sys.exit(9)'",
            )
            .value(
                "readiness",
                dict([
                    ("kind", s("file")),
                    ("path", s("${ANNEAL_SERVICE_STATE_DIR}/ok")),
                    ("contains", s("ready")),
                ]),
            )
            .build();
        let svc_ctx = tc.context(
            svc_label.clone(),
            &svc_attrs,
            &cfg,
            &fail_dir,
            fx.exec.cas(),
            &[],
        );
        let svc_analysis = Service.analyze(&svc_ctx).unwrap();

        let t_label = Label::parse("//fail:t_mid_crash").unwrap();
        let t_attrs = Attrs::builder()
            .strings("toolchains", ["python"])
            .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
            .string("cmd", "python3 -c 'import time; time.sleep(0.4)'")
            .build();
        let deps = [ResolvedDep {
            label: svc_label,
            providers: svc_analysis.providers,
        }];
        let t_ctx = tc.context(t_label, &t_attrs, &cfg, &fail_dir, fx.exec.cas(), &deps);
        let t_action = CommandTest.analyze(&t_ctx).unwrap().actions.pop().unwrap();

        let res = fx.exec.execute(&t_action).unwrap();
        let log = fx.test_log(&res);
        assert_ne!(
            res.test_exit_code,
            Some(0),
            "mid-test service crash must fail test:\n{log}"
        );
        assert!(
            log.contains("exited unexpectedly during test with status 9"),
            "{log}"
        );
        assert!(log.contains("MID_CRASH_LOG_MARKER"), "{log}");
    }

    // D. Failing test dumps healthy service's logs.
    {
        let svc_label = Label::parse("//fail:healthy").unwrap();
        let svc_attrs = Attrs::builder()
            .strings("toolchains", ["python"])
            .string(
                "cmd",
                "python3 -u -c 'import os, pathlib, time; \
                 pathlib.Path(os.environ[\"ANNEAL_SERVICE_STATE_DIR\"], \"ok\").write_text(\"yes\"); \
                 print(\"HEALTHY_SVC_DIAG_LINE\", flush=True); \
                 time.sleep(30)'",
            )
            .value(
                "readiness",
                dict([
                    ("kind", s("file")),
                    ("path", s("${ANNEAL_SERVICE_STATE_DIR}/ok")),
                ]),
            )
            .build();
        let svc_ctx = tc.context(
            svc_label.clone(),
            &svc_attrs,
            &cfg,
            &fail_dir,
            fx.exec.cas(),
            &[],
        );
        let svc_analysis = Service.analyze(&svc_ctx).unwrap();

        let t_label = Label::parse("//fail:t_fail").unwrap();
        let t_attrs = Attrs::builder()
            .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
            .string("cmd", "echo TEST_ASSERTION_FAILED >&2; exit 3")
            .build();
        let deps = [ResolvedDep {
            label: svc_label,
            providers: svc_analysis.providers,
        }];
        let t_ctx = tc.context(t_label, &t_attrs, &cfg, &fail_dir, fx.exec.cas(), &deps);
        let t_action = CommandTest.analyze(&t_ctx).unwrap().actions.pop().unwrap();

        let res = fx.exec.execute(&t_action).unwrap();
        let log = fx.test_log(&res);
        assert_eq!(res.test_exit_code, Some(3));
        assert!(log.contains("TEST_ASSERTION_FAILED"), "{log}");
        assert!(log.contains("HEALTHY_SVC_DIAG_LINE"), "{log}");
    }
}

#[test]
fn action_timeout_terminates_supervisor_and_service_cleanly() {
    let fx = Fixture::new();
    let to_dir = fx.pkg("to");
    let cfg = host_config();
    let tc = TestContext::new();

    let svc_label = Label::parse("//to:sleeper").unwrap();
    let svc_attrs = Attrs::builder()
        .strings("toolchains", ["python"])
        .string(
            "cmd",
            "python3 -u -c 'import os, pathlib, time; \
             pathlib.Path(os.environ[\"ANNEAL_SERVICE_STATE_DIR\"], \"ok\").write_text(\"1\"); \
             time.sleep(60)'",
        )
        .value(
            "readiness",
            dict([
                ("kind", s("file")),
                ("path", s("${ANNEAL_SERVICE_STATE_DIR}/ok")),
            ]),
        )
        .build();
    let svc_ctx = tc.context(
        svc_label.clone(),
        &svc_attrs,
        &cfg,
        &to_dir,
        fx.exec.cas(),
        &[],
    );
    let svc_analysis = Service.analyze(&svc_ctx).unwrap();

    let t_label = Label::parse("//to:hang").unwrap();
    let t_attrs = Attrs::builder()
        .strings("toolchains", ["python"])
        .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
        .string("cmd", "python3 -c 'import time; time.sleep(60)'")
        .value("timeout_ms", AttrValue::Int(800))
        .build();
    let deps = [ResolvedDep {
        label: svc_label,
        providers: svc_analysis.providers,
    }];
    let t_ctx = tc.context(t_label, &t_attrs, &cfg, &to_dir, fx.exec.cas(), &deps);
    let t_action = CommandTest.analyze(&t_ctx).unwrap().actions.pop().unwrap();

    let start = Instant::now();
    let err = fx.exec.execute(&t_action).unwrap_err();
    assert!(
        matches!(err, ExecError::Timeout { timeout_ms: 800 }),
        "got {err:?}"
    );
    assert!(start.elapsed().as_secs() < 5);
}

#[test]
fn loopback_service_fails_closed_on_macos_and_isolates_loopback_on_linux() {
    let fx = Fixture::new();
    fx.write(
        "net",
        "http_tcp.py",
        r#"
import http.server

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"loopback-ok")

http.server.HTTPServer(("127.0.0.1", 18442), Handler).serve_forever()
"#,
    );
    let net_dir = fx.pkg("net");
    let cfg = host_config();
    let tc = TestContext::new();

    let svc_label = Label::parse("//net:http_tcp").unwrap();
    let svc_attrs = Attrs::builder()
        .strings("srcs", ["http_tcp.py"])
        .strings("toolchains", ["python"])
        .string("cmd", "python3 -u http_tcp.py")
        .value(
            "readiness",
            dict([
                ("kind", s("http")),
                ("port", AttrValue::Int(18442)),
                ("path", s("/health")),
                ("expect_body", s("loopback-ok")),
            ]),
        )
        .build();
    let svc_ctx = tc.context(
        svc_label.clone(),
        &svc_attrs,
        &cfg,
        &net_dir,
        fx.exec.cas(),
        &[],
    );
    let svc_analysis = Service.analyze(&svc_ctx).unwrap();

    // Also bind a real host loopback listener to verify Linux private loopback
    // CANNOT reach the host's loopback!
    let host_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host_port = host_listener.local_addr().unwrap().port();

    let t_label = Label::parse("//net:check_loopback").unwrap();
    let t_attrs = Attrs::builder()
        .strings("toolchains", ["python"])
        .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
        .string(
            "cmd",
            format!(
                r#"python3 -c '
import os, socket, urllib.request
assert os.environ["ANNEAL_SERVICE_HTTP_TCP_PORT"] == "18442"
# 1. Reach private loopback via both 127.0.0.1 and synthetic /etc/hosts localhost.
for host in ("127.0.0.1", "localhost"):
    with urllib.request.urlopen(f"http://{{host}}:18442/health", timeout=2) as r:
        assert r.read() == b"loopback-ok"
# 2. Host loopback port must NOT be reachable from inside private netns.
try:
    with socket.create_connection(("127.0.0.1", {host_port}), timeout=0.5):
        raise AssertionError("leaked access to host loopback!")
except OSError:
    pass
print("PRIVATE_LOOPBACK_OK")
'"#
            ),
        )
        .build();
    let deps = [ResolvedDep {
        label: svc_label,
        providers: svc_analysis.providers,
    }];
    let t_ctx = tc.context(t_label, &t_attrs, &cfg, &net_dir, fx.exec.cas(), &deps);
    let t_action = CommandTest.analyze(&t_ctx).unwrap().actions.pop().unwrap();
    assert_eq!(t_action.local_ipc(), LocalIpc::PrivateLoopback);
    assert!(!t_action.allows_network());

    #[cfg(target_os = "macos")]
    {
        let err = fx.exec.execute(&t_action).unwrap_err();
        assert!(
            matches!(
                err,
                ExecError::Sandbox(SandboxError::IsolatedLoopbackUnavailable { .. })
            ),
            "expected fail-closed IsolatedLoopbackUnavailable on macOS, got: {err:?}"
        );
    }

    #[cfg(target_os = "linux")]
    {
        let res = fx.exec.execute(&t_action).unwrap();
        let log = fx.test_log(&res);
        assert_eq!(
            res.test_exit_code,
            Some(0),
            "Linux loopback test failed:\n{log}"
        );
        assert!(log.contains("PRIVATE_LOOPBACK_OK"), "{log}");
    }

    drop(host_listener);
}

#[test]
fn python_workspace_runs_tests_against_services() {
    let fx = Fixture::new();
    fx.write("db", "db_server.py", DB_SERVER_PY);
    fx.write(
        "pyapp",
        "pyproject.toml",
        r#"
[project]
name = "pyapp"
version = "0.1.0"
requires-python = ">=3.10"

[build-system]
requires = ["uv_build>=0.9,<0.12"]
build-backend = "uv_build"
"#,
    );
    fx.write(
        "pyapp",
        "uv.lock",
        r#"
version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "pyapp"
version = "0.1.0"
source = { editable = "." }
"#,
    );
    fx.write(
        "pyapp",
        "test_with_service.py",
        r#"
import http.client, os, socket, unittest

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=2.0)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(self.timeout)
        s.connect(self._path)
        self.sock = s

class TestService(unittest.TestCase):
    def test_db_roundtrip(self):
        sock = os.environ["DB_SOCK"]
        c = UnixHTTP(sock)
        c.request("POST", "/kv/k1", body=b"v1", headers={"Content-Length": "2"})
        r = c.getresponse()
        self.assertEqual(r.status, 200)
        r.read()
        c.close()

        c = UnixHTTP(sock)
        c.request("GET", "/kv/k1")
        r = c.getresponse()
        self.assertEqual(r.status, 200)
        self.assertEqual(r.read(), b"v1")
        c.close()
"#,
    );

    let cfg = host_config();
    let tc = TestContext::new();

    let db_label = Label::parse("//db:db").unwrap();
    let db_attrs = Attrs::builder()
        .strings("srcs", ["db_server.py"])
        .strings("toolchains", ["python"])
        .string("cmd", "python3 -u db_server.py")
        .value(
            "export_env",
            dict([("DB_SOCK", s("${ANNEAL_SERVICE_SOCK}"))]),
        )
        .value(
            "readiness",
            dict([
                ("kind", s("http")),
                ("path", s("/health")),
                ("expect_body", s("db-ok")),
            ]),
        )
        .build();
    let db_dir = fx.pkg("db");
    let db_ctx = tc.context(
        db_label.clone(),
        &db_attrs,
        &cfg,
        &db_dir,
        fx.exec.cas(),
        &[],
    );
    let db_analysis = Service.analyze(&db_ctx).unwrap();

    let py_label = Label::parse("//pyapp:pyapp").unwrap();
    let py_attrs = Attrs::builder()
        .strings("srcs", ["test_with_service.py"])
        .strings("test", ["-m", "unittest", "test_with_service"])
        .value("services", AttrValue::LabelList(vec![db_label.clone()]))
        .build();
    let py_deps = [ResolvedDep {
        label: db_label,
        providers: db_analysis.providers,
    }];
    let pyapp_dir = fx.pkg("pyapp");
    let py_ctx = tc.context(
        py_label,
        &py_attrs,
        &cfg,
        &pyapp_dir,
        fx.exec.cas(),
        &py_deps,
    );
    let py_analysis = PythonWorkspace.analyze(&py_ctx).unwrap();

    // Verify `check` and `env` actions do NOT have `LocalIpc` (only `test` does!).
    let check_action = py_analysis
        .actions
        .iter()
        .find(|a| a.name().starts_with("python_workspace check"))
        .unwrap();
    assert_eq!(check_action.local_ipc(), LocalIpc::None);
    let test_idx = py_analysis
        .actions
        .iter()
        .position(|a| a.name().starts_with("python_workspace test"))
        .unwrap();
    let test_action = &py_analysis.actions[test_idx];
    assert_eq!(test_action.local_ipc(), LocalIpc::UnixSockets);
    assert_eq!(
        test_action.cache_policy(),
        anneal_action::CachePolicy::NonCacheable
    );

    let results = fx.exec.execute_graph(&py_analysis.actions).unwrap();
    let failures: Vec<_> = py_analysis
        .actions
        .iter()
        .zip(results.iter())
        .filter(|(_, r)| r.exit_code != 0)
        .map(|(a, r)| {
            format!(
                "{} (exit={}): {:?}",
                a.name(),
                r.exit_code,
                r.failure_output
            )
        })
        .collect();
    assert!(
        failures.is_empty(),
        "python_workspace actions failed:\n{}",
        failures.join("\n")
    );
    let test_res = results
        .iter()
        .find(|r| r.test_exit_code.is_some())
        .expect("expected a test ActionResult in python_workspace graph");
    let log = fx.test_log(test_res);
    assert_eq!(
        test_res.test_exit_code,
        Some(0),
        "python_workspace service test failed:\n{log}"
    );
}

#[test]
fn diamond_service_graph_starts_shared_dependency_once_in_topological_order() {
    let fx = Fixture::new();
    let cfg = host_config();
    let tc = TestContext::new();
    let dir = fx.pkg("diamond");

    // Shared `db` service.
    let db_label = Label::parse("//diamond:db").unwrap();
    let db_attrs = Attrs::builder()
        .strings("toolchains", ["python"])
        .string(
            "cmd",
            "python3 -u -c 'import os, pathlib, time; \
             p = pathlib.Path(os.environ[\"ANNEAL_SERVICE_STATE_DIR\"], \"ready\"); \
             p.write_text(str(os.getpid())); \
             time.sleep(30)'",
        )
        .value(
            "readiness",
            dict([
                ("kind", s("file")),
                ("path", s("${ANNEAL_SERVICE_STATE_DIR}/ready")),
            ]),
        )
        .build();
    let db_ctx = tc.context(db_label.clone(), &db_attrs, &cfg, &dir, fx.exec.cas(), &[]);
    let db_analysis = Service.analyze(&db_ctx).unwrap();

    // Two downstream services (`api` and `worker`) both depending on `db`.
    let make_child = |name: &str| {
        let lbl = Label::parse(&format!("//diamond:{name}")).unwrap();
        let attrs = Attrs::builder()
            .strings("toolchains", ["python"])
            .value("services", AttrValue::LabelList(vec![db_label.clone()]))
            .string(
                "cmd",
                "python3 -u -c 'import os, pathlib, time; \
                 db_pid = os.environ[\"ANNEAL_SERVICE_DB_PID\"]; \
                 pathlib.Path(os.environ[\"ANNEAL_SERVICE_STATE_DIR\"], \"seen_db\").write_text(db_pid); \
                 time.sleep(30)'",
            )
            .value(
                "readiness",
                dict([
                    ("kind", s("file")),
                    ("path", s("${ANNEAL_SERVICE_STATE_DIR}/seen_db")),
                ]),
            )
            .build();
        let deps = [ResolvedDep {
            label: db_label.clone(),
            providers: db_analysis.providers.clone(),
        }];
        let ctx = tc.context(lbl.clone(), &attrs, &cfg, &dir, fx.exec.cas(), &deps);
        (lbl, Service.analyze(&ctx).unwrap())
    };
    let (api_label, api_analysis) = make_child("api");
    let (worker_label, worker_analysis) = make_child("worker");

    let test_label = Label::parse("//diamond:check").unwrap();
    let test_attrs = Attrs::builder()
        .strings("toolchains", ["python"])
        .value(
            "services",
            AttrValue::LabelList(vec![api_label.clone(), worker_label.clone()]),
        )
        .string(
            "cmd",
            r#"python3 -c '
import os, pathlib
assert os.environ["ANNEAL_SERVICES"] == "db,api,worker", os.environ["ANNEAL_SERVICES"]
db_pid = os.environ["ANNEAL_SERVICE_DB_PID"]
api_seen = pathlib.Path(os.environ["ANNEAL_SERVICE_API_STATE_DIR"], "seen_db").read_text()
worker_seen = pathlib.Path(os.environ["ANNEAL_SERVICE_WORKER_STATE_DIR"], "seen_db").read_text()
assert api_seen == db_pid and worker_seen == db_pid, (db_pid, api_seen, worker_seen)
print("DIAMOND_OK")
'"#,
        )
        .build();
    let test_deps = [
        ResolvedDep {
            label: api_label,
            providers: api_analysis.providers,
        },
        ResolvedDep {
            label: worker_label,
            providers: worker_analysis.providers,
        },
    ];
    let test_ctx = tc.context(
        test_label,
        &test_attrs,
        &cfg,
        &dir,
        fx.exec.cas(),
        &test_deps,
    );
    let action = CommandTest
        .analyze(&test_ctx)
        .unwrap()
        .actions
        .pop()
        .unwrap();

    let res = fx.exec.execute(&action).unwrap();
    let log = fx.test_log(&res);
    assert_eq!(res.test_exit_code, Some(0), "diamond test failed:\n{log}");
    assert!(log.contains("DIAMOND_OK"), "{log}");
}

#[test]
fn service_analysis_validation_rejects_invalid_contracts() {
    let fx = Fixture::new();
    let cfg = host_config();
    let tc = TestContext::new();

    // 1. Non-loopback TCP host rejected.
    let bad_host = Attrs::builder()
        .string("cmd", "true")
        .value(
            "readiness",
            dict([
                ("kind", s("tcp")),
                ("host", s("8.8.8.8")),
                ("port", AttrValue::Int(8080)),
            ]),
        )
        .build();
    let err = Service
        .analyze(&tc.context(
            Label::parse("//v:bad_host").unwrap(),
            &bad_host,
            &cfg,
            &fx.pkg("v"),
            fx.exec.cas(),
            &[],
        ))
        .unwrap_err();
    assert!(err.to_string().contains("loopback"), "{err}");

    // 2. network = "unix" + TCP readiness rejected.
    let conflict = Attrs::builder()
        .string("cmd", "true")
        .string("network", "unix")
        .value(
            "readiness",
            dict([("kind", s("tcp")), ("port", AttrValue::Int(8080))]),
        )
        .build();
    let err = Service
        .analyze(&tc.context(
            Label::parse("//v:conflict").unwrap(),
            &conflict,
            &cfg,
            &fx.pkg("v"),
            fx.exec.cas(),
            &[],
        ))
        .unwrap_err();
    assert!(err.to_string().contains("conflicts"), "{err}");

    // 3. deterministic = True on service-backed command_test rejected.
    let ok_svc_label = Label::parse("//v:ok_svc").unwrap();
    let ok_svc_attrs = Attrs::builder().string("cmd", "true").build();
    let ok_svc = Service
        .analyze(&tc.context(
            ok_svc_label.clone(),
            &ok_svc_attrs,
            &cfg,
            &fx.pkg("v"),
            fx.exec.cas(),
            &[],
        ))
        .unwrap();

    let det_test = Attrs::builder()
        .string("cmd", "true")
        .value("services", AttrValue::LabelList(vec![ok_svc_label.clone()]))
        .value("deterministic", AttrValue::Bool(true))
        .build();
    let deps = [ResolvedDep {
        label: ok_svc_label.clone(),
        providers: ok_svc.providers.clone(),
    }];
    let err = CommandTest
        .analyze(&tc.context(
            Label::parse("//v:det_test").unwrap(),
            &det_test,
            &cfg,
            &fx.pkg("v"),
            fx.exec.cas(),
            &deps,
        ))
        .unwrap_err();
    assert!(err.to_string().contains("deterministic"), "{err}");

    // 4. Non-service target passed to `services` rejected.
    fx.write("v", "a.txt", "a");
    let fg_label = Label::parse("//v:fg").unwrap();
    let fg_attrs = Attrs::builder().strings("srcs", ["a.txt"]).build();
    let fg = FileGroup
        .analyze(&tc.context(
            fg_label.clone(),
            &fg_attrs,
            &cfg,
            &fx.pkg("v"),
            fx.exec.cas(),
            &[],
        ))
        .unwrap();
    let bad_dep = Attrs::builder()
        .string("cmd", "true")
        .value("services", AttrValue::LabelList(vec![fg_label.clone()]))
        .build();
    let fg_deps = [ResolvedDep {
        label: fg_label,
        providers: fg.providers,
    }];
    let err = CommandTest
        .analyze(&tc.context(
            Label::parse("//v:bad_dep").unwrap(),
            &bad_dep,
            &cfg,
            &fx.pkg("v"),
            fx.exec.cas(),
            &fg_deps,
        ))
        .unwrap_err();
    assert!(err.to_string().contains("not a `service` target"), "{err}");

    // 5. Pinned postgres/redis presets fail closed when toolchain is not pinned.
    for preset in ["postgres", "redis"] {
        let p_attrs = Attrs::builder().string("preset", preset).build();
        let err = Service
            .analyze(&tc.context(
                Label::parse(&format!("//v:p_{preset}")).unwrap(),
                &p_attrs,
                &cfg,
                &fx.pkg("v"),
                fx.exec.cas(),
                &[],
            ))
            .unwrap_err();
        assert!(
            err.to_string().contains(preset),
            "expected missing toolchain error for {preset}, got: {err}"
        );
    }

    // 6. Duplicate service slug collision rejected.
    let s1_label = Label::parse("//a:db").unwrap();
    let s2_label = Label::parse("//b:db").unwrap();
    let s1 = Service
        .analyze(&tc.context(
            s1_label.clone(),
            &ok_svc_attrs,
            &cfg,
            &fx.pkg("a"),
            fx.exec.cas(),
            &[],
        ))
        .unwrap();
    let s2 = Service
        .analyze(&tc.context(
            s2_label.clone(),
            &ok_svc_attrs,
            &cfg,
            &fx.pkg("b"),
            fx.exec.cas(),
            &[],
        ))
        .unwrap();
    let dup_test = Attrs::builder()
        .string("cmd", "true")
        .value(
            "services",
            AttrValue::LabelList(vec![s1_label.clone(), s2_label.clone()]),
        )
        .build();
    let dup_deps = [
        ResolvedDep {
            label: s1_label,
            providers: s1.providers,
        },
        ResolvedDep {
            label: s2_label,
            providers: s2.providers,
        },
    ];
    let err = CommandTest
        .analyze(&tc.context(
            Label::parse("//v:dup").unwrap(),
            &dup_test,
            &cfg,
            &fx.pkg("v"),
            fx.exec.cas(),
            &dup_deps,
        ))
        .unwrap_err();
    assert!(err.to_string().contains("collide"), "{err}");
}
