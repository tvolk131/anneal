//! Fixed-output (FOD) fetch actions (§FOD): cached by their **output** hash, verified
//! against a pin, network-permitted. The pin turns an impure fetch into a deterministic,
//! cacheable function — a present blob skips the fetch, and a wrong hash fails closed.
//!
//! We exercise the machinery with local shell commands; network *isolation*/enforcement
//! is a separate concern, so a `printf` stands in for a download here.

use anneal_action::Action;
use anneal_core::Digest;
use anneal_exec::{ExecError, Executor, LocalExecutor};

mod support;

/// A "fetch" that writes `content` to the single declared output, pinned to `expected`.
fn fetch_action(content: &str, expected: Digest) -> Action {
    support::shell_action("fetch", format!("printf '%s' '{content}' > out"))
        .output("artifact", "out")
        .fixed_output(expected)
        .build()
}

#[test]
fn fetch_verifies_then_caches_by_output() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();
    let content = "crate-bytes-v1";
    let expected = Digest::of(content.as_bytes());

    // First fetch: a miss → runs, verifies against the pin, stores the blob.
    let first = exec.execute(&fetch_action(content, expected)).unwrap();
    assert!(first.success());
    assert!(!first.cache_hit, "first fetch must run");
    assert_eq!(first.outputs.get("artifact").copied(), Some(expected));

    // Second time: the pinned blob is in the CAS, so the fetch is skipped entirely.
    let second = exec.execute(&fetch_action(content, expected)).unwrap();
    assert!(second.cache_hit, "the present pin → no re-fetch");
    assert_eq!(second.outputs.get("artifact").copied(), Some(expected));
}

#[test]
fn wrong_hash_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();
    // Pin to one thing, "fetch" another: the produced digest can't match the pin.
    let expected = Digest::of(b"what we asked for");
    let err = exec
        .execute(&fetch_action("something else entirely", expected))
        .unwrap_err();
    match err {
        ExecError::FixedOutputMismatch {
            expected: e,
            actual,
        } => {
            assert_eq!(e, anneal_action::ExpectedHash::Sha256(expected));
            assert_ne!(actual, anneal_action::ExpectedHash::Sha256(expected));
        }
        other => panic!("expected FixedOutputMismatch, got {other:?}"),
    }
}

#[test]
fn present_pin_short_circuits_the_fetch_command() {
    // Cross-build/cross-project dedup: a blob already on the machine means the fetch
    // never runs — proven by pinning to a present blob behind a command that *fails*.
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();
    let expected = exec.cas().put(b"already-on-this-machine").unwrap();

    let action = support::shell_action("fetch", "exit 1")
        .output("artifact", "out")
        .fixed_output(expected)
        .build();

    let r = exec.execute(&action).unwrap();
    assert!(
        r.cache_hit && r.success(),
        "a present pin must short-circuit the failing fetch"
    );
    assert_eq!(r.outputs.get("artifact").copied(), Some(expected));
}

#[test]
fn fixed_output_requires_exactly_one_output() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();
    // No declared output: malformed FOD → arity error, before any fetch.
    let action = support::shell_action("fetch", "true")
        .fixed_output(Digest::of(b"x"))
        .build();
    match exec.execute(&action).unwrap_err() {
        ExecError::FixedOutputArity { outputs, .. } => assert_eq!(outputs, 0),
        other => panic!("expected FixedOutputArity, got {other:?}"),
    }
}

#[test]
fn fixed_output_enables_the_network_capability() {
    // The builder turns the capability on (the pin fences the impurity).
    let action = fetch_action("x", Digest::of(b"x"));
    assert!(
        action.allows_network(),
        "fixed_output() must permit network"
    );
    // A plain action does not.
    let plain = support::shell_action("plain", "true").build();
    assert!(!plain.allows_network(), "network is off by default");
}

