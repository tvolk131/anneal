//! Targeted tests for progressive empirical action-family evidence, automatic
//! demotion on conflict, privacy-safe host identity, multi-machine summary
//! export/merge/import, bounds, corruption/symlink hardening, GC durability,
//! and multi-thread / cross-process concurrency in `anneal-store`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;

use anneal_core::{Digest, DigestHasher};
use anneal_store::progress::{
    local_host_id, Progress, ProgressSummary, CORROBORATED_MIN_MACHINES, MAX_RECORD_BYTES,
    MAX_TRACKED_KEYS, MAX_TRACKED_MACHINES, MAX_TRACKED_REGRESSIONS, MIN_REPLICATES,
    PROGRESS_FORMAT, REPEATED_MIN_KEYS, REPEATED_MIN_REPLICATES, REPEATED_MIN_VALIDATIONS,
    SUSTAINED_MIN_KEYS, SUSTAINED_MIN_REPLICATES, SUSTAINED_MIN_SPAN_SECS,
    SUSTAINED_MIN_VALIDATIONS,
};
use anneal_store::{
    is_quarantine_error, ActionCache, CacheTier, EnforcementGrade, GcPolicy, MaintenancePolicy,
    Provenance, Store, StoredResult, Verify,
};

fn cold_result(output: &str, payload: &[u8]) -> StoredResult {
    StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([(output.to_owned(), Digest::of(payload))]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    }
}

fn validate_key(cache: &ActionCache, key: &Digest, tag: &str, replicates: u32) -> StoredResult {
    let res = cold_result("out", tag.as_bytes());
    cache.record_validation(key, &res, replicates).unwrap();
    res
}

fn trigger_key_quarantine(cache: &ActionCache, key: &Digest, tag: &str) {
    let a = cold_result("out", format!("{tag}-alpha").as_bytes());
    let b = cold_result("out", format!("{tag}-beta").as_bytes());
    cache.insert(key, &a).unwrap();
    let err = cache.insert(key, &b).unwrap_err();
    assert!(
        is_quarantine_error(&err),
        "expected quarantine error: {err}"
    );
    assert!(cache.is_quarantined(key).unwrap());
}

fn progress_path(actions_root: &Path, family: &Digest) -> PathBuf {
    let hex = family.to_hex();
    actions_root
        .join("progress")
        .join(&hex[..2])
        .join(&hex[2..])
}

/// Build a canonical `anneal-progress-v1` wire payload directly from the
/// documented spec to test multi-machine decode/merge/import interoperability.
fn build_wire_summary(
    family: Digest,
    keys: &[Digest],
    machines: &[(Digest, u64, u64, u64, u64)],
    regressions: &[(Digest, u64)],
) -> String {
    let key_set: BTreeSet<Digest> = keys.iter().copied().collect();
    let mut machine_map: BTreeMap<Digest, (u64, u64, u64, u64)> = BTreeMap::new();
    for &(id, v, r, fs_ts, ls_ts) in machines {
        machine_map.insert(id, (v, r, fs_ts, ls_ts));
    }
    let mut reg_map: BTreeMap<Digest, u64> = BTreeMap::new();
    for &(k, ts) in regressions {
        reg_map.insert(k, ts);
    }

    let mut first_seen = 0u64;
    let mut last_seen = 0u64;
    for &(_, _, fs_ts, ls_ts) in machine_map.values() {
        first_seen = if first_seen == 0 {
            fs_ts
        } else {
            first_seen.min(fs_ts)
        };
        last_seen = last_seen.max(ls_ts);
    }
    for &ts in reg_map.values() {
        first_seen = if first_seen == 0 {
            ts
        } else {
            first_seen.min(ts)
        };
        last_seen = last_seen.max(ts);
    }

    let mut h = DigestHasher::new();
    h.update(b"anneal-progress-digest-v1\0");
    h.update(family.as_bytes());
    h.update(&first_seen.to_le_bytes());
    h.update(&last_seen.to_le_bytes());
    h.update(&(key_set.len() as u64).to_le_bytes());
    for k in &key_set {
        h.update(k.as_bytes());
    }
    h.update(&(machine_map.len() as u64).to_le_bytes());
    for (id, (v, r, fs_ts, ls_ts)) in &machine_map {
        h.update(id.as_bytes());
        h.update(&v.to_le_bytes());
        h.update(&r.to_le_bytes());
        h.update(&fs_ts.to_le_bytes());
        h.update(&ls_ts.to_le_bytes());
    }
    h.update(&(reg_map.len() as u64).to_le_bytes());
    for (k, ts) in &reg_map {
        h.update(k.as_bytes());
        h.update(&ts.to_le_bytes());
    }
    let summary_digest = h.finalize();

    let mut out = format!(
        "{PROGRESS_FORMAT}\nfamily {}\nsummary_digest {}\nfirst_seen {}\nlast_seen {}\n",
        family.to_hex(),
        summary_digest.to_hex(),
        first_seen,
        last_seen,
    );
    for k in &key_set {
        out.push_str(&format!("key {}\n", k.to_hex()));
    }
    for (id, (v, r, fs_ts, ls_ts)) in &machine_map {
        out.push_str(&format!(
            "machine {} {} {} {} {}\n",
            id.to_hex(),
            v,
            r,
            fs_ts,
            ls_ts
        ));
    }
    for (k, ts) in &reg_map {
        out.push_str(&format!("regression {} {}\n", k.to_hex(), ts));
    }
    out
}

