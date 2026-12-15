//! Independent daily schedules for shared cache GC and local warm tree expiry.
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::{GcPolicy, GcReport, Store};

pub(crate) const DAY: Duration = Duration::from_secs(86_400);

/// All limits are opt-in. The byte target applies only to shared cache data.
/// Warm trees can be removed only by setting an explicit local age limit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenancePolicy {
    pub max_bytes: Option<u64>,
    pub max_age: Option<Duration>,
    pub warm_max_age: Option<Duration>,
}

impl Store {
    /// Try a maintenance pass before acquiring the normal build guard.
    /// Returns None if disabled, recently attempted, or busy. Never waits on
    /// another build. An admitted pass runs synchronously under exclusive GC locks.
    pub fn try_maintain(&self, policy: &MaintenancePolicy) -> io::Result<Option<GcReport>> {
        let cache = policy.max_bytes.is_some() || policy.max_age.is_some();
        let warm = policy.warm_max_age.is_some();
        if !cache && !warm {
            return Ok(None);
        }
        if policy.max_bytes == Some(0)
            || [policy.max_age, policy.warm_max_age]
                .into_iter()
                .flatten()
                .any(|age| age < DAY)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "automatic maintenance needs positive byte limits and ages of at least one day",
            ));
        }
        let cache_stamp = self.store_root().join(".last-auto-gc");
        let warm_stamp = self.local_root().join(".last-auto-warm-gc");
        if !(cache && due(&cache_stamp)? || warm && due(&warm_stamp)?) {
            return Ok(None);
        }
        let Some(guard) = self.try_lock_exclusive_store()? else {
            return Ok(None);
        };
        // Recheck under both locks. Stamp attempts before scanning so a slow
        // or failing pass cannot trigger a retry storm from other worktrees.
        let cache = cache && due(&cache_stamp)?;
        let warm = warm && due(&warm_stamp)?;
        if !cache && !warm {
            return Ok(None);
        }
        if warm {
            stamp(&warm_stamp)?;
        }
        if cache {
            stamp(&cache_stamp)?;
        }
        let limits = GcPolicy {
            max_age: if cache { policy.max_age } else { None },
            max_bytes: if cache { policy.max_bytes } else { None },
            warm_max_age: if warm { policy.warm_max_age } else { None },
            ..GcPolicy::default()
        };
        guard.gc_inner(&limits, true).map(Some)
    }
}

