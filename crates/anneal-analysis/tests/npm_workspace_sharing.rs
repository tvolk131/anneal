//! Reuse, isolation, and invalidation tests for `npm_workspace` locked installs.
//!
//! Verifies that `npm_workspace` publishes an immutable `node_modules` tree via
//! `local_extraction` (exposed under `[env]`), shares fetches and installs across
//! sibling targets, cross-package targets, and separate worktrees sharing a store,
//! isolates sandboxes from mutations without shared writable state, and invalidates
//! cleanly on manifest/lockfile changes while ignoring application source edits.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use anneal_action::{Action, CachePolicy, ExpectedHash};
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{AxisValues, Configuration, Digest, Label, OptLevel, Platform, Sha512Digest};
use anneal_exec::tree::{decode_manifest, TreeEntryKind};
use anneal_exec::LocalExecutor;
use anneal_loader::{load_package, load_workspace};
use anneal_rules::builtin_rules;

fn debug() -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    )
}

fn encode_base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Build a real gzip-compressed npm tarball (`package/package.json`, `index.js`, `cli.js`).
fn make_npm_tgz(value: u32) -> (Vec<u8>, String) {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("package");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("package.json"),
        "{\"name\":\"tiny\",\"version\":\"1.0.0\",\"main\":\"index.js\",\"bin\":{\"tiny\":\"cli.js\"}}\n",
    )
    .unwrap();
    fs::write(pkg.join("index.js"), format!("module.exports = {value};\n")).unwrap();
    fs::write(
        pkg.join("cli.js"),
        format!("#!/usr/bin/env node\nif (require('./index') !== {value}) process.exit(1);\n"),
    )
    .unwrap();
    let tgz_path = dir.path().join("tiny-1.0.0.tgz");
    let status = std::process::Command::new("tar")
        .args(["czf", tgz_path.to_str().unwrap(), "package"])
        .current_dir(dir.path())
        .status()
        .expect("tar available");
    assert!(status.success(), "tar czf failed");
    let bytes = fs::read(&tgz_path).unwrap();
    let sha = Sha512Digest::of(&bytes);
    let sri = format!("sha512-{}", encode_base64(sha.as_bytes()));
    (bytes, sri)
}

/// Serve `body` on exactly one HTTP/1.1 connection on loopback, counting requests.
fn serve_once(body: Vec<u8>) -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        hits_clone.fetch_add(1, Ordering::SeqCst);
        let mut req = [0u8; 1024];
        let _ = stream.read(&mut req);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(header.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        stream.flush().unwrap();
    });
    (format!("http://{addr}/tiny-1.0.0.tgz"), hits, handle)
}

/// Redirect `npm_workspace fetch` actions' transport URL to a loopback server while
/// preserving the exact output path, platform independence, and SHA-512 pin.
fn redirect_npm_fetches(actions: &mut [Action], local_url: &str) -> usize {
    let mut count = 0;
    for action in actions.iter_mut() {
        if action.name().starts_with("npm_workspace fetch ") {
            let CachePolicy::FixedOutput {
                expected: ExpectedHash::Sha512(pin),
            } = action.cache_policy()
            else {
                panic!("expected SHA-512 fixed-output fetch: {}", action.name());
            };
            let out_path = action.outputs()["tgz"].clone();
            *action = Action::builder(action.name(), Vec::<String>::new())
                .output("tgz", out_path)
                .platform_independent()
                .fetch_sha512(local_url.to_owned(), pin)
                .try_build()
                .unwrap();
            count += 1;
        }
    }
    count
}

fn lock_for_tiny(sri: &str) -> String {
    let url = "https://registry.npmjs.org/tiny/-/tiny-1.0.0.tgz";
    format!(
        r#"{{
  "lockfileVersion": 3,
  "packages": {{
    "": {{"name": "app", "version": "1.0.0", "dependencies": {{"tiny": "1.0.0"}}}},
    "node_modules/tiny": {{"version": "1.0.0", "resolved": "{url}", "integrity": "{sri}", "bin": {{"tiny": "cli.js"}}}}
  }}
}}"#
    )
}

fn idx(actions: &[Action], needle: &str) -> usize {
    actions
        .iter()
        .position(|a| a.name().starts_with(needle))
        .unwrap_or_else(|| {
            let names: Vec<_> = actions.iter().map(Action::name).collect();
            panic!("no action starting with {needle:?} in {names:?}")
        })
}

