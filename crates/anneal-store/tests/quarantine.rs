//! Targeted tests for same-key divergent output detection and durable quarantine
//! in `anneal-store`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime};

use anneal_core::Digest;
use anneal_store::{
    detect_conflict, is_quarantine_error, parse_quarantine, quarantine_error, serialize_quarantine,
    ActionCache, CacheTier, EnforcementGrade, GcPolicy, MaintenancePolicy, Provenance, Store,
    StoredResult, Verify,
};

fn prov(platform: &str, grade: EnforcementGrade, tier: CacheTier, warm_state: bool) -> Provenance {
    Provenance {
        platform: platform.to_owned(),
        grade,
        tier,
        warm_state,
    }
}

fn simple_result(output: &str, payload: &[u8], provenance: Option<Provenance>) -> StoredResult {
    StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([(output.to_owned(), Digest::of(payload))]),
        provenance,
    }
}

#[test]
fn conflicting_outputs_quarantine_and_deny_lookup_and_insert() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let cache = store.actions();
    let key = Digest::of(b"action-key-conflict");

    let blob_a = store.cas().put(b"output-alpha").unwrap();
    let blob_b = store.cas().put(b"output-beta").unwrap();

    let res_a = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("bin".to_owned(), blob_a)]),
        provenance: Some(prov(
            "linux-x86_64",
            EnforcementGrade::Enforced,
            CacheTier::Promotable,
            false,
        )),
    };
    let res_b = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("bin".to_owned(), blob_b)]),
        provenance: Some(prov(
            "linux-x86_64",
            EnforcementGrade::Enforced,
            CacheTier::Promotable,
            false,
        )),
    };

    cache.insert(&key, &res_a).unwrap();
    assert!(!cache.is_quarantined(&key).unwrap());
    assert_eq!(cache.lookup(&key).unwrap(), Some(res_a.clone()));

    // Conflicting publication must be rejected with clear diagnostic containing key + both hashes.
    let err = cache.insert(&key, &res_b).unwrap_err();
    assert!(
        is_quarantine_error(&err),
        "expected quarantine error: {err}"
    );
    let msg = err.to_string();
    assert!(msg.contains(&key.to_hex()), "diagnostic missing key: {msg}");
    assert!(
        msg.contains(&blob_a.to_hex()) && msg.contains(&blob_b.to_hex()),
        "diagnostic missing conflicting hashes: {msg}"
    );
    let ce = quarantine_error(&err).unwrap();
    assert!(!ce.already_quarantined);
    assert_eq!(ce.key, key);

    // Durable quarantine record stores both hash sets and round-trips cleanly.
    assert!(cache.is_quarantined(&key).unwrap());
    let rec = cache.quarantine_record(&key).unwrap().unwrap();
    assert_eq!(rec.key, key);
    assert_eq!(rec.existing, res_a);
    assert_eq!(rec.conflicting, res_b);
    assert_eq!(parse_quarantine(&serialize_quarantine(&rec)).unwrap(), rec);
    assert_eq!(cache.list_quarantined().unwrap(), vec![rec.clone()]);
    assert!(
        cache.list_entries().unwrap().is_empty(),
        "quarantined key must not appear in live entries"
    );

    // Subsequent lookups (plain, Stats, Hash) are denied.
    assert_eq!(cache.lookup(&key).unwrap(), None);
    assert_eq!(
        cache
            .lookup_verified(&key, store.cas(), Verify::Stats)
            .unwrap(),
        None
    );
    assert_eq!(
        cache
            .lookup_verified(&key, store.cas(), Verify::Hash)
            .unwrap(),
        None
    );

    // Subsequent inserts (even identical to A, B, or a new C) are denied and preserve original record.
    let res_c = simple_result("bin", b"output-gamma", None);
    for candidate in [&res_a, &res_b, &res_c] {
        let err = cache.insert(&key, candidate).unwrap_err();
        assert!(
            is_quarantine_error(&err),
            "expected quarantine error: {err}"
        );
        assert!(
            err.to_string().contains(&key.to_hex()),
            "diagnostic missing key: {err}"
        );
        assert!(quarantine_error(&err).unwrap().already_quarantined);
    }
    assert_eq!(cache.quarantine_record(&key).unwrap(), Some(rec));
}

