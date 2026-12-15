//! Store inspection (`Store::stats`) and crash-safe garbage collection
//! (`WorkspaceGuard::gc`).
//!
//! ## Safety & Deletion Order
//!
//! Store writes follow **pointees first, pointers last** (CAS blobs → manifests
//! → action/snapshot indices). Garbage collection runs the exact inverse —
//! **pointers first, pointees last** — under the exclusive workspace flock
//! (`WorkspaceGuard`):
//!
//! 1. Evict expired / over-budget action entries, snapshot index slots, and
//!    (when opted in) warm directories + their commit records.
//! 2. Compute the live CAS blob set from every surviving root:
//!    - Surviving `store/actions/` output digests, **recursively expanding any
//!      `anneal-tree-v1` canonical tree manifests**.
//!    - Surviving `store/snapshots/index/` manifest digests **and every file
//!      blob referenced inside each snapshot manifest**.
//!    - Surviving `local/warm-meta/<key>/inputs` baselines (best-effort; warm
//!      sync only re-links desired blobs, but preserving referenced blobs avoids
//!      surprise re-ingests).
//! 3. Sweep every CAS blob not in the live set.
//!
//! Even if a crash interrupts GC mid-way, step 1 only removes pointers first
//! (leaving at worst extra unreferenced blobs for the next GC), and use-time
//! verification (`ActionCache::lookup_verified` / `SnapshotStore::restore`)
//! always fails open to re-execution.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anneal_core::Digest;
use anneal_snapshot::SnapshotStore;

use crate::action_cache::ActionEntryMeta;
use crate::warm::load_warm_manifest;
use crate::{Recovered, Store, WorkspaceGuard};

/// Size and entry counts for an `.anneal/` store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub blobs_count: u64,
    pub blobs_bytes: u64,
    pub actions_count: u64,
    pub actions_bytes: u64,
    pub snapshots_count: u64,
    pub warm_dirs_count: u64,
    pub warm_dirs_bytes: u64,
    pub total_bytes: u64,
}

/// Controls what [`WorkspaceGuard::gc`] prunes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcPolicy {
    /// Report what would be removed without deleting anything on disk.
    pub dry_run: bool,
    /// Evict action entries, snapshot slots, and (if `prune_warm`) warm dirs
    /// whose modification time is older than `max_age`.
    pub max_age: Option<Duration>,
    /// Target upper bound on retained store bytes (`blobs + actions + warm`).
    /// Evicts oldest roots (LRU by mtime) until the retained footprint is at
    /// or below `max_bytes` or no evictable roots remain.
    pub max_bytes: Option<u64>,
    /// Also prune machine-local warm directories (`local/warm/` and
    /// `local/warm-meta/`). When `prune_warm` is true with neither `max_age`,
    /// `warm_max_age`, nor `max_bytes`, all warm directories are pruned.
    pub prune_warm: bool,
    /// Evict local warm directories older than `warm_max_age` without expiring
    /// shared `store/` actions or blobs (so forgotten worktrees free disk space
    /// while shared `rustc` CAS entries stay warm for instant recovery).
    pub warm_max_age: Option<Duration>,
}

/// Summary of what [`WorkspaceGuard::gc`] removed (or would remove under `dry_run`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GcReport {
    pub dry_run: bool,
    pub actions_removed: u64,
    pub actions_bytes_freed: u64,
    pub snapshots_removed: u64,
    pub warm_dirs_removed: u64,
    pub warm_bytes_freed: u64,
    pub blobs_removed: u64,
    pub blobs_bytes_freed: u64,
}

impl GcReport {
    pub fn total_bytes_freed(&self) -> u64 {
        self.actions_bytes_freed
            .saturating_add(self.warm_bytes_freed)
            .saturating_add(self.blobs_bytes_freed)
    }
}

struct WarmDirInfo {
    warm_path: PathBuf,
    meta_dir: PathBuf,
    bytes: u64,
    modified: Option<SystemTime>,
    referenced_blobs: HashSet<Digest>,
}

