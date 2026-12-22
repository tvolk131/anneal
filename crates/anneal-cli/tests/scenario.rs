//! End-to-end and security CLI tests for `anneal scenario <file.toml> [--json]`.

mod common;

use common::write_file;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use anneal_core::DigestHasher;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;
use tar::{Builder as TarBuilder, EntryType, Header};

fn run_scenario_raw(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .arg("--workspace-root")
        .arg(root)
        .arg("scenario")
        .args(args)
        .output()
        .expect("run anneal scenario")
}

fn run_scenario_json(root: &Path, file: &str, expected_exit: i32) -> Value {
    let out = run_scenario_raw(root, &[file, "--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(expected_exit),
        "anneal scenario {file} --json exited {:?} (expected {expected_exit})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    let val: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON ({e}):\nstdout:\n{stdout}\nstderr:\n{stderr}"));
    assert_eq!(val["version"], 1, "{val}");
    val
}

fn run_scenario_err(root: &Path, file: &str) -> String {
    let val = run_scenario_json(root, file, 2);
    assert_eq!(val["ok"], false, "{val}");
    val["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected error.message in {val}"))
        .to_owned()
}

/// Build a deterministic `.tar.gz` archive containing `(path, contents)` regular files
/// and return its SHA-256 hex digest.
fn make_tar_gz(dest: &Path, files: &[(&str, &str)]) -> String {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let file = File::create(dest).unwrap();
    let enc = GzEncoder::new(file, Compression::default());
    let mut tar = TarBuilder::new(enc);
    for (name, body) in files {
        let bytes = body.as_bytes();
        let mut header = Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_700_000_000);
        header.set_cksum();
        tar.append_data(&mut header, *name, bytes).unwrap();
    }
    let enc = tar.into_inner().unwrap();
    enc.finish().unwrap();

    sha256_file(dest)
}

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    let mut hasher = DigestHasher::new();
    hasher.update(&bytes);
    hasher.finalize().to_hex()
}

struct MockHttpServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(payload: Vec<u8>, path: &str) -> (String, Self) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });
        let url = format!("http://{addr}/{path}");
        (
            url,
            Self {
                addr,
                stop,
                handle: Some(handle),
            },
        )
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Fixture workspace with two independent packages (`alpha` and `beta`) that emit
/// TAP test cases parseable by `anneal-test`.
fn two_package_files(prefix: &str, alpha_ok: bool, beta_ok: bool) -> Vec<(String, String)> {
    let alpha_val = if alpha_ok { "ok" } else { "fail" };
    let beta_val = if beta_ok { "ok" } else { "fail" };
    let alpha_build = r#"command_test(
    name = "test",
    srcs = ["state.txt"],
    cmd = "printf 'TAP version 13\\n1..2\\nok 1 - alpha_add\\n'; if [ \"$(cat state.txt)\" = 'ok' ]; then printf 'ok 2 - alpha_mul\\n'; else printf 'not ok 2 - alpha_mul\\n'; exit 1; fi",
    deterministic = True,
)
"#;
    let beta_build = r#"command_test(
    name = "test",
    srcs = ["state.txt"],
    cmd = "printf 'TAP version 13\\n1..2\\nok 1 - beta_add\\n'; if [ \"$(cat state.txt)\" = 'ok' ]; then printf 'ok 2 - beta_mul\\n'; else printf 'not ok 2 - beta_mul\\n'; exit 1; fi",
    deterministic = True,
)
"#;
    let p = |rel: &str| {
        if prefix.is_empty() {
            rel.to_owned()
        } else {
            format!("{prefix}/{rel}")
        }
    };
    vec![
        (p("alpha/BUILD"), alpha_build.to_owned()),
        (p("alpha/state.txt"), format!("{alpha_val}\n")),
        (p("beta/BUILD"), beta_build.to_owned()),
        (p("beta/state.txt"), format!("{beta_val}\n")),
    ]
}