#[test]
fn stage_progression_thresholds_boundaries_and_demotion() {
    let default = Progress::default();
    assert_eq!(default.stage(), "unverified");
    assert_eq!(default.time_span_secs(), 0);

    // Fewer than MIN_REPLICATES stays unverified.
    let too_few_reps = Progress {
        distinct_keys: 1,
        validations: 1,
        replicates: u64::from(MIN_REPLICATES) - 1,
        machines: 1,
        regressions: 0,
        first_seen: 1_700_000_000,
        last_seen: 1_700_000_000,
    };
    assert_eq!(too_few_reps.stage(), "unverified");

    // First valid cold-replicated observation -> observed.
    let observed = Progress {
        distinct_keys: 1,
        validations: 1,
        replicates: u64::from(MIN_REPLICATES),
        machines: 1,
        regressions: 0,
        first_seen: 1_700_000_000,
        last_seen: 1_700_000_000,
    };
    assert_eq!(observed.stage(), "observed");

    // Repeated validations on only 1 key over 48h still stay observed (need input changes).
    let single_key_many_runs = Progress {
        distinct_keys: 1,
        validations: 50,
        replicates: 150,
        machines: 4,
        regressions: 0,
        first_seen: 1_700_000_000,
        last_seen: 1_700_200_000,
    };
    assert_eq!(single_key_many_runs.stage(), "observed");

    // Multiple input key changes -> repeated.
    let repeated = Progress {
        distinct_keys: REPEATED_MIN_KEYS,
        validations: REPEATED_MIN_VALIDATIONS,
        replicates: REPEATED_MIN_REPLICATES,
        machines: 1,
        regressions: 0,
        first_seen: 1_700_000_000,
        last_seen: 1_700_000_000,
    };
    assert_eq!(repeated.stage(), "repeated");

    // One second shy of SUSTAINED_MIN_SPAN_SECS stays repeated even across 2 machines.
    let shy_of_sustained = Progress {
        distinct_keys: SUSTAINED_MIN_KEYS,
        validations: SUSTAINED_MIN_VALIDATIONS,
        replicates: SUSTAINED_MIN_REPLICATES,
        machines: CORROBORATED_MIN_MACHINES,
        regressions: 0,
        first_seen: 1_700_000_000,
        last_seen: 1_700_000_000 + SUSTAINED_MIN_SPAN_SECS - 1,
    };
    assert_eq!(shy_of_sustained.stage(), "repeated");

    // Missing first_seen or inverted timestamps cannot fake time span.
    let zero_first_seen = Progress {
        first_seen: 0,
        last_seen: 1_700_000_000 + SUSTAINED_MIN_SPAN_SECS,
        ..shy_of_sustained
    };
    assert_eq!(zero_first_seen.time_span_secs(), 0);
    assert_eq!(zero_first_seen.stage(), "repeated");

    let inverted_timestamps = Progress {
        first_seen: 1_700_200_000,
        last_seen: 1_700_100_000,
        ..shy_of_sustained
    };
    assert_eq!(inverted_timestamps.time_span_secs(), 0);
    assert_eq!(inverted_timestamps.stage(), "repeated");

    // Sustained on a single machine.
    let sustained = Progress {
        distinct_keys: SUSTAINED_MIN_KEYS,
        validations: SUSTAINED_MIN_VALIDATIONS,
        replicates: SUSTAINED_MIN_REPLICATES,
        machines: 1,
        regressions: 0,
        first_seen: 1_700_000_000,
        last_seen: 1_700_000_000 + SUSTAINED_MIN_SPAN_SECS,
    };
    assert_eq!(sustained.stage(), "sustained");

    // Sustained across >= 2 machines -> corroborated.
    let corroborated = Progress {
        machines: CORROBORATED_MIN_MACHINES,
        ..sustained
    };
    assert_eq!(corroborated.stage(), "corroborated");

    // Any regression demotes EVERY stage to regressed.
    for mut p in [default, observed, repeated, sustained, corroborated] {
        p.regressions = 1;
        assert_eq!(p.stage(), "regressed");
    }
}