#[test]
fn conflicting_exit_test_status_and_output_sets_quarantine() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();

    // 1. Conflicting exit_code
    let k_exit = Digest::of(b"exit-conflict");
    let mut a = simple_result("out", b"same", None);
    let mut b = a.clone();
    b.exit_code = 1;
    cache.insert(&k_exit, &a).unwrap();
    let err = cache.insert(&k_exit, &b).unwrap_err();
    assert!(is_quarantine_error(&err));
    assert!(err.to_string().contains(&k_exit.to_hex()));
    assert!(cache.is_quarantined(&k_exit).unwrap());

    // 2. Conflicting test_exit_code (pass vs fail on same key)
    let k_test = Digest::of(b"test-exit-conflict");
    let pass = StoredResult {
        exit_code: 0,
        test_exit_code: Some(0),
        outputs: BTreeMap::from([("results.txt".to_owned(), Digest::of(b"ok in 0.01s"))]),
        provenance: None,
    };
    let fail = StoredResult {
        exit_code: 0,
        test_exit_code: Some(1),
        outputs: BTreeMap::from([("results.txt".to_owned(), Digest::of(b"FAIL in 0.02s"))]),
        provenance: None,
    };
    cache.insert(&k_test, &pass).unwrap();
    let err = cache.insert(&k_test, &fail).unwrap_err();
    assert!(is_quarantine_error(&err));
    assert!(cache.is_quarantined(&k_test).unwrap());
    assert_eq!(cache.lookup(&k_test).unwrap(), None);

    // 3. Conflicting test_exit_code Some(_) vs None
    let k_some_none = Digest::of(b"test-some-vs-none");
    let mut without_test = pass.clone();
    without_test.test_exit_code = None;
    cache.insert(&k_some_none, &pass).unwrap();
    assert!(is_quarantine_error(
        &cache.insert(&k_some_none, &without_test).unwrap_err()
    ));
    assert!(cache.is_quarantined(&k_some_none).unwrap());

    // 4. Conflicting output key set (extra/missing output)
    let k_keys = Digest::of(b"output-set-conflict");
    a.outputs.insert("extra".to_owned(), Digest::of(b"extra"));
    cache
        .insert(&k_keys, &simple_result("out", b"same", None))
        .unwrap();
    assert!(is_quarantine_error(&cache.insert(&k_keys, &a).unwrap_err()));
    assert!(cache.is_quarantined(&k_keys).unwrap());
}

#[test]
fn provenance_differences_do_not_conflict_and_stronger_provenance_upgrades() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();
    let key = Digest::of(b"same-output-diff-prov");

    let warm_local = simple_result(
        "out",
        b"identical",
        Some(prov(
            "macos-aarch64",
            EnforcementGrade::LoudBestEffort,
            CacheTier::Local,
            true,
        )),
    );
    let cold_promotable = simple_result(
        "out",
        b"identical",
        Some(prov(
            "linux-x86_64",
            EnforcementGrade::Enforced,
            CacheTier::Promotable,
            false,
        )),
    );

    // Warm local first, then cold promotable -> upgrades to cold promotable.
    cache.insert(&key, &warm_local).unwrap();
    cache.insert(&key, &cold_promotable).unwrap();
    assert!(!cache.is_quarantined(&key).unwrap());
    assert_eq!(cache.lookup(&key).unwrap(), Some(cold_promotable.clone()));

    // Subsequent warm local insert must not conflict and must not downgrade provenance.
    cache.insert(&key, &warm_local).unwrap();
    assert!(!cache.is_quarantined(&key).unwrap());
    assert_eq!(cache.lookup(&key).unwrap(), Some(cold_promotable));
}

