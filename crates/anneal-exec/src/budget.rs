//! Optional machine-wide admission limits shared by independent executors using one store.
//!
//! Actions can spawn compilers while holding their permit. Using disjoint pools
//! (`action` and `rustc`) avoids a deadlock even with a budget of one. A cache
//! hit needs neither pool.
//!
//! When a budget is configured (`limit = Some(_)`), each acquiring worker also
//! maintains a `flock(LOCK_EX)`-backed ephemeral record under
//! `<store_root>/budget/`. This provides:
//! - live machine-wide observability of active holders and queued waiters;
//! - cooperative FIFO ordering across processes (with a stall fallback so a
//!   paused waiter cannot deadlock the pool);
//! - instant crash recovery: kernel flocks release on exit or `SIGKILL`, and
//!   unlocked dead records are swept automatically;
//! - optional disk-floor and critical-pressure admission safeguards.
//!
//! Unbudgeted runs (`limit = None`) return immediately with zero filesystem I/O.
//! Records never contain command arguments, environment variables, target names,
//! or workspace paths (only a truncated hash of `local_root`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anneal_core::Digest;
use anneal_store::WorkspaceGuard;
use serde_json::Value;

use crate::resources::{self, MemoryPressure};

pub(crate) const BUDGET_DIR: &str = "budget";
const RECORD_VERSION: u32 = 1;
/// Pad records to a fixed width so in-place state transitions (`waiting` ->
/// `active`, or throttle updates) complete in one write without shrinking.
const RECORD_PAD_BYTES: usize = 320;
/// Grace period before a non-head waiter probes a potentially stalled head
/// waiter (e.g. a `SIGSTOP`ped process) while a slot appears unoccupied.
const STALL_FALLBACK_WINDOW: Duration = Duration::from_millis(120);
/// Per-rank stagger added to stall fallback so the immediate successor recovers
/// a stalled head waiter cleanly without a full-queue stampede.
const STALL_FALLBACK_RANK_STEP: Duration = Duration::from_millis(25);
/// Minimum interval between host memory/disk pressure probes while waiting.
const PRESSURE_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
/// Minimum interval between sweeping `.tmp.*` and other-pool files while waiting.
const AUX_SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// Age threshold before an unlocked `.tmp.*` file is swept as crash debris.
const STALE_TMP_AGE: Duration = Duration::from_secs(5);
/// Critical free-disk threshold below which multi-slot pools throttle to 1 slot.
pub(crate) const CRITICAL_DISK_THROTTLE_BYTES: u64 = 512 * 1024 * 1024;
/// Environment variable for an opt-in hard free-disk floor before admitting misses.
pub(crate) const MIN_FREE_BYTES_ENV: &str = "ANNEAL_MIN_FREE_BYTES";

/// Machine-wide admission pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pool {
    Action,
    Rustc,
}

impl Pool {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Action => "action",
            Self::Rustc => "rustc",
        }
    }

    pub fn from_str_tag(tag: &str) -> Option<Self> {
        match tag {
            "action" => Some(Self::Action),
            "rustc" => Some(Self::Rustc),
            _ => None,
        }
    }

    pub(crate) fn key(self, slot: usize) -> Digest {
        let kind = self.as_str();
        Digest::of(format!("anneal-budget-v1:{kind}:{slot}").as_bytes())
    }

    pub(crate) fn acquire(
        self,
        guard: &WorkspaceGuard,
        limit: Option<NonZeroUsize>,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Option<BudgetPermit>> {
        let Some(count) = limit.map(NonZeroUsize::get) else {
            return Ok(None);
        };
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let store_root = guard.store().store_root();
        check_disk_floor(store_root)?;

        let local_root = guard.store().local_root();
        let workspace = resources::workspace_id(local_root);
        let pressure_probe = || current_pressure_throttle(count, store_root);
        self.acquire_with_probe(guard, count, &workspace, cancelled, pressure_probe)
    }

    pub(crate) fn acquire_with_probe(
        self,
        guard: &WorkspaceGuard,
        count: usize,
        workspace: &str,
        cancelled: impl Fn() -> bool,
        pressure_probe: impl Fn() -> Option<&'static str>,
    ) -> io::Result<Option<BudgetPermit>> {
        let store_root = guard.store().store_root();
        let budget_dir = store_root.join(BUDGET_DIR);
        let claims_dir = store_root.join("claims");

        // Cap the number of threads from a single workspace that concurrently
        // enter the filesystem budget queue to `count` (a workspace can never
        // hold more than `count` slots). Excess threads in the same workspace
        // park on a zero-CPU condvar instead of multiplying budget/ polling.
        let local_gate = acquire_local_gate(store_root, workspace, self, count, &cancelled)?;

        // Best-effort observability + FIFO registration: never break slot
        // enforcement if the budget metadata directory cannot be created.
        let mut lease = LeaseFile::create(&budget_dir, self, count, workspace).ok();

        static NEXT_START: AtomicUsize = AtomicUsize::new(0);
        let start = NEXT_START
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(std::process::id() as usize);

        // Reuse open slot claim descriptors across retries while `guard` holds
        // the shared store lock (so GC cannot unlink these inodes).
        let mut slot_files: Vec<Option<File>> = (0..count).map(|_| None).collect();
        let mut delay = Duration::from_millis(1);
        let mut prev_min_ahead = usize::MAX;
        let mut stall_since: Option<Instant> = None;
        let mut last_stall_sig = None;
        let mut last_pressure_check: Option<Instant> = None;
        let mut cached_throttle: Option<&'static str> = None;
        let mut last_throttle_written: Option<&'static str> = None;
        let mut last_aux_sweep: Option<Instant> = None;

        loop {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }

            let throttle = if count > 1 {
                let due =
                    last_pressure_check.is_none_or(|t| t.elapsed() >= PRESSURE_REFRESH_INTERVAL);
                if due {
                    cached_throttle = pressure_probe();
                    last_pressure_check = Some(Instant::now());
                }
                cached_throttle
            } else {
                None
            };
            let effective_count = if throttle.is_some() { 1 } else { count };
            if throttle != last_throttle_written {
                last_throttle_written = throttle;
                if let Some(ref mut l) = lease {
                    let _ = l.update_throttle(throttle);
                }
            }

            let sweep_aux = last_aux_sweep.is_none_or(|t| t.elapsed() >= AUX_SWEEP_INTERVAL);

            let queue = lease.as_ref().map(|l| {
                scan_pool_queue(
                    &budget_dir,
                    self,
                    &l.file_name,
                    l.order_key(),
                    effective_count,
                    true,
                    sweep_aux,
                )
            });
            if sweep_aux && queue.as_ref().is_none_or(|q| q.swept_aux) {
                last_aux_sweep = Some(Instant::now());
            }

            let free_slots_visible = queue
                .as_ref()
                .is_none_or(|q| q.live_active < effective_count);

            if let Some(ref q) = queue {
                if q.live_active < effective_count && !q.ahead_waiter_limits.is_empty() {
                    let sig = (q.active_sig, q.head_waiter_key);
                    if last_stall_sig != Some(sig) {
                        last_stall_sig = Some(sig);
                        stall_since = Some(Instant::now());
                    }
                } else {
                    // All slots are actively held (or we are at the head): no
                    // head waiter is stalled, so keep strict FIFO ordering.
                    stall_since = None;
                    last_stall_sig = None;
                }
            }

            let mut min_ahead = usize::MAX;
            let mut tried_any = false;
            let active_mask = queue.as_ref().map_or(0, |q| q.active_slots_mask);

            // Probe slots not currently reported active first so free slots are
            // claimed on the first try without colliding on busy locks.
            for pass in 0..2 {
                for i in 0..effective_count {
                    if cancelled() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    let slot = start.wrapping_add(i) % effective_count;
                    let appears_active = slot < 64 && (active_mask & (1u64 << slot)) != 0;
                    if (pass == 0 && appears_active) || (pass == 1 && !appears_active) {
                        continue;
                    }
                    let ahead = queue.as_ref().map_or(0, |q| q.waiters_ahead_for_slot(slot));
                    min_ahead = min_ahead.min(ahead);

                    let allow_stall_fallback = ahead > 0
                        && stall_since
                            .is_some_and(|since| since.elapsed() >= stall_window_for(ahead));
                    let can_try = ahead == 0
                        || queue
                            .as_ref()
                            .is_some_and(|q| q.live_active.saturating_add(ahead) < effective_count)
                        || allow_stall_fallback;
                    if !can_try {
                        continue;
                    }
                    tried_any = true;
                    let file = match slot_files[slot].take() {
                        Some(f) => f,
                        None => open_slot_claim_file(&claims_dir, &self.key(slot))?,
                    };
                    match file.try_lock() {
                        Ok(()) => {
                            if let Some(ref mut l) = lease {
                                let _ = l.mark_active(slot);
                            }
                            return Ok(Some(BudgetPermit {
                                _record: lease,
                                _claim: SlotClaim {
                                    file,
                                    _guard: guard.clone(),
                                },
                                _local: Some(local_gate),
                            }));
                        }
                        Err(TryLockError::WouldBlock) => {
                            slot_files[slot] = Some(file);
                        }
                        Err(TryLockError::Error(e)) => return Err(e),
                    }
                }
            }

            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }

            // Only front-wave waiters reset backoff to 1ms on slot turnover or
            // queue advancement; deep-queue waiters cannot try a slot yet and
            // must not stampede into 1ms polling across 20-30 workspaces.
            let in_front_wave = min_ahead < effective_count;
            if in_front_wave
                && (min_ahead < prev_min_ahead
                    || free_slots_visible
                    || prev_min_ahead >= effective_count)
            {
                delay = Duration::from_millis(1);
            }
            prev_min_ahead = min_ahead;

            // Keep front-wave waiters responsive for crisp multi-slot handoff
            // while deeper waiters poll calmly to save kernel syscall CPU.
            let max_delay = if min_ahead == 0 {
                Duration::from_millis(4)
            } else if min_ahead < effective_count {
                Duration::from_millis(8)
            } else if min_ahead < effective_count.saturating_mul(2) {
                Duration::from_millis(25)
            } else if min_ahead < effective_count.saturating_mul(4) {
                Duration::from_millis(45)
            } else {
                Duration::from_millis(60)
            };
            let mut sleep_for = if tried_any && free_slots_visible {
                Duration::from_millis(1)
            } else {
                delay.min(max_delay)
            };
            if let Some(since) = stall_since {
                if min_ahead > 0 && min_ahead != usize::MAX {
                    let until_fallback =
                        stall_window_for(min_ahead).saturating_sub(since.elapsed());
                    sleep_for = sleep_for.min(until_fallback.max(Duration::from_millis(4)));
                }
            }
            std::thread::sleep(sleep_for);
            delay = (delay * 2).min(max_delay);
        }
    }
}

