//! Outcome fidelity of pinned archives exported into a checkout.
//!
//! A digest-pinned `github_repository` / `http_archive` tree must reach the
//! developer's checkout (`anneal materialize`) and a consumer's sandbox with
//! the same regular-file bytes, executable bits and contained relative
//! symlinks as the archive. Unsafe links (absolute, escaping the tree,
//! escaping through another link) are never recreated, and nothing is ever
//! written through a symlink. All fetches use a loopback server.

mod common;
use common::text;

use common::anneal;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anneal_core::Digest;

const REV: &str = "0123456789abcdef0123456789abcdef01234567";

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Anneal Test")
        .env("GIT_AUTHOR_EMAIL", "test@anneal.local")
        .env("GIT_COMMITTER_NAME", "Anneal Test")
        .env("GIT_COMMITTER_EMAIL", "test@anneal.local")
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
}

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
                        let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                        }
                        let response = match files.get(&path) {
                            Some(body) => {
                                let mut r = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                )
                                .into_bytes();
                                r.extend_from_slice(body);
                                r
                            }
                            None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec(),
                        };
                        let _ = stream.write_all(&response);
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
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn tar_gz(dir: &Path, top: &str) -> (Vec<u8>, String) {
    let out = dir.join("archive.tar.gz");
    let status = Command::new("tar")
        .args([
            "czf",
            out.to_str().unwrap(),
            "-C",
            dir.to_str().unwrap(),
            top,
        ])
        .status()
        .expect("run tar");
    assert!(status.success());
    let bytes = fs::read(&out).unwrap();
    let sha = Digest::of(&bytes).to_hex();
    (bytes, sha)
}

