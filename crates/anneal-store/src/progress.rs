//! Progressive empirical action-family evidence and automatic demotion on
//! conflict for [`ActionCache`].
//!
//! This module tracks family-level empirical evidence accumulated across
//! successful cold-replicated validations, distinct input keys, elapsed time,
//! and distinct machines, alongside verified regressions.
//!
//! ## Scope & Non-goals
//!
//! Progressive family evidence is strictly **observational telemetry**:
//!
//! - It **never** alters exact-key validation (`ActionCache::is_validated`).
//! - It **never** elevates a new or unvalidated key to `Assurance::Validated`
//!   or modifies cache admission decisions.
//! - It **never** creates cache hits or writes active action-cache entries.
//! - Multi-machine summary import **never** writes local quarantine or
//!   exact-validation records.
//!
//! ## On-disk layout
//!
//! Family evidence lives under `<actions>/progress/<2-hex>/<62-hex>` in the
//! self-verifying, versioned `anneal-progress-v1` text format. Because
//! `progress` is not a two-character hex shard directory,
//! `ActionCache::list_entries`, `ActionCache::lookup`, `Store::stats`, local
//! GC, and retention never treat progress files as active cache entries.
//!
//! ## Invariants
//!
//! - **Evidence-backed writes:** `ActionCache::record_progress` requires
//!   `replicates >= 2`, a non-quarantined key, and an intact local
//!   `anneal-assurance-v1` validation file attesting at least `replicates`
//!   cold runs. `ActionCache::record_regression` requires a verified local
//!   `QuarantineRecord` whose `existing` and `conflicting` results diverge
//!   under [`detect_conflict`].
//! - **Automatic demotion on conflict:** any recorded regression (or active
//!   verified family quarantine marker) permanently demotes `Progress::stage()`
//!   to `"regressed"` for that family digest.
//! - **Privacy-safe host identity:** host identity is derived from stable
//!   platform signals (OS machine UUID / `gethostuuid` and hostname) passed
//!   through a domain-separated SHA-256 hash; raw hostnames, paths, and OS
//!   machine IDs are never written to disk or exported.
//! - **Bounded, crash-safe, symlink-hardened storage:** tracked sets are
//!   strictly bounded (`MAX_TRACKED_KEYS`, `MAX_TRACKED_MACHINES`,
//!   `MAX_TRACKED_REGRESSIONS`, `MAX_RECORD_BYTES`); writes serialize per
//!   family shard (`lock_shard`), refuse symlinks, and publish via `create_new`
//!   temp file + atomic rename; reads open with `O_NOFOLLOW | O_NONBLOCK` and
//!   degrade safely on corruption.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anneal_core::{Digest, DigestHasher};

use crate::action_cache::detect_conflict;
use crate::records::{ensure_real_dir, is_real_dir, read_regular_file_limited};
use crate::ActionCache;

const PROGRESS_SUBDIR: &str = "progress";
const ASSURANCE_SUBDIR: &str = "assurance";
const FAMILY_QUARANTINE_SUBDIR: &str = "families";

/// On-disk and wire format header for progressive family evidence.
pub const PROGRESS_FORMAT: &str = "anneal-progress-v1";
const SUMMARY_DIGEST_DOMAIN: &[u8] = b"anneal-progress-digest-v1\0";
const HOST_ID_DOMAIN: &[u8] = b"anneal-progress-host-v1\0";

/// Minimum cold replicates required per validation observation.
pub const MIN_REPLICATES: u32 = 2;
/// Minimum distinct validated keys required for the `"repeated"` stage.
pub const REPEATED_MIN_KEYS: u64 = 3;
/// Minimum validations required for the `"repeated"` stage.
pub const REPEATED_MIN_VALIDATIONS: u64 = 3;
/// Minimum cumulative replicates required for the `"repeated"` stage.
pub const REPEATED_MIN_REPLICATES: u64 = 6;
/// Minimum distinct validated keys required for the `"sustained"` stage.
pub const SUSTAINED_MIN_KEYS: u64 = 5;
/// Minimum validations required for the `"sustained"` stage.
pub const SUSTAINED_MIN_VALIDATIONS: u64 = 5;
/// Minimum cumulative replicates required for the `"sustained"` stage.
pub const SUSTAINED_MIN_REPLICATES: u64 = 10;
/// Minimum wall-clock span (`last_seen - first_seen`) required for `"sustained"` (24h).
pub const SUSTAINED_MIN_SPAN_SECS: u64 = 24 * 60 * 60;
/// Minimum distinct machines required for the `"corroborated"` stage.
pub const CORROBORATED_MIN_MACHINES: u64 = 2;

/// Upper bound on distinct validated key digests retained per action family.
pub const MAX_TRACKED_KEYS: usize = 256;
/// Upper bound on distinct hashed machine identities retained per action family.
pub const MAX_TRACKED_MACHINES: usize = 64;
/// Upper bound on distinct regressed key digests retained per action family.
pub const MAX_TRACKED_REGRESSIONS: usize = 64;
/// Maximum byte length of a single `anneal-progress-v1` record or summary.
pub const MAX_RECORD_BYTES: u64 = 128 * 1024;

const MAX_VALIDATION_READ_BYTES: u64 = 16 * 1024 * 1024;
#[cfg(target_os = "linux")]
const MAX_HOST_FILE_BYTES: u64 = 256;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static LOCAL_HOST_ID: OnceLock<Digest> = OnceLock::new();

/// Aggregate progressive empirical evidence for one action family.
///
/// Counts summarize verified observations accumulated over time, input key
/// changes, and distinct hashed hosts. Family progress is purely observational
/// and never alters exact-key validation or cache admission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Count of distinct action input keys validated in this family (bounded by
    /// [`MAX_TRACKED_KEYS`]).
    pub distinct_keys: u64,
    /// Total successful cold-replicated validations recorded across machines.
    pub validations: u64,
    /// Cumulative cold replicates attested across all recorded validations.
    pub replicates: u64,
    /// Count of distinct privacy-safe hashed machines contributing validations
    /// (bounded by [`MAX_TRACKED_MACHINES`]).
    pub machines: u64,
    /// Count of distinct verified regressions recorded for this family (or at
    /// least `1` when the family has a verified family-quarantine marker).
    pub regressions: u64,
    /// Earliest Unix epoch timestamp (seconds) observed for this family, or `0`
    /// if unobserved.
    pub first_seen: u64,
    /// Latest Unix epoch timestamp (seconds) observed for this family, or `0`
    /// if unobserved.
    pub last_seen: u64,
}

