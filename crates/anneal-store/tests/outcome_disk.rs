//! Pressure-aware retention against a simulated disk.
//!
//! `SimDisk` reports a fixed capacity minus the logical bytes currently under
//! the test directory, so every real deletion shows up as free space on the
//! next probe, exactly as the CLI's `statvfs` probe would see it. Nothing here
//! fills a real disk or touches caches outside the temporary directory.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, SystemTime};

use anneal_core::Digest;
use anneal_store::{
    DiskProbe, DiskSpace, FreeSpaceFloor, MaintenancePolicy, PressureOptions, Store, StoredResult,
    WarmEntry, WarmManifest,
};

const DAY: Duration = Duration::from_secs(86_400);
const KIB: u64 = 1024;

fn du(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m.len(),
        // Another worktree's relief can delete a directory during the walk.
        Ok(m) if m.is_dir() => match fs::read_dir(path) {
            Ok(entries) => entries.flatten().map(|e| du(&e.path())).sum(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => panic!("{}: {e}", path.display()),
        },
        _ => 0,
    }
}

/// A filesystem of `total` bytes whose only contents are `root`.
struct SimDisk {
    root: PathBuf,
    total: u64,
    /// Warm trees whose blocks are clones of CAS blobs: deleting them frees nothing.
    clone_shared: Mutex<HashSet<PathBuf>>,
    /// Report each root as its own filesystem.
    split: bool,
    /// Report physical sizes (APFS-like) instead of `None`.
    physical: bool,
    fail: bool,
}

impl SimDisk {
    fn new(root: &Path, total: u64) -> Self {
        SimDisk {
            root: root.to_owned(),
            total,
            clone_shared: Mutex::default(),
            split: false,
            physical: true,
            fail: false,
        }
    }
    fn free(&self) -> u64 {
        self.total.saturating_sub(du(&self.root))
    }
}

impl DiskProbe for SimDisk {
    fn space(&self, path: &Path) -> io::Result<DiskSpace> {
        if self.fail {
            return Err(io::Error::other("simulated statvfs failure"));
        }
        let used = if self.split { du(path) } else { du(&self.root) };
        Ok(DiskSpace {
            available: self.total.saturating_sub(used),
            total: self.total,
        })
    }
    fn private_bytes(&self, path: &Path) -> Option<u64> {
        if self.clone_shared.lock().unwrap().contains(path) {
            return Some(0);
        }
        self.physical.then(|| du(path))
    }
    fn same_filesystem(&self, _: &Path, _: &Path) -> io::Result<bool> {
        Ok(!self.split)
    }
}

fn set_age(path: &Path, age: Duration) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

fn shard(store: &Store, kind: &str, key: &Digest) -> PathBuf {
    let hex = key.to_hex();
    store
        .store_root()
        .join(kind)
        .join(&hex[..2])
        .join(&hex[2..])
}

/// One cached action owning a private output blob of `len` bytes.
fn action(store: &Store, name: &str, len: usize, age: Duration) -> (Digest, Digest) {
    let guard = store.lock().unwrap();
    let blob = store.cas().put(&vec![name.as_bytes()[0]; len]).unwrap();
    let key = Digest::of(name.as_bytes());
    guard
        .actions()
        .insert(
            &key,
            &StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: BTreeMap::from([("out".to_owned(), blob)]),
                provenance: None,
            },
        )
        .unwrap();
    drop(guard);
    set_age(&shard(store, "objects", &blob), age);
    set_age(&shard(store, "actions", &key), age);
    (key, blob)
}

fn garbage(store: &Store, len: usize) -> Digest {
    let blob = store.cas().put(&vec![b'g'; len]).unwrap();
    set_age(&shard(store, "objects", &blob), 2 * DAY);
    blob
}

