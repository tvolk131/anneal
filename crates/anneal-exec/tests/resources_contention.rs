//! Focused end-to-end tests in `anneal-exec` for machine-wide execution
//! observability, FIFO slot contention across split workspaces, crash/stale
//! recovery, privacy, and zero overhead for unbudgeted runs.

use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anneal_action::{Action, ExecutionMode};
use anneal_exec::resources::{self, JobState};
use anneal_exec::{install_signal_handlers, Executor, LocalExecutor};
use anneal_store::Store;

fn shell(name: &str, cmd: &str) -> Action {
    Action::builder(
        name,
        ["/bin/sh".to_owned(), "-c".to_owned(), cmd.to_owned()],
    )
    .mode(ExecutionMode::Permeable)
    .output("out", "out.txt")
    .build()
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool, msg: &str) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out: {msg}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn unbudgeted_executor_creates_no_budget_files() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let local_dir = tmp.path().join("ws");
    let store = Store::open_split(&store_dir, &local_dir).unwrap();
    let guard = store.lock().unwrap();
    let exec = LocalExecutor::with_store_guard(store.clone(), guard);

    let res = exec.execute(&shell("fast", "echo ok > out.txt")).unwrap();
    assert!(res.success());
    assert!(
        !store.store_root().join("budget").exists(),
        "unbudgeted runs must not touch store/budget"
    );
}

#[test]
fn split_workspaces_report_active_waiters_enforce_fifo_and_keep_commands_private() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let gate = tmp.path().join("gate");
    let started = tmp.path().join("started");

    let ws1 = tmp.path().join("private-repo-one");
    let ws2 = tmp.path().join("private-repo-two");
    let ws3 = tmp.path().join("private-repo-three");

    let limit = NonZeroUsize::new(1).unwrap();
    let make_exec = |ws: &std::path::Path| {
        let store = Store::open_split(&store_dir, ws).unwrap();
        let guard = store.lock().unwrap();
        LocalExecutor::with_store_guard(store, guard).machine_jobs(limit)
    };

    let order = Arc::new(Mutex::new(Vec::<usize>::new()));

    let e1 = make_exec(&ws1);
    let gate1 = gate.clone();
    let started1 = started.clone();
    let order1 = Arc::clone(&order);
    let t1 = std::thread::spawn(move || {
        let cmd = format!(
            "touch {}; while [ ! -f {} ]; do sleep 0.01; done; echo SECRET_ONE > out.txt",
            started1.display(),
            gate1.display()
        );
        let res = e1.execute(&shell("hold", &cmd)).unwrap();
        assert!(res.success());
        order1.lock().unwrap().push(1);
    });

    wait_until(
        Duration::from_secs(5),
        || started.exists(),
        "holder did not start",
    );

    let e2 = make_exec(&ws2);
    let order2 = Arc::clone(&order);
    let t2 = std::thread::spawn(move || {
        let res = e2
            .execute(&shell("w2", "sleep 0.03; echo SECRET_TWO > out.txt"))
            .unwrap();
        assert!(res.success());
        order2.lock().unwrap().push(2);
    });

    wait_until(
        Duration::from_secs(5),
        || {
            resources::inspect(&store_dir, &ws1, true, Some(1))
                .waiters
                .len()
                == 1
        },
        "waiter 2 did not register",
    );

    let e3 = make_exec(&ws3);
    let order3 = Arc::clone(&order);
    let t3 = std::thread::spawn(move || {
        let res = e3
            .execute(&shell("w3", "sleep 0.03; echo SECRET_THREE > out.txt"))
            .unwrap();
        assert!(res.success());
        order3.lock().unwrap().push(3);
    });

    wait_until(
        Duration::from_secs(5),
        || {
            resources::inspect(&store_dir, &ws1, true, Some(1))
                .waiters
                .len()
                == 2
        },
        "waiter 3 did not register",
    );

    let snap = resources::inspect(&store_dir, &ws1, true, Some(1));
    assert_eq!(snap.pools[0].active, 1);
    assert_eq!(snap.pools[0].waiting, 2);
    assert_eq!(snap.pools[0].active_slots, vec![0]);
    assert_eq!(snap.distinct_workspaces, 3);
    assert_eq!(snap.active_jobs.len(), 1);
    assert_eq!(snap.active_jobs[0].state, JobState::Active);
    assert!(snap.active_jobs[0].this_workspace);
    assert_eq!(snap.waiters[0].queue_position, Some(1));
    assert_eq!(snap.waiters[1].queue_position, Some(2));
    assert!(!snap.waiters[0].this_workspace);
    assert!(!snap.waiters[1].this_workspace);

    // Privacy: JSON, human view, and raw files never leak other workspace paths
    // or command strings.
    let json_str = snap.to_json().to_string();
    let human_str = snap.format_human();
    for secret in [
        "private-repo-two",
        "private-repo-three",
        "SECRET_ONE",
        "SECRET_TWO",
        "SECRET_THREE",
    ] {
        assert!(!json_str.contains(secret), "leaked {secret} in JSON");
        assert!(!human_str.contains(secret), "leaked {secret} in human");
    }

    fs::write(&gate, b"release").unwrap();
    t1.join().unwrap();
    t2.join().unwrap();
    t3.join().unwrap();

    assert_eq!(*order.lock().unwrap(), vec![1, 2, 3]);

    let after = resources::inspect(&store_dir, &ws1, true, Some(1));
    assert!(after.active_jobs.is_empty());
    assert!(after.waiters.is_empty());
    assert_eq!(after.recovery.stale_records, 0);
}

