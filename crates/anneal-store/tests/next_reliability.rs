//! Regression tests for store reliability, corrupt-blob GC resilience,
//! stale action/staging/tree debris cleanup, and read-only sandbox recovery.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anneal_core::Digest;
use anneal_store::{GcPolicy, MaintenancePolicy, Store, StoredResult};

const DAY: Duration = Duration::from_secs(86_400);

fn set_past_mtime(path: &Path, age: Duration) {
    let past = SystemTime::now() - age;
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(past)
        .unwrap();
}

fn blob_path(store: &Store, digest: &Digest) -> std::path::PathBuf {
    let hex = digest.to_hex();
    store
        .store_root()
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..])
}

fn action_path(store: &Store, key: &Digest) -> std::path::PathBuf {
    let hex = key.to_hex();
    store
        .store_root()
        .join("actions")
        .join(&hex[..2])
        .join(&hex[2..])
}

#[test]
fn gc_survives_corrupt_action_output_and_snapshot_manifest_blobs() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    // Action referencing a blob that later suffers bit-rot on disk.
    let out_blob = store.cas().put(b"compiled-artifact-bytes").unwrap();
    let orphan_blob = store.cas().put(b"unreferenced-orphan").unwrap();
    let action_key = Digest::of(b"action-corrupt-out");
    guard
        .actions()
        .insert(
            &action_key,
            &StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: BTreeMap::from([("out".to_owned(), out_blob)]),
                provenance: None,
            },
        )
        .unwrap();

    // Snapshot whose manifest blob also suffers bit-rot on disk.
    let snap_key = Digest::of(b"snap-corrupt-manifest");
    store
        .snapshots()
        .save_absent(store.cas(), &snap_key)
        .unwrap();
    let snap_slot = store
        .store_root()
        .join("snapshots/index")
        .join(snap_key.to_hex());
    let snap_manifest = Digest::from_hex(fs::read_to_string(&snap_slot).unwrap().trim()).unwrap();

    // Corrupt both CAS blobs on disk.
    fs::write(blob_path(&store, &out_blob), b"corrupted-artifact-byte").unwrap();
    fs::write(blob_path(&store, &snap_manifest), b"CORRUPT_MANIFEST").unwrap();

    // Plain GC dry-run and real run must succeed and sweep unrelated orphans
    // instead of wedging on the corrupt blobs.
    let dry = guard
        .gc(&GcPolicy {
            dry_run: true,
            ..GcPolicy::default()
        })
        .unwrap();
    assert_eq!(dry.blobs_removed, 1);

    let plain = guard.gc(&GcPolicy::default()).unwrap();
    assert_eq!(plain.blobs_removed, 1);
    assert!(!store.cas().has(&orphan_blob));

    // Zero-budget manual GC must evict the action, snapshot slot, and both corrupt blobs.
    let zero = guard
        .gc(&GcPolicy {
            max_bytes: Some(0),
            ..GcPolicy::default()
        })
        .unwrap();
    assert_eq!(zero.actions_removed, 1);
    assert_eq!(zero.snapshots_removed, 1);
    assert_eq!(zero.blobs_removed, 2);
    assert!(!blob_path(&store, &out_blob).exists());
    assert!(!blob_path(&store, &snap_manifest).exists());
    assert!(!snap_slot.exists());

    // Automatic maintenance with an aged corrupt blob must also succeed and evict it.
    let old_blob = store.cas().put(b"aged-corrupt-blob").unwrap();
    let old_key = Digest::of(b"old-action-corrupt");
    guard
        .actions()
        .insert(
            &old_key,
            &StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: BTreeMap::from([("out".to_owned(), old_blob)]),
                provenance: None,
            },
        )
        .unwrap();
    fs::write(blob_path(&store, &old_blob), b"aged-corrupt-XXXX").unwrap();
    set_past_mtime(&blob_path(&store, &old_blob), 3 * DAY);
    set_past_mtime(&action_path(&store, &old_key), 3 * DAY);
    drop(guard);

    let auto = store
        .try_maintain(&MaintenancePolicy {
            max_bytes: Some(1),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    assert_eq!(auto.actions_removed, 1);
    assert_eq!(auto.blobs_removed, 1);
    assert!(!blob_path(&store, &old_blob).exists());

    // Non-corruption tampering (symlink substituted for a CAS blob) must still abort GC.
    let guard = store.lock().unwrap();
    let ok_blob = store.cas().put(b"real-blob").unwrap();
    let tamper_key = Digest::of(b"tamper-key");
    guard
        .actions()
        .insert(
            &tamper_key,
            &StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: BTreeMap::from([("out".to_owned(), ok_blob)]),
                provenance: None,
            },
        )
        .unwrap();
    let outside = tmp.path().join("outside-target");
    fs::write(&outside, b"real-blob").unwrap();
    let bp = blob_path(&store, &ok_blob);
    fs::remove_file(&bp).unwrap();
    symlink(&outside, &bp).unwrap();
    assert!(guard.gc(&GcPolicy::default()).is_err());
    assert!(outside.is_file());
}