#[test]
fn record_progress_requires_validation_file_and_never_changes_admission_or_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".anneal");
    let family = Digest::of(b"family-compile");
    let k1 = Digest::of(b"compile-key-1");
    let k2 = Digest::of(b"compile-key-2");
    let k3 = Digest::of(b"compile-key-3");
    let k_unvalidated = Digest::of(b"compile-key-unvalidated");

    {
        let store = Store::open(&root).unwrap();
        let cache = store.actions();

        // Read-only queries on a clean store do not create actions/progress/.
        assert_eq!(cache.progress(&family).unwrap(), Progress::default());
        assert_eq!(cache.export_progress(&family).unwrap(), None);
        assert!(cache.list_progress().unwrap().is_empty());
        assert!(!store.store_root().join("actions/progress").exists());

        // Reject replicates < 2.
        for bad_reps in [0, 1] {
            let err = cache.record_progress(&family, &k1, bad_reps).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        }

        // Reject missing validation file.
        let err = cache.record_progress(&family, &k1, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert_eq!(cache.progress(&family).unwrap().stage(), "unverified");

        // Reject corrupt/forged validation file.
        let forged_val_path = store
            .store_root()
            .join("actions/assurance")
            .join(&k1.to_hex()[..2])
            .join(&k1.to_hex()[2..]);
        fs::create_dir_all(forged_val_path.parent().unwrap()).unwrap();
        fs::write(&forged_val_path, "anneal-assurance-v1\nforged\n").unwrap();
        let err = cache.record_progress(&family, &k1, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

        // Real exact validation succeeds; claiming more replicates than attested fails.
        let res1 = validate_key(cache, &k1, "k1", 2);
        let err = cache.record_progress(&family, &k1, 3).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

        // Recording progress after exact validation succeeds.
        cache.record_progress(&family, &k1, 2).unwrap();
        let p1 = cache.progress(&family).unwrap();
        assert_eq!(p1.distinct_keys, 1);
        assert_eq!(p1.validations, 1);
        assert_eq!(p1.replicates, 2);
        assert_eq!(p1.machines, 1);
        assert_eq!(p1.regressions, 0);
        assert!(p1.first_seen > 0);
        assert!(p1.last_seen >= p1.first_seen);
        assert_eq!(p1.stage(), "observed");

        // Re-validating the same key increments validations/replicates without inflating distinct_keys.
        validate_key(cache, &k1, "k1", 3);
        cache.record_progress(&family, &k1, 3).unwrap();
        let p2 = cache.progress(&family).unwrap();
        assert_eq!(p2.distinct_keys, 1);
        assert_eq!(p2.validations, 2);
        assert_eq!(p2.replicates, 5);
        assert_eq!(p2.machines, 1);
        assert_eq!(p2.stage(), "observed");

        // Validating two more distinct input keys advances the family to "repeated".
        validate_key(cache, &k2, "k2", 2);
        cache.record_progress(&family, &k2, 2).unwrap();
        validate_key(cache, &k3, "k3", 2);
        cache.record_progress(&family, &k3, 2).unwrap();
        let p3 = cache.progress(&family).unwrap();
        assert_eq!(p3.distinct_keys, 3);
        assert_eq!(p3.validations, 4);
        assert_eq!(p3.replicates, 9);
        assert_eq!(p3.machines, 1);
        assert_eq!(p3.regressions, 0);
        assert_eq!(p3.stage(), "repeated");

        // Progress MUST NEVER create cache hits or elevate unvalidated keys!
        assert_eq!(cache.lookup(&k1).unwrap(), None);
        assert_eq!(
            cache
                .lookup_verified(&k1, store.cas(), Verify::Stats)
                .unwrap(),
            None
        );
        assert!(cache.list_entries().unwrap().is_empty());
        assert_eq!(store.stats().unwrap().actions_count, 0);
        assert!(cache.is_validated(&k1, &res1).unwrap());
        assert!(!cache
            .is_validated(&k_unvalidated, &cold_result("out", b"unval"))
            .unwrap());

        // Progress survives active-entry insertion, removal, GC, and maintenance.
        let blob = store.cas().put(b"k1").unwrap();
        let mut entry = res1.clone();
        entry.outputs.insert("out".to_owned(), blob);
        cache.insert(&k1, &entry).unwrap();
        assert!(cache.remove_entry(&k1).unwrap());
        let guard = store.lock().unwrap();
        guard
            .gc(&GcPolicy {
                max_bytes: Some(0),
                ..GcPolicy::default()
            })
            .unwrap();
        drop(guard);
        store
            .try_maintain(&MaintenancePolicy {
                max_bytes: Some(1),
                ..MaintenancePolicy::default()
            })
            .unwrap();
        assert_eq!(cache.progress(&family).unwrap(), p3);
    }

    // Reopen store and confirm persistence and listing.
    let reopened = Store::open(&root).unwrap();
    let p = reopened.actions().progress(&family).unwrap();
    assert_eq!(p.distinct_keys, 3);
    assert_eq!(p.validations, 4);
    assert_eq!(p.replicates, 9);
    assert_eq!(p.machines, 1);
    assert_eq!(p.stage(), "repeated");
    assert_eq!(
        reopened.actions().list_progress().unwrap(),
        vec![(family, p)]
    );
}

#[test]
fn record_regression_requires_quarantine_evidence_and_demotes_permanently() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_dir = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_dir).unwrap();

    let family = Digest::of(b"family-flaky");
    let family_q_only = Digest::of(b"family-quarantine-marker-only");
    let family_fixed = Digest::of(b"family-fixed-v2");
    let k1 = Digest::of(b"flaky-k1");
    let k2 = Digest::of(b"flaky-k2");
    let k3 = Digest::of(b"flaky-k3");
    let k4 = Digest::of(b"flaky-k4");
    let k_bad_1 = Digest::of(b"flaky-bad-1");
    let k_bad_2 = Digest::of(b"flaky-bad-2");
    let k_unquarantined = Digest::of(b"never-quarantined");

    // Advance family to "repeated".
    for (k, tag) in [(k1, "k1"), (k2, "k2"), (k3, "k3")] {
        validate_key(&cache, &k, tag, 2);
        cache.record_progress(&family, &k, 2).unwrap();
    }
    assert_eq!(cache.progress(&family).unwrap().stage(), "repeated");

    // Missing quarantine evidence fails with InvalidInput without demoting family.
    let err = cache
        .record_regression(&family, &k_unquarantined)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert_eq!(cache.progress(&family).unwrap().stage(), "repeated");
    assert_eq!(cache.progress(&family).unwrap().regressions, 0);

    // Corrupt quarantine file fails with InvalidData.
    let corrupt_q_key = Digest::of(b"corrupt-q-key");
    let corrupt_q_path = actions_dir
        .join("quarantine")
        .join(&corrupt_q_key.to_hex()[..2])
        .join(&corrupt_q_key.to_hex()[2..]);
    fs::create_dir_all(corrupt_q_path.parent().unwrap()).unwrap();
    fs::write(&corrupt_q_path, "not a quarantine record").unwrap();
    let err = cache
        .record_regression(&family, &corrupt_q_key)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

    // Real quarantine on k_bad_1 enables record_regression and blocks record_progress on k_bad_1.
    trigger_key_quarantine(&cache, &k_bad_1, "bad1");
    let err = cache.record_progress(&family, &k_bad_1, 2).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

    cache.record_regression(&family, &k_bad_1).unwrap();
    let p_reg = cache.progress(&family).unwrap();
    assert_eq!(p_reg.regressions, 1);
    assert_eq!(p_reg.distinct_keys, 3);
    assert_eq!(p_reg.validations, 3);
    assert_eq!(p_reg.replicates, 6);
    assert_eq!(p_reg.stage(), "regressed");

    // Repeated record_regression on the same key is idempotent.
    cache.record_regression(&family, &k_bad_1).unwrap();
    assert_eq!(cache.progress(&family).unwrap().regressions, 1);

    // Second distinct quarantined key increments regressions.
    trigger_key_quarantine(&cache, &k_bad_2, "bad2");
    cache.record_regression(&family, &k_bad_2).unwrap();
    assert_eq!(cache.progress(&family).unwrap().regressions, 2);

    // Later validations on the same family cannot undo demotion.
    validate_key(&cache, &k4, "k4", 3);
    cache.record_progress(&family, &k4, 3).unwrap();
    let p_after = cache.progress(&family).unwrap();
    assert_eq!(p_after.distinct_keys, 4);
    assert_eq!(p_after.validations, 4);
    assert_eq!(p_after.replicates, 9);
    assert_eq!(p_after.regressions, 2);
    assert_eq!(p_after.stage(), "regressed");

    // Family quarantine marker alone (without explicit record_regression) also demotes progress & export.
    cache.quarantine_family(&family_q_only, &k_bad_1).unwrap();
    let pq = cache.progress(&family_q_only).unwrap();
    assert_eq!(pq.regressions, 1);
    assert_eq!(pq.stage(), "regressed");
    let exported_q = cache
        .export_progress(&family_q_only)
        .unwrap()
        .expect("quarantined family should export regression summary");
    assert_eq!(exported_q.progress().regressions, 1);
    assert_eq!(exported_q.progress().stage(), "regressed");

    // Fixing the rule produces a new family digest with a clean slate.
    assert_eq!(cache.progress(&family_fixed).unwrap().stage(), "unverified");
    validate_key(&cache, &k4, "k4", 2);
    cache.record_progress(&family_fixed, &k4, 2).unwrap();
    assert_eq!(cache.progress(&family_fixed).unwrap().stage(), "observed");
}

