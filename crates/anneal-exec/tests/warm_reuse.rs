//! End-to-end test of warm-sandbox reuse (docs/sandboxing.md §5) through the executor.
//!
//! A `SnapshotBased` action concatenates two declared inputs into its output. With warm
//! reuse on, the snapshot owner keeps its working tree in place across builds and syncs
//! only the changed inputs. The headline assertion is **correctness under a revert**: an
//! input that reverts to earlier content pulls an *old* CAS blob, which — if placed as a
//! stale-mtime hardlink/clone — cargo-style mtime freshness would silently miss. The sync
//! must instead deliver the reverted content with a fresh mtime, so the build sees it.

use std::path::PathBuf;

use anneal_action::Action;
use anneal_core::Digest;
use anneal_exec::{
    prime_snapshot, verify_correctness_neutral, verify_warm_neutral, ExecError, Executor,
    LocalExecutor,
};

mod support;

/// `cat a.txt b.txt > out.txt` as a snapshot owner sharing one stable snapshot key, so
/// every build maps to the same warm working tree.
fn concat_action(a: Digest, b: Digest, snapshot_key: Digest) -> Action {
    support::shell_action("concat", "mkdir -p cache && cat a.txt b.txt > out.txt")
        .source_input("a", "a.txt", a)
        .source_input("b", "b.txt", b)
        .output("out", "out.txt")
        .state_produce(snapshot_key, vec![PathBuf::from("cache")])
        .build()
}

#[test]
fn warm_reuse_stays_correct_across_a_revert() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join(".anneal");
    let exec = LocalExecutor::new(&store).unwrap(); // warm reuse on by default
    let skey = Digest::of(b"warm-reuse-test-key");

    let out = |a: &[u8], b: &[u8]| -> Vec<u8> {
        let da = exec.cas().put(a).unwrap();
        let db = exec.cas().put(b).unwrap();
        let result = exec.execute(&concat_action(da, db, skey)).unwrap();
        assert!(result.success(), "build failed (exit {})", result.exit_code);
        exec.cas()
            .get(result.outputs.get("out").unwrap())
            .unwrap()
            .unwrap()
    };

    // 1) cold-populate the warm dir.
    assert_eq!(out(b"A1", b"B1"), b"A1B1");
    // 2) reuse: `a` changes A1 -> A2 (synced in place; b untouched).
    assert_eq!(out(b"A2", b"B1"), b"A2B1");
    // 3) reuse + THE HAZARD: `a` reverts to A1 (an old blob) while `b` changes to B2, so
    //    the action key is novel (cache miss → run_warm runs). If the reverted `a` were
    //    placed with its old blob's stale mtime, the build would still see A2 → "A2B2".
    //    The fresh-mtime sync makes it "A1B2".
    assert_eq!(
        out(b"A1", b"B2"),
        b"A1B2",
        "a reverted to A1 must not be silently stale as A2"
    );

    // The warm working tree persisted (no teardown) and reflects the last synced state.
    let warm_dir = exec.store().warm_dir(&skey);
    assert!(
        warm_dir.exists(),
        "warm working tree must persist between builds"
    );
    assert_eq!(std::fs::read(warm_dir.join("a.txt")).unwrap(), b"A1");
    assert_eq!(std::fs::read(warm_dir.join("b.txt")).unwrap(), b"B2");
    // The manifest (commit record) is present after a clean build.
    assert!(exec.store().warm_manifest_path(&skey).exists());
}

#[test]
fn private_snapshot_skips_cas_save_under_warm_reuse_but_shared_saves() {
    // §5.8.1: under warm reuse, a *private* snapshot owner must NOT write the snapshot to
    // the CAS (the warm dir is its only live copy), while a *shared* owner must.
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join(".anneal");
    let exec = LocalExecutor::new(&store).unwrap(); // warm reuse on by default
    let index_count = || {
        std::fs::read_dir(exec.store().store_root().join("snapshots/index"))
            .unwrap()
            .count()
    };
    let make = |tag_name: &str, content: &[u8], key: Digest, private: bool| -> Action {
        let blob = exec.cas().put(content).unwrap();
        let b = support::shell_action(
            tag_name,
            "mkdir -p cache && echo m > cache/m && cp in.txt out.txt",
        )
        .source_input("in", "in.txt", blob)
        .output("out", "out.txt");
        if private {
            b.state_mutate(key, vec![PathBuf::from("cache")]).build()
        } else {
            b.state_produce(key, vec![PathBuf::from("cache")]).build()
        }
    };

    let priv_key = Digest::of(b"private-snapshot-key");
    assert!(exec
        .execute(&make("priv", b"private-input", priv_key, true))
        .unwrap()
        .success());
    assert_eq!(
        index_count(),
        0,
        "private Mutate state must not be saved to the CAS under warm reuse"
    );
    // ...but the warm dir + commit manifest exist, so reuse still works.
    assert!(
        exec.store().warm_dir(&priv_key).join("out.txt").exists(),
        "warm tree persists"
    );
    assert!(
        exec.store().warm_manifest_path(&priv_key).exists(),
        "commit manifest written"
    );

    let shared_key = Digest::of(b"shared-snapshot-key");
    assert!(exec
        .execute(&make("shared", b"shared-input", shared_key, false))
        .unwrap()
        .success());
    assert_eq!(
        index_count(),
        1,
        "phase-separated Produce state must be saved to the CAS for consumers"
    );
}

