//! End-to-end tests for Track E service extensions:
//! - direct `services` support on `cargo_workspace`, `npm_workspace`, and `pnpm_workspace`
//! - declarative database/service initialization and fixtures (`init_sql`, `init_cmd`)
//! - `browser_test` rule (mandatory services, pinned browser toolchain with no host
//!   browser fallback, private loopback isolation on Linux / fail-closed on macOS)

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anneal_action::{CachePolicy, LocalIpc};
use anneal_core::{AxisValues, Configuration, Label, Platform};
#[cfg(target_os = "macos")]
use anneal_exec::{ExecError, SandboxError};
use anneal_exec::{Executor, LocalExecutor, TEST_RESULT_OUTPUT};
use anneal_rules::{
    builtin_rules, AttrValue, Attrs, BrowserTest, CargoWorkspace, CommandTest, FileGroup,
    NpmWorkspace, PnpmWorkspace, ResolvedDep, Rule, Service, TestContext,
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
        let dir = if name.is_empty() {
            self.root.clone()
        } else {
            self.root.join(name)
        };
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(&self, pkg: &str, rel: &str, contents: &str) -> PathBuf {
        let path = self.pkg(pkg).join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn write_exec(&self, pkg: &str, rel: &str, contents: &str) -> PathBuf {
        // Linux sealed tests have the pinned runtime shell, often no /bin/sh.
        let shell = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST")
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|v| {
                v["toolchains"]["posix-runtime"]["tools"]["sh"]
                    .as_str()
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "/bin/sh".to_owned());
        let contents = contents.replacen("#!/bin/sh", &format!("#!{shell}"), 1);
        let path = self.write(pkg, rel, &contents);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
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

/// Minimal Unix-socket HTTP KV service storing per-test state strictly inside
/// `$ANNEAL_SERVICE_STATE_DIR/kv.json`.
const KV_SERVER_PY: &str = r#"
import http.server, json, os, socketserver, sys
from pathlib import Path

sock_path = os.environ["ANNEAL_SERVICE_SOCK"]
state_file = Path(os.environ["ANNEAL_SERVICE_STATE_DIR"]) / "kv.json"
if not state_file.exists():
    state_file.write_text("{}", encoding="utf-8")

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        sys.stderr.write("kv: " + (fmt % args) + "\n")
        sys.stderr.flush()

    def do_GET(self):
        if self.path == "/health":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"kv-ok")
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

/// Seed script executed via `service(init_cmd = ...)` against `KV_SERVER_PY`.
const SEED_KV_PY: &str = r#"
import http.client, os, socket

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=2.0)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(self.timeout)
        s.connect(self._path)
        self.sock = s

c = UnixHTTP(os.environ["ANNEAL_SERVICE_KV_SOCK"])
body = b"seeded-value"
c.request("POST", "/kv/seed", body=body, headers={"Content-Length": str(len(body))})
r = c.getresponse()
assert r.status == 200 and r.read() == b"stored"
c.close()
print("SEED_KV_OK")
"#;

fn analyze_kv_service(
    fx: &Fixture,
    tc: &TestContext,
    cfg: &Configuration,
) -> (Label, anneal_rules::Analysis) {
    fx.write("svc", "kv_server.py", KV_SERVER_PY);
    fx.write("svc", "seed_kv.py", SEED_KV_PY);
    let label = Label::parse("//svc:kv").unwrap();
    let attrs = Attrs::builder()
        .strings("srcs", ["kv_server.py", "seed_kv.py"])
        .strings("toolchains", ["python"])
        .string("cmd", "python3 -u kv_server.py")
        .string("init_cmd", "python3 seed_kv.py")
        .value(
            "export_env",
            dict([("KV_ENDPOINT", s("${ANNEAL_SERVICE_SOCK}"))]),
        )
        .value(
            "readiness",
            dict([
                ("kind", s("http")),
                ("path", s("/health")),
                ("expect_body", s("kv-ok")),
            ]),
        )
        .build();
    let dir = fx.pkg("svc");
    let ctx = tc.context(label.clone(), &attrs, cfg, &dir, fx.exec.cas(), &[]);
    (label, Service.analyze(&ctx).unwrap())
}

#[test]
fn cargo_workspace_runs_unit_and_integration_tests_against_services_uncached() {
    let fx = Fixture::new();
    let cfg = host_config();
    let tc = TestContext::new();
    let (kv_label, kv_analysis) = analyze_kv_service(&fx, &tc, &cfg);

    let ws_dir = fx.pkg("rsapp");
    fx.write(
        "rsapp",
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    );
    fx.write(
        "rsapp",
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    fx.write(
        "rsapp",
        "app/src/lib.rs",
        r#"
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

pub fn http_request(sock: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = UnixStream::connect(sock).expect("connect to service unix socket");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read response");
    let (head, body) = resp.split_once("\r\n\r\n").expect("http response split");
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, body.to_owned())
}

#[cfg(test)]
mod tests {
    use super::http_request;

    #[test]
    fn unit_test_sees_seeded_fixture_and_fresh_state() {
        let sock = std::env::var("CUSTOM_KV_SOCK").expect("CUSTOM_KV_SOCK expanded");
        assert_eq!(sock, std::env::var("KV_ENDPOINT").unwrap());
        assert_eq!(http_request(&sock, "GET", "/kv/seed", ""), (200, "seeded-value".into()));
        assert_eq!(http_request(&sock, "GET", "/kv/unit_key", "").0, 404);
        assert_eq!(http_request(&sock, "POST", "/kv/unit_key", "from-unit"), (200, "stored".into()));
        assert_eq!(http_request(&sock, "GET", "/kv/unit_key", ""), (200, "from-unit".into()));
    }
}
"#,
    );
    fx.write(
        "rsapp",
        "app/tests/service_e2e.rs",
        r#"
#[test]
fn integration_test_sees_seeded_fixture_and_fresh_state() {
    let sock = std::env::var("ANNEAL_SERVICE_KV_SOCK").expect("ANNEAL_SERVICE_KV_SOCK");
    assert_eq!(app::http_request(&sock, "GET", "/kv/seed", ""), (200, "seeded-value".into()));
    assert_eq!(app::http_request(&sock, "GET", "/kv/integ_key", "").0, 404);
    assert_eq!(app::http_request(&sock, "POST", "/kv/integ_key", "from-integ"), (200, "stored".into()));
    assert_eq!(app::http_request(&sock, "GET", "/kv/integ_key", ""), (200, "from-integ".into()));
}
"#,
    );

    let lock_status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws_dir)
        .status()
        .expect("cargo generate-lockfile");
    assert!(lock_status.success());

    let ws_label = Label::parse("//rsapp:ws").unwrap();
    let ws_attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![kv_label.clone()]))
        .value(
            "env",
            dict([("CUSTOM_KV_SOCK", s("${ANNEAL_SERVICE_KV_SOCK}"))]),
        )
        .build();
    let ws_deps = [ResolvedDep {
        label: kv_label.clone(),
        providers: kv_analysis.providers.clone(),
    }];
    let ws_ctx = tc.context(
        ws_label.clone(),
        &ws_attrs,
        &cfg,
        &ws_dir,
        fx.exec.cas(),
        &ws_deps,
    );
    let analysis = CargoWorkspace.analyze(&ws_ctx).unwrap();

    // Non-test actions (build, check, test-compile) MUST remain isolated from services & cached.
    for action in &analysis.actions {
        if action.name().starts_with("cargo_workspace build ")
            || action.name().starts_with("cargo_workspace check ")
            || action.name().starts_with("cargo_workspace test-compile ")
        {
            assert_eq!(
                action.local_ipc(),
                LocalIpc::None,
                "non-test action `{}` must not attach LocalIpc",
                action.name()
            );
            assert!(!action.allows_network());
        } else if action.is_test() {
            assert_eq!(
                action.local_ipc(),
                LocalIpc::UnixSockets,
                "service test action `{}` must request UnixSockets",
                action.name()
            );
            assert!(!action.allows_network());
            assert_eq!(
                action.cache_policy(),
                CachePolicy::NonCacheable,
                "service test action `{}` must never be cacheable",
                action.name()
            );
        }
    }

    // Run only test-compile + test actions twice to prove:
    // 1. Both unit (`test-run`) and integration tests pass against the seeded service.
    // 2. Run 2 hits cache for `test-compile` while BOTH service tests execute uncached with fresh state!
    let test_subgraph: Vec<_> = analysis
        .actions
        .iter()
        .filter(|a| a.is_test() || a.name().starts_with("cargo_workspace test-compile "))
        .cloned()
        .collect();
    assert!(
        test_subgraph.iter().any(|a| a.name().contains("test-run")),
        "expected split unit test-run action"
    );
    assert!(
        test_subgraph
            .iter()
            .any(|a| a.name().contains("integration")),
        "expected integration test action"
    );

    for run_idx in 0..2 {
        let results = fx.exec.execute_graph(&test_subgraph).unwrap();
        for (action, res) in test_subgraph.iter().zip(results.iter()) {
            if action.is_test() {
                let log = fx.test_log(res);
                assert!(
                    !res.cache_hit,
                    "service-backed Cargo test `{}` must never hit cache (run {run_idx})",
                    action.name()
                );
                assert_eq!(
                    res.test_exit_code,
                    Some(0),
                    "Cargo service test `{}` failed on run {run_idx}:\n{log}",
                    action.name()
                );
            } else if run_idx == 1 {
                assert!(
                    res.cache_hit,
                    "test-compile `{}` should remain cached across service test reruns",
                    action.name()
                );
            }
        }
    }

    // Also verify selecting an explicit Cargo test subtarget `[test:integration:app:service_e2e]`.
    let sub_ctx = tc
        .context(ws_label, &ws_attrs, &cfg, &ws_dir, fx.exec.cas(), &ws_deps)
        .with_requested_subtarget(Some("test:integration:app:service_e2e"));
    let sub_analysis = CargoWorkspace.analyze(&sub_ctx).unwrap();
    let sub_test = sub_analysis
        .actions
        .iter()
        .find(|a| a.is_test())
        .expect("selected subtarget test action");
    assert_eq!(sub_test.local_ipc(), LocalIpc::UnixSockets);
    assert_eq!(sub_test.cache_policy(), CachePolicy::NonCacheable);
    let sub_res = fx.exec.execute(sub_test).unwrap();
    let sub_log = fx.test_log(&sub_res);
    assert_eq!(
        sub_res.test_exit_code,
        Some(0),
        "selected Cargo subtarget failed:\n{sub_log}"
    );
}

