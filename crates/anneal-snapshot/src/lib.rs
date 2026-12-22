//! `anneal-snapshot` — the snapshot protocol (§8.2).
//!
//! Native tools keep mutable, incremental on-disk state that is not a clean artifact
//! (Cargo's `target/`, pnpm's store). Anneal models these as **snapshots**, governed
//! entirely by the §1.4 invariant: **restoring a snapshot may make a build faster but
//! must never change its semantic output.** A snapshot is an accelerator, never an
//! input that affects results — which is why a snapshot key never enters an action's
//! cache key.
//!
//! This crate is a deep module: the interface is [`SnapshotStore::save`] /
//! [`SnapshotStore::restore`], keyed by a coarse [`Digest`] (e.g. a hash of
//! `(toolchain, lockfile, target_triple, profile)`). It hides how a mutable tree is
//! content-addressed.
//!
//! # Fidelity
//!
//! A snapshot is stored as a CAS-backed **manifest**: each file's content goes into
//! the CAS (so unchanged files dedup across snapshot generations), and the manifest
//! records each entry's path, kind, unix mode, and **nanosecond mtime**. mtime
//! fidelity is essential: Cargo's path-dependency fingerprints are mtime-based, so a
//! lossy (second-granularity) restore could change incremental behavior — exactly
//! what the correctness-neutral invariant forbids.
//!
//! # v1 scope (§8.3)
//!
//! Conservative whole-directory snapshots. One manifest per key (latest wins); no
//! deep tool-internal pruning. Regular files, directories, and symlinks are handled.

pub mod tree;
mod verify;

use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anneal_cas::Cas;
use anneal_core::Digest;

use crate::verify::DigestDedup;
pub use anneal_cas::verify_members;

/// Metadata for one entry in the snapshot index, returned by [`SnapshotStore::list_slots`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotSlot {
    pub key: Digest,
    pub manifest: Digest,
    pub modified: Option<SystemTime>,
}

/// Sentinel manifest bytes representing a validly-absent `Produce` state
/// directory (the producer succeeded without creating that optional path).
const ABSENT_MANIFEST: &[u8] = b"ANNEAL_SNAP_ABSENT_V1";

/// A content-addressed store of directory snapshots.
pub struct SnapshotStore {
    /// `<root>/index/<key_hex>` maps a snapshot key to its manifest digest.
    index: PathBuf,
}

