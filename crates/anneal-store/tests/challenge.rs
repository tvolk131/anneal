//! Targeted tests for probabilistic cache sampling (`anneal_store::challenge::sample`)
//! and durable, evidence-backed family quarantine in `anneal-store`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime};

use anneal_core::Digest;
use anneal_store::challenge::sample;
use anneal_store::{
    is_quarantine_error, ActionCache, GcPolicy, MaintenancePolicy, Store, StoredResult,
};

fn simple_result(output: &str, payload: &[u8]) -> StoredResult {
    StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([(output.to_owned(), Digest::of(payload))]),
        provenance: None,
    }
}

fn trigger_key_quarantine(cache: &ActionCache, key: &Digest, tag: &str) {
    let a = simple_result("out", format!("{tag}-alpha").as_bytes());
    let b = simple_result("out", format!("{tag}-beta").as_bytes());
    cache.insert(key, &a).unwrap();
    let err = cache.insert(key, &b).unwrap_err();
    assert!(
        is_quarantine_error(&err),
        "expected quarantine error: {err}"
    );
    assert!(cache.is_quarantined(key).unwrap());
}

fn family_marker_path(actions_root: &std::path::Path, family: &Digest) -> PathBuf {
    let hex = family.to_hex();
    actions_root
        .join("quarantine/families")
        .join(&hex[..2])
        .join(&hex[2..])
}

#[test]
fn sample_boundaries_fresh_per_lookup_and_monotonic_rates() {
    let fixed_key = Digest::of(b"fixed-sample-key");

    // 0% never samples; 100% (and above) always samples.
    for i in 0..1_000u32 {
        let varied = Digest::of(&i.to_le_bytes());
        assert!(!sample(&fixed_key, 0));
        assert!(!sample(&varied, 0));
        assert!(sample(&fixed_key, 100));
        assert!(sample(&varied, 100));
        assert!(sample(&fixed_key, 255));
    }

    // Fresh per lookup for the exact same key: repeated 50% draws produce both
    // true and false with an observed rate comfortably around 50%.
    let draws = 4_000usize;
    let hits_10 = (0..draws).filter(|_| sample(&fixed_key, 10)).count();
    let hits_50 = (0..draws).filter(|_| sample(&fixed_key, 50)).count();
    let hits_90 = (0..draws).filter(|_| sample(&fixed_key, 90)).count();

    assert!(
        (200..=640).contains(&hits_10),
        "10% sample out of wide bounds: {hits_10}/{draws}"
    );
    assert!(
        (1_600..=2_400).contains(&hits_50),
        "50% sample out of wide bounds: {hits_50}/{draws}"
    );
    assert!(
        (3_360..=3_800).contains(&hits_90),
        "90% sample out of wide bounds: {hits_90}/{draws}"
    );
    assert!(
        hits_10 < hits_50 && hits_50 < hits_90,
        "expected monotonic sample counts: {hits_10} < {hits_50} < {hits_90}"
    );

    // Concurrent calls on the same key stay independent and never contend.
    let barrier = Arc::new(Barrier::new(8));
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..8 {
            let barrier = Arc::clone(&barrier);
            handles.push(scope.spawn(move || {
                barrier.wait();
                let mut trues = 0usize;
                for _ in 0..500 {
                    if sample(&fixed_key, 50) {
                        trues += 1;
                    }
                }
                trues
            }));
        }
        for h in handles {
            let trues = h.join().unwrap();
            assert!(
                (150..=350).contains(&trues),
                "thread 50% sample out of bounds: {trues}/500"
            );
        }
    });
}