#[test]
fn privacy_safe_host_identity_is_stable_and_never_leaks_raw_host_info() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_dir = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_dir).unwrap();

    let host_a = local_host_id();
    let host_b = local_host_id();
    assert_eq!(host_a, host_b);

    let family = Digest::of(b"privacy-family");
    let key = Digest::of(b"privacy-key");
    validate_key(&cache, &key, "priv", 2);
    cache.record_progress(&family, &key, 2).unwrap();

    let raw_file = fs::read_to_string(progress_path(&actions_dir, &family)).unwrap();
    assert!(raw_file.starts_with(&format!("{PROGRESS_FORMAT}\n")));
    assert!(raw_file.contains(&host_a.to_hex()));

    // Verify raw workspace path never appears.
    let tmp_str = tmp.path().to_string_lossy();
    assert!(!raw_file.contains(tmp_str.as_ref()));

    // Verify raw hostname (if non-trivial) never appears in persisted or exported data.
    let mut buf = [0u8; 256];
    // SAFETY: valid buffer for gethostname.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc == 0 {
        buf[buf.len() - 1] = 0;
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(hostname) = std::str::from_utf8(&buf[..end]) {
            let trimmed = hostname.trim();
            if trimmed.len() >= 4
                && !trimmed
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                assert!(
                    // The public format identifier contains the Linux sandbox
                    // hostname "anneal". Only the payload can leak host data.
                    !raw_file
                        .strip_prefix(PROGRESS_FORMAT)
                        .unwrap()
                        .contains(trimmed),
                    "raw hostname leaked into progress record"
                );
            }
        }
    }

    // Exported summary round-trips identically and matches the on-disk wire format.
    let summary = cache.export_progress(&family).unwrap().unwrap();
    let encoded = summary.encode();
    assert_eq!(encoded, raw_file);
    assert_eq!(ProgressSummary::decode(&encoded).unwrap(), summary);
}