/// Mirrors `scripts/replay-locked-fastapi.py`: two `npm_workspace` targets in the
/// same package (`client` and `app`, where `app` consumes `client` via `data`) must
/// emit only ONE fetch and ONE `npm ci` install, with no duplicate work or collision.
#[test]
fn same_package_dependent_targets_share_single_fetch_and_install() {
    let (tgz_bytes, sri) = make_npm_tgz(42);
    let (local_url, hits, server) = serve_once(tgz_bytes);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let frontend = root.join("frontend");
    fs::create_dir(&frontend).unwrap();
    fs::write(
        frontend.join("package.json"),
        r#"{
  "name": "app",
  "version": "1.0.0",
  "dependencies": {"tiny": "1.0.0"},
  "scripts": {
    "generate-client": "node gen.js",
    "typecheck": "tiny",
    "test": "node test.js"
  }
}"#,
    )
    .unwrap();
    fs::write(frontend.join("package-lock.json"), lock_for_tiny(&sri)).unwrap();
    fs::write(
        frontend.join("gen.js"),
        r#"const fs = require("node:fs");
const tiny = require("tiny");
fs.mkdirSync("src/client", { recursive: true });
fs.writeFileSync("src/client/sdk.js", `module.exports = ${tiny};\n`);
"#,
    )
    .unwrap();
    fs::write(
        frontend.join("test.js"),
        r#"const assert = require("node:assert");
assert.strictEqual(require("tiny"), 42);
assert.strictEqual(require("./src/client/sdk"), 42);
"#,
    )
    .unwrap();
    fs::write(
        frontend.join("BUILD"),
        r#"npm_workspace(
    name = "client",
    scripts = {
        "generate-client": {"kind": "build", "output_dirs": ["src/client"], "deterministic": True},
    },
)

npm_workspace(
    name = "app",
    data = {"//frontend:client": "src/client"},
    scripts = {
        "typecheck": {"kind": "build"},
        "test": {"kind": "test"},
    },
)
"#,
    )
    .unwrap();

    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let graph = load_package(root, "frontend", &registry).unwrap();
    let app_label = Label::parse("//frontend:app").unwrap();
    let g = Analyzer::new(&graph, &registry, &debug(), root, exec.cas())
        .analyze(&app_label)
        .unwrap();

    let mut actions = demanded_actions(&g, &app_label, true);
    let fetch_count = redirect_npm_fetches(&mut actions, &local_url);
    let install_count = actions
        .iter()
        .filter(|a| a.name().starts_with("npm_workspace install "))
        .count();
    assert_eq!(fetch_count, 1, "two sibling targets must fetch once");
    assert_eq!(install_count, 1, "two sibling targets must install once");

    let install_idx = idx(&actions, "npm_workspace install //frontend:client");
    assert!(actions[install_idx].is_local_extraction());
    assert!(actions[install_idx].state_owner().is_none());
    assert!(actions[install_idx].outputs().contains_key("node_modules"));

    let results = exec.execute_graph(&actions).unwrap();
    server.join().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    for (a, r) in actions.iter().zip(&results) {
        assert!(r.success(), "{} failed: {:?}", a.name(), r.failure_output);
    }
    assert_eq!(
        results[idx(&actions, "npm_workspace test //frontend:app test")].test_exit_code,
        Some(0)
    );
    assert!(!frontend.join("node_modules").exists());
}

