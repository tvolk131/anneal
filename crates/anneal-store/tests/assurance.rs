//! Targeted tests for cache assurance tiers, durable validation evidence,
//! invalidation, corruption/symlink hardening, quarantine precedence, restarts,
//! and concurrency in `anneal-store`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use anneal_core::Digest;
use anneal_store::assurance::{Assurance, Minimum};
use anneal_store::{
    is_quarantine_error, quarantine_error, ActionCache, CacheTier, EnforcementGrade, GcPolicy,
    MaintenancePolicy, Provenance, Store, StoredResult, Verify,
};

fn prov(platform: &str, grade: EnforcementGrade, tier: CacheTier, warm_state: bool) -> Provenance {
    Provenance {
        platform: platform.to_owned(),
        grade,
        tier,
        warm_state,
    }
}

fn cold_result(output: &str, payload: &[u8]) -> StoredResult {
    StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([(output.to_owned(), Digest::of(payload))]),
        provenance: Some(prov(
            "linux-x86_64",
            EnforcementGrade::Enforced,
            CacheTier::Promotable,
            false,
        )),
    }
}

fn assurance_path(actions_root: &std::path::Path, key: &Digest) -> PathBuf {
    let hex = key.to_hex();
    actions_root
        .join("assurance")
        .join(&hex[..2])
        .join(&hex[2..])
}

#[test]
fn assurance_and_minimum_strings_parsing_and_tier_matrix() {
    assert_eq!(Assurance::Unclassified.as_str(), "unclassified");
    assert_eq!(Assurance::Declared.as_str(), "declared");
    assert_eq!(Assurance::Validated.as_str(), "validated");
    assert_eq!(Assurance::Controlled.as_str(), "controlled");
    assert_eq!(Assurance::Pinned.as_str(), "pinned");
    assert_eq!(Assurance::Quarantined.as_str(), "quarantined");

    for (raw, expected) in [
        ("declared", Minimum::Declared),
        ("validated", Minimum::Validated),
        ("controlled", Minimum::Controlled),
        ("pinned", Minimum::Pinned),
    ] {
        assert_eq!(Minimum::parse(raw), Ok(expected));
        assert_eq!(expected.as_str(), raw);
        assert_eq!(expected.to_string(), raw);
    }

    for invalid in [
        "",
        "unclassified",
        "quarantined",
        "Declared",
        "VALIDATED",
        " declared",
        "declared ",
        "pinned\n",
        "unknown",
    ] {
        assert!(
            Minimum::parse(invalid).is_err(),
            "expected parse error for {invalid:?}"
        );
    }

    let levels = [
        Assurance::Unclassified,
        Assurance::Declared,
        Assurance::Validated,
        Assurance::Controlled,
        Assurance::Pinned,
        Assurance::Quarantined,
    ];
    let matrix = [
        (Minimum::Declared, [false, true, true, true, true, false]),
        (Minimum::Validated, [false, false, true, true, true, false]),
        (
            Minimum::Controlled,
            [false, false, false, true, true, false],
        ),
        (Minimum::Pinned, [false, false, false, false, true, false]),
    ];

    for (minimum, expected_row) in matrix {
        for (level, expected) in levels.into_iter().zip(expected_row) {
            assert_eq!(
                minimum.allows(level),
                expected,
                "{minimum:?}.allows({level:?}) should be {expected}"
            );
        }
    }
}

