//! End-to-end correctness tests for Track D incremental BUILD loading and
//! memoized multi-target analysis through the `anneal` CLI.

mod common;
use common::write_file as write;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

fn anneal_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_anneal"))
}

fn write_preserving_mtime(path: &Path, contents: &str) {
    let orig_mtime = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, contents).unwrap();
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(orig_mtime).unwrap();
}

fn run_anneal(root: &Path, args: &[&str]) -> Output {
    Command::new(anneal_bin())
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .args(args)
        .output()
        .expect("run anneal")
}

fn run_anneal_ok(root: &Path, args: &[&str]) -> Output {
    let out = run_anneal(root, args);
    assert!(
        out.status.success(),
        "anneal {:?} failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

fn run_git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.email=test@anneal.local",
            "-c",
            "user.name=test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git(root: &Path) {
    run_git(root, &["init", "-q", "-b", "main"]);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "initial"]);
}

/// Snapshot every path under `dir` (relative path -> (is_dir, len, mtime, bytes_if_file))
/// so tests can prove strictly zero filesystem writes occurred.
fn snapshot_tree(dir: &Path) -> BTreeMap<PathBuf, (bool, u64, SystemTime, Vec<u8>)> {
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return out;
    }
    fn walk(
        base: &Path,
        cur: &Path,
        out: &mut BTreeMap<PathBuf, (bool, u64, SystemTime, Vec<u8>)>,
    ) {
        let mut entries: Vec<_> = fs::read_dir(cur).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path).unwrap();
            let mtime = meta.modified().unwrap();
            if meta.is_dir() {
                out.insert(rel, (true, 0, mtime, Vec::new()));
                walk(base, &path, out);
            } else if meta.is_file() {
                let bytes = fs::read(&path).unwrap();
                out.insert(rel, (false, meta.len(), mtime, bytes));
            } else {
                out.insert(rel, (false, meta.len(), mtime, Vec::new()));
            }
        }
    }
    walk(dir, dir, &mut out);
    out
}

fn setup_multi_pkg_workspace(root: &Path) {
    write(root, ".gitignore", ".anneal/\n");
    write(root, "constants.bzl", "BANNER = \"v111\"\n");
    write(
        root,
        "macros.bzl",
        r#"
load("//:constants.bzl", "BANNER")

def pkg_rules(pkg, name, deps = []):
    out_file = name + ".txt"
    genrule(
        name = name,
        srcs = ["in.txt"],
        deps = deps,
        outs = [out_file],
        cmd = "printf '%s:' '" + BANNER + "' > " + out_file + " && cat in.txt >> " + out_file,
        deterministic = True,
    )
    command_test(
        name = name + "_test",
        deps = ["//" + pkg + ":" + name],
        cmd = "grep -F '" + BANNER + ":' " + out_file + " > /dev/null",
        deterministic = True,
    )
"#,
    );
    write(root, "p0/in.txt", "zero\n");
    write(
        root,
        "p0/BUILD",
        "load(\"//:macros.bzl\", \"pkg_rules\")\npkg_rules(pkg = \"p0\", name = \"p0\")\n",
    );
    write(root, "p1/in.txt", "one\n");
    write(
        root,
        "p1/BUILD.anneal",
        "load(\"//:macros.bzl\", \"pkg_rules\")\npkg_rules(pkg = \"p1\", name = \"p1\", deps = [\"//p0:p0\"])\n",
    );
    write(root, "p2/in.txt", "two\n");
    write(
        root,
        "p2/BUILD",
        "load(\"//:macros.bzl\", \"pkg_rules\")\npkg_rules(pkg = \"p2\", name = \"p2\", deps = [\"//p1:p1\"])\n",
    );
    init_git(root);
}