/// One candidate root eligible for LRU eviction under `max_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvictTarget {
    Action(usize),
    Snapshot(usize),
    Warm(usize),
}

impl Store {
    /// Inspect the store's current entry counts and byte footprint. Read-only:
    /// does not require the workspace flock.
    pub fn stats(&self) -> io::Result<StoreStats> {
        let blobs = self.cas().list_blobs()?;
        let blobs_count = blobs.len() as u64;
        let blobs_bytes: u64 = blobs.iter().map(|b| b.size).sum();

        let actions = self.actions().list_entries()?;
        let actions_count = actions.len() as u64;
        let actions_bytes: u64 = actions.iter().map(|a| a.size).sum();

        let snapshots = self.snapshots().list_slots()?;
        let snapshots_count = snapshots.len() as u64;

        let warm_dirs = scan_warm_dirs(self)?;
        let warm_dirs_count = warm_dirs.len() as u64;
        let warm_dirs_bytes: u64 = warm_dirs.iter().map(|w| w.bytes).sum();

        let total_bytes = blobs_bytes
            .saturating_add(actions_bytes)
            .saturating_add(warm_dirs_bytes);

        Ok(StoreStats {
            blobs_count,
            blobs_bytes,
            actions_count,
            actions_bytes,
            snapshots_count,
            warm_dirs_count,
            warm_dirs_bytes,
            total_bytes,
        })
    }
}