impl SnapshotStore {
    /// Open (creating if needed) a snapshot store rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let index = root.into().join("index");
        fs::create_dir_all(&index)?;
        Ok(SnapshotStore { index })
    }

    /// Snapshot `dir` under `key`, replacing any prior snapshot for that key. Returns
    /// `false` (a no-op) if `dir` does not exist (nothing was built yet).
    ///
    /// Write order is the crash-safety protocol (§3.1 of the anneal-store
    /// proposal): file blobs → manifest blob → index. A pointer is never written
    /// before its pointee, so an interruption leaves unreferenced debris or a
    /// complete older generation — never a dangling index.
    pub fn save(&self, cas: &Cas, key: &Digest, dir: &Path) -> io::Result<bool> {
        if !dir.exists() {
            return Ok(false);
        }
        let mut entries = Vec::new();
        collect(dir, dir, cas, &mut entries)?;
        let manifest_digest = cas.put(&encode(&entries))?;
        // Crash-injection point: after the manifest is durable, before the index
        // points at it — the "orphaned manifest" crash state.
        anneal_core::crash_point("snapshot-manifest");
        write_index(&self.index_path(key), &manifest_digest)?;
        Ok(true)
    }

    /// Record an explicit empty/absent snapshot slot for `key` (used when a
    /// `Produce` state owner succeeds without creating an optional state
    /// directory). Subsequent [`has`](Self::has) returns `true`, and
    /// [`restore`](Self::restore) returns `Ok(true)` without creating `dir`.
    pub fn save_absent(&self, cas: &Cas, key: &Digest) -> io::Result<()> {
        let manifest_digest = cas.put(ABSENT_MANIFEST)?;
        anneal_core::crash_point("snapshot-manifest");
        write_index(&self.index_path(key), &manifest_digest)
    }

    /// Restore the snapshot for `key` into `dir` (created if needed). Returns `false`
    /// if no snapshot exists for the key (a cold start — handled gracefully, §8.2).
    ///
    /// A snapshot is an accelerator, so a torn index or missing/corrupt manifest
    /// **degrades to a cold start** (`Ok(false)`), never fails the build: the
    /// worst case is rebuilding tool state, which is the §1.4 invariant.
    pub fn restore(&self, cas: &Cas, key: &Digest, dir: &Path) -> io::Result<bool> {
        let Some(snapshot) = self.verified_entries(cas, key)? else {
            return Ok(false);
        };
        let Contents::Present(entries) = snapshot else {
            return Ok(true);
        };
        fs::create_dir_all(dir)?;
        // Entries are in parent-first order, so directories exist before their contents.
        for entry in &entries {
            let path = dir.join(&entry.path);
            match &entry.kind {
                EntryKind::Dir => {
                    fs::create_dir_all(&path)?;
                }
                EntryKind::Symlink(target) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    std::os::unix::fs::symlink(target, &path)?;
                }
                EntryKind::File(digest) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let bytes = cas.get(digest)?.ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "snapshot file content missing")
                    })?;
                    if path.exists() {
                        let _ = fs::remove_file(&path);
                    }
                    fs::write(&path, &bytes)?;
                    // Set mtime BEFORE applying permissions: `set_mtime` opens the file
                    // for writing, which fails with EACCES on read-only (`0444`) files;
                    // `chmod` only moves ctime and preserves mtime.
                    set_mtime(&path, entry.secs, entry.nanos)?;
                    fs::set_permissions(&path, Permissions::from_mode(entry.mode))?;
                }
            }
        }
        Ok(true)
    }

    /// A cached producer may be skipped only if every required state file
    /// can still be restored. A torn slot forces the producer to run again.
    pub fn has_verified(&self, cas: &Cas, key: &Digest) -> io::Result<bool> {
        let Some(manifest) = self.read_verified_manifest(cas, key)? else {
            return Ok(false);
        };
        let ManifestBytes::Present(bytes) = manifest else {
            return Ok(true);
        };
        let Ok((_, count)) = parse_header(&bytes) else {
            return Ok(false);
        };
        let mut dedup = DigestDedup::new(count.min(bytes.len() / 58));
        if visit_manifest(&bytes, |_, _, _, _, kind| {
            if let RawEntryKind::File(digest) = kind {
                dedup.insert(digest);
            }
        })
        .is_err()
        {
            return Ok(false);
        }
        cas.has_all_verified(&dedup.into_vec())
    }

    // Preflight all files before writing any of them. A cold start with a
    // partially populated target directory can change incremental behavior.
    fn verified_entries(&self, cas: &Cas, key: &Digest) -> io::Result<Option<Contents>> {
        let Some(manifest) = self.read_verified_manifest(cas, key)? else {
            return Ok(None);
        };
        let ManifestBytes::Present(bytes) = manifest else {
            return Ok(Some(Contents::Absent));
        };
        let Ok((entries, distinct)) = decode_with_distinct(&bytes) else {
            return Ok(None);
        };
        if !cas.has_all_verified(&distinct)? {
            return Ok(None);
        }
        Ok(Some(Contents::Present(entries)))
    }

    fn read_verified_manifest(&self, cas: &Cas, key: &Digest) -> io::Result<Option<ManifestBytes>> {
        let Some(digest) = read_index(&self.index_path(key))? else {
            return Ok(None);
        };
        let manifest = match cas.get(&digest) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(None),
            Err(e) if anneal_cas::is_corruption(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        if manifest == ABSENT_MANIFEST {
            return Ok(Some(ManifestBytes::Absent));
        }
        Ok(Some(ManifestBytes::Present(manifest)))
    }

    /// Whether a snapshot index entry exists for `key`.
    pub fn has(&self, key: &Digest) -> bool {
        self.index_path(key).is_file()
    }

    /// List all committed snapshot index slots. Ignores temp files (`.tmp.*`)
    /// and unreadable/corrupt index files.
    pub fn list_slots(&self) -> io::Result<Vec<SnapshotSlot>> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(&self.index) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(hex) = name.to_str() else {
                continue;
            };
            if hex.starts_with('.') || hex.len() != 64 {
                continue;
            }
            let Ok(key) = Digest::from_hex(hex) else {
                continue;
            };
            let path = entry.path();
            let Some(manifest) = read_index(&path)? else {
                continue;
            };
            let modified = entry.metadata().ok().and_then(|m| m.modified().ok());
            out.push(SnapshotSlot {
                key,
                manifest,
                modified,
            });
        }
        Ok(out)
    }

    /// Remove a snapshot index slot. Returns `true` if removed, `false` if already absent.
    pub fn remove_slot(&self, key: &Digest) -> io::Result<bool> {
        match fs::remove_file(self.index_path(key)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Return all CAS file blob digests referenced by a snapshot manifest blob.
    /// Returns an empty vector if the manifest blob is missing or corrupt.
    pub fn manifest_referenced_blobs(
        cas: &Cas,
        manifest_digest: &Digest,
    ) -> io::Result<Vec<Digest>> {
        let bytes = match cas.get(manifest_digest) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(Vec::new()),
            Err(e) if anneal_cas::is_corruption(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        if bytes == ABSENT_MANIFEST {
            return Ok(Vec::new());
        }
        let Ok((_, count)) = parse_header(&bytes) else {
            return Ok(Vec::new());
        };
        let mut digests = Vec::with_capacity(count.min(bytes.len() / 58));
        if visit_manifest(&bytes, |_, _, _, _, kind| {
            if let RawEntryKind::File(digest) = kind {
                digests.push(Digest::from_sha256_bytes(*digest));
            }
        })
        .is_err()
        {
            return Ok(Vec::new());
        }
        Ok(digests)
    }

    fn index_path(&self, key: &Digest) -> PathBuf {
        self.index.join(key.to_hex())
    }
}

enum ManifestBytes {
    Absent,
    Present(Vec<u8>),
}

enum Contents {
    Absent,
    Present(Vec<Entry>),
}

/// One filesystem entry recorded in a snapshot manifest.
struct Entry {
    path: PathBuf,
    kind: EntryKind,
    mode: u32,
    secs: u64,
    nanos: u32,
}

enum EntryKind {
    Dir,
    File(Digest),
    Symlink(String),
}

/// Walk `current` (under `root`), pushing entries parent-first and storing file
/// contents in the CAS.
fn collect(root: &Path, current: &Path, cas: &Cas, out: &mut Vec<Entry>) -> io::Result<()> {
    let mut children: Vec<_> = fs::read_dir(current)?.collect::<Result<_, _>>()?;
    // Deterministic order.
    children.sort_by_key(|e| e.file_name());

    for child in children {
        let path = child.path();
        let rel = path
            .strip_prefix(root)
            .expect("child is under root")
            .to_path_buf();
        let meta = fs::symlink_metadata(&path)?;
        let mode = meta.permissions().mode();
        let (secs, nanos) = mtime_parts(&meta);
        let file_type = meta.file_type();

        if file_type.is_dir() {
            out.push(Entry {
                path: rel,
                kind: EntryKind::Dir,
                mode,
                secs,
                nanos,
            });
            collect(root, &path, cas, out)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&path)?.to_string_lossy().into_owned();
            out.push(Entry {
                path: rel,
                kind: EntryKind::Symlink(target),
                mode,
                secs,
                nanos,
            });
        } else if file_type.is_file() {
            let digest = cas.put(&fs::read(&path)?)?;
            out.push(Entry {
                path: rel,
                kind: EntryKind::File(digest),
                mode,
                secs,
                nanos,
            });
        }
    }
    Ok(())
}

fn mtime_parts(meta: &fs::Metadata) -> (u64, u32) {
    match meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    {
        Some(d) => (d.as_secs(), d.subsec_nanos()),
        None => (0, 0),
    }
}

fn set_mtime(path: &Path, secs: u64, nanos: u32) -> io::Result<()> {
    let when = UNIX_EPOCH + Duration::new(secs, nanos);
    OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(when)
}

// --- Manifest encoding (length-prefixed binary) ---

fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut buf = Vec::new();
    put_u64(&mut buf, entries.len() as u64);
    for entry in entries {
        put_u32(&mut buf, entry.mode);
        put_u64(&mut buf, entry.secs);
        put_u32(&mut buf, entry.nanos);
        put_bytes(&mut buf, entry.path.to_string_lossy().as_bytes());
        match &entry.kind {
            EntryKind::Dir => buf.push(0),
            EntryKind::File(digest) => {
                buf.push(1);
                buf.extend_from_slice(digest.as_bytes());
            }
            EntryKind::Symlink(target) => {
                buf.push(2);
                put_bytes(&mut buf, target.as_bytes());
            }
        }
    }
    buf
}

