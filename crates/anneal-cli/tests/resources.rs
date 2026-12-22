//! Focused, repeatable tests for machine-wide execution observability
//! (`anneal resources [--json]`), cross-process slot contention, FIFO fairness,
//! SIGTERM/SIGKILL cancellation & crash recovery, privacy, and disk safeguards.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

fn snapshot(root: &Path, store: &Path) -> anneal_exec::resources::ResourceSnapshot {
    anneal_exec::resources::inspect(store, &root.join(".anneal/local"), true, None)
}

fn anneal_cmd(root: &Path, store_dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.current_dir(root)
        .env("ANNEAL_STORE_DIR", store_dir)
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS")
        .env_remove("ANNEAL_PERFORMANCE_PROFILE")
        .env_remove("ANNEAL_MIN_FREE_BYTES")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn write_genrule(root: &Path, name: &str, cmd: &str) {
    fs::create_dir_all(root).unwrap();
    fs::write(
        root.join("BUILD"),
        format!("genrule(name={name:?}, outs=[\"out.txt\"], deterministic=False, cmd={cmd:?})\n"),
    )
    .unwrap();
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool, msg: &str) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out: {msg}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn finish_child(mut child: Child, timeout: Duration) -> std::process::Output {
    let deadline = Instant::now() + timeout;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child timed out");
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn cli_grammar_supports_resources_aliases_and_json_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for alias in ["resources", "jobs", "agents"] {
        let plain = anneal_cmd(root, Path::new("local"), &[alias])
            .output()
            .unwrap();
        assert!(plain.status.success());
        assert!(!plain.stdout.is_empty());
        let json = anneal_cmd(root, Path::new("local"), &[alias, "--json"])
            .output()
            .unwrap();
        assert!(json.status.success());
        let parsed: Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(parsed["command"], "resources");
        assert_eq!(
            parsed["store"]["path"],
            serde_json::json!(root.canonicalize().unwrap().join(".anneal/store"))
        );
    }
    assert!(
        !anneal_cmd(root, Path::new("local"), &["resources", "--unknown-flag"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn read_only_inspection_respects_store_dir_and_config_without_creating_store() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let missing_store = tmp.path().join("custom-store");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("anneal.toml"), "[execution]\nmachine_jobs = 3\n").unwrap();

    let output = anneal_cmd(&root, &missing_store, &["resources", "--json"])
        .env("XDG_CONFIG_HOME", tmp.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let j: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!missing_store.exists(), "must not create store directory");
    assert!(!root.join(".anneal").exists(), "must not create .anneal");
    assert_eq!(j["version"], 1);
    assert_eq!(j["ok"], true);
    assert_eq!(j["command"], "resources");
    assert_eq!(j["budget"]["configured_machine_jobs"], 3);
    assert_eq!(j["budget"]["scheduling"], "fifo_cooperative");
    assert!(j["host"]["cpus"].as_u64().unwrap() >= 1);

    // End-to-end CLI invocation with `--store-dir`, `--machine-jobs`, and aliases.
    for subcmd in ["resources", "jobs", "agents"] {
        let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
            .current_dir(&root)
            .env_remove("ANNEAL_STORE_DIR")
            .env_remove("ANNEAL_MACHINE_JOBS")
            .args([
                "--store-dir",
                missing_store.to_str().unwrap(),
                "--machine-jobs",
                "4",
                subcmd,
                "--json",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{subcmd}: {out:?}");
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["command"], "resources");
        assert_eq!(parsed["budget"]["configured_machine_jobs"], 4);
        assert_eq!(
            parsed["store"]["path"].as_str().unwrap(),
            missing_store.to_str().unwrap()
        );
    }
    assert!(!missing_store.exists(), "CLI resources must stay read-only");
}

#[test]
fn cross_process_contention_shows_active_waiters_enforces_fifo_and_preserves_privacy() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("shared-store");

    let ws1 = tmp.path().join("secret-worktree-alpha");
    let ws2 = tmp.path().join("secret-worktree-beta");
    let ws3 = tmp.path().join("secret-worktree-gamma");

    // Sealed actions stay completely inside their sandbox; coordination is
    // observed directly via `<store>/budget/` and `anneal resources --json`.
    write_genrule(&ws1, "hold", "sleep 1.2; echo SECRET_TOKEN_1 > out.txt");
    write_genrule(&ws2, "wait2", "sleep 0.25; echo SECRET_TOKEN_2 > out.txt");
    write_genrule(&ws3, "wait3", "sleep 0.1; echo SECRET_TOKEN_3 > out.txt");

    let c1 = anneal_cmd(&ws1, &store, &["build", "//:hold", "--machine-jobs", "1"])
        .spawn()
        .unwrap();
    wait_until(
        Duration::from_secs(10),
        || snapshot(&ws1, &store).active_jobs.len() == 1,
        "holder did not acquire action slot",
    );

    let c2 = anneal_cmd(&ws2, &store, &["build", "//:wait2", "--machine-jobs", "1"])
        .spawn()
        .unwrap();
    wait_until(
        Duration::from_secs(10),
        || snapshot(&ws1, &store).waiters.len() == 1,
        "first waiter did not register",
    );

    let c3 = anneal_cmd(&ws3, &store, &["build", "//:wait3", "--machine-jobs", "1"])
        .spawn()
        .unwrap();
    wait_until(
        Duration::from_secs(10),
        || snapshot(&ws1, &store).waiters.len() == 2,
        "second waiter did not register",
    );

    // Inspect via both the module API and the real CLI binary.
    let snap = snapshot(&ws1, &store);
    assert_eq!(snap.pools[0].active, 1);
    assert_eq!(snap.pools[0].waiting, 2);
    assert_eq!(snap.pools[0].active_slots, vec![0]);
    assert_eq!(snap.distinct_workspaces, 3);
    assert_eq!(snap.active_jobs.len(), 1);
    assert_eq!(snap.active_jobs[0].pid, c1.id());
    assert!(snap.active_jobs[0].this_workspace);
    assert_eq!(snap.waiters[0].pid, c2.id());
    assert_eq!(snap.waiters[0].queue_position, Some(1));
    assert_eq!(snap.waiters[1].pid, c3.id());
    assert_eq!(snap.waiters[1].queue_position, Some(2));
    assert!(!snap.waiters[0].this_workspace);
    assert!(!snap.waiters[1].this_workspace);

    let cli_out = anneal_cmd(&ws1, &store, &["resources", "--json"])
        .output()
        .unwrap();
    assert!(cli_out.status.success(), "{cli_out:?}");
    let cli_json: Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(cli_json["summary"]["active_jobs"], 1);
    assert_eq!(cli_json["summary"]["waiters"], 2);
    assert_eq!(cli_json["summary"]["distinct_workspaces"], 3);

    // Privacy check: cross-worktree metadata, JSON, and human output never leak
    // other worktrees' directory names or command tokens.
    let json_text = snap.to_json().to_string();
    let human_text = snap.format_human();
    for forbidden in [
        "secret-worktree-beta",
        "secret-worktree-gamma",
        "SECRET_TOKEN_1",
        "SECRET_TOKEN_2",
        "SECRET_TOKEN_3",
    ] {
        assert!(
            !json_text.contains(forbidden),
            "leaked {forbidden} in JSON: {json_text}"
        );
        assert!(
            !human_text.contains(forbidden),
            "leaked {forbidden} in human: {human_text}"
        );
    }
    for entry in fs::read_dir(store.join("budget")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            let raw = fs::read_to_string(&path).unwrap();
            for forbidden in [
                "secret-worktree-alpha",
                "secret-worktree-beta",
                "secret-worktree-gamma",
                "SECRET_TOKEN",
            ] {
                assert!(
                    !raw.contains(forbidden),
                    "leaked {forbidden} in {path:?}: {raw}"
                );
            }
        }
    }

    // Observe that waiter #1 (c2) takes slot 0 before waiter #2 (c3).
    wait_until(
        Duration::from_secs(10),
        || {
            let s = snapshot(&ws1, &store);
            s.active_jobs.iter().any(|j| j.pid == c2.id())
        },
        "expected waiter #1 (c2) to acquire slot 0 next (FIFO)",
    );

    for child in [c1, c2, c3] {
        let out = finish_child(child, Duration::from_secs(20));
        assert!(out.status.success(), "{out:?}");
    }

    let clean = snapshot(&ws1, &store);
    assert!(clean.active_jobs.is_empty());
    assert!(clean.waiters.is_empty());
    assert_eq!(clean.recovery.stale_records, 0);
}

#[cfg(unix)]
#[test]
fn sigterm_cancels_waiter_cleanly_and_sigkill_holder_recovers_automatically() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("shared-store");
    let ws_hold = tmp.path().join("ws-hold");
    let ws_cancel = tmp.path().join("ws-cancel");
    let ws_recover = tmp.path().join("ws-recover");

    write_genrule(&ws_hold, "hold", "sleep 30; echo ok > out.txt");
    write_genrule(&ws_cancel, "waiter", "echo ok > out.txt");
    write_genrule(&ws_recover, "recover", "echo recovered > out.txt");

    let mut holder = anneal_cmd(
        &ws_hold,
        &store,
        &["build", "//:hold", "--machine-jobs", "1"],
    )
    .spawn()
    .unwrap();
    wait_until(
        Duration::from_secs(10),
        || snapshot(&ws_hold, &store).active_jobs.len() == 1,
        "holder did not acquire action slot",
    );

    // 1. Spawn a waiter and cancel it with SIGTERM.
    let cancelled_waiter = anneal_cmd(
        &ws_cancel,
        &store,
        &["build", "//:waiter", "--machine-jobs", "1"],
    )
    .spawn()
    .unwrap();
    wait_until(
        Duration::from_secs(10),
        || snapshot(&ws_hold, &store).waiters.len() == 1,
        "cancelled waiter did not register",
    );

    unsafe {
        libc::kill(cancelled_waiter.id() as libc::pid_t, libc::SIGTERM);
    }
    let cancel_out = finish_child(cancelled_waiter, Duration::from_secs(10));
    assert!(!cancel_out.status.success());

    wait_until(
        Duration::from_secs(5),
        || {
            let s = snapshot(&ws_hold, &store);
            s.waiters.is_empty() && s.recovery.stale_records == 0 && s.active_jobs.len() == 1
        },
        "cancelled waiter did not clean up cleanly",
    );

    // 2. Spawn another waiter, then hard-kill (`SIGKILL`) the active holder.
    //    The kernel releases the holder's flock and the waiter sweeps the dead
    //    record automatically, acquires slot 0, and completes cleanly.
    let recover_child = anneal_cmd(
        &ws_recover,
        &store,
        &["build", "//:recover", "--machine-jobs", "1"],
    )
    .spawn()
    .unwrap();
    wait_until(
        Duration::from_secs(10),
        || snapshot(&ws_hold, &store).waiters.len() == 1,
        "recovery waiter did not register",
    );

    holder.kill().unwrap();
    let _ = holder.wait();

    let recover_out = finish_child(recover_child, Duration::from_secs(20));
    assert!(recover_out.status.success(), "{recover_out:?}");

    let after = snapshot(&ws_recover, &store);
    assert!(after.active_jobs.is_empty());
    assert!(after.waiters.is_empty());
    assert_eq!(after.recovery.stale_records, 0);
}

#[test]
fn disk_floor_safeguard_blocks_budgeted_miss_while_unbudgeted_skips_budget_io() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("shared-store");
    let ws = tmp.path().join("ws");
    write_genrule(&ws, "small", "echo ok > out.txt");

    // Unbudgeted run skips budget registration and never creates `<store>/budget/`.
    let unbudgeted = anneal_cmd(&ws, &store, &["build", "//:small"])
        .output()
        .unwrap();
    assert!(unbudgeted.status.success(), "{unbudgeted:?}");
    assert!(
        !store.join("budget").exists(),
        "unbudgeted run must not create budget metadata directory"
    );

    // Budgeted run with an impossible disk floor fails fast with a clear message.
    let blocked = anneal_cmd(&ws, &store, &["build", "//:small", "--machine-jobs", "1"])
        .env("ANNEAL_MIN_FREE_BYTES", "999999G")
        .output()
        .unwrap();
    assert!(!blocked.status.success(), "{blocked:?}");
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("ANNEAL_MIN_FREE_BYTES"),
        "expected disk floor diagnostic in stderr: {stderr}"
    );
}