const JS_SERVICE_TEST: &str = r#"
import assert from 'node:assert/strict';
import http from 'node:http';
import test from 'node:test';

function call(sock, method, path, body = null) {
    return new Promise((resolve, reject) => {
        const headers = body ? { 'Content-Length': Buffer.byteLength(body) } : {};
        const req = http.request({ socketPath: sock, method, path, headers }, (res) => {
            let out = '';
            res.setEncoding('utf8');
            res.on('data', (chunk) => { out += chunk; });
            res.on('end', () => resolve({ status: res.statusCode, body: out }));
        });
        req.on('error', reject);
        if (body) req.write(body);
        req.end();
    });
}

test('js test reads seeded service fixture with clean per-test state', async () => {
    const sock = process.env.JS_KV_SOCK;
    assert.ok(sock, 'JS_KV_SOCK must be expanded');
    assert.equal(sock, process.env.ANNEAL_SERVICE_KV_SOCK);
    assert.equal(process.env.SCRIPT_MODE, 'service-e2e');

    const seeded = await call(sock, 'GET', '/kv/seed');
    assert.equal(seeded.status, 200);
    assert.equal(seeded.body, 'seeded-value');

    const missing = await call(sock, 'GET', '/kv/js_key');
    assert.equal(missing.status, 404);

    const stored = await call(sock, 'POST', '/kv/js_key', 'from-js');
    assert.equal(stored.status, 200);
    assert.equal(stored.body, 'stored');

    const readBack = await call(sock, 'GET', '/kv/js_key');
    assert.equal(readBack.status, 200);
    assert.equal(readBack.body, 'from-js');
});
"#;