fn stall_window_for(ahead: usize) -> Duration {
    let extra = u32::try_from(ahead.saturating_sub(1).min(8)).unwrap_or(8);
    STALL_FALLBACK_WINDOW + STALL_FALLBACK_RANK_STEP * extra
}

fn open_slot_claim_file(dir: &Path, key: &Digest) -> io::Result<File> {
    let path = dir.join(key.to_hex());
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    match opts.open(&path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            opts.open(&path)
        }
        Err(e) => Err(e),
    }
}

/// Exclusive flock on `<store_root>/claims/<slot_key>` kept alive under a
/// [`WorkspaceGuard`] so GC cannot sweep the inode while held.
struct SlotClaim {
    file: File,
    _guard: WorkspaceGuard,
}

impl Drop for SlotClaim {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Active slot permit holding both the observability lease and underlying lock.
///
/// Field order is load-bearing: `_record` drops (unlinking the active metadata
/// file) BEFORE `_claim` releases the kernel slot lock so observers never see
/// two live holders on the same slot, and `_local` drops last so parked sibling
/// threads in the same workspace wake after the slot is released.
pub(crate) struct BudgetPermit {
    _record: Option<LeaseFile>,
    _claim: SlotClaim,
    _local: Option<LocalGateGuard>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LocalGateKey {
    store_root: PathBuf,
    workspace: String,
    pool: Pool,
    limit: usize,
}

struct LocalGate {
    in_flight: Mutex<usize>,
    ready: Condvar,
}

struct LocalGateGuard {
    gate: Arc<LocalGate>,
}

impl Drop for LocalGateGuard {
    fn drop(&mut self) {
        let mut count = self
            .gate
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        self.gate.ready.notify_one();
    }
}

fn acquire_local_gate(
    store_root: &Path,
    workspace: &str,
    pool: Pool,
    limit: usize,
    cancelled: &impl Fn() -> bool,
) -> io::Result<LocalGateGuard> {
    static GATES: OnceLock<Mutex<HashMap<LocalGateKey, Arc<LocalGate>>>> = OnceLock::new();
    let map = GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let key = LocalGateKey {
        store_root: store_root.to_path_buf(),
        workspace: workspace.to_owned(),
        pool,
        limit,
    };
    let gate = {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        // Long-running executors may visit many temporary workspaces. A
        // map-only reference has no waiter or permit and is safe to retire.
        if guard.len() >= 128 && !guard.contains_key(&key) {
            guard.retain(|_, gate| Arc::strong_count(gate) > 1);
        }
        Arc::clone(guard.entry(key).or_insert_with(|| {
            Arc::new(LocalGate {
                in_flight: Mutex::new(0),
                ready: Condvar::new(),
            })
        }))
    };

    let mut in_flight = gate.in_flight.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if *in_flight < limit {
            *in_flight += 1;
            return Ok(LocalGateGuard {
                gate: Arc::clone(&gate),
            });
        }
        let (next, _) = gate
            .ready
            .wait_timeout(in_flight, Duration::from_millis(25))
            .unwrap_or_else(|e| e.into_inner());
        in_flight = next;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RawRecord {
    pub pool: Pool,
    pub state: RawState,
    pub slot: Option<usize>,
    pub limit: usize,
    pub pid: u32,
    pub workspace: String,
    pub queued_ms: u64,
    pub acquired_ms: Option<u64>,
    pub queued_ns: u64,
    pub seq: u64,
    pub throttle: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawState {
    Waiting,
    Active,
}

impl RawState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Active => "active",
        }
    }
}

impl RawRecord {
    pub(crate) fn order_key(&self) -> (u64, u32, u64) {
        (self.queued_ns, self.pid, self.seq)
    }