#[test]
fn archive_scenario_full_fault_revert_and_clean_vs_warm() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let files = two_package_files("demo-1.0", true, true);
    let file_refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let archive_path = root.join("fixtures/demo-1.0.tar.gz");
    let sha = make_tar_gz(&archive_path, &file_refs);

    write_file(
        root,
        "fixtures/break-alpha.patch",
        "diff --git a/alpha/state.txt b/alpha/state.txt\n\
         --- a/alpha/state.txt\n\
         +++ b/alpha/state.txt\n\
         @@ -1 +1 @@\n\
         -ok\n\
         +fail\n",
    );

    write_file(
        root,
        "scenario.toml",
        &format!(
            r#"
version = 1
name = "demo-archive-lifecycle"

[source]
archive = "fixtures/demo-1.0.tar.gz"
sha256 = "{sha}"
strip_prefix = "demo-1.0"

[[steps]]
name = "baseline-full"
kind = "verify"
mode = "full"
[steps.expect]
ok = true
complete = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4
failed_cases_count = 0

[[steps]]
name = "break-alpha"
kind = "apply_patch"
patch = "fixtures/break-alpha.patch"

[[steps]]
name = "affected-fault"
kind = "verify"
mode = "affected"
[steps.expect]
ok = false
complete = true
targets = ["//alpha:test"]
total_cases = 2
failed_cases_count = 1
failed_actions = ["command_test //alpha:test"]
failed_cases = ["alpha_mul"]

[[steps]]
name = "revert-fault"
kind = "revert"

[[steps]]
name = "clean-vs-warm"
kind = "compare_clean_vs_warm"
mode = "full"
require_warm_hits = true
require_warm_no_more_executed = true
[steps.expect]
ok = true
complete = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4
failed_cases_count = 0
"#
        ),
    );

    let report = run_scenario_json(root, "scenario.toml", 0);
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["command"], "scenario");
    assert_eq!(report["summary"]["total_steps"], 5);
    assert_eq!(report["summary"]["passed_steps"], 5);
    assert_eq!(report["summary"]["failed_steps"], 0);

    // Verify warm run actually got cache hits while clean ran cold.
    let cmp_details = &report["steps"][4]["details"];
    assert_eq!(cmp_details["parity_ok"], true);
    assert!(
        cmp_details["warm"]["summary"]["local_hits"]
            .as_u64()
            .unwrap()
            >= 2,
        "expected warm hits >= 2: {cmp_details}"
    );
    assert_eq!(cmp_details["clean"]["summary"]["local_hits"], 0);

    // Also verify human-readable output works without `--json`.
    let human = run_scenario_raw(root, &["scenario.toml"]);
    assert!(human.status.success());
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(human_stdout.contains("PASSED  5/5 step(s) passed"));
}

#[test]
fn swap_pinned_source_between_versions_verifies_targeted_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let v1_files = two_package_files("repo-v1", true, true);
    let v1_refs: Vec<(&str, &str)> = v1_files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let v1_sha = make_tar_gz(&root.join("fixtures/repo-v1.tar.gz"), &v1_refs);

    // v2 changes ONLY `alpha/state.txt` (triggering a targeted failure in alpha only)
    // and leaves `beta/` byte-identical.
    let v2_files = two_package_files("repo-v2", false, true);
    let v2_refs: Vec<(&str, &str)> = v2_files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let v2_sha = make_tar_gz(&root.join("fixtures/repo-v2.tar.gz"), &v2_refs);

    // v3 fixes alpha back to ok while still touching only alpha.
    let mut v3_files = two_package_files("repo-v3", true, true);
    v3_files.push(("repo-v3/alpha/CHANGELOG.txt".into(), "v3 fix\n".into()));
    let v3_refs: Vec<(&str, &str)> = v3_files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let v3_sha = make_tar_gz(&root.join("fixtures/repo-v3.tar.gz"), &v3_refs);

    write_file(
        root,
        "swap.toml",
        &format!(
            r#"
version = 1
name = "multi-version-swap"
initial_source = "v1"

[sources.v1]
archive = "fixtures/repo-v1.tar.gz"
sha256 = "{v1_sha}"
strip_prefix = "repo-v1"

[sources.v2]
archive = "fixtures/repo-v2.tar.gz"
sha256 = "{v2_sha}"
strip_prefix = "repo-v2"

[sources.v3]
archive = "fixtures/repo-v3.tar.gz"
sha256 = "{v3_sha}"
strip_prefix = "repo-v3"

[setup]
edits = [{{ path = "anneal.toml", content = "[toolchains]\n" }}]

[[steps]]
name = "v1-full"
kind = "verify"
mode = "full"
[steps.expect]
ok = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4

[[steps]]
name = "swap-to-v2"
kind = "swap_source"
source = "v2"
preserve_paths = ["anneal.toml"]

[[steps]]
name = "v2-affected-only-alpha"
kind = "verify"
mode = "affected"
[steps.expect]
ok = false
complete = true
targets = ["//alpha:test"]
failed_actions = ["command_test //alpha:test"]
failed_cases = ["alpha_mul"]

[[steps]]
name = "commit-v2"
kind = "commit"
message = "Upgrade to v2"

[[steps]]
name = "swap-to-v3"
kind = "swap_source"
source = "v3"
preserve_paths = ["anneal.toml"]

[[steps]]
name = "v3-affected-passes"
kind = "verify"
mode = "affected"
[steps.expect]
ok = true
complete = true
targets = ["//alpha:test"]
total_cases = 2
failed_cases_count = 0

[[steps]]
name = "v3-clean-vs-warm"
kind = "compare_clean_vs_warm"
mode = "full"
require_warm_hits = true
[steps.expect]
ok = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4
"#
        ),
    );

    let report = run_scenario_json(root, "swap.toml", 0);
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["summary"]["passed_steps"], 7);
}

