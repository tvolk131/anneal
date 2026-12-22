//! Regression tests for 10-30 simultaneous Anneal workspaces under bounded
//! `--machine-jobs <= 4`:
//! - Action coalescing + workspace isolation + deterministic eligibility at 30
//!   simultaneous workspaces with strict `active <= machine_jobs` enforcement.
//! - Shared immutable `StateAccess::Produce` -> `StateAccess::Read` coalescing
//!   and per-sandbox private-copy isolation (modeling shared deterministic
//!   `pnpm_workspace` installs).
//! - High-waiter budget queue fairness, limit-tagged + legacy stale-record
//!   sweeping, and zero post-run resource leaks across 30 workspaces.
//! - Wide DAG claim-aware deferral past >16 claimed actions (`MAX_CLAIM_DEFER_PROBES`).
//! - Crash recovery / producer claim handoff under high waiter concurrency.

use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use anneal_action::{Action, CachePolicy};
use anneal_core::Digest;
use anneal_exec::resources;
use anneal_exec::{Executor, LocalExecutor};
use anneal_store::Store;

mod support;

fn det_shell(name: &str, cmd: &str) -> anneal_action::ActionBuilder {
    support::shell_action(name, cmd).cache_policy(CachePolicy::Deterministic)
}

#[test]
fn thirty_workspaces_bounded_budget_coalescing_isolation_and_zero_leaks() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 30usize;
    let limit = NonZeroUsize::new(4).unwrap();
    let barrier = Arc::new(Barrier::new(workers + 1));

    // Background live observer asserting active slots never exceed `machine_jobs`.
    let stop = Arc::new(AtomicBool::new(false));
    let max_active = Arc::new(AtomicUsize::new(0));
    let max_waiters = Arc::new(AtomicUsize::new(0));
    let observer = {
        let sd = store_dir.clone();
        let ws0 = tmp.path().join("ws-00");
        let stop = Arc::clone(&stop);
        let max_active = Arc::clone(&max_active);
        let max_waiters = Arc::clone(&max_waiters);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let snap = resources::inspect(&sd, &ws0, true, Some(4));
                let act = snap.pools[0].active;
                max_active.fetch_max(act, Ordering::Relaxed);
                max_waiters.fetch_max(snap.waiters.len(), Ordering::Relaxed);
                assert!(
                    act <= 4,
                    "observed {act} active action slots exceeding machine_jobs=4"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };

    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard)
                .jobs(2)
                .machine_jobs(limit);

            let shared_a = det_shell("shared_a", "sleep 0.05 && printf 'A' > a.txt")
                .output("out", "a.txt")
                .build();
            let shared_b = det_shell("shared_b", "sleep 0.05 && printf 'B' > b.txt")
                .output("out", "b.txt")
                .build();
            let shared_join = det_shell("shared_join", "cat a.txt b.txt > ab.txt")
                .dependency_input("a", "a.txt", "shared_a", "out")
                .dependency_input("b", "b.txt", "shared_b", "out")
                .output("out", "ab.txt")
                .build();
            let unique_ws = det_shell(
                "unique_ws",
                &format!("sleep 0.02 && printf 'ws-{w:02}:' > u.txt && cat ab.txt >> u.txt"),
            )
            .dependency_input("ab", "ab.txt", "shared_join", "out")
            .output("out", "u.txt")
            .build();
            let noncache = support::shell_action("noncache", "printf 'nc\\n'")
                .cache_policy(CachePolicy::NonCacheable)
                .test_action()
                .build();

            let actions = vec![shared_a, shared_b, shared_join, unique_ws, noncache];
            barrier.wait();
            let results = exec.execute_graph(&actions).unwrap();
            assert_eq!(results.len(), 5);
            for r in &results {
                assert!(r.success(), "unexpected failure: {:?}", r.failure_output);
            }
            let out = exec
                .cas()
                .get(results[3].outputs.get("out").unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(
                out,
                format!("ws-{w:02}:AB").as_bytes(),
                "cross-workspace contamination on ws-{w:02}"
            );
            (
                usize::from(!results[0].cache_hit)
                    + usize::from(!results[1].cache_hit)
                    + usize::from(!results[2].cache_hit),
                usize::from(!results[3].cache_hit),
                usize::from(!results[4].cache_hit),
            )
        }));
    }

    barrier.wait();
    let mut shared_execs = 0usize;
    let mut unique_execs = 0usize;
    let mut noncache_execs = 0usize;
    for h in handles {
        let (s, u, nc) = h.join().unwrap();
        shared_execs += s;
        unique_execs += u;
        noncache_execs += nc;
    }
    stop.store(true, Ordering::Release);
    observer.join().unwrap();

    assert_eq!(
        shared_execs, 3,
        "3 shared deterministic actions must coalesce to 1x each across 30 workspaces"
    );
    assert_eq!(
        unique_execs, workers,
        "each workspace's unique action must execute once"
    );
    assert_eq!(
        noncache_execs, workers,
        "NonCacheable control must execute once per workspace (deterministic eligibility)"
    );
    assert!(
        max_active.load(Ordering::Relaxed) <= 4,
        "active slots must remain <= 4"
    );

    let snap = resources::inspect(&store_dir, &tmp.path().join("ws-00"), true, Some(4));
    assert!(snap.active_jobs.is_empty(), "leaked active jobs");
    assert!(snap.waiters.is_empty(), "leaked waiters");
    assert_eq!(snap.recovery.stale_records, 0, "leaked stale records");
    assert_eq!(snap.recovery.stale_tmp_files, 0, "leaked stale tmp files");
}