#[test]
fn record_validation_persists_without_creating_cache_hit_and_survives_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".anneal");
    let key = Digest::of(b"validated-key");
    let res = cold_result("bin", b"deterministic-binary");

    {
        let store = Store::open(&root).unwrap();
        let cache = store.actions();
        assert!(!cache.is_validated(&key, &res).unwrap());

        cache.record_validation(&key, &res, 2).unwrap();
        assert!(cache.is_validated(&key, &res).unwrap());

        // Validation evidence is optional and MUST NEVER create a cache hit on its own.
        assert_eq!(cache.lookup(&key).unwrap(), None);
        assert_eq!(
            cache
                .lookup_verified(&key, store.cas(), Verify::Stats)
                .unwrap(),
            None
        );
        assert!(cache.list_entries().unwrap().is_empty());
        assert_eq!(store.stats().unwrap().actions_count, 0);

        // Provenance differences (e.g. different host/tier or missing provenance)
        // still match the exact validated result digests and statuses.
        let mut other_prov = res.clone();
        other_prov.provenance = Some(prov(
            "macos-aarch64",
            EnforcementGrade::LoudBestEffort,
            CacheTier::Local,
            false,
        ));
        assert!(cache.is_validated(&key, &other_prov).unwrap());

        let mut no_prov = res.clone();
        no_prov.provenance = None;
        assert!(cache.is_validated(&key, &no_prov).unwrap());

        // Re-recording with higher replicates upgrades cleanly; lower replicates does not regress.
        cache.record_validation(&key, &res, 4).unwrap();
        let record_text =
            fs::read_to_string(assurance_path(&store.store_root().join("actions"), &key)).unwrap();
        assert!(record_text.contains("\nreplicates 4\n"), "{record_text}");

        cache.record_validation(&key, &res, 2).unwrap();
        let record_text =
            fs::read_to_string(assurance_path(&store.store_root().join("actions"), &key)).unwrap();
        assert!(record_text.contains("\nreplicates 4\n"), "{record_text}");
    }

    // Reopen fresh Store over same directory: validation survives restart, still no hit.
    let reopened = Store::open(&root).unwrap();
    assert!(reopened.actions().is_validated(&key, &res).unwrap());
    assert_eq!(reopened.actions().lookup(&key).unwrap(), None);
}

#[test]
fn record_validation_rejects_insufficient_replicates_failures_warm_state_and_bad_names() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();
    let key = Digest::of(b"rejection-cases");
    let ok = cold_result("out", b"payload");

    // Fewer than 2 replicates.
    for replicates in [0, 1] {
        let err = cache.record_validation(&key, &ok, replicates).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    }

    // Non-zero exit_code.
    let mut failed_exit = ok.clone();
    failed_exit.exit_code = 1;
    let err = cache.record_validation(&key, &failed_exit, 2).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

    // Non-zero test_exit_code.
    let mut failed_test = ok.clone();
    failed_test.test_exit_code = Some(1);
    let err = cache.record_validation(&key, &failed_test, 2).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

    // Warm-state provenance cannot attest cold validation.
    let mut warm = ok.clone();
    warm.provenance = Some(prov(
        "linux-x86_64",
        EnforcementGrade::Enforced,
        CacheTier::Promotable,
        true,
    ));
    let err = cache.record_validation(&key, &warm, 2).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

    // Invalid output names.
    for bad_name in ["", "has space", "has\nnewline", "has\ttab"] {
        let bad = StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([(bad_name.to_owned(), Digest::of(b"x"))]),
            provenance: None,
        };
        let err = cache.record_validation(&key, &bad, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    }

    // None of the rejected calls wrote a validation record.
    assert!(!cache.is_validated(&key, &ok).unwrap());
    assert!(!assurance_path(&tmp.path().join("actions"), &key).exists());
}