/// Independent sibling targets in one package and a cross-package target without its
/// own lockfile can share one `[env]` installation via `node_modules = "//..."`.
#[test]
fn explicit_node_modules_shares_env_across_independent_siblings_and_packages() {
    let (tgz_bytes, sri) = make_npm_tgz(42);
    let (local_url, hits, server) = serve_once(tgz_bytes);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let frontend = root.join("frontend");
    fs::create_dir(&frontend).unwrap();
    fs::write(
        frontend.join("package.json"),
        r#"{
  "name": "app",
  "version": "1.0.0",
  "dependencies": {"tiny": "1.0.0"},
  "scripts": {
    "lint": "node -e \"require('fs').writeFileSync('lint.txt', String(require('tiny')))\"",
    "test": "node -e \"if (require('tiny') !== 42) process.exit(1)\""
  }
}"#,
    )
    .unwrap();
    fs::write(frontend.join("package-lock.json"), lock_for_tiny(&sri)).unwrap();
    fs::write(
        frontend.join("BUILD"),
        r#"npm_workspace(name = "env")

npm_workspace(
    name = "lint",
    node_modules = "//frontend:env[env]",
    scripts = {"lint": {"kind": "build", "outputs": ["lint.txt"], "deterministic": True}},
)

npm_workspace(
    name = "app",
    node_modules = "//frontend:env",
    scripts = {"test": {"kind": "test"}},
)
"#,
    )
    .unwrap();

    // Cross-package consumer with no package-lock.json of its own.
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(
        other.join("package.json"),
        r#"{
  "name": "other",
  "version": "1.0.0",
  "scripts": {
    "build": "node -e \"require('fs').writeFileSync('other.txt', 'other=' + require('tiny'))\""
  }
}"#,
    )
    .unwrap();
    fs::write(
        other.join("BUILD"),
        r#"npm_workspace(
    name = "consumer",
    node_modules = "//frontend:env[env]",
    scripts = {"build": {"kind": "build", "outputs": ["other.txt"], "deterministic": True}},
)
"#,
    )
    .unwrap();

    let all = root.join("all");
    fs::create_dir(&all).unwrap();
    fs::write(
        all.join("BUILD"),
        r#"genrule(
    name = "combined",
    deps = ["//frontend:lint", "//other:consumer"],
    outs = ["out.txt"],
    cmd = "cat lint.txt other.txt > $(OUTS)",
    deterministic = True,
)
"#,
    )
    .unwrap();

    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let graph = load_workspace(root, &registry).unwrap();
    let combined = Label::parse("//all:combined").unwrap();
    let g = Analyzer::new(&graph, &registry, &debug(), root, exec.cas())
        .analyze(&combined)
        .unwrap();

    let absent = g
        .source_index()
        .owners("other/package-lock.json".as_ref())
        .unwrap();
    assert!(absent
        .probed
        .contains(&Label::parse("//other:consumer").unwrap()));

    let mut actions = demanded_actions(&g, &combined, false);
    assert_eq!(redirect_npm_fetches(&mut actions, &local_url), 1);
    assert_eq!(
        actions
            .iter()
            .filter(|a| a.name().starts_with("npm_workspace install "))
            .count(),
        1
    );

    let results = exec.execute_graph(&actions).unwrap();
    server.join().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    for (a, r) in actions.iter().zip(&results) {
        assert!(r.success(), "{} failed: {:?}", a.name(), r.failure_output);
    }
    let combined_out = exec
        .cas()
        .get(&results[idx(&actions, "genrule //all:combined")].outputs["out.txt"])
        .unwrap()
        .unwrap();
    assert_eq!(combined_out, b"42other=42");

    // `//frontend:app` (referencing bare `//frontend:env`) hits the cached install
    // with no HTTP server running.
    let app = Label::parse("//frontend:app").unwrap();
    let g_app = Analyzer::new(&graph, &registry, &debug(), root, exec.cas())
        .analyze(&app)
        .unwrap();
    let mut app_actions = demanded_actions(&g_app, &app, true);
    redirect_npm_fetches(&mut app_actions, &local_url);
    let app_results = exec.execute_graph(&app_actions).unwrap();
    assert!(app_results[idx(&app_actions, "npm_workspace install //frontend:env")].cache_hit);
    assert_eq!(
        app_results[idx(&app_actions, "npm_workspace test //frontend:app test")].test_exit_code,
        Some(0)
    );
    // `node_modules` is an immutable env tree, never mirrored as routed data.
    assert!(g_app
        .routed_data(&app)
        .unwrap_or_default()
        .iter()
        .all(|a| !a.path.ends_with("node_modules")));
}