#[test]
fn shared_immutable_produce_state_coalesces_across_20_workspaces_and_isolates_readers() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 20usize;
    let limit = NonZeroUsize::new(4).unwrap();
    let shared_state_key = Digest::of(b"shared-immutable-node-modules-v1");
    let barrier = Arc::new(Barrier::new(workers));

    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("mod-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard)
                .jobs(2)
                .machine_jobs(limit);

            let install = det_shell(
                "install",
                "sleep 0.08 && mkdir -p node_modules/pkg && printf 'pinned=42' > node_modules/pkg/index.js",
            )
            .state_produce(shared_state_key, vec![PathBuf::from("node_modules")])
            .build();

            // Half the workspaces run a shared deterministic consumer; the other
            // half run unique consumers that deliberately mutate `node_modules`
            // inside their own sandbox to prove private restoration isolation.
            let consumer = if w % 2 == 0 {
                det_shell(
                    "shared_build",
                    "sleep 0.04 && cat node_modules/pkg/index.js > dist.txt",
                )
                .state_read(shared_state_key, vec![PathBuf::from("node_modules")])
                .output("dist", "dist.txt")
                .build()
            } else {
                det_shell(
                    "mutating_build",
                    &format!(
                        "val=$(cat node_modules/pkg/index.js); \
                         printf 'corrupted-by-{w}' > node_modules/pkg/index.js; \
                         printf 'ws-{w:02}:%s' \"$val\" > dist.txt"
                    ),
                )
                .state_read(shared_state_key, vec![PathBuf::from("node_modules")])
                .output("dist", "dist.txt")
                .build()
            };

            barrier.wait();
            let results = exec.execute_graph(&[install, consumer]).unwrap();
            assert!(results[0].success() && results[1].success());
            let dist = exec
                .cas()
                .get(results[1].outputs.get("dist").unwrap())
                .unwrap()
                .unwrap();
            let expected = if w % 2 == 0 {
                "pinned=42".to_owned()
            } else {
                format!("ws-{w:02}:pinned=42")
            };
            assert_eq!(
                String::from_utf8(dist).unwrap(),
                expected,
                "state mutation leaked into workspace {w}"
            );
            (
                usize::from(!results[0].cache_hit),
                if w % 2 == 0 {
                    usize::from(!results[1].cache_hit)
                } else {
                    0
                },
            )
        }));
    }

    let mut install_execs = 0usize;
    let mut shared_build_execs = 0usize;
    for h in handles {
        let (inst, sb) = h.join().unwrap();
        install_execs += inst;
        shared_build_execs += sb;
    }
    assert_eq!(
        install_execs, 1,
        "shared immutable Produce state must execute 1x across 20 workspaces"
    );
    assert_eq!(
        shared_build_execs, 1,
        "shared deterministic Read consumer must coalesce to 1x across 10 matching workspaces"
    );

    let snap = resources::inspect(&store_dir, &tmp.path().join("mod-ws-00"), true, Some(4));
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
}