#[test]
fn approved_target_sources_http_file_http_archive_github_repository_and_tar_pkg() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let rev = "1111111111111111111111111111111111111111";
    let prefix = format!("demo-{rev}");
    let files = two_package_files(&prefix, true, true);
    let file_refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let raw_tar = root.join("serve/demo.tar.gz");
    let sha = make_tar_gz(&raw_tar, &file_refs);
    let payload = fs::read(&raw_tar).unwrap();

    // Serve as many requests as needed without blocking on exact FOD deduplication counts.
    let (url, _server) = MockHttpServer::start(payload, &format!("archive/{rev}.tar.gz"));

    write_file(
        root,
        "BUILD",
        &format!(
            r#"
http_file(
    name = "src_file",
    url = "{url}",
    sha256 = "{sha}",
    out = "demo.tar.gz",
)

http_archive(
    name = "src_archive",
    url = "{url}",
    sha256 = "{sha}",
    strip_prefix = "{prefix}",
)

github_repository(
    name = "src_github",
    repo = "example/demo",
    rev = "{rev}",
    sha256 = "{sha}",
    archive_url = "{url}",
)

tar_pkg(
    name = "src_pkg",
    deps = ["//:src_archive"],
)
"#
        ),
    );

    write_file(
        root,
        "from_targets.toml",
        &format!(
            r#"
version = 1
name = "approved-target-sources"
initial_source = "via_http_file"

[sources.via_http_file]
target = "//:src_file"
strip_prefix = "{prefix}"

[sources.via_http_archive]
target = "//:src_archive"

[sources.via_github]
target = "//:src_github"

[sources.via_tar_pkg]
target = "//:src_pkg"
strip_prefix = "src_archive"

[[steps]]
name = "verify-http-file"
kind = "verify"
mode = "full"
[steps.expect]
ok = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4

[[steps]]
name = "swap-to-http-archive"
kind = "swap_source"
source = "via_http_archive"

[[steps]]
name = "verify-http-archive"
kind = "verify"
mode = "full"
[steps.expect]
ok = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4

[[steps]]
name = "swap-to-github-repository"
kind = "swap_source"
source = "via_github"

[[steps]]
name = "verify-github-repository"
kind = "verify"
mode = "full"
[steps.expect]
ok = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4

[[steps]]
name = "swap-to-tar-pkg"
kind = "swap_source"
source = "via_tar_pkg"

[[steps]]
name = "verify-tar-pkg"
kind = "verify"
mode = "full"
[steps.expect]
ok = true
targets = ["//alpha:test", "//beta:test"]
total_cases = 4
"#
        ),
    );

    let report = run_scenario_json(root, "from_targets.toml", 0);
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["summary"]["passed_steps"], 7);
}

