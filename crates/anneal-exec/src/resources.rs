//! Read-only machine-wide execution observability, host pressure metrics, and
//! recovery diagnostics for shared Anneal stores.
//!
//! Inspects `<store_root>/budget/` and `<store_root>/claims/` using non-blocking
//! shared `flock` probes without creating directories or mutating store state.
//! Privacy: cross-worktree records expose only hashed workspace fingerprints,
//! PIDs, pool/slot state, configured limits, and timing — never command lines,
//! environment variables, or other worktrees' filesystem paths.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use anneal_core::Digest;
use serde_json::{json, Value};

use crate::budget::{
    configured_min_free_bytes, now_unix_ms, probe_record_file, read_dir_no_symlink,
    sweep_stale_dir, Pool, ProbeOutcome, RawRecord, RawState, BUDGET_DIR,
    CRITICAL_DISK_THROTTLE_BYTES, MIN_FREE_BYTES_ENV,
};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const LOW_DISK_WARN_BYTES: u64 = 8 * GIB;
const CRITICAL_DISK_WARN_BYTES: u64 = 2 * GIB;
/// Upper bound on raw `claims/` slot indices probed when detecting external locks.
const MAX_EXTERNAL_SLOT_PROBE: usize = 64;

/// Stable, privacy-preserving 12-hex-char fingerprint for a worktree's local root.
pub fn workspace_id(local_root: &Path) -> String {
    let canonical = fs::canonicalize(local_root).unwrap_or_else(|_| local_root.to_path_buf());
    let mut input = Vec::with_capacity(32 + canonical.as_os_str().len());
    input.extend_from_slice(b"anneal-workspace-id-v1:");
    input.extend_from_slice(canonical.as_os_str().as_encoded_bytes());
    Digest::of(&input).to_hex()[..12].to_owned()
}

/// Coarse host memory-pressure grade derived from OS telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryPressure {
    Normal,
    Warn,
    Critical,
    Unknown,
}

impl MemoryPressure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Critical => "critical",
            Self::Unknown => "unknown",
        }
    }
}

/// Host capacity and live headroom snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSnapshot {
    pub cpus: usize,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
    pub memory_pressure: MemoryPressure,
    pub store_disk_available_bytes: Option<u64>,
    pub local_disk_available_bytes: Option<u64>,
    pub recommended_machine_jobs: usize,
    pub rustc_wrapper_available: bool,
    pub min_free_bytes_safeguard: Option<u64>,
}

/// Lifecycle state of a live machine-wide budgeted job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Active,
    Waiting,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Waiting => "waiting",
        }
    }
}

/// One live budgeted job or waiter sharing the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobRecord {
    pub pool: Pool,
    pub state: JobState,
    pub slot: Option<usize>,
    pub limit: usize,
    pub pid: u32,
    pub workspace_id: String,
    pub this_workspace: bool,
    pub queued_at_ms: u64,
    pub acquired_at_ms: Option<u64>,
    pub wait_ms: u64,
    pub active_ms: Option<u64>,
    pub queue_position: Option<usize>,
    pub throttle: Option<String>,
}

/// Per-pool (`action` or `rustc`) utilization and queue summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolSummary {
    pub pool: Pool,
    pub configured_limit: Option<usize>,
    pub observed_limits: Vec<usize>,
    pub active: usize,
    pub waiting: usize,
    pub active_slots: Vec<usize>,
    pub external_slots_held: Vec<usize>,
    pub max_wait_ms: u64,
}

/// Lock and crash-recovery health for the inspected store and worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoverySummary {
    pub stale_records: usize,
    pub stale_tmp_files: usize,
    pub workspace_lock_held: bool,
    pub store_gc_lock_held: bool,
}

/// Actionable disk, memory, budget, or recovery hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hint {
    pub code: &'static str,
    pub severity: &'static str,
    pub message: String,
}

/// Complete read-only snapshot of machine-wide Anneal execution resources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceSnapshot {
    pub store_root: PathBuf,
    pub store_exists: bool,
    pub local_root: PathBuf,
    pub shared_store: bool,
    pub this_workspace_id: String,
    pub configured_machine_jobs: Option<usize>,
    pub host: HostSnapshot,
    pub pools: [PoolSummary; 2],
    pub active_jobs: Vec<JobRecord>,
    pub waiters: Vec<JobRecord>,
    pub distinct_workspaces: usize,
    pub recovery: RecoverySummary,
    pub hints: Vec<Hint>,
}