impl Progress {
    /// Elapsed wall-clock seconds between `first_seen` and `last_seen`.
    ///
    /// Returns `0` when `first_seen == 0` (unset) or `last_seen < first_seen`.
    pub fn time_span_secs(&self) -> u64 {
        if self.first_seen == 0 || self.last_seen < self.first_seen {
            0
        } else {
            self.last_seen - self.first_seen
        }
    }

    /// Classify the family's empirical progression stage.
    ///
    /// Returns one of:
    /// - `"regressed"` — at least one verified conflict (`regressions > 0`);
    ///   always overrides every positive stage.
    /// - `"unverified"` — no verified cold-replicated validation recorded.
    /// - `"observed"` — at least one cold-replicated validation (`>= 2` replicates).
    /// - `"repeated"` — survived multiple input key changes (`>= 3` keys,
    ///   `>= 3` validations, `>= 6` replicates).
    /// - `"sustained"` — repeated across input changes and time (`>= 5` keys,
    ///   `>= 5` validations, `>= 10` replicates, `>= 24h` span).
    /// - `"corroborated"` — sustained across multiple distinct machines
    ///   (`>= 2` machines in addition to all `"sustained"` criteria).
    pub fn stage(&self) -> &'static str {
        if self.regressions > 0 {
            return "regressed";
        }
        if self.validations == 0
            || self.distinct_keys == 0
            || self.replicates < u64::from(MIN_REPLICATES)
        {
            return "unverified";
        }
        let repeated = self.distinct_keys >= REPEATED_MIN_KEYS
            && self.validations >= REPEATED_MIN_VALIDATIONS
            && self.replicates >= REPEATED_MIN_REPLICATES;
        let sustained = repeated
            && self.distinct_keys >= SUSTAINED_MIN_KEYS
            && self.validations >= SUSTAINED_MIN_VALIDATIONS
            && self.replicates >= SUSTAINED_MIN_REPLICATES
            && self.time_span_secs() >= SUSTAINED_MIN_SPAN_SECS;
        if sustained && self.machines >= CORROBORATED_MIN_MACHINES {
            "corroborated"
        } else if sustained {
            "sustained"
        } else if repeated {
            "repeated"
        } else {
            "observed"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MachineStats {
    validations: u64,
    replicates: u64,
    first_seen: u64,
    last_seen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProgressRecord {
    family: Digest,
    first_seen: u64,
    last_seen: u64,
    keys: BTreeSet<Digest>,
    machines: BTreeMap<Digest, MachineStats>,
    regressions: BTreeMap<Digest, u64>,
}

impl ProgressRecord {
    fn empty(family: Digest) -> Self {
        Self {
            family,
            first_seen: 0,
            last_seen: 0,
            keys: BTreeSet::new(),
            machines: BTreeMap::new(),
            regressions: BTreeMap::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.machines.is_empty() && self.regressions.is_empty()
    }

    fn record_validation(&mut self, key: Digest, host_id: Digest, replicates: u32, now: u64) {
        let ts = now.max(1);
        self.keys.insert(key);
        enforce_set_bound(&mut self.keys, MAX_TRACKED_KEYS);

        let reps = u64::from(replicates);
        match self.machines.get_mut(&host_id) {
            Some(stats) => {
                stats.validations = stats.validations.saturating_add(1);
                stats.replicates = stats.replicates.saturating_add(reps);
                stats.first_seen = min_nonzero(stats.first_seen, ts);
                stats.last_seen = stats.last_seen.max(ts);
            }
            None => {
                self.machines.insert(
                    host_id,
                    MachineStats {
                        validations: 1,
                        replicates: reps,
                        first_seen: ts,
                        last_seen: ts,
                    },
                );
                enforce_map_bound(&mut self.machines, MAX_TRACKED_MACHINES);
            }
        }
        self.note_timestamp(ts);
    }

    /// Returns `true` if the record changed.
    fn record_regression(&mut self, key: Digest, detected_at: u64) -> bool {
        let ts = detected_at.max(1);
        let mut changed = false;
        match self.regressions.get_mut(&key) {
            Some(existing_ts) => {
                let updated = min_nonzero(*existing_ts, ts);
                if updated != *existing_ts {
                    *existing_ts = updated;
                    changed = true;
                }
            }
            None => {
                self.regressions.insert(key, ts);
                enforce_map_bound(&mut self.regressions, MAX_TRACKED_REGRESSIONS);
                changed = true;
            }
        }
        let prev_first = self.first_seen;
        let prev_last = self.last_seen;
        self.note_timestamp(ts);
        changed || self.first_seen != prev_first || self.last_seen != prev_last
    }

    fn merge(&self, other: &Self) -> io::Result<Self> {
        if self.family != other.family {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot merge progress summaries for different families ({} vs {})",
                    self.family, other.family
                ),
            ));
        }

        let mut merged = Self::empty(self.family);

        for &k in self.keys.iter().chain(other.keys.iter()) {
            merged.keys.insert(k);
        }
        enforce_set_bound(&mut merged.keys, MAX_TRACKED_KEYS);

        for (&machine_id, &stats) in self.machines.iter().chain(other.machines.iter()) {
            merged
                .machines
                .entry(machine_id)
                .and_modify(|existing| {
                    existing.validations = existing.validations.max(stats.validations);
                    existing.replicates = existing.replicates.max(stats.replicates);
                    existing.first_seen = min_nonzero(existing.first_seen, stats.first_seen);
                    existing.last_seen = existing.last_seen.max(stats.last_seen);
                })
                .or_insert(stats);
        }
        enforce_map_bound(&mut merged.machines, MAX_TRACKED_MACHINES);

        for (&key, &ts) in self.regressions.iter().chain(other.regressions.iter()) {
            merged
                .regressions
                .entry(key)
                .and_modify(|existing| *existing = min_nonzero(*existing, ts))
                .or_insert(ts);
        }
        enforce_map_bound(&mut merged.regressions, MAX_TRACKED_REGRESSIONS);

        merged.first_seen = min_nonzero(self.first_seen, other.first_seen);
        merged.last_seen = self.last_seen.max(other.last_seen);
        for stats in self.machines.values().chain(other.machines.values()) {
            merged.note_timestamp(stats.first_seen);
            merged.note_timestamp(stats.last_seen);
        }
        for &ts in self.regressions.values().chain(other.regressions.values()) {
            merged.note_timestamp(ts);
        }

        Ok(merged)
    }

    fn note_timestamp(&mut self, ts: u64) {
        if ts == 0 {
            return;
        }
        self.first_seen = min_nonzero(self.first_seen, ts);
        self.last_seen = self.last_seen.max(ts);
    }

    fn to_progress(&self) -> Progress {
        let distinct_keys = self.keys.len() as u64;
        let machines = self.machines.len() as u64;
        let regressions = self.regressions.len() as u64;

        let mut raw_validations = 0u64;
        let mut raw_replicates = 0u64;
        for stats in self.machines.values() {
            raw_validations = raw_validations.saturating_add(stats.validations);
            raw_replicates = raw_replicates.saturating_add(stats.replicates);
        }

        // Preserve invariant validations >= distinct_keys and replicates >= 2 * validations
        // even if two independent workspaces on the same host are merged via G-Counter max.
        let validations = raw_validations.max(distinct_keys);
        let min_reps = validations.saturating_mul(u64::from(MIN_REPLICATES));
        let replicates = raw_replicates.max(min_reps);

        Progress {
            distinct_keys,
            validations,
            replicates,
            machines,
            regressions,
            first_seen: self.first_seen,
            last_seen: self.last_seen,
        }
    }
}

/// Portable, self-verifying, privacy-safe summary of one action family's
/// progressive empirical evidence for multi-machine export, merge, and import.
///
/// Merging two summaries for the same family is commutative, associative, and
/// idempotent (per-machine G-Counter max + bounded set union), so repeated or
/// reordered imports never double-count validations or drop regressions.
///
/// Summaries are **unsigned** observational telemetry: importing a summary
/// never modifies exact-key validation (`actions/assurance/`), quarantine
/// (`actions/quarantine/`), or cache admission. Only import summaries from
/// trusted peer machines or CI pipelines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressSummary {
    record: ProgressRecord,
}