impl WorkspaceGuard {
    /// Run garbage collection over the store according to `policy`. Requires
    /// the write capability (`WorkspaceGuard`) so GC never races with an active
    /// build.
    pub fn gc(&self, policy: &GcPolicy) -> io::Result<GcReport> {
        if !self.exclusive_store {
            return Err(io::Error::other(
                "gc on a split store requires Store::lock_exclusive_store()",
            ));
        }
        let store = self.store();
        let cas = store.cas();

        // 1. Inventory blobs, actions, snapshots, and warm directories.
        let blobs = cas.list_blobs()?;
        let blob_sizes: HashMap<Digest, u64> = blobs.iter().map(|b| (b.digest, b.size)).collect();

        let actions = store.actions().list_entries()?;
        let snapshots = store.snapshots().list_slots()?;
        let warm_dirs = scan_warm_dirs(store)?;

        let mut tree_cache: HashMap<Digest, Vec<Digest>> = HashMap::new();
        let action_refs: Vec<HashSet<Digest>> = actions
            .iter()
            .map(|a| collect_action_blobs(cas, a, &mut tree_cache))
            .collect();
        let snapshot_refs: Vec<HashSet<Digest>> = snapshots
            .iter()
            .map(|s| {
                let mut set = HashSet::new();
                set.insert(s.manifest);
                if let Ok(children) = SnapshotStore::manifest_referenced_blobs(cas, &s.manifest) {
                    set.extend(children);
                }
                set
            })
            .collect();

        let mut action_alive = vec![true; actions.len()];
        let mut snapshot_alive = vec![true; snapshots.len()];
        let mut warm_alive = vec![true; warm_dirs.len()];

        // 2. Age-based pruning.
        if let Some(max_age) = policy.max_age {
            if let Some(cutoff) = SystemTime::now().checked_sub(max_age) {
                for (i, a) in actions.iter().enumerate() {
                    if a.modified.is_some_and(|m| m < cutoff) {
                        action_alive[i] = false;
                    }
                }
                for (i, s) in snapshots.iter().enumerate() {
                    if s.modified.is_some_and(|m| m < cutoff) {
                        snapshot_alive[i] = false;
                    }
                }
                if policy.prune_warm && policy.warm_max_age.is_none() {
                    for (i, w) in warm_dirs.iter().enumerate() {
                        if w.modified.is_some_and(|m| m < cutoff) {
                            warm_alive[i] = false;
                        }
                    }
                }
            }
        } else if policy.prune_warm && policy.max_bytes.is_none() && policy.warm_max_age.is_none() {
            // Explicit `--prune-warm` without age/size limits drops all warm trees.
            warm_alive.fill(false);
        }

        if let Some(warm_age) = policy.warm_max_age {
            if let Some(cutoff) = SystemTime::now().checked_sub(warm_age) {
                for (i, w) in warm_dirs.iter().enumerate() {
                    if w.modified.is_some_and(|m| m <= cutoff) {
                        warm_alive[i] = false;
                    }
                }
            }
        }

        // 3. Build refcounts over currently-surviving roots so `--max-bytes`
        //    LRU eviction accurately accounts for shared CAS blobs.
        let mut refcounts: HashMap<Digest, usize> = HashMap::new();
        let mut live_blobs_bytes: u64 = 0;

        let add_ref = |d: Digest, rc: &mut HashMap<Digest, usize>, bytes: &mut u64| {
            let count = rc.entry(d).or_insert(0);
            if *count == 0 {
                if let Some(&sz) = blob_sizes.get(&d) {
                    *bytes = bytes.saturating_add(sz);
                }
            }
            *count += 1;
        };

        for (i, refs) in action_refs.iter().enumerate() {
            if action_alive[i] {
                for &d in refs {
                    add_ref(d, &mut refcounts, &mut live_blobs_bytes);
                }
            }
        }
        for (i, refs) in snapshot_refs.iter().enumerate() {
            if snapshot_alive[i] {
                for &d in refs {
                    add_ref(d, &mut refcounts, &mut live_blobs_bytes);
                }
            }
        }
        for (i, w) in warm_dirs.iter().enumerate() {
            if warm_alive[i] {
                for &d in &w.referenced_blobs {
                    add_ref(d, &mut refcounts, &mut live_blobs_bytes);
                }
            }
        }

        let mut live_actions_bytes: u64 = actions
            .iter()
            .enumerate()
            .filter(|(i, _)| action_alive[*i])
            .map(|(_, a)| a.size)
            .sum();
        let mut live_warm_bytes: u64 = warm_dirs
            .iter()
            .enumerate()
            .filter(|(i, _)| warm_alive[*i])
            .map(|(_, w)| w.bytes)
            .sum();

        // 4. Size-budget LRU eviction (oldest roots first).
        if let Some(budget) = policy.max_bytes {
            let mut candidates: Vec<(SystemTime, EvictTarget)> = Vec::new();
            for (i, a) in actions.iter().enumerate() {
                if action_alive[i] {
                    candidates.push((
                        a.modified.unwrap_or(SystemTime::UNIX_EPOCH),
                        EvictTarget::Action(i),
                    ));
                }
            }
            for (i, s) in snapshots.iter().enumerate() {
                if snapshot_alive[i] {
                    candidates.push((
                        s.modified.unwrap_or(SystemTime::UNIX_EPOCH),
                        EvictTarget::Snapshot(i),
                    ));
                }
            }
            if policy.prune_warm {
                for (i, w) in warm_dirs.iter().enumerate() {
                    if warm_alive[i] {
                        candidates.push((
                            w.modified.unwrap_or(SystemTime::UNIX_EPOCH),
                            EvictTarget::Warm(i),
                        ));
                    }
                }
            }
            // Oldest first.
            candidates.sort_by_key(|(mtime, _)| *mtime);

            let dec_refs =
                |refs: &HashSet<Digest>, rc: &mut HashMap<Digest, usize>, bytes: &mut u64| {
                    for &d in refs {
                        if let Some(c) = rc.get_mut(&d) {
                            *c = c.saturating_sub(1);
                            if *c == 0 {
                                rc.remove(&d);
                                if let Some(&sz) = blob_sizes.get(&d) {
                                    *bytes = bytes.saturating_sub(sz);
                                }
                            }
                        }
                    }
                };

            for (_, target) in candidates {
                let current_total = live_blobs_bytes
                    .saturating_add(live_actions_bytes)
                    .saturating_add(live_warm_bytes);
                if current_total <= budget {
                    break;
                }
                match target {
                    EvictTarget::Action(i) => {
                        action_alive[i] = false;
                        live_actions_bytes = live_actions_bytes.saturating_sub(actions[i].size);
                        dec_refs(&action_refs[i], &mut refcounts, &mut live_blobs_bytes);
                    }
                    EvictTarget::Snapshot(i) => {
                        snapshot_alive[i] = false;
                        dec_refs(&snapshot_refs[i], &mut refcounts, &mut live_blobs_bytes);
                    }
                    EvictTarget::Warm(i) => {
                        warm_alive[i] = false;
                        live_warm_bytes = live_warm_bytes.saturating_sub(warm_dirs[i].bytes);
                        dec_refs(
                            &warm_dirs[i].referenced_blobs,
                            &mut refcounts,
                            &mut live_blobs_bytes,
                        );
                    }
                }
            }
        }

        // 5. Tally removals and apply in crash-safe pointer-first order.
        let mut report = GcReport {
            dry_run: policy.dry_run,
            ..GcReport::default()
        };

        for (i, a) in actions.iter().enumerate() {
            if !action_alive[i] {
                report.actions_removed += 1;
                report.actions_bytes_freed = report.actions_bytes_freed.saturating_add(a.size);
                if !policy.dry_run {
                    store.actions().remove_entry(&a.key)?;
                }
            }
        }

        for (i, s) in snapshots.iter().enumerate() {
            if !snapshot_alive[i] {
                report.snapshots_removed += 1;
                if !policy.dry_run {
                    store.snapshots().remove_slot(&s.key)?;
                }
            }
        }

        for (i, w) in warm_dirs.iter().enumerate() {
            if !warm_alive[i] {
                report.warm_dirs_removed += 1;
                report.warm_bytes_freed = report.warm_bytes_freed.saturating_add(w.bytes);
                if !policy.dry_run {
                    // Pointer (commit record) before pointee (warm tree).
                    if w.meta_dir.exists() {
                        let _ = fs::remove_dir_all(&w.meta_dir);
                    }
                    if w.warm_path.exists() {
                        let _ = fs::remove_dir_all(&w.warm_path);
                    }
                }
            }
        }

        // Drop derived tree hardlinks before sweeping their CAS blobs.
        if !policy.dry_run {
            self.sweep_claims()?;
            self.sweep_tree_mounts(|d| refcounts.contains_key(d))?;
        }

        // Sweep unreferenced CAS blobs last.
        for blob in &blobs {
            if !refcounts.contains_key(&blob.digest) {
                report.blobs_removed += 1;
                report.blobs_bytes_freed = report.blobs_bytes_freed.saturating_add(blob.size);
                if !policy.dry_run {
                    cas.remove_blob(&blob.digest)?;
                }
            }
        }

        Ok(report)
    }
}

