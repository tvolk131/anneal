//! Integration tests for cross-worktree duplicate-work coalescing, claim-aware
//! scheduler deferral, state isolation, cache trust, budget fairness, deadlock
//! freedom, and crash recovery.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use anneal_action::{Action, CachePolicy};
use anneal_core::{AxisValues, Configuration, Digest, ExecMode, Platform};
use anneal_exec::resources;
use anneal_exec::{Executor, LocalExecutor, TEST_RESULT_OUTPUT};
use anneal_store::Store;

mod support;

fn det_shell(name: &str, cmd: &str) -> anneal_action::ActionBuilder {
    support::shell_action(name, cmd).cache_policy(CachePolicy::Deterministic)
}

fn config_with_mode(exec_mode: ExecMode) -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            exec_mode,
            ..Default::default()
        },
    )
}

#[test]
fn deterministic_tests_coalesce_while_non_cacheable_and_rerun_bypass_coalescing() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 6usize;
    let limit = NonZeroUsize::new(2).unwrap();

    // 1) Deterministic `is_test()` actions (command_test / split Cargo test-run shape)
    // coalesce to a single execution across 6 concurrent worktrees under a tight budget.
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("det-test-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            let action = det_shell("smoke", "sleep 0.14 && printf 'smoke-pass\\n'")
                .test_action()
                .build();
            barrier.wait();
            let res = exec.execute(&action).unwrap();
            assert!(res.success());
            assert_eq!(res.test_exit_code, Some(0));
            let log = exec
                .cas()
                .get(res.outputs.get(TEST_RESULT_OUTPUT).unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(log, b"smoke-pass\n");
            res.cache_hit
        }));
    }
    let hits = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&hit| hit)
        .count();
    assert_eq!(hits, workers - 1, "expected 1 execution and 5 cache hits");

    // 2) NonCacheable tests MUST NOT coalesce or hit cache.
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("noncache-test-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            let action = support::shell_action("volatile", "sleep 0.04 && printf 'run\\n'")
                .cache_policy(CachePolicy::NonCacheable)
                .test_action()
                .build();
            barrier.wait();
            let res = exec.execute(&action).unwrap();
            assert!(res.success() && res.test_exit_code == Some(0));
            res.cache_hit
        }));
    }
    let noncache_hits = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&hit| hit)
        .count();
    assert_eq!(noncache_hits, 0, "NonCacheable tests must never coalesce");

    // 3) Explicit `rerun_tests()` (--rerun / --failed) MUST bypass cache & claims.
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("rerun-test-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard)
                .machine_jobs(limit)
                .rerun_tests();
            let action = det_shell("smoke", "sleep 0.04 && printf 'smoke-pass\\n'")
                .test_action()
                .build();
            barrier.wait();
            let res = exec.execute(&action).unwrap();
            assert!(res.success() && res.test_exit_code == Some(0));
            res.cache_hit
        }));
    }
    let rerun_hits = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&hit| hit)
        .count();
    assert_eq!(rerun_hits, 0, "rerun_tests() must bypass cache and claims");

    let snap = resources::inspect(
        &store_dir,
        &tmp.path().join("det-test-ws-00"),
        true,
        Some(2),
    );
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
    assert_eq!(snap.recovery.stale_tmp_files, 0);
}

#[test]
fn failing_deterministic_tests_coalesce_identicals_without_cross_workspace_contamination() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 6usize;
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);

    // Workers 0..4 share defect A (exit 7); workers 4..6 share defect B (exit 9).
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("fail-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let (group, cmd, expected_code, marker, forbidden) = if w < 4 {
            (
                'A',
                "sleep 0.12 && echo 'DEFECT_A_MARKER' >&2 && exit 7",
                7,
                "DEFECT_A_MARKER",
                "DEFECT_B_MARKER",
            )
        } else {
            (
                'B',
                "sleep 0.12 && echo 'DEFECT_B_MARKER' >&2 && exit 9",
                9,
                "DEFECT_B_MARKER",
                "DEFECT_A_MARKER",
            )
        };
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard);
            let action = det_shell("check", cmd).test_action().build();
            barrier.wait();
            let res = exec.execute(&action).unwrap();
            assert!(
                res.success(),
                "test actions encode failure in test_exit_code"
            );
            assert_eq!(res.test_exit_code, Some(expected_code));
            let log = String::from_utf8(
                exec.cas()
                    .get(res.outputs.get(TEST_RESULT_OUTPUT).unwrap())
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert!(log.contains(marker), "missing expected marker: {log}");
            assert!(
                !log.contains(forbidden),
                "cross-workspace contamination: {log}"
            );
            (group, res.cache_hit)
        }));
    }

    let mut exec_a = 0usize;
    let mut exec_b = 0usize;
    for h in handles {
        let (group, hit) = h.join().unwrap();
        if !hit {
            if group == 'A' {
                exec_a += 1;
            } else {
                exec_b += 1;
            }
        }
    }
    assert_eq!(exec_a, 1, "group A failing test should coalesce to 1 run");
    assert_eq!(exec_b, 1, "group B failing test should coalesce to 1 run");
}