#[test]
fn edit_loop_invalidates_on_build_transitive_bzl_and_graph_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup_multi_pkg_workspace(root);

    // 1. Cold build //... populates the persistent load cache and builds all 3 packages.
    let out1 = run_anneal_ok(root, &["build", "//...", "--json"]);
    let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["ok"], true);
    assert_eq!(j1["summary"]["executed"], 3);
    assert_eq!(j1["summary"]["local_hits"], 0);

    let cache_file = root.join(".anneal/local/load-cache/v1.bin");
    assert!(
        cache_file.is_file(),
        "mutating build must create load cache"
    );
    let cache_bytes_after_cold = fs::read(&cache_file).unwrap();
    let cache_mtime_after_cold = fs::metadata(&cache_file).unwrap().modified().unwrap();

    // 2. Warm no-op build //... hits all actions AND does not rewrite load cache.
    let out2 = run_anneal_ok(root, &["build", "//...", "--json"]);
    let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j2["ok"], true);
    assert_eq!(j2["summary"]["executed"], 0);
    assert_eq!(j2["summary"]["local_hits"], 3);
    assert_eq!(
        fs::metadata(&cache_file).unwrap().modified().unwrap(),
        cache_mtime_after_cold,
        "warm no-op build should not rewrite unchanged load cache"
    );
    assert_eq!(fs::read(&cache_file).unwrap(), cache_bytes_after_cold);

    // 3. Leaf source edit executes only p2; p0 and p1 remain cached.
    write(root, "p2/in.txt", "two-edited\n");
    let out3 = run_anneal_ok(root, &["build", "//...", "--json"]);
    let j3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(j3["ok"], true);
    assert_eq!(j3["summary"]["executed"], 1);
    assert_eq!(j3["summary"]["local_hits"], 2);

    // 4. Same-length, same-mtime edit to transitive constants.bzl invalidates all 3 targets.
    write_preserving_mtime(&root.join("constants.bzl"), "BANNER = \"v222\"\n");
    let out4 = run_anneal_ok(root, &["build", "//...", "--json"]);
    let j4: serde_json::Value = serde_json::from_slice(&out4.stdout).unwrap();
    assert_eq!(j4["ok"], true);
    assert_eq!(j4["summary"]["executed"], 3);
    let inspected = run_anneal_ok(root, &["inspect", "//p2:p2", "--text"]);
    let text = String::from_utf8_lossy(&inspected.stdout);
    assert!(text.contains("v222:two-edited"), "got: {text}");

    // 5. Same-length, same-mtime edit to p2/BUILD (change target name p2 -> p9).
    let old_build = fs::read_to_string(root.join("p2/BUILD")).unwrap();
    let new_build = old_build.replace("name = \"p2\"", "name = \"p9\"");
    assert_eq!(old_build.len(), new_build.len());
    write_preserving_mtime(&root.join("p2/BUILD"), &new_build);
    let out5 = run_anneal_ok(root, &["test", "//...", "--json"]);
    let j5: serde_json::Value = serde_json::from_slice(&out5.stdout).unwrap();
    assert_eq!(j5["ok"], true);
    let names: Vec<&str> = j5["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["action"].as_str())
        .collect();
    assert!(
        names.iter().any(|n| n.contains("//p2:p9_test")),
        "expected renamed test //p2:p9_test, got {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("//p2:p2_test")),
        "stale target //p2:p2_test must not remain, got {names:?}"
    );

    // 6. Graph change: adding a new package is immediately picked up.
    write(root, "p3/in.txt", "three\n");
    write(
        root,
        "p3/BUILD",
        "load(\"//:macros.bzl\", \"pkg_rules\")\npkg_rules(pkg = \"p3\", name = \"p3\", deps = [\"//p2:p9\"])\n",
    );
    let out6 = run_anneal_ok(root, &["build", "//...", "--json"]);
    let j6: serde_json::Value = serde_json::from_slice(&out6.stdout).unwrap();
    assert_eq!(j6["ok"], true);
    assert_eq!(j6["actions"].as_array().unwrap().len(), 4);

    // 7. Ambiguous dual BUILD + BUILD.anneal in a cached package fails cleanly.
    write(
        root,
        "p1/BUILD",
        "filegroup(name = \"dup\", srcs = [\"in.txt\"])\n",
    );
    let ambig = run_anneal(root, &["build", "//..."]);
    assert!(!ambig.status.success());
    let stderr = String::from_utf8_lossy(&ambig.stderr);
    assert!(
        stderr.contains("ambiguous") && stderr.contains("p1/BUILD.anneal"),
        "expected ambiguity diagnostic, got: {stderr}"
    );
}