/// A committed warm tree of `len` bytes last committed `age` ago.
fn warm(store: &Store, name: &str, len: usize, age: Duration) -> Digest {
    let key = Digest::of(name.as_bytes());
    let guard = store.lock().unwrap();
    let handle = guard.warm(&key);
    let txn = handle.lock();
    fs::create_dir_all(txn.warm_dir()).unwrap();
    fs::write(txn.warm_dir().join("state.o"), vec![b'w'; len]).unwrap();
    txn.commit(&WarmManifest::new(
        format!("test {name}"),
        BTreeMap::from([(
            PathBuf::from("src"),
            WarmEntry {
                digest: Digest::of(name.as_bytes()),
                mtime_nanos: 0,
                ctime_nanos: 0,
                size: 1,
            },
        )]),
    ))
    .unwrap();
    drop(txn);
    drop(handle);
    drop(guard);
    set_age(&store.warm_manifest_path(&key), age);
    key
}

/// A disk with `deficit` bytes free and a floor whose relief target is
/// `2 * deficit`, so a pass must free about `deficit` bytes.
fn short_by(root: &Path, deficit: u64) -> (SimDisk, u64) {
    let disk = SimDisk::new(root, du(root) + deficit);
    let floor = 2 * deficit * 10 / 11;
    assert!(
        floor > deficit && floor <= disk.total / 2,
        "fixture too small"
    );
    (disk, floor)
}

/// A nearly full disk with the largest accepted floor. Tests size their
/// fixtures so that eligible data is well under half of what is stored.
fn hopeless(root: &Path) -> (SimDisk, u64) {
    let disk = SimDisk::new(root, du(root) + 1);
    let floor = disk.total / 2;
    (disk, floor)
}

fn floor(bytes: u64) -> FreeSpaceFloor {
    FreeSpaceFloor::Bytes(bytes)
}

fn manual(
    guard_store: &Store,
    floor: FreeSpaceFloor,
    dry_run: bool,
    disk: &SimDisk,
) -> anneal_store::PressureReport {
    guard_store
        .lock_exclusive_store()
        .unwrap()
        .relieve_pressure(
            &PressureOptions {
                floor,
                dry_run,
                automatic: false,
                shared: true,
                local: true,
            },
            disk,
        )
        .unwrap()
}

fn listing(root: &Path) -> BTreeMap<PathBuf, (u64, Option<SystemTime>)> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (u64, Option<SystemTime>)>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let m = fs::symlink_metadata(e.path()).unwrap();
            if m.is_dir() {
                walk(&e.path(), out);
            } else if e.file_name() != "lock" {
                // Lock files record the holder's pid on every acquisition.
                out.insert(e.path(), (m.len(), m.modified().ok()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out);
    out
}

fn auto(min_free: FreeSpaceFloor) -> MaintenancePolicy {
    MaintenancePolicy {
        min_free: Some(min_free),
        ..MaintenancePolicy::default()
    }
}

#[test]
fn outcome_disk_no_pressure_is_a_no_op() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    garbage(&store, 4096);
    warm(&store, "old", 4096, 30 * DAY);
    let disk = SimDisk::new(tmp.path(), 10_000 * KIB);
    let before = listing(tmp.path());
    // Floor well below free space: not due, no lock, no stamps.
    assert!(store
        .try_maintain_with(&auto(floor(100 * KIB)), &disk)
        .unwrap()
        .is_none());
    assert_eq!(listing(tmp.path()), before);
    // A manual pass reports "no pressure" and plans nothing.
    let report = manual(&store, floor(100 * KIB), false, &disk);
    assert!(!report.under_pressure() && report.relieved);
    assert!(!report.garbage.ran && !report.warm.ran && !report.cache.ran);
    assert!(report.decisions.is_empty());
}

