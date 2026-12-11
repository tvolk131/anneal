//! End-to-end tests for Step 1 primitives & CLI polish:
//! - `command_test` (build pruning, test execution, failure output, `.bzl` macro, caching)
//! - `http_file` (SHA-256 + SHA-512 FOD, downstream `genrule`, compact vs `-v` cached fetch output)
//! - `http_archive` (`.tar.gz` FOD + `strip_prefix` + canonical `Tree` provider)
//! - `anneal test` structured libtest failure output

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anneal_core::Digest;

fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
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
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        // Drain headers.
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
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn command_test_prunes_on_build_runs_on_test_via_bzl_and_prints_failure_details() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("good.txt"), "hello world\n").unwrap();
    fs::write(
        tmp.path().join("macros.bzl"),
        r#"
def grep_test(name, src, pattern, deterministic = False):
    command_test(
        name = name,
        srcs = [src],
        cmd = "grep -q '" + pattern + "' $(SRCS) || { echo 'MISSING PATTERN: " + pattern + "'; exit 1; }",
        deterministic = deterministic,
    )
"#,
    )
    .unwrap();
    fs::write(
        pkg.join("BUILD"),
        r#"
load("//:macros.bzl", "grep_test")

grep_test(
    name = "pass_check",
    src = "good.txt",
    pattern = "hello",
    deterministic = True,
)

grep_test(
    name = "fail_check",
    src = "good.txt",
    pattern = "nonexistent",
)
"#,
    )
    .unwrap();

    // `anneal build` must prune `command_test` (0/1 demanded, 1 pruned).
    let build_out = anneal(tmp.path(), &["build", "//pkg:pass_check"]);
    let build_stdout = String::from_utf8_lossy(&build_out.stdout);
    assert!(
        build_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(
        build_stdout.contains("0/1 action(s) demanded") && build_stdout.contains("1 pruned"),
        "expected command_test to be pruned on build; stdout:\n{build_stdout}"
    );

    // `anneal test` runs it and passes; second run hits cache because deterministic = True.
    let test1 = anneal(tmp.path(), &["test", "//pkg:pass_check"]);
    let test1_stdout = String::from_utf8_lossy(&test1.stdout);
    assert!(
        test1.status.success(),
        "stdout:\n{test1_stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&test1.stderr)
    );
    assert!(
        test1_stdout.contains("1 passed, 0 failed"),
        "stdout:\n{test1_stdout}"
    );

    let test2 = anneal(tmp.path(), &["test", "//pkg:pass_check"]);
    let test2_stdout = String::from_utf8_lossy(&test2.stdout);
    assert!(test2.status.success());
    assert!(
        test2_stdout.contains("CACHED"),
        "deterministic command_test must cache; stdout:\n{test2_stdout}"
    );

    // Failing `command_test` exits 1 and prints its captured failure output inline.
    let fail = anneal(tmp.path(), &["test", "//pkg:fail_check"]);
    let fail_stdout = String::from_utf8_lossy(&fail.stdout);
    assert!(!fail.status.success());
    assert!(
        fail_stdout.contains("FAIL  command_test //pkg:fail_check"),
        "stdout:\n{fail_stdout}"
    );
    assert!(
        fail_stdout.contains("MISSING PATTERN: nonexistent"),
        "expected inline failure output; stdout:\n{fail_stdout}"
    );
    assert!(
        fail_stdout.contains("0 passed, 1 failed"),
        "stdout:\n{fail_stdout}"
    );
}

#[test]
fn test_command_prints_structured_libtest_failure_case_and_message() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("BUILD"),
        r#"
command_test(
    name = "libtest_fail",
    cmd = "printf 'running 2 tests\ntest math::ok ... ok\ntest math::broken ... FAILED\n\nfailures:\n\n---- math::broken stdout ----\nassertion left == right failed: 2 != 5\n\nfailures:\n    math::broken\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n'; exit 101",
)
"#,
    )
    .unwrap();

    let out = anneal(tmp.path(), &["test", "//pkg:libtest_fail"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success());
    assert!(
        stdout.contains("x math::broken"),
        "expected structured failing case name; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("assertion left == right failed: 2 != 5"),
        "expected failure message snippet; stdout:\n{stdout}"
    );
}