#[test]
fn npm_workspace_runs_tests_against_services_while_install_and_build_stay_isolated() {
    let fx = Fixture::new();
    let cfg = host_config();
    let tc = TestContext::new();
    let (kv_label, kv_analysis) = analyze_kv_service(&fx, &tc, &cfg);

    let pkg_dir = fx.pkg("web_npm");
    fx.write(
        "web_npm",
        "package.json",
        r#"{
  "name": "web-npm",
  "version": "1.0.0",
  "private": true,
  "scripts": {
    "build": "./check-mode && node -e \"require('fs').mkdirSync('dist',{recursive:true}); require('fs').writeFileSync('dist/out.txt','built')\"",
    "unit": "node -e \"if (process.env.ANNEAL_SERVICE_KV_SOCK) process.exit(1); console.log('UNIT_PURE_OK')\"",
    "e2e": "node --test --test-reporter=tap e2e.test.mjs"
  }
}"#,
    );
    fx.write(
        "web_npm",
        "package-lock.json",
        r#"{
  "name": "web-npm",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "web-npm",
      "version": "1.0.0"
    }
  }
}"#,
    );
    fx.write("web_npm", "e2e.test.mjs", JS_SERVICE_TEST);

    fx.write_exec(
        "web_npm",
        "check-mode",
        "#!/bin/sh\ntest ! -x package.json\n",
    );
    let label = Label::parse("//web_npm:web").unwrap();
    let attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![kv_label.clone()]))
        .value(
            "env",
            dict([("JS_KV_SOCK", s("${ANNEAL_SERVICE_KV_SOCK}"))]),
        )
        .value(
            "scripts",
            dict([
                (
                    "build",
                    dict([
                        ("kind", s("build")),
                        (
                            "outputs",
                            AttrValue::StringList(vec!["dist/out.txt".into()]),
                        ),
                        ("deterministic", AttrValue::Bool(true)),
                    ]),
                ),
                (
                    "unit",
                    dict([
                        ("kind", s("test")),
                        ("services", AttrValue::Bool(false)),
                        ("deterministic", AttrValue::Bool(true)),
                    ]),
                ),
                (
                    "e2e",
                    dict([
                        ("kind", s("test")),
                        ("env", dict([("SCRIPT_MODE", s("service-e2e"))])),
                        ("timeout_ms", AttrValue::Int(30_000)),
                    ]),
                ),
            ]),
        )
        .build();
    let deps = [ResolvedDep {
        label: kv_label,
        providers: kv_analysis.providers,
    }];
    let ctx = tc.context(label, &attrs, &cfg, &pkg_dir, fx.exec.cas(), &deps);
    let analysis = NpmWorkspace.analyze(&ctx).unwrap();

    for action in &analysis.actions {
        if action.name().ends_with(" e2e") {
            assert_eq!(action.local_ipc(), LocalIpc::UnixSockets);
            assert!(!action.allows_network());
            assert_eq!(action.cache_policy(), CachePolicy::NonCacheable);
        } else {
            assert_eq!(
                action.local_ipc(),
                LocalIpc::None,
                "action `{}` must not attach LocalIpc",
                action.name()
            );
            assert!(!action.allows_network());
        }
    }

    for run_idx in 0..2 {
        let results = fx.exec.execute_graph(&analysis.actions).unwrap();
        for (action, res) in analysis.actions.iter().zip(results.iter()) {
            if action.name().ends_with(" e2e") {
                let log = fx.test_log(res);
                assert!(
                    !res.cache_hit,
                    "npm service test must never cache (run {run_idx})"
                );
                assert_eq!(
                    res.test_exit_code,
                    Some(0),
                    "npm service test failed on run {run_idx}:\n{log}"
                );
            } else if action.name().ends_with(" unit") {
                let log = fx.test_log(res);
                assert_eq!(res.test_exit_code, Some(0), "npm unit failed:\n{log}");
                assert!(log.contains("UNIT_PURE_OK"), "{log}");
                if run_idx == 1 {
                    assert!(
                        res.cache_hit,
                        "non-service deterministic unit test should cache"
                    );
                }
            } else {
                assert_eq!(res.exit_code, 0, "action `{}` failed", action.name());
                if run_idx == 1 && action.name().ends_with(" build") {
                    assert!(res.cache_hit, "build script should stay cached");
                }
            }
        }
    }
}

#[test]
fn pnpm_workspace_runs_tests_against_services_uncached() {
    let fx = Fixture::new();
    let cfg = host_config();
    let tc = TestContext::new();
    let (kv_label, kv_analysis) = analyze_kv_service(&fx, &tc, &cfg);

    let pkg_dir = fx.pkg("web_pnpm");
    fx.write(
        "web_pnpm",
        "package.json",
        r#"{
  "name": "web-pnpm",
  "version": "1.0.0",
  "private": true,
  "scripts": {
    "build": "./check-mode && node -e \"require('fs').mkdirSync('dist',{recursive:true}); require('fs').writeFileSync('dist/built.txt','ok')\"",
    "test": "node --test --test-reporter=tap e2e.test.mjs"
  }
}"#,
    );
    fx.write(
        "web_pnpm",
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );
    fx.write("web_pnpm", "e2e.test.mjs", JS_SERVICE_TEST);

    fx.write_exec(
        "web_pnpm",
        "check-mode",
        "#!/bin/sh\ntest ! -x package.json\n",
    );
    let label = Label::parse("//web_pnpm:web").unwrap();
    let attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![kv_label.clone()]))
        .value(
            "env",
            dict([("JS_KV_SOCK", s("${ANNEAL_SERVICE_KV_SOCK}"))]),
        )
        .value(
            "scripts",
            dict([
                (
                    "build",
                    dict([
                        ("kind", s("build")),
                        (
                            "outputs",
                            AttrValue::StringList(vec!["dist/built.txt".into()]),
                        ),
                        ("deterministic", AttrValue::Bool(true)),
                    ]),
                ),
                (
                    "test",
                    dict([
                        ("kind", s("test")),
                        ("env", dict([("SCRIPT_MODE", s("service-e2e"))])),
                    ]),
                ),
            ]),
        )
        .build();
    let deps = [ResolvedDep {
        label: kv_label,
        providers: kv_analysis.providers,
    }];
    let ctx = tc.context(label, &attrs, &cfg, &pkg_dir, fx.exec.cas(), &deps);
    let analysis = PnpmWorkspace.analyze(&ctx).unwrap();

    for action in &analysis.actions {
        if action.is_test() {
            assert_eq!(action.local_ipc(), LocalIpc::UnixSockets);
            assert!(!action.allows_network());
            assert_eq!(action.cache_policy(), CachePolicy::NonCacheable);
        } else {
            assert_eq!(action.local_ipc(), LocalIpc::None);
        }
    }

    for run_idx in 0..2 {
        let results = fx.exec.execute_graph(&analysis.actions).unwrap();
        for (action, res) in analysis.actions.iter().zip(results.iter()) {
            if action.is_test() {
                let log = fx.test_log(res);
                assert!(
                    !res.cache_hit,
                    "pnpm service test must never cache (run {run_idx})"
                );
                assert_eq!(
                    res.test_exit_code,
                    Some(0),
                    "pnpm service test failed on run {run_idx}:\n{log}"
                );
            } else {
                assert_eq!(res.exit_code, 0, "action `{}` failed", action.name());
            }
        }
    }
}