enum RawEntryKind<'a> {
    Dir,
    File(&'a [u8; 32]),
    Symlink(&'a [u8]),
}

fn parse_header(bytes: &[u8]) -> io::Result<(Cursor<'_>, usize)> {
    let mut cur = Cursor { bytes, pos: 0 };
    let count = cur.u64()?;
    if count > (bytes.len() / 25) as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot entry count",
        ));
    }
    Ok((cur, count as usize))
}

fn visit_manifest<'a>(
    bytes: &'a [u8],
    mut on_entry: impl FnMut(u32, u64, u32, &Path, RawEntryKind<'a>),
) -> io::Result<()> {
    let (mut cur, count) = parse_header(bytes)?;
    let mut paths = Vec::with_capacity(count);

    for _ in 0..count {
        let mode = cur.u32()?;
        let secs = cur.u64()?;
        let nanos = cur.u32()?;
        let raw_path = cur.bytes()?;
        let kind = match cur.u8()? {
            0 => RawEntryKind::Dir,
            1 => {
                let raw: &'a [u8; 32] = cur.take(32)?.try_into().unwrap();
                RawEntryKind::File(raw)
            }
            2 => RawEntryKind::Symlink(cur.bytes()?),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad entry tag {other}"),
                ));
            }
        };
        let is_dir = matches!(kind, RawEntryKind::Dir);
        let name = String::from_utf8_lossy(raw_path);
        let path = Path::new(name.as_ref());
        verify::validate_entry_path(path, "snapshot")?;
        on_entry(mode, secs, nanos, path, kind);
        paths.push((name, is_dir));
    }
    verify::validate_paths(&paths, "snapshot")?;
    if cur.pos != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing snapshot data",
        ));
    }
    Ok(())
}

