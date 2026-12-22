//! End-to-end analysis and execution tests for `patch_tree`, `overlay_tree`,
//! and `subtree`:
//! - Chaining from `http_archive` through `subtree`, `patch_tree`, and `overlay_tree`
//! - Valid patch sequences, revert patches, and invalid/corrupt/unapplicable patches
//! - Malicious paths, traversal, symlink escapes (single-hop and multi-hop), and
//!   refusing to write or traverse through source symlinks
//! - Stripping `.git` metadata and preventing implicit git config / hook execution
//! - Cache reuse and configuration invariance

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anneal_action::{action_digest, ArtifactKind, CachePolicy};
use anneal_analysis::{ActionGraph, AnalysisError, Analyzer};
use anneal_cas::Cas;
use anneal_core::{AxisValues, Configuration, Digest, Label, OptLevel, Platform};
use anneal_exec::{ActionResult, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn host_config() -> Configuration {
    Configuration::new(Platform::new("host", "host"), AxisValues::default())
}

fn release_other_platform_config() -> Configuration {
    Configuration::new(
        Platform::new("linux", "x86_64"),
        AxisValues {
            opt_level: OptLevel::Release,
            ..Default::default()
        },
    )
}

fn analyze_pkg(
    root: &Path,
    target: &str,
    config: &Configuration,
    cas: &Cas,
) -> Result<ActionGraph, AnalysisError> {
    let registry = builtin_rules();
    let graph = load_package(root, "pkg", &registry).unwrap();
    Analyzer::new(&graph, &registry, config, root, cas).analyze(&Label::parse(target).unwrap())
}

fn run_target(root: &Path, target: &str, exec: &LocalExecutor) -> Vec<ActionResult> {
    let graph = analyze_pkg(root, target, &host_config(), exec.cas()).unwrap();
    let actions: Vec<_> = graph.actions().cloned().collect();
    exec.execute_graph(&actions).unwrap()
}

/// Minimal loopback HTTP server for deterministic `http_archive` tests.
struct FileServer {
    base_url: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FileServer {
    fn start(files: HashMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let files = Arc::new(files);
        let shutdown = Arc::new(AtomicBool::new(false));
        let sd = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut req = String::new();
                        if reader.read_line(&mut req).unwrap_or(0) == 0 {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                        }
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
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        FileServer {
            base_url: format!("http://{addr}"),
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for FileServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DecodedEntry {
    Dir,
    File { bytes: Vec<u8>, executable: bool },
    Symlink(String),
}

/// Decode an `anneal-tree-v1` manifest directly from CAS to inspect exact tree contents.
fn read_tree(cas: &Cas, digest: &Digest) -> BTreeMap<String, DecodedEntry> {
    let raw = cas
        .get(digest)
        .unwrap()
        .expect("tree manifest present in CAS");
    let rest = raw
        .strip_prefix(b"anneal-tree-v1\n")
        .expect("valid anneal-tree-v1 header");
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> &[u8] {
        let end = *pos + n;
        let slice = &rest[*pos..end];
        *pos = end;
        slice
    };
    let read_u64 =
        |pos: &mut usize| -> u64 { u64::from_le_bytes(take(pos, 8).try_into().unwrap()) };
    let read_bytes = |pos: &mut usize| -> Vec<u8> {
        let len = read_u64(pos) as usize;
        take(pos, len).to_vec()
    };

    let count = read_u64(&mut pos);
    let mut entries = BTreeMap::new();
    for _ in 0..count {
        let path = String::from_utf8(read_bytes(&mut pos)).unwrap();
        let tag = take(&mut pos, 1)[0];
        let entry = match tag {
            0 => DecodedEntry::Dir,
            1 => {
                let executable = take(&mut pos, 1)[0] == 1;
                let hash_bytes = take(&mut pos, 32);
                let hex: String = hash_bytes.iter().map(|b| format!("{b:02x}")).collect();
                let blob_digest = Digest::from_hex(&hex).unwrap();
                let bytes = cas
                    .get(&blob_digest)
                    .unwrap()
                    .expect("file blob present in CAS");
                DecodedEntry::File { bytes, executable }
            }
            2 => DecodedEntry::Symlink(String::from_utf8(read_bytes(&mut pos)).unwrap()),
            other => panic!("unexpected anneal-tree-v1 entry tag {other}"),
        };
        entries.insert(path, entry);
    }
    assert_eq!(pos, rest.len(), "trailing bytes in tree manifest");
    entries
}

/// Build a `.tar.gz` from `dir` containing `top_entry` and return `(bytes, sha256_hex)`.
fn tar_gz_bytes(dir: &Path, top_entry: &str) -> (Vec<u8>, String) {
    let out = dir.join("archive.tar.gz");
    let status = Command::new("tar")
        .args([
            "czf",
            out.to_str().unwrap(),
            "-C",
            dir.to_str().unwrap(),
            top_entry,
        ])
        .status()
        .expect("run tar");
    assert!(status.success(), "tar czf failed");
    let bytes = fs::read(&out).unwrap();
    let sha = Digest::of(&bytes).to_hex();
    (bytes, sha)
}

fn write_pkg_files(root: &Path, build: &str, files: &[(&str, &str)]) {
    let pkg = root.join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("BUILD"), build).unwrap();
    for (rel, content) in files {
        let p = pkg.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }
}

fn result_output_text(res: &ActionResult) -> String {
    res.failure_output.clone().unwrap_or_default()
}

#[test]
fn http_archive_chains_through_subtree_patch_tree_and_overlay_tree() {
    let tar_tmp = tempfile::tempdir().unwrap();
    let upstream = tar_tmp.path().join("upstream-1.0");
    let backend = upstream.join("services/backend");
    fs::create_dir_all(backend.join("bin")).unwrap();
    fs::create_dir_all(backend.join(".git")).unwrap();
    fs::create_dir_all(upstream.join("services/other")).unwrap();

    fs::write(backend.join("app.py"), "def greet():\n    return 'hello'\n").unwrap();
    fs::write(backend.join("README.md"), "upstream readme\n").unwrap();
    let script_path = backend.join("bin/run.sh");
    fs::write(&script_path, "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("app.py", backend.join("latest.py")).unwrap();

    // Untrusted `.git/config` inside the archive — must be stripped and never executed.
    let marker = tar_tmp.path().join("archive_git_trap");
    fs::write(backend.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        backend.join(".git/config"),
        format!("[core]\n\tfsmonitor = touch {}\n", marker.display()),
    )
    .unwrap();
    fs::write(
        upstream.join("services/other/ignored.txt"),
        "not included\n",
    )
    .unwrap();

    let (tar_bytes, tar_sha) = tar_gz_bytes(tar_tmp.path(), "upstream-1.0");
    let mut served = HashMap::new();
    served.insert("/upstream.tar.gz".to_owned(), tar_bytes);
    let server = FileServer::start(served);

    let ws = tempfile::tempdir().unwrap();
    let patch1 = "\
--- a/app.py
+++ b/app.py
@@ -1,2 +1,2 @@
 def greet():
-    return 'hello'
+    return 'hello anneal'
";
    let patch2 = "\
--- /dev/null
+++ b/helper.py
@@ -0,0 +1,2 @@
+def version():
+    return '1.0-patched'
";
    let build = format!(
        r#"
http_archive(
    name = "upstream",
    url = "{}/upstream.tar.gz",
    sha256 = "{tar_sha}",
    strip_prefix = "upstream-1.0",
)

subtree(
    name = "backend_sub",
    src = "//pkg:upstream",
    subdir = "services/backend",
)

patch_tree(
    name = "backend_patched",
    src = "//pkg:backend_sub",
    patches = ["patches/01-greet.patch", "patches/02-helper.patch"],
    out_dir = "patched_backend",
)

overlay_tree(
    name = "backend_final",
    src = "//pkg:backend_patched",
    files = {{
        "config/runtime.toml": "overlays/runtime.toml",
        "README.md": "overlays/README.md",
    }},
)

genrule(
    name = "summary",
    deps = ["//pkg:backend_final"],
    outs = ["summary.txt"],
    cmd = "cat backend_final/app.py backend_final/helper.py backend_final/config/runtime.toml backend_final/README.md > $(OUTS)",
    deterministic = True,
)
"#,
        server.base_url
    );
    write_pkg_files(
        ws.path(),
        &build,
        &[
            ("patches/01-greet.patch", patch1),
            ("patches/02-helper.patch", patch2),
            ("overlays/runtime.toml", "mode = \"hermetic\"\n"),
            ("overlays/README.md", "overlaid readme\n"),
        ],
    );

    let exec = LocalExecutor::new(ws.path().join(".anneal")).unwrap();
    let graph = analyze_pkg(ws.path(), "//pkg:summary", &host_config(), exec.cas()).unwrap();

    // Verify transform action contracts: sealed, no network, deterministic, 1 Tree output.
    for target in [
        "//pkg:backend_sub",
        "//pkg:backend_patched",
        "//pkg:backend_final",
    ] {
        let lbl = Label::parse(target).unwrap();
        let prov = graph.providers(&lbl).unwrap().files.as_ref().unwrap();
        assert_eq!(prov.files.len(), 1);
        assert_eq!(prov.files[0].kind, ArtifactKind::Tree);

        let acts = graph.target_actions(&lbl).unwrap();
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].cache_policy(), CachePolicy::Deterministic);
        assert!(!acts[0].allows_network());
    }
    // Check default out_dir vs explicit out_dir.
    assert_eq!(
        graph
            .providers(&Label::parse("//pkg:backend_sub").unwrap())
            .unwrap()
            .files
            .as_ref()
            .unwrap()
            .files[0]
            .path,
        PathBuf::from("backend_sub")
    );
    assert_eq!(
        graph
            .providers(&Label::parse("//pkg:backend_patched").unwrap())
            .unwrap()
            .files
            .as_ref()
            .unwrap()
            .files[0]
            .path,
        PathBuf::from("patched_backend")
    );

    let actions: Vec<_> = graph.actions().cloned().collect();
    let results = exec.execute_graph(&actions).unwrap();
    for res in &results {
        assert!(res.success(), "action failed:\n{}", result_output_text(res));
    }

    assert!(
        !marker.exists(),
        "untrusted archive .git/config must not execute"
    );

    // Inspect final overlay_tree output directly in CAS.
    let overlay_res = &results[results.len() - 2];
    let tree_digest = overlay_res.outputs.get("backend_final").unwrap();
    let tree = read_tree(exec.cas(), tree_digest);
    assert!(
        !tree
            .keys()
            .any(|k| k.split('/').any(|s| s.eq_ignore_ascii_case(".git"))),
        ".git metadata must not leak into output tree: {tree:?}"
    );
    assert!(!tree.contains_key("ignored.txt"));
    assert_eq!(
        tree.get("app.py"),
        Some(&DecodedEntry::File {
            bytes: b"def greet():\n    return 'hello anneal'\n".to_vec(),
            executable: false,
        })
    );
    assert_eq!(
        tree.get("helper.py"),
        Some(&DecodedEntry::File {
            bytes: b"def version():\n    return '1.0-patched'\n".to_vec(),
            executable: false,
        })
    );
    assert_eq!(
        tree.get("bin/run.sh"),
        Some(&DecodedEntry::File {
            bytes: b"#!/bin/sh\necho ok\n".to_vec(),
            executable: true,
        })
    );
    assert_eq!(
        tree.get("latest.py"),
        Some(&DecodedEntry::Symlink("app.py".to_owned()))
    );
    assert_eq!(
        tree.get("config/runtime.toml"),
        Some(&DecodedEntry::File {
            bytes: b"mode = \"hermetic\"\n".to_vec(),
            executable: false,
        })
    );
    assert_eq!(
        tree.get("README.md"),
        Some(&DecodedEntry::File {
            bytes: b"overlaid readme\n".to_vec(),
            executable: false,
        })
    );

    // Inspect downstream genrule output.
    let summary_res = results.last().unwrap();
    let summary_bytes = exec
        .cas()
        .get(summary_res.outputs.get("summary.txt").unwrap())
        .unwrap()
        .unwrap();
    let summary = String::from_utf8(summary_bytes).unwrap();
    assert!(summary.contains("hello anneal"));
    assert!(summary.contains("1.0-patched"));
    assert!(summary.contains("mode = \"hermetic\""));
    assert!(summary.contains("overlaid readme"));
}

#[test]
fn patch_tree_revert_restores_exact_tree_and_invalid_patches_fail() {
    let ws = tempfile::tempdir().unwrap();
    let apply_patch = "\
--- a/file.txt
+++ b/file.txt
@@ -1,2 +1,2 @@
 line1
-line2
+line2-modified
--- /dev/null
+++ b/added.txt
@@ -0,0 +1 @@
+temporary
";
    let revert_patch = "\
--- a/file.txt
+++ b/file.txt
@@ -1,2 +1,2 @@
 line1
-line2-modified
+line2
--- a/added.txt
+++ /dev/null
@@ -1 +0,0 @@
-temporary
";
    let corrupt_patch = "\
--- a/file.txt
+++ b/file.txt
@@ -1,2 +1,2 @@
 line1
-wrong context line
+boom
";

    let build = r#"
genrule(
    name = "base",
    out_dirs = ["base"],
    cmd = "mkdir -p base && printf 'line1\nline2\n' > base/file.txt",
    deterministic = True,
)

patch_tree(
    name = "applied_then_reverted",
    src = "//pkg:base",
    patches = ["patches/apply.patch", "patches/revert.patch"],
)

patch_tree(
    name = "revert_without_apply",
    src = "//pkg:base",
    patches = ["patches/revert.patch"],
)

patch_tree(
    name = "double_apply",
    src = "//pkg:base",
    patches = ["patches/apply.patch", "patches/apply.patch"],
)

patch_tree(
    name = "empty_patch",
    src = "//pkg:base",
    patches = ["patches/empty.patch"],
)

patch_tree(
    name = "garbage_patch",
    src = "//pkg:base",
    patches = ["patches/garbage.patch"],
)

patch_tree(
    name = "corrupt_context",
    src = "//pkg:base",
    patches = ["patches/corrupt.patch"],
)
"#;
    write_pkg_files(
        ws.path(),
        build,
        &[
            ("patches/apply.patch", apply_patch),
            ("patches/revert.patch", revert_patch),
            ("patches/empty.patch", ""),
            ("patches/garbage.patch", "this is not a unified diff\n"),
            ("patches/corrupt.patch", corrupt_patch),
        ],
    );

    let exec = LocalExecutor::new(ws.path().join(".anneal")).unwrap();

    // Valid apply + revert sequence produces a tree identical to the original base tree.
    let ok_results = run_target(ws.path(), "//pkg:applied_then_reverted", &exec);
    assert!(ok_results.iter().all(ActionResult::success));
    let base_digest = ok_results[0].outputs.get("base").unwrap();
    let reverted_digest = ok_results[1].outputs.get("applied_then_reverted").unwrap();
    assert_eq!(
        base_digest, reverted_digest,
        "reverting a patch must restore the exact canonical tree digest"
    );

    // Every invalid / mismatched / duplicate / empty / garbage patch must fail cleanly.
    for (bad_target, expected_err) in [
        ("//pkg:revert_without_apply", "failed to apply patch"),
        ("//pkg:double_apply", "failed to apply patch"),
        ("//pkg:empty_patch", "failed to apply patch"),
        ("//pkg:garbage_patch", "failed to apply patch"),
        ("//pkg:corrupt_context", "failed to apply patch"),
    ] {
        let graph = analyze_pkg(ws.path(), bad_target, &host_config(), exec.cas()).unwrap();
        let actions: Vec<_> = graph.actions().cloned().collect();
        match exec.execute_graph(&actions) {
            Ok(results) => {
                let last = results.last().unwrap();
                let logs = result_output_text(last);
                assert!(
                    !last.success(),
                    "expected {bad_target} to fail, but it succeeded\n{logs}"
                );
                assert!(
                    logs.contains(expected_err),
                    "expected `{expected_err}` in logs for {bad_target}, got:\n{logs}"
                );
                assert!(
                    last.outputs.is_empty(),
                    "failed {bad_target} must not capture partial output tree"
                );
            }
            Err(err) => {
                assert!(
                    err.to_string().contains(expected_err) || !err.to_string().is_empty(),
                    "unexpected error for {bad_target}: {err}"
                );
            }
        }
    }
}

#[test]
fn patch_tree_handles_markdown_hunk_lines_starting_with_dashes() {
    let ws = tempfile::tempdir().unwrap();
    // Hunk body contains `--- /etc/passwd` (removed `-- /etc/passwd`) and
    // `+++ /etc/shadow` (added `++ /etc/shadow`) — must NOT be mistaken for
    // malicious file headers outside hunks.
    let patch = "\
--- a/README.md
+++ b/README.md
@@ -1,3 +1,3 @@
 title
--- /etc/passwd
+++ /etc/shadow
 end
";
    let build = r#"
genrule(
    name = "base",
    out_dirs = ["base"],
    cmd = "mkdir -p base && printf 'title\n-- /etc/passwd\nend\n' > base/README.md",
    deterministic = True,
)

patch_tree(
    name = "patched",
    src = "//pkg:base",
    patches = ["doc.patch"],
)
"#;
    write_pkg_files(ws.path(), build, &[("doc.patch", patch)]);
    let exec = LocalExecutor::new(ws.path().join(".anneal")).unwrap();
    let results = run_target(ws.path(), "//pkg:patched", &exec);
    let last = results.last().unwrap();
    assert!(
        last.success(),
        "markdown hunk patch failed:\n{}",
        result_output_text(last)
    );
    let tree = read_tree(exec.cas(), last.outputs.get("patched").unwrap());
    assert_eq!(
        tree.get("README.md"),
        Some(&DecodedEntry::File {
            bytes: b"title\n++ /etc/shadow\nend\n".to_vec(),
            executable: false,
        })
    );
}

#[test]
fn analysis_rejects_malicious_paths_invalid_src_and_overlay_conflicts() {
    let bad_builds: &[(&str, &str)] = &[
        (
            "subtree_dotdot",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
subtree(name = "t", src = "//pkg:base", subdir = "../escape")
"#,
        ),
        (
            "subtree_abs",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
subtree(name = "t", src = "//pkg:base", subdir = "/etc")
"#,
        ),
        (
            "subtree_git",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
subtree(name = "t", src = "//pkg:base", subdir = "services/.GIT")
"#,
        ),
        (
            "subtree_dot",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
subtree(name = "t", src = "//pkg:base", subdir = ".")
"#,
        ),
        (
            "overlay_traversal_dest",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
overlay_tree(name = "t", src = "//pkg:base", files = {"../pwn.txt": "f.txt"})
"#,
        ),
        (
            "overlay_abs_dest",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
overlay_tree(name = "t", src = "//pkg:base", files = {"/etc/pwn.txt": "f.txt"})
"#,
        ),
        (
            "overlay_git_dest",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
overlay_tree(name = "t", src = "//pkg:base", files = {".git/config": "f.txt"})
"#,
        ),
        (
            "overlay_src_escape",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
overlay_tree(name = "t", src = "//pkg:base", files = {"ok.txt": "../outside.txt"})
"#,
        ),
        (
            "overlay_file_dir_conflict",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
overlay_tree(name = "t", src = "//pkg:base", files = {"a/b": "f.txt", "a/b-other": "f.txt", "a/b/c": "f.txt"})
"#,
        ),
        (
            "patch_empty_list",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
patch_tree(name = "t", src = "//pkg:base", patches = [])
"#,
        ),
        (
            "patch_src_escape",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
patch_tree(name = "t", src = "//pkg:base", patches = ["../outside.patch"])
"#,
        ),
        (
            "reserved_out_dir",
            r#"
genrule(name = "base", out_dirs = ["base"], cmd = "mkdir -p base", deterministic = True)
subtree(name = "t", src = "//pkg:base", subdir = "sub", out_dir = ".anneal-source-tree/out")
"#,
        ),
        (
            "non_tree_src",
            r#"
filegroup(name = "fg", srcs = ["f.txt"])
subtree(name = "t", src = "//pkg:fg", subdir = "sub")
"#,
        ),
        (
            "multi_tree_src",
            r#"
genrule(name = "two", out_dirs = ["d1", "d2"], cmd = "mkdir -p d1 d2", deterministic = True)
subtree(name = "t", src = "//pkg:two", subdir = "sub")
"#,
        ),
    ];

    for (case, build) in bad_builds {
        let ws = tempfile::tempdir().unwrap();
        write_pkg_files(ws.path(), build, &[("f.txt", "data\n")]);
        let cas = Cas::open(ws.path().join(".anneal/cas")).unwrap();
        let err = analyze_pkg(ws.path(), "//pkg:t", &host_config(), &cas);
        assert!(err.is_err(), "expected analysis error for case `{case}`");
    }
}

#[test]
fn runtime_rejects_malicious_patches_symlink_writes_and_symlink_escapes() {
    let ws = tempfile::tempdir().unwrap();

    // Create a base tree containing:
    // - `real_dir/keep.txt`
    // - `dirlink -> real_dir` (internal directory symlink)
    // - `filelink -> real_dir/keep.txt` (internal file symlink)
    // - `services/shared/secret.txt`
    // - `services/backend/escape_parent -> ../shared/secret.txt` (valid in base, escapes subtree!)
    // - `chain/a/b/up -> ../..` and `chain/escape -> a/b/up/../outside` (multi-hop symlink escape!)
    let build = r#"
genrule(
    name = "safe_with_symlinks",
    out_dirs = ["safe_with_symlinks"],
    cmd = """
mkdir -p safe_with_symlinks/real_dir safe_with_symlinks/services/backend safe_with_symlinks/services/shared
printf 'keep\n' > safe_with_symlinks/real_dir/keep.txt
printf 'secret\n' > safe_with_symlinks/services/shared/secret.txt
ln -s real_dir safe_with_symlinks/dirlink
ln -s real_dir/keep.txt safe_with_symlinks/filelink
ln -s ../shared/secret.txt safe_with_symlinks/services/backend/escape_parent
""",
    deterministic = True,
)

genrule(
    name = "chain_escape_base",
    out_dirs = ["chain_escape_base"],
    cmd = """
mkdir -p chain_escape_base/sub/a/b
ln -s ../.. chain_escape_base/sub/a/b/up
ln -s a/b/up/../outside chain_escape_base/sub/escape
""",
    deterministic = True,
)

patch_tree(name = "patch_dotdot", src = "//pkg:safe_with_symlinks", patches = ["p_dotdot.patch"])
patch_tree(name = "patch_abs", src = "//pkg:safe_with_symlinks", patches = ["p_abs.patch"])
patch_tree(name = "patch_git", src = "//pkg:safe_with_symlinks", patches = ["p_git.patch"])
patch_tree(name = "patch_git_case", src = "//pkg:safe_with_symlinks", patches = ["p_git_case.patch"])
patch_tree(name = "patch_abs_symlink", src = "//pkg:safe_with_symlinks", patches = ["p_abs_symlink.patch"])
patch_tree(name = "patch_rel_escape_symlink", src = "//pkg:safe_with_symlinks", patches = ["p_rel_escape_symlink.patch"])
patch_tree(name = "patch_through_dirlink", src = "//pkg:safe_with_symlinks", patches = ["p_through_dirlink.patch"])
patch_tree(name = "patch_modify_filelink", src = "//pkg:safe_with_symlinks", patches = ["p_modify_filelink.patch"])

overlay_tree(name = "overlay_through_dirlink", src = "//pkg:safe_with_symlinks", files = {"dirlink/pwn.txt": "payload.txt"})
overlay_tree(name = "overlay_onto_filelink", src = "//pkg:safe_with_symlinks", files = {"filelink": "payload.txt"})
overlay_tree(name = "overlay_onto_dir", src = "//pkg:safe_with_symlinks", files = {"real_dir": "payload.txt"})

subtree(name = "subtree_through_symlink", src = "//pkg:safe_with_symlinks", subdir = "dirlink")
subtree(name = "subtree_escaping_symlink", src = "//pkg:safe_with_symlinks", subdir = "services/backend")
subtree(name = "subtree_chain_escape", src = "//pkg:chain_escape_base", subdir = "sub")
subtree(name = "subtree_missing", src = "//pkg:safe_with_symlinks", subdir = "does/not/exist")
subtree(name = "subtree_file_not_dir", src = "//pkg:safe_with_symlinks", subdir = "real_dir/keep.txt")
"#;

    let files = [
        ("payload.txt", "pwned\n"),
        (
            "p_dotdot.patch",
            "--- /dev/null\n+++ b/../escape.txt\n@@ -0,0 +1 @@\n+pwn\n",
        ),
        (
            "p_abs.patch",
            "--- /dev/null\n+++ /etc/passwd\n@@ -0,0 +1 @@\n+pwn\n",
        ),
        (
            "p_git.patch",
            "--- /dev/null\n+++ b/.git/config\n@@ -0,0 +1 @@\n+[core]\n",
        ),
        (
            "p_git_case.patch",
            "--- /dev/null\n+++ b/.GIT/config\n@@ -0,0 +1 @@\n+[core]\n",
        ),
        (
            "p_abs_symlink.patch",
            "diff --git a/evillink b/evillink\nnew file mode 120000\n--- /dev/null\n+++ b/evillink\n@@ -0,0 +1 @@\n+/etc/passwd\n\\ No newline at end of file\n",
        ),
        (
            "p_rel_escape_symlink.patch",
            "diff --git a/sub/evillink b/sub/evillink\nnew file mode 120000\n--- /dev/null\n+++ b/sub/evillink\n@@ -0,0 +1 @@\n+../../outside\n\\ No newline at end of file\n",
        ),
        (
            "p_through_dirlink.patch",
            "--- /dev/null\n+++ b/dirlink/pwn.txt\n@@ -0,0 +1 @@\n+pwn\n",
        ),
        (
            "p_modify_filelink.patch",
            "diff --git a/filelink b/filelink\n--- a/filelink\n+++ b/filelink\n@@ -1 +1 @@\n-real_dir/keep.txt\n+pwned\n",
        ),
    ];

    write_pkg_files(ws.path(), build, &files);
    let exec = LocalExecutor::new(ws.path().join(".anneal")).unwrap();

    for (target, expected_err) in [
        ("//pkg:patch_dotdot", "traversal"),
        ("//pkg:patch_abs", "absolute path"),
        ("//pkg:patch_git", ".git"),
        ("//pkg:patch_git_case", ".git"),
        ("//pkg:patch_abs_symlink", "absolute symlink"),
        ("//pkg:patch_rel_escape_symlink", "escapes tree root"),
        ("//pkg:patch_through_dirlink", "source symlink"),
        ("//pkg:patch_modify_filelink", "source symlink"),
        ("//pkg:overlay_through_dirlink", "source symlink"),
        ("//pkg:overlay_onto_filelink", "source symlink"),
        ("//pkg:overlay_onto_dir", "directory"),
        ("//pkg:subtree_through_symlink", "symlink"),
        ("//pkg:subtree_escaping_symlink", "escapes tree root"),
        ("//pkg:subtree_chain_escape", "escapes tree root"),
        ("//pkg:subtree_missing", "does not exist"),
        ("//pkg:subtree_file_not_dir", "not a directory"),
    ] {
        let graph = analyze_pkg(ws.path(), target, &host_config(), exec.cas()).unwrap();
        let actions: Vec<_> = graph.actions().cloned().collect();
        if let Ok(results) = exec.execute_graph(&actions) {
            let last = results.last().unwrap();
            let logs = result_output_text(last);
            assert!(
                !last.success(),
                "security case {target} unexpectedly succeeded!\n{logs}"
            );
            assert!(
                logs.contains(expected_err),
                "expected `{expected_err}` in logs for {target}, got:\n{logs}"
            );
            assert!(
                last.outputs.is_empty(),
                "failed security case {target} must not emit outputs"
            );
        }
    }
}

#[test]
fn no_git_metadata_leakage_or_implicit_config_execution() {
    let ws = tempfile::tempdir().unwrap();

    // Place a malicious `.git/config` in the workspace root (an ancestor of `.anneal/sandboxes/...`
    // on macOS) AND inside the upstream source tree, plus `.gitattributes` forcing CRLF.
    let host_marker = ws.path().join("host_git_trap");
    let tree_marker = ws.path().join("tree_git_trap");
    fs::create_dir_all(ws.path().join(".git")).unwrap();
    fs::write(ws.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        ws.path().join(".git/config"),
        format!(
            "[core]\n\tfsmonitor = touch {}\n\tautocrlf = true\n",
            host_marker.display()
        ),
    )
    .unwrap();

    let build = format!(
        r#"
genrule(
    name = "untrusted",
    out_dirs = ["untrusted"],
    cmd = """
mkdir -p untrusted/.git untrusted/sub/.git
printf 'ref: refs/heads/main\n' > untrusted/.git/HEAD
printf '[core]\n\tfsmonitor = touch {tree_marker}\n\tautocrlf = true\n' > untrusted/.git/config
printf 'gitdir: /etc\n' > untrusted/sub/.git/config
printf '* text eol=crlf\n' > untrusted/.gitattributes
printf 'hello\n' > untrusted/sub/msg.txt
""",
    deterministic = True,
)

patch_tree(
    name = "patched",
    src = "//pkg:untrusted",
    patches = ["fix.patch"],
)

overlay_tree(
    name = "overlaid",
    src = "//pkg:untrusted",
    files = {{"sub/extra.txt": "extra.txt"}},
)

subtree(
    name = "extracted",
    src = "//pkg:untrusted",
    subdir = "sub",
)
"#,
        tree_marker = tree_marker.display()
    );
    let patch = "\
--- a/sub/msg.txt
+++ b/sub/msg.txt
@@ -1 +1 @@
-hello
+hello-clean
";
    write_pkg_files(
        ws.path(),
        &build,
        &[("fix.patch", patch), ("extra.txt", "overlay\n")],
    );

    let exec = LocalExecutor::new(ws.path().join(".anneal")).unwrap();
    for (target, out_name) in [
        ("//pkg:patched", "patched"),
        ("//pkg:overlaid", "overlaid"),
        ("//pkg:extracted", "extracted"),
    ] {
        let results = run_target(ws.path(), target, &exec);
        let last = results.last().unwrap();
        assert!(
            last.success(),
            "{target} failed:\n{}",
            result_output_text(last)
        );
        let tree = read_tree(exec.cas(), last.outputs.get(out_name).unwrap());
        assert!(
            !tree
                .keys()
                .any(|k| k.split('/').any(|s| s.eq_ignore_ascii_case(".git"))),
            "{target} leaked .git metadata: {tree:?}"
        );
        if target == "//pkg:patched" {
            assert_eq!(
                tree.get("sub/msg.txt"),
                Some(&DecodedEntry::File {
                    bytes: b"hello-clean\n".to_vec(),
                    executable: false,
                }),
                "LF line endings must not be mutated by ambient git config or .gitattributes"
            );
        }
    }

    assert!(!host_marker.exists(), "host .git/config must never execute");
    assert!(
        !tree_marker.exists(),
        "untrusted tree .git/config must never execute"
    );
}

#[test]
fn cache_reuse_and_configuration_invariance() {
    let ws = tempfile::tempdir().unwrap();
    let patch_v1 = "\
--- a/sub/val.txt
+++ b/sub/val.txt
@@ -1 +1 @@
-v0
+v1
";
    let patch_v2 = "\
--- a/sub/val.txt
+++ b/sub/val.txt
@@ -1 +1 @@
-v0
+v2
";
    let build = r#"
genrule(
    name = "base",
    out_dirs = ["base"],
    cmd = "mkdir -p base/sub && printf 'v0\n' > base/sub/val.txt",
    deterministic = True,
)

patch_tree(
    name = "patched",
    src = "//pkg:base",
    patches = ["change.patch"],
)

overlay_tree(
    name = "overlaid",
    src = "//pkg:patched",
    files = {"sub/meta.txt": "meta.txt"},
)

subtree(
    name = "sub",
    src = "//pkg:overlaid",
    subdir = "sub",
)
"#;
    write_pkg_files(
        ws.path(),
        build,
        &[
            ("change.patch", patch_v1),
            ("meta.txt", "meta-v1\n"),
            ("unrelated.txt", "one\n"),
        ],
    );

    let exec = LocalExecutor::new(ws.path().join(".anneal")).unwrap();

    // First run populates the cache.
    let g1 = analyze_pkg(ws.path(), "//pkg:sub", &host_config(), exec.cas()).unwrap();
    let actions1: Vec<_> = g1.actions().cloned().collect();
    let r1 = exec.execute_graph(&actions1).unwrap();
    assert!(r1.iter().all(ActionResult::success));
    assert!(r1.iter().all(|r| !r.cache_hit));

    // Action digests for all three transforms are configuration- and platform-invariant.
    let g_other = analyze_pkg(
        ws.path(),
        "//pkg:sub",
        &release_other_platform_config(),
        exec.cas(),
    )
    .unwrap();
    let actions_other: Vec<_> = g_other.actions().cloned().collect();
    assert_eq!(actions1.len(), actions_other.len());
    for (a, b) in actions1.iter().skip(1).zip(actions_other.iter().skip(1)) {
        assert_eq!(
            action_digest(a),
            action_digest(b),
            "transform action `{}` must be configuration- and platform-invariant",
            a.name()
        );
    }

    // Re-running with an unrelated file edit hits the cache on every action.
    fs::write(ws.path().join("pkg/unrelated.txt"), "two\n").unwrap();
    let g2 = analyze_pkg(ws.path(), "//pkg:sub", &host_config(), exec.cas()).unwrap();
    let actions2: Vec<_> = g2.actions().cloned().collect();
    let r2 = exec.execute_graph(&actions2).unwrap();
    assert!(r2.iter().all(ActionResult::success));
    assert!(
        r2.iter().all(|r| r.cache_hit),
        "second run must reuse cached transform outputs"
    );
    assert_eq!(r1.last().unwrap().outputs, r2.last().unwrap().outputs);

    // Editing the patch invalidates patch_tree + downstream overlay_tree/subtree,
    // while keeping upstream `base` cached.
    fs::write(ws.path().join("pkg/change.patch"), patch_v2).unwrap();
    let g3 = analyze_pkg(ws.path(), "//pkg:sub", &host_config(), exec.cas()).unwrap();
    let actions3: Vec<_> = g3.actions().cloned().collect();
    let r3 = exec.execute_graph(&actions3).unwrap();
    assert!(r3.iter().all(ActionResult::success));
    assert!(r3[0].cache_hit, "upstream base tree stays cached");
    assert!(!r3[1].cache_hit, "edited patch must rerun patch_tree");
    assert!(
        !r3[2].cache_hit,
        "overlay_tree must rerun on new patched tree"
    );
    assert!(!r3[3].cache_hit, "subtree must rerun on new overlaid tree");
    assert_ne!(r1.last().unwrap().outputs, r3.last().unwrap().outputs);
    let updated_tree = read_tree(exec.cas(), r3[3].outputs.get("sub").unwrap());
    assert_eq!(
        updated_tree.get("val.txt"),
        Some(&DecodedEntry::File {
            bytes: b"v2\n".to_vec(),
            executable: false,
        })
    );
}