#[test]
fn sha512_command_publishes_only_the_verified_result() {
    use anneal_action::ExpectedHash;
    use anneal_core::Sha512Digest;

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let make = |pin| {
        support::shell_action("fetch", "printf package > out")
            .output("archive", "out")
            .fixed_output_hash(ExpectedHash::Sha512(Sha512Digest::of(pin)))
            .build()
    };
    let wrong = make(b"different");
    let right = make(b"package");
    for _ in 0..2 {
        assert!(matches!(
            exec.execute(&wrong),
            Err(ExecError::FixedOutputMismatch { .. })
        ));
        assert!(exec
            .store()
            .actions()
            .lookup(&anneal_action::action_digest(&wrong))
            .unwrap()
            .is_none());
    }
    let first = exec.execute(&right).unwrap();
    assert!(first.success() && !first.cache_hit);
    assert_eq!(first.outputs["archive"], Digest::of(b"package"));
    let hit = exec.execute(&right).unwrap();
    assert!(hit.cache_hit && hit.outputs == first.outputs);
}

#[test]
fn reused_sha256_archive_survives_automatic_gc_without_inventing_provenance() {
    use anneal_store::{MaintenancePolicy, Store};
    use std::time::{Duration, SystemTime};
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let pin = store.cas().put(b"archive").unwrap();
    let hex = pin.to_hex();
    let path = store
        .store_root()
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..]);
    let age = Duration::from_secs(86400);
    std::fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - 2 * age)
        .unwrap();
    let offline = fetch_action("no network", pin);
    let claim = Digest::of(format!("anneal-fetch-sha256-v1:{pin}").as_bytes());
    let key = claim.to_hex();
    let shard = store.store_root().join("actions").join(&key[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&key[2..]), "torn").unwrap();
    {
        let exec = LocalExecutor::new(tmp.path()).unwrap();
        let result = exec.execute(&offline).unwrap();
        assert!(result.cache_hit);
        assert_eq!(result.provenance, None);
        assert_eq!(
            store.actions().lookup(&claim).unwrap().unwrap().outputs["pin"],
            pin
        );
    }
    assert!(store
        .try_maintain(&MaintenancePolicy {
            max_age: Some(30 * age),
            ..Default::default()
        })
        .unwrap()
        .is_some());
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    assert!(exec.execute(&offline).unwrap().cache_hit);
}

#[test]
fn a_corrupt_pinned_blob_is_refetched_and_verified_by_default() {
    use anneal_action::ExpectedHash;
    use anneal_core::Sha512Digest;
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    for (text, expected) in [
        ("crate", ExpectedHash::Sha256(Digest::of(b"crate"))),
        ("other", ExpectedHash::Sha512(Sha512Digest::of(b"other"))),
    ] {
        let action = support::shell_action("fetch", format!("printf {text} > out"))
            .output("archive", "out")
            .fixed_output_hash(expected)
            .build();
        let first = exec.execute(&action).unwrap();
        let d = first.outputs["archive"].to_hex();
        let path = exec
            .store()
            .store_root()
            .join("objects")
            .join(&d[..2])
            .join(&d[2..]);
        std::fs::write(&path, b"wrong").unwrap();
        let repaired = exec.execute(&action).unwrap();
        assert!(repaired.success() && !repaired.cache_hit);
        assert_eq!(std::fs::read(&path).unwrap(), text.as_bytes());
        assert!(exec.execute(&action).unwrap().cache_hit);
        assert!(exec
            .store()
            .actions()
            .list_quarantined()
            .unwrap()
            .is_empty());
    }
}

#[test]
fn sha512_rejects_an_intact_object_indexed_under_the_wrong_pin() {
    use anneal_action::{action_digest, ExpectedHash};
    use anneal_core::Sha512Digest;
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let action = support::shell_action("fetch", "printf right > out")
        .output("archive", "out")
        .fixed_output_hash(ExpectedHash::Sha512(Sha512Digest::of(b"right")))
        .build();
    let key = action_digest(&action);
    let wrong = exec.cas().put(b"wrong").unwrap();
    exec.store()
        .actions()
        .insert(
            &key,
            &anneal_store::StoredResult {
                outputs: std::collections::BTreeMap::from([("archive".into(), wrong)]),
                exit_code: 0,
                test_exit_code: None,
                provenance: None,
            },
        )
        .unwrap();
    let result = exec.execute(&action).unwrap();
    assert!(result.success() && !result.cache_hit);
    assert_eq!(result.outputs["archive"], Digest::of(b"right"));
    assert!(exec.execute(&action).unwrap().cache_hit);
}
