//! Helpers shared by `anneal-cli` integration test crates.
//!
//! Each test file compiles this module separately, so helpers unused by a given
//! file are expected.
#![allow(dead_code)]

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Write `contents` to `root/rel`, creating parent directories as needed.
pub fn write_file(root: &Path, rel: &str, contents: &(impl AsRef<[u8]> + ?Sized)) {
    write_path(&root.join(rel), contents);
}

/// Prefer host toolchains unless the environment pins a toolchain manifest.
pub fn prefer_host_toolchains(cmd: &mut Command) -> &mut Command {
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd
}

/// `anneal --workspace-root <root> <args>` against the workspace-local store.
pub fn anneal_local(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local")
        .arg("--workspace-root")
        .arg(root)
        .args(args);
    cmd
}

/// Run [`anneal_local`] with host toolchains preferred.
pub fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = anneal_local(root, args);
    prefer_host_toolchains(&mut cmd)
        .output()
        .expect("run anneal")
}

/// Drop inherited `ANNEAL_*` settings except the toolchain manifest and rustc
/// wrapper, so the child sees only what the test configures.
pub fn clear_inherited_anneal_env(cmd: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| {
            k.starts_with("ANNEAL_")
                && k != "ANNEAL_TOOLCHAIN_MANIFEST"
                && k != "ANNEAL_RUSTC_WRAPPER"
        }) {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn find_wrapper(depth: usize) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .take(depth)
        .map(|dir| dir.join("anneal-rustc-wrapper"))
        .find(|candidate| candidate.is_file())
}

/// Limit local lookups to the five nearest parent directories.
pub fn rustc_wrapper_near_test_exe() -> Option<PathBuf> {
    find_wrapper(5)
}

/// `ANNEAL_RUSTC_WRAPPER` when it names a file, else [`rustc_wrapper_near_test_exe`].
pub fn rustc_wrapper() -> Option<PathBuf> {
    std::env::var_os("ANNEAL_RUSTC_WRAPPER")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(rustc_wrapper_near_test_exe)
}

/// Like [`rustc_wrapper_near_test_exe`], panicking when the wrapper is not built.
pub fn require_rustc_wrapper() -> PathBuf {
    require_wrapper(5)
}

/// Some test binaries can run in deeply nested Cargo target directories.
pub fn require_ancestor_wrapper() -> PathBuf {
    require_wrapper(usize::MAX)
}

fn require_wrapper(depth: usize) -> PathBuf {
    find_wrapper(depth).unwrap_or_else(|| {
        panic!(
            "anneal-rustc-wrapper binary missing above `{}` — run `cargo build -p anneal-rustc-wrapper` first",
            std::env::current_exe().unwrap().display()
        )
    })
}

/// Use the workspace as cwd and isolate developer settings and remote caches.
pub fn workspace_command(root: &Path, store: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.current_dir(root)
        .env("ANNEAL_STORE_DIR", store)
        .env("XDG_CONFIG_HOME", root.join(".anneal/user"))
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS");
    cmd
}

pub fn run_json(cmd: &mut Command, exit: i32) -> Value {
    let out = cmd.arg("--json").output().expect("run anneal");
    assert_eq!(
        out.status.code(),
        Some(exit),
        "{:?}: {}",
        cmd.get_args(),
        text(&out)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}) for {:?}: {}",
            cmd.get_args(),
            text(&out)
        )
    })
}

pub fn local_json(root: &Path, args: &[&str], exit: i32) -> Value {
    run_json(workspace_command(root, "local").args(args), exit)
}

pub fn success(out: Output, args: &[&str]) -> String {
    assert!(out.status.success(), "{args:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap()
}

pub fn success_report(raw: &str) -> Value {
    let val: Value =
        serde_json::from_str(raw).unwrap_or_else(|e| panic!("invalid JSON ({e}):\n{raw}"));
    assert_eq!(val["version"], 1, "{val}");
    assert_eq!(val["ok"], true, "{val}");
    val
}

pub fn text(out: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

pub fn offline_anneal(root: &Path, args: &[&str]) -> Output {
    anneal_local(root, args)
        .env_remove("ANNEAL_REMOTE_CACHE")
        .output()
        .expect("run anneal")
}

pub fn offline_host_anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = anneal_local(root, args);
    cmd.env_remove("ANNEAL_REMOTE_CACHE");
    prefer_host_toolchains(&mut cmd)
        .output()
        .expect("run anneal")
}

pub fn run_git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

pub fn git_init_and_commit(root: &Path) {
    run_git(root, &["init", "-q"]);
    run_git(root, &["add", "-A"]);
    run_git(root, &["commit", "-q", "-m", "initial"]);
}

pub fn assert_ok(out: &Output, ctx: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{ctx} failed (status {:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    stdout
}

pub fn strings(val: &Value) -> Vec<String> {
    val.as_array()
        .expect("expected JSON array")
        .iter()
        .map(|v| v.as_str().expect("expected JSON string").to_owned())
        .collect()
}

pub fn commit_seed(root: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec!["commit", "-qm", "seed"],
    ] {
        assert!(Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false"
            ])
            .args(args)
            .status()
            .unwrap()
            .success());
    }
}

pub fn read_tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(cur) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                walk(base, &path, out);
            } else if ft.is_file() {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    walk(dir, dir, &mut out);
    out
}

pub fn has_tool(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

pub fn run_with_wrapper(root: &Path, store: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    // CI turns on clean macro verification, which bypasses the reuse under test.
    cmd.env_remove("CI")
        .env("ANNEAL_STORE_DIR", store)
        .env("ANNEAL_RUSTC_WRAPPER", require_rustc_wrapper());
    prefer_host_toolchains(&mut cmd)
        .arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

pub fn write_path(path: &Path, body: &(impl AsRef<[u8]> + ?Sized)) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body.as_ref()).unwrap();
}

pub fn package_workspace(build: &str) -> tempfile::TempDir {
    workspace(&[("pkg/BUILD", build)])
}

/// Create a temporary workspace from relative paths and their initial contents.
pub fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    for &(path, contents) in files {
        write_file(tmp.path(), path, contents);
    }
    tmp
}