impl ProgressSummary {
    /// The action family digest this summary describes.
    pub fn family(&self) -> Digest {
        self.record.family
    }

    /// Aggregate [`Progress`] view of this summary.
    pub fn progress(&self) -> Progress {
        self.record.to_progress()
    }

    /// Encode this summary in the canonical, self-verifying `anneal-progress-v1`
    /// text format.
    pub fn encode(&self) -> String {
        serialize_progress_record(&self.record)
    }

    /// Parse and verify an `anneal-progress-v1` summary string.
    ///
    /// Rejects wrong versions, oversized inputs, non-canonical hex, duplicate
    /// entries, bound violations, impossible replicate/timestamp invariants,
    /// and mismatched `summary_digest` checksums with `InvalidData`.
    pub fn decode(text: &str) -> io::Result<Self> {
        let record = parse_progress_record(text)?;
        Ok(Self { record })
    }

    /// Merge two summaries for the same action family without touching disk.
    ///
    /// Commutative, associative, and idempotent: repeated merges never
    /// double-count and regressions are monotonically preserved. Fails with
    /// `InvalidInput` if `self.family() != other.family()`.
    pub fn merge(&self, other: &Self) -> io::Result<Self> {
        Ok(Self {
            record: self.record.merge(&other.record)?,
        })
    }
}

/// Compute this machine's privacy-safe, stable, hashed host identity.
///
/// Combines platform OS/architecture, a stable OS machine identifier when
/// available (`/etc/machine-id` or `/var/lib/dbus/machine-id` on Linux;
/// `gethostuuid` hardware UUID on macOS), and the OS hostname, then hashes the
/// length-prefixed components with domain-separated SHA-256
/// (`anneal-progress-host-v1\0`). Raw hostnames and machine IDs are never
/// persisted or exported.
pub fn local_host_id() -> Digest {
    *LOCAL_HOST_ID.get_or_init(compute_local_host_id)
}

fn compute_local_host_id() -> Digest {
    let os_id = read_os_machine_id();
    let hostname = read_hostname();
    let root_dev = read_root_dev_fallback(os_id.is_none() && hostname.is_none());
    hash_host_identity_parts(
        std::env::consts::OS,
        std::env::consts::ARCH,
        os_id.as_deref(),
        hostname.as_deref(),
        root_dev,
    )
}

fn hash_host_identity_parts(
    os: &str,
    arch: &str,
    os_machine_id: Option<&[u8]>,
    hostname: Option<&str>,
    root_dev: Option<(u64, u64)>,
) -> Digest {
    let mut h = DigestHasher::new();
    h.update(HOST_ID_DOMAIN);
    update_len_prefixed(&mut h, os.as_bytes());
    update_len_prefixed(&mut h, arch.as_bytes());
    match os_machine_id.filter(|b| !b.is_empty()) {
        Some(id) => {
            h.update(&[1]);
            update_len_prefixed(&mut h, id);
        }
        None => h.update(&[0]),
    }
    match hostname.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => {
            h.update(&[1]);
            update_len_prefixed(&mut h, name.as_bytes());
        }
        None => h.update(&[0]),
    }
    match root_dev {
        Some((dev, ino)) => {
            h.update(&[1]);
            h.update(&dev.to_le_bytes());
            h.update(&ino.to_le_bytes());
        }
        None => h.update(&[0]),
    }
    h.finalize()
}

