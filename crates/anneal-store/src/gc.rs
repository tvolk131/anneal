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
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anneal_core::Digest;
use anneal_snapshot::SnapshotStore;

use crate::action_cache::ActionEntryMeta;
use crate::maintenance::DAY;
use crate::warm::load_warm_manifest;
use crate::{Store, WorkspaceGuard};

/// Optional cache directories may predate the store. Never follow a link
/// in place of a directory when looking for disposable entries.
pub(super) fn sweep_entries(path: &Path) -> io::Result<Option<fs::ReadDir>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path).map(Some),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Only the lowercase spelling is emitted by store writers.
pub(super) fn store_digest(name: &str) -> Option<Digest> {
    Digest::from_hex(name)
        .ok()
        .filter(|_| !name.bytes().any(|b| b.is_ascii_uppercase()))
}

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
    pub staging_files_removed: u64,
    pub staging_bytes_freed: u64,
}

impl GcReport {
    pub fn total_bytes_freed(&self) -> u64 {
        self.actions_bytes_freed
            .saturating_add(self.warm_bytes_freed)
            .saturating_add(self.blobs_bytes_freed)
            .saturating_add(self.staging_bytes_freed)
    }

    /// Field-wise sum, used to combine the tiers of one pressure pass.
    pub fn merged(mut self, other: &GcReport) -> GcReport {
        self.zip(other, u64::saturating_add);
        self
    }

    /// Field-wise difference. Two dry runs over the same state report the
    /// same garbage, so later tiers subtract it to avoid double counting.
    pub(crate) fn without(mut self, other: &GcReport) -> GcReport {
        self.zip(other, u64::saturating_sub);
        self
    }

    fn zip(&mut self, o: &GcReport, f: fn(u64, u64) -> u64) {
        for (a, b) in [
            (&mut self.actions_removed, o.actions_removed),
            (&mut self.actions_bytes_freed, o.actions_bytes_freed),
            (&mut self.snapshots_removed, o.snapshots_removed),
            (&mut self.warm_dirs_removed, o.warm_dirs_removed),
            (&mut self.warm_bytes_freed, o.warm_bytes_freed),
            (&mut self.blobs_removed, o.blobs_removed),
            (&mut self.blobs_bytes_freed, o.blobs_bytes_freed),
            (&mut self.staging_files_removed, o.staging_files_removed),
            (&mut self.staging_bytes_freed, o.staging_bytes_freed),
        ] {
            *a = f(*a, b);
        }
    }
}

/// How much content-addressed deduplication saves, from the roots that keep
/// blobs alive. Counts each blob once per root (action, snapshot, warm
/// baseline). Logical bytes only; see `cache stats --physical` for blocks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DedupStats {
    pub roots: u64,
    /// (root, blob) pairs whose blob is present in the CAS.
    pub references: u64,
    /// Bytes the roots would occupy if every reference stored its own copy.
    pub referenced_bytes: u64,
    /// Bytes of distinct referenced blobs actually stored.
    pub unique_bytes: u64,
    /// Referenced digests with no blob (evicted or never stored).
    pub missing_references: u64,
    /// Blobs no surviving root references. Ordinary GC reclaims these.
    pub unreferenced_blobs: u64,
    pub unreferenced_bytes: u64,
    /// Roots whose manifests could not be read during this lock-free scan.
    pub unreadable_roots: u64,
}

impl DedupStats {
    pub fn saved_bytes(&self) -> u64 {
        self.referenced_bytes.saturating_sub(self.unique_bytes)
    }
}

/// Logical inventory plus deduplication accounting for `cache stats`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreAccounting {
    pub stats: StoreStats,
    pub dedup: DedupStats,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarmScan {
    Full,   // Manual GC and stats include local bytes in totals.
    Mark,   // Automatic cache GC only needs references from warm baselines.
    Expire, // Warm-only maintenance needs just the key and timestamp.
}

pub(crate) struct WarmDirInfo {
    pub(crate) name: String,
    pub(crate) warm_path: PathBuf,
    pub(crate) meta_dir: PathBuf,
    bytes: u64,
    pub(crate) modified: Option<SystemTime>,
    referenced_blobs: HashSet<Digest>,
}