#[test]
fn family_quarantine_requires_evidence_persists_versioned_marker_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_dir = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_dir).unwrap();

    let fam_a = Digest::of(b"family-alpha");
    let fam_b = Digest::of(b"family-beta");
    let unquarantined_key = Digest::of(b"never-conflicted-key");
    let key_a1 = Digest::of(b"conflicted-key-a1");
    let key_a2 = Digest::of(b"conflicted-key-a2");
    let key_b = Digest::of(b"conflicted-key-b");

    // Read-only queries on a clean cache do not create `quarantine/families`.
    assert!(!cache.family_quarantined(&fam_a).unwrap());
    assert!(cache.list_quarantined_families().unwrap().is_empty());
    assert!(!actions_dir.join("quarantine/families").exists());

    // Without conflict evidence on the triggering key, quarantine_family does not persist.
    cache.quarantine_family(&fam_a, &unquarantined_key).unwrap();
    assert!(!cache.family_quarantined(&fam_a).unwrap());
    assert!(cache.list_quarantined_families().unwrap().is_empty());

    // Real conflict on key_a1 backs the family marker.
    trigger_key_quarantine(&cache, &key_a1, "a1");
    cache.quarantine_family(&fam_a, &key_a1).unwrap();
    assert!(cache.family_quarantined(&fam_a).unwrap());
    assert!(!cache.family_quarantined(&fam_b).unwrap());
    assert_eq!(
        cache.list_quarantined_families().unwrap(),
        vec![(fam_a, key_a1)]
    );

    // Key-level APIs remain cleanly isolated from family markers.
    let key_records = cache.list_quarantined().unwrap();
    assert_eq!(key_records.len(), 1);
    assert_eq!(key_records[0].key, key_a1);
    assert!(cache.list_entries().unwrap().is_empty());

    // Verify atomic versioned on-disk format.
    let marker_text = fs::read_to_string(family_marker_path(&actions_dir, &fam_a)).unwrap();
    assert!(
        marker_text.starts_with("anneal-family-quarantine-v1\n"),
        "unexpected marker format:\n{marker_text}"
    );
    assert!(marker_text.contains(&format!("family {}\n", fam_a.to_hex())));
    assert!(marker_text.contains(&format!("key {}\n", key_a1.to_hex())));
    assert!(marker_text.contains("detected_at "));
    assert!(marker_text.contains("reason "));

    // Idempotent: a second quarantined key for the same family preserves the first triggering key.
    trigger_key_quarantine(&cache, &key_a2, "a2");
    cache.quarantine_family(&fam_a, &key_a2).unwrap();
    assert_eq!(
        cache.list_quarantined_families().unwrap(),
        vec![(fam_a, key_a1)]
    );

    // Second family is listed in deterministic sorted order.
    trigger_key_quarantine(&cache, &key_b, "b");
    cache.quarantine_family(&fam_b, &key_b).unwrap();
    let mut expected = vec![(fam_a, key_a1), (fam_b, key_b)];
    expected.sort();
    assert_eq!(cache.list_quarantined_families().unwrap(), expected);

    // Reopening from disk preserves everything.
    let reopened = ActionCache::open(&actions_dir).unwrap();
    assert!(reopened.family_quarantined(&fam_a).unwrap());
    assert!(reopened.family_quarantined(&fam_b).unwrap());
    assert_eq!(reopened.list_quarantined_families().unwrap(), expected);
}

#[test]
fn family_quarantine_survives_restart_gc_maintenance_and_concurrent_activity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".anneal");
    let family = Digest::of(b"durable-family-across-gc");
    let trigger_key = Digest::of(b"durable-trigger-key");
    let normal_key = Digest::of(b"evictable-normal-key");

    {
        let store = Store::open(&root).unwrap();
        let guard = store.lock().unwrap();
        let b_norm = store.cas().put(b"normal-payload").unwrap();
        guard
            .actions()
            .insert(
                &normal_key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".to_owned(), b_norm)]),
                    provenance: None,
                },
            )
            .unwrap();
        trigger_key_quarantine(guard.actions(), &trigger_key, "gc-durability");
        guard
            .actions()
            .quarantine_family(&family, &trigger_key)
            .unwrap();
    }

    let store = Store::open(&root).unwrap();
    let actions_dir = store.store_root().join("actions");

    // Age both the key quarantine record and the family marker by 365 days.
    let old = SystemTime::now() - Duration::from_secs(365 * 86_400);
    let key_hex = trigger_key.to_hex();
    let key_qpath = actions_dir
        .join("quarantine")
        .join(&key_hex[..2])
        .join(&key_hex[2..]);
    for p in [&key_qpath, &family_marker_path(&actions_dir, &family)] {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    // Aggressive GC evicts the normal entry but preserves key and family quarantine.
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
    assert_eq!(report.actions_removed, 1);
    drop(guard);

    // Automatic maintenance also preserves both.
    let _ = store
        .try_maintain(&MaintenancePolicy {
            max_bytes: Some(1),
            max_age: Some(Duration::from_secs(86_400)),
            ..Default::default()
        })
        .unwrap();

    let reopened = Store::open(&root).unwrap();
    assert!(reopened.actions().is_quarantined(&trigger_key).unwrap());
    assert!(reopened.actions().family_quarantined(&family).unwrap());
    assert_eq!(
        reopened.actions().list_quarantined_families().unwrap(),
        vec![(family, trigger_key)]
    );

    // Concurrent family writes, reads, listings, and active entry churn/GC stay race-free.
    let extra_families: Vec<(Digest, Digest)> = (0..8u32)
        .map(|i| {
            let f = Digest::of(format!("concurrent-fam-{i}").as_bytes());
            let k = Digest::of(format!("concurrent-key-{i}").as_bytes());
            trigger_key_quarantine(reopened.actions(), &k, &format!("conc-{i}"));
            (f, k)
        })
        .collect();

    let barrier = Arc::new(Barrier::new(10));
    thread::scope(|scope| {
        // 4 writer threads racing to record all 8 families.
        for _ in 0..4 {
            let actions = reopened.actions().clone();
            let barrier = Arc::clone(&barrier);
            let pairs = extra_families.clone();
            scope.spawn(move || {
                barrier.wait();
                for (f, k) in &pairs {
                    actions.quarantine_family(f, k).unwrap();
                }
            });
        }
        // 4 reader threads repeatedly probing family_quarantined and list_quarantined_families.
        for _ in 0..4 {
            let actions = reopened.actions().clone();
            let barrier = Arc::clone(&barrier);
            let pairs = extra_families.clone();
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..25 {
                    assert!(actions.family_quarantined(&family).unwrap());
                    let listed = actions.list_quarantined_families().unwrap();
                    assert!(listed.contains(&(family, trigger_key)));
                    for (f, _) in &pairs {
                        let _ = actions.family_quarantined(f).unwrap();
                    }
                }
            });
        }
        // 2 threads churning evictable entries and running GC concurrently with reads/writes.
        for worker in 0..2u32 {
            // Model independent workers. Each uses the store lock for CAS writes
            // so exclusive GC cannot sweep a publication in progress.
            let store_c = Store::open(&root).unwrap();
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for step in 0..10u32 {
                    let temp_key = Digest::of(format!("churn-{worker}-{step}").as_bytes());
                    let build = store_c.lock().unwrap();
                    let blob = store_c.cas().put(b"ephemeral").unwrap();
                    store_c
                        .actions()
                        .insert(
                            &temp_key,
                            &StoredResult {
                                exit_code: 0,
                                test_exit_code: None,
                                outputs: BTreeMap::from([("out".to_owned(), blob)]),
                                provenance: None,
                            },
                        )
                        .unwrap();
                    drop(build);
                    if let Ok(guard) = store_c.lock_exclusive_store() {
                        let _ = guard.gc(&GcPolicy {
                            dry_run: false,
                            max_age: Some(Duration::ZERO),
                            max_bytes: Some(0),
                            prune_warm: false,
                            warm_max_age: None,
                        });
                    }
                }
            });
        }
    });

    let listed = reopened.actions().list_quarantined_families().unwrap();
    assert_eq!(listed.len(), 9);
    assert!(listed.contains(&(family, trigger_key)));
    for (f, k) in extra_families {
        assert!(reopened.actions().family_quarantined(&f).unwrap());
        assert!(listed.contains(&(f, k)));
    }
}

