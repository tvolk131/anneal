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

#[test]
fn staged_tree_reconciles_modes_link_changes_removal_and_drift() {
    use anneal_action::InputSource;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join("store")).unwrap();
    let key = Digest::of(b"stable-tree-owner");
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    let run = |revision: u8, executable: bool, link: Option<&str>| {
        fs::write(src.join("tool"), [revision]).unwrap();
        fs::set_permissions(
            src.join("tool"),
            fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }),
        )
        .unwrap();
        let _ = fs::remove_file(src.join("current"));
        if let Some(target) = link {
            symlink(target, src.join("current")).unwrap();
        }
        let tree = anneal_snapshot::tree::capture(exec.cas(), &src).unwrap();
        // A producer-routed data tree is staged even on Linux, unlike a mount.
        let mut action = support::shell_action(
            "tree-layout",
            "mkdir -p cache; if test -x inputs/data/tool; then echo exec; else echo file; fi > out; if test -L inputs/data/current; then readlink inputs/data/current >> out; fi",
        )
        .data_tree_input("data", "inputs/data", InputSource::Output {action:"producer".into(),name:"dir".into()})
        .output("result","out")
        .state_produce(key, vec![PathBuf::from("cache")])
        .build();
        action.resolve_outputs_with(|_, _| Some(tree)).unwrap();
        let result = exec.execute(&action).unwrap();
        assert!(result.success() && !result.cache_hit);
        String::from_utf8(exec.cas().get(&result.outputs["result"]).unwrap().unwrap()).unwrap()
    };
    assert_eq!(run(1, true, Some("tool")), "exec\ntool\n");
    let warm = exec.store().warm_dir(&key);
    fs::write(warm.join("marker"), b"keep").unwrap();
    fs::set_permissions(
        warm.join("inputs/data/tool"),
        fs::Permissions::from_mode(0o444),
    )
    .unwrap();
    assert_eq!(run(2, true, Some("tool")), "exec\ntool\n");
    assert!(
        warm.join("marker").exists(),
        "content-only edit should retain the warm tree"
    );
    fs::write(warm.join("inputs/data/undeclared"), b"stale").unwrap();
    assert_eq!(run(6, true, Some("tool")), "exec\ntool\n");
    assert!(!warm.join("inputs/data/undeclared").exists());
    assert!(
        !warm.join("marker").exists(),
        "unexpected files require cold staging"
    );
    assert_eq!(run(2, false, Some("tool")), "file\ntool\n");
    assert_eq!(run(2, false, Some("missing")), "file\nmissing\n");
    fs::remove_file(warm.join("inputs/data/current")).unwrap();
    symlink("drift", warm.join("inputs/data/current")).unwrap();
    assert_eq!(run(3, false, Some("missing")), "file\nmissing\n");
    assert_eq!(run(4, true, None), "exec\n");

    // A substituted implicit parent must not redirect the next sync.
    let outside = tmp.path().join("outside");
    fs::rename(warm.join("inputs"), &outside).unwrap();
    symlink(&outside, warm.join("inputs")).unwrap();
    assert_eq!(run(5, true, None), "exec\n");
    assert_eq!(fs::read(outside.join("data/tool")).unwrap(), [4]);
    assert!(!warm.join("inputs").is_symlink());
}

#[test]
fn command_edits_do_not_become_the_next_input_baseline() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join("store")).unwrap();
    let key = Digest::of(b"modified-after-staging");
    let source = exec.cas().put(b"source").unwrap();
    for edit in [b"1", b"2"] {
        let action = support::shell_action(
            "mutating-tool",
            // Linux can protect the staged file with a read-only mount.
            // On macOS the directory entry is replaceable.
            "mkdir -p cache && cat src > out && if rm src; then echo modified > src && chmod 444 src; else test \"$(cat src)\" = source; fi",
        )
        .source_input("src", "src", source)
        .source_input("edit", "edit", exec.cas().put(edit).unwrap())
        .output("result", "out")
        .state_produce(key, vec![PathBuf::from("cache")])
        .build();
        let result = exec.execute(&action).unwrap();
        assert!(result.success() && !result.cache_hit, "{result:?}");
        #[cfg(target_os = "macos")]
        assert_eq!(
            std::fs::read(exec.store().warm_dir(&key).join("src")).unwrap(),
            b"modified\n"
        );
        assert_eq!(
            exec.cas().get(&result.outputs["result"]).unwrap().unwrap(),
            b"source"
        );
    }
}