#[test]
fn outcome_disk_tiers_garbage_then_stale_warm_then_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let junk = garbage(&store, 40 * KIB as usize);
    let (old_action, old_blob) = action(&store, "old-action", 100 * KIB as usize, 9 * DAY);
    let (new_action, _) = action(&store, "new-action", 100 * KIB as usize, 3 * DAY);
    let oldest = warm(&store, "oldest", 60 * KIB as usize, 20 * DAY);
    let older = warm(&store, "older", 60 * KIB as usize, 10 * DAY);
    let fresh = warm(
        &store,
        "fresh",
        200 * KIB as usize,
        Duration::from_secs(600),
    );

    // Need ~150 KiB: garbage (40) + both stale warm trees (120) suffice, so
    // the shared cache must stay intact and the recent tree must survive.
    let (disk, floor_bytes) = short_by(tmp.path(), 140 * KIB);
    let report = store
        .try_maintain_with(&auto(floor(floor_bytes)), &disk)
        .unwrap()
        .unwrap()
        .pressure
        .unwrap();
    assert!(report.under_pressure());
    assert!(report.garbage.ran && report.warm.ran);
    assert!(report.garbage.freed_bytes.unwrap() >= 40 * KIB);
    assert!(!store.cas().has(&junk));
    assert!(!store.warm_dir(&oldest).exists() && !store.warm_dir(&older).exists());
    assert!(!store.warm_manifest_path(&oldest).exists());
    assert!(store.warm_dir(&fresh).exists());
    let reasons: Vec<_> = report
        .decisions
        .iter()
        .map(|d| (d.evict, d.reason))
        .collect();
    assert_eq!(
        reasons,
        [(true, "stale"), (true, "stale"), (false, "recent")],
        "{report:#?}"
    );
    assert!(!report.cache.ran, "{report:#?}");
    assert!(store.actions().lookup(&old_action).unwrap().is_some());
    assert!(store.actions().lookup(&new_action).unwrap().is_some());
    assert!(store.cas().has(&old_blob));
    assert!(report.relieved, "{report:#?}");
    assert!(disk.free() >= floor_bytes);
    // Stamps record the attempt; the next build inside the cooldown skips.
    assert!(store.store_root().join(".last-pressure-gc").is_file());
    assert!(store.local_root().join(".last-pressure-warm-gc").is_file());
    assert!(store
        .try_maintain_with(&auto(floor(disk.free() + 1)), &disk)
        .unwrap()
        .is_none());
}

#[test]
fn outcome_disk_cache_tier_evicts_lru_and_protects_recent_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let (oldest, oldest_blob) = action(&store, "a-oldest", 80 * KIB as usize, 30 * DAY);
    let (middle, _) = action(&store, "b-middle", 80 * KIB as usize, 20 * DAY);
    let (today, today_blob) = action(
        &store,
        "c-today",
        120 * KIB as usize,
        Duration::from_secs(60),
    );
    // Deficit of ~50 KiB: one old action suffices.
    let (disk, floor_bytes) = short_by(tmp.path(), 50 * KIB);
    let out = store
        .try_maintain_with(&auto(floor(floor_bytes)), &disk)
        .unwrap()
        .unwrap();
    let report = out.pressure.unwrap();
    assert!(report.cache.ran && report.relieved, "{report:#?}");
    assert_eq!(out.gc.actions_removed, 1);
    assert!(store.actions().lookup(&oldest).unwrap().is_none());
    assert!(!store.cas().has(&oldest_blob));
    assert!(store.actions().lookup(&middle).unwrap().is_some());

    // An impossible deficit still never evicts today's entry automatically.
    set_age(&store.store_root().join(".last-pressure-gc"), 2 * DAY);
    set_age(&store.local_root().join(".last-pressure-warm-gc"), 2 * DAY);
    let (disk, half) = hopeless(tmp.path());
    let report = store
        .try_maintain_with(&auto(floor(half)), &disk)
        .unwrap()
        .unwrap()
        .pressure
        .unwrap();
    assert!(!report.relieved);
    assert!(store.actions().lookup(&today).unwrap().is_some());
    assert!(store.cas().has(&today_blob));
}

#[test]
fn outcome_disk_clone_shared_warm_tree_is_kept_and_cache_pays_instead() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let (old_action, _) = action(&store, "old-action", 100 * KIB as usize, 9 * DAY);
    let cloned = warm(&store, "cloned", 100 * KIB as usize, 30 * DAY);
    let (disk, floor_bytes) = short_by(tmp.path(), 50 * KIB);
    disk.clone_shared
        .lock()
        .unwrap()
        .insert(store.warm_dir(&cloned));
    let report = manual(&store, floor(floor_bytes), false, &disk);
    let decision = &report.decisions[0];
    assert_eq!((decision.evict, decision.reason), (false, "clone-shared"));
    assert_eq!(
        decision.physical_bytes,
        Some(
            fs::metadata(store.warm_manifest_path(&cloned))
                .unwrap()
                .len()
        )
    );
    assert!(decision.logical_bytes.unwrap() >= 100 * KIB);
    assert!(store.warm_dir(&cloned).exists());
    assert!(report.cache.ran && report.relieved, "{report:#?}");
    assert!(store.actions().lookup(&old_action).unwrap().is_none());
}