    fn encode_padded(&self) -> Vec<u8> {
        let mut line = String::with_capacity(RECORD_PAD_BYTES);
        let _ = write!(
            line,
            "{{\"v\":{},\"pool\":\"{}\",\"state\":\"{}\",\"slot\":",
            RECORD_VERSION,
            self.pool.as_str(),
            self.state.as_str()
        );
        match self.slot {
            Some(s) => {
                let _ = write!(line, "{s}");
            }
            None => line.push_str("null"),
        }
        let _ = write!(
            line,
            ",\"limit\":{},\"pid\":{},\"workspace\":",
            self.limit, self.pid
        );
        write_json_str(&mut line, &self.workspace);
        let _ = write!(line, ",\"queued_ms\":{},\"acquired_ms\":", self.queued_ms);
        match self.acquired_ms {
            Some(ms) => {
                let _ = write!(line, "{ms}");
            }
            None => line.push_str("null"),
        }
        let _ = write!(
            line,
            ",\"queued_ns\":{},\"seq\":{},\"throttle\":",
            self.queued_ns, self.seq
        );
        match self.throttle.as_deref() {
            Some(t) => write_json_str(&mut line, t),
            None => line.push_str("null"),
        }
        line.push('}');
        if line.len() + 1 < RECORD_PAD_BYTES {
            line.extend(std::iter::repeat_n(' ', RECORD_PAD_BYTES - 1 - line.len()));
        }
        line.push('\n');
        line.into_bytes()
    }

    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        let v: Value = serde_json::from_slice(bytes).ok()?;
        if v.get("v")?.as_u64()? != u64::from(RECORD_VERSION) {
            return None;
        }
        let pool = Pool::from_str_tag(v.get("pool")?.as_str()?)?;
        let state = match v.get("state")?.as_str()? {
            "waiting" => RawState::Waiting,
            "active" => RawState::Active,
            _ => return None,
        };
        let slot = v
            .get("slot")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let limit = usize::try_from(v.get("limit")?.as_u64()?).ok()?;
        let pid = u32::try_from(v.get("pid")?.as_u64()?).ok()?;
        let workspace = v.get("workspace")?.as_str()?.to_owned();
        let queued_ms = v.get("queued_ms")?.as_u64()?;
        let acquired_ms = v.get("acquired_ms").and_then(Value::as_u64);
        let queued_ns = v.get("queued_ns")?.as_u64()?;
        let seq = v.get("seq")?.as_u64()?;
        let throttle = v.get("throttle").and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            pool,
            state,
            slot,
            limit,
            pid,
            workspace,
            queued_ms,
            acquired_ms,
            queued_ns,
            seq,
            throttle,
        })
    }
}

struct LeaseFile {
    path: PathBuf,
    file_name: String,
    file: File,
    record: RawRecord,
}

impl LeaseFile {
    fn create(dir: &Path, pool: Pool, limit: usize, workspace: &str) -> io::Result<Self> {
        ensure_private_dir(dir)?;
        let pid = std::process::id();
        static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let queued_ns = monotonic_unix_ns();
        let queued_ms = queued_ns / 1_000_000;

        let record = RawRecord {
            pool,
            state: RawState::Waiting,
            slot: None,
            limit,
            pid,
            workspace: workspace.to_owned(),
            queued_ms,
            acquired_ms: None,
            queued_ns,
            seq,
            throttle: None,
        };

        let tmp_name = format!(".tmp.{pid}.{seq}");
        let tmp_path = dir.join(&tmp_name);
        let file_name = format!(
            "{}-l{limit}-{queued_ns:020}-{pid}-{seq}.json",
            pool.as_str()
        );
        let final_path = dir.join(&file_name);

        let mut file = create_private_new(&tmp_path)?;
        // Acquire LOCK_EX and write payload BEFORE renaming to the visible
        // `.json` name so no reader can ever observe an unlocked or partial
        // live record.
        if let Err(e) = file.lock().and_then(|()| write_record(&mut file, &record)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            let _ = file.unlock();
            return Err(e);
        }

        Ok(Self {
            path: final_path,
            file_name,
            file,
            record,
        })
    }

    fn order_key(&self) -> (u64, u32, u64) {
        self.record.order_key()
    }

    fn update_throttle(&mut self, throttle: Option<&'static str>) -> io::Result<()> {
        self.record.throttle = throttle.map(str::to_owned);
        write_record(&mut self.file, &self.record)
    }

    fn mark_active(&mut self, slot: usize) -> io::Result<()> {
        self.record.state = RawState::Active;
        self.record.slot = Some(slot);
        self.record.acquired_ms = Some(now_unix_ms());
        self.record.throttle = None;
        write_record(&mut self.file, &self.record)?;
        let active_name = format!(
            "{}-a{slot}-{:020}-{}-{}.json",
            self.record.pool.as_str(),
            self.record.queued_ns,
            self.record.pid,
            self.record.seq,
        );
        let active_path = self.path.with_file_name(&active_name);
        if fs::rename(&self.path, &active_path).is_ok() {
            self.path = active_path;
            self.file_name = active_name;
        }
        Ok(())
    }
}

impl Drop for LeaseFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = self.file.unlock();
    }
}

fn write_record(file: &mut File, record: &RawRecord) -> io::Result<()> {
    let encoded = record.encode_padded();
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&encoded)?;
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "budget path is not a directory",
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn create_private_new(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn monotonic_unix_ns() -> u64 {
    static LAST_NS: AtomicU64 = AtomicU64::new(0);
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos().min(u128::from(u64::MAX)) as u64);
    let mut prev = LAST_NS.load(Ordering::Relaxed);
    loop {
        let next = wall.max(prev.saturating_add(1));
        match LAST_NS.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(cur) => prev = cur,
        }
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// Parse an optional user-configured free-disk floor (`ANNEAL_MIN_FREE_BYTES`).
pub(crate) fn configured_min_free_bytes() -> Option<u64> {
    let raw = std::env::var(MIN_FREE_BYTES_ENV).ok()?;
    parse_byte_limit(&raw)
}

pub(crate) fn parse_byte_limit(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (num_str, unit) = trimmed.split_at(split);
    let value: u64 = num_str.parse().ok()?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        "T" | "TB" | "TIB" => 1024 * 1024 * 1024 * 1024,
        _ => return None,
    };
    value.checked_mul(mult)
}