fn decode_with_distinct(bytes: &[u8]) -> io::Result<(Vec<Entry>, Vec<Digest>)> {
    let (_, count) = parse_header(bytes)?;
    let mut entries = Vec::with_capacity(count);
    let mut dedup = DigestDedup::new(count.min(bytes.len() / 58));
    visit_manifest(bytes, |mode, secs, nanos, path, kind| {
        let path = path.to_owned();
        let kind = match kind {
            RawEntryKind::Dir => EntryKind::Dir,
            RawEntryKind::File(raw) => {
                dedup.insert(raw);
                EntryKind::File(Digest::from_sha256_bytes(*raw))
            }
            RawEntryKind::Symlink(target) => {
                EntryKind::Symlink(String::from_utf8_lossy(target).into_owned())
            }
        };
        entries.push(Entry {
            path,
            kind,
            mode,
            secs,
            nanos,
        });
    })?;
    Ok((entries, dedup.into_vec()))
}

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn put_bytes(buf: &mut Vec<u8>, b: &[u8]) {
    put_u64(buf, b.len() as u64);
    buf.extend_from_slice(b);
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|e| *e <= self.bytes.len());
        match end {
            Some(end) => {
                let slice = &self.bytes[self.pos..end];
                self.pos = end;
                Ok(slice)
            }
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated manifest",
            )),
        }
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = usize::try_from(self.u64()?)
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated manifest"))?;
        self.take(len)
    }
}