/// Sweep unlocked dead-process records from `<store_root>/budget/`.
pub fn sweep_stale(store_root: &Path) -> io::Result<usize> {
    sweep_stale_dir(store_root)
}

/// Collect a read-only machine-wide resource snapshot for `store_root` and `local_root`.
///
/// Never creates directories or files and never mutates lock state.
pub fn inspect(
    store_root: &Path,
    local_root: &Path,
    shared_store: bool,
    configured_machine_jobs: Option<usize>,
) -> ResourceSnapshot {
    let now_ms = now_unix_ms();
    let this_workspace_id = workspace_id(local_root);
    let store_exists = store_root.is_dir();

    let host = detect_host(store_root, local_root);

    let mut raw_live: Vec<RawRecord> = Vec::new();
    let mut stale_records = 0usize;
    let mut stale_tmp_files = 0usize;

    let budget_dir = store_root.join(BUDGET_DIR);
    if let Ok(entries) = read_dir_no_symlink(&budget_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            if name_str.starts_with(".tmp.") {
                if matches!(probe_record_file(&path), ProbeOutcome::Stale) {
                    stale_tmp_files += 1;
                }
                continue;
            }
            if !name_str.ends_with(".json") {
                continue;
            }
            match probe_record_file(&path) {
                ProbeOutcome::Live(Some(rec)) => raw_live.push(rec),
                ProbeOutcome::Live(None) => {}
                ProbeOutcome::Stale => stale_records += 1,
                ProbeOutcome::Gone => {}
            }
        }
    }

    let mut active_raw: Vec<RawRecord> = Vec::new();
    let mut waiting_raw: Vec<RawRecord> = Vec::new();
    for rec in raw_live {
        match rec.state {
            RawState::Active => active_raw.push(rec),
            RawState::Waiting => waiting_raw.push(rec),
        }
    }
    active_raw.sort_by_key(|r| (r.pool, r.slot.unwrap_or(usize::MAX), r.order_key()));
    waiting_raw.sort_by_key(|r| (r.pool, r.order_key()));

    let mut queue_pos_by_pool: BTreeMap<Pool, usize> = BTreeMap::new();
    let waiters: Vec<JobRecord> = waiting_raw
        .into_iter()
        .map(|r| {
            let pos = queue_pos_by_pool.entry(r.pool).or_insert(0);
            *pos += 1;
            let wait_ms = now_ms.saturating_sub(r.queued_ms);
            let this_ws = r.workspace == this_workspace_id;
            JobRecord {
                pool: r.pool,
                state: JobState::Waiting,
                slot: None,
                limit: r.limit,
                pid: r.pid,
                workspace_id: r.workspace,
                this_workspace: this_ws,
                queued_at_ms: r.queued_ms,
                acquired_at_ms: None,
                wait_ms,
                active_ms: None,
                queue_position: Some(*pos),
                throttle: r.throttle,
            }
        })
        .collect();

    let active_jobs: Vec<JobRecord> = active_raw
        .into_iter()
        .map(|r| {
            let acquired = r.acquired_ms.unwrap_or(r.queued_ms);
            let wait_ms = acquired.saturating_sub(r.queued_ms);
            let active_ms = Some(now_ms.saturating_sub(acquired));
            let this_ws = r.workspace == this_workspace_id;
            JobRecord {
                pool: r.pool,
                state: JobState::Active,
                slot: r.slot,
                limit: r.limit,
                pid: r.pid,
                workspace_id: r.workspace,
                this_workspace: this_ws,
                queued_at_ms: r.queued_ms,
                acquired_at_ms: r.acquired_ms,
                wait_ms,
                active_ms,
                queue_position: None,
                throttle: r.throttle,
            }
        })
        .collect();

    let mut workspaces: BTreeSet<&str> = BTreeSet::new();
    for job in active_jobs.iter().chain(waiters.iter()) {
        workspaces.insert(job.workspace_id.as_str());
    }
    let distinct_workspaces = workspaces.len();

    let pools = [
        summarize_pool(
            Pool::Action,
            store_root,
            configured_machine_jobs,
            &active_jobs,
            &waiters,
        ),
        summarize_pool(
            Pool::Rustc,
            store_root,
            configured_machine_jobs,
            &active_jobs,
            &waiters,
        ),
    ];

    let recovery = RecoverySummary {
        stale_records,
        stale_tmp_files,
        workspace_lock_held: is_exclusive_lock_held(&local_root.join("lock")),
        store_gc_lock_held: is_exclusive_lock_held(&store_root.join("lock")),
    };

    let hints = build_hints(&host, &pools, &recovery, configured_machine_jobs, &waiters);

    ResourceSnapshot {
        store_root: store_root.to_path_buf(),
        store_exists,
        local_root: local_root.to_path_buf(),
        shared_store,
        this_workspace_id,
        configured_machine_jobs,
        host,
        pools,
        active_jobs,
        waiters,
        distinct_workspaces,
        recovery,
        hints,
    }
}