#[test]
fn warm_and_cold_paths_agree() {
    // Correctness-neutrality at the integration level: the same inputs produce the same
    // output whether built warm-reuse or through the default fresh-sandbox path.
    let inputs: [(&[u8], &[u8]); 2] = [(b"hello", b"world"), (b"x", b"y")];
    let skey = Digest::of(b"agreement-key");

    let run = |warm: bool| -> Vec<Vec<u8>> {
        let tmp = tempfile::tempdir().unwrap();
        let mut exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
        if !warm {
            exec = exec.warm_reuse(false); // warm is the default; this is the fresh-path contrast
        }
        inputs
            .iter()
            .map(|(a, b)| {
                let da = exec.cas().put(a).unwrap();
                let db = exec.cas().put(b).unwrap();
                let r = exec.execute(&concat_action(da, db, skey)).unwrap();
                exec.cas()
                    .get(r.outputs.get("out").unwrap())
                    .unwrap()
                    .unwrap()
            })
            .collect()
    };

    assert_eq!(
        run(true),
        run(false),
        "warm reuse must be output-identical to the cold path"
    );
}

#[test]
fn cold_reference_cannot_restore_the_owners_saved_state() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let action = support::shell_action(
        "state-sensitive",
        "mkdir -p cache; if test -f cache/marker; then echo stale; else echo clean; fi > out; echo present > cache/marker",
    )
    .output("out", "out")
    .state_mutate(Digest::of(b"owner"), vec!["cache".into()])
    .build();

    assert!(matches!(
        verify_correctness_neutral(&exec, &action),
        Err(ExecError::VerificationFailed { .. })
    ));
    assert!(prime_snapshot(&exec, &action).unwrap().success());
    for report in [
        verify_correctness_neutral(&exec, &action).unwrap(),
        verify_warm_neutral(&exec, &action, &action).unwrap(),
    ] {
        assert_eq!(report.cold["out"], Digest::of(b"clean\n"));
        assert_eq!(report.warm["out"], Digest::of(b"stale\n"));
        assert_eq!(report.divergences(), ["out"]);
    }
}

#[test]
fn neutrality_rejects_failed_builds_and_unrelated_warm_trees() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let action = |script: &str, key: &[u8]| {
        support::shell_action("verification", script)
            .output("out", "out")
            .state_mutate(Digest::of(key), vec!["cache".into()])
            .build()
    };
    let good = action("echo ok > out", b"first");
    let failed = action("exit 7", b"first");
    let unrelated = action("echo ok > out", b"other");
    let empty = support::shell_action("empty", "mkdir -p cache")
        .state_produce(Digest::of(b"empty"), vec!["cache".into()])
        .build();
    let failed_test = support::shell_action("failed test", "exit 1")
        .state_mutate(Digest::of(b"test"), vec!["cache".into()])
        .test_action()
        .build();
    let reader = support::shell_action("reader", "echo ok > out")
        .output("out", "out")
        .state_read(Digest::of(b"empty"), vec!["cache".into()])
        .build();
    assert!(prime_snapshot(&exec, &empty).unwrap().success());
    assert!(exec.run_warm_uncached(&unrelated, true).unwrap().success());
    for result in [
        verify_correctness_neutral(&exec, &reader),
        verify_correctness_neutral(&exec, &empty),
        verify_warm_neutral(&exec, &failed_test, &failed_test),
        verify_correctness_neutral(&exec, &failed),
        verify_warm_neutral(&exec, &failed, &good),
        verify_warm_neutral(&exec, &good, &failed),
        verify_warm_neutral(&exec, &good, &unrelated),
    ] {
        assert!(
            matches!(result, Err(ExecError::VerificationFailed { .. })),
            "{result:?}"
        );
    }
}
