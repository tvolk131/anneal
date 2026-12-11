//! Phase 4 / `pnpm_workspace` script layer: declared `scripts` become per-script
//! actions that run against the restored `node_modules` (`docs/pnpm-workspace.md` §2–5).
//! A `test`-kind script captures its run and always exits 0 (failure is recorded data);
//! a `build`-kind script declares outputs and exposes them as a provider. Both are
//! `SnapshotConsuming`: they restore `install`'s snapshot read-only and never cache.

use anneal_action::Action;
use anneal_analysis::Analyzer;
use anneal_core::{AxisValues, Configuration, Label, OptLevel, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_package;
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

/// A zero-dependency package with a `test` script (asserts + prints a marker) and a
/// `build` script (writes a declared output). The lockfile is generated without
/// installing; the install action builds `node_modules` in the sandbox.
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("app");
    std::fs::create_dir_all(&app).unwrap();

    std::fs::write(
        app.join("package.json"),
        "{\n  \"name\": \"app\",\n  \"version\": \"0.0.0\",\n  \"private\": true,\n  \
         \"scripts\": { \"test\": \"node test.js\", \"build\": \"node build.js\" }\n}\n",
    )
    .unwrap();
    std::fs::write(
        app.join("test.js"),
        "const assert = require('node:assert');\n\
         assert.strictEqual(1 + 1, 2);\n\
         console.log('PNPM_TEST_RAN');\n",
    )
    .unwrap();
    std::fs::write(
        app.join("build.js"),
        "require('node:fs').writeFileSync('dist.txt', 'built\\n');\n",
    )
    .unwrap();
    std::fs::write(
        app.join("BUILD"),
        "pnpm_workspace(\n    name = \"app\",\n    scripts = {\n        \
         \"test\": { \"kind\": \"test\" },\n        \
         \"build\": { \"kind\": \"build\", \"outputs\": [\"dist.txt\"] },\n    },\n)\n",
    )
    .unwrap();

    let status = std::process::Command::new("pnpm")
        .args(["install", "--lockfile-only", "--ignore-scripts"])
        .current_dir(&app)
        .status()
        .expect("pnpm available");
    assert!(status.success(), "pnpm install --lockfile-only failed");
    tmp
}

fn idx(actions: &[Action], needle: &str) -> usize {
    actions
        .iter()
        .position(|a| a.name().starts_with(needle))
        .unwrap_or_else(|| panic!("no action matching {needle:?}"))
}