#[test]
fn gc_sweeps_stale_corrupt_and_quarantined_active_action_entries_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    // 1. Corrupt active action entry (invalid UTF-8 / truncated).
    let corrupt_key = Digest::of(b"corrupt-action-key");
    let corrupt_path = action_path(&store, &corrupt_key);
    fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
    fs::write(&corrupt_path, b"exit bad\xff\xfe").unwrap();

    // 2. Quarantined key with a leftover active entry (crash window simulation).
    let q_key = Digest::of(b"quarantined-leftover-key");
    let res_a = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), Digest::of(b"a"))]),
        provenance: None,
    };
    let res_b = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), Digest::of(b"b"))]),
        provenance: None,
    };
    guard.actions().insert(&q_key, &res_a).unwrap();
    assert!(guard.actions().insert(&q_key, &res_b).is_err());
    // Re-create stale active entry as if a crash occurred before unlink.
    let stale_q_active = action_path(&store, &q_key);
    fs::create_dir_all(stale_q_active.parent().unwrap()).unwrap();
    fs::write(&stale_q_active, anneal_store::serialize_entry(&res_a)).unwrap();

    // 3. Symlink substituted at an active entry path must NEVER be unlinked or followed.
    let sym_key = Digest::of(b"symlink-action-key");
    let sym_path = action_path(&store, &sym_key);
    let outside = tmp.path().join("outside-keep");
    fs::write(&outside, b"keep-me").unwrap();
    fs::create_dir_all(sym_path.parent().unwrap()).unwrap();
    symlink(&outside, &sym_path).unwrap();

    // Dry-run and real GC reports must match.
    let dry = guard
        .gc(&GcPolicy {
            dry_run: true,
            ..GcPolicy::default()
        })
        .unwrap();
    assert_eq!(dry.actions_removed, 2);
    assert!(corrupt_path.is_file());
    assert!(stale_q_active.is_file());

    let real = guard.gc(&GcPolicy::default()).unwrap();
    assert_eq!(real.actions_removed, 2);
    assert_eq!(real.actions_bytes_freed, dry.actions_bytes_freed);
    assert!(!corrupt_path.exists());
    assert!(!stale_q_active.exists());
    // Durable quarantine record must survive GC.
    assert!(store.actions().is_quarantined(&q_key).unwrap());
    // Symlink and outside sentinel must survive untouched.
    assert!(sym_path.is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"keep-me");
}