#[test]
fn read_only_cli_commands_make_zero_writes_before_and_after_build() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup_multi_pkg_workspace(root);

    let read_only_cmds: &[&[&str]] = &[
        &["describe", "--json"],
        &["deps", "//p2:p2", "--json"],
        &["rdeps", "//p0:p0", "--json"],
        &["owners", "p1/in.txt", "--json"],
        &["tests-for", "p0/in.txt", "--json"],
        &["plan", "--json"],
        &["audit", "--json"],
        &["affected", "--format", "json"],
        &["why", "//p2:p2", "//p0:p0"],
    ];

    // Phase 1: fresh checkout with NO .anneal/ directory — zero writes allowed.
    for cmd in read_only_cmds {
        run_anneal_ok(root, cmd);
        assert!(
            !root.join(".anneal").exists(),
            "read-only command {:?} must not create .anneal/",
            cmd
        );
    }

    // Phase 2: populate .anneal/local/load-cache/v1.bin via a real build.
    run_anneal_ok(root, &["build", "//...", "--json"]);
    let anneal_dir = root.join(".anneal");
    assert!(anneal_dir.join("local/load-cache/v1.bin").is_file());

    // Edit p2/BUILD so the load cache is stale for p2, then snapshot .anneal/.
    write(
        root,
        "p2/BUILD",
        "load(\"//:macros.bzl\", \"pkg_rules\")\npkg_rules(pkg = \"p2\", name = \"p2_new\", deps = [\"//p1:p1\"])\n",
    );
    let before_anneal = snapshot_tree(&anneal_dir);

    let post_edit_cmds: &[&[&str]] = &[
        &["describe", "--json"],
        &["deps", "//p2:p2_new", "--json"],
        &["rdeps", "//p1:p1", "--json"],
        &["owners", "p2/in.txt", "--json"],
        &["tests-for", "p0/in.txt", "--json"],
        &["plan", "--json"],
        &["audit", "--json"],
        &["affected", "--format", "json"],
        &["why", "//p2:p2_new", "//p0:p0"],
    ];
    for cmd in post_edit_cmds {
        let out = run_anneal_ok(root, cmd);
        if *cmd == ["describe", "--json"] {
            let desc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            let targets = desc["targets"].as_array().unwrap();
            assert!(targets.iter().any(|t| t == "//p2:p2_new"));
            assert!(!targets.iter().any(|t| t == "//p2:p2"));
        }
    }

    let after_anneal = snapshot_tree(&anneal_dir);
    assert_eq!(
        before_anneal, after_anneal,
        "read-only CLI commands must perform zero writes under .anneal/ even on cache miss"
    );
}

#[test]
fn path_boundaries_and_corrupt_cache_recovery_in_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup_multi_pkg_workspace(root);

    run_anneal_ok(root, &["build", "//...", "--json"]);
    let cache_file = root.join(".anneal/local/load-cache/v1.bin");

    // 1. Corrupt load cache: read-only describe still works without modifying v1.bin,
    // and mutating build heals v1.bin cleanly.
    fs::write(&cache_file, b"ANLC0001corrupt-payload").unwrap();
    let corrupt_before = fs::read(&cache_file).unwrap();
    run_anneal_ok(root, &["describe", "--json"]);
    assert_eq!(
        fs::read(&cache_file).unwrap(),
        corrupt_before,
        "read-only describe must not rewrite corrupt load cache"
    );
    run_anneal_ok(root, &["build", "//...", "--json"]);
    assert_ne!(
        fs::read(&cache_file).unwrap(),
        corrupt_before,
        "mutating build should heal corrupt load cache"
    );

    // 2. Adding nested anneal.toml excludes p2 from workspace commands.
    write(root, "p2/anneal.toml", "[toolchains]\n");
    let desc_out = run_anneal_ok(root, &["describe", "--json"]);
    let desc: serde_json::Value = serde_json::from_slice(&desc_out.stdout).unwrap();
    let targets: Vec<&str> = desc["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(!targets.iter().any(|t| t.starts_with("//p2:")));
    assert!(targets.contains(&"//p0:p0"));
    assert!(targets.contains(&"//p1:p1"));
    fs::remove_file(root.join("p2/anneal.toml")).unwrap();

    // 3. Adding CMakeCache.txt excludes p2 from workspace commands.
    write(
        root,
        "p2/CMakeCache.txt",
        "CMAKE_PROJECT_NAME:STATIC=demo\n",
    );
    let desc_out = run_anneal_ok(root, &["describe", "--json"]);
    let desc: serde_json::Value = serde_json::from_slice(&desc_out.stdout).unwrap();
    let targets: Vec<&str> = desc["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(!targets.iter().any(|t| t.starts_with("//p2:")));
    fs::remove_file(root.join("p2/CMakeCache.txt")).unwrap();

    // 4. Symlinked load-cache directory must never be written through.
    let outside = tmp.path().join("outside-target");
    fs::create_dir_all(&outside).unwrap();
    fs::remove_dir_all(root.join(".anneal/local/load-cache")).unwrap();
    symlink(&outside, root.join(".anneal/local/load-cache")).unwrap();
    run_anneal_ok(root, &["build", "//p0:p0", "--json"]);
    assert!(
        !outside.join("v1.bin").exists(),
        "CLI must not write load cache through a symlinked directory"
    );
}