#[test]
fn rejects_invalid_node_modules_provider_and_data_collision() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pkg = root.join("pkg");
    fs::create_dir(&pkg).unwrap();
    fs::write(pkg.join("dummy.txt"), "hi").unwrap();
    fs::write(
        pkg.join("package.json"),
        r#"{"name":"pkg","version":"1.0.0","scripts":{"check":"true"}}"#,
    )
    .unwrap();
    fs::write(
        pkg.join("package-lock.json"),
        r#"{"lockfileVersion":3,"packages":{"":{"name":"pkg","version":"1.0.0"}}}"#,
    )
    .unwrap();
    fs::write(
        pkg.join("BUILD"),
        r#"filegroup(name = "fg", srcs = ["dummy.txt"])

npm_workspace(
    name = "bad_provider",
    node_modules = "//pkg:fg",
    scripts = {"check": {"kind": "build"}},
)

npm_workspace(
    name = "bad_data",
    data = {"//pkg:fg": "node_modules/clash.txt"},
    scripts = {"check": {"kind": "build"}},
)
"#,
    )
    .unwrap();

    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let graph = load_package(root, "pkg", &registry).unwrap();

    let err1 = Analyzer::new(&graph, &registry, &debug(), root, exec.cas())
        .analyze(&Label::parse("//pkg:bad_provider").unwrap())
        .unwrap_err()
        .to_string();
    assert!(
        err1.contains("npm_workspace installation tree"),
        "unexpected error: {err1}"
    );

    let err2 = Analyzer::new(&graph, &registry, &debug(), root, exec.cas())
        .analyze(&Label::parse("//pkg:bad_data").unwrap())
        .unwrap_err()
        .to_string();
    assert!(
        err2.contains("collides with `node_modules`"),
        "unexpected error: {err2}"
    );
}