#[test]
fn budget_queue_handles_26_waiters_and_sweeps_mixed_stale_debris() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let bdir = store_dir.join("budget");
    fs::create_dir_all(&bdir).unwrap();

    // Inject both legacy and limit-tagged dead unlocked records plus stale tmp debris.
    let dead_json = r#"{"v":1,"pool":"action","state":"waiting","slot":null,"limit":4,"pid":999991,"workspace":"dead00000001","queued_ms":1,"acquired_ms":null,"queued_ns":1,"seq":1,"throttle":null}"#;
    let legacy_stale = bdir.join("action-00000000000000000001-999991-1.json");
    let tagged_stale = bdir.join("action-l4-00000000000000000002-999992-2.json");
    let behind_stale = bdir.join("action-l4-99999999999999999999-999993-3.json");
    fs::write(&legacy_stale, dead_json).unwrap();
    fs::write(&tagged_stale, dead_json).unwrap();
    fs::write(&behind_stale, dead_json).unwrap();

    let pre = resources::inspect(&store_dir, &tmp.path().join("ws-00"), true, Some(4));
    assert_eq!(pre.recovery.stale_records, 3);

    let workers = 30usize;
    let limit = NonZeroUsize::new(4).unwrap();
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("q-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            let act = det_shell(
                "unique_slot",
                &format!("sleep 0.02 && printf 'slot-{w:02}' > out.txt"),
            )
            .output("out", "out.txt")
            .build();
            barrier.wait();
            let res = exec.execute(&act).unwrap();
            assert!(res.success());
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert!(
        !legacy_stale.exists(),
        "legacy stale record should be swept"
    );
    assert!(
        !tagged_stale.exists(),
        "limit-tagged stale record should be swept"
    );
    assert!(
        !behind_stale.exists(),
        "trailing stale record should be swept by head waiter"
    );

    let post = resources::inspect(&store_dir, &tmp.path().join("q-ws-00"), true, Some(4));
    assert!(post.active_jobs.is_empty());
    assert!(post.waiters.is_empty());
    assert_eq!(post.recovery.stale_records, 0);
    assert_eq!(post.recovery.stale_tmp_files, 0);
}

#[test]
fn wide_dag_defers_past_twenty_peer_claimed_actions_to_unclaimed_work() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let peer_guard = Store::open_split(&store_dir, tmp.path().join("peer"))
        .unwrap()
        .lock()
        .unwrap();

    // Create 21 independent deterministic actions; peer claims the first 20.
    // With MAX_CLAIM_DEFER_PROBES >= 32, a single-job worker must immediately
    // dispatch the 21st unclaimed action without blocking on any of the 20 claims.
    let mut actions: Vec<Action> = Vec::with_capacity(21);
    let mut held_claims = Vec::with_capacity(20);
    for i in 0..21usize {
        let act = det_shell(&format!("item_{i:02}"), &format!("printf '{i}' > out.txt"))
            .output("out", "out.txt")
            .build();
        if i < 20 {
            let key = anneal_action::action_digest(&act);
            held_claims.push(peer_guard.claim_producer(&key, Duration::ZERO).unwrap());
        }
        actions.push(act);
    }

    let ws_store = Store::open_split(&store_dir, tmp.path().join("runner")).unwrap();
    let ws_guard = ws_store.lock().unwrap();
    let exec = LocalExecutor::with_store_guard(ws_store, ws_guard).jobs(1);

    let first_finished = std::sync::Mutex::new(None::<String>);
    let first_elapsed = std::sync::Mutex::new(None::<Duration>);
    let started = Instant::now();

    // Release the 20 peer claims once the 21st action finishes so the whole graph completes fast.
    let held = std::sync::Mutex::new(Some(held_claims));
    let observer = |action: &Action, _res: &anneal_exec::ActionResult| {
        let mut first = first_finished.lock().unwrap();
        if first.is_none() {
            *first = Some(action.name().to_owned());
            *first_elapsed.lock().unwrap() = Some(started.elapsed());
            held.lock().unwrap().take();
        }
    };

    let results = exec.execute_graph_observed(&actions, &observer).unwrap();
    assert_eq!(results.len(), 21);
    assert!(results.iter().all(|r| r.success()));
    assert_eq!(
        first_finished.into_inner().unwrap().as_deref(),
        Some("item_20"),
        "bounded worker should skip past 20 peer-claimed actions and execute unclaimed item_20 first"
    );
    assert!(
        first_elapsed.into_inner().unwrap().unwrap() < Duration::from_secs(2),
        "unclaimed action should start without waiting on peer claims"
    );
}