#[test]
fn validation_is_strictly_bound_to_key_statuses_and_exact_output_digests() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();

    let key = Digest::of(b"exact-binding-key");
    let other_key = Digest::of(b"different-key");
    let res = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("a".to_owned(), Digest::of(b"alpha")),
            ("b".to_owned(), Digest::of(b"beta")),
        ]),
        provenance: None,
    };
    cache.record_validation(&key, &res, 2).unwrap();
    assert!(cache.is_validated(&key, &res).unwrap());

    // Different key does not inherit validation.
    assert!(!cache.is_validated(&other_key, &res).unwrap());

    // Different output digest.
    let mut diff_digest = res.clone();
    diff_digest
        .outputs
        .insert("a".to_owned(), Digest::of(b"alpha-mutated"));
    assert!(!cache.is_validated(&key, &diff_digest).unwrap());

    // Missing output.
    let mut missing_out = res.clone();
    missing_out.outputs.remove("b");
    assert!(!cache.is_validated(&key, &missing_out).unwrap());

    // Extra output.
    let mut extra_out = res.clone();
    extra_out
        .outputs
        .insert("c".to_owned(), Digest::of(b"gamma"));
    assert!(!cache.is_validated(&key, &extra_out).unwrap());

    // Renamed output with same digest.
    let renamed = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("a".to_owned(), Digest::of(b"alpha")),
            ("b_renamed".to_owned(), Digest::of(b"beta")),
        ]),
        provenance: None,
    };
    assert!(!cache.is_validated(&key, &renamed).unwrap());

    // Status binding: test_exit_code None vs Some(0), non-zero exit_code, non-zero test_exit_code.
    let mut with_test_zero = res.clone();
    with_test_zero.test_exit_code = Some(0);
    assert!(!cache.is_validated(&key, &with_test_zero).unwrap());

    let mut non_zero_exit = res.clone();
    non_zero_exit.exit_code = 2;
    assert!(!cache.is_validated(&key, &non_zero_exit).unwrap());

    // Volatile diagnostic names (`results.txt`, `__meta__`) still require exact
    // digest equality for validation evidence.
    let test_key = Digest::of(b"test-exact-binding");
    let test_pass_1 = StoredResult {
        exit_code: 0,
        test_exit_code: Some(0),
        outputs: BTreeMap::from([("results.txt".to_owned(), Digest::of(b"ok in 0.01s"))]),
        provenance: None,
    };
    let test_pass_2 = StoredResult {
        exit_code: 0,
        test_exit_code: Some(0),
        outputs: BTreeMap::from([("results.txt".to_owned(), Digest::of(b"ok in 0.09s"))]),
        provenance: None,
    };
    cache.record_validation(&test_key, &test_pass_1, 2).unwrap();
    assert!(cache.is_validated(&test_key, &test_pass_1).unwrap());
    assert!(!cache.is_validated(&test_key, &test_pass_2).unwrap());

    let rustc_key = Digest::of(b"rustc-exact-binding");
    let rustc_1 = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("file:lib.rlib".to_owned(), Digest::of(b"rlib-bytes")),
            ("__meta__".to_owned(), Digest::of(b"meta-1")),
        ]),
        provenance: None,
    };
    let rustc_2 = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("file:lib.rlib".to_owned(), Digest::of(b"rlib-bytes")),
            ("__meta__".to_owned(), Digest::of(b"meta-2")),
        ]),
        provenance: None,
    };
    cache.record_validation(&rustc_key, &rustc_1, 2).unwrap();
    assert!(cache.is_validated(&rustc_key, &rustc_1).unwrap());
    assert!(!cache.is_validated(&rustc_key, &rustc_2).unwrap());

    // Empty outputs map is valid and strictly bound.
    let empty_key = Digest::of(b"empty-outputs-key");
    let empty_res = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::new(),
        provenance: None,
    };
    cache.record_validation(&empty_key, &empty_res, 2).unwrap();
    assert!(cache.is_validated(&empty_key, &empty_res).unwrap());
    assert!(!cache
        .is_validated(&empty_key, &cold_result("out", b"x"))
        .unwrap());
}

