//! Offline multi-agent field productivity integration tests:
//! - Simultaneous mixed edits, early-cutoff reuse, peer handoff, failure/fix isolation,
//!   and resource-leak hygiene across split workspaces sharing one store.
//! - Wide shared cold DAG scheduling under bounded per-workspace `--jobs` and
//!   shared `--machine-jobs` (regression guard against equal-priority lockstep convoys).
//! - High fan-out multi-thread workspaces under tight machine-wide budgets.

use std::num::NonZeroUsize;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use anneal_action::{Action, CachePolicy};
use anneal_core::Digest;
use anneal_exec::resources;
use anneal_exec::LocalExecutor;
use anneal_store::Store;

mod support;

fn det_shell(name: &str, cmd: &str) -> anneal_action::ActionBuilder {
    support::shell_action(name, cmd).cache_policy(CachePolicy::Deterministic)
}

#[test]
fn wide_shared_dag_with_single_job_per_worktree_avoids_serial_convoy() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 4usize;
    let modules = 8usize;
    let limit = NonZeroUsize::new(4).unwrap();
    let barrier = Arc::new(Barrier::new(workers));
    let cold_module_finishes = Arc::new(Mutex::new(Vec::<Instant>::new()));

    let build_graph = || -> (Vec<Action>, Digest) {
        let mut actions = Vec::with_capacity(modules + 1);
        let mut expected = String::new();
        for m in 0..modules {
            let line = format!("MOD-{m:02}\n");
            expected.push_str(&line);
            let cmd = format!("sleep 0.16 && printf 'MOD-{m:02}\\n' > mod_{m:02}.out");
            actions.push(
                det_shell(&format!("mod_{m:02}"), &cmd)
                    .output("out", format!("mod_{m:02}.out"))
                    .build(),
            );
        }
        let mut bundle = det_shell("bundle", "LC_ALL=C sort mod_*.out > bundle.txt")
            .output("bundle", "bundle.txt");
        for m in 0..modules {
            bundle = bundle.dependency_input(
                format!("m{m:02}"),
                format!("mod_{m:02}.out"),
                format!("mod_{m:02}"),
                "out",
            );
        }
        actions.push(bundle.build());
        (actions, Digest::of(expected.as_bytes()))
    };

    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let finishes = Arc::clone(&cold_module_finishes);
        let (actions, expected_digest) = build_graph();
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard)
                .jobs(1)
                .machine_jobs(limit);
            barrier.wait();
            let results = exec
                .execute_graph_observed(&actions, &|action, res| {
                    if !res.cache_hit && action.name().starts_with("mod_") {
                        finishes.lock().unwrap().push(Instant::now());
                    }
                })
                .unwrap();
            assert_eq!(results.len(), modules + 1);
            assert!(results.iter().all(|r| r.success()));
            assert_eq!(
                results.last().unwrap().outputs.get("bundle"),
                Some(&expected_digest)
            );
            let executed = results.iter().filter(|r| !r.cache_hit).count();
            let hits = results.iter().filter(|r| r.cache_hit).count();
            (executed, hits)
        }));
    }

    let mut total_executed = 0usize;
    let mut total_hits = 0usize;
    for h in handles {
        let (exec_n, hit_n) = h.join().unwrap();
        total_executed += exec_n;
        total_hits += hit_n;
    }

    assert_eq!(
        total_executed,
        modules + 1,
        "shared cold DAG must coalesce every module and bundle to 1 execution"
    );
    assert_eq!(total_hits, (workers - 1) * (modules + 1));

    // In a lockstep serial convoy of 160ms modules, consecutive cold module
    // completions are always >= 160ms apart. Genuine cross-worktree overlap
    // produces multiple cold module completions within a tight window.
    let mut ts = cold_module_finishes.lock().unwrap().clone();
    ts.sort();
    assert_eq!(ts.len(), modules);
    let min_gap = ts
        .windows(2)
        .map(|w| w[1].saturating_duration_since(w[0]))
        .min()
        .unwrap();
    assert!(
        min_gap < Duration::from_millis(120),
        "cold modules did not overlap across worktrees (min completion gap={min_gap:?})"
    );

    let snap = resources::inspect(&store_dir, &tmp.path().join("ws-00"), true, Some(4));
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
    assert_eq!(snap.recovery.stale_tmp_files, 0);
}

