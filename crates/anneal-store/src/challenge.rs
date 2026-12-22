//! Probabilistic cache challenges and evidence-backed family quarantine.
//!
//! - [`sample`] draws an independent per-lookup Bernoulli sample (`0` never,
//!   `100` always) so builds can cold-recheck a percentage of eligible cache
//!   hits without adding external dependencies.
//! - [`ActionCache::quarantine_family`], [`ActionCache::family_quarantined`],
//!   and [`ActionCache::list_quarantined_families`] persist durable, versioned
//!   family markers under `<actions>/quarantine/families/<2-hex>/<62-hex>`
//!   pointing to the triggering quarantined action key and backed by its
//!   conflict evidence.
//!
//! Because family markers live inside `<actions>/quarantine/` under a
//! non-two-character subdirectory (`families`), they are automatically
//! preserved by `ActionCache::list_entries`, `ActionCache::list_quarantined`,
//! `ActionCache::remove_entry`, local GC (`WorkspaceGuard::gc`,
//! `Store::try_maintain`), and `anneal cache serve` LRU eviction.

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anneal_core::Digest;

use crate::{detect_conflict, ActionCache, QuarantineRecord};

const FAMILY_QUARANTINE_HEADER: &str = "anneal-family-quarantine-v1";
const FAMILY_QUARANTINE_SUBDIR: &str = "families";