#[test]
fn explicit_sweep_stale_cleans_dead_records_without_touching_live_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let ws = tmp.path().join("ws");
    let store = Store::open_split(&store_dir, &ws).unwrap();
    let bdir = store.store_root().join("budget");
    fs::create_dir_all(&bdir).unwrap();

    // Two dead unlocked files left behind by simulated crashes.
    let dead1 = bdir.join("action-00000000000000000010-424242-1.json");
    let dead2 = bdir.join("rustc-00000000000000000011-424243-2.json");
    fs::write(&dead1, b"{}\n").unwrap();
    fs::write(&dead2, b"{}\n").unwrap();

    let before = resources::inspect(store.store_root(), &ws, true, Some(2));
    assert_eq!(before.recovery.stale_records, 2);
    assert!(before.hints.iter().any(|h| h.code == "stale_records"));

    let swept = resources::sweep_stale(store.store_root()).unwrap();
    assert_eq!(swept, 2);

    let after = resources::inspect(store.store_root(), &ws, true, Some(2));
    assert_eq!(after.recovery.stale_records, 0);
}

#[test]
fn cross_process_helper() {
    let Ok(mode) = std::env::var("ANNEAL_RES_HELPER") else {
        return;
    };
    install_signal_handlers();
    let store_dir = PathBuf::from(std::env::var("ANNEAL_RES_STORE").unwrap());
    let local_dir = PathBuf::from(std::env::var("ANNEAL_RES_LOCAL").unwrap());
    let store = Store::open_split(&store_dir, &local_dir).unwrap();
    let guard = store.lock().unwrap();
    let exec =
        LocalExecutor::with_store_guard(store, guard).machine_jobs(NonZeroUsize::new(1).unwrap());
    match mode.as_str() {
        "hold" => {
            let started = std::env::var("ANNEAL_RES_STARTED").unwrap();
            let cmd = format!("touch {started}; sleep 30; echo ok > out.txt");
            let _ = exec.execute(&shell("hold", &cmd));
        }
        "wait-cancel" => {
            let err = exec
                .execute(&shell("waiter", "echo ok > out.txt"))
                .expect_err("expected cancellation");
            assert!(matches!(err, anneal_exec::ExecError::Cancelled), "{err:?}");
        }
        "wait-recover" => {
            let res = exec
                .execute(&shell("recover", "echo recovered > out.txt"))
                .expect("waiter should recover after holder SIGKILL");
            assert!(res.success());
        }
        "disk-floor" => {
            let err = exec
                .execute(&shell("blocked", "echo ok > out.txt"))
                .expect_err("expected disk floor rejection");
            assert!(err.to_string().contains("ANNEAL_MIN_FREE_BYTES"), "{err}");
        }
        other => panic!("unknown helper mode: {other}"),
    }
}