/// Install a self-contained mock Postgres toolchain under `<root>/pg_mock` and
/// declare `[toolchains.postgres-mock]` in `<root>/anneal.toml` so `init_sql`
/// and `preset = "postgres"` execute end-to-end without requiring external DB
/// packages in the default Nix shell.
fn install_mock_postgres_toolchain(fx: &Fixture) {
    fx.write_exec(
        "pg_mock",
        "bin/initdb",
        r#"#!/bin/sh
set -eu
pgdata=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -D) pgdata="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$pgdata"
printf '16\n' > "$pgdata/PG_VERSION"
: > "$pgdata/sql.log"
"#,
    );
    fx.write_exec(
        "pg_mock",
        "bin/postgres",
        r#"#!/bin/sh
set -eu
pgdata=""
sockdir=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -D) pgdata="$2"; shift 2 ;;
    -k) sockdir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
echo "mock-postgres-boot pgdata=$pgdata sockdir=$sockdir"
printf '%s\n' "$pgdata" > "$sockdir/pgdata.path"
printf 'ready\n' > "$sockdir/pg.ready"
trap 'exit 0' TERM INT
while :; do sleep 1; done
"#,
    );
    fx.write_exec(
        "pg_mock",
        "bin/pg_isready",
        r#"#!/bin/sh
set -eu
host=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -h) host="$2"; shift 2 ;;
    *) shift ;;
  esac
done
test -f "$host/pg.ready"
"#,
    );
    fx.write_exec(
        "pg_mock",
        "bin/psql",
        r#"#!/bin/sh
set -eu
file=""
query=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -f) file="$2"; shift 2 ;;
    -c) query="$2"; shift 2 ;;
    -h) PGHOST="$2"; shift 2 ;;
    -p) PGPORT="$2"; shift 2 ;;
    -U) PGUSER="$2"; shift 2 ;;
    -d) PGDATABASE="$2"; shift 2 ;;
    -X|-A|-t) shift ;;
    -v) shift 2 ;;
    *) shift ;;
  esac
done
pgdata="$(cat "$PGHOST/pgdata.path")"
if [ -n "$file" ]; then
  if grep -q "FAIL_SQL" "$file"; then
    echo "ERROR: simulated SQL syntax failure in $file" >&2
    exit 3
  fi
  cat "$file" >> "$pgdata/sql.log"
  printf '\n' >> "$pgdata/sql.log"
elif [ -n "$query" ]; then
  if [ "$query" = "DUMP" ]; then
    cat "$pgdata/sql.log"
  else
    printf '%s\n' "$query" >> "$pgdata/sql.log"
  fi
fi
"#,
    );
    fx.write(
        "",
        "anneal.toml",
        r#"[toolchains.postgres-mock]
root = "pg_mock"
tools = { initdb = "bin/initdb", postgres = "bin/postgres", pg_isready = "bin/pg_isready", psql = "bin/psql" }
"#,
    );
}