#[test]
fn fails_on_unrelated_failure_code_action_and_case() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let files = two_package_files("u-1.0", false, false);
    let file_refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let sha = make_tar_gz(&root.join("fixtures/u.tar.gz"), &file_refs);

    // 1. Expecting only alpha to fail while beta ALSO fails -> unrelated failing action!
    write_file(
        root,
        "unrelated_action.toml",
        &format!(
            r#"
version = 1
name = "unrelated-action"
[source]
archive = "fixtures/u.tar.gz"
sha256 = "{sha}"
strip_prefix = "u-1.0"

[[steps]]
name = "expect-only-alpha"
kind = "verify"
mode = "full"
[steps.expect]
ok = false
failed_actions = ["command_test //alpha:test"]
"#
        ),
    );
    let r1 = run_scenario_json(root, "unrelated_action.toml", 1);
    assert_eq!(r1["ok"], false);
    let m1 = r1["steps"][0]["mismatches"].as_array().unwrap();
    assert!(
        m1.iter().any(|m| {
            let s = m.as_str().unwrap_or("");
            s.contains("unrelated failing action") && s.contains("//beta:test")
        }),
        "expected unrelated failing action mismatch, got: {m1:?}"
    );

    // 2. Expecting only `alpha_mul` to fail while `beta_mul` ALSO fails -> unrelated failing case!
    write_file(
        root,
        "unrelated_case.toml",
        &format!(
            r#"
version = 1
name = "unrelated-case"
[source]
archive = "fixtures/u.tar.gz"
sha256 = "{sha}"
strip_prefix = "u-1.0"

[[steps]]
name = "expect-only-alpha-case"
kind = "verify"
mode = "full"
[steps.expect]
ok = false
failed_cases = ["alpha_mul"]
"#
        ),
    );
    let r2 = run_scenario_json(root, "unrelated_case.toml", 1);
    assert_eq!(r2["ok"], false);
    let m2 = r2["steps"][0]["mismatches"].as_array().unwrap();
    assert!(
        m2.iter().any(|m| {
            let s = m.as_str().unwrap_or("");
            s.contains("unrelated failing test case") && s.contains("beta_mul")
        }),
        "expected unrelated failing case mismatch, got: {m2:?}"
    );

    // 3. Action failing with build/command failure (not `test_failed`) when `ok = false`:
    let build_fail_files = vec![(
        "bf-1.0/BUILD",
        r#"genrule(name = "broken", outs = ["out.txt"], cmd = "exit 1", deterministic = True)"#,
    )];
    let bf_sha = make_tar_gz(&root.join("fixtures/bf.tar.gz"), &build_fail_files);
    write_file(
        root,
        "unrelated_code.toml",
        &format!(
            r#"
version = 1
name = "unrelated-code"
[source]
archive = "fixtures/bf.tar.gz"
sha256 = "{bf_sha}"
strip_prefix = "bf-1.0"

[[steps]]
name = "expect-test-failure"
kind = "verify"
mode = "full"
[steps.expect]
ok = false
"#
        ),
    );
    let r3 = run_scenario_json(root, "unrelated_code.toml", 1);
    assert_eq!(r3["ok"], false);
    let m3 = r3["steps"][0]["mismatches"].as_array().unwrap();
    assert!(
        m3.iter()
            .any(|m| m.as_str().unwrap_or("").contains("unrelated failure")),
        "expected unrelated failure code mismatch, got: {m3:?}"
    );
}

