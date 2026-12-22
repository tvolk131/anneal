//! Independent daily schedules for shared cache GC and local warm tree expiry,
//! plus opt-in relief when the filesystem holding the store runs low.
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::gc::{dir_size, scan_warm_dirs, WarmScan};
use crate::{GcPolicy, GcReport, Store};

pub(crate) const DAY: Duration = Duration::from_secs(86_400);
const GIB: u64 = 1 << 30;

/// Minimum spacing between automatic pressure passes for one cache or
/// worktree. Pressure that persists after a pass cannot be fixed by deleting
/// more of the same eligible data, so retrying on every build only adds scans.
pub const PRESSURE_COOLDOWN: Duration = Duration::from_secs(3600);
/// Automatic relief never removes warm trees used within this window.
pub const PRESSURE_WARM_GRACE: Duration = DAY;
/// Below this free space Anneal prints a one-line advisory when no floor is
/// configured. Matches the `disk_critical` resource hint. Nothing is deleted.
pub const ADVISORY_FREE_BYTES: u64 = 2 * GIB;
/// Largest accepted floor. A floor above half the filesystem would turn
/// "keep some headroom" into "delete the whole cache" on a busy disk.
pub const MAX_FLOOR_PERCENT: u8 = 50;

/// All limits are opt-in. `max_bytes` applies only to shared cache data.
/// Warm trees can be removed only by setting an explicit local age limit,
/// except saved selected Cargo test checkpoints which also honor
/// `test_max_bytes`, and stale warm trees under `min_free` pressure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenancePolicy {
    pub max_bytes: Option<u64>,
    pub max_age: Option<Duration>,
    pub warm_max_age: Option<Duration>,
    pub test_max_bytes: Option<u64>,
    /// Free-space floor. Below it, an hourly-rate-limited pass reclaims
    /// space until free space reaches the floor plus headroom.
    pub min_free: Option<FreeSpaceFloor>,
}

/// Free space to keep on the filesystem holding the store or worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeSpaceFloor {
    Bytes(u64),
    /// Percent of the filesystem's size, 1 to [`MAX_FLOOR_PERCENT`].
    Percent(u8),
}

impl FreeSpaceFloor {
    /// Reject floors that are zero or larger than half of `total`.
    pub fn resolve(self, total: u64) -> io::Result<u64> {
        let bytes = match self {
            FreeSpaceFloor::Bytes(bytes) => bytes,
            FreeSpaceFloor::Percent(pct) if (1..=MAX_FLOOR_PERCENT).contains(&pct) => {
                (u128::from(total) * u128::from(pct) / 100) as u64
            }
            FreeSpaceFloor::Percent(_) => 0,
        };
        if bytes == 0 || bytes > total / 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "free-space floor must be positive and at most {MAX_FLOOR_PERCENT}% of the filesystem ({total} bytes)"
                ),
            ));
        }
        Ok(bytes)
    }
}