fn update_len_prefixed(h: &mut DigestHasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn read_os_machine_id() -> Option<Vec<u8>> {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn gethostuuid(id: *mut u8, wait: *const libc::timespec) -> libc::c_int;
        }
        let mut uuid = [0u8; 16];
        let wait = libc::timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        // SAFETY: `uuid` is a valid 16-byte buffer and `wait` is a valid timespec.
        let rc = unsafe { gethostuuid(uuid.as_mut_ptr(), &wait) };
        if rc == 0 && uuid.iter().any(|&b| b != 0) {
            return Some(uuid.to_vec());
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        for candidate in [
            Path::new("/etc/machine-id"),
            Path::new("/var/lib/dbus/machine-id"),
        ] {
            if let Ok(Some(text)) = read_regular_file_limited(candidate, MAX_HOST_FILE_BYTES) {
                let trimmed = text.trim();
                if !trimmed.is_empty() && !trimmed.bytes().all(|b| b == b'0') {
                    return Some(trimmed.as_bytes().to_vec());
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

fn read_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid for `buf.len()` bytes; we guarantee NUL termination below.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return None;
    }
    buf[buf.len() - 1] = 0;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..end]).ok()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

fn read_root_dev_fallback(needed: bool) -> Option<(u64, u64)> {
    if !needed {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata("/").ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

impl ActionCache {
    /// Record a successful exact cold-replicated validation for `family` on
    /// `key` with `replicates` (>= 2) independent cold executions.
    ///
    /// Must be called after `ActionCache::record_validation` succeeds:
    /// - Rejects `replicates < 2` with `InvalidInput`.
    /// - Rejects quarantined keys and keys without an intact local
    ///   `anneal-assurance-v1` validation file (or claiming more replicates
    ///   than the validation file attests) with `InvalidInput`.
    /// - Serializes per family shard (`lock_shard(family)`), refuses symlinks
    ///   with `InvalidData`, and publishes via `create_new` temp file + atomic
    ///   rename.
    /// - Never writes an active cache entry or changes exact validation / cache
    ///   admission.
    pub fn record_progress(
        &self,
        family: &Digest,
        key: &Digest,
        replicates: u32,
    ) -> io::Result<()> {
        if replicates < MIN_REPLICATES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "progress requires at least {MIN_REPLICATES} independent cold replicates (got {replicates})"
                ),
            ));
        }

        if self.is_quarantined(key)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot record progress for quarantined key {key}"),
            ));
        }

        if self.validated_result(key)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot record progress for key {key}: missing or invalid local validation evidence"
                ),
            ));
        }

        let attested_replicates = self.attested_validation_replicates(key)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot record progress for key {key}: missing or invalid local validation evidence"
                ),
            )
        })?;
        if replicates > attested_replicates {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot record progress for key {key}: claimed replicates ({replicates}) exceeds attested validation evidence ({attested_replicates})"
                ),
            ));
        }

        let host_id = local_host_id();
        let now = unix_now_secs().max(1);

        let _lock = self.lock_shard(family)?;

        // Re-check lock-free quarantine after acquiring the family shard lock.
        if self.is_quarantined(key)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot record progress for quarantined key {key}"),
            ));
        }

        let (progress_dir, shard_dir, record_path) = self.progress_paths(family);
        ensure_real_dir(&progress_dir)?;
        ensure_real_dir(&shard_dir)?;
        ensure_absent_or_regular_file(&record_path)?;

        let mut record = self
            .read_progress_record_at(family, &record_path)?
            .unwrap_or_else(|| ProgressRecord::empty(*family));
        record.record_validation(*key, host_id, replicates, now);

        write_progress_record_atomic(&shard_dir, &record_path, &record, "action-progress")
    }

    /// Record a verified conflict regression for `family` triggered by `key`,
    /// automatically and permanently demoting `family` to `"regressed"`.
    ///
    /// Requires a verified local [`QuarantineRecord`](crate::QuarantineRecord)
    /// for `key` whose `existing` and `conflicting` results diverge under
    /// [`detect_conflict`]. Returns `InvalidInput` if `key` has no local
    /// quarantine record and `InvalidData` if the quarantine record is corrupt
    /// or lacks conflict evidence.
    ///
    /// Idempotent for repeated calls on the same `(family, key)` pair.
    pub fn record_regression(&self, family: &Digest, key: &Digest) -> io::Result<()> {
        let Some(qrecord) = self.quarantine_record(key)? else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot record regression for key {key}: missing local quarantine evidence"
                ),
            ));
        };
        if qrecord.key != *key || detect_conflict(&qrecord.existing, &qrecord.conflicting).is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("quarantine record for key {key} lacks valid conflict evidence"),
            ));
        }

        let detected_at = if qrecord.detected_at_unix_secs > 0 {
            qrecord.detected_at_unix_secs
        } else {
            unix_now_secs().max(1)
        };

        let _lock = self.lock_shard(family)?;

        let (progress_dir, shard_dir, record_path) = self.progress_paths(family);
        ensure_real_dir(&progress_dir)?;
        ensure_real_dir(&shard_dir)?;
        ensure_absent_or_regular_file(&record_path)?;

        let mut record = self
            .read_progress_record_at(family, &record_path)?
            .unwrap_or_else(|| ProgressRecord::empty(*family));
        let had_file = fs::symlink_metadata(&record_path).is_ok();
        let changed = record.record_regression(*key, detected_at);
        if had_file && !changed {
            return Ok(());
        }

        write_progress_record_atomic(
            &shard_dir,
            &record_path,
            &record,
            "action-progress-regression",
        )
    }

    /// Load the current progressive empirical [`Progress`] for `family`.
    ///
    /// Lock-free and read-only (never creates directories on disk). Missing,
    /// corrupt, truncated, wrong-version, wrong-family, non-regular, or
    /// symlinked progress files never follow symlinks and degrade safely to
    /// [`Progress::default`].
    ///
    /// Double-checks `ActionCache::family_quarantined(family)` before and after
    /// reading so any verified family quarantine marker guarantees
    /// `regressions >= 1` and `stage() == "regressed"`.
    pub fn progress(&self, family: &Digest) -> io::Result<Progress> {
        let fam_quarantined_before = self.family_quarantined(family)?;

        let (progress_dir, shard_dir, record_path) = self.progress_paths(family);
        let mut progress = if is_real_dir(&progress_dir)? && is_real_dir(&shard_dir)? {
            self.read_progress_record_at(family, &record_path)?
                .map(|r| r.to_progress())
                .unwrap_or_default()
        } else {
            Progress::default()
        };

        let fam_quarantined_after = self.family_quarantined(family)?;
        if fam_quarantined_before || fam_quarantined_after {
            progress.regressions = progress.regressions.max(1);
        }

        Ok(progress)
    }

    /// Export a portable, privacy-safe [`ProgressSummary`] for `family` (or
    /// `None` if no progress or verified family quarantine exists).
    ///
    /// If `family` has a verified family-quarantine marker on disk whose
    /// triggering key was not yet recorded via `record_regression`, the
    /// exported summary includes that regression so multi-machine exports
    /// cannot hide local family demotion.
    pub fn export_progress(&self, family: &Digest) -> io::Result<Option<ProgressSummary>> {
        let (progress_dir, shard_dir, record_path) = self.progress_paths(family);
        let mut record = if is_real_dir(&progress_dir)? && is_real_dir(&shard_dir)? {
            self.read_progress_record_at(family, &record_path)?
                .unwrap_or_else(|| ProgressRecord::empty(*family))
        } else {
            ProgressRecord::empty(*family)
        };

        if self.family_quarantined(family)? {
            if let Some((trigger_key, detected_at)) =
                self.verified_family_quarantine_trigger(family)?
            {
                record.record_regression(trigger_key, detected_at);
            }
        }

        if record.is_empty() {
            return Ok(None);
        }
        Ok(Some(ProgressSummary { record }))
    }

    /// Safely merge a [`ProgressSummary`] from a peer machine or backup into
    /// this cache's progressive family evidence and return the resulting
    /// [`Progress`].
    ///
    /// Merge is commutative, associative, and idempotent (per-machine G-Counter
    /// max + bounded set union), serialized under `lock_shard(&summary.family())`,
    /// symlink-hardened, and atomic. Importing a summary **never** alters exact
    /// validation (`actions/assurance/`), quarantine (`actions/quarantine/`),
    /// active cache entries, or cache admission.
    pub fn import_progress(&self, summary: &ProgressSummary) -> io::Result<Progress> {
        let family = summary.record.family;
        if summary.record.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot import empty progress summary for family {family}"),
            ));
        }

        let _lock = self.lock_shard(&family)?;

        let (progress_dir, shard_dir, record_path) = self.progress_paths(&family);
        ensure_real_dir(&progress_dir)?;
        ensure_real_dir(&shard_dir)?;
        ensure_absent_or_regular_file(&record_path)?;

        let existing = self
            .read_progress_record_at(&family, &record_path)?
            .unwrap_or_else(|| ProgressRecord::empty(family));
        let merged = existing.merge(&summary.record)?;

        if existing != merged || fs::symlink_metadata(&record_path).is_err() {
            write_progress_record_atomic(
                &shard_dir,
                &record_path,
                &merged,
                "action-progress-import",
            )?;
        }

        let mut progress = merged.to_progress();
        if self.family_quarantined(&family)? {
            progress.regressions = progress.regressions.max(1);
        }
        Ok(progress)
    }

    /// Enumerate all valid family progress records (plus any verified
    /// quarantined families) as sorted `(family_digest, Progress)` pairs.
    ///
    /// Skips temp files (`.tmp.*`), non-shard directories, symlinks, corrupt
    /// records, and filename/content mismatches. Read-only.
    pub fn list_progress(&self) -> io::Result<Vec<(Digest, Progress)>> {
        let mut by_family: BTreeMap<Digest, Progress> = BTreeMap::new();
        let progress_dir = self.root_dir().join(PROGRESS_SUBDIR);

        if is_real_dir(&progress_dir)? {
            let shards = match fs::read_dir(&progress_dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return self.merge_quarantined_families_into_list(by_family);
                }
                Err(e) => return Err(e),
            };
            for shard_entry in shards {
                let shard_entry = match shard_entry {
                    Ok(entry) => entry,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                let shard_name = shard_entry.file_name();
                let Some(prefix) = shard_name.to_str() else {
                    continue;
                };
                if prefix.len() != 2 || !is_lowercase_hex(prefix) {
                    continue;
                }
                let Ok(ft) = shard_entry.file_type() else {
                    continue;
                };
                if !ft.is_dir() {
                    continue;
                }
                let files = match fs::read_dir(shard_entry.path()) {
                    Ok(rd) => rd,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                for file_entry in files {
                    let file_entry = match file_entry {
                        Ok(entry) => entry,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    };
                    let file_name = file_entry.file_name();
                    let Some(rest) = file_name.to_str() else {
                        continue;
                    };
                    if rest.starts_with('.') || rest.len() != 62 || !is_lowercase_hex(rest) {
                        continue;
                    }
                    let mut hex = String::with_capacity(64);
                    hex.push_str(prefix);
                    hex.push_str(rest);
                    let Ok(expected_family) = Digest::from_hex(&hex) else {
                        continue;
                    };
                    if let Ok(Some(record)) =
                        self.read_progress_record_at(&expected_family, &file_entry.path())
                    {
                        by_family.insert(expected_family, record.to_progress());
                    }
                }
            }
        }

        self.merge_quarantined_families_into_list(by_family)
    }

    fn merge_quarantined_families_into_list(
        &self,
        mut by_family: BTreeMap<Digest, Progress>,
    ) -> io::Result<Vec<(Digest, Progress)>> {
        for (family, _key) in self.list_quarantined_families()? {
            let entry = by_family.entry(family).or_default();
            entry.regressions = entry.regressions.max(1);
        }
        Ok(by_family.into_iter().collect())
    }

    fn read_progress_record_at(
        &self,
        expected_family: &Digest,
        path: &Path,
    ) -> io::Result<Option<ProgressRecord>> {
        let Some(text) = read_regular_file_limited(path, MAX_RECORD_BYTES)? else {
            return Ok(None);
        };
        let Ok(record) = parse_progress_record(&text) else {
            return Ok(None);
        };
        if record.family != *expected_family {
            return Ok(None);
        }
        Ok(Some(record))
    }

    fn attested_validation_replicates(&self, key: &Digest) -> io::Result<Option<u32>> {
        let hex = key.to_hex();
        let (shard, rest) = hex.split_at(2);
        let assurance_dir = self.root_dir().join(ASSURANCE_SUBDIR);
        let shard_dir = assurance_dir.join(shard);
        if !is_real_dir(&assurance_dir)? || !is_real_dir(&shard_dir)? {
            return Ok(None);
        }
        let path = shard_dir.join(rest);
        let Some(text) = read_regular_file_limited(&path, MAX_VALIDATION_READ_BYTES)? else {
            return Ok(None);
        };
        for line in text.lines() {
            if let Some(val) = line.strip_prefix("replicates ") {
                let parsed = val.parse::<u32>().ok().filter(|&r| r >= MIN_REPLICATES);
                return Ok(parsed);
            }
        }
        Ok(None)
    }

    fn verified_family_quarantine_trigger(
        &self,
        family: &Digest,
    ) -> io::Result<Option<(Digest, u64)>> {
        let hex = family.to_hex();
        let (shard, rest) = hex.split_at(2);
        let qroot = self.root_dir().join("quarantine");
        let froot = qroot.join(FAMILY_QUARANTINE_SUBDIR);
        let shard_dir = froot.join(shard);
        if !is_real_dir(&qroot)? || !is_real_dir(&froot)? || !is_real_dir(&shard_dir)? {
            return Ok(None);
        }
        let path = shard_dir.join(rest);
        let Some(text) = read_regular_file_limited(&path, MAX_RECORD_BYTES)? else {
            return Ok(None);
        };
        let mut lines = text.lines();
        if lines.next() != Some("anneal-family-quarantine-v1") {
            return Ok(None);
        }
        let mut marker_family = None;
        let mut marker_key = None;
        let mut detected_at = None;
        for line in lines {
            if let Some(v) = line.strip_prefix("family ") {
                if is_canonical_hex(v) {
                    marker_family = Digest::from_hex(v).ok();
                }
            } else if let Some(v) = line.strip_prefix("key ") {
                if is_canonical_hex(v) {
                    marker_key = Digest::from_hex(v).ok();
                }
            } else if let Some(v) = line.strip_prefix("detected_at ") {
                detected_at = v.parse::<u64>().ok();
            }
        }
        let (Some(mf), Some(key)) = (marker_family, marker_key) else {
            return Ok(None);
        };
        if mf != *family {
            return Ok(None);
        }
        let Some(qrec) = self.quarantine_record(&key)? else {
            return Ok(None);
        };
        if qrec.key != key || detect_conflict(&qrec.existing, &qrec.conflicting).is_none() {
            return Ok(None);
        }
        let ts = detected_at
            .filter(|&t| t > 0)
            .or_else(|| (qrec.detected_at_unix_secs > 0).then_some(qrec.detected_at_unix_secs))
            .unwrap_or_else(|| unix_now_secs().max(1));
        Ok(Some((key, ts)))
    }

    fn progress_paths(&self, family: &Digest) -> (PathBuf, PathBuf, PathBuf) {
        let hex = family.to_hex();
        let (shard, rest) = hex.split_at(2);
        let progress_dir = self.root_dir().join(PROGRESS_SUBDIR);
        let shard_dir = progress_dir.join(shard);
        let record_path = shard_dir.join(rest);
        (progress_dir, shard_dir, record_path)
    }
}