#[test]
fn volatile_test_logs_and_rustc_meta_stay_functional_while_real_divergences_quarantine() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();

    // 1. First-class test retry with volatile wall-clock timings in `results.txt` (same test_exit_code).
    let k_test_retry = Digest::of(b"test-retry-volatile-log");
    let run1 = StoredResult {
        exit_code: 0,
        test_exit_code: Some(0),
        outputs: BTreeMap::from([(
            "results.txt".to_owned(),
            Digest::of(b"ok; finished in 0.01s"),
        )]),
        provenance: None,
    };
    let run2 = StoredResult {
        exit_code: 0,
        test_exit_code: Some(0),
        outputs: BTreeMap::from([(
            "results.txt".to_owned(),
            Digest::of(b"ok; finished in 0.09s"),
        )]),
        provenance: None,
    };
    assert_eq!(detect_conflict(&run1, &run2), None);
    cache.insert(&k_test_retry, &run1).unwrap();
    cache.insert(&k_test_retry, &run2).unwrap();
    assert!(!cache.is_quarantined(&k_test_retry).unwrap());
    assert_eq!(cache.lookup(&k_test_retry).unwrap(), Some(run2.clone()));

    // 2. First-class test with a non-volatile declared output diverging MUST quarantine.
    let k_test_artifact = Digest::of(b"test-artifact-conflict");
    let mut art1 = run1.clone();
    art1.outputs.insert("cov".to_owned(), Digest::of(b"cov-1"));
    let mut art2 = run2.clone();
    art2.outputs.insert("cov".to_owned(), Digest::of(b"cov-2"));
    cache.insert(&k_test_artifact, &art1).unwrap();
    assert!(is_quarantine_error(
        &cache.insert(&k_test_artifact, &art2).unwrap_err()
    ));
    assert!(cache.is_quarantined(&k_test_artifact).unwrap());

    // 3. Non-test action (`test_exit_code: None`) with differing `results.txt` MUST quarantine.
    let k_genrule = Digest::of(b"genrule-results-txt");
    let g1 = simple_result("results.txt", b"ANNEAL_TEST_EXIT=0", None);
    let g2 = simple_result("results.txt", b"ANNEAL_TEST_EXIT=1", None);
    cache.insert(&k_genrule, &g1).unwrap();
    assert!(is_quarantine_error(
        &cache.insert(&k_genrule, &g2).unwrap_err()
    ));
    assert!(cache.is_quarantined(&k_genrule).unwrap());

    // 4. `rustc_cache` entry with identical `file:*` artifacts and differing `__meta__` diagnostic timings.
    let k_rustc_ok = Digest::of(b"rustc-meta-timing");
    let r1 = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("file:libfoo.rlib".to_owned(), Digest::of(b"identical-rlib")),
            (
                "__meta__".to_owned(),
                Digest::of(b"{\"stderr\":\"timing 10ms\"}"),
            ),
        ]),
        provenance: None,
    };
    let r2 = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("file:libfoo.rlib".to_owned(), Digest::of(b"identical-rlib")),
            (
                "__meta__".to_owned(),
                Digest::of(b"{\"stderr\":\"timing 25ms\"}"),
            ),
        ]),
        provenance: None,
    };
    assert_eq!(detect_conflict(&r1, &r2), None);
    cache.insert(&k_rustc_ok, &r1).unwrap();
    cache.insert(&k_rustc_ok, &r2).unwrap();
    assert!(!cache.is_quarantined(&k_rustc_ok).unwrap());
    assert_eq!(cache.lookup(&k_rustc_ok).unwrap(), Some(r2.clone()));

    // 5. `rustc_cache` entry with differing `file:libfoo.rlib` MUST quarantine!
    let k_rustc_bad = Digest::of(b"rustc-rlib-conflict");
    let mut r_bad = r2.clone();
    r_bad
        .outputs
        .insert("file:libfoo.rlib".to_owned(), Digest::of(b"divergent-rlib"));
    cache.insert(&k_rustc_bad, &r1).unwrap();
    assert!(is_quarantine_error(
        &cache.insert(&k_rustc_bad, &r_bad).unwrap_err()
    ));
    assert!(cache.is_quarantined(&k_rustc_bad).unwrap());
}

#[test]
fn concurrent_identical_publications_succeed_without_quarantine() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();
    let key = Digest::of(b"concurrent-identical");
    let threads = 16;
    let barrier = Arc::new(Barrier::new(threads));

    thread::scope(|scope| {
        let mut handles = Vec::new();
        for idx in 0..threads {
            let cache = cache.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(scope.spawn(move || {
                let p = if idx % 2 == 0 {
                    prov(
                        "linux-x86_64",
                        EnforcementGrade::Enforced,
                        CacheTier::Promotable,
                        false,
                    )
                } else {
                    prov(
                        "macos-aarch64",
                        EnforcementGrade::LoudBestEffort,
                        CacheTier::Local,
                        true,
                    )
                };
                let res = simple_result("out", b"same-bytes", Some(p));
                barrier.wait();
                cache.insert(&key, &res)
            }));
        }
        for h in handles {
            h.join()
                .unwrap()
                .expect("identical concurrent insert must succeed");
        }
    });

    assert!(!cache.is_quarantined(&key).unwrap());
    let stored = cache.lookup(&key).unwrap().unwrap();
    assert_eq!(stored.outputs["out"], Digest::of(b"same-bytes"));
    assert_eq!(
        stored.provenance.unwrap().tier,
        CacheTier::Promotable,
        "strongest provenance must win across concurrent identical inserts"
    );
}

