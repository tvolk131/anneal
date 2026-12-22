//! Cache assurance levels, admission thresholds, and durable cold-replication
//! validation evidence for [`ActionCache`].
//!
//! Assurance is an additional admission filter: it never grants a capability,
//! enables a non-cacheable action, or creates a cache hit on its own.
//!
//! ## On-disk layout
//!
//! Validation evidence lives under `<actions>/assurance/<2-hex>/<62-hex>` in
//! the versioned `anneal-assurance-v1` text format. Because `assurance` is not
//! a two-character hex shard directory, `ActionCache::list_entries`,
//! `ActionCache::lookup`, local GC, and retention never treat evidence files as
//! active cache entries.
//!
//! ## Invariants
//!
//! - **Quarantine always wins:** quarantined keys refuse `record_validation`,
//!   always report `is_validated == Ok(false)` (double-checked before and after
//!   lock-free reads), and have any stale evidence removed.
//! - **Cold replicated success only:** `record_validation` requires
//!   `replicates >= 2`, `exit_code == 0`, `test_exit_code` absent or `Some(0)`,
//!   and `warm_state != true`.
//! - **Exact result binding:** evidence binds `key`, `exit_code`,
//!   `test_exit_code`, and the exact map of `(output_name, digest)` pairs via
//!   both explicit fields and a domain-separated SHA-256 `result_digest`.
//! - **Conflict detection:** recording validation for a key whose active entry
//!   or prior validated record conflicts under [`detect_conflict`] atomically
//!   quarantines the key instead of overwriting silently.
//! - **Optional & hardened:** corrupt, truncated, wrong-version, non-regular,
//!   or symlinked evidence never grants `Validated` and degrades safely to
//!   `Ok(false)` on read; writes refuse symlinks and serialize per shard.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anneal_core::{Digest, DigestHasher};

use crate::action_cache::{detect_conflict, CacheConflictError, StoredResult};
use crate::records::{ensure_real_dir, is_real_dir};
use crate::ActionCache;

const ASSURANCE_SUBDIR: &str = "assurance";
const ASSURANCE_FORMAT: &str = "anneal-assurance-v1";
const RESULT_DIGEST_DOMAIN: &[u8] = b"anneal-assurance-result-v1\0";
const MIN_REPLICATES: u32 = 2;
const MAX_RECORD_BYTES: u64 = 16 * 1024 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Assurance level classified for a candidate action result.
///
/// [`Assurance::Unclassified`] and [`Assurance::Quarantined`] are never
/// admitted for cache reuse under any [`Minimum`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Assurance {
    /// Non-sealed, non-cacheable, or otherwise outside the cacheable contract.
    Unclassified,
    /// Rule declared `deterministic = True`, without stronger evidence.
    Declared,
    /// Backed by durable evidence of at least two independent successful cold
    /// executions agreeing on the exact key, statuses, and output digests.
    Validated,
    /// Produced by an executor-owned deterministic transform (such as in-process
    /// OCI assembly or ZIP extraction).
    Controlled,
    /// Fixed-output action verified against an explicit cryptographic digest pin.
    Pinned,
    /// Blocked by key or action-family quarantine after observed divergence.
    Quarantined,
}

impl Assurance {
    /// Lowercase canonical string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Assurance::Unclassified => "unclassified",
            Assurance::Declared => "declared",
            Assurance::Validated => "validated",
            Assurance::Controlled => "controlled",
            Assurance::Pinned => "pinned",
            Assurance::Quarantined => "quarantined",
        }
    }
}

impl fmt::Display for Assurance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Minimum assurance floor required to admit a cache entry for reuse or
/// publication.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Minimum {
    Declared,
    Validated,
    Controlled,
    Pinned,
}