/// Two separate checkouts sharing only `.anneal/store` (with different package and
/// target names!) reuse both the SHA-512 fetch and `npm_workspace install` cache,
/// stay completely isolated from script mutations to `node_modules`, and invalidate
/// on manifest/lockfile changes while ignoring JS source edits.
#[test]
fn shared_store_reuses_fetch_and_install_across_worktrees_with_isolation_and_invalidation() {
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

    let (tgz_v1, sri_v1) = make_npm_tgz(42);
    let (url_v1, hits_v1, server_v1) = serve_once(tgz_v1);
    let lock_v1 = lock_for_tiny(&sri_v1);

    let write_pkg = |root: &Path, pkg_dir: &str, target: &str, lock: &str| {
        let dir = root.join(pkg_dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{
  "name": "app",
  "version": "1.0.0",
  "dependencies": {"tiny": "1.0.0"},
  "scripts": {"build": "node build.js"}
}"#,
        )
        .unwrap();
        fs::write(dir.join("package-lock.json"), lock).unwrap();
        // Deliberately attempt to mutate node_modules inside the script sandbox.
        // On Linux (read-only mount) mutation fails with EROFS; on macOS (private CoW
        // clone) even chmod+write mutates only the transient sandbox, never CAS or peers.
        fs::write(
            dir.join("build.js"),
            r#"const fs = require("node:fs");
const value = require("tiny");
fs.writeFileSync("answer.txt", String(value + 0));
const modPath = require.resolve("tiny");
try {
    fs.chmodSync(modPath, 0o644);
    fs.writeFileSync(modPath, "module.exports = 9999;\n");
} catch (_) {}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("BUILD"),
            format!(
                r#"npm_workspace(
    name = "{target}",
    scripts = {{"build": {{"kind": "build", "outputs": ["answer.txt"]}}}},
)"#
            ),
        )
        .unwrap();
    };

    write_pkg(wt_a.path(), "web_a", "client", &lock_v1);
    write_pkg(wt_b.path(), "web_b", "app", &lock_v1);

    let run = |root: &Path,
               exec: &LocalExecutor,
               pkg: &str,
               target: &str,
               local_url: &str|
     -> (bool, bool, Digest, Vec<u8>) {
        let registry = builtin_rules();
        let graph = load_package(root, pkg, &registry).unwrap();
        let label = Label::parse(&format!("//{pkg}:{target}")).unwrap();
        let g = Analyzer::new(&graph, &registry, &debug(), root, exec.cas())
            .analyze(&label)
            .unwrap();
        let mut actions = demanded_actions(&g, &label, false);
        redirect_npm_fetches(&mut actions, local_url);
        let results = exec.execute_graph(&actions).unwrap();
        for (a, r) in actions.iter().zip(&results) {
            assert!(r.success(), "{} failed: {:?}", a.name(), r.failure_output);
        }
        let fetch = idx(&actions, "npm_workspace fetch ");
        let install = idx(&actions, "npm_workspace install ");
        let build = idx(&actions, "npm_workspace build ");
        let answer = exec
            .cas()
            .get(&results[build].outputs["answer.txt"])
            .unwrap()
            .unwrap();
        (
            results[fetch].cache_hit,
            results[install].cache_hit,
            results[install].outputs["node_modules"],
            answer,
        )
    };

    // 1. Cold run in worktree A (`//web_a:client`) populates shared store.
    let (fetch_hit_a, install_hit_a, tree_a, answer_a) =
        run(wt_a.path(), &exec_a, "web_a", "client", &url_v1);
    server_v1.join().unwrap();
    assert!(!fetch_hit_a);
    assert!(!install_hit_a);
    assert_eq!(hits_v1.load(Ordering::SeqCst), 1);
    assert_eq!(answer_a, b"42");

    // Verify CAS immutability and absence of sandbox paths in the captured tree.
    let expected_mod = b"module.exports = 42;\n";
    let mod_digest = Digest::of(expected_mod);
    assert_eq!(
        exec_a.cas().get(&mod_digest).unwrap().unwrap(),
        expected_mod
    );
    let wt_a_str = wt_a.path().to_string_lossy();
    for entry in decode_manifest(exec_a.cas(), &tree_a).unwrap() {
        if let TreeEntryKind::File { digest, .. } = entry.kind {
            let bytes = exec_a.cas().get(&digest).unwrap().unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(wt_a_str.as_ref()),
                "node_modules entry {} leaked checkout path",
                entry.path.display()
            );
        }
    }

    // 2. Worktree B (`//web_b:app`, DIFFERENT package & target name, server stopped!)
    //    hits BOTH fetch and install caches and reads uncorrupted `tiny === 42`.
    let (fetch_hit_b, install_hit_b, tree_b, answer_b) =
        run(wt_b.path(), &exec_b, "web_b", "app", &url_v1);
    assert!(
        fetch_hit_b,
        "worktree B must hit shared SHA-512 fetch cache"
    );
    assert!(
        install_hit_b,
        "worktree B must hit shared local_extraction install cache"
    );
    assert_eq!(tree_a, tree_b);
    assert_eq!(answer_b, b"42");

    // 3. Application source edit in worktree B: install MUST remain a cache hit.
    let build_js = wt_b.path().join("web_b/build.js");
    fs::write(
        &build_js,
        fs::read_to_string(&build_js).unwrap().replace("+ 0", "+ 1"),
    )
    .unwrap();
    let (fetch_hit_src, install_hit_src, tree_src, answer_src) =
        run(wt_b.path(), &exec_b, "web_b", "app", &url_v1);
    assert!(fetch_hit_src);
    assert!(
        install_hit_src,
        "editing JS source must NOT invalidate npm install"
    );
    assert_eq!(tree_src, tree_a);
    assert_eq!(answer_src, b"43");

    // 4. Editing package.json invalidates install, while fetch STILL hits cache.
    let pkg_json = wt_b.path().join("web_b/package.json");
    fs::write(
        &pkg_json,
        fs::read_to_string(&pkg_json).unwrap().replace(
            "\"name\": \"app\"",
            "\"name\": \"app\", \"description\": \"updated\"",
        ),
    )
    .unwrap();
    let (fetch_hit_pkg, install_hit_pkg, _tree_pkg, answer_pkg) =
        run(wt_b.path(), &exec_b, "web_b", "app", &url_v1);
    assert!(
        fetch_hit_pkg,
        "unchanged tarball must still hit fetch cache"
    );
    assert!(
        !install_hit_pkg,
        "editing package.json must invalidate npm install"
    );
    assert_eq!(answer_pkg, b"43");

    // 5. Updating package-lock.json to a new tarball invalidates fetch and install.
    let (tgz_v2, sri_v2) = make_npm_tgz(99);
    let (url_v2, hits_v2, server_v2) = serve_once(tgz_v2);
    fs::write(
        wt_b.path().join("web_b/package-lock.json"),
        lock_for_tiny(&sri_v2),
    )
    .unwrap();
    let (fetch_hit_v2, install_hit_v2, tree_v2, answer_v2) =
        run(wt_b.path(), &exec_b, "web_b", "app", &url_v2);
    server_v2.join().unwrap();
    assert_eq!(hits_v2.load(Ordering::SeqCst), 1);
    assert!(!fetch_hit_v2);
    assert!(!install_hit_v2);
    assert_ne!(tree_v2, tree_a);
    assert_eq!(answer_v2, b"100");
}
