//! Node installs shared across Git worktrees, end to end through the CLI.
//!
//! Matching worktrees that share one Anneal store fetch, seed and install a
//! pnpm workspace once. Every later worktree restores the same portable
//! snapshot. Its `.bin` shims (a registry package and a workspace member)
//! run, and they name no install directory. Scripts mutate their private
//! `node_modules` copy and plant links to a directory outside the repository.
//! Neither may reach the next worktree, the shared store or that directory.
//! The pnpm install also stages its package store seed as a private writable
//! input, so the test checks the seed in the store is unchanged afterwards.
//!
//! `npm_workspace` gets the same sharing check, plus module cache hygiene:
//! a tool cache written under one worktree's `node_modules` never appears in
//! another worktree or in the same worktree's next warm build.
//!
//! `ANNEAL_NODE_WORKTREES` (default 3) sets the number of worktrees.
//! `scripts/virtualization-node/run.py` times the same flow with 30.

mod common;
use common::has_tool;

use common::write_file;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=node",
            "-c",
            "user.email=node@anneal.invalid",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn worktree_count() -> usize {
    std::env::var("ANNEAL_NODE_WORKTREES")
        .ok()
        .and_then(|n| n.parse().ok())
        .filter(|n| *n >= 2)
        .unwrap_or(3)
}

fn anneal(root: &Path, store: &Path, args: &[&str]) -> Output {
    let mut cmd = common::workspace_command(root, store);
    common::prefer_host_toolchains(&mut cmd);
    cmd.args(args).output().unwrap()
}

fn verify(root: &Path, store: &Path, args: &[&str]) -> Value {
    let mut all = args.to_vec();
    all.push("--json");
    let out = anneal(root, store, &all);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "anneal {args:?} in {}\nstdout:\n{stdout}\nstderr:\n{}",
        root.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(&stdout).unwrap()
}

/// Cache tier per action whose name starts with `prefix`.
fn tiers(report: &Value, prefix: &str) -> Vec<String> {
    report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["action"].as_str().unwrap().starts_with(prefix))
        .map(|a| a["cache"].as_str().unwrap().to_owned())
        .collect()
}

fn executed(report: &Value, prefix: &str) -> usize {
    let found = tiers(report, prefix);
    assert!(!found.is_empty(), "no {prefix} action in {report}");
    found.iter().filter(|t| *t == "none").count()
}

