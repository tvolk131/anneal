//! Offline regression tests for outcome-latency optimizations across:
//! - `npm_workspace` incremental warm-sandbox reuse & untracked-output hygiene
//!   (`crates/anneal-rules/src/npm_workspace*`; hostile writes, forged ledgers,
//!   failures and interruptions are covered in `architecture_npm.rs`)
//! - `verify` single `git status` cone reuse, batched analysis, and single-subprocess
//!   receipt freshness git metadata (`crates/anneal-cli/src/verify.rs`, `verify/receipt.rs`)
//! - `freshness::unconsumed` zero-allocation digest matching (`crates/anneal-cli/src/freshness.rs`)
//! - `discover` single-target closure loading (`crates/anneal-cli/src/discover.rs`)

mod common;
use common::has_tool;

use common::write_file;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn real_git() -> PathBuf {
    let out = Command::new("which")
        .arg("git")
        .output()
        .expect("locate git");
    assert!(out.status.success(), "git must be on PATH");
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

fn git_ok(root: &Path, args: &[&str]) {
    let out = Command::new(real_git())
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Anneal Latency Test",
            "-c",
            "user.email=latency@anneal.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "gc.auto=0",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git(root: &Path) {
    git_ok(root, &["init", "-q", "-b", "main"]);
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);
}

fn anneal_cmd(root: &Path, store_dir: &str) -> Command {
    let mut cmd = common::workspace_command(root, store_dir);
    common::prefer_host_toolchains(&mut cmd);
    cmd
}

fn run_json(root: &Path, store_dir: &str, args: &[&str], expected_exit: i32) -> Value {
    let out = anneal_cmd(root, store_dir)
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(expected_exit),
        "anneal {args:?} expected exit {expected_exit}, got {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("invalid JSON for {args:?}: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    })
}

fn action<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == name)
        .unwrap_or_else(|| panic!("missing action {name:?} in {report}"))
}

struct GitShim {
    _dir: tempfile::TempDir,
    shim_dir: PathBuf,
    log_path: PathBuf,
}

impl GitShim {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("bin");
        fs::create_dir_all(&shim_dir).unwrap();
        let log_path = dir.path().join("git.log");
        let shim = shim_dir.join("git");
        let real = real_git();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log_path.display(),
            real.display()
        );
        fs::write(&shim, script).unwrap();
        let mut perms = fs::metadata(&shim).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&shim, perms).unwrap();
        Self {
            _dir: dir,
            shim_dir,
            log_path,
        }
    }

    fn run_anneal(&self, root: &Path, args: &[&str]) -> (Output, Vec<String>) {
        let _ = fs::remove_file(&self.log_path);
        let orig_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.shim_dir.clone()];
        paths.extend(std::env::split_paths(&orig_path));
        let joined = std::env::join_paths(paths).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        cmd.env("PATH", joined)
            .env("ANNEAL_STORE_DIR", "local")
            .env("XDG_CONFIG_HOME", root.join(".anneal/user"))
            .env_remove("ANNEAL_REMOTE_CACHE")
            .env_remove("ANNEAL_MACHINE_JOBS")
            .arg("--workspace-root")
            .arg(root)
            .args(args);
        if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
            cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
        }
        let out = cmd.output().expect("run anneal");
        let calls = fs::read_to_string(&self.log_path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        (out, calls)
    }
}