fn check_disk_floor(store_root: &Path) -> io::Result<()> {
    let Some(min_bytes) = configured_min_free_bytes() else {
        return Ok(());
    };
    if min_bytes == 0 {
        return Ok(());
    }
    let Ok(avail) = cow_core::available_bytes(store_root) else {
        return Ok(());
    };
    if avail < min_bytes {
        return Err(io::Error::other(format!(
            "refusing budgeted execution: free disk space on {} ({} MiB) is below {MIN_FREE_BYTES_ENV} ({} MiB); run `anneal cache gc --prune-warm` to reclaim space",
            store_root.display(),
            avail / (1024 * 1024),
            min_bytes / (1024 * 1024),
        )));
    }
    Ok(())
}

fn current_pressure_throttle(limit: usize, store_root: &Path) -> Option<&'static str> {
    if limit <= 1 {
        return None;
    }
    if resources::host_memory_pressure() == MemoryPressure::Critical {
        return Some("memory_pressure");
    }
    if cow_core::available_bytes(store_root).is_ok_and(|avail| avail < CRITICAL_DISK_THROTTLE_BYTES)
    {
        return Some("disk_pressure");
    }
    None
}

struct QueueView {
    live_active: usize,
    active_sig: u64,
    /// Bitmask of active slots in `0..64` reported by live `Active` records.
    active_slots_mask: u64,
    /// Smallest order key among live waiters strictly ahead of us in this pool.
    head_waiter_key: Option<(u64, u32, u64)>,
    /// `limit` of each live waiter ordered strictly ahead of us in this pool
    /// (bounded to the probe cap once every local slot is saturated).
    ahead_waiter_limits: Vec<usize>,
    /// Whether this scan ran auxiliary stale-entry sweeping (head waiter only).
    swept_aux: bool,
}

impl QueueView {
    fn waiters_ahead_for_slot(&self, slot: usize) -> usize {
        self.ahead_waiter_limits
            .iter()
            .filter(|&&limit| limit > slot)
            .count()
    }
}

struct QueueRecord {
    state: RawState,
    slot: Option<usize>,
    limit: usize,
    pid: u32,
    queued_ns: u64,
    seq: u64,
}

impl QueueRecord {
    fn order_key(&self) -> (u64, u32, u64) {
        (self.queued_ns, self.pid, self.seq)
    }
}

enum QueueProbeOutcome {
    Live(Option<QueueRecord>),
    Stale,
    Gone,
}

fn write_json_str(out: &mut String, value: &str) {
    if value
        .bytes()
        .all(|b| matches!(b, 0x20..=0x7e) && b != b'"' && b != b'\\')
    {
        out.push('"');
        out.push_str(value);
        out.push('"');
    } else if let Ok(escaped) = serde_json::to_string(value) {
        out.push_str(&escaped);
    } else {
        out.push_str("\"\"");
    }
}

fn parse_waiting_filename(
    name_str: &str,
    pool_prefix: &str,
) -> Option<(Option<usize>, (u64, u32, u64))> {
    let stem = name_str.strip_prefix(pool_prefix)?.strip_suffix(".json")?;
    if let Some(rest) = stem.strip_prefix('l') {
        let mut parts = rest.split('-');
        let limit = parts.next()?.parse::<usize>().ok()?;
        let queued_ns = parts.next()?.parse::<u64>().ok()?;
        let pid = parts.next()?.parse::<u32>().ok()?;
        let seq = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        return Some((Some(limit), (queued_ns, pid, seq)));
    }
    let mut parts = stem.split('-');
    let queued_ns = parts.next()?.parse::<u64>().ok()?;
    let pid = parts.next()?.parse::<u32>().ok()?;
    let seq = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((None, (queued_ns, pid, seq)))
}

fn parse_filename_order_key(name_str: &str, pool_prefix: &str) -> Option<(u64, u32, u64)> {
    parse_waiting_filename(name_str, pool_prefix).map(|(_, key)| key)
}

fn parse_active_filename(name_str: &str, pool_prefix: &str) -> Option<(usize, u64, u32, u64)> {
    let stem = name_str.strip_prefix(pool_prefix)?.strip_suffix(".json")?;
    let rest = stem.strip_prefix('a')?;
    let mut parts = rest.split('-');
    let slot = parts.next()?.parse::<usize>().ok()?;
    let queued_ns = parts.next()?.parse::<u64>().ok()?;
    let pid = parts.next()?.parse::<u32>().ok()?;
    let seq = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((slot, queued_ns, pid, seq))
}

fn extract_json_u64(text: &str, needle: &str) -> Option<u64> {
    let rest = text.split_once(needle)?.1;
    let digits = rest
        .as_bytes()
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    rest[..digits].parse::<u64>().ok()
}

fn parse_queue_record_fast(bytes: &[u8]) -> Option<QueueRecord> {
    let text = std::str::from_utf8(bytes).ok()?;
    if extract_json_u64(text, "\"v\":")? != u64::from(RECORD_VERSION) {
        return None;
    }
    let state = if text.contains("\"state\":\"waiting\"") {
        RawState::Waiting
    } else if text.contains("\"state\":\"active\"") {
        RawState::Active
    } else {
        return None;
    };
    let slot = if text.contains("\"slot\":null") {
        None
    } else {
        Some(usize::try_from(extract_json_u64(text, "\"slot\":")?).ok()?)
    };
    let limit = usize::try_from(extract_json_u64(text, "\"limit\":")?).ok()?;
    let pid = u32::try_from(extract_json_u64(text, "\"pid\":")?).ok()?;
    let queued_ns = extract_json_u64(text, "\"queued_ns\":")?;
    let seq = extract_json_u64(text, "\"seq\":")?;
    Some(QueueRecord {
        state,
        slot,
        limit,
        pid,
        queued_ns,
        seq,
    })
}

fn parse_queue_record(bytes: &[u8]) -> Option<QueueRecord> {
    parse_queue_record_fast(bytes).or_else(|| {
        RawRecord::parse(bytes).map(|r| QueueRecord {
            state: r.state,
            slot: r.slot,
            limit: r.limit,
            pid: r.pid,
            queued_ns: r.queued_ns,
            seq: r.seq,
        })
    })
}