#[test]
fn service_init_sql_and_init_cmd_initialize_fixtures_and_fail_closed_on_error() {
    let fx = Fixture::new();
    install_mock_postgres_toolchain(&fx);
    let cfg = host_config();
    let tc = TestContext::new();
    let pkg_dir = fx.pkg("dbpkg");

    fx.write(
        "dbpkg",
        "01_schema.sql",
        "CREATE TABLE items(id integer PRIMARY KEY);",
    );
    fx.write(
        "dbpkg",
        "fixtures/02_seed.sql",
        "INSERT INTO items VALUES (100);",
    );
    fx.write("dbpkg", "bad.sql", "FAIL_SQL;");

    // Provide `fixtures/02_seed.sql` through a reusable `filegroup` dep while
    // `01_schema.sql` is auto-staged directly from `init_sql`.
    let fg_label = Label::parse("//dbpkg:seed_files").unwrap();
    let fg_attrs = Attrs::builder()
        .strings("srcs", ["fixtures/02_seed.sql"])
        .build();
    let fg_ctx = tc.context(
        fg_label.clone(),
        &fg_attrs,
        &cfg,
        &pkg_dir,
        fx.exec.cas(),
        &[],
    );
    let fg_analysis = FileGroup.analyze(&fg_ctx).unwrap();

    // A. Happy path: ordered `init_sql` + `init_cmd` execute after readiness,
    //    before the test runs, and every test invocation gets fresh seeded state.
    let db_label = Label::parse("//dbpkg:db").unwrap();
    let db_attrs = Attrs::builder()
        .string("preset", "postgres")
        .strings("toolchains", ["postgres-mock"])
        .value("deps", AttrValue::LabelList(vec![fg_label.clone()]))
        .strings("init_sql", ["01_schema.sql", "fixtures/02_seed.sql"])
        .string("init_cmd", "psql -c 'INSERT INTO items VALUES (200);'")
        .build();
    let db_deps = [ResolvedDep {
        label: fg_label,
        providers: fg_analysis.providers,
    }];
    let db_ctx = tc.context(
        db_label.clone(),
        &db_attrs,
        &cfg,
        &pkg_dir,
        fx.exec.cas(),
        &db_deps,
    );
    let db_analysis = Service.analyze(&db_ctx).unwrap();

    let test_label = Label::parse("//dbpkg:check_fixtures").unwrap();
    let test_attrs = Attrs::builder()
        .strings("toolchains", ["postgres-mock"])
        .value("services", AttrValue::LabelList(vec![db_label.clone()]))
        .string(
            "cmd",
            r#"
set -eu
export PGHOST="$ANNEAL_SERVICE_DB_PGHOST"
export PGPORT="$ANNEAL_SERVICE_DB_PGPORT"
export PGUSER="$ANNEAL_SERVICE_DB_PGUSER"
export PGDATABASE="$ANNEAL_SERVICE_DB_PGDATABASE"
before="$(psql -c DUMP)"
printf '%s\n' "$before" | grep -q "CREATE TABLE items"
printf '%s\n' "$before" | grep -q "VALUES (100)"
printf '%s\n' "$before" | grep -q "VALUES (200)"
if printf '%s\n' "$before" | grep -q "VALUES (999)"; then
  echo "leaked state from previous run!" >&2
  exit 1
fi
psql -c "INSERT INTO items VALUES (999);"
psql -c DUMP | grep -q "VALUES (999)"
echo "FIXTURES_OK"
"#,
        )
        .build();
    let test_deps = [ResolvedDep {
        label: db_label,
        providers: db_analysis.providers,
    }];
    let test_ctx = tc.context(
        test_label,
        &test_attrs,
        &cfg,
        &pkg_dir,
        fx.exec.cas(),
        &test_deps,
    );
    let test_action = CommandTest
        .analyze(&test_ctx)
        .unwrap()
        .actions
        .pop()
        .unwrap();

    for run_idx in 0..2 {
        let res = fx.exec.execute(&test_action).unwrap();
        let log = fx.test_log(&res);
        assert!(
            !res.cache_hit,
            "fixture test must not cache (run {run_idx})"
        );
        assert_eq!(
            res.test_exit_code,
            Some(0),
            "fixture test failed on run {run_idx}:\n{log}"
        );
        assert!(log.contains("FIXTURES_OK"), "{log}");
    }

    // B. Failing `init_sql` aborts before test starts and surfaces SQL error + service log.
    let bad_db_label = Label::parse("//dbpkg:bad_db").unwrap();
    let bad_db_attrs = Attrs::builder()
        .string("preset", "postgres")
        .strings("toolchains", ["postgres-mock"])
        .strings("init_sql", ["01_schema.sql", "bad.sql"])
        .build();
    let bad_db_ctx = tc.context(
        bad_db_label.clone(),
        &bad_db_attrs,
        &cfg,
        &pkg_dir,
        fx.exec.cas(),
        &[],
    );
    let bad_db_analysis = Service.analyze(&bad_db_ctx).unwrap();
    let fail_test_attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![bad_db_label.clone()]))
        .string("cmd", "echo SHOULD_NOT_RUN")
        .build();
    let fail_deps = [ResolvedDep {
        label: bad_db_label,
        providers: bad_db_analysis.providers,
    }];
    let fail_ctx = tc.context(
        Label::parse("//dbpkg:fail_sql").unwrap(),
        &fail_test_attrs,
        &cfg,
        &pkg_dir,
        fx.exec.cas(),
        &fail_deps,
    );
    let fail_action = CommandTest
        .analyze(&fail_ctx)
        .unwrap()
        .actions
        .pop()
        .unwrap();
    let res = fx.exec.execute(&fail_action).unwrap();
    let log = fx.test_log(&res);
    assert_ne!(res.test_exit_code, Some(0));
    assert!(
        log.contains("init_sql `bad.sql` failed with status 3"),
        "{log}"
    );
    assert!(log.contains("simulated SQL syntax failure"), "{log}");
    assert!(log.contains("mock-postgres-boot"), "{log}");
    assert!(!log.contains("SHOULD_NOT_RUN"), "{log}");

    // C. Failing `init_cmd` aborts before test starts and surfaces init_cmd error + service log.
    let bad_cmd_label = Label::parse("//dbpkg:bad_init_cmd").unwrap();
    let bad_cmd_attrs = Attrs::builder()
        .string("preset", "postgres")
        .strings("toolchains", ["postgres-mock"])
        .string("init_cmd", "echo INIT_CMD_BOOM >&2; exit 7")
        .build();
    let bad_cmd_analysis = Service
        .analyze(&tc.context(
            bad_cmd_label.clone(),
            &bad_cmd_attrs,
            &cfg,
            &pkg_dir,
            fx.exec.cas(),
            &[],
        ))
        .unwrap();
    let fail_cmd_attrs = Attrs::builder()
        .value(
            "services",
            AttrValue::LabelList(vec![bad_cmd_label.clone()]),
        )
        .string("cmd", "echo SHOULD_NOT_RUN")
        .build();
    let fail_cmd_deps = [ResolvedDep {
        label: bad_cmd_label,
        providers: bad_cmd_analysis.providers,
    }];
    let fail_cmd_action = CommandTest
        .analyze(&tc.context(
            Label::parse("//dbpkg:fail_cmd").unwrap(),
            &fail_cmd_attrs,
            &cfg,
            &pkg_dir,
            fx.exec.cas(),
            &fail_cmd_deps,
        ))
        .unwrap()
        .actions
        .pop()
        .unwrap();
    let res = fx.exec.execute(&fail_cmd_action).unwrap();
    let log = fx.test_log(&res);
    assert_ne!(res.test_exit_code, Some(0));
    assert!(log.contains("init_cmd failed with status 7"), "{log}");
    assert!(log.contains("INIT_CMD_BOOM"), "{log}");
    assert!(!log.contains("SHOULD_NOT_RUN"), "{log}");
}