/// Collect all CAS digests referenced by one action cache entry, expanding any
/// output blob that is an `anneal-tree-v1` directory manifest.
fn collect_action_blobs(
    cas: &anneal_cas::Cas,
    entry: &ActionEntryMeta,
    tree_cache: &mut HashMap<Digest, Vec<Digest>>,
) -> HashSet<Digest> {
    let mut out = HashSet::new();
    for &digest in entry.result.outputs.values() {
        out.insert(digest);
        if let Some(children) = tree_cache.get(&digest) {
            out.extend(children.iter().copied());
        } else {
            let children = match cas.get(&digest) {
                Ok(Some(bytes)) => {
                    anneal_snapshot::tree::referenced_blobs(&bytes).unwrap_or_default()
                }
                _ => Vec::new(),
            };
            out.extend(children.iter().copied());
            tree_cache.insert(digest, children);
        }
    }
    out
}

/// Scan `local/warm/` and `local/warm-meta/` for warm directories, their total
/// disk footprint, last-modified time, and any CAS digests referenced in their
/// commit records.
fn scan_warm_dirs(store: &Store) -> io::Result<Vec<WarmDirInfo>> {
    let warm_root = store.local_root().join("warm");
    let meta_root = store.local_root().join("warm-meta");
    let mut names: HashSet<String> = HashSet::new();
    for root in [&warm_root, &meta_root] {
        let Ok(rd) = fs::read_dir(root) else {
            continue;
        };
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if !name.starts_with('.') {
                    names.insert(name.to_owned());
                }
            }
        }
    }

    let mut sorted: Vec<String> = names.into_iter().collect();
    sorted.sort();

    let mut out = Vec::with_capacity(sorted.len());
    for name in sorted {
        let warm_path = warm_root.join(&name);
        let meta_dir = meta_root.join(&name);
        let inputs_path = meta_dir.join("inputs");
        let bytes = dir_size(&warm_path).saturating_add(dir_size(&meta_dir));
        let modified = fs::metadata(&inputs_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .or_else(|| {
                fs::metadata(&warm_path)
                    .ok()
                    .and_then(|m| m.modified().ok())
            });

        let mut referenced_blobs = HashSet::new();
        if let Ok(
            Recovered::Clean(manifest)
            | Recovered::Degraded {
                value: manifest, ..
            },
        ) = load_warm_manifest(&inputs_path)
        {
            for (_, entry) in manifest.iter() {
                referenced_blobs.insert(entry.digest);
            }
        }

        out.push(WarmDirInfo {
            warm_path,
            meta_dir,
            bytes,
            modified,
            referenced_blobs,
        });
    }
    Ok(out)
}

