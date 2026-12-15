//! End-to-end interruption tests through the real `anneal` binary: a build
//! killed mid-flight by crash injection (`ANNEAL_CRASH_AFTER=<label>`) must
//! leave a store the *next* run uses successfully, producing the same declared
//! output as an uninterrupted build (the anneal-store proposal §3.3).
//!
//! Fixtures use `genrule` with the `deterministic` opt-in (so the build has a
//! cacheable action to die inside) and need no language toolchain beyond the
//! base runtime.

use std::path::Path;
use std::process::{Command, Output};

use anneal_core::Digest;

fn anneal(root: &Path, args: &[&str], crash_after: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local")
        .args(args)
        .arg("--workspace-root")
        .arg(root)
        .env_remove("ANNEAL_CRASH_AFTER");
    if let Some(label) = crash_after {
        cmd.env("ANNEAL_CRASH_AFTER", label);
    }
    cmd.output().expect("run anneal")
}

fn workspace(build: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("BUILD"), build).unwrap();
    tmp
}

const DETERMINISTIC_GENRULE: &str = "genrule(\n\
     \x20   name = \"gen\",\n\
     \x20   srcs = [\"in.txt\"],\n\
     \x20   outs = [\"out.txt\"],\n\
     \x20   cmd = \"tr a-z A-Z < $(SRCS) > $(OUTS)\",\n\
     \x20   deterministic = True,\n\
     )\n";

/// Where a CAS blob lives under the store layout.
fn blob_path(root: &Path, digest: &Digest) -> std::path::PathBuf {
    let hex = digest.to_hex();
    root.join(".anneal/store/objects")
        .join(&hex[..2])
        .join(&hex[2..])
}