#[test]
fn declared_scripts_run_against_the_installed_workspace() {
    let tmp = fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = debug();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//app:app").unwrap();

    let graph = load_package(root, "app", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&label)
        .unwrap();
    let actions: Vec<Action> = g.actions().cloned().collect();
    // install + one test + one build.
    assert_eq!(actions.len(), 3, "install + test + build");

    let results = exec.execute_graph(&actions).unwrap();

    // install succeeded (so node_modules was saved to the snapshot).
    let install = &results[idx(&actions, "pnpm_workspace install")];
    assert!(
        install.success(),
        "install failed (exit {})",
        install.exit_code
    );

    // The test script ran against the restored node_modules; it always exits 0, and the
    // captured output proves the script body actually executed and passed.
    let test = &results[idx(&actions, "pnpm_workspace test")];
    assert!(test.success(), "test action wrapper should always exit 0");
    let results_txt = String::from_utf8(
        exec.cas()
            .get(
                test.outputs
                    .get("results.txt")
                    .expect("results.txt captured"),
            )
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(
        results_txt.contains("PNPM_TEST_RAN"),
        "test script did not run; results:\n{results_txt}"
    );
    assert!(
        results_txt.contains("ANNEAL_TEST_EXIT=0"),
        "test should have passed (exit 0); results:\n{results_txt}"
    );

    // The build script produced its declared output, content-addressed in the CAS.
    let build = &results[idx(&actions, "pnpm_workspace build")];
    assert!(build.success(), "build failed (exit {})", build.exit_code);
    let dist = String::from_utf8(
        exec.cas()
            .get(build.outputs.get("dist.txt").expect("dist.txt captured"))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(dist, "built\n");

    // The build output is exposed as a provider for downstream consumers.
    let files = g
        .providers(&label)
        .expect("providers for the analyzed target")
        .files
        .as_ref()
        .expect("a file provider");
    assert!(
        files
            .files
            .iter()
            .any(|a| a.path == std::path::Path::new("dist.txt")),
        "build output should be provided"
    );
}

/// Serve `body` on one HTTP/1.1 connection on loopback and return `(url, server_handle)`.
fn serve_once(body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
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
    (format!("http://{addr}/tiny-1.0.0.tgz"), handle)
}

/// Build a real gzip-compressed npm package tarball (`package/package.json` + `package/index.js`)
/// using the host `tar`, returning `(tgz_bytes, sri_sha512)`.
fn make_npm_tgz() -> (Vec<u8>, String) {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("package");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        "{\"name\":\"tiny\",\"version\":\"1.0.0\",\"main\":\"index.js\"}\n",
    )
    .unwrap();
    std::fs::write(pkg.join("index.js"), "module.exports = 42;\n").unwrap();
    let tgz_path = dir.path().join("tiny-1.0.0.tgz");
    let status = std::process::Command::new("tar")
        .args(["czf", tgz_path.to_str().unwrap(), "package"])
        .current_dir(dir.path())
        .status()
        .expect("tar available");
    assert!(status.success(), "tar czf failed");
    let bytes = std::fs::read(&tgz_path).unwrap();
    let sha = anneal_core::Sha512Digest::of(&bytes);
    let sri = format!("sha512-{}", encode_base64(sha.as_bytes()));
    (bytes, sri)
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

#[test]
fn external_npm_fod_fetch_installs_offline_emits_tree_output_and_caches_deterministic_script() {
    let (tgz_bytes, sri) = make_npm_tgz();
    let (tarball_url, server) = serve_once(tgz_bytes);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();

    std::fs::write(
        app.join("package.json"),
        "{\n  \"name\": \"app\",\n  \"version\": \"0.0.0\",\n  \"private\": true,\n  \
         \"dependencies\": { \"tiny\": \"1.0.0\" },\n  \
         \"scripts\": { \"test\": \"node test.js\", \"build\": \"node build.js\" }\n}\n",
    )
    .unwrap();
    std::fs::write(
        app.join("pnpm-lock.yaml"),
        format!(
            "lockfileVersion: '9.0'\n\n\
             importers:\n  .:\n    dependencies:\n      tiny:\n        specifier: 1.0.0\n        version: 1.0.0\n\n\
             packages:\n\n  tiny@1.0.0:\n    resolution: {{integrity: {sri}, tarball: {tarball_url}}}\n\n\
             snapshots:\n  tiny@1.0.0: {{}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        app.join("test.js"),
        "const tiny = require('tiny');\n\
         if (tiny !== 42) process.exit(1);\n\
         console.log('TINY_DEP=' + tiny);\n",
    )
    .unwrap();
    std::fs::write(
        app.join("build.js"),
        "const fs = require('node:fs');\n\
         const tiny = require('tiny');\n\
         fs.mkdirSync('dist/sub', { recursive: true });\n\
         fs.writeFileSync('dist/sub/bundle.txt', 'answer=' + tiny + '\\n');\n",
    )
    .unwrap();
    std::fs::write(
        app.join("BUILD"),
        "pnpm_workspace(\n    name = \"app\",\n    scripts = {\n        \
         \"test\": { \"kind\": \"test\" },\n        \
         \"build\": { \"kind\": \"build\", \"output_dirs\": [\"dist\"], \"deterministic\": True },\n    },\n)\n\
         genrule(\n    name = \"verify_dist\",\n    deps = [\"//app:app\"],\n    outs = [\"out.txt\"],\n    \
         cmd = \"cat dist/sub/bundle.txt > $(OUTS)\",\n    deterministic = True,\n)\n",
    )
    .unwrap();

    let registry = builtin_rules();
    let cfg = debug();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let verify_label = Label::parse("//app:verify_dist").unwrap();
    let app_label = Label::parse("//app:app").unwrap();

    let graph = load_package(root, "app", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&verify_label)
        .unwrap();
    let actions: Vec<Action> = g.actions().cloned().collect();

    // Fetch + install + test + build + verify_dist.
    assert!(
        actions
            .iter()
            .any(|a| a.name() == "pnpm_workspace fetch tiny@1.0.0"),
        "expected FOD fetch for tiny@1.0.0; got {:?}",
        actions.iter().map(|a| a.name()).collect::<Vec<_>>()
    );

    let first = exec.execute_graph(&actions).unwrap();
    server.join().unwrap();
    for (a, r) in actions.iter().zip(&first) {
        assert!(
            r.success(),
            "action {} failed (exit {}): {:?}",
            a.name(),
            r.exit_code,
            r.failure_output
        );
    }

    // The test script imported `tiny` from the offline-installed node_modules!
    let test_res = &first[idx(&actions, "pnpm_workspace test")];
    let results_txt = String::from_utf8(
        exec.cas()
            .get(test_res.outputs.get("results.txt").unwrap())
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(
        results_txt.contains("TINY_DEP=42") && results_txt.contains("ANNEAL_TEST_EXIT=0"),
        "test script failed to load tiny@1.0.0:\n{results_txt}"
    );

    // Downstream genrule consumed the tree artifact `dist/` emitted by pnpm build!
    let verify_res = &first[idx(&actions, "genrule //app:verify_dist")];
    let verified = String::from_utf8(
        exec.cas()
            .get(verify_res.outputs.get("out.txt").unwrap())
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(verified, "answer=42\n");

    // Re-running the graph must hit the cache for fetch (no server running!), install,
    // deterministic build, and verify_dist — while non-deterministic test re-runs.
    let second = exec.execute_graph(&actions).unwrap();
    assert!(second[idx(&actions, "pnpm_workspace fetch")].cache_hit);
    assert!(second[idx(&actions, "pnpm_workspace install")].cache_hit);
    assert!(second[idx(&actions, "pnpm_workspace build")].cache_hit);
    assert!(second[idx(&actions, "genrule //app:verify_dist")].cache_hit);
    assert!(!second[idx(&actions, "pnpm_workspace test")].cache_hit);

    // Demand pruning on `build //app:app` demands fetch + install + build, pruning test.
    let demanded_build = anneal_analysis::demanded_actions(&g, &app_label, false);
    assert!(demanded_build
        .iter()
        .all(|a| !a.name().starts_with("pnpm_workspace test")));
    assert!(demanded_build
        .iter()
        .any(|a| a.name().starts_with("pnpm_workspace fetch")));
    assert!(demanded_build
        .iter()
        .any(|a| a.name().starts_with("pnpm_workspace install")));
}