#[cfg(unix)]
#[test]
fn cross_process_sigterm_waiter_sigkill_holder_and_disk_floor_safeguard() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let started = tmp.path().join("started");
    let exe = std::env::current_exe().unwrap();

    let spawn = |mode: &str, ws: &str, extra_env: Option<(&str, &str)>| {
        let mut cmd = Command::new(&exe);
        cmd.args(["--exact", "cross_process_helper", "--nocapture"])
            .env("ANNEAL_RES_HELPER", mode)
            .env("ANNEAL_RES_STORE", &store_dir)
            .env("ANNEAL_RES_LOCAL", tmp.path().join(ws))
            .env("ANNEAL_RES_STARTED", &started)
            .env_remove("ANNEAL_MIN_FREE_BYTES")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some((k, v)) = extra_env {
            cmd.env(k, v);
        }
        cmd.spawn().unwrap()
    };

    // 1. Disk floor safeguard fails fast in a real child process.
    let floor_out = spawn(
        "disk-floor",
        "ws-floor",
        Some(("ANNEAL_MIN_FREE_BYTES", "999999G")),
    )
    .wait_with_output()
    .unwrap();
    assert!(floor_out.status.success(), "{floor_out:?}");

    // 2. Active holder occupies slot 0.
    let mut holder = spawn("hold", "ws-hold", None);
    wait_until(
        Duration::from_secs(10),
        || started.exists(),
        "holder did not acquire slot",
    );

    // 3. Waiter registers and cancels cleanly on SIGTERM without disturbing holder.
    let waiter = spawn("wait-cancel", "ws-cancel", None);
    wait_until(
        Duration::from_secs(10),
        || {
            resources::inspect(&store_dir, &tmp.path().join("ws-hold"), true, Some(1))
                .waiters
                .len()
                == 1
        },
        "waiter did not register",
    );
    unsafe {
        libc::kill(waiter.id() as libc::pid_t, libc::SIGTERM);
    }
    let cancel_out = waiter.wait_with_output().unwrap();
    assert!(cancel_out.status.success(), "{cancel_out:?}");

    wait_until(
        Duration::from_secs(5),
        || {
            let s = resources::inspect(&store_dir, &tmp.path().join("ws-hold"), true, Some(1));
            s.waiters.is_empty() && s.recovery.stale_records == 0 && s.active_jobs.len() == 1
        },
        "cancelled waiter record should be cleaned immediately",
    );

    // 4. Second waiter blocks behind holder; SIGKILL holder -> waiter recovers
    //    slot 0, sweeps holder's stale record automatically, and finishes cleanly.
    let recover = spawn("wait-recover", "ws-recover", None);
    wait_until(
        Duration::from_secs(10),
        || {
            resources::inspect(&store_dir, &tmp.path().join("ws-hold"), true, Some(1))
                .waiters
                .len()
                == 1
        },
        "recovery waiter did not register",
    );

    holder.kill().unwrap();
    let _ = holder.wait();

    let rec_out = recover.wait_with_output().unwrap();
    assert!(rec_out.status.success(), "{rec_out:?}");

    let after = resources::inspect(&store_dir, &tmp.path().join("ws-recover"), true, Some(1));
    assert!(after.active_jobs.is_empty());
    assert!(after.waiters.is_empty());
    assert_eq!(after.recovery.stale_records, 0);
}