#[test]
fn incremental_mutate_actions_coalesce_while_preserving_warm_isolation_and_hermetic_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 4usize;
    let barrier = Arc::new(Barrier::new(workers));

    let make_inc_action = |state_key: Digest| {
        det_shell(
            "cargo-like-build",
            "sleep 0.14 && mkdir -p target && echo warm > target/stamp && printf 'built-v1\\n' > out.bin",
        )
        .configured(config_with_mode(ExecMode::Incremental), Vec::new())
        .state_mutate(state_key, vec![PathBuf::from("target")])
        .output("bin", "out.bin")
        .build()
    };

    // 1) 4 concurrent incremental worktrees coalesce to 1 execution; only the
    // single producer writes to its own private local_root/warm/ tree.
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("inc-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let state_key = Digest::of(format!("inc-state-{w}").as_bytes());
        let action = make_inc_action(state_key);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard);
            barrier.wait();
            let res = exec.execute(&action).unwrap();
            assert!(res.success());
            assert_eq!(res.outputs.get("bin"), Some(&Digest::of(b"built-v1\n")));
            assert!(
                res.provenance.as_ref().is_some_and(|p| p.warm_state),
                "incremental run records warm_state provenance"
            );
            let warm_populated = exec.store().warm_dir(&state_key).exists();
            (res.cache_hit, warm_populated)
        }));
    }

    let mut executed = 0usize;
    let mut warm_dirs = 0usize;
    for h in handles {
        let (hit, has_warm) = h.join().unwrap();
        if !hit {
            executed += 1;
        }
        if has_warm {
            warm_dirs += 1;
        }
    }
    assert_eq!(executed, 1, "incremental Mutate actions must coalesce to 1");
    assert_eq!(
        warm_dirs, 1,
        "only the single producer populates its warm dir"
    );

    // 2) Concurrent Incremental + two Hermetic worktrees on the SAME action_digest:
    // Incremental finishes FIRST and publishes `warm_state = true`. The two
    // Hermetic peers MUST NOT accept `warm_state = true`, MUST NOT wake
    // prematurely on Incremental's publication, and MUST coalesce with each
    // other to exactly 1 Hermetic execution (`warm_state == false`).
    let store_dir2 = tmp.path().join("store-mixed");
    let shared_cmd = "mkdir -p target && sleep 0.06 && printf 'dual-mode-v1\\n' > out.bin";
    let slow_hermetic_cmd = shared_cmd; // Identical command -> identical action_digest!
    let inc_action = det_shell("dual", shared_cmd)
        .configured(config_with_mode(ExecMode::Incremental), Vec::new())
        .state_mutate(Digest::of(b"dual-warm"), vec![PathBuf::from("target")])
        .output("bin", "out.bin")
        .build();
    let herm_action = det_shell("dual", slow_hermetic_cmd)
        .configured(config_with_mode(ExecMode::Hermetic), Vec::new())
        .output("bin", "out.bin")
        .build();
    assert_eq!(
        anneal_action::action_digest(&inc_action),
        anneal_action::action_digest(&herm_action),
        "Mutate state is excluded from action_digest"
    );

    // Pre-populate with Incremental (`warm_state = true`) first, then race 2 Hermetic peers.
    {
        let store = Store::open_split(&store_dir2, tmp.path().join("dual-inc")).unwrap();
        let guard = store.lock().unwrap();
        let exec = LocalExecutor::with_store_guard(store, guard);
        let res = exec.execute(&inc_action).unwrap();
        assert!(res.success() && !res.cache_hit);
        assert!(res.provenance.as_ref().unwrap().warm_state);
    }

    let barrier = Arc::new(Barrier::new(2));
    let mut herm_handles = Vec::new();
    for i in 0..2 {
        let sd = store_dir2.clone();
        let ws = tmp.path().join(format!("dual-herm-{i}"));
        let barrier = Arc::clone(&barrier);
        let action = herm_action.clone();
        herm_handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard);
            barrier.wait();
            let res = exec.execute(&action).unwrap();
            assert!(res.success());
            assert_eq!(res.outputs.get("bin"), Some(&Digest::of(b"dual-mode-v1\n")));
            assert!(
                !res.provenance.as_ref().unwrap().warm_state,
                "Hermetic must never accept warm_state = true"
            );
            res.cache_hit
        }));
    }
    let herm_hits = herm_handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&hit| hit)
        .count();
    assert_eq!(
        herm_hits, 1,
        "two Hermetic peers must coalesce even over a preexisting warm_state entry"
    );

    // 3) Hermetic must NOT block waiting behind a slow concurrent Incremental peer.
    let store_dir3 = tmp.path().join("store-no-block");
    let key = anneal_action::action_digest(&herm_action);
    let inc_hold_guard = Store::open_split(&store_dir3, tmp.path().join("inc-holder"))
        .unwrap()
        .lock()
        .unwrap();
    // Hold the Incremental mutate claim key (simulating a long-running Incremental build).
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(b"anneal-claim-mutate-v1\0");
    buf.extend_from_slice(key.as_bytes());
    let mutate_key = Digest::of(&buf);
    let _inc_claim = inc_hold_guard
        .claim_producer(&mutate_key, Duration::ZERO)
        .unwrap();

    let herm_store = Store::open_split(&store_dir3, tmp.path().join("herm-runner")).unwrap();
    let herm_guard = herm_store.lock().unwrap();
    let herm_exec = LocalExecutor::with_store_guard(herm_store, herm_guard);
    let started = Instant::now();
    let res = herm_exec.execute(&herm_action).unwrap();
    let elapsed = started.elapsed();
    assert!(res.success() && !res.cache_hit);
    assert!(
        elapsed < Duration::from_secs(3),
        "Hermetic blocked behind Incremental claim: {elapsed:?}"
    );
}