static SAMPLE_COUNTER: AtomicU64 = AtomicU64::new(0);
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Draw a fresh, unbiased per-lookup Bernoulli sample at `percent`% (`0` never
/// returns `true`; `100` — or higher — always returns `true`).
///
/// Each invocation mixes OS-seeded `RandomState` entropy with a monotonic
/// sequence counter and `key`, so repeated lookups for the same key draw
/// independent samples.
pub fn sample(key: &Digest, percent: u8) -> bool {
    if percent == 0 {
        return false;
    }
    if percent >= 100 {
        return true;
    }
    const BUCKETS: u64 = 100;
    const LIMIT: u64 = u64::MAX - (u64::MAX % BUCKETS);
    loop {
        let r = next_sample_u64(key);
        if r < LIMIT {
            return (r % BUCKETS) < u64::from(percent);
        }
    }
}

fn next_sample_u64(key: &Digest) -> u64 {
    let seq = SAMPLE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut h1 = RandomState::new().build_hasher();
    h1.write(key.as_bytes());
    h1.write_u64(seq);
    let first = h1.finish();

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(first);
    h2.write_u64(seq.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    splitmix64(h2.finish() ^ first.rotate_left(31))
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FamilyQuarantineMarker {
    family: Digest,
    key: Digest,
    detected_at_unix_secs: u64,
    reason: String,
}

impl ActionCache {
    /// Durably record that `family` is quarantined due to conflicting outputs
    /// observed on `key`.
    ///
    /// Family markers are evidence-backed: `key` must have a verified durable
    /// [`QuarantineRecord`] in this cache whose `existing` and `conflicting`
    /// results diverge under [`detect_conflict`]. If `key` has no local
    /// quarantine record (for example, an unverified session-only remote 409),
    /// this call is a no-op so unverified claims cannot poison local disk.
    ///
    /// Writes serialize per family shard (in-process mutex + cross-process
    /// `flock`) and publish via temp-file + atomic rename. Existing valid
    /// markers are preserved idempotently (first triggering key wins); corrupt
    /// or evidence-less markers are atomically replaced.
    pub fn quarantine_family(&self, family: &Digest, key: &Digest) -> io::Result<()> {
        let Some(record) = self.verified_key_record(key)? else {
            return Ok(());
        };

        let _lock = self.lock_shard(family)?;
        let qroot = self.root_dir().join("quarantine");
        ensure_not_symlink_dir(&qroot)?;
        let froot = self.family_quarantine_root();
        ensure_not_symlink_dir(&froot)?;

        let path = self.family_quarantine_path(family);
        let shard = path
            .parent()
            .expect("family quarantine path always has a shard parent");
        ensure_not_symlink_dir(shard)?;

        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                if let Ok(text) = fs::read_to_string(&path) {
                    if let Ok(existing) = parse_family_marker(&text) {
                        if existing.family == *family
                            && self.has_verified_evidence(&existing.key)?
                        {
                            return Ok(());
                        }
                    }
                }
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected family quarantine marker file at {}",
                        path.display()
                    ),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        fs::create_dir_all(shard)?;
        let marker = FamilyQuarantineMarker {
            family: *family,
            key: *key,
            detected_at_unix_secs: unix_now_secs(),
            reason: sanitize_reason(&record.reason),
        };
        let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = shard.join(format!(".tmp.{}.{}", std::process::id(), nonce));
        fs::write(&tmp, serialize_family_marker(&marker))?;
        anneal_core::crash_point("action-family-quarantine");
        fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
        Ok(())
    }

    /// Returns `true` if `family` has an intact, versioned quarantine marker
    /// pointing to a triggering action key with verified conflict evidence.
    ///
    /// Corrupt, truncated, version-mismatched, or dangling markers degrade to
    /// `Ok(false)` rather than failing reads, while symlink substitution is
    /// rejected with `InvalidData`.
    pub fn family_quarantined(&self, family: &Digest) -> io::Result<bool> {
        let path = self.family_quarantine_path(family);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected family quarantine marker file at {}",
                        path.display()
                    ),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        let Ok(marker) = parse_family_marker(&text) else {
            return Ok(false);
        };
        if marker.family != *family {
            return Ok(false);
        }
        self.has_verified_evidence(&marker.key)
    }

    /// Enumerate all valid, evidence-backed quarantined action families as
    /// sorted `(family_digest, triggering_key_digest)` pairs.
    ///
    /// Skips temp files (`.tmp.*`), non-shard directories, symlinks, corrupt
    /// markers, filename/content mismatches, and markers whose triggering key
    /// lacks verified conflict evidence.
    pub fn list_quarantined_families(&self) -> io::Result<Vec<(Digest, Digest)>> {
        let mut out = Vec::new();
        let froot = self.family_quarantine_root();
        match fs::symlink_metadata(&froot) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected family quarantine directory at {}",
                        froot.display()
                    ),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        }

        let shards = match fs::read_dir(&froot) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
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
                let path = file_entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(marker) = parse_family_marker(&text) else {
                    continue;
                };
                if marker.family != expected_family {
                    continue;
                }
                if !self.has_verified_evidence(&marker.key).unwrap_or(false) {
                    continue;
                }
                out.push((marker.family, marker.key));
            }
        }
        out.sort();
        Ok(out)
    }

    fn verified_key_record(&self, key: &Digest) -> io::Result<Option<QuarantineRecord>> {
        let Some(record) = self.quarantine_record(key)? else {
            return Ok(None);
        };
        if record.key != *key || detect_conflict(&record.existing, &record.conflicting).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("quarantine record for key {key} lacks valid conflict evidence"),
            ));
        }
        Ok(Some(record))
    }

    fn has_verified_evidence(&self, key: &Digest) -> io::Result<bool> {
        match self.quarantine_record(key) {
            Ok(Some(record)) => Ok(record.key == *key
                && detect_conflict(&record.existing, &record.conflicting).is_some()),
            Ok(None) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn family_quarantine_root(&self) -> PathBuf {
        self.root_dir()
            .join("quarantine")
            .join(FAMILY_QUARANTINE_SUBDIR)
    }

    fn family_quarantine_path(&self, family: &Digest) -> PathBuf {
        let hex = family.to_hex();
        let (shard, rest) = hex.split_at(2);
        self.family_quarantine_root().join(shard).join(rest)
    }
}

fn ensure_not_symlink_dir(path: &std::path::Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected directory at {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn is_lowercase_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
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

fn serialize_family_marker(marker: &FamilyQuarantineMarker) -> String {
    let reason = sanitize_reason(&marker.reason);
    format!(
        "{FAMILY_QUARANTINE_HEADER}\nfamily {}\nkey {}\ndetected_at {}\nreason {reason}\n",
        marker.family.to_hex(),
        marker.key.to_hex(),
        marker.detected_at_unix_secs,
    )
}

fn parse_family_marker(text: &str) -> io::Result<FamilyQuarantineMarker> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_owned());
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| invalid("empty family quarantine marker"))?;
    if header != FAMILY_QUARANTINE_HEADER {
        return Err(invalid("bad family quarantine marker header"));
    }

    let mut family: Option<Digest> = None;
    let mut key: Option<Digest> = None;
    let mut detected_at: Option<u64> = None;
    let mut reason: Option<String> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(hex) = line.strip_prefix("family ") {
            if family.is_some() {
                return Err(invalid("duplicate family line in family quarantine marker"));
            }
            let trimmed = hex.trim();
            if !is_lowercase_hex(trimmed) {
                return Err(invalid("bad family digest in family quarantine marker"));
            }
            family = Some(
                Digest::from_hex(trimmed)
                    .map_err(|_| invalid("bad family digest in family quarantine marker"))?,
            );
        } else if let Some(hex) = line.strip_prefix("key ") {
            if key.is_some() {
                return Err(invalid("duplicate key line in family quarantine marker"));
            }
            let trimmed = hex.trim();
            if !is_lowercase_hex(trimmed) {
                return Err(invalid("bad key digest in family quarantine marker"));
            }
            key = Some(
                Digest::from_hex(trimmed)
                    .map_err(|_| invalid("bad key digest in family quarantine marker"))?,
            );
        } else if let Some(ts) = line.strip_prefix("detected_at ") {
            if detected_at.is_some() {
                return Err(invalid(
                    "duplicate detected_at line in family quarantine marker",
                ));
            }
            detected_at = Some(
                ts.trim()
                    .parse::<u64>()
                    .map_err(|_| invalid("bad detected_at in family quarantine marker"))?,
            );
        } else if let Some(r) = line.strip_prefix("reason ") {
            if reason.is_some() {
                return Err(invalid("duplicate reason line in family quarantine marker"));
            }
            reason = Some(r.to_owned());
        } else {
            return Err(invalid("unexpected line in family quarantine marker"));
        }
    }

    let family = family.ok_or_else(|| invalid("missing family in family quarantine marker"))?;
    let key = key.ok_or_else(|| invalid("missing key in family quarantine marker"))?;
    let detected_at_unix_secs =
        detected_at.ok_or_else(|| invalid("missing detected_at in family quarantine marker"))?;
    let reason = reason.ok_or_else(|| invalid("missing reason in family quarantine marker"))?;

    Ok(FamilyQuarantineMarker {
        family,
        key,
        detected_at_unix_secs,
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_format_round_trips_and_rejects_corruption() {
        let marker = FamilyQuarantineMarker {
            family: Digest::of(b"family-a"),
            key: Digest::of(b"key-a"),
            detected_at_unix_secs: 1_700_000_000,
            reason: "output `out` diverged".to_owned(),
        };
        let encoded = serialize_family_marker(&marker);
        assert!(encoded.starts_with("anneal-family-quarantine-v1\n"));
        assert_eq!(parse_family_marker(&encoded).unwrap(), marker);

        for bad in [
            "",
            "anneal-family-quarantine-v2\nfamily 00\n",
            "anneal-family-quarantine-v1\nfamily not-hex\nkey 00\ndetected_at 1\nreason x\n",
            &format!(
                "anneal-family-quarantine-v1\nfamily {}\nkey {}\ndetected_at 1\n",
                marker.family.to_hex(),
                marker.key.to_hex()
            ),
            &format!(
                "anneal-family-quarantine-v1\nfamily {}\nkey {}\ndetected_at 1\nreason x\nextra y\n",
                marker.family.to_hex(),
                marker.key.to_hex()
            ),
        ] {
            assert!(parse_family_marker(bad).is_err(), "expected error for {bad:?}");
        }
    }
}