#[test]
fn family_quarantine_handles_corruption_crash_debris_forged_evidence_and_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_dir = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_dir).unwrap();

    let valid_fam = Digest::of(b"valid-family");
    let valid_key = Digest::of(b"valid-key");
    trigger_key_quarantine(&cache, &valid_key, "valid");
    cache.quarantine_family(&valid_fam, &valid_key).unwrap();

    // 1. Corrupt markers (truncated, garbage UTF-8, invalid binary UTF-8, unknown version)
    //    degrade safely to `false`, are omitted from listing, and heal on next `quarantine_family`.
    let corrupt_cases: [(&str, &[u8]); 4] = [
        ("corrupt-truncated", b"anneal-family-quarantine-v1\nfamily "),
        ("corrupt-garbage", b"not a marker at all\n"),
        ("corrupt-binary", &[0xff, 0xfe, 0x00, 0x80]),
        (
            "corrupt-version",
            b"anneal-family-quarantine-v99\nfamily 0000\n",
        ),
    ];
    for (label, bytes) in corrupt_cases {
        let fam = Digest::of(label.as_bytes());
        let path = family_marker_path(&actions_dir, &fam);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();

        assert!(
            !cache.family_quarantined(&fam).unwrap(),
            "{label} should degrade to false"
        );
        assert_eq!(
            cache.list_quarantined_families().unwrap(),
            vec![(valid_fam, valid_key)],
            "{label} must not break listing of valid families"
        );

        // Healing overwrites corrupt marker atomically.
        cache.quarantine_family(&fam, &valid_key).unwrap();
        assert!(cache.family_quarantined(&fam).unwrap());
        fs::remove_file(&path).unwrap();
    }

    // 2. Orphaned crash temp file `.tmp.*` in shard dir is ignored.
    let valid_path = family_marker_path(&actions_dir, &valid_fam);
    fs::write(
        valid_path.parent().unwrap().join(".tmp.99999.0"),
        "partial write",
    )
    .unwrap();
    assert_eq!(
        cache.list_quarantined_families().unwrap(),
        vec![(valid_fam, valid_key)]
    );

    // 3. Copied marker whose filename digest != internal `family` digest is rejected.
    let mismatched_fam = Digest::of(b"mismatched-family");
    let mismatched_path = family_marker_path(&actions_dir, &mismatched_fam);
    fs::create_dir_all(mismatched_path.parent().unwrap()).unwrap();
    fs::copy(&valid_path, &mismatched_path).unwrap();
    assert!(!cache.family_quarantined(&mismatched_fam).unwrap());
    assert_eq!(
        cache.list_quarantined_families().unwrap(),
        vec![(valid_fam, valid_key)]
    );

    // 4. Forged marker pointing to a key with NO quarantine record is rejected.
    let forged_fam = Digest::of(b"forged-family");
    let nonexistent_key = Digest::of(b"nonexistent-trigger");
    let forged_path = family_marker_path(&actions_dir, &forged_fam);
    fs::create_dir_all(forged_path.parent().unwrap()).unwrap();
    fs::write(
        &forged_path,
        format!(
            "anneal-family-quarantine-v1\nfamily {}\nkey {}\ndetected_at 1700000000\nreason forged\n",
            forged_fam.to_hex(),
            nonexistent_key.to_hex()
        ),
    )
    .unwrap();
    assert!(!cache.family_quarantined(&forged_fam).unwrap());
    assert_eq!(
        cache.list_quarantined_families().unwrap(),
        vec![(valid_fam, valid_key)]
    );

    // 5. Marker whose triggering key's quarantine record was corrupted on disk is rejected.
    let broken_ev_fam = Digest::of(b"broken-evidence-family");
    let broken_ev_key = Digest::of(b"broken-evidence-key");
    trigger_key_quarantine(&cache, &broken_ev_key, "broken-ev");
    cache
        .quarantine_family(&broken_ev_fam, &broken_ev_key)
        .unwrap();
    assert!(cache.family_quarantined(&broken_ev_fam).unwrap());
    let bhex = broken_ev_key.to_hex();
    fs::write(
        actions_dir
            .join("quarantine")
            .join(&bhex[..2])
            .join(&bhex[2..]),
        "corrupted key quarantine record",
    )
    .unwrap();
    assert!(!cache.family_quarantined(&broken_ev_fam).unwrap());
    assert_eq!(
        cache.list_quarantined_families().unwrap(),
        vec![(valid_fam, valid_key)]
    );

    // 6. Symlink substituted at family marker path is rejected with InvalidData and skipped by listing.
    let sym_fam = Digest::of(b"symlink-family");
    let sym_path = family_marker_path(&actions_dir, &sym_fam);
    fs::create_dir_all(sym_path.parent().unwrap()).unwrap();
    symlink(&valid_path, &sym_path).unwrap();
    assert_eq!(
        cache.family_quarantined(&sym_fam).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        cache
            .quarantine_family(&sym_fam, &valid_key)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        cache.list_quarantined_families().unwrap(),
        vec![(valid_fam, valid_key)]
    );
}