#[test]
fn outcome_disk_dry_run_matches_the_real_plan_and_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    garbage(&store, 30 * KIB as usize);
    action(&store, "a", 100 * KIB as usize, 9 * DAY);
    action(&store, "b", 100 * KIB as usize, 8 * DAY);
    action(&store, "c", 100 * KIB as usize, 7 * DAY);
    warm(&store, "w1", 50 * KIB as usize, 5 * DAY);
    warm(&store, "w2", 50 * KIB as usize, 4 * DAY);
    // Needs garbage + both warm trees + one cached action.
    let (disk, floor_bytes) = short_by(tmp.path(), 150 * KIB);
    let before = listing(tmp.path());
    let dry = manual(&store, floor(floor_bytes), true, &disk);
    assert_eq!(
        listing(tmp.path()),
        before,
        "dry run must not modify anything"
    );
    for stamp in [
        store.store_root().join(".last-pressure-gc"),
        store.local_root().join(".last-pressure-warm-gc"),
    ] {
        assert!(!stamp.exists());
    }
    assert!(dry.dry_run && dry.store_after.is_none());
    assert!(dry.garbage.ran && dry.warm.ran && dry.cache.ran, "{dry:#?}");

    let real = manual(&store, floor(floor_bytes), false, &disk);
    let evicted = |r: &anneal_store::PressureReport| {
        r.decisions
            .iter()
            .filter(|d| d.evict)
            .map(|d| d.key.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(evicted(&dry), evicted(&real));
    assert_eq!(dry.garbage.logical_bytes, real.garbage.logical_bytes);
    assert_eq!(dry.warm.logical_bytes, real.warm.logical_bytes);
    assert_eq!(
        dry.gc.actions_removed, real.gc.actions_removed,
        "{dry:#?}\n{real:#?}"
    );
    assert_eq!(dry.gc.blobs_removed, real.gc.blobs_removed);
    assert!(real.relieved && dry.relieved);
    // The estimate is the logical sum; the simulated disk agrees.
    let freed = real.store_after.unwrap() - real.store.available;
    assert_eq!(
        freed,
        real.garbage.freed_bytes.unwrap()
            + real.warm.freed_bytes.unwrap()
            + real.cache.freed_bytes.unwrap()
    );
}

#[test]
fn outcome_disk_split_filesystems_only_relieve_the_pressured_side() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = tmp.path().join("shared");
    let store = Store::open_split(&shared, tmp.path().join("local")).unwrap();
    let junk = garbage(&store, 10 * KIB as usize);
    let (old_action, _) = action(&store, "old", 20 * KIB as usize, 9 * DAY);
    let stale = warm(&store, "stale", 200 * KIB as usize, 9 * DAY);
    // Each root is its own filesystem; only the local one is short.
    let (mut disk, floor_bytes) = short_by(store.local_root(), 10 * KIB);
    disk.split = true;
    assert!(disk.total - du(&shared) > floor_bytes);
    let report = manual(&store, floor(floor_bytes), false, &disk);
    assert!(
        report.store_deficit == 0 && report.local_deficit > 0,
        "{report:#?}"
    );
    assert!(!report.garbage.ran && !report.cache.ran && report.warm.ran);
    assert!(store.cas().has(&junk));
    assert!(store.actions().lookup(&old_action).unwrap().is_some());
    assert!(!store.warm_dir(&stale).exists());
}