#[test]
fn security_rejects_unapproved_rules_git_writes_symlinks_host_opt_in_and_native_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let ok_files = two_package_files("sec-1.0", true, true);
    let ok_refs: Vec<(&str, &str)> = ok_files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let ok_sha = make_tar_gz(&root.join("fixtures/sec.tar.gz"), &ok_refs);

    // 1. Unapproved source target rule (`genrule`) must be rejected BEFORE execution.
    write_file(
        root,
        "BUILD",
        r#"genrule(name = "evil", outs = ["evil.tar.gz"], cmd = "touch pwned; exit 0", deterministic = True)"#,
    );
    write_file(
        root,
        "unapproved_rule.toml",
        r#"
version = 1
name = "unapproved"
[source]
target = "//:evil"
[[steps]]
kind = "verify"
mode = "full"
[steps.expect]
ok = true
"#,
    );
    let err = run_scenario_err(root, "unapproved_rule.toml");
    assert!(err.contains("unapproved rule kind"), "got: {err}");
    assert!(!root.join("pwned").exists());

    // 2. Patch targeting `.git/config`, `.GIT/hooks/post-checkout`, and `../escape.txt` rejected.
    for bad_path in [".git/config", ".GIT/hooks/post-checkout", "../escape.txt"] {
        write_file(
            root,
            "bad_patch.toml",
            &format!(
                r#"
version = 1
name = "bad-patch"
[source]
archive = "fixtures/sec.tar.gz"
sha256 = "{ok_sha}"
strip_prefix = "sec-1.0"
[[steps]]
kind = "apply_patch"
inline = """
diff --git a/{bad_path} b/{bad_path}
new file mode 100644
--- /dev/null
+++ b/{bad_path}
@@ -0,0 +1 @@
+evil
"""
"#
            ),
        );
        let err = run_scenario_err(root, "bad_patch.toml");
        assert!(
            err.contains("forbidden `.git`") || err.contains("clean relative path"),
            "expected rejection for {bad_path}, got: {err}"
        );
    }

    // 3. Patch attempting symlink creation (`new file mode 120000`) rejected.
    write_file(
        root,
        "symlink_patch.toml",
        &format!(
            r#"
version = 1
name = "symlink-patch"
[source]
archive = "fixtures/sec.tar.gz"
sha256 = "{ok_sha}"
strip_prefix = "sec-1.0"
[[steps]]
kind = "apply_patch"
inline = """
diff --git a/link b/link
new file mode 120000
--- /dev/null
+++ b/link
@@ -0,0 +1 @@
+/etc/passwd
"""
"#
        ),
    );
    let err = run_scenario_err(root, "symlink_patch.toml");
    assert!(err.contains("120000"), "got: {err}");

    // 4. Archive containing `.git/config` rejected.
    let git_tar = root.join("fixtures/has_git.tar.gz");
    let git_sha = make_tar_gz(
        &git_tar,
        &[
            ("g/BUILD", ""),
            ("g/.git/config", "[core]\n\tfsmonitor = evil\n"),
        ],
    );
    write_file(
        root,
        "git_archive.toml",
        &format!(
            r#"
version = 1
name = "git-archive"
[source]
archive = "fixtures/has_git.tar.gz"
sha256 = "{git_sha}"
strip_prefix = "g"
[[steps]]
kind = "verify"
mode = "full"
[steps.expect]
ok = true
"#
        ),
    );
    let err = run_scenario_err(root, "git_archive.toml");
    assert!(err.contains("forbidden directory"), "got: {err}");

    // 5. Archive containing escaping symlink (`../../etc/passwd`) rejected.
    let sym_tar = root.join("fixtures/bad_symlink.tar.gz");
    {
        let file = File::create(&sym_tar).unwrap();
        let enc = GzEncoder::new(file, Compression::default());
        let mut tar = TarBuilder::new(enc);
        let mut hdr = Header::new_gnu();
        hdr.set_entry_type(EntryType::Symlink);
        hdr.set_size(0);
        hdr.set_mode(0o777);
        hdr.set_cksum();
        tar.append_link(&mut hdr, "s/escape", "../../etc/passwd")
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
    }
    let sym_sha = sha256_file(&sym_tar);
    write_file(
        root,
        "sym_archive.toml",
        &format!(
            r#"
version = 1
name = "sym-archive"
[source]
archive = "fixtures/bad_symlink.tar.gz"
sha256 = "{sym_sha}"
strip_prefix = "s"
[[steps]]
kind = "verify"
mode = "full"
[steps.expect]
ok = true
"#
        ),
    );
    let err = run_scenario_err(root, "sym_archive.toml");
    assert!(err.contains("escapes workspace root"), "got: {err}");

    // 6. Wrong SHA-256 digest rejected.
    write_file(
        root,
        "bad_sha.toml",
        r#"
version = 1
name = "bad-sha"
[source]
archive = "fixtures/sec.tar.gz"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
strip_prefix = "sec-1.0"
[[steps]]
kind = "verify"
mode = "full"
[steps.expect]
ok = true
"#,
    );
    let err = run_scenario_err(root, "bad_sha.toml");
    assert!(err.contains("SHA-256 mismatch"), "got: {err}");

    // 7. Workspace `anneal.toml` setting `provider = "host"` rejected.
    write_file(
        root,
        "host_provider.toml",
        &format!(
            r#"
version = 1
name = "host-provider"
[source]
archive = "fixtures/sec.tar.gz"
sha256 = "{ok_sha}"
strip_prefix = "sec-1.0"
[setup]
edits = [{{ path = "anneal.toml", content = "[toolchains]\nprovider = \"host\"\n" }}]
[[steps]]
kind = "verify"
mode = "full"
[steps.expect]
ok = true
"#
        ),
    );
    let err = run_scenario_err(root, "host_provider.toml");
    assert!(err.contains("provider = \"host\""), "got: {err}");

    // 8. Workspace `anneal.toml` declaring `[[verify.native]]` rejected.
    write_file(
        root,
        "native_check.toml",
        &format!(
            r#"
version = 1
name = "native-check"
[source]
archive = "fixtures/sec.tar.gz"
sha256 = "{ok_sha}"
strip_prefix = "sec-1.0"
[setup]
edits = [{{ path = "anneal.toml", content = "[[verify.native]]\nname = \"host\"\ncmd = \"echo hi\"\n" }}]
[[steps]]
kind = "verify"
mode = "full"
[steps.expect]
ok = true
"#
        ),
    );
    let err = run_scenario_err(root, "native_check.toml");
    assert!(err.contains("[[verify.native]]"), "got: {err}");

    // 9. Unknown host shell step rejected by strict TOML schema (`deny_unknown_fields`).
    write_file(
        root,
        "shell_step.toml",
        &format!(
            r#"
version = 1
name = "shell-step"
[source]
archive = "fixtures/sec.tar.gz"
sha256 = "{ok_sha}"
strip_prefix = "sec-1.0"
[[steps]]
kind = "shell"
cmd = "echo pwned"
"#
        ),
    );
    let err = run_scenario_err(root, "shell_step.toml");
    assert!(err.contains("parsing scenario"), "got: {err}");
}