#[test]
fn phase_separated_produce_and_read_states_coalesce_when_shared_and_parallelize_when_sharded() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 4usize;

    // 1) Workspace-sharded Produce actions (distinct `owner.key` per checkout,
    // identical `action_digest` — same contract as `pnpm_workspace install`):
    // MUST run in parallel without falsely serializing behind one another.
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("sharded-prod-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let owner_key = Digest::of(format!("checkout-sharded-{w}").as_bytes());
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard);
            let produce = det_shell("install", "sleep 0.22 && mkdir -p mods && echo ok > mods/m")
                .state_produce(owner_key, vec![PathBuf::from("mods")])
                .build();
            barrier.wait();
            let res = exec.execute(&produce).unwrap();
            assert!(res.success());
            res.cache_hit
        }));
    }
    let started = Instant::now();
    let mut sharded_execs = 0usize;
    for h in handles {
        if !h.join().unwrap() {
            sharded_execs += 1;
        }
    }
    let sharded_wall = started.elapsed();
    assert_eq!(
        sharded_execs, workers,
        "each sharded owner.key must produce"
    );
    assert!(
        sharded_wall < Duration::from_millis(700),
        "workspace-sharded Produce actions serialized instead of running in parallel ({sharded_wall:?})"
    );

    // 2) Shared Produce + Read build + Read deterministic test (same `owner.key`):
    // ALL three stages coalesce to 1 execution across 4 concurrent worktrees!
    let shared_state_key = Digest::of(b"shared-phase-sep-state-v1");
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("shared-state-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard);
            let produce = det_shell(
                "produce-shared",
                "sleep 0.12 && mkdir -p env && printf 'shared-dep\\n' > env/dep.txt",
            )
            .state_produce(shared_state_key, vec![PathBuf::from("env")])
            .build();
            let read_build = det_shell("read-build", "sleep 0.08 && cat env/dep.txt > built.txt")
                .state_read(shared_state_key, vec![PathBuf::from("env")])
                .output("built", "built.txt")
                .build();
            let read_test = det_shell("read-test", "sleep 0.08 && cat env/dep.txt")
                .state_read(shared_state_key, vec![PathBuf::from("env")])
                .test_action()
                .build();
            barrier.wait();
            let results = exec
                .execute_graph(&[produce, read_build, read_test])
                .unwrap();
            assert_eq!(results.len(), 3);
            assert!(results.iter().all(|r| r.success()));
            assert_eq!(
                results[1].outputs.get("built"),
                Some(&Digest::of(b"shared-dep\n"))
            );
            assert_eq!(results[2].test_exit_code, Some(0));
            let test_log = exec
                .cas()
                .get(results[2].outputs.get(TEST_RESULT_OUTPUT).unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(test_log, b"shared-dep\n");
            [
                !results[0].cache_hit,
                !results[1].cache_hit,
                !results[2].cache_hit,
            ]
        }));
    }

    let mut stage_execs = [0usize; 3];
    for h in handles {
        let flags = h.join().unwrap();
        for i in 0..3 {
            stage_execs[i] += usize::from(flags[i]);
        }
    }
    assert_eq!(
        stage_execs,
        [1, 1, 1],
        "shared Produce, Read build, and Read deterministic test must each execute once"
    );
}