#[test]
fn quarantine_always_wins_over_validation_and_conflicting_validation_quarantines() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_root = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_root).unwrap();

    // 1. Existing validation is invalidated when a later insert conflicts and quarantines the key.
    let key1 = Digest::of(b"validated-then-quarantined");
    let res_a = cold_result("bin", b"alpha");
    let res_b = cold_result("bin", b"beta");
    cache.insert(&key1, &res_a).unwrap();
    cache.record_validation(&key1, &res_a, 2).unwrap();
    assert!(cache.is_validated(&key1, &res_a).unwrap());

    let err = cache.insert(&key1, &res_b).unwrap_err();
    assert!(is_quarantine_error(&err));
    assert!(cache.is_quarantined(&key1).unwrap());
    assert!(!cache.is_validated(&key1, &res_a).unwrap());
    assert!(!assurance_path(&actions_root, &key1).exists());

    // Future record_validation on quarantined key is refused.
    let err = cache.record_validation(&key1, &res_a, 3).unwrap_err();
    assert!(is_quarantine_error(&err));
    assert!(quarantine_error(&err).unwrap().already_quarantined);
    assert!(!cache.is_validated(&key1, &res_a).unwrap());

    // 2. Stray validation file left beside a quarantine record (simulated crash) still returns false.
    let key2 = Digest::of(b"stray-validation-beside-quarantine");
    cache.record_validation(&key2, &res_a, 2).unwrap();
    let saved_evidence = fs::read_to_string(assurance_path(&actions_root, &key2)).unwrap();
    cache
        .quarantine(&key2, &res_a, &res_b, "observed conflict")
        .unwrap();
    assert!(!assurance_path(&actions_root, &key2).exists());

    let stray = assurance_path(&actions_root, &key2);
    fs::create_dir_all(stray.parent().unwrap()).unwrap();
    fs::write(&stray, saved_evidence).unwrap();
    assert!(cache.is_quarantined(&key2).unwrap());
    assert!(!cache.is_validated(&key2, &res_a).unwrap());

    // Attempting to record_validation cleans up the stray file and still rejects.
    let err = cache.record_validation(&key2, &res_a, 2).unwrap_err();
    assert!(is_quarantine_error(&err));
    assert!(!stray.exists());

    // 3. Recording validation that conflicts with an active cache entry quarantines the key.
    let key3 = Digest::of(b"active-entry-vs-validation-conflict");
    cache.insert(&key3, &res_a).unwrap();
    let err = cache.record_validation(&key3, &res_b, 2).unwrap_err();
    assert!(is_quarantine_error(&err));
    assert!(!quarantine_error(&err).unwrap().already_quarantined);
    assert!(cache.is_quarantined(&key3).unwrap());
    assert_eq!(cache.lookup(&key3).unwrap(), None);
    assert!(!cache.is_validated(&key3, &res_a).unwrap());
    assert!(!cache.is_validated(&key3, &res_b).unwrap());

    // 4. Recording validation that conflicts with a prior validation record quarantines the key.
    let key4 = Digest::of(b"validation-vs-validation-conflict");
    cache.record_validation(&key4, &res_a, 2).unwrap();
    let err = cache.record_validation(&key4, &res_b, 2).unwrap_err();
    assert!(is_quarantine_error(&err));
    assert!(cache.is_quarantined(&key4).unwrap());
    assert!(!cache.is_validated(&key4, &res_a).unwrap());
    assert!(!cache.is_validated(&key4, &res_b).unwrap());
    assert!(!assurance_path(&actions_root, &key4).exists());
}