fn write_progress_record_atomic(
    shard_dir: &Path,
    record_path: &Path,
    record: &ProgressRecord,
    crash_label: &str,
) -> io::Result<()> {
    let serialized = serialize_progress_record(record);
    if serialized.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "serialized progress record exceeds {MAX_RECORD_BYTES} bytes ({} bytes)",
                serialized.len()
            ),
        ));
    }

    let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = shard_dir.join(format!(".tmp.{}.{}", std::process::id(), nonce));
    let mut tmp_file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    if let Err(err) = tmp_file.write_all(serialized.as_bytes()) {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    drop(tmp_file);

    anneal_core::crash_point(crash_label);
    fs::rename(&tmp, record_path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

fn compute_summary_digest(record: &ProgressRecord) -> Digest {
    let mut h = DigestHasher::new();
    h.update(SUMMARY_DIGEST_DOMAIN);
    h.update(record.family.as_bytes());
    h.update(&record.first_seen.to_le_bytes());
    h.update(&record.last_seen.to_le_bytes());

    h.update(&(record.keys.len() as u64).to_le_bytes());
    for key in &record.keys {
        h.update(key.as_bytes());
    }

    h.update(&(record.machines.len() as u64).to_le_bytes());
    for (machine_id, stats) in &record.machines {
        h.update(machine_id.as_bytes());
        h.update(&stats.validations.to_le_bytes());
        h.update(&stats.replicates.to_le_bytes());
        h.update(&stats.first_seen.to_le_bytes());
        h.update(&stats.last_seen.to_le_bytes());
    }

    h.update(&(record.regressions.len() as u64).to_le_bytes());
    for (key, detected_at) in &record.regressions {
        h.update(key.as_bytes());
        h.update(&detected_at.to_le_bytes());
    }

    h.finalize()
}

fn serialize_progress_record(record: &ProgressRecord) -> String {
    let summary_digest = compute_summary_digest(record);
    let mut out = format!(
        "{PROGRESS_FORMAT}\nfamily {}\nsummary_digest {}\nfirst_seen {}\nlast_seen {}\n",
        record.family.to_hex(),
        summary_digest.to_hex(),
        record.first_seen,
        record.last_seen,
    );
    for key in &record.keys {
        out.push_str(&format!("key {}\n", key.to_hex()));
    }
    for (machine_id, stats) in &record.machines {
        out.push_str(&format!(
            "machine {} {} {} {} {}\n",
            machine_id.to_hex(),
            stats.validations,
            stats.replicates,
            stats.first_seen,
            stats.last_seen,
        ));
    }
    for (key, detected_at) in &record.regressions {
        out.push_str(&format!("regression {} {}\n", key.to_hex(), detected_at));
    }
    out
}

fn parse_progress_record(text: &str) -> io::Result<ProgressRecord> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_owned());

    if text.len() as u64 > MAX_RECORD_BYTES {
        return Err(invalid("progress record exceeds maximum size"));
    }
    if text.contains('\r') {
        return Err(invalid("progress record contains non-canonical CR"));
    }

    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| invalid("empty progress record"))?;
    if header != PROGRESS_FORMAT {
        return Err(invalid("unsupported progress record header"));
    }

    let mut family: Option<Digest> = None;
    let mut summary_digest: Option<Digest> = None;
    let mut first_seen: Option<u64> = None;
    let mut last_seen: Option<u64> = None;
    let mut keys = BTreeSet::new();
    let mut machines = BTreeMap::new();
    let mut regressions = BTreeMap::new();

    for line in lines {
        if let Some(hex) = line.strip_prefix("family ") {
            if family.is_some() || !is_canonical_hex(hex) {
                return Err(invalid("invalid or duplicate family line"));
            }
            family = Some(Digest::from_hex(hex).map_err(|_| invalid("bad family digest"))?);
        } else if let Some(hex) = line.strip_prefix("summary_digest ") {
            if summary_digest.is_some() || !is_canonical_hex(hex) {
                return Err(invalid("invalid or duplicate summary_digest line"));
            }
            summary_digest =
                Some(Digest::from_hex(hex).map_err(|_| invalid("bad summary_digest"))?);
        } else if let Some(val) = line.strip_prefix("first_seen ") {
            if first_seen.is_some() {
                return Err(invalid("duplicate first_seen line"));
            }
            first_seen = Some(val.parse::<u64>().map_err(|_| invalid("bad first_seen"))?);
        } else if let Some(val) = line.strip_prefix("last_seen ") {
            if last_seen.is_some() {
                return Err(invalid("duplicate last_seen line"));
            }
            last_seen = Some(val.parse::<u64>().map_err(|_| invalid("bad last_seen"))?);
        } else if let Some(hex) = line.strip_prefix("key ") {
            if !is_canonical_hex(hex) {
                return Err(invalid("bad key digest in progress record"));
            }
            if keys.len() >= MAX_TRACKED_KEYS {
                return Err(invalid("progress record exceeds key bound"));
            }
            let key = Digest::from_hex(hex).map_err(|_| invalid("bad key digest"))?;
            if !keys.insert(key) {
                return Err(invalid("duplicate key in progress record"));
            }
        } else if let Some(rest) = line.strip_prefix("machine ") {
            let mut parts = rest.split(' ');
            let (Some(hex), Some(v), Some(r), Some(fs_s), Some(ls_s), None) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                return Err(invalid("malformed machine line in progress record"));
            };
            if !is_canonical_hex(hex) {
                return Err(invalid("bad machine digest in progress record"));
            }
            if machines.len() >= MAX_TRACKED_MACHINES {
                return Err(invalid("progress record exceeds machine bound"));
            }
            let machine_id = Digest::from_hex(hex).map_err(|_| invalid("bad machine digest"))?;
            let validations = v
                .parse::<u64>()
                .map_err(|_| invalid("bad machine validations"))?;
            let replicates = r
                .parse::<u64>()
                .map_err(|_| invalid("bad machine replicates"))?;
            let m_first_seen = fs_s
                .parse::<u64>()
                .map_err(|_| invalid("bad machine first_seen"))?;
            let m_last_seen = ls_s
                .parse::<u64>()
                .map_err(|_| invalid("bad machine last_seen"))?;
            if validations == 0
                || u128::from(replicates) < u128::from(validations) * u128::from(MIN_REPLICATES)
                || m_first_seen == 0
                || m_last_seen < m_first_seen
            {
                return Err(invalid("machine stats violate empirical invariants"));
            }
            if machines
                .insert(
                    machine_id,
                    MachineStats {
                        validations,
                        replicates,
                        first_seen: m_first_seen,
                        last_seen: m_last_seen,
                    },
                )
                .is_some()
            {
                return Err(invalid("duplicate machine in progress record"));
            }
        } else if let Some(rest) = line.strip_prefix("regression ") {
            let Some((hex, ts_s)) = rest.split_once(' ') else {
                return Err(invalid("malformed regression line in progress record"));
            };
            if !is_canonical_hex(hex) {
                return Err(invalid("bad regression key digest"));
            }
            if regressions.len() >= MAX_TRACKED_REGRESSIONS {
                return Err(invalid("progress record exceeds regression bound"));
            }
            let key = Digest::from_hex(hex).map_err(|_| invalid("bad regression key digest"))?;
            let detected_at = ts_s
                .parse::<u64>()
                .map_err(|_| invalid("bad regression detected_at"))?;
            if detected_at == 0 {
                return Err(invalid("regression timestamp must be non-zero"));
            }
            if regressions.insert(key, detected_at).is_some() {
                return Err(invalid("duplicate regression key in progress record"));
            }
        } else {
            return Err(invalid("unexpected line in progress record"));
        }
    }

    let family = family.ok_or_else(|| invalid("missing family in progress record"))?;
    let summary_digest =
        summary_digest.ok_or_else(|| invalid("missing summary_digest in progress record"))?;
    let first_seen = first_seen.ok_or_else(|| invalid("missing first_seen in progress record"))?;
    let last_seen = last_seen.ok_or_else(|| invalid("missing last_seen in progress record"))?;

    if keys.is_empty() != machines.is_empty() {
        return Err(invalid(
            "progress record must have both validated keys and machine entries, or neither",
        ));
    }
    if keys.is_empty() && regressions.is_empty() {
        return Err(invalid("progress record contains no evidence"));
    }
    if first_seen == 0 || last_seen < first_seen {
        return Err(invalid("progress record timestamps are invalid"));
    }

    let mut observed_min = 0u64;
    let mut observed_max = 0u64;
    for stats in machines.values() {
        if stats.first_seen < first_seen || stats.last_seen > last_seen {
            return Err(invalid("machine timestamps fall outside record bounds"));
        }
        observed_min = min_nonzero(observed_min, stats.first_seen);
        observed_max = observed_max.max(stats.last_seen);
    }
    for &ts in regressions.values() {
        if ts < first_seen || ts > last_seen {
            return Err(invalid("regression timestamp falls outside record bounds"));
        }
        observed_min = min_nonzero(observed_min, ts);
        observed_max = observed_max.max(ts);
    }

    // When neither bounded table has saturated, record timestamps must match
    // observed entries exactly so wall-clock span cannot be inflated independently.
    if machines.len() < MAX_TRACKED_MACHINES
        && regressions.len() < MAX_TRACKED_REGRESSIONS
        && (first_seen != observed_min || last_seen != observed_max)
    {
        return Err(invalid(
            "progress record timestamps do not match observed entries",
        ));
    }

    let record = ProgressRecord {
        family,
        first_seen,
        last_seen,
        keys,
        machines,
        regressions,
    };
    if compute_summary_digest(&record) != summary_digest {
        return Err(invalid("progress record summary_digest mismatch"));
    }

    Ok(record)
}