fn summarize_pool(
    pool: Pool,
    store_root: &Path,
    configured_limit: Option<usize>,
    active_jobs: &[JobRecord],
    waiters: &[JobRecord],
) -> PoolSummary {
    let mut observed_limits: BTreeSet<usize> = BTreeSet::new();
    let mut active_slots: BTreeSet<usize> = BTreeSet::new();
    let mut active_count = 0usize;
    let mut waiting_count = 0usize;
    let mut max_wait_ms = 0u64;

    for job in active_jobs.iter().filter(|j| j.pool == pool) {
        active_count += 1;
        observed_limits.insert(job.limit);
        if let Some(slot) = job.slot {
            active_slots.insert(slot);
        }
    }
    for w in waiters.iter().filter(|j| j.pool == pool) {
        waiting_count += 1;
        observed_limits.insert(w.limit);
        max_wait_ms = max_wait_ms.max(w.wait_ms);
    }

    let max_limit = configured_limit
        .into_iter()
        .chain(observed_limits.iter().copied())
        .max()
        .unwrap_or(0)
        .clamp(4, MAX_EXTERNAL_SLOT_PROBE);

    // Probe existing slot claim files not already accounted for by a live
    // budget record so external or older-binary holders remain visible.
    let mut external_slots_held = Vec::new();
    let claims_dir = store_root.join("claims");
    if claims_dir.is_dir() {
        for slot in 0..max_limit {
            if active_slots.contains(&slot) {
                continue;
            }
            let claim_path = claims_dir.join(pool.key(slot).to_hex());
            if is_exclusive_lock_held(&claim_path) {
                external_slots_held.push(slot);
                active_slots.insert(slot);
            }
        }
    }

    PoolSummary {
        pool,
        configured_limit,
        observed_limits: observed_limits.into_iter().collect(),
        active: active_count + external_slots_held.len(),
        waiting: waiting_count,
        active_slots: active_slots.into_iter().collect(),
        external_slots_held,
        max_wait_ms,
    }
}

/// Return true iff `path` exists as a regular file and another process holds
/// an exclusive `flock` on it. Never creates or modifies files.
fn is_exclusive_lock_held(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

fn nearest_existing_dir(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| p.is_dir())
}

fn detect_host(store_root: &Path, local_root: &Path) -> HostSnapshot {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let (memory_total_bytes, memory_available_bytes, memory_pressure) = detect_memory();
    let store_disk_available_bytes =
        nearest_existing_dir(store_root).and_then(|d| cow_core::available_bytes(d).ok());
    let local_disk_available_bytes =
        nearest_existing_dir(local_root).and_then(|d| cow_core::available_bytes(d).ok());
    let recommended_machine_jobs = recommend_machine_jobs(cpus, memory_total_bytes);
    let rustc_wrapper_available = crate::rustc_cache::resolve_wrapper_binary().is_some();
    let min_free_bytes_safeguard = configured_min_free_bytes();

    HostSnapshot {
        cpus,
        memory_total_bytes,
        memory_available_bytes,
        memory_pressure,
        store_disk_available_bytes,
        local_disk_available_bytes,
        recommended_machine_jobs,
        rustc_wrapper_available,
        min_free_bytes_safeguard,
    }
}