impl WarmDirInfo {
    /// Pointer (commit record) before pointee (warm tree). Never follows a
    /// link: both paths were checked to be real directories by the scan and
    /// `remove_dir_all` does not traverse symlinks.
    pub(crate) fn remove(&self) -> io::Result<()> {
        for dir in [&self.meta_dir, &self.warm_path] {
            #[cfg(target_os = "linux")]
            if dir == &self.warm_path {
                crate::remove_legacy_accounts(dir);
            }
            match crate::remove_dir_all_resilient(dir) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                result => result?,
            }
        }
        Ok(())
    }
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

        let warm_dirs = scan_warm_dirs(self, WarmScan::Full)?;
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

    /// `stats` plus deduplication accounting. Read-only and lock-free, like
    /// `stats`: manifests that vanish under a concurrent GC are counted as
    /// unreadable instead of failing the report.
    pub fn accounting(&self) -> io::Result<StoreAccounting> {
        let stats = self.stats()?;
        let cas = self.cas();
        let blobs = cas.list_blobs()?;
        let sizes: HashMap<Digest, u64> = blobs.iter().map(|b| (b.digest, b.size)).collect();
        let mut dedup = DedupStats::default();
        let mut live: HashSet<Digest> = HashSet::new();
        let mut tree_cache = HashMap::new();
        let mut count_root = |refs: Option<HashSet<Digest>>, dedup: &mut DedupStats| {
            let Some(refs) = refs else {
                dedup.unreadable_roots += 1;
                return;
            };
            dedup.roots += 1;
            for digest in refs {
                match sizes.get(&digest) {
                    Some(&size) => {
                        dedup.references += 1;
                        dedup.referenced_bytes = dedup.referenced_bytes.saturating_add(size);
                        if live.insert(digest) {
                            dedup.unique_bytes = dedup.unique_bytes.saturating_add(size);
                        }
                    }
                    None => dedup.missing_references += 1,
                }
            }
        };
        for action in self.actions().list_entries()? {
            let refs = collect_action_blobs(cas, &action, &mut tree_cache).ok();
            count_root(refs, &mut dedup);
        }
        for slot in self.snapshots().list_slots()? {
            let refs = SnapshotStore::manifest_referenced_blobs(cas, &slot.manifest)
                .ok()
                .map(|blobs| {
                    let mut set: HashSet<Digest> = blobs.into_iter().collect();
                    set.insert(slot.manifest);
                    set
                });
            count_root(refs, &mut dedup);
        }
        // Read only well-formed warm keys. A foreign entry does not make the
        // report fail, unlike a GC pass, which must refuse to proceed.
        if let Ok(warm) = scan_warm_dirs(self, WarmScan::Mark) {
            for dir in warm {
                count_root(Some(dir.referenced_blobs), &mut dedup);
            }
        }
        for blob in &blobs {
            if !live.contains(&blob.digest) {
                dedup.unreferenced_blobs += 1;
                dedup.unreferenced_bytes = dedup.unreferenced_bytes.saturating_add(blob.size);
            }
        }
        Ok(StoreAccounting { stats, dedup })
    }
}

impl WorkspaceGuard {
    /// Run garbage collection over the store according to `policy`. Requires
    /// the write capability (`WorkspaceGuard`) so GC never races with an active
    /// build.
    pub fn gc(&self, policy: &GcPolicy) -> io::Result<GcReport> {
        self.gc_inner(policy, false)
    }

    pub(crate) fn gc_inner(&self, policy: &GcPolicy, automatic: bool) -> io::Result<GcReport> {
        self.gc_reclaim(policy, automatic, None)
    }