#[test]
fn claim_aware_scheduler_spreads_unequal_priority_dag_across_bounded_worktrees() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 4usize;
    let barrier = Arc::new(Barrier::new(workers));
    let (done, completed) = std::sync::mpsc::channel();

    // The deep chain outranks all three independent ready actions.
    let make_dag = || -> Vec<Action> {
        let deep_root = det_shell("deep_root", "printf 'root\\n' > root.txt")
            .output("out", "root.txt")
            .build();
        let deep_mid = det_shell(
            "deep_mid",
            "cat root.txt > mid.txt && printf 'mid\\n' >> mid.txt",
        )
        .dependency_input("r", "root.txt", "deep_root", "out")
        .output("out", "mid.txt")
        .build();
        let deep_leaf = det_shell(
            "deep_leaf",
            "cat mid.txt > leaf.txt && printf 'leaf\\n' >> leaf.txt",
        )
        .dependency_input("m", "mid.txt", "deep_mid", "out")
        .output("out", "leaf.txt")
        .build();
        let mut actions = vec![deep_root, deep_mid, deep_leaf];
        for i in 0..3 {
            actions.push(
                det_shell(
                    &format!("side_{i}"),
                    &format!("printf 'side-{i}\\n' > s.txt"),
                )
                .output("out", "s.txt")
                .build(),
            );
        }
        actions
    };

    // Model a peer that already owns the highest-priority action. If every
    // worker probes before the first claim is acquired there is no work to
    // defer yet, so simultaneous launches alone cannot test this property.
    let peer = Store::open_split(&store_dir, tmp.path().join("peer")).unwrap();
    let guard = peer.lock().unwrap();
    let key = anneal_action::action_digest(&make_dag()[0]);
    let claim = guard.claim_producer(&key, Duration::ZERO).unwrap();

    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("defer-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let done = done.clone();
        let actions = make_dag();
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard)
                .jobs(1)
                .machine_jobs(NonZeroUsize::new(4).unwrap());
            barrier.wait();
            let res = exec
                .execute_graph_observed(&actions, &|action, r| {
                    if !r.cache_hit {
                        done.send(action.name().to_owned()).unwrap();
                    }
                })
                .unwrap();
            assert!(res.iter().all(|r| r.success()));
            assert_eq!(
                res[2].outputs.get("out"),
                Some(&Digest::of(b"root\nmid\nleaf\n"))
            );
            res.iter().filter(|r| !r.cache_hit).count()
        }));
    }

    drop(done);
    let first = completed.recv_timeout(Duration::from_secs(15));
    drop(claim);
    let total_execs: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    let first = first.expect("no ready work completed while the deep root was claimed");
    assert!(first.starts_with("side_"), "first action was {first}");
    assert_eq!(total_execs, 6, "each DAG action must execute exactly once");
}

