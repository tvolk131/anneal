//! `npm_workspace` warm build hygiene without a cleanup ledger.
//!
//! A warm build keeps only its verified private `node_modules` and the staged
//! inputs between runs: it declares no state paths, so the executor prunes
//! everything else before reuse and never reuses an uncommitted run. The
//! runner only drops new top-level `node_modules` entries so tool caches do
//! not force a cold rebuild. Each script probes its own starting tree, and the
//! tests check that the runs stayed warm. Warm reuse is detected through a
//! held descriptor to an unchanged warm input: sync leaves the file alone, while a
//! cold rebuild replaces it.

mod common;
use common::has_tool;

use common::write_file;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=npm", "-c", "user.email=npm@anneal.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn verify(root: &Path, args: &[&str], expected_exit: i32) -> Value {
    let mut cmd = common::workspace_command(root, "local");
    common::prefer_host_toolchains(&mut cmd);
    let out = cmd.args(args).arg("--json").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(expected_exit),
        "anneal {args:?}\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(&stdout).unwrap()
}

fn cache<'a>(report: &'a Value, action: &str) -> &'a str {
    report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == action)
        .unwrap_or_else(|| panic!("missing {action} in {report}"))["cache"]
        .as_str()
        .unwrap()
}

/// Committed warm working trees, one per warm script.
fn warm_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join(".anneal/local/warm")) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = entries
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// The warm tree whose working directory holds `marker`.
fn warm_dir_with(root: &Path, marker: &str) -> PathBuf {
    let found: Vec<_> = warm_dirs(root)
        .into_iter()
        .filter(|d| d.join(marker).symlink_metadata().is_ok())
        .collect();
    assert_eq!(found.len(), 1, "one warm tree holds {marker}: {found:?}");
    found.into_iter().next().unwrap()
}

/// Keep the inode alive while checking for replacement without modifying
/// the input's link count or status change time.
fn mark(warm: &Path) -> fs::File {
    fs::File::open(warm.join("package.json")).unwrap()
}

fn reused(warm: &Path, prior: &fs::File) -> bool {
    let old = prior.metadata().unwrap();
    fs::symlink_metadata(warm.join("package.json"))
        .is_ok_and(|m| (m.dev(), m.ino()) == (old.dev(), old.ino()))
}

/// Tool caches the runner must drop so the next run can stay warm.
fn module_caches(warm: &Path) -> bool {
    ["node_modules/.cache", "node_modules/.vite"]
        .iter()
        .any(|p| warm.join(p).symlink_metadata().is_ok())
}

/// `check.mjs` fails if any earlier write leaked into its run, then writes
/// every kind of undeclared change: nested directories, a build info file, a
/// new and a modified source, links out of the sandbox, a 4 MiB forged ledger
/// naming inputs and outside files, and `node_modules` caches. MODE `ro`
/// also leaves unwritable directories behind.
const CHECK: &str = r#"import fs from 'node:fs';
import { MODE } from './src/mode.mjs';

const OUTSIDE = process.env.OUTSIDE;
const exists = (p) => { try { fs.lstatSync(p); return true; } catch { return false; } };
const leaks = ['stray', 'tsconfig.tsbuildinfo', 'src/generated.mjs', 'escape', '.anneal-npm-warm',
  'node_modules/.cache', 'node_modules/.vite'].filter(exists);
if (leaks.length) { console.error(`LEAK ${leaks.join(',')}`); process.exit(1); }
if (fs.readFileSync('src/keep.mjs', 'utf8').includes('tampered')) { console.error('LEAK tampered input'); process.exit(1); }

