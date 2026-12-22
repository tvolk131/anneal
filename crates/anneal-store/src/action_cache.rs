//! The persistent action cache (§8.1): a map from action digest to the
//! recorded result of a successful run. Persistence lives here (the store
//! crate); the *key computation* — `action_digest` and `ActionIdentity` —
//! stays beside the `Action` model in `anneal-exec`, so this module is
//! deliberately digest-keyed and knows nothing about actions.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anneal_cas::Cas;
use anneal_core::Digest;

use crate::trust::{CacheTier, EnforcementGrade, Provenance};
use crate::Verify;

const QUARANTINE_HEADER: &str = "anneal-quarantine-v1";
const QUARANTINE_EXISTING_MARKER: &str = "--- existing ---";
const QUARANTINE_CONFLICTING_MARKER: &str = "--- conflicting ---";
const TEST_RESULT_OUTPUT: &str = "results.txt";
const RUSTC_META_OUTPUT: &str = "__meta__";
const RUSTC_FILE_PREFIX: &str = "file:";

static ACTION_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// Writers name staging files with a positive decimal PID and a decimal
// counter. Reject extensions, signs, leading zeroes and out-of-range fields.
pub(crate) fn is_action_staging_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix(".tmp.") else {
        return false;
    };
    let Some((pid, nonce)) = suffix.split_once('.') else {
        return false;
    };
    pid.parse::<u32>()
        .is_ok_and(|n| n > 0 && n.to_string() == pid)
        && nonce.parse::<u64>().is_ok_and(|n| n.to_string() == nonce)
}

// Use exclusive temporary files with unambiguous `.tmp.<pid>.<nonce>` names so
// a stale path cannot redirect the write and GC can reclaim aged crash debris
// without colliding with foreign filenames.
fn publish_record(path: &std::path::Path, text: &str, crash_label: &str) -> io::Result<()> {
    let shard = path.parent().expect("sharded cache record");
    crate::records::ensure_real_dir(shard)?;
    let pid = std::process::id();
    let (tmp_path, mut tmp_file) = loop {
        let nonce = ACTION_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = shard.join(format!(".tmp.{pid}.{nonce}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    if let Err(err) = tmp_file.write_all(text.as_bytes()) {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp_file);
    anneal_core::crash_point(crash_label);
    fs::rename(&tmp_path, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp_path);
    })?;
    Ok(())
}

/// The persisted result of a successful action: exit code, output digests, and
/// the provenance of the run that produced it. Provenance is `Option` only to
/// tolerate entries written before it existed; new inserts always carry it.
/// (Only successful actions are stored — "save on success only", §8.5.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResult {
    pub exit_code: i32,
    /// For first-class test actions: the inner test command's exit code (while
    /// `exit_code` is 0 because test failure is recorded data).
    pub test_exit_code: Option<i32>,
    pub outputs: BTreeMap<String, Digest>,
    pub provenance: Option<Provenance>,
}

/// Metadata for one committed entry in [`ActionCache`], returned by [`ActionCache::list_entries`].
#[derive(Debug, Clone)]
pub struct ActionEntryMeta {
    pub key: Digest,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub result: StoredResult,
}

/// Live entries and the keys and sizes of stale files found by exclusive GC.
type GcInventory = (Vec<ActionEntryMeta>, Vec<(Digest, u64)>);

/// Durable quarantine record written when two publications for the same action
/// key disagree on outputs or exit/test status (ignoring provenance).
///
/// Persists both sets of hashes and survives restarts and garbage collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineRecord {
    pub key: Digest,
    /// Seconds since `UNIX_EPOCH` when the conflict was quarantined.
    pub detected_at_unix_secs: u64,
    /// Human-readable description of the divergence.
    pub reason: String,
    /// The previously recorded result for `key`.
    pub existing: StoredResult,
    /// The conflicting result that triggered quarantine.
    pub conflicting: StoredResult,
}

/// Typed error wrapped inside `io::Error` when [`ActionCache::insert`] rejects
/// a publication due to divergent outputs/status or an existing quarantine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheConflictError {
    pub key: Digest,
    /// `true` if `key` was already quarantined prior to this call; `false` if
    /// this call detected the divergence and quarantined `key`.
    pub already_quarantined: bool,
    pub reason: String,
    pub record: Option<QuarantineRecord>,
}

impl fmt::Display for CacheConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.already_quarantined {
            write!(
                f,
                "action cache key {} is quarantined and refuses publication ({})",
                self.key, self.reason
            )
        } else {
            write!(
                f,
                "action cache conflict for key {}: {}; key has been quarantined",
                self.key, self.reason
            )
        }
    }
}

impl std::error::Error for CacheConflictError {}

/// Returns `true` if `err` was returned by [`ActionCache::insert`] because of
/// a divergent-output conflict or an already-quarantined key.
pub fn is_quarantine_error(err: &io::Error) -> bool {
    quarantine_error(err).is_some()
}