fn due(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => {
            Ok(meta.modified()?.elapsed().unwrap_or_default() >= DAY)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected an empty maintenance stamp at {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn stamp(path: &Path) -> io::Result<()> {
    // Atomic replacement never writes through an existing link.
    tempfile::NamedTempFile::new_in(path.parent().unwrap())?.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;
    use std::time::SystemTime;

    use super::*;
    use crate::{Digest, StoredResult, WarmManifest};

    fn age(path: &Path) {
        fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - 3 * DAY)
            .unwrap();
    }

    fn age_entry(store: &Store, kind: &str, key: Digest) {
        let hex = key.to_hex();
        age(&store
            .store_root()
            .join(kind)
            .join(&hex[..2])
            .join(&hex[2..]));
    }

    fn old_warm_tree(store: &Store, key: Digest) {
        let guard = store.lock().unwrap();
        let handle = guard.warm(&key);
        let txn = handle.lock();
        fs::create_dir_all(txn.warm_dir()).unwrap();
        fs::write(txn.warm_dir().join("state"), b"local").unwrap();
        txn.commit(&WarmManifest::new("test", BTreeMap::new()))
            .unwrap();
        age(&store.warm_manifest_path(&key));
    }

    #[test]
    fn automatic_gc_only_sweeps_recognized_claims_and_tree_views() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("existing");
        let claims = shared.join("claims");
        let trees = shared.join("trees");
        let key = |name: &str| Digest::of(name.as_bytes()).to_hex();
        let foreign = [
            claims.join("keep.txt"),
            claims.join(key("nonempty")),
            claims.join(key("directory")).join("keep"),
            trees.join(".tmp-backup/keep"),
            trees.join(".tmp-backup/view/keep"),
            trees.join(key("directory")).join("keep"),
            trees.join(format!("set-{}", key("set"))).join("root/keep"),
        ];
        for path in &foreign {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "keep").unwrap();
        }
        let links = [
            claims.join(key("link")),
            trees.join(key("link")),
            trees.join(key("linked-root")).join("root"),
            trees.join(format!("set-{}", key("set"))).join("members"),
        ];
        for link in &links {
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&foreign[0], link).unwrap();
        }
        let stage = trees.join(".tmp-ABC123");
        fs::create_dir_all(stage.join("view/root")).unwrap();
        let invalid_set = trees.join(format!("set-{}", key("invalid")));
        fs::create_dir_all(invalid_set.join("root")).unwrap();
        fs::write(
            invalid_set.join("members"),
            format!("{}\nbad\n", key("dead")),
        )
        .unwrap();

        let store = Store::open_split(&shared, tmp.path().join("local")).unwrap();
        let guard = store.lock().unwrap();
        let producer = Digest::of(b"producer");
        let claim = guard.claim_producer(&producer, Duration::ZERO).unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        let tree = anneal_snapshot::tree::capture(store.cas(), &src).unwrap();
        let view = guard.tree_mount(&tree).unwrap();
        age_entry(&store, "objects", tree);
        drop(guard);
        let policy = MaintenancePolicy {
            max_age: Some(DAY),
            ..Default::default()
        };
        assert!(store.try_maintain(&policy).unwrap().is_none());
        assert!(claims.join(producer.to_hex()).is_file());
        drop(claim);
        assert!(store.try_maintain(&policy).unwrap().is_some());
        assert!(!claims.join(producer.to_hex()).exists());
        assert!(!view.exists());
        assert!(!stage.exists());
        assert!(invalid_set.join("members").is_file());
        for path in foreign {
            assert_eq!(fs::read(&path).unwrap(), b"keep", "{}", path.display());
        }
        for link in links {
            assert!(link.is_symlink(), "{}", link.display());
        }
    }

    #[test]
    fn automatic_gc_does_not_follow_or_unlink_claim_and_tree_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let outside = tmp.path().join("outside");
        let claim = outside.join(Digest::of(b"claim").to_hex());
        let view = outside.join(Digest::of(b"tree").to_hex()).join("root");
        fs::create_dir_all(&view).unwrap();
        fs::write(&claim, []).unwrap();
        for name in ["claims", "trees"] {
            symlink(&outside, store.store_root().join(name)).unwrap();
        }
        store
            .try_maintain(&MaintenancePolicy {
                max_age: Some(DAY),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        for name in ["claims", "trees"] {
            assert!(store.store_root().join(name).is_symlink());
        }
        assert!(claim.is_file());
        assert!(view.is_dir());
    }

    #[test]
    fn automatic_gc_rejects_substituted_cache_directories_and_slots() {
        let policy = MaintenancePolicy {
            max_age: Some(DAY),
            ..Default::default()
        };
        for name in ["objects", "actions", "snapshots", "snapshots/index"] {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::open(tmp.path()).unwrap();
            let blob = store.cas().put(b"keep").unwrap();
            age_entry(&store, "objects", blob);
            let dir = store.store_root().join(name);
            let outside = tmp.path().join("outside");
            fs::rename(&dir, &outside).unwrap();
            symlink(&outside, &dir).unwrap();
            assert!(store.try_maintain(&policy).is_err(), "{name}");
            assert!(store.cas().has(&blob));
            assert!(dir.is_symlink());
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let key = Digest::of(b"snapshot");
        store.snapshots().save_absent(store.cas(), &key).unwrap();
        let index = store
            .store_root()
            .join("snapshots/index")
            .join(key.to_hex());
        let outside = tmp.path().join("outside");
        fs::rename(&index, &outside).unwrap();
        symlink(&outside, &index).unwrap();
        assert!(store
            .lock_exclusive_store()
            .unwrap()
            .gc(&GcPolicy {
                max_bytes: Some(0),
                ..Default::default()
            })
            .is_err());
        assert!(index.is_symlink());
        assert!(outside.is_file());
    }

    #[test]
    fn maintenance_preserves_foreign_stamps() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let stamp = store.store_root().join(".last-auto-gc");
        fs::write(&stamp, "keep").unwrap();
        age(&stamp);
        assert!(due(&stamp).is_err());
        let link = store.local_root().join(".last-auto-warm-gc");
        symlink(&stamp, &link).unwrap();
        assert!(due(&link).is_err());
    }

    #[test]
    fn disabled_and_invalid_policies_do_not_lock_stamp_or_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let orphan = store.cas().put(b"unreferenced").unwrap();
        age_entry(&store, "objects", orphan);
        assert!(store
            .try_maintain(&MaintenancePolicy::default())
            .unwrap()
            .is_none());
        assert!(store
            .try_maintain(&MaintenancePolicy {
                max_bytes: Some(1),
                warm_max_age: Some(Duration::ZERO),
                ..Default::default()
            })
            .is_err());
        assert!(store.cas().has(&orphan));
        assert!(!tmp.path().join("lock").exists());
        assert!(!store.store_root().join(".last-auto-gc").exists());
        assert!(!store.local_root().join(".last-auto-warm-gc").exists());
    }

    #[test]
    fn busy_build_skips_without_stamping_and_warm_handles_keep_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Store::open(tmp.path()).unwrap();
        let b = Store::open_split(a.store_root(), tmp.path().join("b")).unwrap();
        let alternate = Store::open_split(tmp.path().join("alternate"), a.local_root()).unwrap();
        let policy = MaintenancePolicy {
            max_age: Some(DAY),
            warm_max_age: Some(DAY),
            ..Default::default()
        };
        let key = Digest::of(b"building");
        old_warm_tree(&a, key);
        let guard = a.lock().unwrap();
        let warm = guard.warm(&key);
        let txn = warm.lock();
        drop(guard);
        for store in [&a, &b, &alternate] {
            assert!(store.try_maintain(&policy).unwrap().is_none());
            assert!(!store.store_root().join(".last-auto-gc").exists());
            assert!(!store.local_root().join(".last-auto-warm-gc").exists());
        }
        assert!(txn.warm_dir().exists());
        drop(txn);
        drop(warm);
        let report = alternate.try_maintain(&policy).unwrap().unwrap();
        assert_eq!(report.warm_dirs_removed, 1);
        assert!(!a.warm_dir(&key).exists());
        assert!(a.lock().is_ok());
    }

    #[test]
    fn shared_cache_and_each_worktree_have_independent_daily_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("cache");
        let a = Store::open_split(&shared, tmp.path().join("a")).unwrap();
        let b = Store::open_split(&shared, tmp.path().join("b")).unwrap();
        let policy = MaintenancePolicy {
            max_age: Some(DAY),
            warm_max_age: Some(DAY),
            ..Default::default()
        };
        let stale = Digest::of(b"stale");
        let fresh = Digest::of(b"fresh");
        old_warm_tree(&a, stale);
        old_warm_tree(&b, stale);
        fs::create_dir_all(a.warm_dir(&fresh)).unwrap();

        let guard = b.lock().unwrap();
        assert!(a.try_maintain(&policy).unwrap().is_none());
        assert!(a.warm_dir(&stale).exists());
        drop(guard);
        let report = a.try_maintain(&policy).unwrap().unwrap();
        assert_eq!(report.warm_dirs_removed, 1);
        assert!(a.warm_dir(&fresh).exists());
        assert!(b.warm_dir(&stale).exists());
        assert!(!a.warm_manifest_path(&stale).exists());

        // B's warm maintenance must leave the shared store untouched.
        let orphan = b.cas().put(b"orphan").unwrap();
        age_entry(&b, "objects", orphan);
        fs::create_dir_all(shared.join("claims")).unwrap();
        let report = b.try_maintain(&policy).unwrap().unwrap();
        assert_eq!(report.warm_dirs_removed, 1);
        assert!(b.cas().has(&orphan));
        assert!(shared.join("claims").is_dir());
        assert!(a.try_maintain(&policy).unwrap().is_none());
        assert!(b.try_maintain(&policy).unwrap().is_none());

        age(&shared.join(".last-auto-gc"));
        assert_eq!(b.try_maintain(&policy).unwrap().unwrap().blobs_removed, 1);
        assert!(!a.cas().has(&orphan));
    }

    #[test]
    fn automatic_budget_protects_touched_hits_recent_snapshots_and_new_blobs() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let guard = store.lock().unwrap();
        let hot = Digest::of(b"hot");
        let stale = Digest::of(b"stale");
        for key in [hot, stale] {
            let digest = store.cas().put(key.as_bytes()).unwrap();
            age_entry(&store, "objects", digest);
            guard
                .actions()
                .insert(
                    &key,
                    &StoredResult {
                        exit_code: 0,
                        test_exit_code: None,
                        outputs: BTreeMap::from([("out".to_owned(), digest)]),
                        provenance: None,
                    },
                )
                .unwrap();
            age_entry(&store, "actions", key);
        }
        store.actions().touch_if_older(&hot, DAY);
        let fresh = store.cas().put(b"fresh input").unwrap();
        store.snapshots().save_absent(store.cas(), &hot).unwrap();
        drop(guard);
        old_warm_tree(&store, stale);
        let report = store
            .try_maintain(&MaintenancePolicy {
                max_bytes: Some(1),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(report.actions_removed, 1);
        assert_eq!(report.blobs_removed, 1);
        assert!(store.actions().lookup(&stale).unwrap().is_none());
        assert!(store
            .actions()
            .lookup_verified(&hot, store.cas(), crate::Verify::Stats)
            .unwrap()
            .is_some());
        assert!(store.cas().has(&fresh));
        assert!(store.snapshots().has(&hot));
        assert!(store.warm_dir(&stale).exists());
    }

    #[test]
    fn cache_age_expires_old_snapshots_and_respects_warm_baselines() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let guard = store.lock().unwrap();
        let key = Digest::of(b"stale");
        store.snapshots().save_absent(store.cas(), &key).unwrap();
        age(&store
            .store_root()
            .join("snapshots/index")
            .join(key.to_hex()));
        let input = store.cas().put(b"input").unwrap();
        age_entry(&store, "objects", input);
        let entry = crate::WarmEntry {
            digest: input,
            mtime_nanos: 0,
            size: 5,
        };
        guard
            .warm(&key)
            .lock()
            .commit(&WarmManifest::new(
                "test",
                BTreeMap::from([("source".into(), entry)]),
            ))
            .unwrap();
        drop(guard);
        let report = store
            .try_maintain(&MaintenancePolicy {
                max_age: Some(DAY),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(report.snapshots_removed, 1);
        assert!(!store.snapshots().has(&key));
        assert!(store.cas().has(&input));
    }

    #[test]
    fn warm_only_never_sweeps_cache_or_follows_substituted_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let key = Digest::of(b"link");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let survivor = outside.join("state");
        fs::write(&survivor, "keep").unwrap();
        std::os::unix::fs::symlink(&outside, store.warm_dir(&key)).unwrap();
        let policy = MaintenancePolicy {
            warm_max_age: Some(DAY),
            ..Default::default()
        };
        assert!(store.try_maintain(&policy).is_err());
        assert!(survivor.exists());
        assert!(!store.store_root().join(".last-auto-gc").exists());
        assert!(store.try_maintain(&policy).unwrap().is_none());
        assert!(store.lock().is_ok());
    }
}