#[test]
fn multi_machine_summary_export_merge_and_import_reach_corroborated_and_preserve_demotion() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_dir = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_dir).unwrap();

    let family = Digest::of(b"multi-machine-family");
    let other_family = Digest::of(b"different-family");
    let k1 = Digest::of(b"mm-k1");
    let k2 = Digest::of(b"mm-k2");
    let k3 = Digest::of(b"mm-k3");
    let k4 = Digest::of(b"mm-k4");
    let k5 = Digest::of(b"mm-k5");

    // Machine A (local) validates k1, k2, k3.
    for (k, tag) in [(k1, "k1"), (k2, "k2"), (k3, "k3")] {
        validate_key(&cache, &k, tag, 2);
        cache.record_progress(&family, &k, 2).unwrap();
    }
    let summary_a = cache.export_progress(&family).unwrap().unwrap();
    assert_eq!(summary_a.family(), family);
    assert_eq!(summary_a.progress().stage(), "repeated");
    let base_ts = summary_a.progress().first_seen;

    // Machine B (distinct hashed host, 25 hours later) validated k3 (overlap), k4, k5.
    let host_b = Digest::of(b"remote-peer-host-b-hashed");
    assert_ne!(host_b, local_host_id());
    let wire_b = build_wire_summary(
        family,
        &[k3, k4, k5],
        &[(
            host_b,
            3,
            7,
            base_ts + SUSTAINED_MIN_SPAN_SECS + 100,
            base_ts + SUSTAINED_MIN_SPAN_SECS + 3600,
        )],
        &[],
    );
    let summary_b = ProgressSummary::decode(&wire_b).unwrap();
    assert_eq!(summary_b.progress().distinct_keys, 3);
    assert_eq!(summary_b.progress().machines, 1);
    assert_eq!(summary_b.progress().stage(), "repeated");

    // Pure in-memory merge is commutative, idempotent, deduplicates k3, and reaches corroborated.
    let merged_ab = summary_a.merge(&summary_b).unwrap();
    let merged_ba = summary_b.merge(&summary_a).unwrap();
    assert_eq!(merged_ab, merged_ba);
    assert_eq!(merged_ab.merge(&summary_a).unwrap(), merged_ab);
    assert_eq!(merged_ab.merge(&summary_b).unwrap(), merged_ab);
    assert_eq!(merged_ab.merge(&merged_ab).unwrap(), merged_ab);

    let mp = merged_ab.progress();
    assert_eq!(mp.distinct_keys, 5);
    assert_eq!(mp.validations, 6);
    assert_eq!(mp.replicates, 13);
    assert_eq!(mp.machines, 2);
    assert_eq!(mp.regressions, 0);
    assert!(mp.time_span_secs() >= SUSTAINED_MIN_SPAN_SECS);
    assert_eq!(mp.stage(), "corroborated");

    // Merging different families is rejected.
    let wire_other = build_wire_summary(
        other_family,
        &[k1],
        &[(host_b, 1, 2, base_ts, base_ts)],
        &[],
    );
    let summary_other = ProgressSummary::decode(&wire_other).unwrap();
    let err = summary_a.merge(&summary_other).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

    // Import Machine B into local ActionCache -> corroborated, idempotent on re-import.
    let imported = cache.import_progress(&summary_b).unwrap();
    assert_eq!(imported, mp);
    assert_eq!(cache.progress(&family).unwrap(), mp);
    assert_eq!(cache.import_progress(&summary_b).unwrap(), mp);

    // Importing Machine B MUST NOT grant exact validation or cache hits for k4/k5!
    assert!(!cache.is_validated(&k4, &cold_result("out", b"k4")).unwrap());
    assert_eq!(cache.lookup(&k4).unwrap(), None);

    // Importing a regressed summary from Machine C demotes progress without forging local quarantine.
    let bad_remote_key = Digest::of(b"remote-diverged-key");
    let wire_reg = build_wire_summary(
        family,
        &[],
        &[],
        &[(bad_remote_key, base_ts + SUSTAINED_MIN_SPAN_SECS + 5000)],
    );
    let summary_reg = ProgressSummary::decode(&wire_reg).unwrap();
    let after_reg = cache.import_progress(&summary_reg).unwrap();
    assert_eq!(after_reg.regressions, 1);
    assert_eq!(after_reg.stage(), "regressed");
    assert!(!cache.family_quarantined(&family).unwrap());
    assert!(!cache.is_quarantined(&bad_remote_key).unwrap());

    // Re-importing clean Machine B summary NEVER erases the regression.
    let still_reg = cache.import_progress(&summary_b).unwrap();
    assert_eq!(still_reg.regressions, 1);
    assert_eq!(still_reg.stage(), "regressed");
}