/// Downcasts `err` to [`CacheConflictError`] when [`ActionCache::insert`]
/// rejected a publication due to conflict/quarantine.
pub fn quarantine_error(err: &io::Error) -> Option<&CacheConflictError> {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<CacheConflictError>())
}

struct ActionCacheInner {
    dir: PathBuf,
    shard_locks: Box<[Mutex<()>; 256]>,
}

pub(crate) struct ShardLockGuard<'a> {
    file: fs::File,
    _in_process: MutexGuard<'a, ()>,
}

impl Drop for ShardLockGuard<'_> {
    fn drop(&mut self) {
        // Explicitly release the flock before dropping the fd so a concurrent
        // child fork inheriting the descriptor cannot hold the lock open.
        let _ = self.file.unlock();
    }
}

/// A persistent map from action digest to [`StoredResult`], stored as small
/// prefix-sharded text files under a root directory.
///
/// Crash safety: every insert is temp-file + atomic rename, and the entry is
/// written only *after* its output blobs are already in the CAS (the executor
/// captures before it records) — a pointer is never published before its
/// pointee. An interruption leaves, at worst, an orphaned blob.
///
/// Conflict quarantine: inserts serialize per key shard (in-process mutex +
/// cross-process `flock`). If an existing entry for the same key disagrees on
/// outputs or exit/test status (ignoring provenance and known volatile
/// diagnostic streams), the conflict is atomically quarantined under
/// `<dir>/quarantine/<shard>/<rest>` before removing the active entry, and all
/// subsequent lookups and inserts for that key are denied.
#[derive(Clone)]
pub struct ActionCache {
    inner: Arc<ActionCacheInner>,
}