#[test]
fn concurrent_differing_publications_quarantine_atomically_without_races() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();

    for round in 0..8u32 {
        let key = Digest::of(format!("concurrent-conflict-{round}").as_bytes());
        let threads = 12;
        let barrier = Arc::new(Barrier::new(threads));
        let res_a = simple_result("out", b"payload-a", None);
        let res_b = simple_result("out", b"payload-b", None);

        let outcomes: Vec<std::io::Result<()>> = thread::scope(|scope| {
            let mut handles = Vec::new();
            for idx in 0..threads {
                let cache = cache.clone();
                let barrier = Arc::clone(&barrier);
                let candidate = if idx % 2 == 0 {
                    res_a.clone()
                } else {
                    res_b.clone()
                };
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    cache.insert(&key, &candidate)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let fresh_quarantines = outcomes
            .iter()
            .filter_map(|r| r.as_ref().err())
            .filter_map(quarantine_error)
            .filter(|ce| !ce.already_quarantined)
            .count();
        assert_eq!(
            fresh_quarantines, 1,
            "round {round}: exactly one writer should transition key into quarantine"
        );
        assert!(cache.is_quarantined(&key).unwrap());
        assert_eq!(cache.lookup(&key).unwrap(), None);

        let rec = cache.quarantine_record(&key).unwrap().unwrap();
        let pair = (rec.existing.outputs["out"], rec.conflicting.outputs["out"]);
        assert!(
            pair == (Digest::of(b"payload-a"), Digest::of(b"payload-b"))
                || pair == (Digest::of(b"payload-b"), Digest::of(b"payload-a")),
            "quarantine record must preserve both hashes, got {pair:?}"
        );
        // Late inserts after the race must still be denied.
        assert!(is_quarantine_error(
            &cache.insert(&key, &res_a).unwrap_err()
        ));
        assert!(is_quarantine_error(
            &cache.insert(&key, &res_b).unwrap_err()
        ));
    }
}

#[test]
fn cross_process_differing_publications_quarantine_durably() {
    const CHILD_DIR: &str = "ANNEAL_TEST_QUARANTINE_DIR";
    const CHILD_PAYLOAD: &str = "ANNEAL_TEST_QUARANTINE_PAYLOAD";
    let key = Digest::of(b"cross-process-conflict-key");

    if let (Ok(dir), Ok(payload)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_PAYLOAD)) {
        let store = Store::open_split(
            PathBuf::from(&dir).join("store"),
            PathBuf::from(&dir).join(format!("local-{}", std::process::id())),
        )
        .unwrap();
        let _guard = store.lock().unwrap();
        let digest = store.cas().put(payload.as_bytes()).unwrap();
        let res = StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("out".to_owned(), digest)]),
            provenance: None,
        };
        let outcome = store.actions().insert(&key, &res);
        // Either first writer succeeds (code 0) or conflicting writer gets quarantine error (code 42).
        match outcome {
            Ok(()) => return,
            Err(e) if is_quarantine_error(&e) => std::process::exit(42),
            Err(e) => panic!("unexpected insert error in child: {e}"),
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    // Initialize shared store first.
    let _init = Store::open_split(tmp.path().join("store"), tmp.path().join("local-init")).unwrap();

    let spawn = |payload: &str| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cross_process_differing_publications_quarantine_durably",
                "--nocapture",
            ])
            .env(CHILD_DIR, tmp.path())
            .env(CHILD_PAYLOAD, payload)
            .spawn()
            .unwrap()
    };
    let mut c1 = spawn("proc-one-output");
    let mut c2 = spawn("proc-two-output");
    let s1 = c1.wait().unwrap().code().unwrap();
    let s2 = c2.wait().unwrap().code().unwrap();
    assert!(
        (s1 == 0 && s2 == 42) || (s1 == 42 && s2 == 0),
        "expected one writer to succeed and the conflicting writer to quarantine (got {s1}, {s2})"
    );

    // Fresh process/store handle sees durable quarantine with both hashes.
    let reopened =
        Store::open_split(tmp.path().join("store"), tmp.path().join("local-verify")).unwrap();
    assert!(reopened.actions().is_quarantined(&key).unwrap());
    assert_eq!(reopened.actions().lookup(&key).unwrap(), None);
    let rec = reopened.actions().quarantine_record(&key).unwrap().unwrap();
    let pair = (rec.existing.outputs["out"], rec.conflicting.outputs["out"]);
    assert!(
        pair == (
            Digest::of(b"proc-one-output"),
            Digest::of(b"proc-two-output")
        ) || pair
            == (
                Digest::of(b"proc-two-output"),
                Digest::of(b"proc-one-output")
            )
    );
}