fn encode_base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if i <= chunk.len() {
                TABLE[((n >> shift) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// A registry-shaped package with a `bin`, packed by the host `tar`.
fn tiny_tgz(dir: &Path) -> (Vec<u8>, String) {
    let pkg = dir.join("tiny/package");
    write_file(
        &pkg,
        "package.json",
        r#"{"name":"tiny","version":"1.0.0","main":"index.js","bin":{"tiny":"cli.js"}}"#,
    );
    write_file(&pkg, "index.js", "module.exports = 42;\n");
    write_file(
        &pkg,
        "cli.js",
        "#!/usr/bin/env node\nif (require('./index.js') !== 42) process.exit(3);\n\
         require('node:fs').writeFileSync('tiny.out', 'tiny');\n",
    );
    let tgz = dir.join("tiny-1.0.0.tgz");
    let status = Command::new("tar")
        .args(["czf", tgz.to_str().unwrap(), "package"])
        .current_dir(dir.join("tiny"))
        .status()
        .unwrap();
    assert!(status.success());
    let bytes = fs::read(&tgz).unwrap();
    let sri = format!(
        "sha512-{}",
        encode_base64(anneal_core::Sha512Digest::of(&bytes).as_bytes())
    );
    (bytes, sri)
}

/// Serve `body` to any number of loopback requests and count them.
fn serve(body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/tiny-1.0.0.tgz", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut req = [0u8; 2048];
            let _ = stream.read(&mut req);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    (url, hits)
}

/// Each run proves it got a pristine snapshot, then damages its own copy.
/// `OUTSIDE` is an absolute directory outside the repository.
const PNPM_BUILD: &str = r#"
const fs = require('node:fs');
const path = require('node:path');
const fail = (why) => { console.error('FAIL ' + why); process.exit(1); };
if (!fs.existsSync('tiny.out')) fail('registry bin did not run');
if (fs.readFileSync('tool.out', 'utf8') !== 'tool') fail('workspace bin did not run');
if (require('tiny') !== 42) fail('package bytes changed: ' + require('tiny'));
for (const stale of ['node_modules/escape', 'node_modules/.cache', 'node_modules/tiny/escape']) {
  if (fs.existsSync(stale) || fs.lstatSync(stale, { throwIfNoEntry: false })) fail('leaked ' + stale);
}
for (const shim of ['node_modules/.bin/tiny', 'node_modules/.bin/tool']) {
  const text = fs.readFileSync(shim, 'utf8');
  // pnpm writes NODE_PATH from the install directory; Anneal rewrites it.
  if (/NODE_PATH="\//.test(text) || !text.includes('$basedir')) fail('absolute shim ' + text);
  if (text.includes('/.anneal/')) fail('shim names a sandbox: ' + text);
}
for (const dir of ['.pnpm-store', '.anneal-pnpm-seed', '.anneal-npm']) {
  if (fs.existsSync(dir)) fail('install-only directory visible: ' + dir);
}
fs.writeFileSync('answer.txt', String(require('tiny')));
// Damage the private copy every way a tool might. A read-only restore may
// refuse; any other error is a test bug.
const file = require.resolve('tiny');
for (const damage of [
  () => fs.chmodSync(file, 0o644),
  () => fs.writeFileSync(file, 'module.exports = -1;\n'),
  () => fs.symlinkSync(process.env.OUTSIDE, 'node_modules/escape'),
  () => fs.mkdirSync('node_modules/.cache/tool', { recursive: true }),
  () => fs.writeFileSync('node_modules/.cache/tool/state', 'cached'),
  () => fs.symlinkSync(process.env.OUTSIDE, path.dirname(file) + '/escape'),
]) {
  try { damage(); } catch (err) {
    if (!['EROFS', 'EACCES', 'EPERM', 'ENOENT'].includes(err.code)) throw err;
  }
}
"#;

const PNPM_LOCK: &str = "lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      tiny:
        specifier: 1.0.0
        version: 1.0.0
      tool:
        specifier: workspace:*
        version: link:packages/tool

  packages/tool: {}

packages:

  tiny@1.0.0:
    resolution: {integrity: @SRI@, tarball: @URL@}
    hasBin: true

snapshots:

  tiny@1.0.0: {}
";

const NPM_BUILD: &str = r#"
const fs = require('node:fs');
const fail = (why) => { console.error('FAIL ' + why); process.exit(1); };
for (const stale of ['node_modules/.cache', 'node_modules/.vite', 'node_modules/escape', 'dist']) {
  if (fs.lstatSync(stale, { throwIfNoEntry: false })) fail('leaked ' + stale);
}
fs.mkdirSync('dist', { recursive: true });
fs.writeFileSync('dist/app.txt', fs.readFileSync('src/ui.txt'));
try {
  // A recursive mkdir can report ENOENT for the nested path when the
  // parent is read-only. Probe the mount itself first.
  fs.mkdirSync('node_modules/.cache');
  fs.mkdirSync('node_modules/.cache/tool');
  fs.writeFileSync('node_modules/.cache/tool/state', 'cached');
  fs.mkdirSync('node_modules/.vite');
  fs.symlinkSync(process.env.OUTSIDE, 'node_modules/escape');
} catch (err) {
  // Linux mounts node_modules read-only.
  if (!['EROFS', 'EACCES', 'EPERM'].includes(err.code)) throw err;
}
"#;

struct Repo {
    _tmp: tempfile::TempDir,
    main: PathBuf,
    store: PathBuf,
    outside: PathBuf,
    worktrees: Vec<PathBuf>,
}

fn repo(files: impl FnOnce(&Path, &Path)) -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    let store = tmp.path().join("store");
    let outside = tmp.path().join("outside");
    write_file(&outside, "victim.txt", "must survive\n");
    write_file(&main, ".gitignore", ".anneal/\n");
    files(&main, &outside);
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "init"]);
    let mut worktrees = vec![main.clone()];
    for i in 1..worktree_count() {
        let wt = tmp.path().join(format!("wt{i}"));
        git(
            &main,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        );
        worktrees.push(wt);
    }
    Repo {
        _tmp: tmp,
        main,
        store,
        outside,
        worktrees,
    }
}

fn assert_outside_intact(repo: &Repo) {
    let names: Vec<_> = fs::read_dir(&repo.outside)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["victim.txt"], "nothing may be written outside");
    assert_eq!(
        fs::read_to_string(repo.outside.join("victim.txt")).unwrap(),
        "must survive\n"
    );
}