#[test]
fn concurrent_mixed_edits_failure_isolation_and_peer_reuse_across_split_workspaces() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workers = 6usize;
    let limit = NonZeroUsize::new(3).unwrap();

    // Helper: 3-stage pipeline:
    //   config -> backend (emits contract.txt + bin.txt) -> frontend (consumes contract.txt)
    // Editing only `bin_tag` keeps `contract.txt` identical, testing early-cutoff on `frontend`.
    let make_pipeline = |api_ver: u32, bin_tag: &str, fail_marker: Option<&str>| -> Vec<Action> {
        let cfg = det_shell("config", &format!("printf 'v={api_ver}\\n' > app.json"))
            .output("cfg", "app.json")
            .build();
        let backend_cmd = if let Some(marker) = fail_marker {
            format!("echo 'FAIL:{marker}' >&2; exit 1")
        } else {
            format!(
                    "printf 'schema=1\\n' > contract.txt && printf 'bin:{bin_tag}:%s\\n' \"$(cat app.json)\" > bin.txt"
                )
        };
        let backend = det_shell("backend", &backend_cmd)
            .dependency_input("cfg", "app.json", "config", "cfg")
            .output("contract", "contract.txt")
            .output("bin", "bin.txt")
            .build();
        let frontend = det_shell(
            "frontend",
            "printf 'web:%s:%s\\n' \"$(cat app.json)\" \"$(cat contract.txt)\" > web.txt",
        )
        .dependency_input("cfg", "app.json", "config", "cfg")
        .dependency_input("contract", "contract.txt", "backend", "contract")
        .output("web", "web.txt")
        .build();
        vec![cfg, backend, frontend]
    };

    // Phase 1: Simultaneous cold onboard on baseline (api_ver=1, bin_tag="base")
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::new();
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let actions = make_pipeline(1, "base", None);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            barrier.wait();
            let res = exec.execute_graph(&actions).unwrap();
            assert!(res.iter().all(|r| r.success()));
            res.iter().filter(|r| !r.cache_hit).count()
        }));
    }
    let cold_execs: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(
        cold_execs, 3,
        "cold baseline should execute each stage once"
    );

    // Phase 2: Simultaneous mixed edits + failure injection:
    //   w=0,1: early-cutoff bin_tag edit (frontend MUST hit cache!)
    //   w=2,3: fresh api_ver edit (102, 103)
    //   w=4,5: injected backend failure with unique markers (frontend MUST skip, peers unaffected!)
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::new();
    for w in 0..workers {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let actions = match w {
            0 | 1 => make_pipeline(1, &format!("tag-{w}"), None),
            2 | 3 => make_pipeline(100 + w as u32, "base", None),
            _ => make_pipeline(1, "base", Some(&format!("ws-err-{w}"))),
        };
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            barrier.wait();
            let res = exec.execute_graph(&actions).unwrap();
            match w {
                0 | 1 => {
                    assert!(res.iter().all(|r| r.success()));
                    assert!(res[0].cache_hit, "config unchanged");
                    assert!(!res[1].cache_hit, "backend edited");
                    assert!(res[2].cache_hit, "frontend must hit via early-cutoff");
                }
                2 | 3 => {
                    assert!(res.iter().all(|r| r.success()));
                    let expected_bin = Digest::of(format!("bin:base:v={}\n", 100 + w).as_bytes());
                    assert_eq!(res[1].outputs.get("bin"), Some(&expected_bin));
                }
                _ => {
                    assert!(res[0].success());
                    assert!(!res[1].success());
                    let err_out = res[1].failure_output.as_deref().unwrap_or("");
                    assert!(err_out.contains(&format!("FAIL:ws-err-{w}")), "{err_out}");
                    let other = if w == 4 { "ws-err-5" } else { "ws-err-4" };
                    assert!(
                        !err_out.contains(other),
                        "cross-workspace contamination: {err_out}"
                    );
                    assert_eq!(res[2].skipped_dependency.as_deref(), Some("backend"));
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Phase 3: Failing workspaces adopt passing peers' states (w=4 -> w=2, w=5 -> w=3) -> 100% cache hit!
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (w, peer_ver) in [(4usize, 102u32), (5usize, 103u32)] {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let actions = make_pipeline(peer_ver, "base", None);
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(limit);
            barrier.wait();
            let res = exec.execute_graph(&actions).unwrap();
            assert!(res.iter().all(|r| r.success() && r.cache_hit));
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let snap = resources::inspect(&store_dir, &tmp.path().join("ws-00"), true, Some(3));
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
    assert_eq!(snap.recovery.stale_tmp_files, 0);
}

#[test]
fn multi_thread_workspaces_under_tight_machine_budget_complete_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let workspaces = 4usize;
    let actions_per_ws = 6usize;
    let limit = NonZeroUsize::new(2).unwrap();
    let barrier = Arc::new(Barrier::new(workspaces));

    let mut handles = Vec::with_capacity(workspaces);
    for w in 0..workspaces {
        let sd = store_dir.clone();
        let ws = tmp.path().join(format!("fanout-ws-{w:02}"));
        let barrier = Arc::clone(&barrier);
        let actions: Vec<Action> = (0..actions_per_ws)
            .map(|a| {
                let text = format!("ws{w}-act{a}\n");
                det_shell(
                    &format!("act_{w}_{a}"),
                    &format!("sleep 0.02 && printf '{text}' > out.txt"),
                )
                .output("out", "out.txt")
                .build()
            })
            .collect();
        handles.push(std::thread::spawn(move || {
            let store = Store::open_split(&sd, &ws).unwrap();
            let guard = store.lock().unwrap();
            // Each workspace spawns 6 internal worker threads while machine_jobs=2.
            let exec = LocalExecutor::with_store_guard(store, guard)
                .jobs(actions_per_ws)
                .machine_jobs(limit);
            barrier.wait();
            let res = exec.execute_graph(&actions).unwrap();
            assert_eq!(res.len(), actions_per_ws);
            for (a, r) in res.iter().enumerate() {
                assert!(r.success());
                let expected = Digest::of(format!("ws{w}-act{a}\n").as_bytes());
                assert_eq!(r.outputs.get("out"), Some(&expected));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let snap = resources::inspect(&store_dir, &tmp.path().join("fanout-ws-00"), true, Some(2));
    assert!(snap.active_jobs.is_empty());
    assert!(snap.waiters.is_empty());
    assert_eq!(snap.recovery.stale_records, 0);
    assert_eq!(snap.recovery.stale_tmp_files, 0);
}