fn write_index(path: &Path, manifest_digest: &Digest) -> io::Result<()> {
    // Pid + nonce temp name: a fixed name would let two writers interleave on
    // the same tmp file (the coarse workspace lock hides this today; the name
    // discipline makes it safe regardless — the same rule as CAS puts).
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), tmp_nonce()));
    // Crash-injection point: the index rename is the publish of a snapshot
    // generation — dying here leaves the previous generation live.
    anneal_core::crash_point("snapshot-index");
    fs::write(&tmp, manifest_digest.to_hex())?;
    fs::rename(&tmp, path)
}

fn read_index(path: &Path) -> io::Result<Option<Digest>> {
    match fs::read_to_string(path) {
        // Tolerant: a torn index (power loss between write and rename cannot
        // tear a *published* index, but corruption/bit-rot can) is a cold
        // start, not a build error — the accelerator degrade rule.
        Ok(hex) => Ok(Digest::from_hex(hex.trim()).ok()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Distinct temp names within a process so concurrent saves can't collide.
use std::sync::atomic::{AtomicU64, Ordering};
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
fn tmp_nonce() -> u64 {
    TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_corrupt_files_force_a_clean_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let store = SnapshotStore::open(tmp.path().join("slots")).unwrap();
        let dir = tmp.path().join("state");
        let dest = tmp.path().join("out");
        let key = Digest::of(b"state");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a"), b"good").unwrap();
        fs::write(dir.join("b"), b"last").unwrap();
        store.save(&cas, &key, &dir).unwrap();
        assert!(store.has_verified(&cas, &key).unwrap());
        let digest = Digest::of(b"last");
        let hex = digest.to_hex();
        let path = tmp
            .path()
            .join("cas/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        fs::write(path, b"oops").unwrap();
        for _ in 0..2 {
            assert!(!store.has_verified(&cas, &key).unwrap());
            assert!(!store.restore(&cas, &key, &dest).unwrap());
            assert!(!dest.exists());
            cas.remove_blob(&digest).unwrap();
        }
        store.save(&cas, &key, &dir).unwrap();
        assert!(store.restore(&cas, &key, &dest).unwrap());
        assert_eq!(fs::read(dest.join("b")).unwrap(), b"last");
    }

    #[test]
    fn save_restore_preserves_content_mode_and_nanosecond_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snap")).unwrap();

        // Build a source tree with a nested file and a specific mtime.
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("nested/b.bin"), [0u8, 1, 2, 3]).unwrap();
        let when = UNIX_EPOCH + Duration::new(1_000_000_000, 123_456_789);
        OpenOptions::new()
            .write(true)
            .open(src.join("a.txt"))
            .unwrap()
            .set_modified(when)
            .unwrap();

        let key = Digest::of(b"toolchain|lock|triple|debug");
        assert!(store.save(&cas, &key, &src).unwrap());

        let dst = tmp.path().join("dst");
        assert!(store.restore(&cas, &key, &dst).unwrap());

        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(dst.join("nested/b.bin")).unwrap(), [0u8, 1, 2, 3]);
        // Nanosecond mtime survives the round trip.
        let restored = fs::metadata(dst.join("a.txt")).unwrap().modified().unwrap();
        assert_eq!(restored, when);
    }

    #[test]
    fn restore_of_unknown_key_is_a_graceful_cold_start() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snap")).unwrap();
        let restored = store
            .restore(&cas, &Digest::of(b"never saved"), &tmp.path().join("out"))
            .unwrap();
        assert!(!restored, "cold start returns false, not an error");
    }

    #[test]
    fn save_is_a_noop_when_dir_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snap")).unwrap();
        let saved = store
            .save(&cas, &Digest::of(b"k"), &tmp.path().join("does-not-exist"))
            .unwrap();
        assert!(!saved);
    }

    #[test]
    fn save_absent_marks_slot_present_and_restores_without_creating_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snap")).unwrap();
        let key = Digest::of(b"optional-member-node-modules");

        store.save_absent(&cas, &key).unwrap();
        assert!(store.has(&key));

        let dst = tmp.path().join("should-not-exist");
        assert!(store.restore(&cas, &key, &dst).unwrap());
        assert!(!dst.exists(), "absent slot restore must not create dir");

        let slots = store.list_slots().unwrap();
        assert_eq!(slots.len(), 1);
        assert!(
            SnapshotStore::manifest_referenced_blobs(&cas, &slots[0].manifest)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn save_restore_handles_read_only_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snap")).unwrap();

        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let ro = src.join("readonly.toml");
        fs::write(&ro, b"key = 'val'\n").unwrap();
        let when = UNIX_EPOCH + Duration::new(1_700_000_000, 0);
        OpenOptions::new()
            .write(true)
            .open(&ro)
            .unwrap()
            .set_modified(when)
            .unwrap();
        fs::set_permissions(&ro, Permissions::from_mode(0o444)).unwrap();

        let key = Digest::of(b"readonly-snap");
        assert!(store.save(&cas, &key, &src).unwrap());

        let dst = tmp.path().join("dst");
        // Restore once into fresh dir, then restore again over existing read-only file.
        assert!(store.restore(&cas, &key, &dst).unwrap());
        assert!(store.restore(&cas, &key, &dst).unwrap());

        let meta = fs::metadata(dst.join("readonly.toml")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);
        assert_eq!(meta.modified().unwrap(), when);
    }

    fn cas_blob_path(cas_root: &Path, digest: &Digest) -> PathBuf {
        let hex = digest.to_hex();
        cas_root.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    #[test]
    fn corrupt_manifest_has_no_trustworthy_gc_references() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cas");
        let cas = Cas::open(&root).unwrap();
        let digest = cas.put(ABSENT_MANIFEST).unwrap();
        let path = cas_blob_path(&root, &digest);
        fs::write(&path, b"corrupt").unwrap();
        assert!(SnapshotStore::manifest_referenced_blobs(&cas, &digest)
            .unwrap()
            .is_empty());
        // A filesystem error still aborts the mark phase before sweeping.
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
        fs::create_dir(&path).unwrap();
        assert!(SnapshotStore::manifest_referenced_blobs(&cas, &digest).is_err());
    }

    #[test]
    fn snapshot_rejects_traversal_duplicates_and_symlink_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snap")).unwrap();
        let blob = cas.put(b"safe").unwrap();

        let mk_file = |p: &str| Entry {
            path: PathBuf::from(p),
            kind: EntryKind::File(blob),
            mode: 0o644,
            secs: 1,
            nanos: 0,
        };
        let mk_sym = |p: &str| Entry {
            path: PathBuf::from(p),
            kind: EntryKind::Symlink("/tmp".to_owned()),
            mode: 0o777,
            secs: 1,
            nanos: 0,
        };

        let malformed = [
            vec![mk_file("../escape")],
            vec![mk_file("/abs/escape")],
            vec![mk_file("a/b"), mk_file("a//b")],
            vec![mk_sym("a"), mk_file("a/escape")],
            vec![mk_file("a/escape"), mk_sym("a")],
            vec![mk_sym("a"), mk_file("a-b"), mk_file("a/escape")],
        ];

        for (i, entries) in malformed.into_iter().enumerate() {
            let manifest_digest = cas.put(&encode(&entries)).unwrap();
            let key = Digest::of(format!("bad-snap-{i}").as_bytes());
            write_index(&store.index_path(&key), &manifest_digest).unwrap();
            let dst = tmp.path().join(format!("dst-{i}"));

            assert!(!store.has_verified(&cas, &key).unwrap());
            assert!(!store.restore(&cas, &key, &dst).unwrap());
            assert!(!dst.exists(), "malformed snapshot must not create dst");
            assert!(
                SnapshotStore::manifest_referenced_blobs(&cas, &manifest_digest)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn snapshot_large_verification_handles_duplicates_no_memo_and_deterministic_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let cas_root = tmp.path().join("cas");
        let cas = Cas::open(&cas_root).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snap")).unwrap();

        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let mut digests = Vec::new();
        for i in 0..160u32 {
            let payload = format!("snap-payload-{i:04}");
            fs::write(src.join(format!("f_{i:04}.dat")), &payload).unwrap();
            digests.push(Digest::of(payload.as_bytes()));
        }
        for i in 0..24u32 {
            fs::write(src.join(format!("dup_{i:04}.dat")), "snap-payload-0000").unwrap();
        }

        let key = Digest::of(b"large-snap");
        assert!(store.save(&cas, &key, &src).unwrap());
        assert!(store.has_verified(&cas, &key).unwrap());

        // Corrupt the last distinct blob: must fail preflight without memoization and not touch dst.
        let last = *digests.last().unwrap();
        let last_path = cas_blob_path(&cas_root, &last);
        let last_bytes = fs::read(&last_path).unwrap();
        fs::write(&last_path, b"corrupt").unwrap();
        let bad_dst = tmp.path().join("bad-dst");
        assert!(!store.has_verified(&cas, &key).unwrap());
        assert!(!store.restore(&cas, &key, &bad_dst).unwrap());
        assert!(!bad_dst.exists());

        // Restore valid content and confirm deterministic error precedence across parallel path.
        fs::write(&last_path, &last_bytes).unwrap();
        assert!(store.has_verified(&cas, &key).unwrap());

        // Note: `collect()` sorts file names lexicographically, so `dup_*` (blob 0) comes first,
        // then `f_0000.dat` (dup of blob 0), `f_0001.dat` (blob 1), ..., `f_0159.dat` (blob 159).
        let early = digests[2];
        let late = digests[140];
        let early_path = cas_blob_path(&cas_root, &early);
        let late_path = cas_blob_path(&cas_root, &late);
        let early_bytes = fs::read(&early_path).unwrap();
        let late_bytes = fs::read(&late_path).unwrap();

        // Missing early + symlink-tampered late => Ok(false) deterministically.
        fs::remove_file(&early_path).unwrap();
        fs::remove_file(&late_path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &late_path).unwrap();
        for _ in 0..10 {
            assert!(!store.has_verified(&cas, &key).unwrap());
        }

        // Symlink-tampered early + missing late => Err(InvalidData) deterministically.
        fs::remove_file(&late_path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &early_path).unwrap();
        for _ in 0..10 {
            let err = store.has_verified(&cas, &key).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }

        // Repair both blobs and verify full restore succeeds.
        fs::remove_file(&early_path).unwrap();
        fs::write(&early_path, &early_bytes).unwrap();
        fs::write(&late_path, &late_bytes).unwrap();
        let ok_dst = tmp.path().join("ok-dst");
        assert!(store.restore(&cas, &key, &ok_dst).unwrap());
        assert_eq!(
            fs::read(ok_dst.join("f_0159.dat")).unwrap(),
            b"snap-payload-0159"
        );
        assert_eq!(
            fs::read(ok_dst.join("dup_0023.dat")).unwrap(),
            b"snap-payload-0000"
        );
    }
}