#[test]
fn cross_process_family_quarantine_races_stay_durable_and_consistent() {
    const CHILD_DIR: &str = "ANNEAL_TEST_FAMILY_Q_DIR";
    const CHILD_TAG: &str = "ANNEAL_TEST_FAMILY_Q_TAG";
    let family = Digest::of(b"cross-process-shared-family");

    if let (Ok(dir), Ok(tag)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_TAG)) {
        let store = Store::open_split(
            PathBuf::from(&dir).join("store"),
            PathBuf::from(&dir).join(format!("local-{tag}")),
        )
        .unwrap();
        let _guard = store.lock().unwrap();
        let key = Digest::of(format!("cross-process-key-{tag}").as_bytes());
        trigger_key_quarantine(store.actions(), &key, &tag);
        store.actions().quarantine_family(&family, &key).unwrap();
        assert!(store.actions().family_quarantined(&family).unwrap());
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let _init = Store::open_split(tmp.path().join("store"), tmp.path().join("local-init")).unwrap();

    let spawn = |tag: &str| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cross_process_family_quarantine_races_stay_durable_and_consistent",
                "--nocapture",
            ])
            .env(CHILD_DIR, tmp.path())
            .env(CHILD_TAG, tag)
            .spawn()
            .unwrap()
    };
    let mut c1 = spawn("proc1");
    let mut c2 = spawn("proc2");
    assert!(c1.wait().unwrap().success());
    assert!(c2.wait().unwrap().success());

    let reopened =
        Store::open_split(tmp.path().join("store"), tmp.path().join("local-verify")).unwrap();
    assert!(reopened.actions().family_quarantined(&family).unwrap());
    let families = reopened.actions().list_quarantined_families().unwrap();
    assert_eq!(families.len(), 1);
    let k1 = Digest::of(b"cross-process-key-proc1");
    let k2 = Digest::of(b"cross-process-key-proc2");
    assert!(
        families[0] == (family, k1) || families[0] == (family, k2),
        "unexpected triggering key: {:?}",
        families[0]
    );
}