fn exec_file(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A GitHub-shaped archive with the link and mode shapes seen in the corpus
/// (commander.js fixtures, serde license links, ripgrep `ci/` scripts) plus
/// three unsafe links.
fn upstream_archive(dir: &Path) -> (Vec<u8>, String) {
    let top = format!("widget-{REV}");
    let r = dir.join(&top);
    fs::create_dir_all(r.join("docs")).unwrap();
    fs::create_dir_all(r.join("serde")).unwrap();
    fs::create_dir_all(r.join("tests/fixtures/other-dir")).unwrap();
    fs::create_dir_all(r.join("tests/fixtures/another-dir")).unwrap();
    fs::create_dir_all(r.join("d/e")).unwrap();
    fs::write(r.join("README.md"), "widget\n").unwrap();
    fs::write(r.join("LICENSE-MIT"), "MIT\n").unwrap();
    fs::write(r.join("docs/guide.md"), "guide\n").unwrap();
    exec_file(&r.join("ci/sha256-releases"), "#!/bin/sh\necho sha\n");
    exec_file(&r.join("tests/fixtures/pm"), "#!/bin/sh\necho pm\n");
    symlink("./pm", r.join("tests/fixtures/pmlink")).unwrap();
    symlink("../pm", r.join("tests/fixtures/other-dir/pm")).unwrap();
    symlink("../other-dir/pm", r.join("tests/fixtures/another-dir/pm")).unwrap();
    symlink("../LICENSE-MIT", r.join("serde/LICENSE-MIT")).unwrap();
    symlink("docs", r.join("manual")).unwrap();
    symlink("../..", r.join("d/e/up")).unwrap();
    // Unsafe: absolute, lexical escape, and an escape through `d/e/up`.
    symlink("/etc/hosts", r.join("hosts")).unwrap();
    symlink("../../outside", r.join("escape")).unwrap();
    symlink("d/e/up/..", r.join("trick")).unwrap();
    tar_gz(dir, &top)
}

fn workspace(base: &str, sha: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("BUILD"),
        format!(
            r#"
github_repository(
    name = "widget",
    repo = "acme/widget",
    rev = "{REV}",
    sha256 = "{sha}",
    archive_url = "{base}/acme/widget/archive/{REV}.tar.gz",
    strip_prefix = "widget-{REV}",
)

# Never run by materialize: only the routed producer is built.
command_test(
    name = "checkout",
    deps = {{"//:widget": "vendor/widget"}},
    cmd = "exit 1",
)

# Runs in the sandbox: the staged tree keeps links and modes too.
command_test(
    name = "sandbox_view",
    deps = {{"//:widget": "vendor/widget"}},
    cmd = "set -eu; w=vendor/widget; "
        + "test -L $w/tests/fixtures/pmlink; "
        + "test \"$(readlink $w/tests/fixtures/another-dir/pm)\" = ../other-dir/pm; "
        + "test \"$(sh $w/tests/fixtures/another-dir/pm)\" = pm; "
        + "test -x $w/ci/sha256-releases; test -x $w/tests/fixtures/pm; "
        + "test -f $w/manual/guide.md; test \"$(cat $w/serde/LICENSE-MIT)\" = MIT",
)
"#
        ),
    )
    .unwrap();
    fs::write(ws.path().join(".gitignore"), "/vendor/\n/local/\n").unwrap();
    git(ws.path(), &["init", "-q"]);
    git(ws.path(), &["add", "BUILD", ".gitignore"]);
    git(ws.path(), &["commit", "-q", "-m", "init"]);
    ws
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn outcome_fidelity_github_repository_checkout_keeps_links_and_modes() {
    let src = tempfile::tempdir().unwrap();
    let (bytes, sha) = upstream_archive(src.path());
    let server = FileServer::start(HashMap::from([(
        format!("/acme/widget/archive/{REV}.tar.gz"),
        bytes,
    )]));
    let ws = workspace(&server.base_url, &sha);
    let root = ws.path();
    let w = root.join("vendor/widget");

    let out = anneal(root, &["materialize", "//:checkout"]);
    assert!(out.status.success(), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for unsafe_link in ["hosts", "escape", "trick"] {
        assert!(
            stderr.contains(&format!("skipped    vendor/widget/{unsafe_link} ->")),
            "{unsafe_link} must be reported: {}",
            text(&out)
        );
        assert!(
            fs::symlink_metadata(w.join(unsafe_link)).is_err(),
            "{unsafe_link} must never be recreated"
        );
    }

    // Regular files: bytes and modes.
    assert_eq!(fs::read_to_string(w.join("README.md")).unwrap(), "widget\n");
    assert_eq!(mode(&w.join("README.md")), 0o444);
    assert_eq!(mode(&w.join("ci/sha256-releases")), 0o555);
    assert_eq!(mode(&w.join("tests/fixtures/pm")), 0o555);

    // Contained relative links: exact text, and they resolve inside the copy.
    for (link, target) in [
        ("tests/fixtures/pmlink", "./pm"),
        ("tests/fixtures/other-dir/pm", "../pm"),
        ("tests/fixtures/another-dir/pm", "../other-dir/pm"),
        ("serde/LICENSE-MIT", "../LICENSE-MIT"),
        ("manual", "docs"),
        ("d/e/up", "../.."),
    ] {
        assert_eq!(
            fs::read_link(w.join(link)).unwrap(),
            Path::new(target),
            "{link}"
        );
    }
    assert_eq!(
        fs::read_to_string(w.join("tests/fixtures/another-dir/pm")).unwrap(),
        "#!/bin/sh\necho pm\n"
    );
    assert_eq!(
        fs::read_to_string(w.join("manual/guide.md")).unwrap(),
        "guide\n"
    );
    assert_eq!(
        fs::canonicalize(w.join("serde/LICENSE-MIT")).unwrap(),
        fs::canonicalize(w.join("LICENSE-MIT")).unwrap()
    );

    // Check, list and re-apply agree with the copy.
    let out = anneal(root, &["materialize", "//:checkout", "--check"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("STALE"));
    let out = anneal(root, &["materialize", "//:checkout"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("wrote"),
        "{}",
        text(&out)
    );
    let out = anneal(root, &["materialize", "--list"]);
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(
        listed.contains("intact  vendor/widget/tests/fixtures/pmlink"),
        "{listed}"
    );
    assert!(
        !listed.contains("EDITED") && !listed.contains("MISSING"),
        "{listed}"
    );

    // A retargeted link is stale, refused on apply, and kept by clean.
    let link = w.join("tests/fixtures/pmlink");
    fs::remove_file(&link).unwrap();
    symlink("../../../../../outside-target", &link).unwrap();
    let out = anneal(root, &["materialize", "//:checkout", "--check"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("STALE  vendor/widget/tests/fixtures/pmlink")
    );
    let out = anneal(root, &["materialize", "//:checkout"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../../../../../outside-target")
    );
    let out = anneal(root, &["materialize", "--clean"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(fs::symlink_metadata(&link).is_ok());
    assert!(!w.join("README.md").exists());
    assert!(fs::symlink_metadata(w.join("manual")).is_err());
    fs::remove_file(&link).unwrap();
    let out = anneal(root, &["materialize", "--clean"]);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn outcome_fidelity_sandbox_view_keeps_links_and_modes() {
    let src = tempfile::tempdir().unwrap();
    let (bytes, sha) = upstream_archive(src.path());
    let server = FileServer::start(HashMap::from([(
        format!("/acme/widget/archive/{REV}.tar.gz"),
        bytes,
    )]));
    let ws = workspace(&server.base_url, &sha);
    let out = anneal(ws.path(), &["test", "//:sandbox_view"]);
    assert!(out.status.success(), "{}", text(&out));
    // The checkout itself is untouched by a sandboxed test.
    assert!(!ws.path().join("vendor").exists());
}

#[test]
fn outcome_fidelity_materialize_refuses_symlinked_parent() {
    let src = tempfile::tempdir().unwrap();
    let (bytes, sha) = upstream_archive(src.path());
    let server = FileServer::start(HashMap::from([(
        format!("/acme/widget/archive/{REV}.tar.gz"),
        bytes,
    )]));
    let ws = workspace(&server.base_url, &sha);
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), ws.path().join("vendor")).unwrap();
    for args in [
        &["materialize", "//:checkout"][..],
        &["materialize", "//:checkout", "--force"][..],
    ] {
        let out = anneal(ws.path(), args);
        assert!(!out.status.success(), "{}", text(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("refused symlink"),
            "{}",
            text(&out)
        );
    }
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn outcome_fidelity_http_archive_rejects_symlinked_strip_prefix() {
    let src = tempfile::tempdir().unwrap();
    let real = src.path().join("real");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("data.txt"), "data").unwrap();
    symlink("real", src.path().join("pkg-1.0")).unwrap();
    let out_path = src.path().join("archive.tar.gz");
    let status = Command::new("tar")
        .args([
            "czf",
            out_path.to_str().unwrap(),
            "-C",
            src.path().to_str().unwrap(),
            "pkg-1.0",
            "real",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let bytes = fs::read(&out_path).unwrap();
    let sha = Digest::of(&bytes).to_hex();
    let server = FileServer::start(HashMap::from([("/pkg.tar.gz".to_owned(), bytes)]));
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("BUILD"),
        format!(
            r#"
http_archive(
    name = "pkg",
    url = "{}/pkg.tar.gz",
    sha256 = "{sha}",
    strip_prefix = "pkg-1.0",
)
command_test(
    name = "checkout",
    deps = {{"//:pkg": "vendor/pkg"}},
    cmd = "exit 1",
)
"#,
            server.base_url
        ),
    )
    .unwrap();
    git(ws.path(), &["init", "-q"]);
    let out = anneal(ws.path(), &["materialize", "//:checkout"]);
    assert!(
        !out.status.success(),
        "a symlinked strip_prefix must fail: {}",
        text(&out)
    );
    assert!(!ws.path().join("vendor/pkg/data.txt").exists());
}