#[test]
fn gc_reclaims_only_aged_regular_action_staging_files() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    let actions = store.store_root().join("actions");
    let doomed = [
        actions.join("0a/.tmp.123.0"),
        actions.join("quarantine/1b/.tmp.456.7"),
        actions.join("assurance/2c/.tmp.789.2"),
        actions.join("progress/3d/.tmp.321.9"),
    ];
    let keep = [
        actions.join("0a/.tmp.user"),
        actions.join("0a/.tmp.0.1"),
        actions.join("0a/.tmp.1.01"),
        actions.join("0a/.tmp.1.2.extra"),
    ];
    for path in doomed.iter().chain(&keep) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"staging").unwrap();
        set_past_mtime(path, 2 * DAY);
    }

    let fresh = actions.join("0a/.tmp.555.1");
    fs::write(&fresh, b"fresh").unwrap();

    let dir_stage = actions.join("0a/.tmp.555.2");
    fs::create_dir(&dir_stage).unwrap();

    let outside = tmp.path().join("outside-stage");
    fs::write(&outside, b"keep").unwrap();
    set_past_mtime(&outside, 2 * DAY);
    let sym_stage = actions.join("0a/.tmp.555.3");
    symlink(&outside, &sym_stage).unwrap();

    let dry = guard
        .gc(&GcPolicy {
            dry_run: true,
            ..GcPolicy::default()
        })
        .unwrap();
    assert_eq!(dry.staging_files_removed, 4);
    assert!(doomed.iter().all(|p| p.is_file()));

    let real = guard.gc(&GcPolicy::default()).unwrap();
    assert_eq!(real.staging_files_removed, 4);
    assert_eq!(real.staging_bytes_freed, dry.staging_bytes_freed);
    assert!(doomed.iter().all(|p| !p.exists()));
    assert!(keep.iter().all(|p| p.is_file()));
    assert!(fresh.is_file());
    assert!(dir_stage.is_dir());
    assert!(sym_stage.is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}

#[test]
fn gc_reclaims_empty_abandoned_tree_staging_dirs_without_touching_foreign_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    let trees = store.store_root().join("trees");
    let empty_stage = trees.join(".tmp-Ab12Cd");
    let foreign_dir = trees.join(".tmp-backup");
    fs::create_dir_all(&empty_stage).unwrap();
    fs::create_dir_all(&foreign_dir).unwrap();
    fs::write(foreign_dir.join("keep"), b"foreign").unwrap();

    guard.gc(&GcPolicy::default()).unwrap();
    assert!(!empty_stage.exists());
    assert_eq!(fs::read(foreign_dir.join("keep")).unwrap(), b"foreign");
}

#[test]
fn boot_recovery_and_warm_gc_reclaim_readonly_subdirectories_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();

    // Outside read-only directory linked from inside an orphaned sandbox must NEVER
    // have its permissions changed or contents deleted.
    let outside = tmp.path().join("outside-ro");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep"), b"keep").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();

    let orphan_sb = store.sandboxes_root().join("killed-build-1");
    let ro_sub = orphan_sb.join("ro_dir");
    fs::create_dir_all(&ro_sub).unwrap();
    fs::write(ro_sub.join("artifact"), b"debris").unwrap();
    symlink(&outside, orphan_sb.join("link_out")).unwrap();
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o555)).unwrap();

    // Acquiring the workspace lock runs boot recovery and must clean `orphan_sb`.
    let guard = store.lock().unwrap();
    assert!(
        !orphan_sb.exists(),
        "read-only orphaned sandbox must be recovered"
    );
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
    assert_eq!(
        fs::symlink_metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o555
    );

    // Warm directory with a read-only subdirectory must also prune cleanly.
    let warm_key = Digest::of(b"warm-ro");
    let warm_ro = store.warm_dir(&warm_key).join("nested_ro");
    fs::create_dir_all(&warm_ro).unwrap();
    fs::write(warm_ro.join("file"), b"warm-bytes").unwrap();
    fs::set_permissions(&warm_ro, fs::Permissions::from_mode(0o555)).unwrap();

    let report = guard
        .gc(&GcPolicy {
            prune_warm: true,
            ..GcPolicy::default()
        })
        .unwrap();
    assert_eq!(report.warm_dirs_removed, 1);
    assert!(!store.warm_dir(&warm_key).exists());

    // Restore outside permissions so tempdir cleanup succeeds.
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
}