impl Minimum {
    /// Parse a canonical lowercase assurance minimum name.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "declared" => Ok(Minimum::Declared),
            "validated" => Ok(Minimum::Validated),
            "controlled" => Ok(Minimum::Controlled),
            "pinned" => Ok(Minimum::Pinned),
            _ => Err(format!(
                "unknown cache assurance minimum {s:?}; expected one of declared, validated, controlled, pinned"
            )),
        }
    }

    /// Lowercase canonical string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Minimum::Declared => "declared",
            Minimum::Validated => "validated",
            Minimum::Controlled => "controlled",
            Minimum::Pinned => "pinned",
        }
    }

    /// Returns `true` iff `level` meets or exceeds this minimum threshold.
    ///
    /// [`Assurance::Unclassified`] and [`Assurance::Quarantined`] are never
    /// reusable and always return `false`.
    pub fn allows(self, level: Assurance) -> bool {
        let rank = match level {
            Assurance::Unclassified | Assurance::Quarantined => return false,
            Assurance::Declared => 0u8,
            Assurance::Validated => 1,
            Assurance::Controlled => 2,
            Assurance::Pinned => 3,
        };
        let min_rank = match self {
            Minimum::Declared => 0u8,
            Minimum::Validated => 1,
            Minimum::Controlled => 2,
            Minimum::Pinned => 3,
        };
        rank >= min_rank
    }
}

impl fmt::Display for Minimum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidationRecord {
    key: Digest,
    replicates: u32,
    result_digest: Digest,
    result: StoredResult,
}

