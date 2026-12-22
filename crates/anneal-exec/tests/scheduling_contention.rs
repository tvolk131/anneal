//! Targeted multi-worktree contention tests for shared scheduling:
//! duplicate-work coalescing across 20 concurrent worktrees, budget cap
//! enforcement, and FIFO fairness for actions exceeding the stall window.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use anneal_action::{Action, CachePolicy};
use anneal_core::Digest;
use anneal_exec::resources;
use anneal_exec::{Executor, LocalExecutor};
use anneal_store::Store;

mod support;

fn deterministic_shell(name: &str, cmd: &str) -> Action {
    support::shell_action(name, cmd)
        .cache_policy(CachePolicy::Deterministic)
        .output("out", "out.txt")
        .build()
}

#[test]
fn twenty_concurrent_worktrees_coalesce_shared_cold_action_with_single_execution() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 20usize;
    let limit = NonZeroUsize::new(4).unwrap();
    let barrier = Arc::new(Barrier::new(workers));

    let payload = "shared-cold-deterministic-payload\n";
    let expected_digest = Digest::of(payload.as_bytes());
    let cmd = "sleep 0.12 && printf 'shared-cold-deterministic-payload\\n' > out.txt";

    let mut handles = Vec::with_capacity(workers);
    for i in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("ws-{i:02}"));
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            let action = deterministic_shell("shared", cmd);
            barrier.wait();
            let res = exec.execute(&action).unwrap();
            let finished = Instant::now();
            (res, finished)
        }));
    }

    let mut executed = 0usize;
    let mut cached = 0usize;
    let mut finishes = Vec::with_capacity(workers);
    for h in handles {
        let (res, finished) = h.join().unwrap();
        assert!(res.success(), "worker failed: {res:?}");
        assert_eq!(res.outputs.get("out"), Some(&expected_digest));
        if res.cache_hit {
            cached += 1;
        } else {
            executed += 1;
        }
        finishes.push(finished);
    }

    assert_eq!(executed, 1, "expected exactly 1 cold execution");
    assert_eq!(cached, workers - 1, "expected 19 peer cache hits");

    let spread = finishes
        .iter()
        .max()
        .unwrap()
        .saturating_duration_since(*finishes.iter().min().unwrap());
    assert!(
        spread < Duration::from_millis(400),
        "peer wakeup cascade spread too wide: {spread:?}"
    );

    let snap = resources::inspect(&store_dir, &tmp.path().join("ws-00"), true, Some(4));
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
}

#[test]
fn contended_worktrees_enforce_budget_cap_and_preserve_long_action_fifo() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 10usize;
    let limit = NonZeroUsize::new(2).unwrap();

    let order = Arc::new(Mutex::new(Vec::<usize>::new()));
    let max_active_seen = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(workers);

    for i in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("ws-{i:02}"));
        let order_tx = Arc::clone(&order);
        let max_active_tx = Arc::clone(&max_active_seen);
        let expected_text = format!("worker-{i:02}\n");
        let expected_digest = Digest::of(expected_text.as_bytes());
        let cmd = format!("sleep 0.16 && printf 'worker-{i:02}\\n' > out.txt");

        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            let res = exec.execute(&deterministic_shell("work", &cmd)).unwrap();
            assert!(res.success());
            assert!(!res.cache_hit);
            assert_eq!(res.outputs.get("out"), Some(&expected_digest));
            order_tx.lock().unwrap().push(i);
            let snap = resources::inspect(&sd, &ws, true, Some(2));
            max_active_tx.fetch_max(snap.pools[0].active, Ordering::SeqCst);
        }));

        // Wait until this worker is visible as either active or waiting so
        // registration order strictly matches worker index 0..workers.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = resources::inspect(&store_dir, &tmp.path().join("ws-00"), true, Some(2));
            max_active_seen.fetch_max(snap.pools[0].active, Ordering::SeqCst);
            let registered = snap.active_jobs.len() + snap.waiters.len();
            let completed = order.lock().unwrap().len();
            if registered + completed > i {
                break;
            }
            assert!(Instant::now() < deadline, "worker {i} did not register");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    for h in handles {
        h.join().unwrap();
    }

    assert!(
        max_active_seen.load(Ordering::SeqCst) <= 2,
        "observed active slots exceeded machine_jobs=2: {}",
        max_active_seen.load(Ordering::SeqCst)
    );

    // With 2 equal-duration slots, each worker i may finish at most 1 slot
    // after worker i+1 (the pair sharing the same wave), never jumping waves.
    let finished = order.lock().unwrap().clone();
    assert_eq!(finished.len(), workers);
    for (rank, &worker_id) in finished.iter().enumerate() {
        assert!(
            rank <= worker_id + 1,
            "FIFO wave jump detected: worker {worker_id} finished at rank {rank} ({finished:?})"
        );
    }

    let snap = resources::inspect(&store_dir, &tmp.path().join("ws-00"), true, Some(2));
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
}