#[test]
fn crash_recovery_hands_off_deterministic_test_and_mutate_claims_without_leaks() {
    const WORKER_ENV: &str = "ANNEAL_NEXT_PARALLEL_CRASH_WORKER";
    if let Ok(mode) = std::env::var(WORKER_ENV) {
        let id = std::process::id();
        let root = std::env::current_dir().unwrap();
        let store =
            Store::open_split(root.join("shared"), root.join(format!("local-{id}"))).unwrap();
        let guard = store.lock().unwrap();
        let exec = LocalExecutor::with_store_guard(store, guard)
            .machine_jobs(NonZeroUsize::new(2).unwrap());
        let action = match mode.as_str() {
            "test" => det_shell("crash-test", "sleep 0.08 && printf 'recovered-test\\n'")
                .test_action()
                .build(),
            "mutate" => det_shell(
                "crash-mutate",
                "sleep 0.08 && mkdir -p target && echo ok > target/ok && printf 'recovered-mutate\\n' > out.txt",
            )
            .configured(config_with_mode(ExecMode::Incremental), Vec::new())
            .state_mutate(Digest::of(format!("k-{id}").as_bytes()), vec![PathBuf::from("target")])
            .output("out", "out.txt")
            .build(),
            other => panic!("unexpected mode {other}"),
        };
        let res = exec.execute(&action).unwrap();
        assert!(res.success(), "{res:?}");
        if mode == "test" {
            assert_eq!(res.test_exit_code, Some(0));
            let bytes = exec
                .cas()
                .get(res.outputs.get(TEST_RESULT_OUTPUT).unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(bytes, b"recovered-test\n");
        } else {
            assert_eq!(
                res.outputs.get("out"),
                Some(&Digest::of(b"recovered-mutate\n"))
            );
        }
        if !res.cache_hit {
            println!("EXECUTED:{mode}");
        }
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let spawn_worker = |mode: &str, crash_after: Option<&str>| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.current_dir(tmp.path())
            .args([
                "--exact",
                "crash_recovery_hands_off_deterministic_test_and_mutate_claims_without_leaks",
                "--nocapture",
            ])
            .env(WORKER_ENV, mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(point) = crash_after {
            cmd.env("ANNEAL_CRASH_AFTER", point);
        }
        cmd
    };

    for mode in ["test", "mutate"] {
        // 1) Crash mid-publication right before persisting the action record.
        let crashed = spawn_worker(mode, Some("action-insert")).output().unwrap();
        assert!(!crashed.status.success(), "expected crash injection");

        // 2) 4 concurrent processes race immediately: exactly 1 executes, 3 hit.
        let children: Vec<_> = (0..4)
            .map(|_| spawn_worker(mode, None).spawn().unwrap())
            .collect();
        let mut executed = 0usize;
        for child in children {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let stdout = String::from_utf8(out.stdout).unwrap();
            executed += stdout.matches(&format!("EXECUTED:{mode}")).count();
        }
        assert_eq!(
            executed, 1,
            "expected exactly 1 recovery execution for {mode}, got {executed}"
        );
    }

    let snap = resources::inspect(
        &tmp.path().join("shared"),
        &tmp.path().join("observer"),
        true,
        Some(2),
    );
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
    assert_eq!(snap.recovery.stale_tmp_files, 0);
}

#[test]
fn tight_machine_jobs_one_avoids_deadlock_with_same_workspace_duplicates_and_mixed_states() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 4usize;
    let limit = NonZeroUsize::new(1).unwrap();
    let barrier = Arc::new(Barrier::new(workers));
    let shared_state = Digest::of(b"tight-budget-shared-state");

    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("tight-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard)
                .jobs(4)
                .machine_jobs(limit);
            let produce = det_shell("prod", "mkdir -p st && printf 's\\n' > st/v")
                .state_produce(shared_state, vec![PathBuf::from("st")])
                .build();
            // Two duplicate identical test actions inside the same workspace +
            // one shared incremental Mutate action + one unique action.
            let dup_a = det_shell("dup_a", "sleep 0.03 && cat st/v")
                .state_read(shared_state, vec![PathBuf::from("st")])
                .test_action()
                .build();
            let dup_b = det_shell("dup_b", "sleep 0.03 && cat st/v")
                .state_read(shared_state, vec![PathBuf::from("st")])
                .test_action()
                .build();
            let inc = det_shell(
                "inc",
                "sleep 0.03 && mkdir -p target && printf 'inc\\n' > out.txt",
            )
            .configured(config_with_mode(ExecMode::Incremental), Vec::new())
            .state_mutate(
                Digest::of(format!("mut-{w}").as_bytes()),
                vec![PathBuf::from("target")],
            )
            .output("out", "out.txt")
            .build();
            let unique = det_shell(
                &format!("uniq_{w}"),
                &format!("sleep 0.02 && printf 'u-{w}\\n' > u.txt"),
            )
            .output("out", "u.txt")
            .build();

            barrier.wait();
            let results = exec
                .execute_graph(&[produce, dup_a, dup_b, inc, unique])
                .unwrap();
            assert_eq!(results.len(), 5);
            assert!(results.iter().all(|r| r.success()));
            assert_eq!(results[1].test_exit_code, Some(0));
            assert_eq!(results[2].test_exit_code, Some(0));
            assert_eq!(results[3].outputs.get("out"), Some(&Digest::of(b"inc\n")));
            assert_eq!(
                results[4].outputs.get("out"),
                Some(&Digest::of(format!("u-{w}\n").as_bytes()))
            );
            results.iter().filter(|r| !r.cache_hit).count()
        }));
    }

    let total_execs: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    // 1 produce + 1 dup test (coalesced across 2 labels × 4 workspaces!) + 1 inc + 4 unique = 7
    assert_eq!(
        total_execs, 7,
        "expected exact coalescing under machine_jobs=1"
    );

    let snap = resources::inspect(&store_dir, &tmp.path().join("tight-ws-00"), true, Some(1));
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
    assert_eq!(snap.recovery.stale_tmp_files, 0);
}