#[test]
fn outcome_disk_unsafe_floors_and_probe_failures_delete_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    garbage(&store, 4096);
    warm(&store, "old", 4096, 30 * DAY);
    let disk = SimDisk::new(tmp.path(), 1000 * KIB);
    let before = listing(tmp.path());
    for bad in [
        FreeSpaceFloor::Percent(0),
        FreeSpaceFloor::Percent(51),
        FreeSpaceFloor::Bytes(0),
        FreeSpaceFloor::Bytes(501 * KIB),
    ] {
        let err = store.try_maintain_with(&auto(bad), &disk).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
    }
    let mut failing = SimDisk::new(tmp.path(), 1000 * KIB);
    failing.fail = true;
    assert!(store
        .try_maintain_with(&auto(FreeSpaceFloor::Percent(50)), &failing)
        .is_err());
    assert_eq!(listing(tmp.path()), before);
    assert!(!store.store_root().join(".last-pressure-gc").exists());
    // The lock was never taken, so a build can proceed immediately.
    assert!(store.lock().is_ok());
}

#[test]
fn outcome_disk_percent_floor_resolves_against_filesystem_size() {
    assert_eq!(FreeSpaceFloor::Percent(10).resolve(1000).unwrap(), 100);
    assert_eq!(FreeSpaceFloor::Percent(50).resolve(1000).unwrap(), 500);
    assert!(FreeSpaceFloor::Percent(1).resolve(50).is_err());
    assert_eq!(anneal_store::pressure_target(1000), 1100);
    assert_eq!(
        anneal_store::pressure_target(100 << 30),
        (100 << 30) + (2 << 30)
    );
}

#[test]
fn outcome_disk_safe_boundaries_under_pressure() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = tmp.path().join("shared");
    let a = Store::open_split(&shared, tmp.path().join("a")).unwrap();
    let b = Store::open_split(&shared, tmp.path().join("b")).unwrap();
    let mine = warm(&a, "mine", 40 * KIB as usize, 30 * DAY);
    let theirs = warm(&b, "theirs", 40 * KIB as usize, 30 * DAY);
    // Foreign names in managed roots and outside targets of links survive.
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep"), vec![b'k'; 50 * KIB as usize]).unwrap();
    fs::write(a.local_root().join("warm/.notes"), b"keep").unwrap();
    let (disk, half) = hopeless(tmp.path());
    let report = manual(&a, FreeSpaceFloor::Bytes(half), false, &disk);
    assert!(!report.relieved);
    assert!(!a.warm_dir(&mine).exists());
    assert!(b.warm_dir(&theirs).exists(), "another checkout's warm tree");
    assert!(b.warm_manifest_path(&theirs).exists());
    assert!(a.local_root().join("warm/.notes").is_file());
    assert!(outside.join("keep").is_file());

    // A managed key replaced by a link aborts the pass before deleting.
    let link_key = Digest::of(b"link");
    std::os::unix::fs::symlink(&outside, a.warm_dir(&link_key)).unwrap();
    let doomed = warm(&a, "would-be-evicted", 40 * KIB as usize, 30 * DAY);
    let guard = a.lock_exclusive_store().unwrap();
    let err = guard.relieve_pressure(
        &PressureOptions {
            floor: FreeSpaceFloor::Bytes(half),
            dry_run: false,
            automatic: false,
            shared: false,
            local: true,
        },
        &disk,
    );
    assert!(err.is_err());
    assert!(a.warm_dir(&doomed).exists());
    assert!(outside.join("keep").is_file());
    drop(guard);

    // Relief requires the exclusive store lock.
    let fs_free = FreeSpaceFloor::Bytes(half);
    let shared_guard = Store::open_split(&shared, tmp.path().join("c"))
        .unwrap()
        .lock();
    let shared_guard = shared_guard.unwrap();
    let opts = PressureOptions {
        floor: fs_free,
        dry_run: true,
        automatic: false,
        shared: true,
        local: true,
    };
    assert!(shared_guard.relieve_pressure(&opts, &disk).is_err());
}

