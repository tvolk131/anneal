//! End-to-end tests for Step 1 primitives & CLI polish:
//! - `command_test` (build pruning, test execution, failure output, `.bzl` macro, caching)
//! - `http_file` (SHA-256 + SHA-512 FOD, downstream `genrule`, compact vs `-v` cached fetch output)
//! - `http_archive` (`.tar.gz` FOD + `strip_prefix` + canonical `Tree` provider)
//! - `anneal test` structured libtest failure output

mod common;

use common::anneal;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anneal_core::Digest;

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

/// Build a tiny valid uncompressed ZIP archive with Unix file modes in memory.
fn make_test_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    let mut buf = Vec::new();
    let mut central = Vec::new();
    for &(name, payload, unix_mode) in entries {
        let local_offset = buf.len() as u32;
        let sum = crc32(payload);
        buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // Store
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&sum.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(payload);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&sum.to_le_bytes());
        central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&(unix_mode << 16).to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = buf.len() as u32;
    let cd_size = central.len() as u32;
    buf.extend_from_slice(&central);
    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&cd_size.to_le_bytes());
    buf.extend_from_slice(&cd_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf
}

#[test]
fn sibling_http_archives_can_feed_one_consumer() {
    let compiler = make_test_zip(&[("version", b"compiler", 0o10_0644)]);
    let runtime = make_test_zip(&[("version", b"runtime", 0o10_0644)]);
    let compiler_pin = Digest::of(&compiler).to_hex();
    let runtime_pin = Digest::of(&runtime).to_hex();
    let server = FileServer::start(HashMap::from([
        ("/compiler.zip".into(), compiler),
        ("/runtime.zip".into(), runtime),
    ]));
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("BUILD"),
        format!(
            r#"
http_archive(name="compiler", url="{base}/compiler.zip", sha256="{compiler_pin}")
http_archive(name="runtime", url="{base}/runtime.zip", sha256="{runtime_pin}")
command_test(
    name="contract",
    deps=["//:compiler", "//:runtime"],
    cmd="grep -qx compiler compiler/version && grep -qx runtime runtime/version",
)
"#,
            base = server.base_url
        ),
    )
    .unwrap();
    for _ in 0..2 {
        let out = anneal(ws.path(), &["test", "//:contract"]);
        assert!(
            out.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn http_file_executable_and_http_archive_zip_work_end_to_end() {
    // Execute the files directly to exercise the mode bits. A sealed Linux
    // action with a Nix runtime has the declared sh but no host /bin/sh.
    let shell = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST")
        .map(|path| {
            let manifest: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            manifest["toolchains"]["posix-runtime"]["tools"]["sh"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .unwrap_or_else(|| "/bin/sh".to_owned());
    let tool_bytes = format!("#!{shell}\necho tool-ran-ok\n").into_bytes();
    let tool_sha256 = Digest::of(&tool_bytes).to_hex();

    let zip_bytes = make_test_zip(&[
        ("pkg-2.0/", b"", 0o04_0755),
        ("pkg-2.0/msg.txt", b"from-zip-v2\n", 0o10_0644),
        (
            "pkg-2.0/bin/greet.sh",
            format!("#!{shell}\necho zip-exec-ok\n").as_bytes(),
            0o10_0755,
        ),
    ]);
    let zip_sha256 = Digest::of(&zip_bytes).to_hex();

    let mut files = HashMap::new();
    files.insert("/run-tool".to_owned(), tool_bytes);
    files.insert("/bundle.zip".to_owned(), zip_bytes);
    let server = FileServer::start(files);

    let ws = tempfile::tempdir().unwrap();
    let pkg = ws.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("BUILD"),
        format!(
            r#"
http_file(
    name = "tool",
    url = "{}/run-tool",
    sha256 = "{tool_sha256}",
    out = "mytool",
    executable = True,
)

http_archive(
    name = "zip_bundle",
    url = "{}/bundle.zip",
    sha256 = "{zip_sha256}",
    out_dir = "zipped",
    strip_prefix = "pkg-2.0",
)

command_test(
    name = "check_exec_and_zip",
    deps = ["//pkg:tool", "//pkg:zip_bundle"],
    cmd = "test \"$(./mytool)\" = 'tool-ran-ok' && test \"$(./zipped/bin/greet.sh)\" = 'zip-exec-ok' && grep -q 'from-zip-v2' zipped/msg.txt",
    deterministic = True,
)
"#,
            server.base_url, server.base_url
        ),
    )
    .unwrap();

    let res = anneal(ws.path(), &["test", "//pkg:check_exec_and_zip"]);
    let stdout = String::from_utf8_lossy(&res.stdout);
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(res.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("1 passed, 0 failed"), "stdout:\n{stdout}");
}

#[test]
fn env_attribute_works_and_invalidates_cache_on_genrule_command_test_and_cargo() {
    let ws = tempfile::tempdir().unwrap();
    let pkg = ws.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();

    let write_build = |val: &str| {
        fs::write(
            pkg.join("BUILD"),
            format!(
                r#"
genrule(
    name = "emit",
    outs = ["val.txt"],
    env = {{"GREETING": "{val}"}},
    cmd = "printf '%s' \"$GREETING\" > $(OUTS)",
    deterministic = True,
)

command_test(
    name = "check",
    deps = ["//pkg:emit"],
    env = {{"EXPECTED": "{val}"}},
    cmd = "test \"$(cat val.txt)\" = \"$EXPECTED\"",
    deterministic = True,
)
"#
            ),
        )
        .unwrap();
    };

    write_build("hello-v1");
    let r1 = anneal(ws.path(), &["test", "//pkg:check"]);
    assert!(
        r1.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );

    // Changing `env` must invalidate both `genrule` and `command_test`.
    write_build("hello-v2");
    let r2 = anneal(ws.path(), &["test", "//pkg:check"]);
    let stdout2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        r2.status.success(),
        "stdout:\n{stdout2}\nstderr:\n{}",
        String::from_utf8_lossy(&r2.stderr)
    );
    assert!(
        !stdout2.contains("CACHED  genrule //pkg:emit"),
        "changing env must bust genrule cache; stdout:\n{stdout2}"
    );
    assert!(
        !stdout2.contains("CACHED  command_test //pkg:check"),
        "changing env must bust command_test cache; stdout:\n{stdout2}"
    );

    // `cargo_workspace` propagates `env = {...}` to `rustc` (`env!(...)`).
    let ok_rust = ws.path().join("ok_rust");
    fs::create_dir_all(ok_rust.join("src")).unwrap();
    fs::write(
        ok_rust.join("Cargo.toml"),
        "[package]\nname = \"env_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        ok_rust.join("src/main.rs"),
        "fn main() { println!(\"{}\", env!(\"APP_ENV_TAG\")); }\n",
    )
    .unwrap();
    fs::write(
        ok_rust.join("BUILD"),
        r#"
cargo_workspace(name = "ws", env = {"APP_ENV_TAG": "build-42"})

command_test(
    name = "run_env_app",
    deps = ["//ok_rust:ws[bin:env_app]"],
    cmd = "test \"$(./env_app)\" = 'build-42'",
    deterministic = True,
)
"#,
    )
    .unwrap();
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(&ok_rust)
        .output()
        .expect("cargo generate-lockfile");
    assert!(lock.status.success());
    let ok_res = anneal(ws.path(), &["test", "//ok_rust:run_env_app"]);
    assert!(
        ok_res.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&ok_res.stdout),
        String::from_utf8_lossy(&ok_res.stderr)
    );

    // `cargo_workspace` rejects reserved `CARGO_INCREMENTAL` in `env`.
    let bad_rust = ws.path().join("bad_rust");
    fs::create_dir_all(bad_rust.join("src")).unwrap();
    fs::write(
        bad_rust.join("Cargo.toml"),
        "[package]\nname = \"bad\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(bad_rust.join("src/lib.rs"), "").unwrap();
    fs::write(
        bad_rust.join("BUILD"),
        "cargo_workspace(name = \"ws\", env = {\"CARGO_INCREMENTAL\": \"1\"})\n",
    )
    .unwrap();
    let bad = anneal(ws.path(), &["build", "//bad_rust:ws"]);
    assert!(!bad.status.success());
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_err.contains("CARGO_INCREMENTAL"),
        "expected reserved key diagnostic; stderr:\n{bad_err}"
    );
}