#[test]
fn browser_test_enforces_pinned_toolchain_mandatory_services_and_private_loopback() {
    assert!(
        builtin_rules().get("browser_test").is_some(),
        "builtin_rules must register browser_test"
    );

    let fx = Fixture::new();
    let cfg = host_config();
    let tc = TestContext::new();
    let dir = fx.pkg("web");

    fx.write(
        "web",
        "server.py",
        r#"
import http.server, os
from pathlib import Path

state = Path(os.environ["ANNEAL_SERVICE_STATE_DIR"]) / "hits.txt"

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/healthz":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok")
            return
        if self.path == "/":
            count = int(state.read_text()) + 1 if state.exists() else 1
            state.write_text(str(count))
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.end_headers()
            self.wfile.write(f"<h1>Anneal Browser Test #{count}</h1>".encode())
            return
        self.send_response(404)
        self.end_headers()

http.server.HTTPServer(("127.0.0.1", 18445), Handler).serve_forever()
"#,
    );

    let web_label = Label::parse("//web:web").unwrap();
    let web_attrs = Attrs::builder()
        .strings("srcs", ["server.py"])
        .strings("toolchains", ["python"])
        .string("cmd", "python3 -u server.py")
        .value(
            "readiness",
            dict([
                ("kind", s("http")),
                ("port", AttrValue::Int(18445)),
                ("path", s("/healthz")),
                ("expect_body", s("ok")),
            ]),
        )
        .value(
            "export_env",
            dict([("APP_URL", s("${ANNEAL_SERVICE_WEB_URL}"))]),
        )
        .build();
    let web_analysis = Service
        .analyze(&tc.context(
            web_label.clone(),
            &web_attrs,
            &cfg,
            &dir,
            fx.exec.cas(),
            &[],
        ))
        .unwrap();
    let web_deps = [ResolvedDep {
        label: web_label.clone(),
        providers: web_analysis.providers,
    }];

    // 1. Missing/empty `services` fails closed.
    let no_svc = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![]))
        .string("cmd", "true")
        .build();
    let err = BrowserTest
        .analyze(&tc.context(
            Label::parse("//web:no_svc").unwrap(),
            &no_svc,
            &cfg,
            &dir,
            fx.exec.cas(),
            &[],
        ))
        .unwrap_err();
    assert!(err.to_string().contains("services"), "{err}");

    // 2. Missing pinned browser toolchain fails closed EVEN WITH `host_toolchains = true`
    //    (proving no ambient host browser fallback).
    let unpinned_attrs = Attrs::builder()
        .strings("toolchains", ["browser-missing-fixture"])
        .value("services", AttrValue::LabelList(vec![web_label.clone()]))
        .string("cmd", "true")
        .build();
    let err = BrowserTest
        .analyze(
            &tc.context(
                Label::parse("//web:unpinned").unwrap(),
                &unpinned_attrs,
                &cfg,
                &dir,
                fx.exec.cas(),
                &web_deps,
            )
            .with_host_toolchains(true),
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("pinned browser toolchain `browser-missing-fixture`"),
        "expected fail-closed pinned browser error, got: {err}"
    );

    // 3. Overriding pinned browser env vars in user `env` is rejected.
    let bad_env_attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![web_label.clone()]))
        .value(
            "env",
            dict([("PLAYWRIGHT_BROWSERS_PATH", s("/tmp/host-browsers"))]),
        )
        .string("cmd", "true")
        .build();
    let err = BrowserTest
        .analyze(&tc.context(
            Label::parse("//web:bad_env").unwrap(),
            &bad_env_attrs,
            &cfg,
            &dir,
            fx.exec.cas(),
            &web_deps,
        ))
        .unwrap_err();
    assert!(
        err.to_string().contains("PLAYWRIGHT_BROWSERS_PATH"),
        "{err}"
    );

    // 4. Pin a local `[toolchains.playwright-fixture]` in `anneal.toml` and verify:
    //    - `LocalIpc::PrivateLoopback`, `!allows_network()`, `CachePolicy::NonCacheable`
    //    - macOS fails closed with `IsolatedLoopbackUnavailable`
    //    - Linux executes inside private loopback, verifies pinned browser env +
    //      isolated `127.0.0.1` / `localhost` + host loopback unreachable + fresh state.
    let pw_root = fx.pkg("pw_pinned");
    let pw_browsers = pw_root.join("browsers");
    std::fs::create_dir_all(&pw_browsers).unwrap();
    fx.write_exec(
        "pw_pinned",
        "bin/playwright-driver",
        r#"#!/bin/sh
set -eu
echo "PINNED_PLAYWRIGHT_DRIVER_OK"
"#,
    );
    fx.write(
        "",
        "anneal.toml",
        &format!(
            r#"[toolchains.playwright-fixture]
root = "pw_pinned"
tools = {{ "playwright-driver" = "bin/playwright-driver" }}
env = {{ PLAYWRIGHT_BROWSERS_PATH = "{}" }}
"#,
            pw_browsers.display()
        ),
    );

    let host_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host_port = host_listener.local_addr().unwrap().port();

    fx.write(
        "web",
        "e2e.py",
        &format!(
            r#"
import os, socket, subprocess, urllib.request

assert os.environ["PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD"] == "1"
assert os.environ["PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS"] == "true"
assert os.environ["ANNEAL_BROWSER_TEST"] == "1"
assert os.environ["PLAYWRIGHT_BROWSERS_PATH"].endswith("browsers")
assert os.environ["APP_URL"] == "http://127.0.0.1:18445"

out = subprocess.check_output(["playwright-driver"], text=True).strip()
assert out == "PINNED_PLAYWRIGHT_DRIVER_OK", out

with urllib.request.urlopen(os.environ["APP_URL"] + "/", timeout=2) as r:
    body = r.read().decode()
    assert body == "<h1>Anneal Browser Test #1</h1>", body

with urllib.request.urlopen("http://localhost:18445/healthz", timeout=2) as r:
    assert r.read() == b"ok"

# Host loopback must NOT be reachable from inside private netns.
try:
    with socket.create_connection(("127.0.0.1", {host_port}), timeout=0.5):
        raise AssertionError("leaked host loopback access!")
except OSError:
    pass

print("BROWSER_E2E_OK")
"#
        ),
    );

    let bt_attrs = Attrs::builder()
        .strings("srcs", ["e2e.py"])
        .strings("toolchains", ["python", "playwright-fixture"])
        .value("services", AttrValue::LabelList(vec![web_label]))
        .value("timeout_ms", AttrValue::Int(30_000))
        .string("cmd", "python3 e2e.py")
        .build();
    let bt_analysis = BrowserTest
        .analyze(&tc.context(
            Label::parse("//web:ui_e2e").unwrap(),
            &bt_attrs,
            &cfg,
            &dir,
            fx.exec.cas(),
            &web_deps,
        ))
        .unwrap();
    assert_eq!(bt_analysis.actions.len(), 1);
    let action = &bt_analysis.actions[0];
    assert_eq!(action.local_ipc(), LocalIpc::PrivateLoopback);
    assert!(!action.allows_network());
    assert_eq!(action.cache_policy(), CachePolicy::NonCacheable);

    #[cfg(target_os = "macos")]
    {
        let err = fx.exec.execute(action).unwrap_err();
        assert!(
            matches!(
                err,
                ExecError::Sandbox(SandboxError::IsolatedLoopbackUnavailable { .. })
            ),
            "expected macOS fail-closed IsolatedLoopbackUnavailable, got: {err:?}"
        );
    }

    #[cfg(target_os = "linux")]
    {
        for run_idx in 0..2 {
            let res = fx.exec.execute(action).unwrap();
            let log = fx.test_log(&res);
            assert!(
                !res.cache_hit,
                "browser_test must never cache (run {run_idx})"
            );
            assert_eq!(
                res.test_exit_code,
                Some(0),
                "Linux browser_test failed on run {run_idx}:\n{log}"
            );
            assert!(log.contains("BROWSER_E2E_OK"), "{log}");
        }
    }

    drop(host_listener);
}