#[test]
fn quarantine_survives_restart_remove_entry_gc_and_maintenance() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".anneal");
    let key = Digest::of(b"durable-across-gc");
    let other_key = Digest::of(b"normal-evictable-key");

    let expected_rec = {
        let store = Store::open(&root).unwrap();
        let guard = store.lock().unwrap();
        let b1 = store.cas().put(b"val-1").unwrap();
        let b2 = store.cas().put(b"val-2").unwrap();
        let b_other = store.cas().put(b"normal-blob").unwrap();

        guard
            .actions()
            .insert(
                &other_key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".to_owned(), b_other)]),
                    provenance: None,
                },
            )
            .unwrap();
        guard
            .actions()
            .insert(
                &key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".to_owned(), b1)]),
                    provenance: None,
                },
            )
            .unwrap();
        let err = guard
            .actions()
            .insert(
                &key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".to_owned(), b2)]),
                    provenance: None,
                },
            )
            .unwrap_err();
        assert!(is_quarantine_error(&err));
        store.actions().quarantine_record(&key).unwrap().unwrap()
    };

    // Simulate process restart by opening a fresh Store over the same directory.
    let store = Store::open(&root).unwrap();
    assert!(store.actions().is_quarantined(&key).unwrap());
    assert_eq!(store.actions().lookup(&key).unwrap(), None);
    assert_eq!(
        store.actions().quarantine_record(&key).unwrap(),
        Some(expected_rec.clone())
    );

    // `remove_entry` must not clear quarantine.
    assert!(!store.actions().remove_entry(&key).unwrap());
    assert!(store.actions().is_quarantined(&key).unwrap());

    // Age quarantine file to simulate long retention before GC and auto-maintenance.
    let hex = key.to_hex();
    let qpath = store
        .store_root()
        .join("actions/quarantine")
        .join(&hex[..2])
        .join(&hex[2..]);
    fs::OpenOptions::new()
        .write(true)
        .open(&qpath)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(365 * 86_400))
        .unwrap();

    // Aggressive explicit GC (max_age=0, max_bytes=0) evicts normal entries & blobs, never quarantine!
    let guard = store.lock_exclusive_store().unwrap();
    let report = guard
        .gc(&GcPolicy {
            dry_run: false,
            max_age: Some(Duration::ZERO),
            max_bytes: Some(0),
            prune_warm: true,
            warm_max_age: None,
        })
        .unwrap();
    assert_eq!(
        report.actions_removed, 1,
        "normal action entry should be evicted"
    );
    drop(guard);

    // Automatic maintenance with 1-day max_age and 1-byte budget must also preserve quarantine.
    let _ = store
        .try_maintain(&MaintenancePolicy {
            max_bytes: Some(1),
            max_age: Some(Duration::from_secs(86_400)),
            ..Default::default()
        })
        .unwrap();

    // After restart + GC + maintenance: quarantine is intact and denies lookup & insert!
    let store2 = Store::open(&root).unwrap();
    assert!(store2.actions().is_quarantined(&key).unwrap());
    assert_eq!(store2.actions().lookup(&key).unwrap(), None);
    assert_eq!(
        store2.actions().quarantine_record(&key).unwrap(),
        Some(expected_rec)
    );
    let err = store2
        .actions()
        .insert(&key, &simple_result("out", b"val-1", None))
        .unwrap_err();
    assert!(is_quarantine_error(&err));
}

#[test]
fn stray_active_entry_beside_quarantine_record_is_still_denied() {
    // Simulates a crash right after publishing the quarantine record and before
    // unlinking the active entry file.
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();
    let key = Digest::of(b"crash-between-quarantine-and-unlink");
    let a = simple_result("out", b"a", None);
    let b = simple_result("out", b"b", None);

    cache.insert(&key, &a).unwrap();
    assert!(is_quarantine_error(&cache.insert(&key, &b).unwrap_err()));

    // Manually re-create a stray active entry file to simulate crash before unlink.
    let hex = key.to_hex();
    let active = tmp.path().join("actions").join(&hex[..2]).join(&hex[2..]);
    fs::create_dir_all(active.parent().unwrap()).unwrap();
    fs::write(&active, anneal_store::serialize_entry(&a)).unwrap();

    // Lookup and list_entries must STILL deny it; insert must reject and clean it up.
    assert!(cache.is_quarantined(&key).unwrap());
    assert_eq!(cache.lookup(&key).unwrap(), None);
    assert!(cache.list_entries().unwrap().is_empty());
    assert!(is_quarantine_error(&cache.insert(&key, &a).unwrap_err()));
    assert!(!active.exists(), "stray active entry should be cleaned up");
}