fn scan_pool_queue(
    dir: &Path,
    pool: Pool,
    self_name: &str,
    self_key: (u64, u32, u64),
    effective_count: usize,
    sweep_dead: bool,
    sweep_aux: bool,
) -> QueueView {
    let mut view = QueueView {
        live_active: 0,
        active_sig: 0,
        active_slots_mask: 0,
        head_waiter_key: None,
        ahead_waiter_limits: Vec::new(),
        swept_aux: false,
    };
    let Ok(entries) = read_dir_no_symlink(dir) else {
        return view;
    };
    let pool_prefix = match pool {
        Pool::Action => "action-",
        Pool::Rustc => "rustc-",
    };
    // Cap per-slot ahead-waiter probes so deep-queue waiters do O(effective_count)
    // syscalls instead of O(N) across 10-30 concurrent workspaces. 9 saturates
    // `stall_window_for`, and `2 * effective_count` saturates the backoff tier.
    let probe_cap = effective_count.saturating_mul(2).max(9);
    let mut ahead_candidates = Vec::new();
    let mut unknown_candidates: Vec<(String, PathBuf)> = Vec::new();
    let mut aux_records: Vec<PathBuf> = Vec::new();
    let mut aux_tmps: Vec<PathBuf> = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == self_name {
            continue;
        }
        if name_str.starts_with(".tmp.") {
            if sweep_dead && sweep_aux {
                aux_tmps.push(entry.path());
            }
            continue;
        }
        if !name_str.ends_with(".json") {
            continue;
        }
        if !name_str.starts_with(pool_prefix) {
            if sweep_dead && sweep_aux {
                aux_records.push(entry.path());
            }
            continue;
        }
        let path = entry.path();
        if let Some((slot, _queued_ns, pid, seq)) = parse_active_filename(name_str, pool_prefix) {
            match probe_live_lock_only(&path) {
                LockProbe::Live => {
                    view.live_active += 1;
                    if slot < 64 {
                        view.active_slots_mask |= 1u64 << slot;
                    }
                    let tag = (u64::from(pid) << 32)
                        ^ seq.rotate_left(13)
                        ^ (slot as u64).rotate_left(29);
                    view.active_sig ^= tag;
                }
                LockProbe::Stale => {
                    if sweep_dead {
                        let _ = try_sweep_stale_record(&path);
                    }
                }
                LockProbe::Gone => {}
            }
            continue;
        }
        if let Some((opt_limit, key)) = parse_waiting_filename(name_str, pool_prefix) {
            if key < self_key {
                ahead_candidates.push((key, opt_limit, path));
            } else if sweep_dead && sweep_aux {
                aux_records.push(path);
            }
            continue;
        }
        unknown_candidates.push((name_str.to_owned(), path));
    }

    // Probe ahead waiters in FIFO order and stop once every local slot is
    // saturated past `probe_cap`. The first live waiter confirmed is the exact
    // `head_waiter_key` for stall detection.
    ahead_candidates.sort_unstable_by_key(|(key, _, _)| *key);
    let mut slot_ahead = vec![0usize; effective_count];
    let record_ahead =
        |view: &mut QueueView, slot_ahead: &mut [usize], key: (u64, u32, u64), limit: usize| {
            view.ahead_waiter_limits.push(limit);
            view.head_waiter_key = Some(match view.head_waiter_key {
                Some(cur) => cur.min(key),
                None => key,
            });
            let bound = limit.min(slot_ahead.len());
            for count in &mut slot_ahead[..bound] {
                *count += 1;
            }
        };

    for (key, opt_limit, path) in ahead_candidates {
        if !slot_ahead.is_empty() && slot_ahead.iter().all(|&c| c >= probe_cap) {
            break;
        }
        if let Some(limit) = opt_limit {
            match probe_live_lock_only(&path) {
                LockProbe::Live => record_ahead(&mut view, &mut slot_ahead, key, limit),
                LockProbe::Stale => {
                    if sweep_dead {
                        let _ = try_sweep_stale_record(&path);
                    }
                }
                LockProbe::Gone => {}
            }
            continue;
        }
        match probe_queue_record(&path) {
            QueueProbeOutcome::Live(Some(rec)) => match rec.state {
                RawState::Active => {
                    view.live_active += 1;
                    if let Some(slot) = rec.slot {
                        if slot < 64 {
                            view.active_slots_mask |= 1u64 << slot;
                        }
                    }
                    let tag = (u64::from(rec.pid) << 32)
                        ^ rec.seq.rotate_left(13)
                        ^ (rec.slot.unwrap_or(0) as u64).rotate_left(29);
                    view.active_sig ^= tag;
                }
                RawState::Waiting => {
                    let rec_key = rec.order_key();
                    if rec_key < self_key {
                        record_ahead(&mut view, &mut slot_ahead, rec_key, rec.limit);
                    }
                }
            },
            QueueProbeOutcome::Live(None) => {
                record_ahead(&mut view, &mut slot_ahead, key, usize::MAX);
            }
            QueueProbeOutcome::Stale => {
                if sweep_dead {
                    let _ = try_sweep_stale_record(&path);
                }
            }
            QueueProbeOutcome::Gone => {}
        }
    }

    for (name_str, path) in unknown_candidates {
        match probe_queue_record(&path) {
            QueueProbeOutcome::Live(Some(rec)) => match rec.state {
                RawState::Active => {
                    view.live_active += 1;
                    if let Some(slot) = rec.slot {
                        if slot < 64 {
                            view.active_slots_mask |= 1u64 << slot;
                        }
                    }
                    let tag = (u64::from(rec.pid) << 32)
                        ^ rec.seq.rotate_left(13)
                        ^ (rec.slot.unwrap_or(0) as u64).rotate_left(29);
                    view.active_sig ^= tag;
                }
                RawState::Waiting => {
                    let key = rec.order_key();
                    if key < self_key {
                        view.ahead_waiter_limits.push(rec.limit);
                        view.head_waiter_key = Some(match view.head_waiter_key {
                            Some(cur) => cur.min(key),
                            None => key,
                        });
                    }
                }
            },
            QueueProbeOutcome::Live(None) => {
                if let Some(key) = parse_filename_order_key(&name_str, pool_prefix) {
                    if key < self_key {
                        view.ahead_waiter_limits.push(usize::MAX);
                        view.head_waiter_key = Some(match view.head_waiter_key {
                            Some(cur) => cur.min(key),
                            None => key,
                        });
                    } else {
                        view.live_active += 1;
                    }
                } else {
                    view.live_active += 1;
                }
            }
            QueueProbeOutcome::Stale => {
                if sweep_dead {
                    let _ = try_sweep_stale_record(&path);
                }
            }
            QueueProbeOutcome::Gone => {}
        }
    }

    // Only the head waiter (no live waiters ahead) sweeps trailing/other-pool
    // stale debris so N concurrent waiters don't multiply aux sweeping O(N^2).
    if sweep_dead && sweep_aux && view.ahead_waiter_limits.is_empty() {
        view.swept_aux = true;
        for path in aux_tmps {
            let _ = try_sweep_stale_tmp(&path);
        }
        for path in aux_records {
            let _ = try_sweep_stale_record(&path);
        }
    }
    view
}

