use anneal_action::action_digest;
use anneal_exec::{Executor, LocalExecutor, TEST_RESULT_OUTPUT};

mod support;

#[test]
fn a_cached_check_needs_its_stamp_and_a_test_needs_its_verdict_and_log() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let cache = exec.store().actions();
    for action in [
        support::shell_action("check", "printf ok > stamp")
            .output("stamp", "stamp")
            .build(),
        support::shell_action("test", "echo failed; exit 5")
            .test_action()
            .build(),
    ] {
        let key = action_digest(&action);
        let first = exec.execute(&action).unwrap();
        assert_eq!(first.test_exit_code, action.is_test().then_some(5));
        assert!(exec.execute(&action).unwrap().cache_hit);
        let mut entry = cache.lookup(&key).unwrap().unwrap();
        if action.is_test() {
            assert!(entry.outputs.contains_key(TEST_RESULT_OUTPUT));
            // Simulate a legacy entry on disk. Publishing over the correct
            // result via insert would now be a conflicting write.
            assert!(cache.remove_entry(&key).unwrap());
            entry.test_exit_code = None;
            cache.insert(&key, &entry).unwrap();
            let rerun = exec.execute(&action).unwrap();
            assert!(!rerun.cache_hit);
            assert_eq!(rerun.test_exit_code, Some(5));
            entry.test_exit_code = Some(5);
        }
        assert!(cache.remove_entry(&key).unwrap());
        entry.outputs.clear();
        cache.insert(&key, &entry).unwrap();
        let rerun = exec.execute(&action).unwrap();
        assert!(!rerun.cache_hit);
        assert_eq!(rerun.outputs, first.outputs);
        assert!(exec.execute(&action).unwrap().cache_hit);
        assert!(!cache.is_quarantined(&key).unwrap());
    }
}

#[test]
fn uncached_and_verification_actions_obey_the_shared_limit() {
    use anneal_core::Digest;
    use anneal_store::Store;
    use std::{fs, io};
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let slot = store
        .store_root()
        .join("claims")
        .join(Digest::of(b"anneal-budget-v1:action:0").to_hex());
    let guard = store.lock().unwrap();
    let exec = LocalExecutor::with_store_guard(store, guard).machine_jobs(1.try_into().unwrap());
    let action = support::shell_action("verify", "mkdir -p cache; echo ok > out")
        .state_mutate(Digest::of(b"test"), vec!["cache".into()])
        .output("out", "out")
        .build();
    let run = |warm| {
        if warm {
            exec.run_warm_uncached(&action, true)
        } else {
            exec.run_uncached(&action, "cold", false, false)
        }
    };

    // A directory in place of the sole slot forces an admission error.
    // No assumptions about thread scheduling or sandbox startup latency.
    fs::create_dir_all(&slot).unwrap();
    for warm in [false, true] {
        assert!(matches!(
            run(warm),
            Err(anneal_exec::ExecError::Io(e)) if e.kind() == io::ErrorKind::IsADirectory
        ));
    }
    fs::remove_dir(&slot).unwrap();
    for warm in [false, true] {
        assert!(run(warm).unwrap().success());
    }
}