impl ActionCache {
    /// Durably record validation evidence attesting that `replicates` (>= 2)
    /// independent successful cold executions of `key` produced the exact
    /// statuses and output digests in `result`.
    ///
    /// - Rejects `replicates < 2`, non-zero `exit_code`, non-zero
    ///   `test_exit_code`, `warm_state == true` provenance, and invalid output
    ///   names with [`io::ErrorKind::InvalidInput`].
    /// - Rejects already-quarantined keys with a [`CacheConflictError`] and
    ///   cleans up any stray evidence file.
    /// - Quarantines `key` and returns [`CacheConflictError`] if an existing
    ///   active cache entry or prior validated record conflicts with `result`
    ///   under [`detect_conflict`].
    /// - Never writes an active action-cache entry (evidence alone never
    ///   creates a cache hit).
    pub fn record_validation(
        &self,
        key: &Digest,
        result: &StoredResult,
        replicates: u32,
    ) -> io::Result<()> {
        validate_attestation_inputs(result, replicates)?;

        let _lock = self.lock_shard(key)?;

        if self.is_quarantined(key)? {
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

        let (assurance_dir, shard_dir, record_path) = self.validation_paths(key);
        ensure_real_dir(&assurance_dir)?;
        ensure_real_dir(&shard_dir)?;

        // Never overwrite or follow a symlink or non-regular file at the target path.
        match fs::symlink_metadata(&record_path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected regular validation record at {}",
                        record_path.display()
                    ),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        // Check active cache entry for divergence before recording evidence.
        if let Some(active) = self.read_active(key)? {
            if let Some(reason) = detect_conflict(&active, result) {
                let record = self.write_quarantine_unlocked(key, &active, result, &reason)?;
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

        let target_digest = compute_result_digest(key, result);
        let mut effective_replicates = replicates;

        // Check existing validation record, if any. Corrupt or outdated records
        // are safely replaced; conflicting valid records quarantine the key.
        if let Some(existing_text) = read_regular_file_limited(&record_path)? {
            if let Some(existing) = parse_validation_record(&existing_text) {
                if existing.key == *key {
                    if existing.result_digest == target_digest
                        && exact_result_eq(&existing.result, result)
                    {
                        if existing.replicates >= replicates {
                            return Ok(());
                        }
                        effective_replicates = replicates;
                    } else if let Some(reason) = detect_conflict(&existing.result, result) {
                        let record =
                            self.write_quarantine_unlocked(key, &existing.result, result, &reason)?;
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
            }
        }

        let record = ValidationRecord {
            key: *key,
            replicates: effective_replicates,
            result_digest: target_digest,
            result: StoredResult {
                exit_code: result.exit_code,
                test_exit_code: result.test_exit_code,
                outputs: result.outputs.clone(),
                provenance: None,
            },
        };
        let serialized = serialize_validation_record(&record);

        let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = shard_dir.join(format!(".tmp.{}.{}", std::process::id(), nonce));
        let mut tmp_file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        if let Err(err) = tmp_file.write_all(serialized.as_bytes()) {
            drop(tmp_file);
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        drop(tmp_file);

        anneal_core::crash_point("action-assurance");
        fs::rename(&tmp, &record_path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
        Ok(())
    }

    /// Returns `true` iff `key` is not quarantined and has valid durable
    /// validation evidence (>= 2 cold replicates) matching the exact
    /// `exit_code`, `test_exit_code`, and output digest map of `result`.
    ///
    /// Evidence is optional and read lock-free with double-checked quarantine
    /// verification: missing, corrupt, wrong-version, mismatched, non-regular,
    /// or symlinked evidence degrades conservatively to `Ok(false)`.
    pub fn is_validated(&self, key: &Digest, result: &StoredResult) -> io::Result<bool> {
        Ok(self
            .validated_result(key)?
            .is_some_and(|prior| exact_result_eq(&prior, result)))
    }

    /// Validation outlives cache eviction. This is evidence for comparison
    /// only, never a source of artifacts or a reusable mapping.
    pub(crate) fn validated_result(&self, key: &Digest) -> io::Result<Option<StoredResult>> {
        if self.is_quarantined(key)? {
            return Ok(None);
        }
        let (dir, shard, path) = self.validation_paths(key);
        if !is_real_dir(&dir)? || !is_real_dir(&shard)? {
            return Ok(None);
        }
        let record = read_regular_file_limited(&path)?
            .and_then(|text| parse_validation_record(&text))
            .filter(|record| record.key == *key);
        if self.is_quarantined(key)? {
            return Ok(None);
        }
        Ok(record.map(|record| record.result))
    }

    /// Best-effort removal of a regular validation evidence file while the
    /// caller already holds `lock_shard(key)`. Never follows or removes
    /// symlinks or directories.
    pub(crate) fn remove_validation_unlocked(&self, key: &Digest) -> io::Result<bool> {
        let (assurance_dir, shard_dir, record_path) = self.validation_paths(key);
        if !is_real_dir(&assurance_dir)? || !is_real_dir(&shard_dir)? {
            return Ok(false);
        }
        match fs::symlink_metadata(&record_path) {
            Ok(meta) if meta.is_file() => match fs::remove_file(&record_path) {
                Ok(()) => {
                    let _ = fs::remove_dir(&shard_dir);
                    Ok(true)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            },
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn validation_paths(&self, key: &Digest) -> (PathBuf, PathBuf, PathBuf) {
        let hex = key.to_hex();
        let (shard, rest) = hex.split_at(2);
        let assurance_dir = self.root_dir().join(ASSURANCE_SUBDIR);
        let shard_dir = assurance_dir.join(shard);
        let record_path = shard_dir.join(rest);
        (assurance_dir, shard_dir, record_path)
    }
}

fn is_successful_status(result: &StoredResult) -> bool {
    result.exit_code == 0 && result.test_exit_code.is_none_or(|code| code == 0)
}

fn validate_attestation_inputs(result: &StoredResult, replicates: u32) -> io::Result<()> {
    if replicates < MIN_REPLICATES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "validation requires at least {MIN_REPLICATES} independent cold executions (got {replicates})"
            ),
        ));
    }
    if result.exit_code != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "validation requires a successful execution (exit_code == 0, got {})",
                result.exit_code
            ),
        ));
    }
    if let Some(code) = result.test_exit_code {
        if code != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "validation requires a successful test execution (test_exit_code == 0, got {code})"
                ),
            ));
        }
    }
    if result.provenance.as_ref().is_some_and(|p| p.warm_state) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "validation requires cold executions (warm_state must be false)",
        ));
    }
    for name in result.outputs.keys() {
        if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid output name in validation record: {name:?}"),
            ));
        }
    }
    Ok(())
}

fn exact_result_eq(a: &StoredResult, b: &StoredResult) -> bool {
    a.exit_code == b.exit_code && a.test_exit_code == b.test_exit_code && a.outputs == b.outputs
}