pub(crate) enum ProbeOutcome {
    Live(Option<RawRecord>),
    Stale,
    Gone,
}

pub(crate) fn read_dir_no_symlink(dir: &Path) -> io::Result<fs::ReadDir> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "not a directory",
        ));
    }
    fs::read_dir(dir)
}

fn read_record_with<T>(file: &mut File, parse: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    let mut stack = [0u8; 512];
    let n = file.read(&mut stack).unwrap_or(0);
    let parsed = if n < stack.len() {
        parse(&stack[..n])
    } else {
        let mut buf = Vec::with_capacity(1024);
        buf.extend_from_slice(&stack[..n]);
        let _ = file.read_to_end(&mut buf);
        parse(&buf)
    };
    parsed.or_else(|| {
        // Retry once in case an in-place state rewrite was mid-flight.
        std::thread::sleep(Duration::from_millis(1));
        if file.seek(SeekFrom::Start(0)).is_err() {
            return None;
        }
        let mut retry = [0u8; 512];
        let n = file.read(&mut retry).unwrap_or(0);
        if n < retry.len() {
            parse(&retry[..n])
        } else {
            let mut buf = Vec::with_capacity(1024);
            buf.extend_from_slice(&retry[..n]);
            if file.read_to_end(&mut buf).is_ok() {
                parse(&buf)
            } else {
                None
            }
        }
    })
}

fn open_regular_no_symlink(path: &Path) -> Option<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(file)
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        File::open(path).ok()
    }
}

enum LockProbe {
    Live,
    Stale,
    Gone,
}

fn probe_live_lock_only(path: &Path) -> LockProbe {
    let Some(file) = open_regular_no_symlink(path) else {
        return LockProbe::Gone;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            LockProbe::Stale
        }
        Err(TryLockError::WouldBlock) => LockProbe::Live,
        Err(TryLockError::Error(_)) => LockProbe::Gone,
    }
}

fn probe_queue_record(path: &Path) -> QueueProbeOutcome {
    let Some(mut file) = open_regular_no_symlink(path) else {
        return QueueProbeOutcome::Gone;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            QueueProbeOutcome::Stale
        }
        Err(TryLockError::WouldBlock) => {
            QueueProbeOutcome::Live(read_record_with(&mut file, parse_queue_record))
        }
        Err(TryLockError::Error(_)) => QueueProbeOutcome::Gone,
    }
}

/// Probe one record file non-destructively using `LOCK_SH | LOCK_NB`.
///
/// Because every visible `.json` file is locked with `LOCK_EX` BEFORE being
/// renamed into place and unlinked BEFORE its lock is released, a successful
/// `try_lock_shared()` proves the creating process has crashed or exited.
pub(crate) fn probe_record_file(path: &Path) -> ProbeOutcome {
    let Some(mut file) = open_regular_no_symlink(path) else {
        return ProbeOutcome::Gone;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            ProbeOutcome::Stale
        }
        Err(TryLockError::WouldBlock) => {
            ProbeOutcome::Live(read_record_with(&mut file, RawRecord::parse))
        }
        Err(TryLockError::Error(_)) => ProbeOutcome::Gone,
    }
}

pub(crate) fn try_sweep_stale_record(path: &Path) -> io::Result<bool> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let Ok(file) = File::open(path) else {
        return Ok(false);
    };
    match file.try_lock() {
        Ok(()) => {
            let removed = match fs::remove_file(path) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => {
                    let _ = file.unlock();
                    return Err(e);
                }
            };
            let _ = file.unlock();
            Ok(removed)
        }
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(_)) => Ok(false),
    }
}

pub(crate) fn try_sweep_stale_tmp(path: &Path) -> io::Result<bool> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let old_enough = meta
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_some_and(|age| age >= STALE_TMP_AGE);
    if !old_enough {
        return Ok(false);
    }
    try_sweep_stale_record(path)
}