#[test]
fn validation_rejects_invalid_service_extensions_and_cache_opt_ins() {
    let fx = Fixture::new();
    let cfg = host_config();
    let tc = TestContext::new();
    let vdir = fx.pkg("val");

    // Helper service
    let svc_label = Label::parse("//val:svc").unwrap();
    let svc_attrs = Attrs::builder().string("cmd", "true").build();
    let svc = Service
        .analyze(&tc.context(
            svc_label.clone(),
            &svc_attrs,
            &cfg,
            &vdir,
            fx.exec.cas(),
            &[],
        ))
        .unwrap();
    let svc_deps = [ResolvedDep {
        label: svc_label.clone(),
        providers: svc.providers,
    }];

    // 1. `init_sql` on non-postgres service rejected.
    fx.write("val", "schema.sql", "SELECT 1;");
    let bad_init_sql = Attrs::builder()
        .string("cmd", "true")
        .strings("init_sql", ["schema.sql"])
        .build();
    let err = Service
        .analyze(&tc.context(
            Label::parse("//val:bad_sql").unwrap(),
            &bad_init_sql,
            &cfg,
            &vdir,
            fx.exec.cas(),
            &[],
        ))
        .unwrap_err();
    assert!(err.to_string().contains("init_sql"), "{err}");

    // 2. Empty `init_cmd` rejected.
    let bad_init_cmd = Attrs::builder()
        .string("cmd", "true")
        .string("init_cmd", "   ")
        .build();
    let err = Service
        .analyze(&tc.context(
            Label::parse("//val:bad_cmd").unwrap(),
            &bad_init_cmd,
            &cfg,
            &vdir,
            fx.exec.cas(),
            &[],
        ))
        .unwrap_err();
    assert!(err.to_string().contains("init_cmd"), "{err}");

    // 3. `npm_workspace` / `pnpm_workspace` reject `deterministic = True` with services,
    //    `services` on build scripts, `services` without test scripts, and reserved env keys.
    let js_dir = fx.pkg("jsval");
    fx.write(
        "jsval",
        "package.json",
        r#"{"name":"jsval","version":"1.0.0","scripts":{"test":"node -e ''","build":"node -e ''"}}"#,
    );
    fx.write(
        "jsval",
        "package-lock.json",
        r#"{"name":"jsval","version":"1.0.0","lockfileVersion":3,"packages":{"":{}}}"#,
    );
    fx.write(
        "jsval",
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );

    let cases: Vec<(&str, Attrs, &str)> = vec![
        (
            "det_with_svc",
            Attrs::builder()
                .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
                .value(
                    "scripts",
                    dict([(
                        "test",
                        dict([
                            ("kind", s("test")),
                            ("deterministic", AttrValue::Bool(true)),
                        ]),
                    )]),
                )
                .build(),
            "deterministic",
        ),
        (
            "build_with_svc",
            Attrs::builder()
                .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
                .value(
                    "scripts",
                    dict([(
                        "build",
                        dict([
                            ("kind", s("build")),
                            ("outputs", AttrValue::StringList(vec!["a.txt".into()])),
                            ("services", AttrValue::Bool(true)),
                        ]),
                    )]),
                )
                .build(),
            "only \"test\" scripts",
        ),
        (
            "svc_without_test",
            Attrs::builder()
                .value("services", AttrValue::LabelList(vec![svc_label.clone()]))
                .value(
                    "scripts",
                    dict([(
                        "build",
                        dict([
                            ("kind", s("build")),
                            ("outputs", AttrValue::StringList(vec!["a.txt".into()])),
                        ]),
                    )]),
                )
                .build(),
            "requires at least one",
        ),
        (
            "script_svc_without_target",
            Attrs::builder()
                .value(
                    "scripts",
                    dict([(
                        "test",
                        dict([("kind", s("test")), ("services", AttrValue::Bool(true))]),
                    )]),
                )
                .build(),
            "declares no `services`",
        ),
        (
            "reserved_env",
            Attrs::builder()
                .value("env", dict([("npm_config_offline", s("false"))]))
                .value("scripts", dict([("test", dict([("kind", s("test"))]))]))
                .build(),
            "reserved isolation variable",
        ),
    ];

    for (name, attrs, expected) in cases {
        for (rule_name, rule) in [
            ("npm", &NpmWorkspace as &dyn Rule),
            ("pnpm", &PnpmWorkspace as &dyn Rule),
        ] {
            let err = rule
                .analyze(&tc.context(
                    Label::parse(&format!("//jsval:{rule_name}_{name}")).unwrap(),
                    &attrs,
                    &cfg,
                    &js_dir,
                    fx.exec.cas(),
                    &svc_deps,
                ))
                .unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "{rule_name}/{name}: expected {expected:?} in {err}"
            );
        }
    }

    // 4. `cargo_workspace` rejects inputs under reserved `.anneal-services` when `services` set.
    let rs_dir = fx.pkg("rsval");
    fx.write(
        "rsval",
        "Cargo.toml",
        "[package]\nname = \"rsval\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    fx.write("rsval", "src/lib.rs", "pub fn ok() {}\n");
    fx.write("rsval", ".anneal-services/conflict.txt", "bad");
    let _ = Path::new(&rs_dir);
    let rs_attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![svc_label]))
        .build();
    let err = CargoWorkspace
        .analyze(&tc.context(
            Label::parse("//rsval:ws").unwrap(),
            &rs_attrs,
            &cfg,
            &rs_dir,
            fx.exec.cas(),
            &svc_deps,
        ))
        .unwrap_err();
    assert!(err.to_string().contains(".anneal-services"), "{err}");
}