    /// `reclaim_bytes` evicts the oldest eligible roots until at least that
    /// many retained logical bytes are freed (or no candidates remain). Used
    /// by pressure relief, which knows a deficit rather than a target size.
    /// It combines with `max_bytes` by taking the stricter budget. `Some(0)`
    /// sweeps only unreferenced data, even in an automatic pass.
    pub(crate) fn gc_reclaim(
        &self,
        policy: &GcPolicy,
        automatic: bool,
        reclaim_bytes: Option<u64>,
    ) -> io::Result<GcReport> {
        if !self.exclusive_store {
            return Err(io::Error::other(
                "gc on a split store requires Store::lock_exclusive_store()",
            ));
        }
        let store = self.store();
        let cas = store.cas();

        // Warm-only automatic passes must never sweep shared data. Avoid even
        // walking the shared cache when only this worktree's stamp is due.
        let warm_only = automatic
            && policy.max_age.is_none()
            && policy.max_bytes.is_none()
            && reclaim_bytes.is_none();
        let now = SystemTime::now();
        let protected = |modified: Option<SystemTime>| {
            automatic
                && modified
                    .and_then(|m| now.duration_since(m).ok())
                    .is_none_or(|age| age < DAY)
        };

        // 1. Inventory blobs, actions, snapshots, and warm directories.
        let mut staging = Vec::new();
        let (blobs, actions, stale_actions, snapshots) = if warm_only {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new())
        } else {
            // These inventory roots are created on open. Following a
            // substituted directory could sweep a different store, and
            // skipping it could drop references needed by the mark phase.
            for name in ["objects", "actions", "snapshots", "snapshots/index"] {
                let path = store.store_root().join(name);
                if !fs::symlink_metadata(&path)?.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected store directory at {}", path.display()),
                    ));
                }
            }
            let blobs = cas.list_blobs_with_staging(|path| staging.push(path))?;
            let (actions, stale_actions) = store.actions().list_entries_for_gc(&mut staging)?;
            let snapshots = store.snapshots().list_slots()?;
            (blobs, actions, stale_actions, snapshots)
        };
        let blob_sizes: HashMap<Digest, u64> = blobs.iter().map(|b| (b.digest, b.size)).collect();

        let warm_scan = if warm_only {
            WarmScan::Expire
        } else if automatic {
            WarmScan::Mark
        } else {
            WarmScan::Full
        };
        let warm_dirs = scan_warm_dirs(store, warm_scan)?;

        let mut tree_cache: HashMap<Digest, Vec<Digest>> = HashMap::new();
        let action_refs: Vec<HashSet<Digest>> = actions
            .iter()
            .map(|a| collect_action_blobs(cas, a, &mut tree_cache))
            .collect::<io::Result<_>>()?;
        let snapshot_refs: Vec<HashSet<Digest>> = snapshots
            .iter()
            .map(|s| {
                let mut set = HashSet::new();
                set.insert(s.manifest);
                set.extend(SnapshotStore::manifest_referenced_blobs(cas, &s.manifest)?);
                Ok(set)
            })
            .collect::<io::Result<_>>()?;

        let mut action_alive = vec![true; actions.len()];
        let mut snapshot_alive = vec![true; snapshots.len()];
        let mut warm_alive = vec![true; warm_dirs.len()];

        // 2. Age-based pruning.
        if let Some(max_age) = policy.max_age {
            if let Some(cutoff) = now.checked_sub(max_age) {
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
            if let Some(cutoff) = now.checked_sub(warm_age) {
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

        // Young blobs, including newly ingested inputs without action roots,
        // survive automatic sweeps. Their bytes still count toward the target.
        for blob in &blobs {
            if protected(blob.modified) {
                add_ref(blob.digest, &mut refcounts, &mut live_blobs_bytes);
            }
        }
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

        // 4. Size-budget LRU eviction (oldest roots first). A reclaim target
        //    becomes a budget relative to what survives the age limits.
        let retained = live_blobs_bytes
            .saturating_add(live_actions_bytes)
            .saturating_add(live_warm_bytes);
        let reclaim_budget = reclaim_bytes.map(|r| retained.saturating_sub(r));
        let budget = match (policy.max_bytes, reclaim_budget) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(budget) = budget {
            let mut candidates: Vec<(SystemTime, EvictTarget)> = Vec::new();
            for (i, a) in actions.iter().enumerate() {
                if action_alive[i] && !protected(a.modified) {
                    candidates.push((
                        a.modified.unwrap_or(SystemTime::UNIX_EPOCH),
                        EvictTarget::Action(i),
                    ));
                }
            }
            for (i, s) in snapshots.iter().enumerate() {
                if snapshot_alive[i] && !protected(s.modified) {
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

        // Sweep corrupt active action files and stale active files left behind
        // for durably quarantined keys (never touching quarantine records).
        for (key, size) in &stale_actions {
            report.actions_removed += 1;
            report.actions_bytes_freed = report.actions_bytes_freed.saturating_add(*size);
            if !policy.dry_run {
                store.actions().remove_regular_entry(key)?;
            }
        }

        for (i, s) in snapshots.iter().enumerate() {
            if !snapshot_alive[i] {
                report.snapshots_removed += 1;
                if !policy.dry_run {
                    // Reading an index slot can succeed through a symlink.
                    // Do not unlink one or proceed to sweep its references.
                    let slot = store
                        .store_root()
                        .join("snapshots/index")
                        .join(s.key.to_hex());
                    if !fs::symlink_metadata(&slot)?.is_file() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("expected snapshot file at {}", slot.display()),
                        ));
                    }
                    store.snapshots().remove_slot(&s.key)?;
                }
            }
        }

        for (i, w) in warm_dirs.iter().enumerate() {
            if !warm_alive[i] {
                report.warm_dirs_removed += 1;
                // Automatic budgets exclude local trees. Only walk the ones
                // actually being removed to report their reclaimed size.
                let bytes = if automatic {
                    dir_size(&w.warm_path).saturating_add(dir_size(&w.meta_dir))
                } else {
                    w.bytes
                };
                report.warm_bytes_freed = report.warm_bytes_freed.saturating_add(bytes);
                if !policy.dry_run {
                    w.remove()?;
                }
            }
        }

        // Drop derived tree views before sweeping their CAS blobs.
        if !policy.dry_run && !warm_only {
            self.sweep_claims()?;
            self.sweep_tree_mounts(|d| refcounts.contains_key(d))?;
        }

        for path in staging {
            sweep_staging_file(&path, now, &mut report)?;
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

// The exclusive store lock excludes active Anneal builds. Also leave a day
// of grace for independent writers that use the CAS outside a build.
fn sweep_staging_file(path: &Path, now: SystemTime, report: &mut GcReport) -> io::Result<()> {
    if !path
        .parent()
        .is_some_and(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
    {
        return Ok(());
    }
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if !meta.is_file()
        || meta
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_none_or(|age| age < DAY)
    {
        return Ok(());
    }
    if !report.dry_run {
        match fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        }
    }
    report.staging_files_removed += 1;
    report.staging_bytes_freed = report.staging_bytes_freed.saturating_add(meta.len());
    Ok(())
}

/// Collect all CAS digests referenced by one action cache entry, expanding any
/// output blob that is an `anneal-tree-v1` directory manifest.
fn collect_action_blobs(
    cas: &anneal_cas::Cas,
    entry: &ActionEntryMeta,
    tree_cache: &mut HashMap<Digest, Vec<Digest>>,
) -> io::Result<HashSet<Digest>> {
    let mut out = HashSet::new();
    for &digest in entry.result.outputs.values() {
        out.insert(digest);
        if let Some(children) = tree_cache.get(&digest) {
            out.extend(children.iter().copied());
        } else {
            let children = tree_children(cas, &digest)?;
            out.extend(children.iter().copied());
            tree_cache.insert(digest, children);
        }
    }
    Ok(out)
}

// Avoid reading every binary output into memory during a maintenance pass.
// An I/O or structural failure while marking live children must abort before
// the sweep, whereas a corrupt regular blob cannot serve as a tree manifest
// and must not wedge GC or automatic retention.
fn tree_children(cas: &anneal_cas::Cas, digest: &Digest) -> io::Result<Vec<Digest>> {
    const HEADER: &[u8] = b"anneal-tree-v1\n";
    let Some(mut file) = (match cas.open_blob(digest) {
        Ok(file) => file,
        Err(e) if anneal_cas::is_corruption(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }) else {
        return Ok(Vec::new());
    };
    let mut bytes = Vec::with_capacity(HEADER.len());
    file.by_ref()
        .take(HEADER.len() as u64)
        .read_to_end(&mut bytes)?;
    if bytes != HEADER {
        return Ok(Vec::new());
    }
    file.read_to_end(&mut bytes)?;
    Ok(anneal_snapshot::tree::referenced_blobs(&bytes).unwrap_or_default())
}

/// Scan `local/warm/` and `local/warm-meta/` for warm directories, their total
/// disk footprint, last-modified time, and any CAS digests referenced in their
/// commit records.
pub(crate) fn scan_warm_dirs(store: &Store, scan: WarmScan) -> io::Result<Vec<WarmDirInfo>> {
    let warm_root = store.local_root().join("warm");
    let meta_root = store.local_root().join("warm-meta");
    let mut names: HashSet<String> = HashSet::new();
    for root in [&warm_root, &meta_root] {
        // Never descend through a symlink substituted for a managed root.
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected warm directory",
            ));
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with('.')
                    || (scan != WarmScan::Full
                        && (name.len() != 16 || !name.bytes().all(|c| c.is_ascii_hexdigit())))
                {
                    continue;
                }
                if !entry.file_type()?.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected warm key directory",
                    ));
                }
                names.insert(name.to_owned());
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
        let modified = match fs::symlink_metadata(&inputs_path) {
            Ok(m) if m.is_file() => m.modified().ok(),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected warm commit file",
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::symlink_metadata(&warm_path)
                .or_else(|_| fs::symlink_metadata(&meta_dir))?
                .modified()
                .ok(),
            Err(e) => return Err(e),
        };
        let bytes = if scan == WarmScan::Full {
            dir_size(&warm_path).saturating_add(dir_size(&meta_dir))
        } else {
            0
        };

        let mut referenced_blobs = HashSet::new();
        if scan != WarmScan::Expire {
            if let Some(manifest) = load_warm_manifest(&inputs_path)?.into_value() {
                referenced_blobs.extend(manifest.iter().map(|(_, entry)| entry.digest));
            }
        }

        out.push(WarmDirInfo {
            name,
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
pub(crate) fn dir_size(path: &Path) -> u64 {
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
    fn gc_reclaims_only_stale_regular_cas_staging_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let root = store.store_root().join("objects");
        fs::create_dir_all(root.join("0a")).unwrap();
        let doomed = [".tmp.stream.1.0", ".tmp.cow.1.2", "0a/.tmp.8.123"];
        let keep = [
            ".tmp.1.1",
            "0a/.tmp.1.0.more",
            "0a/.tmp.1.01",
            "0a/.tmp.0.3",
            "0a/.tmp.user",
        ];
        for name in doomed.iter().chain(&keep) {
            fs::write(root.join(name), b"debris").unwrap();
            set_past_mtime(&root.join(name), DAY * 2);
        }
        fs::write(root.join("0a/.tmp.1.7"), b"fresh").unwrap();
        fs::create_dir(root.join("0a/.tmp.1.8")).unwrap();
        let outside = tmp.path().join(".tmp.3.9");
        fs::write(&outside, b"keep").unwrap();
        set_past_mtime(&outside, DAY * 2);
        std::os::unix::fs::symlink(&outside, root.join("0a/.tmp.2.1")).unwrap();
        std::os::unix::fs::symlink(tmp.path(), root.join("ab")).unwrap();
        assert_eq!(
            guard
                .gc_inner(&GcPolicy::default(), true)
                .unwrap()
                .staging_files_removed,
            0
        );
        for dry_run in [true, false] {
            let report = guard
                .gc(&GcPolicy {
                    dry_run,
                    ..GcPolicy::default()
                })
                .unwrap();
            assert_eq!(report.staging_files_removed, 3);
            assert_eq!(report.total_bytes_freed(), 18);
            assert!(doomed
                .iter()
                .all(|name| root.join(name).exists() == dry_run));
            assert!(keep.iter().all(|name| root.join(name).exists()));
            assert!(root.join("0a/.tmp.1.7").is_file());
            assert!(root.join("0a/.tmp.1.8").is_dir());
            assert!(root.join("0a/.tmp.2.1").is_symlink());
            assert!(outside.is_file());
        }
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

    #[test]
    fn outcome_disk_reclaim_bytes_frees_at_least_the_request() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock_exclusive_store().unwrap();
        let keys: Vec<_> = (0..4u32)
            .map(|i| {
                let blob = store.cas().put(&vec![i as u8; 10 * 1024]).unwrap();
                let key = Digest::of(format!("{i}-action").as_bytes());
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
                let hex = key.to_hex();
                let entry = store
                    .store_root()
                    .join("actions")
                    .join(&hex[..2])
                    .join(&hex[2..]);
                set_past_mtime(&entry, DAY * (10 - i));
                key
            })
            .collect();
        let dry = guard
            .gc_reclaim(
                &GcPolicy {
                    dry_run: true,
                    ..GcPolicy::default()
                },
                false,
                Some(15 * 1024),
            )
            .unwrap();
        assert_eq!(dry.actions_removed, 2);
        assert!(keys
            .iter()
            .all(|k| store.actions().lookup(k).unwrap().is_some()));
        let report = guard
            .gc_reclaim(&GcPolicy::default(), false, Some(15 * 1024))
            .unwrap();
        assert_eq!(report.actions_removed, 2, "{report:?}");
        assert!(report.total_bytes_freed() >= 15 * 1024);
        assert!(store.actions().lookup(&keys[0]).unwrap().is_none());
        assert!(store.actions().lookup(&keys[1]).unwrap().is_none());
        assert!(store.actions().lookup(&keys[2]).unwrap().is_some());
        assert!(store.actions().lookup(&keys[3]).unwrap().is_some());
        // Zero reclaim in an automatic pass sweeps garbage, never roots.
        let auto = guard
            .gc_reclaim(&GcPolicy::default(), true, Some(0))
            .unwrap();
        assert_eq!(auto.actions_removed, 0);
    }
}