/// Conservative machine-wide agent budget matching `anneal --performance-profile agents`.
pub(crate) fn recommend_machine_jobs(cpus: usize, memory_total_bytes: Option<u64>) -> usize {
    let memory_jobs =
        memory_total_bytes.map_or(2, |b| (b.saturating_sub(2 * GIB) / (2 * GIB)) as usize);
    let cpu_jobs = cpus.saturating_sub(1) / 2;
    cpu_jobs.min(memory_jobs).max(1)
}

#[cfg(target_os = "macos")]
pub(crate) fn host_memory_pressure() -> MemoryPressure {
    match sysctl_i32(c"kern.memorystatus_vm_pressure_level") {
        Some(1) => MemoryPressure::Normal,
        Some(2) => MemoryPressure::Warn,
        Some(n) if n >= 4 => MemoryPressure::Critical,
        _ => MemoryPressure::Unknown,
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn host_memory_pressure() -> MemoryPressure {
    detect_memory().2
}

#[cfg(target_os = "linux")]
fn detect_memory() -> (Option<u64>, Option<u64>, MemoryPressure) {
    let meminfo = fs::read_to_string("/proc/meminfo").ok();
    let parse_kb = |prefix: &str| -> Option<u64> {
        meminfo.as_deref()?.lines().find_map(|line| {
            line.strip_prefix(prefix)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
    };
    let host_total = parse_kb("MemTotal:");
    let host_avail = parse_kb("MemAvailable:");

    let cgroup_root = Path::new("/sys/fs/cgroup");
    let group = fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|s| {
            let relative = s.lines().find_map(|line| line.strip_prefix("0::/"))?;
            Path::new(relative)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                .then(|| cgroup_root.join(relative))
        })
        .unwrap_or_else(|| cgroup_root.to_owned());

    let mut cgroup_limit: Option<u64> = None;
    let mut cgroup_avail: Option<u64> = None;
    for dir in group.ancestors().take_while(|d| d.starts_with(cgroup_root)) {
        if let Some(max_bytes) = fs::read_to_string(dir.join("memory.max"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            cgroup_limit = Some(cgroup_limit.map_or(max_bytes, |prev| prev.min(max_bytes)));
            if let Some(cur) = fs::read_to_string(dir.join("memory.current"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                let headroom = max_bytes.saturating_sub(cur);
                cgroup_avail = Some(cgroup_avail.map_or(headroom, |prev| prev.min(headroom)));
            }
        }
    }

    let total = match (host_total, cgroup_limit) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let avail = match (host_avail, cgroup_avail) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let pressure = classify_linux_pressure(total, avail);
    (total, avail, pressure)
}

#[cfg(any(target_os = "linux", test))]
fn classify_linux_pressure(total: Option<u64>, avail: Option<u64>) -> MemoryPressure {
    let Some(avail) = avail else {
        return MemoryPressure::Unknown;
    };
    if avail < 512 * MIB || total.is_some_and(|t| t > 0 && avail.saturating_mul(20) < t) {
        MemoryPressure::Critical
    } else if avail < 2 * GIB || total.is_some_and(|t| t > 0 && avail.saturating_mul(100) < t * 15)
    {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

#[cfg(target_os = "macos")]
fn detect_memory() -> (Option<u64>, Option<u64>, MemoryPressure) {
    let total = sysctl_u64(c"hw.memsize");
    let pressure = match sysctl_i32(c"kern.memorystatus_vm_pressure_level") {
        Some(1) => MemoryPressure::Normal,
        Some(2) => MemoryPressure::Warn,
        Some(n) if n >= 4 => MemoryPressure::Critical,
        _ => MemoryPressure::Unknown,
    };
    // macOS keeps RAM occupied with purgeable file cache; free pages alone
    // understate usable headroom, so report kernel VM pressure instead.
    (total, None, pressure)
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
    let mut val = 0u64;
    let mut size = std::mem::size_of_val(&val);
    // SAFETY: sysctlbyname writes into `val` up to `size` bytes with no new value.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::addr_of_mut!(val).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == std::mem::size_of_val(&val)).then_some(val)
}

#[cfg(target_os = "macos")]
fn sysctl_i32(name: &std::ffi::CStr) -> Option<i32> {
    let mut val = 0i32;
    let mut size = std::mem::size_of_val(&val);
    // SAFETY: sysctlbyname writes into `val` up to `size` bytes with no new value.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::addr_of_mut!(val).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == std::mem::size_of_val(&val)).then_some(val)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn detect_memory() -> (Option<u64>, Option<u64>, MemoryPressure) {
    (None, None, MemoryPressure::Unknown)
}

fn build_hints(
    host: &HostSnapshot,
    pools: &[PoolSummary; 2],
    recovery: &RecoverySummary,
    configured_machine_jobs: Option<usize>,
    waiters: &[JobRecord],
) -> Vec<Hint> {
    let mut hints = Vec::new();

    if let Some(avail) = host.store_disk_available_bytes {
        if avail < CRITICAL_DISK_THROTTLE_BYTES {
            hints.push(Hint {
                code: "disk_critical",
                severity: "critical",
                message: format!(
                    "Store filesystem has only {} free; multi-slot pools throttle to 1 slot. Run `anneal cache gc --prune-warm` to free space.",
                    format_bytes(avail)
                ),
            });
        } else if avail < CRITICAL_DISK_WARN_BYTES {
            hints.push(Hint {
                code: "disk_critical",
                severity: "critical",
                message: format!(
                    "Store filesystem has only {} free; builds risk ENOSPC. Run `anneal cache gc --prune-warm` or set `[cache] max_size`.",
                    format_bytes(avail)
                ),
            });
        } else if avail < LOW_DISK_WARN_BYTES {
            hints.push(Hint {
                code: "disk_low",
                severity: "warn",
                message: format!(
                    "Store filesystem has {} free; consider `anneal cache gc --dry-run` or setting `[cache] max_size`.",
                    format_bytes(avail)
                ),
            });
        }
    }

    match host.memory_pressure {
        MemoryPressure::Critical => hints.push(Hint {
            code: "memory_pressure_critical",
            severity: "critical",
            message: format!(
                "Host memory pressure is critical; multi-slot pools throttle to 1 slot (recommended `--machine-jobs {}`).",
                host.recommended_machine_jobs
            ),
        }),
        MemoryPressure::Warn => hints.push(Hint {
            code: "memory_pressure_warn",
            severity: "warn",
            message: format!(
                "Host memory pressure is elevated; consider lowering `--machine-jobs` toward {}.",
                host.recommended_machine_jobs
            ),
        }),
        MemoryPressure::Normal | MemoryPressure::Unknown => {}
    }

    for pool in pools {
        let mut all_limits: BTreeSet<usize> = pool.observed_limits.iter().copied().collect();
        if let Some(cfg) = configured_machine_jobs {
            if !all_limits.is_empty() {
                all_limits.insert(cfg);
            }
        }
        if all_limits.len() > 1 {
            let listed: Vec<String> = all_limits.iter().map(ToString::to_string).collect();
            hints.push(Hint {
                code: "budget_mismatch",
                severity: "warn",
                message: format!(
                    "Pool `{}` sees differing machine_jobs limits ({}); use the same limit across all agents sharing a store.",
                    pool.pool.as_str(),
                    listed.join(", ")
                ),
            });
        }
    }

    let highest_limit = configured_machine_jobs
        .into_iter()
        .chain(pools.iter().flat_map(|p| p.observed_limits.iter().copied()))
        .max();
    if let Some(limit) = highest_limit {
        if limit
            > host
                .recommended_machine_jobs
                .saturating_mul(2)
                .max(host.cpus)
        {
            hints.push(Hint {
                code: "budget_oversubscribed",
                severity: "warn",
                message: format!(
                    "Configured/observed machine_jobs ({limit}) exceeds host capacity ({} CPUs, recommended `{}` for concurrent agents).",
                    host.cpus, host.recommended_machine_jobs
                ),
            });
        }
    }

    if waiters.iter().any(|w| w.throttle.is_some()) {
        hints.push(Hint {
            code: "pressure_throttled",
            severity: "warn",
            message: "One or more queued waiters are throttled to 1 slot due to host memory or disk pressure.".to_owned(),
        });
    }

    if recovery.stale_records > 0 || recovery.stale_tmp_files > 0 {
        hints.push(Hint {
            code: "stale_records",
            severity: "info",
            message: format!(
                "Detected {} stale record(s) and {} stale temp file(s) from exited/crashed processes. Kernel locks are already released; dead records are swept automatically on the next budgeted admission.",
                recovery.stale_records, recovery.stale_tmp_files
            ),
        });
    }

    if configured_machine_jobs.is_some() && !host.rustc_wrapper_available {
        hints.push(Hint {
            code: "missing_rustc_wrapper",
            severity: "warn",
            message: "anneal-rustc-wrapper is not installed beside anneal; budgeted Cargo actions require it to enforce rustc slots.".to_owned(),
        });
    }

    if configured_machine_jobs.is_none() && pools.iter().all(|p| p.observed_limits.is_empty()) {
        hints.push(Hint {
            code: "unbudgeted",
            severity: "info",
            message: format!(
                "No machine_jobs budget is configured for this shell. For concurrent agents, try `ANNEAL_MACHINE_JOBS={}` or `ANNEAL_PERFORMANCE_PROFILE=agents`.",
                host.recommended_machine_jobs
            ),
        });
    }

    hints
}

impl ResourceSnapshot {
    /// Serialize to version 1 machine-readable JSON.
    pub fn to_json(&self) -> Value {
        let pool_json = |p: &PoolSummary| {
            json!({
                "pool": p.pool.as_str(),
                "configured_limit": p.configured_limit,
                "observed_limits": p.observed_limits,
                "active": p.active,
                "waiting": p.waiting,
                "active_slots": p.active_slots,
                "external_slots_held": p.external_slots_held,
                "max_wait_ms": p.max_wait_ms,
            })
        };
        let job_json = |j: &JobRecord| {
            json!({
                "pool": j.pool.as_str(),
                "state": j.state.as_str(),
                "slot": j.slot,
                "limit": j.limit,
                "pid": j.pid,
                "workspace_id": j.workspace_id,
                "this_workspace": j.this_workspace,
                "queued_at_ms": j.queued_at_ms,
                "acquired_at_ms": j.acquired_at_ms,
                "wait_ms": j.wait_ms,
                "active_ms": j.active_ms,
                "queue_position": j.queue_position,
                "throttle": j.throttle,
            })
        };
        let hints_json: Vec<Value> = self
            .hints
            .iter()
            .map(|h| {
                json!({
                    "code": h.code,
                    "severity": h.severity,
                    "message": h.message,
                })
            })
            .collect();

        json!({
            "version": 1,
            "ok": true,
            "command": "resources",
            "store": {
                "path": self.store_root,
                "exists": self.store_exists,
                "shared": self.shared_store,
                "local_path": self.local_root,
                "workspace_id": self.this_workspace_id,
            },
            "budget": {
                "configured_machine_jobs": self.configured_machine_jobs,
                "recommended_machine_jobs": self.host.recommended_machine_jobs,
                "min_free_bytes_env": MIN_FREE_BYTES_ENV,
                "min_free_bytes": self.host.min_free_bytes_safeguard,
                "scheduling": "fifo_cooperative",
            },
            "host": {
                "cpus": self.host.cpus,
                "memory_total_bytes": self.host.memory_total_bytes,
                "memory_available_bytes": self.host.memory_available_bytes,
                "memory_pressure": self.host.memory_pressure.as_str(),
                "store_disk_available_bytes": self.host.store_disk_available_bytes,
                "local_disk_available_bytes": self.host.local_disk_available_bytes,
                "rustc_wrapper_available": self.host.rustc_wrapper_available,
            },
            "summary": {
                "active_jobs": self.pools.iter().map(|p| p.active).sum::<usize>(),
                "waiters": self.waiters.len(),
                "distinct_workspaces": self.distinct_workspaces,
            },
            "pools": [pool_json(&self.pools[0]), pool_json(&self.pools[1])],
            "active_jobs": self.active_jobs.iter().map(job_json).collect::<Vec<_>>(),
            "waiters": self.waiters.iter().map(job_json).collect::<Vec<_>>(),
            "recovery": {
                "stale_records": self.recovery.stale_records,
                "stale_tmp_files": self.recovery.stale_tmp_files,
                "workspace_lock_held": self.recovery.workspace_lock_held,
                "store_gc_lock_held": self.recovery.store_gc_lock_held,
            },
            "hints": hints_json,
        })
    }

    /// Format a concise human-readable report for terminal output.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        let store_kind = if self.shared_store { "shared" } else { "local" };
        let store_state = if self.store_exists {
            ""
        } else {
            ", not yet initialized"
        };
        let _ = writeln!(
            out,
            "store     {} ({store_kind}{store_state})",
            self.store_root.display()
        );
        let budget_text = match self.configured_machine_jobs {
            Some(n) => format!("{n} action / {n} rustc slots (FIFO cooperative)"),
            None => format!(
                "unbudgeted (recommended for concurrent agents: {})",
                self.host.recommended_machine_jobs
            ),
        };
        let _ = writeln!(out, "budget    {budget_text}");

        let mem_text = match (
            self.host.memory_total_bytes,
            self.host.memory_available_bytes,
        ) {
            (Some(tot), Some(avail)) => format!(
                "{} total, {} available, pressure={}",
                format_bytes(tot),
                format_bytes(avail),
                self.host.memory_pressure.as_str()
            ),
            (Some(tot), None) => format!(
                "{} total, pressure={}",
                format_bytes(tot),
                self.host.memory_pressure.as_str()
            ),
            _ => format!("pressure={}", self.host.memory_pressure.as_str()),
        };
        let disk_text = self
            .host
            .store_disk_available_bytes
            .map_or_else(|| "unknown".to_owned(), format_bytes);
        let _ = writeln!(
            out,
            "host      {} CPUs, RAM {}, disk {} free",
            self.host.cpus, mem_text, disk_text
        );
        if let Some(floor) = self.host.min_free_bytes_safeguard {
            let _ = writeln!(
                out,
                "safeguard {MIN_FREE_BYTES_ENV}={}",
                format_bytes(floor)
            );
        }

        let _ = writeln!(out, "\npools:");
        for pool in &self.pools {
            let cap = pool
                .configured_limit
                .or_else(|| pool.observed_limits.iter().max().copied())
                .map_or_else(|| "-".to_owned(), |n| n.to_string());
            let slots = if pool.active_slots.is_empty() {
                "none".to_owned()
            } else {
                pool.active_slots
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let _ = write!(
                out,
                "  {:<7} active {}/{cap}  waiting {}  slots [{}]",
                pool.pool.as_str(),
                pool.active,
                pool.waiting,
                slots
            );
            if !pool.external_slots_held.is_empty() {
                let _ = write!(out, "  external={}", pool.external_slots_held.len());
            }
            if pool.waiting > 0 {
                let _ = write!(out, "  max_wait={}", format_duration_ms(pool.max_wait_ms));
            }
            let _ = writeln!(out);
        }

        if !self.active_jobs.is_empty() {
            let _ = writeln!(out, "\nactive jobs ({}):", self.active_jobs.len());
            for j in &self.active_jobs {
                let ws_mark = if j.this_workspace { " (this)" } else { "" };
                let slot = j.slot.map_or_else(|| "-".to_owned(), |s| s.to_string());
                let _ = writeln!(
                    out,
                    "  {:<7} slot={:<2} pid={:<7} ws={}{} limit={} active={} wait={}",
                    j.pool.as_str(),
                    slot,
                    j.pid,
                    j.workspace_id,
                    ws_mark,
                    j.limit,
                    format_duration_ms(j.active_ms.unwrap_or(0)),
                    format_duration_ms(j.wait_ms),
                );
            }
        }

        if !self.waiters.is_empty() {
            let _ = writeln!(out, "\nwaiters ({}):", self.waiters.len());
            for w in &self.waiters {
                let ws_mark = if w.this_workspace { " (this)" } else { "" };
                let pos = w.queue_position.unwrap_or(0);
                let throttle = w
                    .throttle
                    .as_deref()
                    .map_or_else(String::new, |t| format!(" throttle={t}"));
                let _ = writeln!(
                    out,
                    "  {:<7} #{:<2} pid={:<7} ws={}{} limit={} waiting={}{throttle}",
                    w.pool.as_str(),
                    pos,
                    w.pid,
                    w.workspace_id,
                    ws_mark,
                    w.limit,
                    format_duration_ms(w.wait_ms),
                );
            }
        }

        if self.active_jobs.is_empty() && self.waiters.is_empty() {
            let _ = writeln!(out, "\nno active budgeted jobs or waiters.");
        }

        let _ = writeln!(
            out,
            "\nlocks     workspace={}  store_gc={}  stale_records={}",
            if self.recovery.workspace_lock_held {
                "busy"
            } else {
                "idle"
            },
            if self.recovery.store_gc_lock_held {
                "running"
            } else {
                "idle"
            },
            self.recovery.stale_records + self.recovery.stale_tmp_files
        );

        if !self.hints.is_empty() {
            let _ = writeln!(out, "\nhints:");
            for h in &self.hints {
                let _ = writeln!(out, "  [{}] {}: {}", h.severity, h.code, h.message);
            }
        }

        out
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB_F: f64 = 1024.0;
    const MIB_F: f64 = KIB_F * 1024.0;
    const GIB_F: f64 = MIB_F * 1024.0;
    let b = bytes as f64;
    if b >= GIB_F {
        format!("{:.2} GiB", b / GIB_F)
    } else if b >= MIB_F {
        format!("{:.1} MiB", b / MIB_F)
    } else if b >= KIB_F {
        format!("{:.1} KiB", b / KIB_F)
    } else {
        format!("{bytes} B")
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        let secs = ms / 1_000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::Pool;
    use anneal_store::Store;
    use std::num::NonZeroUsize;

    #[test]
    fn inspect_is_read_only_on_missing_store() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("missing-store");
        let local = tmp.path().join("missing-local");
        let snap = inspect(&store, &local, true, Some(2));
        assert!(!snap.store_exists);
        assert!(!store.exists(), "inspect must never create store dir");
        assert!(!local.exists(), "inspect must never create local dir");
        assert_eq!(snap.pools[0].active, 0);
        assert_eq!(snap.pools[1].active, 0);
        let j = snap.to_json();
        assert_eq!(j["version"], 1);
        assert_eq!(j["ok"], true);
        assert_eq!(j["command"], "resources");
    }

    #[test]
    fn inspect_reports_active_waiters_mismatch_and_external_claims() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let ws_a = tmp.path().join("a");
        let ws_b = tmp.path().join("b");
        let guard_a = Store::open_split(&store_dir, &ws_a)
            .unwrap()
            .lock()
            .unwrap();
        let guard_b = Store::open_split(&store_dir, &ws_b)
            .unwrap()
            .lock()
            .unwrap();

        let p_a = Pool::Action
            .acquire(&guard_a, NonZeroUsize::new(2), || false)
            .unwrap();
        let p_b = Pool::Action
            .acquire(&guard_b, NonZeroUsize::new(4), || false)
            .unwrap();
        // External lock directly on rustc slot 0 without a budget record.
        let ext = guard_a
            .claim_producer(&Pool::Rustc.key(0), std::time::Duration::ZERO)
            .unwrap();

        let snap = inspect(&store_dir, &ws_a, true, Some(2));
        assert_eq!(snap.pools[0].active, 2);
        assert_eq!(snap.pools[0].observed_limits, vec![2, 4]);
        assert_eq!(snap.pools[1].active, 1);
        assert_eq!(snap.pools[1].external_slots_held, vec![0]);
        assert_eq!(snap.distinct_workspaces, 2);
        assert!(snap.recovery.workspace_lock_held);
        assert!(!snap.recovery.store_gc_lock_held);
        assert!(
            snap.hints.iter().any(|h| h.code == "budget_mismatch"),
            "{:?}",
            snap.hints
        );
        let human = snap.format_human();
        assert!(
            human.contains("active 2/2") || human.contains("active 2/4"),
            "{human}"
        );
        assert!(human.contains("(this)"), "{human}");

        drop(ext);
        drop(p_b);
        drop(p_a);
    }

    #[test]
    fn linux_pressure_thresholds_classify_headroom() {
        assert_eq!(
            classify_linux_pressure(Some(16 * GIB), Some(8 * GIB)),
            MemoryPressure::Normal
        );
        assert_eq!(
            classify_linux_pressure(Some(16 * GIB), Some(1500 * MIB)),
            MemoryPressure::Warn
        );
        assert_eq!(
            classify_linux_pressure(Some(16 * GIB), Some(400 * MIB)),
            MemoryPressure::Critical
        );
        assert_eq!(
            classify_linux_pressure(Some(16 * GIB), None),
            MemoryPressure::Unknown
        );
    }
}