#[test]
fn corrupt_truncated_wrong_version_and_forged_evidence_degrade_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_root = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_root).unwrap();

    let key = Digest::of(b"corruption-target");
    let other_key = Digest::of(b"other-valid-key");
    let res = cold_result("out", b"good-bytes");

    cache.record_validation(&key, &res, 2).unwrap();
    let valid_text = fs::read_to_string(assurance_path(&actions_root, &key)).unwrap();
    assert!(valid_text.starts_with("anneal-assurance-v1\n"));

    let path = assurance_path(&actions_root, &key);

    // 1. Corrupt / truncated / wrong version / invalid fields / forged payloads all return Ok(false).
    let tampered_cases = [
        String::new(),
        "garbage\n".to_owned(),
        valid_text.replace("anneal-assurance-v1", "anneal-assurance-v2"),
        valid_text.replace("anneal-assurance-v1", "anneal-assurance-v0"),
        valid_text.replace("replicates 2", "replicates 1"),
        valid_text.replace("replicates 2", "replicates 0"),
        valid_text.replace("exit 0", "exit 1"),
        valid_text.replace(&key.to_hex(), &other_key.to_hex()),
        // Truncate last line (output digest missing -> result_digest mismatch).
        valid_text
            .lines()
            .take(valid_text.lines().count() - 1)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
        // Extra unknown trailing line.
        format!("{valid_text}extra_field foo\n"),
        // Duplicate replicates line.
        format!("{valid_text}replicates 3\n"),
        // Flip a hex char in result_digest.
        valid_text
            .lines()
            .map(|line| {
                if let Some(hex) = line.strip_prefix("result_digest ") {
                    let flipped = if hex.starts_with('0') { "1" } else { "0" };
                    format!("result_digest {flipped}{}", &hex[1..])
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    ];

    for (idx, payload) in tampered_cases.iter().enumerate() {
        fs::write(&path, payload).unwrap();
        assert!(
            !cache.is_validated(&key, &res).unwrap(),
            "tampered case {idx} must not validate:\n{payload}"
        );
    }

    // Non-UTF-8 bytes also degrade safely to Ok(false).
    fs::write(&path, [0xff, 0xfe, 0x00, 0x80]).unwrap();
    assert!(!cache.is_validated(&key, &res).unwrap());

    // Valid record copied from another key's path must NOT validate `key`.
    cache.record_validation(&other_key, &res, 2).unwrap();
    let other_text = fs::read_to_string(assurance_path(&actions_root, &other_key)).unwrap();
    fs::write(&path, other_text).unwrap();
    assert!(!cache.is_validated(&key, &res).unwrap());

    // Re-recording validation cleanly replaces corrupt regular file.
    cache.record_validation(&key, &res, 2).unwrap();
    assert!(cache.is_validated(&key, &res).unwrap());
}

#[test]
fn symlinks_and_non_regular_files_are_refused_on_read_and_write() {
    let key = Digest::of(b"symlink-key");
    let res = cold_result("out", b"payload");

    // Prepare a real valid record outside the target store to point symlinks at.
    let donor = tempfile::tempdir().unwrap();
    let donor_cache = ActionCache::open(donor.path().join("actions")).unwrap();
    donor_cache.record_validation(&key, &res, 2).unwrap();
    let donor_file = assurance_path(&donor.path().join("actions"), &key);
    let donor_shard = donor_file.parent().unwrap().to_path_buf();
    let donor_assurance = donor.path().join("actions/assurance");

    // 1. Symlink at the record file path.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        let path = assurance_path(&actions_root, &key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(&donor_file, &path).unwrap();

        assert!(!cache.is_validated(&key, &res).unwrap());
        let err = cache.record_validation(&key, &res, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }

    // 2. Symlink at the shard directory.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        let shard = assurance_path(&actions_root, &key)
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(shard.parent().unwrap()).unwrap();
        symlink(&donor_shard, &shard).unwrap();

        assert!(!cache.is_validated(&key, &res).unwrap());
        let err = cache.record_validation(&key, &res, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }

    // 3. Symlink at the assurance root directory.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        symlink(&donor_assurance, actions_root.join("assurance")).unwrap();

        assert!(!cache.is_validated(&key, &res).unwrap());
        let err = cache.record_validation(&key, &res, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }

    // 4. Directory at the record file path.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        let path = assurance_path(&actions_root, &key);
        fs::create_dir_all(&path).unwrap();

        assert!(!cache.is_validated(&key, &res).unwrap());
        let err = cache.record_validation(&key, &res, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }
}

#[test]
fn gc_and_remove_entry_evict_active_entry_without_turning_evidence_into_hit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".anneal");
    let key = Digest::of(b"gc-eviction-assurance");

    let store = Store::open(&root).unwrap();
    let blob = store.cas().put(b"gc-payload").unwrap();
    let res = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), blob)]),
        provenance: None,
    };

    store.actions().insert(&key, &res).unwrap();
    store.actions().record_validation(&key, &res, 2).unwrap();
    assert!(store.actions().is_validated(&key, &res).unwrap());
    assert_eq!(store.actions().lookup(&key).unwrap(), Some(res.clone()));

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

    let _ = store
        .try_maintain(&MaintenancePolicy {
            max_bytes: Some(1),
            max_age: Some(Duration::from_secs(86_400)),
            ..Default::default()
        })
        .unwrap();

    // Active entry is gone; evidence alone never synthesizes a hit.
    let reopened = Store::open(&root).unwrap();
    assert_eq!(reopened.actions().lookup(&key).unwrap(), None);
    assert_eq!(
        reopened
            .actions()
            .lookup_verified(&key, reopened.cas(), Verify::Stats)
            .unwrap(),
        None
    );
    // Evidence itself remains valid if the exact same result is later observed again.
    assert!(reopened.actions().is_validated(&key, &res).unwrap());
}