/// Sweep unlocked dead-process records from `<store_root>/budget/`.
pub(crate) fn sweep_stale_dir(store_root: &Path) -> io::Result<usize> {
    let dir = store_root.join(BUDGET_DIR);
    let entries = match read_dir_no_symlink(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut swept = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if (name_str.ends_with(".json") && try_sweep_stale_record(&path)?)
            || (name_str.starts_with(".tmp.") && try_sweep_stale_tmp(&path)?)
        {
            swept += 1;
        }
    }
    Ok(swept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_store::Store;
    use std::num::NonZeroUsize;
    use std::sync::{Arc, Mutex};

    #[test]
    fn slots_are_shared_but_nested_pools_and_hits_are_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = |name: &str| {
            Store::open_split(tmp.path().join("store"), tmp.path().join(name))
                .unwrap()
                .lock()
                .unwrap()
        };
        let a = guard("a");
        let b = guard("b");
        let limit = NonZeroUsize::new(2);
        let first = Pool::Action.acquire(&a, limit, || false).unwrap();
        let _second = Pool::Action.acquire(&b, limit, || false).unwrap();
        let _compiler = Pool::Rustc
            .acquire(&b, NonZeroUsize::new(1), || false)
            .unwrap();
        assert!(Pool::Action.acquire(&b, None, || true).unwrap().is_none());
        let attempts = std::cell::Cell::new(0);
        let wait = Pool::Action.acquire(&b, limit, || {
            attempts.set(attempts.get() + 1);
            attempts.get() > 2
        });
        assert!(matches!(wait, Err(e) if e.kind() == io::ErrorKind::Interrupted));
        drop(first);
        let _next = Pool::Action.acquire(&b, limit, || false).unwrap();
    }

    #[test]
    fn unbudgeted_runs_create_no_budget_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_split(tmp.path().join("store"), tmp.path().join("a")).unwrap();
        let guard = store.lock().unwrap();
        assert!(Pool::Action
            .acquire(&guard, None, || false)
            .unwrap()
            .is_none());
        assert!(Pool::Rustc
            .acquire(&guard, None, || false)
            .unwrap()
            .is_none());
        assert!(!store.store_root().join(BUDGET_DIR).exists());
    }

    #[test]
    fn fifo_fairness_orders_contended_waiters() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let guard = |name: &str| {
            Store::open_split(&store_dir, tmp.path().join(name))
                .unwrap()
                .lock()
                .unwrap()
        };
        let holder_guard = guard("holder");
        let limit = NonZeroUsize::new(1);
        let holder = Pool::Action
            .acquire(&holder_guard, limit, || false)
            .unwrap();

        let order = Arc::new(Mutex::new(Vec::<usize>::new()));
        let mut handles = Vec::new();
        for idx in 1..=3 {
            let g = guard(&format!("w{idx}"));
            let order = Arc::clone(&order);
            let sd = store_dir.clone();
            handles.push(std::thread::spawn(move || {
                let permit = Pool::Action.acquire(&g, limit, || false).unwrap();
                order.lock().unwrap().push(idx);
                std::thread::sleep(Duration::from_millis(25));
                drop(permit);
            }));
            // Wait until this waiter is registered in the queue before spawning the next.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let snap = resources::inspect(&sd, &tmp.path().join("holder"), true, Some(1));
                if snap.waiters.len() >= idx {
                    break;
                }
                assert!(Instant::now() < deadline, "waiter {idx} did not register");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        drop(holder);
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn stale_dead_records_are_detected_and_swept_automatically() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let local_dir = tmp.path().join("ws");
        let store = Store::open_split(&store_dir, &local_dir).unwrap();
        let guard = store.lock().unwrap();

        // Simulate a crashed process that died without unlinking its record:
        // the file exists, has valid JSON, and holds NO flock.
        let bdir = store.store_root().join(BUDGET_DIR);
        fs::create_dir_all(&bdir).unwrap();
        let stale_path = bdir.join("action-00000000000000000001-999999-1.json");
        let fake = RawRecord {
            pool: Pool::Action,
            state: RawState::Waiting,
            slot: None,
            limit: 1,
            pid: 999_999,
            workspace: "deadbeefcafe".into(),
            queued_ms: 1,
            acquired_ms: None,
            queued_ns: 1,
            seq: 1,
            throttle: None,
        };
        fs::write(&stale_path, fake.encode_padded()).unwrap();

        // Read-only inspect reports the stale record without deleting it.
        let before = resources::inspect(store.store_root(), &local_dir, true, Some(1));
        assert_eq!(before.recovery.stale_records, 1);
        assert!(before.waiters.is_empty());
        assert!(stale_path.exists());

        // Acquiring a permit sweeps the dead record automatically and succeeds
        // without being blocked by the dead waiter's earlier timestamp.
        let permit = Pool::Action
            .acquire(&guard, NonZeroUsize::new(1), || false)
            .unwrap();
        assert!(
            !stale_path.exists(),
            "stale record should be swept on acquire"
        );
        drop(permit);

        let after = resources::inspect(store.store_root(), &local_dir, true, Some(1));
        assert_eq!(after.recovery.stale_records, 0);
        assert!(after.active_jobs.is_empty());
        assert!(after.waiters.is_empty());
    }

    #[test]
    fn pressure_throttling_caps_concurrency_to_one_slot_without_deadlocking() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let a = Store::open_split(&store_dir, tmp.path().join("a"))
            .unwrap()
            .lock()
            .unwrap();
        let b = Store::open_split(&store_dir, tmp.path().join("b"))
            .unwrap()
            .lock()
            .unwrap();

        // Under critical memory pressure with limit=2, first worker takes slot 0.
        let first = Pool::Action
            .acquire_with_probe(&a, 2, "ws-a", || false, || Some("memory_pressure"))
            .unwrap();
        assert!(first.is_some());

        // Second worker under the same pressure must NOT take slot 1; it waits
        // until cancelled (reporting throttle) and releases cleanly.
        let attempts = std::cell::Cell::new(0);
        let second = Pool::Action.acquire_with_probe(
            &b,
            2,
            "ws-b",
            || {
                attempts.set(attempts.get() + 1);
                attempts.get() > 3
            },
            || Some("memory_pressure"),
        );
        assert!(matches!(second, Err(e) if e.kind() == io::ErrorKind::Interrupted));

        // Once pressure clears, second worker immediately acquires slot 1.
        let unthrottled = Pool::Action
            .acquire_with_probe(&b, 2, "ws-b", || false, || None)
            .unwrap();
        assert!(unthrottled.is_some());
        drop(unthrottled);
        drop(first);
    }

    #[test]
    fn records_contain_no_paths_or_command_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_ws = tmp.path().join("super-secret-client-repo");
        let store = Store::open_split(tmp.path().join("store"), &secret_ws).unwrap();
        let guard = store.lock().unwrap();
        let permit = Pool::Action
            .acquire(&guard, NonZeroUsize::new(1), || false)
            .unwrap();
        let bdir = store.store_root().join(BUDGET_DIR);
        let mut count = 0;
        for entry in fs::read_dir(&bdir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                count += 1;
                let text = fs::read_to_string(&path).unwrap();
                assert!(!text.contains("super-secret-client-repo"), "{text}");
                assert!(!text.contains(tmp.path().to_str().unwrap()), "{text}");
            }
        }
        assert_eq!(count, 1);
        drop(permit);
    }

    #[test]
    fn fifo_fairness_holds_across_actions_longer_than_stall_window() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let guard = |name: &str| {
            Store::open_split(&store_dir, tmp.path().join(name))
                .unwrap()
                .lock()
                .unwrap()
        };
        let holder_guard = guard("holder");
        let limit = NonZeroUsize::new(1);
        let holder = Pool::Action
            .acquire(&holder_guard, limit, || false)
            .unwrap();

        let order = Arc::new(Mutex::new(Vec::<usize>::new()));
        let mut handles = Vec::new();
        for idx in 1..=5 {
            let g = guard(&format!("w{idx}"));
            let order = Arc::clone(&order);
            let sd = store_dir.clone();
            handles.push(std::thread::spawn(move || {
                let permit = Pool::Action.acquire(&g, limit, || false).unwrap();
                order.lock().unwrap().push(idx);
                std::thread::sleep(Duration::from_millis(25));
                drop(permit);
            }));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let snap = resources::inspect(&sd, &tmp.path().join("holder"), true, Some(1));
                if snap.waiters.len() >= idx {
                    break;
                }
                assert!(Instant::now() < deadline, "waiter {idx} did not register");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        // Hold slot 0 well past STALL_FALLBACK_WINDOW (120ms): waiters must
        // keep strict FIFO order instead of triggering a stall-fallback rush.
        std::thread::sleep(STALL_FALLBACK_WINDOW + Duration::from_millis(120));
        drop(holder);

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn multi_slot_handoff_admits_waiters_in_parallel_after_contention() {
        // Waiters admitted through the stall fallback always take at least its
        // window. A busy machine can delay one attempt, but not every attempt.
        let mut attempts = Vec::new();
        for _ in 0..5 {
            attempts.push(slowest_of_four_handoffs());
            if attempts.last() < Some(&STALL_FALLBACK_WINDOW) {
                return;
            }
        }
        panic!("multi-slot parallel handoff too slow: {attempts:?}");
    }

    fn slowest_of_four_handoffs() -> Duration {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let guard = |name: &str| {
            Store::open_split(&store_dir, tmp.path().join(name))
                .unwrap()
                .lock()
                .unwrap()
        };
        let limit = NonZeroUsize::new(4);
        let holders: Vec<_> = (0..4)
            .map(|i| {
                let g = guard(&format!("h{i}"));
                let p = Pool::Action.acquire(&g, limit, || false).unwrap();
                (g, p)
            })
            .collect();

        let (send, receive) = std::sync::mpsc::channel();
        let mut handles = Vec::new();
        for i in 0..4 {
            let g = guard(&format!("w{i}"));
            let send = send.clone();
            handles.push(std::thread::spawn(move || {
                let permit = Pool::Action.acquire(&g, limit, || false).unwrap();
                send.send((Instant::now(), permit)).unwrap();
            }));
        }
        drop(send);

        // Wait until all 4 waiters are registered and contended.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = resources::inspect(&store_dir, &tmp.path().join("h0"), true, Some(4));
            if snap.waiters.len() == 4 {
                break;
            }
            assert!(Instant::now() < deadline, "waiters did not register");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(30));

        let released_at = Instant::now();
        drop(holders);

        // Hold every grant until all four arrive. A regression that admits
        // fewer waiters must fail the test instead of hanging at a barrier.
        let grants: Vec<_> = (0..4)
            .map(|_| receive.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        grants
            .iter()
            .map(|(t, _)| t.saturating_duration_since(released_at))
            .max()
            .unwrap()
    }

    #[test]
    fn stalled_head_waiter_falls_back_when_slot_is_unoccupied() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let g = Store::open_split(&store_dir, tmp.path().join("w"))
            .unwrap()
            .lock()
            .unwrap();
        let bdir = store_dir.join(BUDGET_DIR);

        // Create a live locked waiting LeaseFile with an earlier timestamp that
        // never polls (simulating a SIGSTOPped head waiter) while slot 0 is free.
        let _stalled = LeaseFile::create(&bdir, Pool::Action, 1, "stalled-ws").unwrap();
        std::thread::sleep(Duration::from_millis(2));

        let started = Instant::now();
        let permit = Pool::Action
            .acquire(&g, NonZeroUsize::new(1), || false)
            .unwrap();
        let elapsed = started.elapsed();
        assert!(permit.is_some());
        assert!(
            elapsed >= STALL_FALLBACK_WINDOW.saturating_sub(Duration::from_millis(15)),
            "should wait for stall fallback window before bypassing head: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "stall fallback took too long: {elapsed:?}"
        );
        drop(permit);
    }

    #[test]
    fn fast_queue_record_parser_matches_encoded_and_legacy_json() {
        let waiting = RawRecord {
            pool: Pool::Action,
            state: RawState::Waiting,
            slot: None,
            limit: 4,
            pid: 4242,
            workspace: "abcdef012345".into(),
            queued_ms: 1_700_000_000_000,
            acquired_ms: None,
            queued_ns: 1_700_000_000_000_123_456,
            seq: 7,
            throttle: Some("memory_pressure".into()),
        };
        let active = RawRecord {
            state: RawState::Active,
            slot: Some(3),
            acquired_ms: Some(1_700_000_000_050),
            throttle: None,
            ..waiting.clone()
        };
        for rec in [&waiting, &active] {
            let encoded = rec.encode_padded();
            let parsed_raw = RawRecord::parse(&encoded).expect("valid JSON");
            assert_eq!(&parsed_raw, rec);
            let parsed_fast = parse_queue_record_fast(&encoded).expect("fast parse");
            assert_eq!(parsed_fast.state, rec.state);
            assert_eq!(parsed_fast.slot, rec.slot);
            assert_eq!(parsed_fast.limit, rec.limit);
            assert_eq!(parsed_fast.pid, rec.pid);
            assert_eq!(parsed_fast.queued_ns, rec.queued_ns);
            assert_eq!(parsed_fast.seq, rec.seq);
        }

        // Legacy serde_json::json! alphabetical key ordering also parses on the fast path.
        let legacy = serde_json::json!({
            "acquired_ms": 1234u64,
            "limit": 8usize,
            "pid": 99u32,
            "pool": "rustc",
            "queued_ms": 1200u64,
            "queued_ns": 1_200_000_000u64,
            "seq": 2u64,
            "slot": 5usize,
            "state": "active",
            "throttle": Value::Null,
            "v": 1u32,
            "workspace": "001122334455",
        })
        .to_string();
        let q = parse_queue_record_fast(legacy.as_bytes()).expect("legacy fast parse");
        assert_eq!(q.state, RawState::Active);
        assert_eq!(q.slot, Some(5));
        assert_eq!(q.limit, 8);
        assert_eq!(q.pid, 99);
        assert_eq!(q.queued_ns, 1_200_000_000);
        assert_eq!(q.seq, 2);
    }

    #[test]
    fn active_filename_tags_and_local_workspace_gate_bound_budget_files() {
        assert_eq!(
            parse_active_filename("action-a3-00000000000000001234-42-9.json", "action-"),
            Some((3, 1234, 42, 9))
        );
        assert_eq!(
            parse_active_filename("action-00000000000000001234-42-9.json", "action-"),
            None
        );

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let ws_dir = tmp.path().join("single-ws");
        let limit = NonZeroUsize::new(2).unwrap();
        let store = Store::open_split(&store_dir, &ws_dir).unwrap();
        let guard = store.lock().unwrap();

        let max_budget_files = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let g = guard.clone();
            let sd = store_dir.clone();
            let max_files = Arc::clone(&max_budget_files);
            let done = Arc::clone(&completed);
            handles.push(std::thread::spawn(move || {
                let permit = Pool::Action.acquire(&g, Some(limit), || false).unwrap();
                assert!(permit.is_some());
                let bdir = sd.join(BUDGET_DIR);
                if let Ok(entries) = fs::read_dir(&bdir) {
                    let json_count = entries
                        .flatten()
                        .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".json")))
                        .count();
                    max_files.fetch_max(json_count, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(15));
                drop(permit);
                done.fetch_add(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(completed.load(Ordering::SeqCst), 8);
        assert!(
            max_budget_files.load(Ordering::SeqCst) <= 2,
            "single workspace should not create more than `limit` concurrent budget files, saw {}",
            max_budget_files.load(Ordering::SeqCst)
        );
        let snap = resources::inspect(&store_dir, &ws_dir, true, Some(2));
        assert!(snap.active_jobs.is_empty());
        assert!(snap.waiters.is_empty());
        assert_eq!(snap.recovery.stale_records, 0);
    }

    #[test]
    fn waiting_filename_parser_handles_limit_tagged_and_legacy_formats() {
        assert_eq!(
            parse_waiting_filename("action-l4-00000000000000001234-42-9.json", "action-"),
            Some((Some(4), (1234, 42, 9)))
        );
        assert_eq!(
            parse_waiting_filename("action-00000000000000001234-42-9.json", "action-"),
            Some((None, (1234, 42, 9)))
        );
        assert_eq!(
            parse_waiting_filename("action-a0-00000000000000001234-42-9.json", "action-"),
            None
        );
        assert_eq!(
            parse_waiting_filename("rustc-l2-00000000000000009999-7-3.json", "action-"),
            None
        );
    }
}