#[test]
fn corrupt_wrong_version_tampered_oversized_and_forged_evidence_degrade_safely() {
    let family = Digest::of(b"corrupt-family");
    let k1 = Digest::of(b"corrupt-k1");
    let h1 = Digest::of(b"corrupt-h1");

    let valid = build_wire_summary(
        family,
        &[k1],
        &[(h1, 1, 2, 1_700_000_000, 1_700_000_000)],
        &[],
    );
    assert!(ProgressSummary::decode(&valid).is_ok());

    // Decode rejects malformed, wrong-version, tampered, impossible, and oversized inputs.
    let bad_inputs = [
        String::new(),
        valid.replace(PROGRESS_FORMAT, "anneal-progress-v2"),
        valid.replace('\n', "\r\n"),
        valid.replace(&k1.to_hex(), &k1.to_hex().to_uppercase()),
        // Tampered summary_digest
        valid.replace("first_seen 1700000000", "first_seen 1700000001"),
        // Replicates < 2 * validations (also catches u64::MAX/2+1 overflow)
        format!(
            "{PROGRESS_FORMAT}\nfamily {}\nsummary_digest {}\nfirst_seen 100\nlast_seen 100\nkey {}\nmachine {} 1 1 100 100\n",
            family.to_hex(),
            Digest::of(b"x").to_hex(),
            k1.to_hex(),
            h1.to_hex(),
        ),
        format!(
            "{PROGRESS_FORMAT}\nfamily {}\nsummary_digest {}\nfirst_seen 100\nlast_seen 100\nkey {}\nmachine {} {} {} 100 100\n",
            family.to_hex(),
            Digest::of(b"x").to_hex(),
            k1.to_hex(),
            h1.to_hex(),
            u64::MAX / 2 + 1,
            u64::MAX,
        ),
        // Oversized payload
        "a".repeat((MAX_RECORD_BYTES + 16) as usize),
    ];
    for bad in &bad_inputs {
        assert_eq!(
            ProgressSummary::decode(bad).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "expected InvalidData for input of len {}",
            bad.len()
        );
    }

    // Crafted checksum with invalid semantics (validations == 0, keys without machines, inflated timestamps).
    let zero_val = build_wire_summary(family, &[k1], &[(h1, 0, 2, 100, 100)], &[]);
    assert_eq!(
        ProgressSummary::decode(&zero_val).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let no_machines = build_wire_summary(family, &[k1], &[], &[]);
    assert_eq!(
        ProgressSummary::decode(&no_machines).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let no_keys = build_wire_summary(family, &[], &[(h1, 1, 2, 100, 100)], &[]);
    assert_eq!(
        ProgressSummary::decode(&no_keys).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let over_keys: Vec<Digest> = (0..=MAX_TRACKED_KEYS)
        .map(|i| Digest::of(format!("over-k-{i}").as_bytes()))
        .collect();
    let over_keys_wire = build_wire_summary(family, &over_keys, &[(h1, 1, 2, 100, 100)], &[]);
    assert_eq!(
        ProgressSummary::decode(&over_keys_wire).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let over_machines: Vec<(Digest, u64, u64, u64, u64)> = (0..=MAX_TRACKED_MACHINES)
        .map(|i| (Digest::of(format!("over-m-{i}").as_bytes()), 1, 2, 100, 100))
        .collect();
    let over_machines_wire = build_wire_summary(family, &[k1], &over_machines, &[]);
    assert_eq!(
        ProgressSummary::decode(&over_machines_wire)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    let over_regs: Vec<(Digest, u64)> = (0..=MAX_TRACKED_REGRESSIONS)
        .map(|i| (Digest::of(format!("over-r-{i}").as_bytes()), 100))
        .collect();
    let over_regs_wire = build_wire_summary(family, &[], &[], &over_regs);
    assert_eq!(
        ProgressSummary::decode(&over_regs_wire).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    // On-disk corrupt, wrong-family, non-UTF-8, and .tmp debris degrade safely and heal on write.
    let tmp = tempfile::tempdir().unwrap();
    let actions_dir = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_dir).unwrap();
    let path = progress_path(&actions_dir, &family);
    fs::create_dir_all(path.parent().unwrap()).unwrap();

    // Stray .tmp file is ignored.
    fs::write(path.parent().unwrap().join(".tmp.999.0"), "partial").unwrap();

    // Non-UTF-8 bytes degrade to unverified.
    fs::write(&path, [0xff, 0xfe, 0x00, 0x80]).unwrap();
    assert_eq!(cache.progress(&family).unwrap(), Progress::default());
    assert_eq!(cache.export_progress(&family).unwrap(), None);
    assert!(cache.list_progress().unwrap().is_empty());

    // Valid record belonging to a DIFFERENT family placed at this family's path is ignored.
    let other_family = Digest::of(b"other-family-mismatch");
    let wrong_fam_wire = build_wire_summary(
        other_family,
        &[k1],
        &[(h1, 1, 2, 1_700_000_000, 1_700_000_000)],
        &[],
    );
    fs::write(&path, wrong_fam_wire).unwrap();
    assert_eq!(cache.progress(&family).unwrap(), Progress::default());
    assert!(cache.list_progress().unwrap().is_empty());

    // Subsequent valid record_progress atomically heals the corrupt regular file.
    validate_key(&cache, &k1, "heal", 2);
    cache.record_progress(&family, &k1, 2).unwrap();
    let healed = cache.progress(&family).unwrap();
    assert_eq!(healed.distinct_keys, 1);
    assert_eq!(healed.validations, 1);
    assert_eq!(healed.stage(), "observed");
}

#[test]
fn bounds_are_enforced_on_disk_and_file_size_stays_capped() {
    let tmp = tempfile::tempdir().unwrap();
    let actions_dir = tmp.path().join("actions");
    let cache = ActionCache::open(&actions_dir).unwrap();
    let family = Digest::of(b"many-keys-family");

    let total = MAX_TRACKED_KEYS + 20;
    for i in 0..total {
        let key = Digest::of(format!("bounded-key-{i}").as_bytes());
        validate_key(&cache, &key, &format!("v{i}"), 2);
        cache.record_progress(&family, &key, 2).unwrap();
    }

    let p = cache.progress(&family).unwrap();
    assert_eq!(p.distinct_keys, MAX_TRACKED_KEYS as u64);
    assert_eq!(p.validations, total as u64);
    assert_eq!(p.replicates, (total * 2) as u64);
    assert_eq!(p.machines, 1);
    assert_eq!(p.stage(), "repeated");

    let meta = fs::metadata(progress_path(&actions_dir, &family)).unwrap();
    assert!(
        meta.len() <= MAX_RECORD_BYTES,
        "record size {} exceeded bound {}",
        meta.len(),
        MAX_RECORD_BYTES
    );
}

#[test]
fn symlinks_and_non_regular_files_are_refused_on_read_and_write() {
    let family = Digest::of(b"symlink-family");
    let key = Digest::of(b"symlink-key");
    let q_key = Digest::of(b"symlink-q-key");

    // Prepare a real donor progress record outside the target store.
    let donor = tempfile::tempdir().unwrap();
    let donor_actions = donor.path().join("actions");
    let donor_cache = ActionCache::open(&donor_actions).unwrap();
    validate_key(&donor_cache, &key, "donor", 2);
    donor_cache.record_progress(&family, &key, 2).unwrap();
    let donor_summary = donor_cache.export_progress(&family).unwrap().unwrap();
    let donor_file = progress_path(&donor_actions, &family);
    let donor_bytes_before = fs::read(&donor_file).unwrap();
    let donor_shard = donor_file.parent().unwrap().to_path_buf();
    let donor_progress_root = donor_actions.join("progress");

    let check_refused = |cache: &ActionCache| {
        validate_key(cache, &key, "target", 2);
        trigger_key_quarantine(cache, &q_key, "target-q");

        assert_eq!(cache.progress(&family).unwrap(), Progress::default());
        assert_eq!(cache.export_progress(&family).unwrap(), None);
        assert_eq!(
            cache.record_progress(&family, &key, 2).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            cache.record_regression(&family, &q_key).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            cache.import_progress(&donor_summary).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            fs::read(&donor_file).unwrap(),
            donor_bytes_before,
            "donor file must never be modified through symlink"
        );
    };

    // 1. Symlink at the record file path.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        let path = progress_path(&actions_root, &family);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(&donor_file, &path).unwrap();
        check_refused(&cache);
    }

    // 2. Symlink at the shard directory.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        let shard = progress_path(&actions_root, &family)
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(shard.parent().unwrap()).unwrap();
        symlink(&donor_shard, &shard).unwrap();
        check_refused(&cache);
    }

    // 3. Symlink at the progress root directory.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        symlink(&donor_progress_root, actions_root.join("progress")).unwrap();
        check_refused(&cache);
    }

    // 4. Directory at the record file path.
    {
        let tmp = tempfile::tempdir().unwrap();
        let actions_root = tmp.path().join("actions");
        let cache = ActionCache::open(&actions_root).unwrap();
        let path = progress_path(&actions_root, &family);
        fs::create_dir_all(&path).unwrap();
        check_refused(&cache);
    }
}

#[test]
fn concurrent_multithreaded_progress_regression_and_import_are_race_free() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ActionCache::open(tmp.path().join("actions")).unwrap();
    let family = Digest::of(b"concurrent-family");

    const WRITERS: usize = 6;
    const KEYS_PER_WRITER: usize = 4;
    let total_local_keys = WRITERS * KEYS_PER_WRITER;

    // Pre-validate all keys before the race.
    let keys: Vec<Vec<Digest>> = (0..WRITERS)
        .map(|w| {
            (0..KEYS_PER_WRITER)
                .map(|k| {
                    let key = Digest::of(format!("mt-key-{w}-{k}").as_bytes());
                    validate_key(&cache, &key, &format!("mt-{w}-{k}"), 2);
                    key
                })
                .collect()
        })
        .collect();

    let remote_host = Digest::of(b"mt-remote-host");
    let remote_key = Digest::of(b"mt-remote-key");
    let remote_summary = ProgressSummary::decode(&build_wire_summary(
        family,
        &[remote_key],
        &[(remote_host, 1, 3, 1_700_000_000, 1_700_000_000)],
        &[],
    ))
    .unwrap();

    // Wave 1: concurrent record_progress + import_progress + lock-free progress() readers.
    let barrier = Arc::new(Barrier::new(WRITERS + 2));
    thread::scope(|scope| {
        for writer_keys in &keys {
            let cache = cache.clone();
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for key in writer_keys {
                    cache.record_progress(&family, key, 2).unwrap();
                }
            });
        }
        {
            let cache = cache.clone();
            let barrier = Arc::clone(&barrier);
            let summary = remote_summary.clone();
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..8 {
                    let _ = cache.import_progress(&summary).unwrap();
                }
            });
        }
        {
            let cache = cache.clone();
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..40 {
                    let p = cache.progress(&family).unwrap();
                    assert!(p.validations >= p.distinct_keys);
                    assert!(p.replicates >= p.validations * 2);
                    assert_eq!(p.regressions, 0);
                }
            });
        }
    });

    let p = cache.progress(&family).unwrap();
    assert_eq!(p.distinct_keys, (total_local_keys + 1) as u64);
    assert_eq!(p.validations, (total_local_keys + 1) as u64);
    assert_eq!(p.replicates, (total_local_keys * 2 + 3) as u64);
    assert_eq!(p.machines, 2);
    assert_eq!(p.regressions, 0);

    // Wave 2: concurrent regressions + validations + reads on the same family.
    let reg_k1 = Digest::of(b"mt-reg-1");
    let reg_k2 = Digest::of(b"mt-reg-2");
    trigger_key_quarantine(&cache, &reg_k1, "mt-r1");
    trigger_key_quarantine(&cache, &reg_k2, "mt-r2");

    let barrier2 = Arc::new(Barrier::new(4));
    thread::scope(|scope| {
        for reg_key in [reg_k1, reg_k2] {
            let cache = cache.clone();
            let barrier2 = Arc::clone(&barrier2);
            scope.spawn(move || {
                barrier2.wait();
                for _ in 0..5 {
                    cache.record_regression(&family, &reg_key).unwrap();
                }
            });
        }
        {
            let cache = cache.clone();
            let barrier2 = Arc::clone(&barrier2);
            let k = keys[0][0];
            scope.spawn(move || {
                barrier2.wait();
                for _ in 0..4 {
                    cache.record_progress(&family, &k, 2).unwrap();
                }
            });
        }
        {
            let cache = cache.clone();
            let barrier2 = Arc::clone(&barrier2);
            scope.spawn(move || {
                barrier2.wait();
                for _ in 0..30 {
                    let _ = cache.progress(&family).unwrap();
                }
            });
        }
    });

    let final_p = cache.progress(&family).unwrap();
    assert_eq!(final_p.regressions, 2);
    assert_eq!(final_p.validations, (total_local_keys + 1 + 4) as u64);
    assert_eq!(final_p.replicates, (total_local_keys * 2 + 3 + 8) as u64);
    assert_eq!(final_p.stage(), "regressed");
}