#[test]
fn outcome_disk_concurrent_worktrees_serialize_and_skip_busy_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = tmp.path().join("shared");
    let roots: Vec<PathBuf> = (0..4).map(|i| tmp.path().join(format!("w{i}"))).collect();
    let stores: Vec<Store> = roots
        .iter()
        .map(|r| Store::open_split(&shared, r).unwrap())
        .collect();
    let (kept, kept_blob) = action(&stores[0], "kept-today", 400 * KIB as usize, Duration::ZERO);
    for (i, store) in stores.iter().enumerate() {
        garbage(store, 10 * KIB as usize + i);
        warm(store, &format!("stale-{i}"), 30 * KIB as usize, 10 * DAY);
    }
    let (disk, half) = hopeless(tmp.path());
    let disk = Arc::new(disk);
    let policy = auto(FreeSpaceFloor::Bytes(half));
    // A build anywhere on the shared store holds it shared: every attempt
    // skips at once, without stamping.
    let busy = stores[3].lock().unwrap();
    for store in &stores[..3] {
        assert!(store.try_maintain_with(&policy, &*disk).unwrap().is_none());
        assert!(!store.local_root().join(".last-pressure-warm-gc").exists());
    }
    assert!(!shared.join(".last-pressure-gc").exists());
    drop(busy);
    let barrier = Arc::new(Barrier::new(3));
    let handles: Vec<_> = (0..3)
        .map(|i| {
            let store = stores[i].clone();
            let disk = Arc::clone(&disk);
            let policy = policy.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                // Retry while another worktree holds the exclusive lock.
                let mut outcomes = Vec::new();
                for _ in 0..400 {
                    match store.try_maintain_with(&policy, &*disk).unwrap() {
                        Some(o) => outcomes.push(o),
                        None if store.local_root().join(".last-pressure-warm-gc").exists() => break,
                        None => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
                outcomes
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let all: Vec<_> = results.iter().flatten().collect();
    // Each worktree relieved its own warm tier exactly once; the shared tiers
    // ran in exactly one pass within the cooldown.
    for (i, r) in results.iter().enumerate() {
        assert_eq!(r.len(), 1, "worktree {i}: {r:#?}");
        assert!(r[0].pressure.as_ref().unwrap().warm.ran);
        assert!(!stores[i]
            .warm_dir(&Digest::of(format!("stale-{i}").as_bytes()))
            .exists());
    }
    let shared_runs = all
        .iter()
        .filter(|o| o.pressure.as_ref().unwrap().garbage.ran)
        .count();
    assert_eq!(shared_runs, 1);
    assert!(stores[3].warm_dir(&Digest::of(b"stale-3")).exists());
    assert!(!stores[3]
        .local_root()
        .join(".last-pressure-warm-gc")
        .exists());
    // Today's shared entry stays despite unrelieved pressure.
    assert!(stores[0].actions().lookup(&kept).unwrap().is_some());
    assert!(stores[0].cas().has(&kept_blob));
}

#[test]
fn outcome_disk_accounting_reports_deduplication() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();
    let shared_blob = store.cas().put(&[b's'; 1000]).unwrap();
    let own = store.cas().put(&[b'o'; 300]).unwrap();
    let orphan = store.cas().put(&[b'x'; 77]).unwrap();
    for (name, outputs) in [
        ("one", vec![shared_blob]),
        ("two", vec![shared_blob, own]),
        ("three", vec![shared_blob, Digest::of(b"absent")]),
    ] {
        guard
            .actions()
            .insert(
                &Digest::of(name.as_bytes()),
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: outputs
                        .into_iter()
                        .enumerate()
                        .map(|(i, d)| (format!("o{i}"), d))
                        .collect(),
                    provenance: None,
                },
            )
            .unwrap();
    }
    drop(guard);
    let acct = store.accounting().unwrap();
    let d = acct.dedup;
    assert_eq!(d.roots, 3);
    assert_eq!(d.references, 4);
    assert_eq!(d.referenced_bytes, 3 * 1000 + 300);
    assert_eq!(d.unique_bytes, 1300);
    assert_eq!(d.saved_bytes(), 2000);
    assert_eq!(d.missing_references, 1);
    assert_eq!((d.unreferenced_blobs, d.unreferenced_bytes), (1, 77));
    assert!(store.cas().has(&orphan));
    assert_eq!(acct.stats.blobs_count, 3);
}