#[test]
fn concurrent_identical_and_conflicting_validations_are_race_free() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_root = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_root).unwrap();

    // 1. Concurrent identical validations across 16 threads with varying replicate counts.
    let key_ok = Digest::of(b"concurrent-same-validation");
    let res_ok = cold_result("out", b"same");
    let threads = 16usize;
    let barrier = Arc::new(Barrier::new(threads));

    thread::scope(|scope| {
        let mut handles = Vec::new();
        for idx in 0..threads {
            let cache = cache.clone();
            let barrier = Arc::clone(&barrier);
            let res = res_ok.clone();
            handles.push(scope.spawn(move || {
                let replicates = 2 + (idx as u32 % 5);
                barrier.wait();
                cache.record_validation(&key_ok, &res, replicates)
            }));
        }
        for h in handles {
            h.join()
                .unwrap()
                .expect("concurrent identical record_validation must succeed");
        }
    });

    assert!(!cache.is_quarantined(&key_ok).unwrap());
    assert!(cache.is_validated(&key_ok, &res_ok).unwrap());
    let text = fs::read_to_string(assurance_path(&actions_root, &key_ok)).unwrap();
    assert!(
        text.contains("\nreplicates 6\n"),
        "highest replicate count should win: {text}"
    );

    // 2. Concurrent conflicting validations across 12 threads atomically quarantine.
    let res_a = cold_result("out", b"payload-a");
    let res_b = cold_result("out", b"payload-b");
    for round in 0..6u32 {
        let key = Digest::of(format!("concurrent-conflict-validation-{round}").as_bytes());
        let workers = 12usize;
        let barrier = Arc::new(Barrier::new(workers));

        let outcomes: Vec<io::Result<()>> = thread::scope(|scope| {
            let mut handles = Vec::new();
            for idx in 0..workers {
                let cache = cache.clone();
                let barrier = Arc::clone(&barrier);
                let candidate = if idx % 2 == 0 {
                    res_a.clone()
                } else {
                    res_b.clone()
                };
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    cache.record_validation(&key, &candidate, 2)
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
        assert!(!cache.is_validated(&key, &res_a).unwrap());
        assert!(!cache.is_validated(&key, &res_b).unwrap());
    }
}

#[test]
fn cross_process_validation_persists_across_shared_store() {
    const CHILD_DIR: &str = "ANNEAL_TEST_ASSURANCE_DIR";
    const CHILD_REPLICATES: &str = "ANNEAL_TEST_ASSURANCE_REPLICATES";
    let key = Digest::of(b"cross-process-assurance-key");
    let res = cold_result("bin", b"cross-process-deterministic");

    if let (Ok(dir), Ok(reps)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_REPLICATES)) {
        let store = Store::open_split(
            PathBuf::from(&dir).join("store"),
            PathBuf::from(&dir).join(format!("local-{}", std::process::id())),
        )
        .unwrap();
        let _guard = store.lock().unwrap();
        let reps: u32 = reps.parse().unwrap();
        store.actions().record_validation(&key, &res, reps).unwrap();
        assert!(store.actions().is_validated(&key, &res).unwrap());
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let _init = Store::open_split(tmp.path().join("store"), tmp.path().join("local-init")).unwrap();

    let spawn = |reps: &str| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cross_process_validation_persists_across_shared_store",
                "--nocapture",
            ])
            .env(CHILD_DIR, tmp.path())
            .env(CHILD_REPLICATES, reps)
            .spawn()
            .unwrap()
    };
    let mut c1 = spawn("2");
    let mut c2 = spawn("3");
    assert!(c1.wait().unwrap().success());
    assert!(c2.wait().unwrap().success());

    let reopened =
        Store::open_split(tmp.path().join("store"), tmp.path().join("local-verify")).unwrap();
    assert!(reopened.actions().is_validated(&key, &res).unwrap());
    assert_eq!(reopened.actions().lookup(&key).unwrap(), None);
}

#[test]
fn validation_remains_a_conflict_witness_without_an_active_entry() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(dir.path()).unwrap();
    let original = cold_result("file", b"original");
    let different = cold_result("file", b"different");
    for (i, publish) in [false, true].into_iter().enumerate() {
        let key = Digest::of(&[i as u8]);
        cache.record_validation(&key, &original, 2).unwrap();
        cache.check_without_insert(&key, &original).unwrap();
        assert!(cache.lookup(&key).unwrap().is_none());
        if publish {
            cache.insert(&key, &original).unwrap();
            cache.remove_entry(&key).unwrap();
        }
        let err = if publish {
            cache.insert(&key, &different)
        } else {
            cache.check_without_insert(&key, &different)
        }
        .unwrap_err();
        assert!(is_quarantine_error(&err));
        assert!(cache.is_quarantined(&key).unwrap());
        assert!(!cache.is_validated(&key, &original).unwrap());
        assert!(cache.lookup(&key).unwrap().is_none());
    }
}