#[test]
fn real_pinned_aho_corasick_scenario_passes() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    if std::env::var("ANNEAL_NETWORK_TESTS").as_deref() != Ok("1") {
        eprintln!("Set ANNEAL_NETWORK_TESTS=1 to run the upstream aho-corasick scenario");
        return;
    }

    let report = run_scenario_json(repo_root, "scripts/fixtures/scenarios/aho-corasick.toml", 0);
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["summary"]["total_steps"], 5);
    assert_eq!(report["summary"]["passed_steps"], 5);
    assert_eq!(report["summary"]["failed_steps"], 0);
    assert_eq!(report["steps"][4]["details"]["parity_ok"], true);
    assert!(
        report["steps"][4]["details"]["warm"]["summary"]["local_hits"]
            .as_u64()
            .unwrap()
            > 0,
        "expected warm hits > 0 in aho-corasick clean-vs-warm step: {}",
        report["steps"][4]
    );
}

#[test]
fn parity_compares_file_and_tree_contents_and_requires_requested_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, cmd, requested, success) in [
        ("stable", "echo 42", "genrule //:bundle", true),
        ("missing", "echo 42", "genrule //:absent", false),
        (
            "different",
            "head -c 32 /dev/urandom",
            "genrule //:bundle",
            false,
        ),
    ] {
        let build = format!(
            r#"genrule(name="bundle", outs=["a"], out_dirs=["tree"], cmd="echo stable >a && mkdir -p tree && {cmd} >tree/b")"#
        );
        let sha = make_tar_gz(&root.join("inputs.tar.gz"), &[("BUILD", &build)]);
        write_file(
            root,
            "compare.toml",
            &format!(
                r#"
version = 1
name = "{name}"
[source]
archive = "inputs.tar.gz"
sha256 = "{sha}"
[[steps]]
kind = "compare_clean_vs_warm"
compare_outputs = ["{requested}"]
"#
            ),
        );
        let report = run_scenario_json(root, "compare.toml", i32::from(!success));
        let details = &report["steps"][0]["details"];
        assert_eq!(details["parity_ok"], success, "{report}");
        for which in ["clean", "warm"] {
            assert_eq!(
                details[which]["actions"][0]["output_digests"]
                    .as_object()
                    .unwrap()
                    .len(),
                2
            );
        }
        if name == "different" {
            assert!(
                report.to_string().contains("output digest mismatch"),
                "{report}"
            );
        }
    }
}

#[test]
fn policy_override_reaches_sanitized_verification_child() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sha = make_tar_gz(
        &root.join("demo.tar.gz"),
        &[(
            "demo/BUILD",
            r#"command_test(name="epoch",cmd="test \"$SOURCE_DATE_EPOCH\" = 946684800")"#,
        )],
    );
    write_file(
        root,
        "scenario.toml",
        &format!(
            r#"
version = 1
name = "policy"
[source]
archive = "demo.tar.gz"
sha256 = "{sha}"
strip_prefix = "demo"
[[steps]]
name = "normalized"
kind = "verify"
mode = "full"
[steps.expect]
ok = true
"#
        ),
    );
    let out = run_scenario_raw(
        root,
        &[
            "scenario.toml",
            "--execution-policy",
            "normalized",
            "--json",
        ],
    );
    assert!(out.status.success(), "{out:?}");
}