/// Every content-addressed object under `dir` with its bytes. Indexes and
/// records beside them may change; an object never may.
fn objects(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries {
            let e = e.unwrap();
            let ty = e.file_type().unwrap();
            if ty.is_dir() {
                stack.push(e.path());
            } else if ty.is_file() && e.path().components().any(|c| c.as_os_str() == "objects") {
                out.push((e.path(), fs::read(e.path()).unwrap_or_default()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn pnpm_worktrees_share_one_install_with_portable_shims_and_private_copies() {
    if !has_tool("node") || !has_tool("pnpm") {
        eprintln!("skipping: node/pnpm unavailable");
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let (tgz, sri) = tiny_tgz(scratch.path());
    let (url, hits) = serve(tgz);
    let repo = repo(|root, outside| {
        write_file(
            root,
            "web/package.json",
            r#"{"name":"web","private":true,
"dependencies":{"tiny":"1.0.0","tool":"workspace:*"},
"scripts":{"build":"tiny && tool && node build.js"}}"#,
        );
        write_file(
            root,
            "web/pnpm-workspace.yaml",
            "packages:\n  - packages/*\n",
        );
        write_file(
            root,
            "web/packages/tool/package.json",
            r#"{"name":"tool","version":"1.0.0","bin":{"tool":"bin.js"}}"#,
        );
        write_file(
            root,
            "web/packages/tool/bin.js",
            "#!/usr/bin/env node\nrequire('node:fs').writeFileSync('tool.out', 'tool');\n",
        );
        write_file(
            root,
            "web/pnpm-lock.yaml",
            &PNPM_LOCK.replace("@SRI@", &sri).replace("@URL@", &url),
        );
        write_file(root, "web/build.js", PNPM_BUILD);
        write_file(
            root,
            "web/BUILD",
            &format!(
                r#"pnpm_workspace(
    name = "app",
    env = {{"OUTSIDE": "{}"}},
    scripts = {{"build": {{"kind": "build", "outputs": ["answer.txt"]}}}},
)
"#,
                outside.display()
            ),
        );
    });

    let mut installs = 0;
    let mut seeds = 0;
    let mut seed_bytes: Option<Vec<(PathBuf, Vec<u8>)>> = None;
    for (i, wt) in repo.worktrees.iter().enumerate() {
        let report = verify(wt, &repo.store, &["verify", "--full"]);
        assert_eq!(report["ok"], true, "{report}");
        installs += executed(&report, "pnpm_workspace install ");
        seeds += executed(&report, "pnpm_workspace store-seed ");
        // The script is not deterministic, so it runs in every worktree
        // against its own restored copy and must find it pristine.
        assert_eq!(executed(&report, "pnpm_workspace build "), 1, "{report}");
        assert_eq!(installs, 1, "worktree {i} reinstalled: {report}");
        assert_eq!(seeds, 1, "worktree {i} rebuilt the seed: {report}");
        assert_outside_intact(&repo);
        // The install's private store copy must never write back.
        let now = objects(&repo.store);
        assert!(!now.is_empty());
        if let Some(before) = &seed_bytes {
            let unchanged = now.iter().filter(|o| before.contains(o)).count();
            assert_eq!(unchanged, before.len(), "store object changed in place");
        }
        seed_bytes = Some(now);
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "one download for all worktrees"
    );

    // A source edit in one worktree reruns the script, never the install.
    write_file(
        &repo.main,
        "web/packages/tool/extra.js",
        "module.exports = 1;\n",
    );
    let edit = verify(&repo.main, &repo.store, &["verify", "--full"]);
    assert_eq!(executed(&edit, "pnpm_workspace install "), 0, "{edit}");
    assert_eq!(executed(&edit, "pnpm_workspace build "), 1, "{edit}");
    assert_outside_intact(&repo);
}

#[test]
fn pnpm_layouts_outside_node_modules_fail_before_install() {
    if !has_tool("node") || !has_tool("pnpm") {
        eprintln!("skipping: node/pnpm unavailable");
        return;
    }
    for (setting, needle) in [
        ("enableGlobalVirtualStore: true", "enableGlobalVirtualStore"),
        ("virtualStoreDir: .vs", "virtualStoreDir: .vs"),
        ("modulesDir: deps", "modulesDir: deps"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        write_file(
            &root,
            "web/package.json",
            r#"{"name":"web","private":true}"#,
        );
        write_file(
            &root,
            "web/pnpm-workspace.yaml",
            &format!("packages: []\n{setting}\n"),
        );
        write_file(
            &root,
            "web/pnpm-lock.yaml",
            "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n",
        );
        write_file(&root, "web/BUILD", "pnpm_workspace(name = \"app\")\n");
        let out = anneal(&root, &tmp.path().join("store"), &["build", "//web:app"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{setting}: {stderr}");
        assert!(
            stderr.contains(needle) && stderr.contains("unsupported"),
            "{setting}: {stderr}"
        );
        assert!(
            !root.join("web/node_modules").exists(),
            "{setting}: nothing may be installed"
        );
    }
}

#[test]
fn npm_worktrees_share_one_install_and_never_see_module_caches() {
    if !has_tool("node") || !has_tool("npm") {
        eprintln!("skipping: node/npm unavailable");
        return;
    }
    let repo = repo(|root, outside| {
        write_file(
            root,
            "fe/package.json",
            r#"{"name":"fe","version":"1.0.0","private":true,"scripts":{"build":"node build.js"}}"#,
        );
        write_file(
            root,
            "fe/package-lock.json",
            r#"{"name":"fe","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fe","version":"1.0.0"}}}"#,
        );
        write_file(root, "fe/build.js", NPM_BUILD);
        write_file(root, "fe/src/ui.txt", "v1\n");
        write_file(
            root,
            "fe/BUILD",
            &format!(
                r#"npm_workspace(
    name = "app",
    env = {{"OUTSIDE": "{}"}},
    scripts = {{"build": {{"kind": "build", "output_dirs": ["dist"]}}}},
)
"#,
                outside.display()
            ),
        );
    });

    let mut installs = 0;
    for wt in &repo.worktrees {
        let report = verify(
            wt,
            &repo.store,
            &["--exec-mode", "incremental", "verify", "--full"],
        );
        installs += executed(&report, "npm_workspace install ");
        assert_eq!(executed(&report, "npm_workspace build "), 1, "{report}");
        assert_outside_intact(&repo);
    }
    assert_eq!(installs, 1, "matching worktrees reuse one npm ci");

    // Warm edits in one worktree: the build's own caches never carry over.
    for tag in ["v2", "v3"] {
        write_file(&repo.main, "fe/src/ui.txt", &format!("{tag}\n"));
        let report = verify(
            &repo.main,
            &repo.store,
            &["--exec-mode", "incremental", "verify"],
        );
        assert_eq!(executed(&report, "npm_workspace install "), 0, "{report}");
        assert_eq!(executed(&report, "npm_workspace build "), 1, "{report}");
        assert_outside_intact(&repo);
    }
}