#[test]
fn service_polyglot_example_executes_end_to_end() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let example_root = repo_root.join("examples/service-polyglot");
    assert!(example_root.is_dir(), "missing {}", example_root.display());

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let cfg = host_config();
    let tc = TestContext::new();

    // 1. Analyze `//server:ws` (`cargo_workspace`) and select `[bin:kv-server]`.
    let server_dir = example_root.join("server");
    let ws_label = Label::parse("//server:ws").unwrap();
    let ws_analysis = CargoWorkspace
        .analyze(&tc.context(
            ws_label,
            &Attrs::default(),
            &cfg,
            &server_dir,
            exec.cas(),
            &[],
        ))
        .unwrap();
    let bin_label = Label::parse("//server:ws[bin:kv-server]").unwrap();
    let bin_providers = ws_analysis
        .providers
        .select("bin:kv-server")
        .expect("examples/service-polyglot //server:ws must expose bin:kv-server");

    // 2. Analyze `//server:kv` (`service` with `executable`, `readiness`, `init_cmd`).
    let kv_label = Label::parse("//server:kv").unwrap();
    let kv_attrs = Attrs::builder()
        .label("executable", bin_label.clone())
        .strings("args", ["--sock", "${ANNEAL_SERVICE_SOCK}"])
        .strings("srcs", ["seed.py"])
        .strings("toolchains", ["python"])
        .string("init_cmd", "python3 seed.py")
        .value(
            "export_env",
            dict([("KV_SOCKET", s("${ANNEAL_SERVICE_SOCK}"))]),
        )
        .value(
            "readiness",
            dict([
                ("kind", s("http")),
                ("path", s("/healthz")),
                ("status", AttrValue::Int(200)),
                ("expect_body", s("ok")),
            ]),
        )
        .build();
    let kv_deps = [ResolvedDep {
        label: bin_label,
        providers: bin_providers,
    }];
    let kv_analysis = Service
        .analyze(&tc.context(
            kv_label.clone(),
            &kv_attrs,
            &cfg,
            &server_dir,
            exec.cas(),
            &kv_deps,
        ))
        .unwrap();

    let svc_deps = [ResolvedDep {
        label: kv_label.clone(),
        providers: kv_analysis.providers,
    }];

    // 3. Analyze `//rust_client:client`, `//npm_client:web_npm`, and `//pnpm_client:web_pnpm`.
    let rs_attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![kv_label.clone()]))
        .build();
    let rs_analysis = CargoWorkspace
        .analyze(&tc.context(
            Label::parse("//rust_client:client").unwrap(),
            &rs_attrs,
            &cfg,
            &example_root.join("rust_client"),
            exec.cas(),
            &svc_deps,
        ))
        .unwrap();

    let js_attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![kv_label]))
        .value("scripts", dict([("test", dict([("kind", s("test"))]))]))
        .build();
    let npm_analysis = NpmWorkspace
        .analyze(&tc.context(
            Label::parse("//npm_client:web_npm").unwrap(),
            &js_attrs,
            &cfg,
            &example_root.join("npm_client"),
            exec.cas(),
            &svc_deps,
        ))
        .unwrap();
    let pnpm_analysis = PnpmWorkspace
        .analyze(&tc.context(
            Label::parse("//pnpm_client:web_pnpm").unwrap(),
            &js_attrs,
            &cfg,
            &example_root.join("pnpm_client"),
            exec.cas(),
            &svc_deps,
        ))
        .unwrap();

    // Execute the combined build + Cargo/npm/pnpm test graph!
    let mut actions = Vec::new();
    actions.extend(
        ws_analysis
            .actions
            .into_iter()
            .filter(|a| a.name().starts_with("cargo_workspace build ")),
    );
    actions.extend(
        rs_analysis
            .actions
            .into_iter()
            .filter(|a| a.is_test() || a.name().starts_with("cargo_workspace test-compile ")),
    );
    actions.extend(npm_analysis.actions);
    actions.extend(pnpm_analysis.actions);

    let results = exec.execute_graph(&actions).unwrap();
    let mut test_count = 0usize;
    for (action, res) in actions.iter().zip(results.iter()) {
        if action.is_test() {
            test_count += 1;
            let digest = res.outputs.get(TEST_RESULT_OUTPUT).unwrap();
            let bytes = exec.cas().get(digest).unwrap().unwrap();
            let log = String::from_utf8_lossy(&bytes);
            assert_eq!(
                res.test_exit_code,
                Some(0),
                "example test `{}` failed:\n{log}",
                action.name()
            );
        } else {
            assert_eq!(
                res.exit_code,
                0,
                "example action `{}` failed",
                action.name()
            );
        }
    }
    assert_eq!(
        test_count, 5,
        "expected Cargo unit, Cargo doc, Cargo integration, npm test, and pnpm test"
    );
}