/// Recursive byte size of a file or directory tree (without following symlinks).
fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total: u64 = 0;
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    for entry in rd.flatten() {
        total = total.saturating_add(dir_size(&entry.path()));
    }
    total
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs::OpenOptions;

    use super::*;
    use crate::StoredResult;

    fn set_past_mtime(path: &Path, age: Duration) {
        let past = SystemTime::now() - age;
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(past)
            .unwrap();
    }

    #[test]
    fn stats_and_unreferenced_blob_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();

        let kept_blob = store.cas().put(b"referenced-output").unwrap();
        let orphan_blob = store.cas().put(b"orphan-garbage-blob").unwrap();
        let action_key = Digest::of(b"action-1");
        guard
            .actions()
            .insert(
                &action_key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".to_owned(), kept_blob)]),
                    provenance: None,
                },
            )
            .unwrap();

        let stats_before = store.stats().unwrap();
        assert_eq!(stats_before.blobs_count, 2);
        assert_eq!(stats_before.actions_count, 1);

        // Dry run reports the orphan without deleting it.
        let dry = guard
            .gc(&GcPolicy {
                dry_run: true,
                ..GcPolicy::default()
            })
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.blobs_removed, 1);
        assert_eq!(dry.blobs_bytes_freed, b"orphan-garbage-blob".len() as u64);
        assert!(store.cas().has(&orphan_blob), "dry run must not delete");

        // Real GC deletes only the unreferenced blob.
        let report = guard.gc(&GcPolicy::default()).unwrap();
        assert_eq!(report.blobs_removed, 1);
        assert_eq!(report.actions_removed, 0);
        assert!(store.cas().has(&kept_blob));
        assert!(!store.cas().has(&orphan_blob));
    }

    #[test]
    fn gc_preserves_tree_artifact_and_snapshot_child_blobs() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();

        // 1. Capture a tree artifact and attach it to a live action cache entry.
        let tree_src = tmp.path().join("dist");
        fs::create_dir_all(tree_src.join("sub")).unwrap();
        fs::write(tree_src.join("sub/app.js"), b"console.log('tree')").unwrap();
        let tree_digest = anneal_snapshot::tree::capture(store.cas(), &tree_src).unwrap();
        let tree_child = Digest::of(b"console.log('tree')");
        let mount = guard.tree_mount(&tree_digest).unwrap();

        guard
            .actions()
            .insert(
                &Digest::of(b"tree-action"),
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("dist".to_owned(), tree_digest)]),
                    provenance: None,
                },
            )
            .unwrap();

        // 2. Save a snapshot and verify its manifest + file blobs are preserved.
        let snap_src = tmp.path().join("target");
        fs::create_dir_all(&snap_src).unwrap();
        fs::write(snap_src.join("artifact.rlib"), b"compiled-rlib-bytes").unwrap();
        let snap_key = Digest::of(b"snap-key");
        store
            .snapshots()
            .save(store.cas(), &snap_key, &snap_src)
            .unwrap();
        let snap_child = Digest::of(b"compiled-rlib-bytes");

        // 3. Add one genuinely unreferenced blob.
        let orphan = store.cas().put(b"dead-blob").unwrap();

        let report = guard.gc(&GcPolicy::default()).unwrap();
        assert_eq!(report.blobs_removed, 1);
        assert!(store.cas().has(&tree_digest));
        assert!(mount.join("sub/app.js").is_file());
        assert!(
            store.cas().has(&tree_child),
            "tree manifest child blob must be kept"
        );
        assert!(
            store.cas().has(&snap_child),
            "snapshot manifest child blob must be kept"
        );
        assert!(!store.cas().has(&orphan));
    }

    #[test]
    fn gc_max_bytes_evicts_oldest_actions_lru() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();

        let old_blob = store.cas().put(&vec![b'a'; 2000]).unwrap();
        let new_blob = store.cas().put(&vec![b'b'; 2000]).unwrap();

        let old_key = Digest::of(b"old-action");
        let new_key = Digest::of(b"new-action");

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
        guard
            .actions()
            .insert(
                &new_key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".to_owned(), new_blob)]),
                    provenance: None,
                },
            )
            .unwrap();

        // Backdate old_key's entry file so LRU order is deterministic.
        let hex = old_key.to_hex();
        let old_entry_path = store
            .store_root()
            .join("actions")
            .join(&hex[..2])
            .join(&hex[2..]);
        set_past_mtime(&old_entry_path, Duration::from_secs(3600));

        // Budget fits one ~2000-byte blob + entry, not both (~4000 bytes).
        let report = guard
            .gc(&GcPolicy {
                max_bytes: Some(2500),
                ..GcPolicy::default()
            })
            .unwrap();
        assert_eq!(report.actions_removed, 1);
        assert_eq!(report.blobs_removed, 1);
        assert!(store.actions().lookup(&old_key).unwrap().is_none());
        assert!(store.actions().lookup(&new_key).unwrap().is_some());
        assert!(!store.cas().has(&old_blob));
        assert!(store.cas().has(&new_blob));
    }

    #[test]
    fn gc_prune_warm_removes_warm_trees() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();

        let key = Digest::of(b"warm-state");
        let warm_dir = store.warm_dir(&key);
        fs::create_dir_all(&warm_dir).unwrap();
        fs::write(warm_dir.join("big.o"), vec![0u8; 4096]).unwrap();

        let stats = store.stats().unwrap();
        assert_eq!(stats.warm_dirs_count, 1);
        assert!(stats.warm_dirs_bytes >= 4096);

        // Without prune_warm, warm dir is untouched.
        let r1 = guard.gc(&GcPolicy::default()).unwrap();
        assert_eq!(r1.warm_dirs_removed, 0);
        assert!(warm_dir.exists());

        // With prune_warm, warm dir is reclaimed.
        let r2 = guard
            .gc(&GcPolicy {
                prune_warm: true,
                ..GcPolicy::default()
            })
            .unwrap();
        assert_eq!(r2.warm_dirs_removed, 1);
        assert!(r2.warm_bytes_freed >= 4096);
        assert!(!warm_dir.exists());
    }
}