fs.mkdirSync('stray/deep', { recursive: true });
fs.writeFileSync('stray/deep/f', 'x');
if (MODE === 'ro') { fs.chmodSync('stray/deep', 0o500); fs.chmodSync('stray', 0o500); }
fs.writeFileSync('tsconfig.tsbuildinfo', '{}');
fs.writeFileSync('src/generated.mjs', 'export default 1;\n');
// Linux mounts the declared source read-only. On macOS the script can
// modify its own private copy and the next run must repair it.
if (process.platform !== 'linux') {
  fs.chmodSync('src/keep.mjs', 0o644);
  fs.appendFileSync('src/keep.mjs', '// tampered\n');
}
fs.symlinkSync(OUTSIDE, 'escape');
fs.mkdirSync('.anneal-npm-warm');
fs.writeFileSync('.anneal-npm-warm/created.json', JSON.stringify({
  v: 1, script: 'typecheck', cwd: fs.realpathSync('.'), cleanNmCache: true,
  files: [{ p: 'src/keep.mjs' }, { p: 'package.json' }, { p: `${OUTSIDE}/victim.txt` }, { p: 'escape/victim.txt' }],
  dirs: [OUTSIDE, 'escape', 'src'], pad: 'x'.repeat(4 * 1024 * 1024 + 1),
}));
try {
  fs.mkdirSync('node_modules/.cache/tool', { recursive: true });
  fs.writeFileSync('node_modules/.cache/tool/state', 'cached');
  fs.symlinkSync(OUTSIDE, 'node_modules/.vite');
} catch (err) {
  if (!['EROFS', 'EACCES', 'EPERM', 'ENOENT'].includes(err.code)) throw err;
}
if (MODE === 'fail') process.exit(7);
// Actions run in their own process group: kill the runner along with the
// script, so nothing gets a chance to discard these writes.
if (MODE === 'kill') process.kill(0, 'SIGKILL');
"#;

/// `bundle.mjs` fails if last run's outputs are still present, then writes
/// an output named after the current source so stale files are detectable.
const BUNDLE: &str = r#"import fs from 'node:fs';
import { TAG } from './src/ui.mjs';
for (const stale of ['dist', 'bundle-report.html']) {
  if (fs.existsSync(stale)) { console.error(`STALE ${stale}`); process.exit(1); }
}
fs.mkdirSync('dist/chunks', { recursive: true });
fs.writeFileSync('dist/app.js', `export const TAG = ${JSON.stringify(TAG)};\n`);
fs.writeFileSync(`dist/chunks/${TAG}.js`, TAG);
fs.writeFileSync('bundle-report.html', 'undeclared');
"#;

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("victim.txt"), "must survive\n").unwrap();
    write_file(&root, ".gitignore", ".anneal/\n");
    write_file(
        &root,
        "fe/package.json",
        r#"{"name":"fe","version":"1.0.0","private":true,"type":"module",
"scripts":{"typecheck":"node check.mjs","bundle":"node bundle.mjs"}}"#,
    );
    write_file(
        &root,
        "fe/package-lock.json",
        r#"{"name":"fe","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fe","version":"1.0.0"}}}"#,
    );
    write_file(&root, "fe/check.mjs", CHECK);
    write_file(&root, "fe/bundle.mjs", BUNDLE);
    write_file(&root, "fe/src/keep.mjs", "export const KEEP = 1;\n");
    write_file(&root, "fe/src/mode.mjs", "export const MODE = 'ok';\n");
    write_file(&root, "fe/src/ui.mjs", "export const TAG = 'v1';\n");
    write_file(
        &root,
        "fe/BUILD",
        &format!(
            r#"npm_workspace(
    name = "app",
    env = {{"OUTSIDE": "{}"}},
    scripts = {{
        "typecheck": {{"kind": "build", "deterministic": True}},
        "bundle": {{"kind": "build", "output_dirs": ["dist"], "deterministic": True}},
    }},
)
"#,
            outside.display()
        ),
    );
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    Fixture {
        _tmp: tmp,
        root,
        outside,
    }
}

const TYPECHECK: &str = "npm_workspace build //fe:app typecheck";
const BUNDLE_ACTION: &str = "npm_workspace build //fe:app bundle";

fn assert_outside_intact(f: &Fixture) {
    assert_eq!(
        fs::read_to_string(f.outside.join("victim.txt")).unwrap(),
        "must survive\n"
    );
    let names: Vec<_> = fs::read_dir(&f.outside)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["victim.txt"], "nothing may be written outside");
}