/// Stop relieving at the floor plus 10% (at most 2 GiB), so the next build
/// does not land just under the floor and trigger another pass.
pub fn pressure_target(floor: u64) -> u64 {
    floor.saturating_add((floor / 10).min(2 * GIB))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskSpace {
    /// Bytes available to unprivileged writers.
    pub available: u64,
    pub total: u64,
}

/// Measures the filesystem. Tests substitute a simulated disk.
pub trait DiskProbe {
    fn space(&self, path: &Path) -> io::Result<DiskSpace>;
    /// Bytes that deleting this tree would return to the filesystem: blocks
    /// shared with clones or other hard links are excluded. `None` when the
    /// filesystem cannot say, in which case logical sizes are used.
    fn private_bytes(&self, _path: &Path) -> Option<u64> {
        None
    }
    /// Whether freeing space under `a` also frees space under `b`.
    fn same_filesystem(&self, a: &Path, b: &Path) -> io::Result<bool> {
        Ok(fs::metadata(a)?.dev() == fs::metadata(b)?.dev())
    }
}

/// `statvfs` without clone accounting. The CLI adds APFS clone accounting.
pub struct HostDisk;

impl DiskProbe for HostDisk {
    fn space(&self, path: &Path) -> io::Result<DiskSpace> {
        statvfs(path)
    }
}

pub fn statvfs(path: &Path) -> io::Result<DiskSpace> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: valid NUL-terminated path and a writable statvfs buffer.
    if unsafe { libc::statvfs(c.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs returned 0 and initialized the buffer.
    let s = unsafe { stats.assume_init() };
    let block = u128::from(s.f_frsize);
    let clamp = |blocks: u128| (blocks * block).min(u128::from(u64::MAX)) as u64;
    Ok(DiskSpace {
        available: clamp(u128::from(s.f_bavail)),
        total: clamp(u128::from(s.f_blocks)),
    })
}

/// What a pressure pass did with one warm tree it considered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmDecision {
    pub key: String,
    pub age_secs: Option<u64>,
    pub evict: bool,
    /// `stale`, `recent`, `unknown-age`, `clone-shared` or `relieved`.
    pub reason: &'static str,
    /// Logical bytes of the tree and commit record, when measured.
    pub logical_bytes: Option<u64>,
    /// Bytes deleting it would return, when the filesystem can tell.
    pub physical_bytes: Option<u64>,
}

/// Bytes a tier freed (or would free in a dry run) and how that was known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TierOutcome {
    pub ran: bool,
    pub items: u64,
    /// Logical bytes removed.
    pub logical_bytes: u64,
    /// Measured change in free space (real passes), or the physical
    /// estimate (dry runs, when known).
    pub freed_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PressureReport {
    pub dry_run: bool,
    pub automatic: bool,
    pub floor_bytes: u64,
    pub target_bytes: u64,
    pub same_filesystem: bool,
    pub store: DiskSpace,
    pub local: DiskSpace,
    /// Bytes needed to bring each filesystem back to the target.
    pub store_deficit: u64,
    pub local_deficit: u64,
    pub garbage: TierOutcome,
    pub warm: TierOutcome,
    pub cache: TierOutcome,
    pub decisions: Vec<WarmDecision>,
    /// Free space after a real pass.
    pub store_after: Option<u64>,
    pub local_after: Option<u64>,
    /// Real pass: measured. Dry run: estimated from the plan.
    pub relieved: bool,
    pub gc: GcReport,
}

impl PressureReport {
    pub fn under_pressure(&self) -> bool {
        self.store_deficit > 0 || self.local_deficit > 0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceOutcome {
    pub gc: GcReport,
    pub pressure: Option<PressureReport>,
}

pub struct PressureOptions {
    pub floor: FreeSpaceFloor,
    pub dry_run: bool,
    /// Automatic passes keep entries and warm trees younger than a day.
    /// Manual passes, like manual GC, only exclude running builds via locks.
    pub automatic: bool,
    /// Allow the garbage and shared cache tiers.
    pub shared: bool,
    /// Allow this worktree's warm tier.
    pub local: bool,
}

impl Store {
    /// Try a maintenance pass before acquiring the normal build guard.
    /// Returns None if disabled, recently attempted, or busy. Never waits on
    /// another build. An admitted pass runs synchronously under exclusive GC locks.
    pub fn try_maintain(&self, policy: &MaintenancePolicy) -> io::Result<Option<GcReport>> {
        Ok(self.try_maintain_with(policy, &HostDisk)?.map(|o| o.gc))
    }

    /// [`Store::try_maintain`] with an explicit disk probe.
    pub fn try_maintain_with(
        &self,
        policy: &MaintenancePolicy,
        probe: &dyn DiskProbe,
    ) -> io::Result<Option<MaintenanceOutcome>> {
        let cache = policy.max_bytes.is_some() || policy.max_age.is_some();
        let warm = policy.warm_max_age.is_some() || policy.test_max_bytes.is_some();
        if !cache && !warm && policy.min_free.is_none() {
            return Ok(None);
        }
        if policy.max_bytes == Some(0)
            || policy.test_max_bytes == Some(0)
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
        // Shared tiers and this worktree's warm tier are rate-limited
        // separately, like the daily schedules.
        let shared_stamp = self.store_root().join(".last-pressure-gc");
        let local_stamp = self.local_root().join(".last-pressure-warm-gc");
        // Probing is two statvfs calls. A failed probe deletes nothing.
        let pressured = match policy.min_free {
            Some(floor) => self.pressured(floor, probe)?,
            None => false,
        };
        let soon = |path: &Path| -> io::Result<bool> {
            Ok(pressured && due_after(path, PRESSURE_COOLDOWN)?)
        };
        if !(cache && due(&cache_stamp)?
            || warm && due(&warm_stamp)?
            || soon(&shared_stamp)?
            || soon(&local_stamp)?)
        {
            return Ok(None);
        }
        let Some(guard) = self.try_lock_exclusive_store()? else {
            return Ok(None);
        };
        // Recheck under both locks. Stamp attempts before scanning so a slow
        // or failing pass cannot trigger a retry storm from other worktrees.
        let cache = cache && due(&cache_stamp)?;
        let warm = warm && due(&warm_stamp)?;
        let shared_relief = soon(&shared_stamp)?;
        let local_relief = soon(&local_stamp)?;
        if !cache && !warm && !shared_relief && !local_relief {
            return Ok(None);
        }
        for (due, path) in [
            (warm, &warm_stamp),
            (cache, &cache_stamp),
            (shared_relief, &shared_stamp),
            (local_relief, &local_stamp),
        ] {
            if due {
                stamp(path)?;
            }
        }
        let limits = GcPolicy {
            max_age: if cache { policy.max_age } else { None },
            max_bytes: if cache { policy.max_bytes } else { None },
            warm_max_age: if warm { policy.warm_max_age } else { None },
            ..GcPolicy::default()
        };
        let mut report = if cache || limits.warm_max_age.is_some() {
            guard.gc_inner(&limits, true)?
        } else {
            GcReport::default()
        };
        if let Some(budget) = policy.test_max_bytes.filter(|_| warm) {
            guard.trim_test_checkpoints(budget, &mut report)?;
        }
        let mut outcome = MaintenanceOutcome {
            gc: report,
            pressure: None,
        };
        if let Some(floor) = policy.min_free.filter(|_| shared_relief || local_relief) {
            // The scheduled pass may already have freed enough; the relief
            // pass re-measures before choosing anything.
            let relief = guard.relieve_pressure(
                &PressureOptions {
                    floor,
                    dry_run: false,
                    automatic: true,
                    shared: shared_relief,
                    local: local_relief,
                },
                probe,
            )?;
            outcome.gc = outcome.gc.merged(&relief.gc);
            outcome.pressure = Some(relief);
        }
        Ok(Some(outcome))
    }

    fn pressured(&self, floor: FreeSpaceFloor, probe: &dyn DiskProbe) -> io::Result<bool> {
        for root in [self.store_root(), self.local_root()] {
            let space = probe.space(root)?;
            if space.available < floor.resolve(space.total)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Read-only check for the advisory printed when no floor is configured.
pub fn low_space_advisory(space: DiskSpace) -> bool {
    space.available < ADVISORY_FREE_BYTES && space.available < space.total / 20
}

impl crate::WorkspaceGuard {
    /// Reclaim space in tiers until each pressured filesystem reaches
    /// [`pressure_target`], re-measuring free space after every real tier:
    ///
    /// 1. Unreferenced blobs and abandoned staging files. Loses nothing.
    /// 2. This worktree's warm trees, least recently committed first, when
    ///    deleting them returns real blocks. A tree mostly made of clones of
    ///    CAS blobs frees little and is kept, since losing it costs a full
    ///    rebuild in this checkout without relieving the disk.
    /// 3. Shared cache roots, least recently used first. This affects every
    ///    checkout using the store, so it comes last.
    ///
    /// Requires the exclusive store lock. A dry run deletes and stamps nothing.
    pub fn relieve_pressure(
        &self,
        opts: &PressureOptions,
        probe: &dyn DiskProbe,
    ) -> io::Result<PressureReport> {
        if !self.exclusive_store {
            return Err(io::Error::other(
                "pressure relief requires Store::lock_exclusive_store()",
            ));
        }
        let store = self.store();
        let (store_root, local_root) = (store.store_root(), store.local_root());
        let same_filesystem = probe.same_filesystem(store_root, local_root)?;
        let store_space = probe.space(store_root)?;
        let local_space = probe.space(local_root)?;
        let store_floor = opts.floor.resolve(store_space.total)?;
        let local_floor = opts.floor.resolve(local_space.total)?;
        let deficit = |space: DiskSpace, floor: u64| {
            if space.available < floor {
                pressure_target(floor) - space.available
            } else {
                0
            }
        };
        let mut report = PressureReport {
            dry_run: opts.dry_run,
            automatic: opts.automatic,
            floor_bytes: store_floor,
            target_bytes: pressure_target(store_floor),
            same_filesystem,
            store: store_space,
            local: local_space,
            store_deficit: deficit(store_space, store_floor),
            local_deficit: deficit(local_space, local_floor),
            gc: GcReport {
                dry_run: opts.dry_run,
                ..GcReport::default()
            },
            ..PressureReport::default()
        };
        if same_filesystem {
            let d = report.store_deficit.max(report.local_deficit);
            report.store_deficit = d;
            report.local_deficit = d;
        }
        if !report.under_pressure() {
            report.relieved = true;
            return Ok(report);
        }
        // Remaining need on (store, local). Real passes re-measure; dry runs
        // subtract estimates. On one filesystem both shrink together. Space
        // consumed by concurrent builds never raises the need mid-pass, so
        // one pass evicts at most the deficit measured at its start.
        let mut need = (report.store_deficit, report.local_deficit);
        let free = || -> io::Result<(u64, u64)> {
            Ok((
                probe.space(store_root)?.available,
                probe.space(local_root)?.available,
            ))
        };
        let remeasure = |need: &mut (u64, u64), now: (u64, u64)| {
            need.0 = pressure_target(store_floor)
                .saturating_sub(now.0)
                .min(need.0);
            need.1 = pressure_target(local_floor)
                .saturating_sub(now.1)
                .min(need.1);
        };
        let credit = |need: &mut (u64, u64), store_side: bool, bytes: u64| {
            if same_filesystem || store_side {
                need.0 = need.0.saturating_sub(bytes);
            }
            if same_filesystem || !store_side {
                need.1 = need.1.saturating_sub(bytes);
            }
        };
        let gc = GcPolicy {
            dry_run: opts.dry_run,
            ..GcPolicy::default()
        };

        // Tier 1: garbage on the store filesystem.
        let mut garbage = GcReport::default();
        if need.0 > 0 && opts.shared {
            let before = free()?;
            garbage = self.gc_reclaim(&gc, opts.automatic, Some(0))?;
            report.garbage = TierOutcome {
                ran: true,
                items: garbage.blobs_removed
                    + garbage.staging_files_removed
                    + garbage.actions_removed,
                logical_bytes: garbage.total_bytes_freed(),
                freed_bytes: None,
            };
            if opts.dry_run {
                credit(&mut need, true, garbage.total_bytes_freed());
            } else {
                let after = free()?;
                report.garbage.freed_bytes = Some(after.0.saturating_sub(before.0));
                remeasure(&mut need, after);
            }
        }

        // Tier 2: stale warm trees in this worktree.
        if need.1 > 0 && opts.local {
            report.warm.ran = true;
            let before = free()?;
            let need_before = need;
            let mut estimate = Some(0u64);
            let now = SystemTime::now();
            let grace = if opts.automatic {
                PRESSURE_WARM_GRACE
            } else {
                Duration::ZERO
            };
            let mut dirs = scan_warm_dirs(store, WarmScan::Expire)?;
            dirs.sort_by_key(|w| w.modified.unwrap_or(SystemTime::UNIX_EPOCH));
            for w in &dirs {
                let age = w.modified.and_then(|m| now.duration_since(m).ok());
                let mut decision = WarmDecision {
                    key: w.name.clone(),
                    age_secs: age.map(|a| a.as_secs()),
                    evict: false,
                    reason: "stale",
                    logical_bytes: None,
                    physical_bytes: None,
                };
                match age {
                    None if opts.automatic => decision.reason = "unknown-age",
                    Some(a) if a < grace => decision.reason = "recent",
                    _ if need.1 == 0 => decision.reason = "relieved",
                    _ => {
                        let meta = dir_size(&w.meta_dir);
                        let logical = dir_size(&w.warm_path).saturating_add(meta);
                        let physical = probe
                            .private_bytes(&w.warm_path)
                            .map(|p| p.saturating_add(meta));
                        decision.logical_bytes = Some(logical);
                        decision.physical_bytes = physical;
                        // Keep trees that would return under 1/8 of their size.
                        if physical.is_some_and(|p| p < logical / 8) {
                            decision.reason = "clone-shared";
                        } else {
                            decision.evict = true;
                            if !opts.dry_run {
                                w.remove()?;
                            }
                            let gain = physical.unwrap_or(logical);
                            estimate = estimate.zip(physical).map(|(e, p)| e + p);
                            report.warm.items += 1;
                            report.warm.logical_bytes =
                                report.warm.logical_bytes.saturating_add(logical);
                            credit(&mut need, false, gain);
                        }
                    }
                }
                report.decisions.push(decision);
            }
            report.gc.warm_dirs_removed = report.warm.items;
            report.gc.warm_bytes_freed = report.warm.logical_bytes;
            if opts.dry_run {
                report.warm.freed_bytes = estimate;
            } else {
                let after = free()?;
                report.warm.freed_bytes = Some(after.1.saturating_sub(before.1));
                // Replace the running estimates with the measurement.
                need = need_before;
                remeasure(&mut need, after);
            }
        }

        // Tier 3: shared cache LRU, last because other checkouts lose hits.
        if need.0 > 0 && opts.shared {
            let before = free()?;
            let mut cache = self.gc_reclaim(&gc, opts.automatic, Some(need.0))?;
            if opts.dry_run {
                // The dry garbage tier did not delete anything, so this
                // report repeats it. Count only the additional roots.
                cache = cache.without(&garbage);
                credit(&mut need, true, cache.total_bytes_freed());
            }
            report.cache = TierOutcome {
                ran: true,
                items: cache.actions_removed + cache.snapshots_removed + cache.blobs_removed,
                logical_bytes: cache.total_bytes_freed(),
                freed_bytes: None,
            };
            if !opts.dry_run {
                let after = free()?;
                report.cache.freed_bytes = Some(after.0.saturating_sub(before.0));
                remeasure(&mut need, after);
            }
            report.gc = report.gc.merged(&cache);
        }
        report.gc = report.gc.merged(&garbage);
        report.gc.dry_run = opts.dry_run;
        if !opts.dry_run {
            let after = free()?;
            report.store_after = Some(after.0);
            report.local_after = Some(after.1);
        }
        report.relieved = need == (0, 0);
        Ok(report)
    }
}

impl crate::WorkspaceGuard {
    // This budget is independent of shared CAS accounting and never visits
    // other checkouts. The guard holds exclusive store and worktree locks.
    fn trim_test_checkpoints(&self, budget: u64, report: &mut GcReport) -> io::Result<()> {
        let root = self.store().local_root();
        let warm = root.join("warm");
        let metadata = root.join("warm-meta");
        for dir in [&warm, &metadata] {
            if !fs::symlink_metadata(dir)?.is_dir() {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        let mut candidates = Vec::new();
        let mut size = 0u64;
        for entry in fs::read_dir(metadata)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.len() != 16
                || !name.bytes().all(|b| b.is_ascii_hexdigit())
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            let meta = entry.path();
            let inputs = meta.join("inputs");
            let Ok(file) = fs::symlink_metadata(&inputs) else {
                continue;
            };
            if !file.is_file() || fs::read_dir(&meta)?.count() != 1 {
                continue;
            }
            let Ok(modified) = file.modified() else {
                continue;
            };
            let crate::Recovered::Clean(record) = crate::warm::load_warm_manifest(&inputs)? else {
                continue;
            };
            let tree = warm.join(&name);
            if !record.owner().starts_with("cargo_workspace test ")
                || name != crate::WarmManifest::test_checkpoint_key(record.owner()).to_hex()[..16]
                || record.entry(Path::new("target")).is_none()
                || record
                    .entry(Path::new("target/debug/incremental"))
                    .is_none()
            {
                continue;
            }
            // A clean manifest alone cannot rule out foreign files added
            // later. Require the original inventory, including file identities.
            let Some(expected) = record.entry(Path::new("target/debug")) else {
                continue;
            };
            let Ok((actual, bytes)) = crate::WarmManifest::private_inventory(&tree) else {
                continue;
            };
            if actual != expected.digest {
                continue;
            }
            let bytes = bytes.saturating_add(file.len());
            size = size.saturating_add(bytes);
            candidates.push((modified, tree, inputs, bytes));
        }
        candidates.sort_unstable();
        for (_, tree, inputs, bytes) in candidates {
            if size <= budget {
                break;
            }
            // Invalidate before deleting contents. Never recursively remove
            // the metadata directory, which only needs its one commit file.
            fs::remove_file(&inputs)?;
            fs::remove_dir(inputs.parent().unwrap())?;
            fs::remove_dir_all(tree)?;
            report.warm_dirs_removed += 1;
            report.warm_bytes_freed = report.warm_bytes_freed.saturating_add(bytes);
            size = size.saturating_sub(bytes);
        }
        Ok(())
    }
}

fn due(path: &Path) -> io::Result<bool> {
    due_after(path, DAY)
}

fn due_after(path: &Path, interval: Duration) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => {
            Ok(meta.modified()?.elapsed().unwrap_or_default() >= interval)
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
    use std::path::PathBuf;
    use std::time::SystemTime;

    use super::*;
    use crate::{Digest, StoredResult, WarmEntry, WarmManifest};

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
            if name == "objects" {
                // Metadata probes refuse to follow a substituted CAS root.
                // Check the original file directly to prove GC preserved it.
                assert!(!store.cas().has(&blob));
                let hex = blob.to_hex();
                assert_eq!(
                    fs::read(outside.join(&hex[..2]).join(&hex[2..])).unwrap(),
                    b"keep"
                );
            } else {
                assert!(store.cas().has(&blob));
            }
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
            ctime_nanos: 0,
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

    fn test_checkpoint_key(owner: &str) -> Digest {
        Digest::of(format!("anneal-test-compile-v1\0{owner}").as_bytes())
    }

    fn checkpoint_entries(paths: &[&str]) -> BTreeMap<PathBuf, WarmEntry> {
        paths
            .iter()
            .map(|path| {
                (
                    PathBuf::from(path),
                    WarmEntry {
                        digest: Digest::of(path.as_bytes()),
                        mtime_nanos: 0,
                        ctime_nanos: 0,
                        size: 0,
                    },
                )
            })
            .collect()
    }

    fn save_test_checkpoint(
        store: &Store,
        owner: &str,
        payload_len: usize,
        age_offset: Duration,
    ) -> Digest {
        let key = test_checkpoint_key(owner);
        let guard = store.lock().unwrap();
        let handle = guard.warm(&key);
        let txn = handle.lock();
        let inc = txn.warm_dir().join("incremental");
        fs::create_dir_all(&inc).unwrap();
        fs::write(inc.join("query"), vec![b'x'; payload_len]).unwrap();
        let mut entries =
            checkpoint_entries(&["target", "target/debug", "target/debug/incremental"]);
        entries.get_mut(Path::new("target/debug")).unwrap().digest =
            WarmManifest::private_inventory(&txn.warm_dir()).unwrap().0;
        txn.commit(&WarmManifest::new(owner, entries)).unwrap();
        fs::File::open(store.warm_manifest_path(&key))
            .unwrap()
            .set_modified(SystemTime::now() - age_offset)
            .unwrap();
        key
    }

    #[test]
    fn test_checkpoint_budget_evicts_oldest_first_on_local_warm_schedule() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let orphan = store.cas().put(b"shared-orphan").unwrap();
        age_entry(&store, "objects", orphan);

        // Zero budget is rejected before locking, stamping, or deleting.
        assert!(store
            .try_maintain(&MaintenancePolicy {
                test_max_bytes: Some(0),
                ..Default::default()
            })
            .is_err());
        assert!(!store.local_root().join(".last-auto-warm-gc").exists());
        assert!(!store.store_root().join(".last-auto-gc").exists());

        let oldest = save_test_checkpoint(
            &store,
            "cargo_workspace test //pkg:a[test:unit:a]",
            2000,
            Duration::from_secs(300),
        );
        let middle = save_test_checkpoint(
            &store,
            "cargo_workspace test //pkg:b[test:unit:b]",
            2000,
            Duration::from_secs(200),
        );
        let newest = save_test_checkpoint(
            &store,
            "cargo_workspace test //pkg:c[test:unit:c]",
            2000,
            Duration::from_secs(100),
        );
        let size =
            |key: &Digest| 2000u64 + fs::metadata(store.warm_manifest_path(key)).unwrap().len();
        let oldest_size = size(&oldest);
        let budget = size(&middle) + size(&newest);
        let policy = MaintenancePolicy {
            test_max_bytes: Some(budget),
            ..Default::default()
        };

        // Busy workspace skips without stamping or evicting.
        let guard = store.lock().unwrap();
        assert!(store.try_maintain(&policy).unwrap().is_none());
        assert!(!store.local_root().join(".last-auto-warm-gc").exists());
        assert!(store.warm_dir(&oldest).exists());
        drop(guard);

        let report = store.try_maintain(&policy).unwrap().unwrap();
        assert_eq!(report.warm_dirs_removed, 1);
        assert_eq!(report.warm_bytes_freed, oldest_size);
        assert!(!store.warm_dir(&oldest).exists());
        assert!(!store.warm_manifest_path(&oldest).exists());
        assert!(store.warm_dir(&middle).exists());
        assert!(store.warm_dir(&newest).exists());

        // Shared store is untouched and only the local warm stamp is updated.
        assert!(store.cas().has(&orphan));
        assert!(!store.store_root().join(".last-auto-gc").exists());
        assert!(store.local_root().join(".last-auto-warm-gc").is_file());
        assert!(store.try_maintain(&policy).unwrap().is_none());

        // Next local schedule evicts down to one checkpoint.
        age(&store.local_root().join(".last-auto-warm-gc"));
        let report = store
            .try_maintain(&MaintenancePolicy {
                test_max_bytes: Some(size(&newest)),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(report.warm_dirs_removed, 1);
        assert!(!store.warm_dir(&middle).exists());
        assert!(store.warm_dir(&newest).exists());
    }

    #[test]
    fn test_checkpoint_budget_preserves_unrecognized_or_modified_slots() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let warm = store.local_root().join("warm");
        let meta = store.local_root().join("warm-meta");
        let save = |name: &str| {
            let owner = format!("cargo_workspace test //pkg:{name}[test:unit:x]");
            let key = save_test_checkpoint(&store, &owner, 4000, 3 * DAY);
            (store.warm_dir(&key), store.warm_manifest_path(&key))
        };
        let (valid, _) = save("valid");
        let other = save_test_checkpoint(&store, "cargo_workspace build //pkg:app", 4000, 3 * DAY);
        let mut keep = vec![store.warm_dir(&other)];
        for name in [
            "wrong-owner",
            "missing-target",
            "missing-inc",
            "legacy",
            "torn",
            "uncommitted",
            "orphan",
        ] {
            let (tree, inputs) = save(name);
            let text = fs::read_to_string(&inputs).unwrap();
            match name {
                "wrong-owner" => fs::write(&inputs, text.replace(name, "other")).unwrap(),
                "torn" => fs::write(&inputs, format!("{text}torn line\n")).unwrap(),
                "uncommitted" => fs::remove_file(inputs).unwrap(),
                "orphan" => {
                    fs::remove_dir_all(tree).unwrap();
                    keep.push(inputs);
                    continue;
                }
                _ => {
                    let path = match name {
                        "missing-target" => "target",
                        "missing-inc" => "target/debug/incremental",
                        _ => "target/debug",
                    };
                    let lines: Vec<_> = text
                        .lines()
                        .filter(|l| l.rsplit('\t').next() != Some(path))
                        .collect();
                    fs::write(inputs, lines.join("\n")).unwrap();
                }
            }
            keep.push(tree);
        }

        let foreign = [
            warm.join("keep.txt"),
            meta.join("keep.txt"),
            warm.join("0000000000000000"),
            save("extra-meta").1.with_file_name("extra"),
            save("drift").0.join("incremental/keep"),
        ];
        for file in &foreign {
            fs::write(file, b"keep").unwrap();
        }
        let links = [
            warm.join("link"),
            save("linked").0,
            save("record").1,
            save("inner").0.join("link"),
        ];
        fs::remove_dir_all(&links[1]).unwrap();
        fs::remove_file(&links[2]).unwrap();
        for link in &links {
            symlink(&foreign[0], link).unwrap();
        }

        let report = store
            .try_maintain(&MaintenancePolicy {
                test_max_bytes: Some(1),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(report.warm_dirs_removed, 1);
        assert!(!valid.exists());
        for path in keep {
            assert!(path.exists(), "{}", path.display());
        }
        for file in foreign {
            assert_eq!(fs::read(file).unwrap(), b"keep");
        }
        for link in links {
            assert!(link.is_symlink());
        }
    }

    #[test]
    fn test_checkpoint_budget_is_independent_of_shared_max_bytes_and_warm_max_age() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let a = Store::open_split(&shared, tmp.path().join("a")).unwrap();
        let b = Store::open_split(&shared, tmp.path().join("b")).unwrap();

        let cp_a_old =
            save_test_checkpoint(&a, "cargo_workspace test //pkg:a-old[unit]", 3000, 3 * DAY);
        let cp_a_new = save_test_checkpoint(
            &a,
            "cargo_workspace test //pkg:a-new[unit]",
            3000,
            Duration::from_secs(60),
        );
        let cp_b = save_test_checkpoint(&b, "cargo_workspace test //pkg:b[unit]", 3000, 3 * DAY);
        let other_warm = Digest::of(b"regular-warm");
        old_warm_tree(&a, other_warm);

        // Shared max_bytes alone never evicts test checkpoints (even aged ones).
        let shared_only = a
            .try_maintain(&MaintenancePolicy {
                max_bytes: Some(1),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(shared_only.warm_dirs_removed, 0);
        assert!(a.warm_dir(&cp_a_old).exists());
        assert!(!a.local_root().join(".last-auto-warm-gc").exists());

        // Add an aged shared action whose bytes fit inside shared max_bytes,
        // even though surviving local test checkpoint bytes exceed shared max_bytes.
        let blob = a.cas().put(&[b's'; 100]).unwrap();
        age_entry(&a, "objects", blob);
        let action_key = Digest::of(b"shared-action");
        {
            let guard = a.lock().unwrap();
            guard
                .actions()
                .insert(
                    &action_key,
                    &StoredResult {
                        exit_code: 0,
                        test_exit_code: None,
                        outputs: BTreeMap::from([("out".to_owned(), blob)]),
                        provenance: None,
                    },
                )
                .unwrap();
            age_entry(&a, "actions", action_key);
        }
        age(&shared.join(".last-auto-gc"));

        let new_size = 3000u64 + fs::metadata(a.warm_manifest_path(&cp_a_new)).unwrap().len();
        let report = a
            .try_maintain(&MaintenancePolicy {
                max_bytes: Some(1000),
                test_max_bytes: Some(new_size),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(report.warm_dirs_removed, 1);
        assert_eq!(report.actions_removed, 0);
        assert_eq!(report.blobs_removed, 0);
        assert!(!a.warm_dir(&cp_a_old).exists());
        assert!(a.warm_dir(&cp_a_new).exists());
        assert!(a.warm_dir(&other_warm).exists());
        assert!(a.actions().lookup(&action_key).unwrap().is_some());
        assert!(b.warm_dir(&cp_b).exists());

        // Substituted local warm root symlink fails safely without deleting outside state.
        let outside = tmp.path().join("outside-root");
        fs::create_dir_all(&outside).unwrap();
        let survivor = outside.join("keep");
        fs::write(&survivor, b"keep").unwrap();
        let c = Store::open(tmp.path().join("c")).unwrap();
        let warm_root = c.local_root().join("warm");
        fs::remove_dir(&warm_root).unwrap();
        symlink(&outside, &warm_root).unwrap();
        assert!(c
            .try_maintain(&MaintenancePolicy {
                test_max_bytes: Some(1),
                ..Default::default()
            })
            .is_err());
        assert!(warm_root.is_symlink());
        assert_eq!(fs::read(&survivor).unwrap(), b"keep");
    }
}