#[test]
fn build_killed_mid_flight_recovers_to_the_same_output() {
    // `tr a-z A-Z` on the fixture input — the bytes the declared output must
    // hold after recovery, byte-identical to an uninterrupted build.
    let expected = Digest::of(b"HELLO KILL\n");

    let ws = workspace(DETERMINISTIC_GENRULE);
    std::fs::write(ws.path().join("pkg/in.txt"), b"hello kill\n").unwrap();

    // Kill a build at the action-cache insert: mid-run, after execution, before
    // the entry publishes.
    let killed = anneal(ws.path(), &["build", "//pkg:gen"], Some("action-insert"));
    assert!(
        !killed.status.success(),
        "the injected crash must kill the build"
    );

    // The next run recovers: it succeeds…
    let recovered = anneal(ws.path(), &["build", "//pkg:gen"], None);
    assert!(
        recovered.status.success(),
        "recovered build failed: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    // …and its declared output is the exact expected content.
    assert!(
        blob_path(ws.path(), &expected).is_file(),
        "the recovered build must have produced the correct output blob"
    );

    // …and the recovered store serves an exact hit afterwards — proving the
    // entry *and* its blobs landed intact (a torn entry would fail open to a
    // re-run, not report CACHED).
    let again = anneal(ws.path(), &["build", "//pkg:gen"], None);
    assert!(again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("CACHED"),
        "the post-crash store must serve an exact hit"
    );
}

#[test]
fn concurrent_builds_serialize_cleanly_on_workspace_lock() {
    let build = "genrule(\n\
         \x20   name = \"slow\",\n\
         \x20   srcs = [\"in.txt\"],\n\
         \x20   outs = [\"out.txt\"],\n\
         \x20   cmd = \"sleep 0.3 && tr a-z A-Z < $(SRCS) > $(OUTS)\",\n\
         \x20   deterministic = True,\n\
         )\n";
    let ws = workspace(build);
    std::fs::write(ws.path().join("pkg/in.txt"), b"race\n").unwrap();

    let spawn_build = || {
        Command::new(env!("CARGO_BIN_EXE_anneal"))
            .env("ANNEAL_STORE_DIR", "local")
            .args(["build", "//pkg:slow", "--workspace-root"])
            .arg(ws.path())
            .env_remove("ANNEAL_CRASH_AFTER")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn anneal")
    };

    let c1 = spawn_build();
    let c2 = spawn_build();
    let o1 = c1.wait_with_output().unwrap();
    let o2 = c2.wait_with_output().unwrap();

    assert!(
        o1.status.success(),
        "first concurrent build failed:\n{}",
        String::from_utf8_lossy(&o1.stderr)
    );
    assert!(
        o2.status.success(),
        "second concurrent build failed:\n{}",
        String::from_utf8_lossy(&o2.stderr)
    );

    // Because they serialized on the workspace flock, whichever ran second must
    // have observed the first's cache entry and reported CACHED.
    let s1 = String::from_utf8_lossy(&o1.stdout);
    let s2 = String::from_utf8_lossy(&o2.stdout);
    assert!(
        s1.contains("CACHED") || s2.contains("CACHED"),
        "serialized second build should hit the first's cache:\n1: {s1}\n2: {s2}"
    );
}

#[cfg(unix)]
#[test]
fn sigint_cancels_inflight_build_cleanly_and_releases_lock() {
    let build = "genrule(\n\
         \x20   name = \"nap\",\n\
         \x20   outs = [\"out.txt\"],\n\
         \x20   cmd = \"touch ready && sleep 30 && echo done > $(OUTS)\",\n\
         \x20   deterministic = True,\n\
         )\n";
    let ws = workspace(build);

    let child = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .args(["build", "//pkg:nap", "--workspace-root"])
        .arg(ws.path())
        .env_remove("ANNEAL_CRASH_AFTER")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn anneal");

    // On loaded machines process startup can outlast a fixed delay.
    let sandboxes = ws.path().join(".anneal/local/sandboxes");
    let ready = || {
        std::fs::read_dir(&sandboxes).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().join("ready").exists())
        })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let running = ready();
    let pid = child.id().to_string();
    let _ = Command::new("kill").args(["-INT", &pid]).status();

    let started = std::time::Instant::now();
    let out = child.wait_with_output().unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "SIGINT must cancel promptly instead of waiting 30s"
    );
    assert_eq!(
        out.status.code(),
        Some(130),
        "expected exit 130 on SIGINT; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Check immediately, before the next lock acquisition sweeps abandoned trees.
    assert!(running, "sandboxed command never started");
    assert!(std::fs::read_dir(sandboxes).unwrap().next().is_none());

    // Subsequent build acquires the lock cleanly and succeeds.
    let quick = workspace(DETERMINISTIC_GENRULE);
    std::fs::write(quick.path().join("pkg/in.txt"), b"ok\n").unwrap();
    let after = anneal(ws.path(), &["cache", "stats"], None);
    assert!(
        after.status.success(),
        "store must remain healthy after SIGINT: {}",
        String::from_utf8_lossy(&after.stderr)
    );
}

#[cfg(unix)]
#[test]
fn sigint_cancels_native_process_group_and_releases_verification_lock() {
    let ws = workspace("command_test(name='ok', cmd='true')");
    let config = ws.path().join("anneal.toml");
    std::fs::write(
        &config,
        r#"
[[verify.native]]
name='slow'
cwd='.'
argv=['sh','-c','sleep 30 & touch ready; wait']
[[verify.native]]
name='later'
cwd='.'
argv=['touch','unexpected']
"#,
    )
    .unwrap();
    let args = ["verify", "--with-native", "--json"];
    let child = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .args(args)
        .current_dir(ws.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ws.path().join("ready").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap()
        .success());
    let started = std::time::Instant::now();
    let result = child.wait_with_output().unwrap();
    assert!(ws.path().join("ready").exists(), "{result:?}");
    // A surviving sleep would keep the output pipes open until it exits.
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(result.status.code(), Some(130), "{result:?}");
    assert!(!ws.path().join("unexpected").exists());
    std::fs::write(
        config,
        "[[verify.native]]\nname='fast'\ncwd='.'\nargv=['true']",
    )
    .unwrap();
    let next = anneal(ws.path(), &args, None);
    assert!(next.status.success(), "{next:?}");
}