#[test]
fn cross_process_progress_updates_stay_durable_and_consistent() {
    const CHILD_DIR: &str = "ANNEAL_TEST_PROGRESS_DIR";
    const CHILD_TAG: &str = "ANNEAL_TEST_PROGRESS_TAG";
    const KEYS_PER_PROC: usize = 5;
    let family = Digest::of(b"cross-process-progress-family");

    if let (Ok(dir), Ok(tag)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_TAG)) {
        let store = Store::open_split(
            PathBuf::from(&dir).join("store"),
            PathBuf::from(&dir).join(format!("local-{tag}")),
        )
        .unwrap();
        let _guard = store.lock().unwrap();
        for i in 0..KEYS_PER_PROC {
            let key = Digest::of(format!("xproc-key-{tag}-{i}").as_bytes());
            validate_key(store.actions(), &key, &format!("{tag}-{i}"), 2);
            store.actions().record_progress(&family, &key, 2).unwrap();
        }
        if tag == "proc3" {
            let bad = Digest::of(b"xproc-bad-key");
            trigger_key_quarantine(store.actions(), &bad, "xproc-bad");
            store.actions().record_regression(&family, &bad).unwrap();
        }
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let _init = Store::open_split(tmp.path().join("store"), tmp.path().join("local-init")).unwrap();

    let spawn = |tag: &str| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cross_process_progress_updates_stay_durable_and_consistent",
                "--nocapture",
            ])
            .env(CHILD_DIR, tmp.path())
            .env(CHILD_TAG, tag)
            .spawn()
            .unwrap()
    };
    let mut children = [spawn("proc1"), spawn("proc2"), spawn("proc3")];
    for child in &mut children {
        assert!(child.wait().unwrap().success());
    }

    let reopened =
        Store::open_split(tmp.path().join("store"), tmp.path().join("local-verify")).unwrap();
    let p = reopened.actions().progress(&family).unwrap();
    assert_eq!(p.distinct_keys, (3 * KEYS_PER_PROC) as u64);
    assert_eq!(p.validations, (3 * KEYS_PER_PROC) as u64);
    assert_eq!(p.replicates, (3 * KEYS_PER_PROC * 2) as u64);
    assert_eq!(p.machines, 1);
    assert_eq!(p.regressions, 1);
    assert_eq!(p.stage(), "regressed");
}