#[test]
fn npm_workspace_incremental_warm_reuse_cleans_untracked_outputs_and_matches_cold() {
    if !has_tool("node") || !has_tool("npm") {
        eprintln!("skipping npm_workspace warm reuse test: node/npm unavailable");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");

    write_file(
        &root,
        ".gitignore",
        ".anneal/\n/frontend/src/client/\n/frontend/node_modules/\n",
    );
    write_file(
        &root,
        "anneal.toml",
        "[[materialize]]\ntarget = \"//frontend:app\"\n",
    );
    write_file(&root, "backend/schema.json", r#"{"fields":["id","title"]}"#);
    write_file(
        &root,
        "backend/BUILD",
        r#"genrule(
    name = "openapi",
    srcs = ["schema.json"],
    outs = ["openapi.json"],
    cmd = "cp schema.json openapi.json",
    deterministic = True,
)
"#,
    );
    write_file(
        &root,
        "frontend/package.json",
        &json!({
            "name": "frontend",
            "private": true,
            "version": "1.0.0",
            "type": "module",
            "scripts": {
                "generate-client": "node gen.mjs",
                "typecheck": "node check.mjs"
            }
        })
        .to_string(),
    );
    write_file(
        &root,
        "frontend/package-lock.json",
        &json!({
            "name": "frontend",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": { "": { "name": "frontend", "version": "1.0.0" } }
        })
        .to_string(),
    );
    write_file(
        &root,
        "frontend/gen.mjs",
        r#"import fs from 'node:fs';
import path from 'node:path';
const spec = JSON.parse(fs.readFileSync('openapi.json', 'utf8'));
fs.mkdirSync('src/client', { recursive: true });
fs.writeFileSync('src/client/fields.mjs', `export const FIELDS = ${JSON.stringify(spec.fields)};\n`);
"#,
    );
    // `check.mjs` verifies that untracked stray files and `node_modules/.cache`
    // created on a previous warm run are cleaned before the next warm run starts,
    // while a newly declared source file placed at the same path is preserved.
    write_file(
        &root,
        "frontend/check.mjs",
        r#"import fs from 'node:fs';
import { FIELDS } from './src/client/fields.mjs';
import { UI_REQUIRED, EXPECT_DECLARED_STRAY } from './src/ui.mjs';

if (fs.existsSync('node_modules/.cache/stale.txt') || fs.existsSync('node_modules/stray.txt')) {
  console.error('LEAK: undeclared node_modules file survived across warm runs');
  process.exit(1);
}
if (!EXPECT_DECLARED_STRAY && fs.existsSync('stray/ephemeral.txt')) {
  console.error('LEAK: stray/ephemeral.txt survived across warm runs');
  process.exit(1);
}
if (EXPECT_DECLARED_STRAY) {
  const got = fs.readFileSync('stray/ephemeral.txt', 'utf8').trim();
  if (got !== 'declared-source-v1') {
    console.error(`unexpected declared source content: ${got}`);
    process.exit(1);
  }
}
for (const f of UI_REQUIRED) {
  if (!FIELDS.includes(f)) {
    console.error(`missing field: ${f}`);
    process.exit(1);
  }
}
// Deliberately write untracked files (and node_modules/.cache when node_modules is
// writable, i.e., non-bind-mounted sandboxes such as macOS) to test warm hygiene.
// On Linux enforced sandboxes, immutable `node_modules` trees are read-only bind mounts,
// so writes inside `node_modules` are rejected by the kernel directly.
if (!EXPECT_DECLARED_STRAY) {
  fs.mkdirSync('stray', { recursive: true });
  fs.writeFileSync('stray/ephemeral.txt', 'ephemeral-output');
}
try {
  fs.writeFileSync('node_modules/stray.txt', 'undeclared');
  fs.mkdirSync('node_modules/.cache', { recursive: true });
  fs.writeFileSync('node_modules/.cache/stale.txt', 'cached-junk');
} catch (err) {
  if (!['EROFS', 'EACCES', 'EPERM', 'ENOENT'].includes(err.code)) {
    throw err;
  }
}
"#,
    );
    write_file(
        &root,
        "frontend/src/ui.mjs",
        "export const UI_REQUIRED = ['id', 'title'];\nexport const EXPECT_DECLARED_STRAY = false;\nexport const TAG = 'v1';\n",
    );
    write_file(
        &root,
        "frontend/BUILD",
        r#"npm_workspace(
    name = "client",
    srcs = ["gen.mjs"],
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
    },
)

npm_workspace(
    name = "app",
    node_modules = "//frontend:client[env]",
    data = {"//frontend:client": "src/client"},
    scripts = {
        "typecheck": {
            "kind": "build",
            "deterministic": True,
        },
    },
)
"#,
    );
    init_git(&root);

    // 1. Clean full verification (Hermetic, empty focus cone).
    let clean = run_json(&root, "local", &["verify", "--full"], 0);
    assert_eq!(clean["ok"], true);
    assert_eq!(
        action(
            &clean,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );
    assert_eq!(
        action(&clean, "npm_workspace build //frontend:app typecheck")["cache"],
        "none"
    );

    // 2. UI edit #1 (Incremental): scoped generator MUST reuse the Hermetic cache hit,
    //    typecheck cold-populates its warm dir and commits a WarmManifest.
    write_file(
        &root,
        "frontend/src/ui.mjs",
        "export const UI_REQUIRED = ['id', 'title'];\nexport const EXPECT_DECLARED_STRAY = false;\nexport const TAG = 'v2';\n",
    );
    let edit1 = run_json(&root, "local", &["verify"], 0);
    assert_eq!(edit1["ok"], true);
    assert_eq!(
        action(
            &edit1,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "local",
        "incremental run must reuse Hermetic cache hit for scoped generator"
    );
    assert_eq!(
        action(&edit1, "npm_workspace build //frontend:app typecheck")["cache"],
        "none"
    );
    let warm_meta = root.join(".anneal/local/warm-meta");
    assert!(
        warm_meta.is_dir() && fs::read_dir(&warm_meta).unwrap().count() >= 1,
        "expected committed warm manifest after incremental build script run"
    );

    // 3. UI edit #2 (warm reuse!): proves untracked `stray/ephemeral.txt` and
    //    `node_modules/.cache/stale.txt` from edit #1 were cleaned before edit #2 ran.
    write_file(
        &root,
        "frontend/src/ui.mjs",
        "export const UI_REQUIRED = ['id', 'title'];\nexport const EXPECT_DECLARED_STRAY = false;\nexport const TAG = 'v3';\n",
    );
    let edit2 = run_json(&root, "local", &["verify"], 0);
    assert_eq!(edit2["ok"], true);
    assert_eq!(
        action(
            &edit2,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "local"
    );
    assert_eq!(
        action(&edit2, "npm_workspace build //frontend:app typecheck")["cache"],
        "none"
    );

    // 4. Add a real declared source file at `stray/ephemeral.txt` — warm cleaner
    //    must preserve it because `warm::sync` placed it with a new inode.
    write_file(
        &root,
        "frontend/stray/ephemeral.txt",
        "declared-source-v1\n",
    );
    write_file(
        &root,
        "frontend/src/ui.mjs",
        "export const UI_REQUIRED = ['id', 'title'];\nexport const EXPECT_DECLARED_STRAY = true;\nexport const TAG = 'v4';\n",
    );
    let edit3 = run_json(&root, "local", &["verify"], 0);
    assert_eq!(edit3["ok"], true, "{edit3}");

    // 5. Breaking edit fails soundly and recovery passes.
    write_file(
        &root,
        "frontend/src/ui.mjs",
        "export const UI_REQUIRED = ['id', 'missing_field'];\nexport const EXPECT_DECLARED_STRAY = true;\n",
    );
    let broken = run_json(&root, "local", &["verify"], 1);
    assert_eq!(broken["ok"], false);
    assert_eq!(
        action(
            &broken,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "local"
    );

    write_file(
        &root,
        "frontend/src/ui.mjs",
        "export const UI_REQUIRED = ['id', 'title'];\nexport const EXPECT_DECLARED_STRAY = true;\nexport const TAG = 'v5';\n",
    );
    let recovered = run_json(&root, "local", &["verify"], 0);
    assert_eq!(recovered["ok"], true);

    // 6. Hermetic mode (`--exec-mode hermetic`) bypasses warm cache entries and passes cleanly.
    let herm = run_json(&root, "local", &["--exec-mode", "hermetic", "verify"], 0);
    assert_eq!(herm["ok"], true);
    assert_eq!(
        action(&herm, "npm_workspace build //frontend:app typecheck")["cache"],
        "none",
        "hermetic verify must not accept warm_state=true cache entries"
    );
}

#[test]
fn verify_eliminates_duplicate_git_status_and_batches_receipt_git_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(root, ".gitignore", ".anneal/\n");
    for i in 0..6 {
        write_file(root, &format!("pkgs/p{i}/in.txt"), &format!("v{i}\n"));
        write_file(
            root,
            &format!("pkgs/p{i}/BUILD.anneal"),
            r#"genrule(
    name = "build",
    srcs = ["in.txt"],
    outs = ["out.txt"],
    cmd = "cp in.txt out.txt",
    deterministic = True,
)
"#,
        );
    }
    init_git(root);

    let shim = GitShim::new();
    let receipt_dir = tempfile::tempdir().unwrap();

    // 1. Clean full verify + receipt: single `git status --porcelain=v2 --branch`
    //    with zero `git rev-parse` calls.
    let receipt_clean = receipt_dir.path().join("clean-receipt.json");
    let (out, calls) = shim.run_anneal(
        root,
        &[
            "verify",
            "--full",
            "--receipt",
            receipt_clean.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "verify --full --receipt failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !calls.iter().any(|c| c.contains("rev-parse")),
        "verify --receipt should not spawn git rev-parse: {calls:#?}"
    );
    let rcpt: Value = serde_json::from_str(&fs::read_to_string(&receipt_clean).unwrap()).unwrap();
    assert_eq!(rcpt["freshness"]["state"], "current");
    assert_eq!(rcpt["freshness"]["git_dirty"], false);
    let head = rcpt["freshness"]["git_head"].as_str().unwrap();
    assert_eq!(head.len(), 40, "expected 40-char git_head, got {head:?}");

    // 2. Dirty affected verify: `git status` must run at most once (reusing
    //    Scope::plan's dirty list for the incremental focus cone).
    write_file(root, "pkgs/p0/in.txt", "v0-edited\n");
    let (out, calls) = shim.run_anneal(root, &["verify", "--json"]);
    assert!(
        out.status.success(),
        "affected verify failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let status_calls: Vec<&String> = calls.iter().filter(|c| c.starts_with("status ")).collect();
    assert!(
        status_calls.len() <= 1,
        "expected at most 1 git status call on affected verify, got {}: {calls:#?}",
        status_calls.len()
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["scope"]["targets"], json!(["//pkgs/p0:build"]));

    // 3. Dirty verify with receipt records `git_dirty == true` and valid `git_head`.
    let receipt_dirty = receipt_dir.path().join("dirty-receipt.json");
    let (out, calls) = shim.run_anneal(
        root,
        &[
            "verify",
            "--receipt",
            receipt_dirty.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(out.status.success());
    assert!(
        !calls.iter().any(|c| c.contains("rev-parse")),
        "dirty verify --receipt should not spawn git rev-parse: {calls:#?}"
    );
    let rcpt_dirty: Value =
        serde_json::from_str(&fs::read_to_string(&receipt_dirty).unwrap()).unwrap();
    assert_eq!(rcpt_dirty["freshness"]["state"], "current");
    assert_eq!(rcpt_dirty["freshness"]["git_dirty"], true);
    assert_eq!(rcpt_dirty["freshness"]["git_head"], head);
}

#[test]
fn discover_single_target_describe_and_deps_load_closure_only() {
    let tmp = common::workspace(&[
        (
            "dep/BUILD.anneal",
            r#"genrule(name = "lib", outs = ["a.txt"], cmd = "echo a > a.txt")"#,
        ),
        (
            "good/BUILD.anneal",
            r#"genrule(name = "app", deps = {"//dep:lib": "a.txt"}, outs = ["b.txt"], cmd = "cp a.txt b.txt")"#,
        ),
    ]);
    let root = tmp.path();
    // Unrelated package with invalid Starlark: whole-workspace load would fail,
    // while closure loading for `//good:app` ignores unrelated packages.
    write_file(
        root,
        "unrelated_broken/BUILD.anneal",
        "this is not valid starlark (((\n",
    );

    let desc = run_json(root, "local", &["describe", "//good:app"], 0);
    assert_eq!(desc["targets"], json!(["//good:app"]));

    let deps = run_json(root, "local", &["deps", "//good:app"], 0);
    assert_eq!(deps["targets"], json!(["//dep:lib"]));

    // Missing package returns canonical `unknown target` error without scanning workspace.
    let missing_desc = run_json(root, "local", &["describe", "//missing_pkg:t"], 2);
    assert!(
        missing_desc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown target //missing_pkg:t"),
        "{missing_desc}"
    );
    let missing_deps = run_json(root, "local", &["deps", "//missing_pkg:t"], 2);
    assert!(
        missing_deps["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown target //missing_pkg:t"),
        "{missing_deps}"
    );
}

#[test]
fn freshness_unconsumed_warns_only_for_unconsumed_source_edits() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\n"),
        ("pkg/used.rs", "pub fn ok() {}\n"),
        ("pkg/unused.rs", "pub fn orphan() {}\n"),
        (
            "pkg/BUILD.anneal",
            r#"genrule(
    name = "only_used",
    srcs = ["used.rs"],
    outs = ["out.txt"],
    cmd = "cp used.rs out.txt",
    deterministic = True,
)
"#,
        ),
    ]);
    let root = tmp.path();
    init_git(root);

    // Editing a consumed source file must NOT emit `no_direct_input`.
    write_file(root, "pkg/used.rs", "pub fn ok() { /* v2 */ }\n");
    let consumed = run_json(root, "local", &["verify"], 0);
    assert_eq!(consumed["ok"], true);
    let warnings = consumed["warnings"].as_array().unwrap();
    assert!(
        !warnings.iter().any(|w| w["code"] == "no_direct_input"),
        "unexpected no_direct_input warning for consumed file: {warnings:#?}"
    );

    // Editing an undeclared source file in the same package MUST emit `no_direct_input`.
    write_file(root, "pkg/unused.rs", "pub fn orphan() { /* edited */ }\n");
    let unconsumed = run_json(root, "local", &["verify"], 0);
    let warnings = unconsumed["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["code"] == "no_direct_input" && w["path"] == "pkg/unused.rs"),
        "expected no_direct_input warning for pkg/unused.rs: {warnings:#?}"
    );
}