#[test]
fn http_file_and_http_archive_fetch_extract_and_compact_cached_fetches() {
    let raw_payload = b"pinned-spec-v1\n".to_vec();
    let raw_sha256 = Digest::of(&raw_payload).to_hex();

    // Build a real .tar.gz archive with a top-level `bundle-1.0/` prefix.
    let tar_tmp = tempfile::tempdir().unwrap();
    let bundle_dir = tar_tmp.path().join("bundle-1.0/sub");
    fs::create_dir_all(&bundle_dir).unwrap();
    fs::write(tar_tmp.path().join("bundle-1.0/greeting.txt"), "hi-archive").unwrap();
    fs::write(bundle_dir.join("num.txt"), "42").unwrap();
    let tar_path = tar_tmp.path().join("bundle.tar.gz");
    let status = Command::new("tar")
        .args([
            "czf",
            tar_path.to_str().unwrap(),
            "-C",
            tar_tmp.path().to_str().unwrap(),
            "bundle-1.0",
        ])
        .status()
        .expect("run tar");
    assert!(status.success());
    let tar_bytes = fs::read(&tar_path).unwrap();
    let tar_sha256 = Digest::of(&tar_bytes).to_hex();

    let mut files = HashMap::new();
    files.insert("/spec.txt".to_owned(), raw_payload);
    files.insert("/bundle.tar.gz".to_owned(), tar_bytes);
    let server = FileServer::start(files);

    let ws = tempfile::tempdir().unwrap();
    let pkg = ws.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("BUILD"),
        format!(
            r#"
http_file(
    name = "spec",
    url = "{}/spec.txt",
    sha256 = "{raw_sha256}",
)

http_archive(
    name = "bundle",
    url = "{}/bundle.tar.gz",
    sha256 = "{tar_sha256}",
    out_dir = "assets",
    strip_prefix = "bundle-1.0",
)

genrule(
    name = "combined",
    deps = ["//pkg:spec", "//pkg:bundle"],
    outs = ["combined.txt"],
    cmd = "cat spec.txt assets/greeting.txt assets/sub/num.txt > $(OUTS)",
    deterministic = True,
)

command_test(
    name = "verify",
    deps = ["//pkg:combined"],
    cmd = "grep -q 'pinned-spec-v1' combined.txt && grep -q 'hi-archive42' combined.txt",
    deterministic = True,
)
"#,
            server.base_url, server.base_url
        ),
    )
    .unwrap();

    // First run downloads both FODs, extracts the archive, combines them, and verifies.
    let first = anneal(ws.path(), &["test", "//pkg:verify"]);
    let stdout1 = String::from_utf8_lossy(&first.stdout);
    let stderr1 = String::from_utf8_lossy(&first.stderr);
    assert!(
        first.status.success(),
        "stdout:\n{stdout1}\nstderr:\n{stderr1}"
    );
    assert!(stdout1.contains("1 passed, 0 failed"), "stdout:\n{stdout1}");

    // Second run: default mode collapses the 2 cached FOD fetches into one compact line.
    let second = anneal(ws.path(), &["test", "//pkg:verify"]);
    let stdout2 = String::from_utf8_lossy(&second.stdout);
    assert!(second.status.success());
    assert!(
        stdout2.contains("CACHED  2 fixed-output fetch action(s)"),
        "expected compact cached fetch summary; stdout:\n{stdout2}"
    );
    assert!(
        !stdout2.contains("CACHED  http_file //pkg:spec"),
        "default mode should collapse individual cached fetch lines; stdout:\n{stdout2}"
    );

    // With `-v`: individual cached fetch lines ARE printed.
    let verbose = anneal(ws.path(), &["-v", "test", "//pkg:verify"]);
    let stdout_v = String::from_utf8_lossy(&verbose.stdout);
    assert!(verbose.status.success());
    assert!(
        stdout_v.contains("CACHED  http_file //pkg:spec"),
        "expected verbose cached fetch line; stdout:\n{stdout_v}"
    );
}