impl ActionCache {
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = root.into();
        fs::create_dir_all(&dir)?;
        let shard_locks: Box<[Mutex<()>; 256]> = (0..256)
            .map(|_| Mutex::new(()))
            .collect::<Vec<_>>()
            .into_boxed_slice()
            .try_into()
            .expect("256 shard locks");
        Ok(ActionCache {
            inner: Arc::new(ActionCacheInner { dir, shard_locks }),
        })
    }

    /// Returns `true` if `key` has a durable quarantine record on disk.
    ///
    /// Quarantine records survive restarts and garbage collection; a
    /// quarantined key is never served by [`lookup`](Self::lookup) or
    /// [`lookup_verified`](Self::lookup_verified) and rejects every
    /// [`insert`](Self::insert).
    pub fn is_quarantined(&self, key: &Digest) -> io::Result<bool> {
        let path = self.quarantine_path(key);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => Ok(true),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected quarantine record file at {}", path.display()),
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Load and parse the durable [`QuarantineRecord`] for `key`, if present.
    pub fn quarantine_record(&self, key: &Digest) -> io::Result<Option<QuarantineRecord>> {
        let path = self.quarantine_path(key);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected quarantine record file at {}", path.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(parse_quarantine(&text)?))
    }

    /// Enumerate all parseable quarantine records stored in this action cache.
    pub fn list_quarantined(&self) -> io::Result<Vec<QuarantineRecord>> {
        let mut out = Vec::new();
        let qroot = self.inner.dir.join("quarantine");
        let shards = match fs::read_dir(&qroot) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        for shard_entry in shards {
            let shard_entry = shard_entry?;
            let shard_name = shard_entry.file_name();
            let Some(prefix) = shard_name.to_str() else {
                continue;
            };
            if prefix.len() != 2 || !shard_entry.file_type()?.is_dir() {
                continue;
            }
            for file_entry in fs::read_dir(shard_entry.path())? {
                let file_entry = file_entry?;
                let file_name = file_entry.file_name();
                let Some(rest) = file_name.to_str() else {
                    continue;
                };
                if rest.starts_with('.') || rest.len() != 62 {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(file_entry.path()) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let Ok(text) = fs::read_to_string(file_entry.path()) else {
                    continue;
                };
                let Ok(record) = parse_quarantine(&text) else {
                    continue;
                };
                out.push(record);
            }
        }
        Ok(out)
    }

    // A torn, malformed or non-UTF-8 entry cannot identify an output.
    // Treat it as absent on both lookup and publication. A later verified
    // result replaces it under the shard lock, still checked against any
    // independent validation record. Other I/O failures propagate.
    pub(crate) fn read_active(&self, key: &Digest) -> io::Result<Option<StoredResult>> {
        let path = self.entry_path(key);
        let shard = path.parent().expect("sharded action path");
        match fs::symlink_metadata(shard) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
            Ok(m) if !m.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid action cache shard",
                ))
            }
            Ok(_) => {}
        }
        Ok(crate::assurance::read_regular_file_limited(&path)?
            .and_then(|text| parse_entry(&text).ok()))
    }

    /// Plain lookup: `None` if no entry exists or if `key` is quarantined.
    /// Makes no claim about the presence of the referenced blobs — callers
    /// that *act* on a hit should use [`ActionCache::lookup_verified`].
    pub fn lookup(&self, key: &Digest) -> io::Result<Option<StoredResult>> {
        if self.is_quarantined(key)? {
            return Ok(None);
        }
        let entry = self.read_active(key)?;
        // Re-check after reading so a concurrent quarantine publication (which
        // always publishes the quarantine record before unlinking the active
        // entry) leaves no race window.
        if self.is_quarantined(key)? {
            return Ok(None);
        }
        Ok(entry)
    }

    /// Lookup with use-time verification (§3.1 of the anneal-store proposal):
    /// a hit is honored only if the key is not quarantined and its output
    /// blobs survive the requested [`Verify`] tier, and otherwise **fails open
    /// to a miss** — the caller re-executes. This is what makes GC bugs and
    /// torn imports cost time instead of correctness:
    ///
    /// - [`Verify::Stats`] — every declared output blob is present (`stat`).
    /// - [`Verify::Hash`] — every blob is re-read and re-hashed against its
    ///   name before use. Directory consumers verify child files too.
    pub fn lookup_verified(
        &self,
        key: &Digest,
        cas: &Cas,
        verify: Verify,
    ) -> io::Result<Option<StoredResult>> {
        let Some(stored) = self.lookup(key)? else {
            return Ok(None);
        };
        for digest in stored.outputs.values() {
            let present = match verify {
                Verify::Stats => cas.has(digest),
                Verify::Hash => cas.has_verified(digest)?,
            };
            if !present {
                // Blob missing (or lying, under Hash): an entry without its
                // goods is inert. Degrade to a miss rather than fail closed on
                // a torn store — same posture as the query path.
                return Ok(None);
            }
        }
        Ok(Some(stored))
    }

    /// Best-effort LRU touch: bumps the entry's mtime to now if it is older
    /// than `min_age`, keeping frequently-hit entries (such as shared `rustc`
    /// crate compilations) alive under age/size-based GC without churning disk
    /// metadata on every single hit.
    pub fn touch_if_older(&self, key: &Digest, min_age: Duration) {
        if self.is_quarantined(key).unwrap_or(true) {
            return;
        }
        let path = self.entry_path(key);
        let Ok(meta) = fs::metadata(&path) else {
            return;
        };
        let now = SystemTime::now();
        let needs_touch = match meta.modified() {
            Ok(modified) => now.duration_since(modified).unwrap_or(Duration::ZERO) >= min_age,
            Err(_) => true,
        };
        if !needs_touch {
            return;
        }
        if let Ok(file) = OpenOptions::new().write(true).open(&path) {
            let _ = file.set_modified(now);
        }
    }

    /// Record a result under `key` with atomic conflict detection and durable
    /// quarantine.
    ///
    /// - If `key` is already quarantined, rejects publication with a
    ///   [`CacheConflictError`] diagnostic containing `key`.
    /// - If an existing entry for `key` has conflicting outputs or exit/test
    ///   status (ignoring provenance and known volatile diagnostic logs),
    ///   atomically writes a durable [`QuarantineRecord`] containing both
    ///   result sets, removes the active entry, and returns `Err` with a
    ///   diagnostic containing `key`.
    /// - If an existing entry is semantically equivalent, succeeds without
    ///   quarantine and upgrades stored provenance when `result` carries
    ///   strictly stronger provenance (e.g. cold hermetic over warm state).
    pub fn insert(&self, key: &Digest, result: &StoredResult) -> io::Result<()> {
        self.observe(key, result, true)
    }

    /// Compare a fresh result to prior observations under the publication
    /// lock, even if the admission floor forbids storing this result.
    pub fn check_without_insert(&self, key: &Digest, result: &StoredResult) -> io::Result<()> {
        self.observe(key, result, false)
    }

    fn observe(&self, key: &Digest, result: &StoredResult, publish: bool) -> io::Result<()> {
        let _lock = self.lock_shard(key)?;

        if self.is_quarantined(key)? {
            let _ = self.remove_entry_unlocked(key);
            let _ = self.remove_validation_unlocked(key);
            let record = self.quarantine_record(key).ok().flatten();
            let reason = record
                .as_ref()
                .map(|r| r.reason.clone())
                .unwrap_or_else(|| "prior divergent outputs".to_owned());
            return Err(io::Error::other(CacheConflictError {
                key: *key,
                already_quarantined: true,
                reason,
                record,
            }));
        }

        let path = self.entry_path(key);
        let active = self.read_active(key)?;
        // Every active mapping and validation is compared under this lock.
        // If the mapping was evicted (or never admitted), keep comparing
        // against the independent evidence without treating it as a hit.
        let prior = match &active {
            Some(_) => None,
            None => self.validated_result(key)?,
        };
        if let Some(existing) = active.as_ref().or(prior.as_ref()) {
            if let Some(reason) = detect_conflict(existing, result) {
                let record = self.write_quarantine_unlocked(key, existing, result, &reason)?;
                let _ = self.remove_entry_unlocked(key);
                let _ = self.remove_validation_unlocked(key);
                return Err(io::Error::other(CacheConflictError {
                    key: *key,
                    already_quarantined: false,
                    reason,
                    record: Some(record),
                }));
            }
        }
        if !publish
            || active.as_ref().is_some_and(|existing| {
                // Equivalent reruns may have fresh test logs or compiler diagnostics.
                // Keep the replacement when provenance is unchanged, otherwise
                // a lost or damaged log would cause a permanent cache miss.
                let refresh =
                    existing.provenance == result.provenance && existing.outputs != result.outputs;
                !refresh
                    && !should_upgrade_provenance(
                        existing.provenance.as_ref(),
                        result.provenance.as_ref(),
                    )
            })
        {
            return Ok(());
        }

        publish_record(&path, &serialize_entry(result), "action-insert")
    }

    /// Explicitly quarantine `key` with two conflicting results. Idempotent:
    /// if `key` is already quarantined, preserves and returns the existing
    /// record.
    pub fn quarantine(
        &self,
        key: &Digest,
        existing: &StoredResult,
        conflicting: &StoredResult,
        reason: impl Into<String>,
    ) -> io::Result<QuarantineRecord> {
        let reason = reason.into();
        let record = QuarantineRecord {
            key: *key,
            detected_at_unix_secs: unix_now_secs(),
            reason,
            existing: existing.clone(),
            conflicting: conflicting.clone(),
        };
        self.record_quarantine(&record)
    }

    /// Durably record a verified [`QuarantineRecord`] (for example, propagated
    /// from a remote cache server's `409 Conflict` response) and remove any
    /// active entry for `record.key`.
    ///
    /// Rejects records whose `existing` and `conflicting` results do not
    /// actually conflict under [`detect_conflict`]. Idempotent: if `record.key`
    /// is already quarantined, preserves and returns the existing record.
    pub fn record_quarantine(&self, record: &QuarantineRecord) -> io::Result<QuarantineRecord> {
        if detect_conflict(&record.existing, &record.conflicting).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to quarantine key {}: supplied results do not conflict",
                    record.key
                ),
            ));
        }
        let _lock = self.lock_shard(&record.key)?;
        if self.is_quarantined(&record.key)? {
            let _ = self.remove_entry_unlocked(&record.key);
            let _ = self.remove_validation_unlocked(&record.key);
            if let Ok(Some(existing)) = self.quarantine_record(&record.key) {
                return Ok(existing);
            }
            return Ok(record.clone());
        }
        self.persist_quarantine_unlocked(record)?;
        let _ = self.remove_entry_unlocked(&record.key);
        let _ = self.remove_validation_unlocked(&record.key);
        Ok(record.clone())
    }

    /// Enumerate all valid committed action cache entries. Skips temp files
    /// (`.tmp.*`), quarantined keys, and unreadable/corrupt entries.
    pub fn list_entries(&self) -> io::Result<Vec<ActionEntryMeta>> {
        let mut out = Vec::new();
        let shards = match fs::read_dir(&self.inner.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        for shard_entry in shards {
            let shard_entry = shard_entry?;
            let shard_name = shard_entry.file_name();
            let Some(prefix) = shard_name.to_str() else {
                continue;
            };
            if prefix.len() != 2 || !shard_entry.file_type()?.is_dir() {
                continue;
            }
            for file_entry in fs::read_dir(shard_entry.path())? {
                let file_entry = file_entry?;
                let file_name = file_entry.file_name();
                let Some(rest) = file_name.to_str() else {
                    continue;
                };
                if rest.starts_with('.') || rest.len() != 62 {
                    continue;
                }
                let mut hex = String::with_capacity(64);
                hex.push_str(prefix);
                hex.push_str(rest);
                let Ok(key) = Digest::from_hex(&hex) else {
                    continue;
                };
                if self.is_quarantined(&key).unwrap_or(true) {
                    continue;
                }
                let path = file_entry.path();
                let meta = match file_entry.metadata() {
                    Ok(m) if m.is_file() => m,
                    _ => continue,
                };
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(result) = parse_entry(&text) else {
                    continue;
                };
                out.push(ActionEntryMeta {
                    key,
                    size: meta.len(),
                    modified: meta.modified().ok(),
                    result,
                });
            }
        }
        Ok(out)
    }

    /// Inventory for exclusive GC: returns valid active entries, stale regular
    /// active files (corrupt/unparseable or superseded by a durable quarantine
    /// record), and candidate `.tmp.<pid>.<nonce>` staging files across real
    /// action-cache shard directories. Never follows symlinks.
    pub(crate) fn list_entries_for_gc(
        &self,
        staging: &mut Vec<PathBuf>,
    ) -> io::Result<GcInventory> {
        let mut live = Vec::new();
        let mut stale = Vec::new();
        let Some(shards) = crate::gc::sweep_entries(&self.inner.dir)? else {
            return Ok((live, stale));
        };
        for shard_entry in shards {
            let shard_entry = shard_entry?;
            let shard_name = shard_entry.file_name();
            let Some(prefix) = shard_name.to_str() else {
                continue;
            };
            if !is_lowercase_hex_shard(prefix) || !shard_entry.file_type()?.is_dir() {
                continue;
            }
            for file_entry in fs::read_dir(shard_entry.path())? {
                let file_entry = file_entry?;
                let file_name = file_entry.file_name();
                let Some(rest) = file_name.to_str() else {
                    continue;
                };
                let path = file_entry.path();
                if is_action_staging_name(rest) {
                    staging.push(path);
                    continue;
                }
                if rest.starts_with('.') || rest.len() != 62 {
                    continue;
                }
                let mut hex = String::with_capacity(64);
                hex.push_str(prefix);
                hex.push_str(rest);
                let Some(key) = crate::gc::store_digest(&hex) else {
                    continue;
                };
                let meta = match fs::symlink_metadata(&path) {
                    Ok(m) if m.is_file() => m,
                    _ => continue,
                };
                match self.is_quarantined(&key) {
                    Ok(true) => {
                        stale.push((key, meta.len()));
                        continue;
                    }
                    Err(_) => continue,
                    Ok(false) => {}
                }
                match crate::assurance::read_regular_file_limited(&path) {
                    Ok(Some(text)) => match parse_entry(&text) {
                        Ok(result) => live.push(ActionEntryMeta {
                            key,
                            size: meta.len(),
                            modified: meta.modified().ok(),
                            result,
                        }),
                        Err(_) => stale.push((key, meta.len())),
                    },
                    Ok(None) => stale.push((key, meta.len())),
                    Err(_) => continue,
                }
            }
        }
        // Also collect candidate staging files under real metadata shard trees.
        for sub in [
            self.inner.dir.join("quarantine"),
            self.inner.dir.join("quarantine").join("families"),
            self.inner.dir.join("assurance"),
            self.inner.dir.join("progress"),
        ] {
            collect_shard_staging_files(&sub, staging)?;
        }
        Ok((live, stale))
    }

    /// Remove a regular active action entry while refusing symlinks.
    pub(crate) fn remove_regular_entry(&self, key: &Digest) -> io::Result<bool> {
        let _lock = self.lock_shard(key)?;
        let path = self.entry_path(key);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => self.remove_entry_unlocked(key),
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Remove an active action cache entry by key. Returns `true` if removed,
    /// `false` if absent. Never clears durable quarantine records.
    pub fn remove_entry(&self, key: &Digest) -> io::Result<bool> {
        let _lock = self.lock_shard(key)?;
        self.remove_entry_unlocked(key)
    }

    /// Forget an incomplete legacy entry without racing a repair by a peer.
    /// The caller must have established that the result cannot satisfy the
    /// declared output contract. Missing CAS blobs alone do not qualify.
    pub fn discard_incomplete(&self, key: &Digest, observed: &StoredResult) -> io::Result<bool> {
        let _lock = self.lock_shard(key)?;
        if self.lookup(key)?.as_ref() != Some(observed) {
            return Ok(false);
        }
        self.remove_entry_unlocked(key)
    }

    pub(crate) fn remove_entry_unlocked(&self, key: &Digest) -> io::Result<bool> {
        let path = self.entry_path(key);
        match fs::remove_file(&path) {
            Ok(()) => {
                if let Some(shard) = path.parent() {
                    let _ = fs::remove_dir(shard);
                }
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn root_dir(&self) -> &std::path::Path {
        &self.inner.dir
    }

    pub(crate) fn lock_shard(&self, key: &Digest) -> io::Result<ShardLockGuard<'_>> {
        let shard_idx = usize::from(key.as_bytes()[0]);
        let in_process = self.inner.shard_locks[shard_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let locks_dir = self.inner.dir.join("locks");
        fs::create_dir_all(&locks_dir)?;
        let lock_path = locks_dir.join(format!("{shard_idx:02x}"));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok(ShardLockGuard {
            file,
            _in_process: in_process,
        })
    }

    pub(crate) fn write_quarantine_unlocked(
        &self,
        key: &Digest,
        existing: &StoredResult,
        conflicting: &StoredResult,
        reason: &str,
    ) -> io::Result<QuarantineRecord> {
        let record = QuarantineRecord {
            key: *key,
            detected_at_unix_secs: unix_now_secs(),
            reason: sanitize_reason(reason),
            existing: existing.clone(),
            conflicting: conflicting.clone(),
        };
        self.persist_quarantine_unlocked(&record)?;
        Ok(record)
    }

    fn persist_quarantine_unlocked(&self, record: &QuarantineRecord) -> io::Result<()> {
        let qpath = self.quarantine_path(&record.key);
        crate::records::ensure_real_dir(&self.inner.dir.join("quarantine"))?;
        publish_record(&qpath, &serialize_quarantine(record), "action-quarantine")
    }

    pub(crate) fn entry_path(&self, key: &Digest) -> PathBuf {
        let hex = key.to_hex();
        let (shard, rest) = hex.split_at(2);
        self.inner.dir.join(shard).join(rest)
    }

    fn quarantine_path(&self, key: &Digest) -> PathBuf {
        let hex = key.to_hex();
        let (shard, rest) = hex.split_at(2);
        self.inner.dir.join("quarantine").join(shard).join(rest)
    }
}

fn is_lowercase_hex_shard(name: &str) -> bool {
    name.len() == 2
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn collect_shard_staging_files(
    root: &std::path::Path,
    staging: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let Some(shards) = crate::gc::sweep_entries(root)? else {
        return Ok(());
    };
    for shard_entry in shards {
        let shard_entry = shard_entry?;
        let shard_name = shard_entry.file_name();
        let Some(prefix) = shard_name.to_str() else {
            continue;
        };
        if !is_lowercase_hex_shard(prefix) || !shard_entry.file_type()?.is_dir() {
            continue;
        }
        for file_entry in fs::read_dir(shard_entry.path())? {
            let file_entry = file_entry?;
            let file_name = file_entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if is_action_staging_name(name) {
                staging.push(file_entry.path());
            }
        }
    }
    Ok(())
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn sanitize_reason(reason: &str) -> String {
    reason.replace(['\r', '\n'], " ").trim().to_owned()
}

fn provenance_rank(p: Option<&Provenance>) -> (u8, u8, u8, u8) {
    match p {
        None => (0, 0, 0, 0),
        Some(p) => (
            1,
            u8::from(!p.warm_state),
            match p.tier {
                CacheTier::None => 0,
                CacheTier::Local => 1,
                CacheTier::Promotable => 2,
            },
            match p.grade {
                EnforcementGrade::Unenforced => 0,
                EnforcementGrade::LoudBestEffort => 1,
                EnforcementGrade::Enforced => 2,
            },
        ),
    }
}

fn should_upgrade_provenance(existing: Option<&Provenance>, incoming: Option<&Provenance>) -> bool {
    provenance_rank(incoming) > provenance_rank(existing)
}

fn is_volatile_output(name: &str, existing: &StoredResult, incoming: &StoredResult) -> bool {
    // First-class test actions (`test_exit_code.is_some()`) capture combined
    // stdout/stderr into `results.txt`, which routinely embeds wall-clock
    // durations and thread scheduling order. The authoritative test outcome is
    // `test_exit_code` (checked strictly in `detect_conflict`).
    if name == TEST_RESULT_OUTPUT
        && existing.test_exit_code.is_some()
        && incoming.test_exit_code.is_some()
    {
        return true;
    }
    // `rustc_cache` entries store compiled artifacts under `file:<name>` and
    // compiler diagnostic stdout/stderr metadata JSON under `__meta__`.
    // Compiler diagnostic output may carry timing or ordering variance while
    // every compiled `file:*` artifact is byte-identical.
    if name == RUSTC_META_OUTPUT
        && existing
            .outputs
            .keys()
            .any(|k| k.starts_with(RUSTC_FILE_PREFIX))
        && incoming
            .outputs
            .keys()
            .any(|k| k.starts_with(RUSTC_FILE_PREFIX))
    {
        return true;
    }
    false
}

/// Detect whether two [`StoredResult`] records for the same action key diverge
/// in exit/test status or declared output hashes, ignoring [`Provenance`] and
/// known volatile diagnostic logs (`results.txt` for first-class test actions
/// with matching `test_exit_code`, and `__meta__` for `rustc_cache` entries
/// whose compiled `file:*` artifacts match).
///
/// Returns `None` if compatible, or `Some(reason)` summarizing every
/// divergence.
pub fn detect_conflict(existing: &StoredResult, incoming: &StoredResult) -> Option<String> {
    let mut diffs = Vec::new();
    if existing.exit_code != incoming.exit_code {
        diffs.push(format!(
            "exit_code differed (existing={}, incoming={})",
            existing.exit_code, incoming.exit_code
        ));
    }
    if existing.test_exit_code != incoming.test_exit_code {
        diffs.push(format!(
            "test_exit_code differed (existing={:?}, incoming={:?})",
            existing.test_exit_code, incoming.test_exit_code
        ));
    }
    for (name, existing_digest) in &existing.outputs {
        match incoming.outputs.get(name) {
            None => diffs.push(format!(
                "output `{name}` missing in incoming (existing={existing_digest})"
            )),
            Some(incoming_digest) => {
                if existing_digest != incoming_digest
                    && !is_volatile_output(name, existing, incoming)
                {
                    diffs.push(format!(
                        "output `{name}` diverged (existing={existing_digest}, incoming={incoming_digest})"
                    ));
                }
            }
        }
    }
    for (name, incoming_digest) in &incoming.outputs {
        if !existing.outputs.contains_key(name) {
            diffs.push(format!(
                "output `{name}` unexpected in incoming (incoming={incoming_digest})"
            ));
        }
    }
    if diffs.is_empty() {
        None
    } else {
        Some(diffs.join("; "))
    }
}

/// Serialize a [`QuarantineRecord`] into the canonical `anneal-quarantine-v1`
/// text format containing both sets of output hashes and exit/test statuses.
pub fn serialize_quarantine(record: &QuarantineRecord) -> String {
    let reason = sanitize_reason(&record.reason);
    let mut out = format!(
        "{QUARANTINE_HEADER}\nkey {}\ndetected_at {}\nreason {reason}\n{QUARANTINE_EXISTING_MARKER}\n",
        record.key.to_hex(),
        record.detected_at_unix_secs
    );
    out.push_str(&serialize_entry(&record.existing));
    out.push_str(QUARANTINE_CONFLICTING_MARKER);
    out.push('\n');
    out.push_str(&serialize_entry(&record.conflicting));
    out
}

/// Parse the canonical `anneal-quarantine-v1` text format produced by
/// [`serialize_quarantine`].
pub fn parse_quarantine(text: &str) -> io::Result<QuarantineRecord> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_owned());
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| invalid("empty quarantine record"))?;
    if header != QUARANTINE_HEADER {
        return Err(invalid("bad quarantine record header"));
    }

    let mut key: Option<Digest> = None;
    let mut detected_at: Option<u64> = None;
    let mut reason: Option<String> = None;
    let mut found_existing = false;

    for line in lines.by_ref() {
        if line == QUARANTINE_EXISTING_MARKER {
            found_existing = true;
            break;
        }
        if let Some(hex) = line.strip_prefix("key ") {
            key = Some(Digest::from_hex(hex.trim()).map_err(|_| invalid("bad quarantine key"))?);
        } else if let Some(ts) = line.strip_prefix("detected_at ") {
            detected_at = Some(
                ts.trim()
                    .parse::<u64>()
                    .map_err(|_| invalid("bad quarantine timestamp"))?,
            );
        } else if let Some(r) = line.strip_prefix("reason ") {
            reason = Some(r.to_owned());
        } else if !line.is_empty() {
            return Err(invalid("unexpected quarantine header line"));
        }
    }

    if !found_existing {
        return Err(invalid("missing existing section in quarantine record"));
    }

    let mut existing_lines = Vec::new();
    let mut found_conflicting = false;
    for line in lines.by_ref() {
        if line == QUARANTINE_CONFLICTING_MARKER {
            found_conflicting = true;
            break;
        }
        existing_lines.push(line);
    }
    if !found_conflicting {
        return Err(invalid("missing conflicting section in quarantine record"));
    }
    let conflicting_lines: Vec<&str> = lines.collect();

    let key = key.ok_or_else(|| invalid("missing key in quarantine record"))?;
    let detected_at_unix_secs =
        detected_at.ok_or_else(|| invalid("missing detected_at in quarantine record"))?;
    let reason = reason.ok_or_else(|| invalid("missing reason in quarantine record"))?;
    let existing = parse_entry(&existing_lines.join("\n"))?;
    let conflicting = parse_entry(&conflicting_lines.join("\n"))?;

    Ok(QuarantineRecord {
        key,
        detected_at_unix_secs,
        reason,
        existing,
        conflicting,
    })
}

/// Serialize as one `exit <code>` line, an optional `prov <platform> <grade>
/// <tier>` line, then `out <name> <hex>` lines. Output names are logical
/// identifiers (no whitespace), so the format is unambiguous.
pub fn serialize_entry(result: &StoredResult) -> String {
    let mut s = format!("exit {}\n", result.exit_code);
    if let Some(code) = result.test_exit_code {
        s.push_str(&format!("test_exit {code}\n"));
    }
    if let Some(prov) = &result.provenance {
        if prov.warm_state {
            s.push_str(&format!(
                "prov {} {} {} warm\n",
                prov.platform,
                prov.grade.as_str(),
                prov.tier.as_str()
            ));
        } else {
            s.push_str(&format!(
                "prov {} {} {}\n",
                prov.platform,
                prov.grade.as_str(),
                prov.tier.as_str()
            ));
        }
    }
    for (name, digest) in &result.outputs {
        s.push_str(&format!("out {} {}\n", name, digest.to_hex()));
    }
    s
}

/// Parse the canonical text wire format produced by [`serialize_entry`].
pub fn parse_entry(text: &str) -> io::Result<StoredResult> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_owned());

    let mut lines = text.lines();
    let exit_line = lines.next().ok_or_else(|| invalid("empty cache entry"))?;
    let exit_code: i32 = exit_line
        .strip_prefix("exit ")
        .ok_or_else(|| invalid("missing `exit` line"))?
        .trim()
        .parse()
        .map_err(|_| invalid("bad exit code"))?;

    let mut outputs = BTreeMap::new();
    let mut provenance = None;
    let mut test_exit_code = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("test_exit ") {
            test_exit_code = Some(
                rest.trim()
                    .parse()
                    .map_err(|_| invalid("bad `test_exit` code"))?,
            );
            continue;
        }
        if let Some(rest) = line.strip_prefix("prov ") {
            let mut parts = rest.split(' ');
            let (platform, grade, tier, extra) =
                (parts.next(), parts.next(), parts.next(), parts.next());
            let (Some(platform), Some(grade), Some(tier)) = (platform, grade, tier) else {
                return Err(invalid("malformed `prov` line"));
            };
            let warm_state = match extra {
                None => false,
                Some("warm") => true,
                Some(_) => return Err(invalid("bad provenance warm flag")),
            };
            provenance = Some(Provenance {
                platform: platform.to_owned(),
                grade: EnforcementGrade::parse(grade)
                    .ok_or_else(|| invalid("bad provenance grade"))?,
                tier: CacheTier::parse(tier).ok_or_else(|| invalid("bad provenance tier"))?,
                warm_state,
            });
            continue;
        }
        let rest = line
            .strip_prefix("out ")
            .ok_or_else(|| invalid("expected `out` line"))?;
        let (name, hex) = rest
            .split_once(' ')
            .ok_or_else(|| invalid("malformed `out` line"))?;
        let digest = Digest::from_hex(hex).map_err(|_| invalid("bad output digest"))?;
        outputs.insert(name.to_owned(), digest);
    }

    Ok(StoredResult {
        exit_code,
        test_exit_code,
        outputs,
        provenance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_mappings_are_replaceable_without_losing_conflict_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = ActionCache::open(tmp.path()).unwrap();
        let key = Digest::of(b"key");
        let mut result = StoredResult {
            exit_code: 0,
            test_exit_code: None,
            provenance: None,
            outputs: BTreeMap::from([("out".to_string(), Digest::of(b"ok"))]),
        };
        cache.insert(&key, &result).unwrap();
        cache.record_validation(&key, &result, 2).unwrap();
        for invalid in [b"".as_slice(), b"exit x", &[255, 254]] {
            fs::write(cache.entry_path(&key), invalid).unwrap();
            assert_eq!(cache.lookup(&key).unwrap(), None);
            cache.insert(&key, &result).unwrap();
            assert_eq!(cache.lookup(&key).unwrap(), Some(result.clone()));
        }
        fs::write(cache.entry_path(&key), b"torn").unwrap();
        result.outputs.insert("out".into(), Digest::of(b"other"));
        assert!(is_quarantine_error(
            &cache.insert(&key, &result).unwrap_err()
        ));
        assert!(cache.is_quarantined(&key).unwrap());
    }

    #[test]
    fn cache_entry_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ActionCache::open(dir.path()).unwrap();
        let key = Digest::of(b"key");
        let mut outputs = BTreeMap::new();
        outputs.insert("bin".to_owned(), Digest::of(b"binary"));
        outputs.insert("log".to_owned(), Digest::of(b"log"));
        let stored = StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs,
            provenance: Some(Provenance {
                platform: "testos-testarch".to_owned(),
                grade: EnforcementGrade::Enforced,
                tier: CacheTier::Promotable,
                warm_state: false,
            }),
        };

        assert_eq!(cache.lookup(&key).unwrap(), None);
        cache.insert(&key, &stored).unwrap();
        assert_eq!(cache.lookup(&key).unwrap(), Some(stored));
    }

    #[test]
    fn pre_provenance_entries_still_parse() {
        // Entries written before the `prov` line existed must remain readable;
        // they surface as `provenance: None`.
        let parsed = parse_entry(
            "exit 0\nout bin 2222222222222222222222222222222222222222222222222222222222222222\n",
        )
        .unwrap();
        assert_eq!(parsed.exit_code, 0);
        assert_eq!(parsed.provenance, None);
        assert_eq!(parsed.outputs.len(), 1);
    }

    #[test]
    fn lookup_verified_fails_open_when_blobs_are_missing() {
        // An entry whose blobs are absent from the CAS must degrade to a miss
        // under Stats verification — never surface as a usable hit.
        let dir = tempfile::tempdir().unwrap();
        let cache = ActionCache::open(dir.path().join("actions")).unwrap();
        let cas = Cas::open(dir.path().join("cas")).unwrap();
        let key = Digest::of(b"key");
        cache
            .insert(
                &key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".to_owned(), Digest::of(b"never stored"))]),
                    provenance: None,
                },
            )
            .unwrap();

        assert_eq!(
            cache.lookup_verified(&key, &cas, Verify::Stats).unwrap(),
            None
        );

        // With the blob present, the hit is honored again.
        let digest = cas.put(b"never stored").unwrap();
        assert_eq!(digest, Digest::of(b"never stored"));
        assert!(cache
            .lookup_verified(&key, &cas, Verify::Stats)
            .unwrap()
            .is_some());
        assert!(cache
            .lookup_verified(&key, &cas, Verify::Hash)
            .unwrap()
            .is_some());
    }
}