fn dist(warm: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for dir in ["dist", "dist/chunks"] {
        for e in fs::read_dir(warm.join(dir)).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_file() {
                out.push(format!("{dir}/{}", e.file_name().to_string_lossy()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn warm_builds_discard_undeclared_writes_and_stay_warm() {
    if !has_tool("node") || !has_tool("npm") {
        eprintln!("skipping: node/npm unavailable");
        return;
    }
    let f = fixture();
    let root = &f.root;

    // Hermetic baseline; an unchanged incremental run reuses its cache entries
    // because the runner spec does not depend on the execution mode.
    let full = verify(root, &["verify", "--full"], 0);
    assert_eq!(cache(&full, TYPECHECK), "none");
    assert_eq!(cache(&full, BUNDLE_ACTION), "none");
    let again = verify(root, &["--exec-mode", "incremental", "verify", "--full"], 0);
    assert_eq!(cache(&again, TYPECHECK), "local");
    assert_eq!(cache(&again, BUNDLE_ACTION), "local");

    // First edit seeds one private warm tree per script.
    write_file(root, "fe/src/ui.mjs", "export const TAG = 'v2';\n");
    let seed = verify(root, &["verify"], 0);
    assert_eq!(cache(&seed, TYPECHECK), "none");
    assert_eq!(cache(&seed, BUNDLE_ACTION), "none");
    assert_eq!(warm_dirs(root).len(), 2, "one warm tree per script");
    let check_warm = warm_dir_with(root, ".anneal/typecheck.ok");
    let bundle_warm = warm_dir_with(root, "dist");
    assert_ne!(check_warm, bundle_warm);
    assert!(!module_caches(&check_warm));
    #[cfg(not(target_os = "linux"))]
    assert!(check_warm.join("node_modules").is_dir());
    assert_eq!(dist(&bundle_warm), ["dist/app.js", "dist/chunks/v2.js"]);
    // The script edited an input in place; sync must restore it next run.
    #[cfg(not(target_os = "linux"))]
    assert!(fs::read_to_string(check_warm.join("src/keep.mjs"))
        .unwrap()
        .contains("tampered"));
    assert_outside_intact(&f);

    // Later edits reuse the warm trees without anything leaking forward.
    for tag in ["v3", "v4"] {
        let check = mark(&check_warm);
        let bundle = mark(&bundle_warm);
        write_file(
            root,
            "fe/src/ui.mjs",
            &format!("export const TAG = '{tag}';\n"),
        );
        let edit = verify(root, &["verify"], 0);
        assert_eq!(cache(&edit, TYPECHECK), "none");
        assert_eq!(cache(&edit, BUNDLE_ACTION), "none");
        assert!(
            reused(&check_warm, &check),
            "typecheck must reuse its warm tree"
        );
        assert!(
            reused(&bundle_warm, &bundle),
            "bundle must reuse its warm tree"
        );
        assert!(!module_caches(&check_warm));
        assert_eq!(
            dist(&bundle_warm),
            ["dist/app.js".to_owned(), format!("dist/chunks/{tag}.js")]
        );
        assert_outside_intact(&f);
    }

    // A tampered warm tree outside the scripts' control: a symlinked
    // `node_modules` entry fails the executor layout check and rebuilds cold.
    let check = mark(&check_warm);
    if cfg!(target_os = "linux") {
        // node_modules is a separate read-only bind. Disturb an input parent.
        fs::remove_dir_all(check_warm.join("src")).unwrap();
        std::os::unix::fs::symlink(&f.outside, check_warm.join("src")).unwrap();
    } else {
        std::os::unix::fs::symlink(&f.outside, check_warm.join("node_modules/.planted")).unwrap();
    }
    write_file(root, "fe/src/ui.mjs", "export const TAG = 'v5';\n");
    verify(root, &["verify"], 0);
    assert!(
        !reused(&check_warm, &check),
        "layout drift must force a cold tree"
    );
    assert!(check_warm
        .join("node_modules/.planted")
        .symlink_metadata()
        .is_err());
    assert_outside_intact(&f);

    // Hermetic mode still passes from the same sources.
    let herm = verify(root, &["--exec-mode", "hermetic", "verify", "--full"], 0);
    assert_eq!(herm["ok"], true);
    assert_outside_intact(&f);
}

#[test]
fn failed_and_interrupted_builds_restart_cold_and_clean() {
    if !has_tool("node") || !has_tool("npm") {
        eprintln!("skipping: node/npm unavailable");
        return;
    }
    let f = fixture();
    let root = &f.root;
    verify(root, &["verify", "--full"], 0);
    write_file(root, "fe/src/ui.mjs", "export const TAG = 'v2';\n");
    verify(root, &["verify"], 0);
    let warm = warm_dir_with(root, ".anneal/typecheck.ok");

    for mode in ["fail", "kill"] {
        write_file(
            root,
            "fe/src/mode.mjs",
            &format!("export const MODE = '{mode}';\n"),
        );
        let broken = verify(root, &["verify"], 1);
        assert_eq!(broken["ok"], false, "{mode}");
        assert_outside_intact(&f);
        // Nothing from the broken run is committed: its writes are still on
        // disk, so the recovery below must start cold to pass its probe.
        assert!(warm.join("stray").is_dir() && warm.join(".anneal-npm-warm").is_dir());
        if cfg!(not(target_os = "linux")) {
            // A failed script still has its caches dropped; a killed runner cannot.
            assert_eq!(module_caches(&warm), mode == "kill", "{mode}");
        }

        let prior = mark(&warm);
        write_file(root, "fe/src/mode.mjs", "export const MODE = 'ok';\n");
        write_file(
            root,
            "fe/src/ui.mjs",
            &format!("export const TAG = '{mode}';\n"),
        );
        let recovered = verify(root, &["verify"], 0);
        assert_eq!(cache(&recovered, TYPECHECK), "none");
        assert!(
            !reused(&warm, &prior),
            "an uncommitted {mode} run must not be reused"
        );
        assert!(!module_caches(&warm));
        assert_outside_intact(&f);
    }
}

#[test]
fn warm_outputs_that_overlap_inputs_keep_inputs_and_drop_stale_outputs() {
    if !has_tool("node") || !has_tool("npm") {
        eprintln!("skipping: node/npm unavailable");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    write_file(&root, ".gitignore", ".anneal/\n");
    write_file(
        &root,
        "fe/package.json",
        r#"{"name":"fe","version":"1.0.0","private":true,"scripts":{"build":"node build.js"}}"#,
    );
    write_file(
        &root,
        "fe/package-lock.json",
        r#"{"name":"fe","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fe","version":"1.0.0"}}}"#,
    );
    // `dist/vendor.js` is a checked-in input inside the declared output dir.
    write_file(&root, "fe/dist/vendor.js", "vendor\n");
    write_file(
        &root,
        "fe/build.js",
        "const fs = require('fs');\n\
         if (fs.readFileSync('dist/vendor.js', 'utf8') !== 'vendor\\n') process.exit(2);\n\
         if (fs.readdirSync('dist').length !== 1) process.exit(3);\n\
         fs.writeFileSync(`dist/${require('./src/ui.js')}.js`, 'out');\n",
    );
    write_file(&root, "fe/src/ui.js", "module.exports = 'v1';\n");
    write_file(
        &root,
        "fe/BUILD",
        r#"npm_workspace(
    name = "app",
    scripts = {"build": {"kind": "build", "output_dirs": ["dist"], "deterministic": True}},
)
"#,
    );
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);

    verify(&root, &["verify", "--full"], 0);
    write_file(&root, "fe/src/ui.js", "module.exports = 'v2';\n");
    verify(&root, &["verify"], 0);
    let warm = warm_dir_with(&root, "dist/v2.js");
    let prior = mark(&warm);
    write_file(&root, "fe/src/ui.js", "module.exports = 'v3';\n");
    verify(&root, &["verify"], 0);
    assert!(reused(&warm, &prior));
    let mut names: Vec<_> = fs::read_dir(warm.join("dist"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["v3.js", "vendor.js"]);
}

/// A script may leave directories it cannot write to (e.g. copied from a
/// read-only store). The executor relaxes them when pruning, so the next run
/// still reuses its warm tree.
#[test]
fn unwritable_leftovers_do_not_break_warm_reuse() {
    if !has_tool("node") || !has_tool("npm") {
        eprintln!("skipping: node/npm unavailable");
        return;
    }
    let f = fixture();
    let root = &f.root;
    write_file(root, "fe/src/mode.mjs", "export const MODE = 'ro';\n");
    verify(root, &["verify", "--full"], 0);
    write_file(root, "fe/src/ui.mjs", "export const TAG = 'v2';\n");
    verify(root, &["verify"], 0);
    let warm = warm_dir_with(root, ".anneal/typecheck.ok");
    for tag in ["v3", "v4"] {
        let prior = mark(&warm);
        write_file(
            root,
            "fe/src/ui.mjs",
            &format!("export const TAG = '{tag}';\n"),
        );
        verify(root, &["verify"], 0);
        assert!(
            reused(&warm, &prior),
            "{tag}: unwritable leftovers must not force a cold tree"
        );
    }
    assert_outside_intact(&f);
}