/// Bind the exit codes and ordered output digests to an action key. Local
/// validation records and remote evidence must use the same versioned encoding.
pub fn compute_result_digest(key: &Digest, result: &StoredResult) -> Digest {
    let mut h = DigestHasher::new();
    h.update(RESULT_DIGEST_DOMAIN);
    h.update(key.as_bytes());
    h.update(&result.exit_code.to_le_bytes());
    match result.test_exit_code {
        None => h.update(&[0]),
        Some(code) => {
            h.update(&[1]);
            h.update(&code.to_le_bytes());
        }
    }
    h.update(&(result.outputs.len() as u64).to_le_bytes());
    for (name, digest) in &result.outputs {
        h.update(&(name.len() as u64).to_le_bytes());
        h.update(name.as_bytes());
        h.update(digest.as_bytes());
    }
    h.finalize()
}

fn serialize_validation_record(record: &ValidationRecord) -> String {
    let mut out = format!(
        "{ASSURANCE_FORMAT}\nkey {}\nreplicates {}\nresult_digest {}\nexit {}\n",
        record.key.to_hex(),
        record.replicates,
        record.result_digest.to_hex(),
        record.result.exit_code
    );
    if let Some(code) = record.result.test_exit_code {
        out.push_str(&format!("test_exit {code}\n"));
    }
    for (name, digest) in &record.result.outputs {
        out.push_str(&format!("out {} {}\n", name, digest.to_hex()));
    }
    out
}

fn parse_validation_record(text: &str) -> Option<ValidationRecord> {
    let mut lines = text.lines();
    if lines.next()? != ASSURANCE_FORMAT {
        return None;
    }

    let mut key: Option<Digest> = None;
    let mut replicates: Option<u32> = None;
    let mut result_digest: Option<Digest> = None;
    let mut exit_code: Option<i32> = None;
    let mut test_exit_code: Option<i32> = None;
    let mut outputs = BTreeMap::new();

    for line in lines {
        if let Some(hex) = line.strip_prefix("key ") {
            if key.is_some() || !is_canonical_hex(hex) {
                return None;
            }
            key = Digest::from_hex(hex).ok();
            key?;
        } else if let Some(val) = line.strip_prefix("replicates ") {
            if replicates.is_some() {
                return None;
            }
            replicates = val.parse::<u32>().ok();
            replicates?;
        } else if let Some(hex) = line.strip_prefix("result_digest ") {
            if result_digest.is_some() || !is_canonical_hex(hex) {
                return None;
            }
            result_digest = Digest::from_hex(hex).ok();
            result_digest?;
        } else if let Some(val) = line.strip_prefix("exit ") {
            if exit_code.is_some() {
                return None;
            }
            exit_code = val.parse::<i32>().ok();
            exit_code?;
        } else if let Some(val) = line.strip_prefix("test_exit ") {
            if test_exit_code.is_some() {
                return None;
            }
            test_exit_code = val.parse::<i32>().ok();
            test_exit_code?;
        } else if let Some(rest) = line.strip_prefix("out ") {
            let (name, hex) = rest.split_once(' ')?;
            if name.is_empty()
                || name.chars().any(|c| c.is_whitespace() || c.is_control())
                || !is_canonical_hex(hex)
            {
                return None;
            }
            let digest = Digest::from_hex(hex).ok()?;
            if outputs.insert(name.to_owned(), digest).is_some() {
                return None;
            }
        } else {
            return None;
        }
    }

    let key = key?;
    let replicates = replicates?;
    let result_digest = result_digest?;
    let exit_code = exit_code?;
    if replicates < MIN_REPLICATES {
        return None;
    }

    let result = StoredResult {
        exit_code,
        test_exit_code,
        outputs,
        provenance: None,
    };
    if !is_successful_status(&result) {
        return None;
    }
    if compute_result_digest(&key, &result) != result_digest {
        return None;
    }

    Some(ValidationRecord {
        key,
        replicates,
        result_digest,
        result,
    })
}

fn is_canonical_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn read_regular_file_limited(path: &Path) -> io::Result<Option<String>> {
    crate::records::read_regular_file_limited(path, MAX_RECORD_BYTES)
}