fn min_nonzero(a: u64, b: u64) -> u64 {
    match (a, b) {
        (0, x) | (x, 0) => x,
        (x, y) => x.min(y),
    }
}

fn enforce_set_bound<T: Ord>(set: &mut BTreeSet<T>, max_len: usize) {
    while set.len() > max_len {
        let _ = set.pop_last();
    }
}

fn enforce_map_bound<K: Ord, V>(map: &mut BTreeMap<K, V>, max_len: usize) {
    while map.len() > max_len {
        let _ = map.pop_last();
    }
}

fn is_canonical_hex(hex: &str) -> bool {
    hex.len() == 64 && is_lowercase_hex(hex)
}

fn is_lowercase_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn ensure_absent_or_regular_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected regular progress record at {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_identity_is_stable_distinct_and_privacy_safe() {
        let a = hash_host_identity_parts(
            "linux",
            "x86_64",
            Some(b"secret-machine-id-1234"),
            Some("alice-laptop.corp.internal"),
            None,
        );
        let a_again = hash_host_identity_parts(
            "linux",
            "x86_64",
            Some(b"secret-machine-id-1234"),
            Some("alice-laptop.corp.internal"),
            None,
        );
        let b = hash_host_identity_parts(
            "linux",
            "x86_64",
            Some(b"secret-machine-id-5678"),
            Some("alice-laptop.corp.internal"),
            None,
        );
        let c = hash_host_identity_parts(
            "linux",
            "x86_64",
            Some(b"secret-machine-id-1234"),
            Some("bob-ci-runner"),
            None,
        );

        assert_eq!(a, a_again);
        assert_ne!(a, b);
        assert_ne!(a, c);
        let hex = a.to_hex();
        assert!(!hex.contains("alice"));
        assert!(!hex.contains("secret"));
        assert_eq!(local_host_id(), local_host_id());
    }

    #[test]
    fn record_merge_is_commutative_associative_and_idempotent() {
        let family = Digest::of(b"crdt-family");
        let h1 = Digest::of(b"host-1");
        let h2 = Digest::of(b"host-2");
        let h3 = Digest::of(b"host-3");

        let mut r1 = ProgressRecord::empty(family);
        r1.record_validation(Digest::of(b"k1"), h1, 2, 1_700_000_000);
        r1.record_validation(Digest::of(b"k2"), h1, 3, 1_700_000_100);

        let mut r2 = ProgressRecord::empty(family);
        r2.record_validation(Digest::of(b"k2"), h2, 2, 1_700_050_000);
        r2.record_validation(Digest::of(b"k3"), h2, 2, 1_700_090_000);

        let mut r3 = ProgressRecord::empty(family);
        r3.record_validation(Digest::of(b"k4"), h3, 4, 1_700_010_000);
        r3.record_regression(Digest::of(b"bad-key"), 1_700_020_000);

        // Commutative
        assert_eq!(r1.merge(&r2).unwrap(), r2.merge(&r1).unwrap());

        // Associative
        let ab_c = r1.merge(&r2).unwrap().merge(&r3).unwrap();
        let a_bc = r1.merge(&r2.merge(&r3).unwrap()).unwrap();
        assert_eq!(ab_c, a_bc);

        // Idempotent
        assert_eq!(ab_c.merge(&ab_c).unwrap(), ab_c);
        assert_eq!(ab_c.merge(&r1).unwrap(), ab_c);
        assert_eq!(ab_c.merge(&r2).unwrap(), ab_c);
        assert_eq!(ab_c.merge(&r3).unwrap(), ab_c);

        // Serialization round-trip
        let encoded = serialize_progress_record(&ab_c);
        let decoded = parse_progress_record(&encoded).unwrap();
        assert_eq!(decoded, ab_c);
    }

    #[test]
    fn bounds_cap_sets_and_preserve_timestamps_across_saturation() {
        let family = Digest::of(b"bounded-family");
        let mut rec = ProgressRecord::empty(family);
        let mut earliest = u64::MAX;
        let mut latest = 0u64;

        for i in 0..(MAX_TRACKED_KEYS as u32 + 40) {
            let key = Digest::of(&format!("key-{i}").into_bytes());
            let host = Digest::of(
                &format!("host-{}", i % (MAX_TRACKED_MACHINES as u32 + 20)).into_bytes(),
            );
            let ts = 1_700_000_000 + u64::from(i) * 100;
            earliest = earliest.min(ts);
            latest = latest.max(ts);
            rec.record_validation(key, host, 2, ts);
        }
        for i in 0..(MAX_TRACKED_REGRESSIONS as u32 + 15) {
            let key = Digest::of(&format!("reg-{i}").into_bytes());
            rec.record_regression(key, 1_700_500_000 + u64::from(i));
            latest = latest.max(1_700_500_000 + u64::from(i));
        }

        assert_eq!(rec.keys.len(), MAX_TRACKED_KEYS);
        assert_eq!(rec.machines.len(), MAX_TRACKED_MACHINES);
        assert_eq!(rec.regressions.len(), MAX_TRACKED_REGRESSIONS);
        assert_eq!(rec.first_seen, earliest);
        assert_eq!(rec.last_seen, latest);

        let encoded = serialize_progress_record(&rec);
        assert!((encoded.len() as u64) <= MAX_RECORD_BYTES);
        let decoded = parse_progress_record(&encoded).unwrap();
        assert_eq!(decoded, rec);
    }
}
