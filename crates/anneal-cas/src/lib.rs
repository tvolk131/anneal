//! `anneal-cas` — the content-addressed store (§3.4).
//!
//! A deep module: the public surface is `open` / [`Cas::put`] / [`Cas::get`] /
//! [`Cas::has`] / [`Cas::has_verified`] / [`Cas::link_into`]. Everything about
//! *how* blobs are stored — the on-disk directory layout, prefix sharding,
//! atomic writes, SHA-256 verification, and CoW-clone-vs-copy fallback — is
//! hidden.
//!
//! ## Integrity by default
//!
//! Every read, stream-open, materialization, and existing-object put verifies
//! SHA-256 against the addressed [`Digest`] in bounded memory (64 KiB
//! streaming chunks) and guards against symlinks, non-regular entries, and
//! TOCTOU races:
//!
//! * **Reads & materialization** ([`Cas::get`], [`Cas::open_blob`],
//!   [`Cas::verify_blob`], [`Cas::link_into`], [`Cas::clone_writable_into`],
//!   [`Cas::clone_private_into`]) fail with a typed [`CorruptionError`]
//!   (detectable via [`is_corruption`], with `io::ErrorKind::InvalidData`) on
//!   SHA-256 mismatch and **never** silently delete a corrupt blob without a
//!   verified replacement.
//! * **Writes & imports** ([`Cas::put`], [`Cas::put_verified_reader`],
//!   [`Cas::put_file_cow`], [`Cas::ingest_file`], [`Cas::ingest_warm_output`],
//!   [`Cas::dedup_artifact`]) verify any existing object at the target address
//!   and atomically replace a corrupt **regular** file via temp-file +
//!   `rename`, while refusing to follow or overwrite symlinks or non-regular
//!   entries.
//! * **Presence probes**: [`Cas::has`] remains a cheap metadata-only check
//!   (no file reads or hashing); [`Cas::has_verified`] verifies SHA-256 and
//!   returns `Ok(false)` on missing or corrupt blobs while propagating genuine
//!   I/O or structural errors.
//!
//! ## Protecting the store from materialized inputs
//!
//! A materialized input must not be a route to corrupting the immutable store.
//! [`Cas::link_into`], [`Cas::clone_writable_into`], and
//! [`Cas::clone_private_into`] never hardlink to a CAS blob inode: they prefer
//! an O(1) copy-on-write reflink (`clonefile(2)` on macOS APFS,
//! `ioctl(FICLONE)` on Linux Btrfs/XFS) on a distinct inode and fall back to a
//! single-pass verified streaming copy across filesystems or on non-CoW
//! volumes. Every materialized file has its own inode, so writes or `chmod` on
//! the destination can never mutate the CAS blob.

mod batch;
mod sys;

pub use batch::verify_members;

#[cfg(test)]
mod integrity_tests;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anneal_core::{Digest, DigestHasher};

use crate::sys::{
    create_unique_temp, ensure_missing_or_regular, ensure_real_dir, format_digest_hex,
    is_clone_unsupported, is_link_unsupported, next_temp_path, open_regular_nofollow,
    verify_real_dir_if_present, IoBufGuard, ObjectsDir, TempFileGuard, STREAM_BUF_BYTES,
};

/// Files at or below this size are buffered during `put_file_streaming` so a
/// hit against an existing valid CAS object avoids writing a temp file while
/// keeping memory strictly bounded.
const SMALL_FILE_THRESHOLD: usize = 256 * 1024;

/// Upper bound on initial `Vec::with_capacity` hint in [`Cas::get`] so corrupt
/// or sparse file metadata cannot trigger an oversized upfront allocation.
const GET_CAPACITY_HINT_CAP: u64 = 1024 * 1024;

/// Typed error wrapped inside an [`io::Error`] (`ErrorKind::InvalidData`) when
/// a CAS blob's bytes fail SHA-256 integrity verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorruptionError {
    pub expected: Digest,
    pub actual: Digest,
}

impl std::fmt::Display for CorruptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "corrupt CAS blob {}: SHA-256 mismatch (got {})",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for CorruptionError {}

/// Returns `true` when `err` represents a typed CAS SHA-256 digest mismatch.
///
/// Genuine I/O errors (such as `NotFound`, `PermissionDenied`, or `EIO`),
/// non-regular/symlink store tampering errors, and size-limit violations return
/// `false`.
pub fn is_corruption(err: &io::Error) -> bool {
    corruption_error(err).is_some()
}

/// Downcasts `err` to [`CorruptionError`] when it was produced by a CAS
/// SHA-256 digest mismatch.
pub fn corruption_error(err: &io::Error) -> Option<&CorruptionError> {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<CorruptionError>())
}

fn corruption_io_error(expected: Digest, actual: Digest) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        CorruptionError { expected, actual },
    )
}

/// How a blob was placed into the destination by [`Cas::link_into`],
/// [`Cas::clone_writable_into`], or [`Cas::clone_private_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// Hardlinked — shares an inode with the source. Retained for API
    /// compatibility; [`Cas::link_into`] avoids hardlinking CAS blobs so
    /// materialized files cannot expose a writable CAS inode.
    Hardlinked,
    /// Copy-on-write clone — O(1), a separate inode sharing storage
    /// (APFS `clonefile` / Linux `FICLONE`). A write to the destination COWs
    /// and cannot corrupt the CAS blob.
    Cloned,
    /// Copied — destination was on a different filesystem / non-CoW volume.
    Copied,
}

impl From<cow_core::CloneKind> for LinkKind {
    fn from(kind: cow_core::CloneKind) -> Self {
        match kind {
            cow_core::CloneKind::Cloned => Self::Cloned,
            cow_core::CloneKind::Copied => Self::Copied,
        }
    }
}

/// Metadata for one blob stored in the CAS, returned by [`Cas::list_blobs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobMeta {
    pub digest: Digest,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

// Writers name staging files with a positive decimal PID and a decimal
// counter. Reject extensions, signs, leading zeroes and out-of-range fields.
fn staging_suffix(suffix: &str) -> bool {
    let Some((pid, nonce)) = suffix.split_once('.') else {
        return false;
    };
    pid.parse::<u32>()
        .is_ok_and(|n| n > 0 && n.to_string() == pid)
        && nonce.parse::<u64>().is_ok_and(|n| n.to_string() == nonce)
}

/// Result of inspecting an existing on-disk entry at `blob_path(digest)`.
enum ExistingBlob {
    /// No object exists at the path.
    Missing,
    /// Regular file whose SHA-256 matches `digest`.
    Valid,
    /// Regular file whose SHA-256 does not match `digest`. Safe to atomically
    /// replace via `rename` with verified bytes.
    CorruptRegular,
}

/// One `(file-identity → digest)` record. The identity is
/// `(mtime, size, ctime, inode)`; a match lets [`Cas::ingest_file`] return the
/// digest without re-reading or re-hashing the file body.
///
/// `ctime` (inode change time) is the hardening against the classic
/// same-size/same-mtime replacement (TODO.md P0): mtime can be restored by
/// whoever rewrites the file, but **ctime cannot be set by user code** — every
/// content write moves it — so a swapped-in body at an identical mtime and size
/// still misses the memo and is re-hashed. `inode` additionally catches a
/// replace-by-rename that lands on a fresh inode.
#[derive(Debug, Clone, Copy)]
struct CacheEntry {
    mtime_nanos: u128,
    size: u64,
    /// Unix `(ctime_secs, ctime_nanos)`; `None` where the platform has no ctime
    /// (then the memo falls back to the historical mtime+size trade-off).
    ctime: Option<(i64, u32)>,
    inode: u64,
    digest: Digest,
}

/// The in-memory digest cache, loaded from `<root>/digest-cache` on open and persisted
/// (atomically) on flush/drop. `dirty` avoids rewriting an unchanged cache.
#[derive(Default)]
struct DigestCache {
    entries: HashMap<PathBuf, CacheEntry>,
    dirty: bool,
}

/// A content-addressed store rooted at a directory.
pub struct Cas {
    /// `<root>/objects` — all blobs live under here, prefix-sharded.
    objects: PathBuf,
    /// Pinned handle to `<root>/objects` for zero-alloc, symlink-safe relative
    /// opens (`openat`/`openat2`).
    objects_dir: ObjectsDir,
    /// `<root>/digest-cache` — the persisted `(path,mtime,size) → digest` table.
    cache_path: PathBuf,
    /// The digest cache (see [`Cas::ingest_file`]). A local, rebuildable optimization.
    digest_cache: Mutex<DigestCache>,
    /// Count of files actually read+hashed (digest-cache misses) — observability for the
    /// benchmark and tests; the whole point of the cache is to keep this low on rebuilds.
    reads: AtomicU64,
}

impl Cas {
    /// Open (creating if necessary) a store rooted at `root`, with the digest
    /// memo at `<root>/digest-cache`. The single-root convenience; the anneal
    /// store layout uses [`Cas::open_split`] to keep the memo on the
    /// machine-local side (`docs/proposals/anneal-store.md` §2).
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        Self::open_split(root.join("objects"), root.join("digest-cache"))
    }

    /// Open (creating if necessary) a store whose blobs live under
    /// `objects_root` and whose digest memo is the file `memo_path`. Split so a
    /// transportable blob tree and a machine-bound memo can live on opposite
    /// sides of the store/local layout boundary.
    pub fn open_split(
        objects_root: impl Into<PathBuf>,
        memo_path: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        let objects = objects_root.into();
        if !verify_real_dir_if_present(&objects)? {
            fs::create_dir_all(&objects)?;
            ensure_real_dir(&objects)?;
        }
        let objects_dir = ObjectsDir::open(&objects)?;
        let cache_path = memo_path.into();
        if let Some(parent) = cache_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let digest_cache = Mutex::new(load_digest_cache(&cache_path));
        Ok(Cas {
            objects,
            objects_dir,
            cache_path,
            digest_cache,
            reads: AtomicU64::new(0),
        })
    }

    /// Store `bytes`, returning their content address. Idempotent: if an
    /// existing regular blob at `digest` already verifies to `digest`, no write
    /// occurs. If an existing regular blob is corrupt, it is atomically
    /// replaced with the verified bytes. Refuses to follow or replace symlinks
    /// or non-regular entries.
    pub fn put(&self, bytes: &[u8]) -> io::Result<Digest> {
        let digest = Digest::of(bytes);
        if matches!(self.inspect_existing_blob(&digest)?, ExistingBlob::Valid) {
            return Ok(digest);
        }
        self.write_verified_bytes_and_commit(&digest, bytes)?;
        Ok(digest)
    }

    /// Stream bytes from `reader` directly into a temporary blob file while
    /// computing their SHA-256 digest, enforcing a hard `max_bytes` ceiling,
    /// and verifying the result equals `expected` **before** committing the
    /// blob into the store.
    ///
    /// If a regular blob already exists at `expected`, its SHA-256 is verified
    /// first: a valid blob returns `Ok(())` without consuming `reader`, while a
    /// corrupt regular blob is atomically replaced once `reader` has been
    /// verified. Never buffers the entire payload in memory, removes the
    /// staging file on any I/O error, size overflow, or digest mismatch, and
    /// never deletes an existing corrupt blob if replacement fails.
    pub fn put_verified_reader<R: io::Read>(
        &self,
        expected: &Digest,
        mut reader: R,
        max_bytes: u64,
    ) -> io::Result<()> {
        if matches!(self.inspect_existing_blob(expected)?, ExistingBlob::Valid) {
            return Ok(());
        }
        let path = self.blob_path(expected);
        let shard = path.parent().expect("blob path always has a shard parent");
        ensure_real_dir(&self.objects)?;
        ensure_real_dir(shard)?;

        let (mut tmp_guard, mut tmp_file) = create_unique_temp(shard, ".tmp")?;
        let mut hasher = DigestHasher::new();
        let mut buf_guard = IoBufGuard::acquire();
        let buf = buf_guard.as_mut_slice();
        let mut total: u64 = 0;
        loop {
            let n = reader.read(buf)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("blob exceeds max size limit ({max_bytes} bytes)"),
                ));
            }
            hasher.update(&buf[..n]);
            tmp_file.write_all(&buf[..n])?;
        }
        drop(buf_guard);
        tmp_file.flush()?;
        drop(tmp_file);

        let actual = hasher.finalize();
        if actual != *expected {
            return Err(corruption_io_error(*expected, actual));
        }

        self.commit_verified_tmp(&mut tmp_guard, expected)?;
        Ok(())
    }

    /// Open a stored blob for streaming reads after verifying its SHA-256 in
    /// bounded memory on the opened regular file descriptor, or return
    /// `Ok(None)` if absent.
    ///
    /// Returns a typed [`CorruptionError`] (`is_corruption(&err) == true`) on
    /// SHA-256 mismatch without deleting the blob, and `InvalidData`
    /// (`is_corruption(&err) == false`) if the CAS entry is a symlink or
    /// non-regular file.
    pub fn open_blob(&self, digest: &Digest) -> io::Result<Option<fs::File>> {
        let Some((mut file, _size)) = self.open_existing_blob_with_size(digest)? else {
            return Ok(None);
        };
        verify_file_digest(&mut file, digest)?;
        file.seek(io::SeekFrom::Start(0))?;
        Ok(Some(file))
    }

    /// Ingest a file *from disk* into the store, returning its content address — the
    /// cached form of streaming `path` into the CAS.
    ///
    /// Reading and SHA-256-ing a file scales with its size and, across a whole input
    /// tree, dominates analysis on a file-heavy repo (vendored deps = thousands of
    /// files). So we cache `(path, mtime, size, ctime, inode) → digest`: if the
    /// file's identity matches a prior ingest *and* that blob verifies in the store,
    /// we return the cached digest without reading `path`. On any identity mismatch,
    /// missing blob, or corrupt regular blob, we stream-read `path` in bounded
    /// memory, atomically heal/store the blob, and refresh the entry.
    pub fn ingest_file(&self, path: &Path) -> io::Result<Digest> {
        self.ingest_cached(path, false)
    }

    /// For completed files at stable, locked warm paths only. Cold verification
    /// always reads the output independently. Avoid a second physical copy of
    /// large binaries when the store supports reflinks.
    pub fn ingest_warm_output(&self, path: &Path) -> io::Result<Digest> {
        self.ingest_cached(path, true)
    }

    fn ingest_cached(&self, path: &Path, output: bool) -> io::Result<Digest> {
        let meta = fs::metadata(path)?;
        let identity = file_identity(&meta);

        // Fast path: a matching file identity whose CAS blob still verifies.
        if let Some(id) = identity {
            let cached = self.digest_cache.lock().unwrap().entries.get(path).copied();
            if let Some(e) = cached {
                if e.matches(id)
                    && matches!(self.inspect_existing_blob(&e.digest)?, ExistingBlob::Valid)
                {
                    return Ok(e.digest);
                }
            }
        }

        // Slow path: read + hash + store in bounded memory, then record the
        // identity if the source file did not change while being read.
        self.reads.fetch_add(1, Ordering::Relaxed);
        let digest = if output
            && meta.len() >= SMALL_FILE_THRESHOLD as u64
            && fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
        {
            // Clone-only here. On a volume without CoW, stream-ingest in
            // bounded memory without duplicating the whole file in RAM.
            match self.ingest_cow(path, false) {
                Ok((digest, _, _)) => digest,
                Err(e) if is_clone_unsupported(&e) => self.put_file_streaming(path)?,
                Err(e) => return Err(e),
            }
        } else {
            self.put_file_streaming(path)?
        };
        if let Some(id) = identity {
            let still_matches = fs::metadata(path)
                .ok()
                .and_then(|m| file_identity(&m))
                .is_some_and(|after| {
                    after.mtime_nanos == id.mtime_nanos
                        && after.size == id.size
                        && after.ctime == id.ctime
                        && after.inode == id.inode
                });
            if still_matches {
                let mut cache = self.digest_cache.lock().unwrap();
                cache
                    .entries
                    .insert(path.to_path_buf(), CacheEntry::from_identity(id, digest));
                cache.dirty = true;
            }
        }
        Ok(digest)
    }

    /// Number of files actually read+hashed via [`ingest_file`](Cas::ingest_file) — i.e.
    /// digest-cache misses. A no-op rebuild should report ~0.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Persist the digest cache atomically (temp + rename). A no-op if nothing changed
    /// since the last flush. Best-effort on drop; callers may invoke it explicitly.
    pub fn flush(&self) -> io::Result<()> {
        let mut cache = self.digest_cache.lock().unwrap();
        if !cache.dirty {
            return Ok(());
        }
        let mut buf = String::new();
        for (path, e) in &cache.entries {
            // Source paths never contain newlines; a non-UTF-8 path that round-trips
            // lossily just misses the cache next time (safe — a re-hash, not an error).
            // A missing ctime serializes as `-` (platforms without one).
            let (ct_secs, ct_nanos) = match e.ctime {
                Some((s, n)) => (s.to_string(), n.to_string()),
                None => ("-".to_owned(), "-".to_owned()),
            };
            let _ = writeln!(
                buf,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                e.mtime_nanos,
                e.size,
                ct_secs,
                ct_nanos,
                e.inode,
                e.digest.to_hex(),
                path.display()
            );
        }
        let parent = self
            .cache_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let (mut tmp_guard, mut tmp_file) = create_unique_temp(parent, ".digest-cache.tmp")?;
        tmp_file.write_all(buf.as_bytes())?;
        tmp_file.flush()?;
        drop(tmp_file);
        fs::rename(tmp_guard.path(), &self.cache_path)?;
        tmp_guard.disarm();
        cache.dirty = false;
        Ok(())
    }

    /// Fetch the verified bytes for `digest`, or `None` if absent.
    ///
    /// Reads and hashes the opened regular file descriptor in a single pass.
    /// Returns a typed [`CorruptionError`] (`is_corruption(&err) == true`) on
    /// SHA-256 mismatch without deleting the corrupt blob.
    pub fn get(&self, digest: &Digest) -> io::Result<Option<Vec<u8>>> {
        let Some((file, size_hint)) = self.open_existing_blob_with_size(digest)? else {
            return Ok(None);
        };
        let (bytes, actual) = read_file_and_hash(&file, size_hint)?;
        if actual != *digest {
            return Err(corruption_io_error(*digest, actual));
        }
        Ok(Some(bytes))
    }

    /// Re-read a blob in bounded memory and verify its SHA-256 matches
    /// `digest`. Returns `Err(NotFound)` if absent, a typed [`CorruptionError`]
    /// (`is_corruption(&err) == true`) on mismatch without deleting the blob,
    /// and propagates symlink/non-regular or genuine I/O errors.
    pub fn verify_blob(&self, digest: &Digest) -> io::Result<()> {
        let Some((mut file, _size)) = self.open_existing_blob_with_size(digest)? else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("CAS blob {digest} not present"),
            ));
        };
        verify_file_digest(&mut file, digest)
    }

    /// Size for output reporting only. No bytes are read or returned, and
    /// this must never be used to decide whether a cached result is reusable.
    pub fn blob_size(&self, digest: &Digest) -> io::Result<Option<u64>> {
        Ok(self
            .open_existing_blob_with_size(digest)?
            .map(|(_file, size)| size))
    }

    /// Cheap metadata-only presence check (no file reads or hashing). Refuses
    /// to follow symlinks and returns `false` for non-regular entries.
    pub fn has(&self, digest: &Digest) -> bool {
        let path = self.blob_path(digest);
        let Some(shard) = path.parent() else {
            return false;
        };
        fs::symlink_metadata(&self.objects).is_ok_and(|m| m.is_dir())
            && fs::symlink_metadata(shard).is_ok_and(|m| m.is_dir())
            && fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
    }

    /// Check whether `digest` is present in the store **and** its on-disk bytes
    /// verify to `digest` (streamed in bounded memory).
    ///
    /// Returns `Ok(true)` when present and valid, `Ok(false)` when missing or
    /// when a regular blob fails SHA-256 verification (without deleting the
    /// corrupt blob), and propagates genuine I/O or structural errors (e.g.
    /// `PermissionDenied`, `EIO`, or symlink/non-regular tampering).
    pub fn has_verified(&self, digest: &Digest) -> io::Result<bool> {
        match self.inspect_existing_blob(digest)? {
            ExistingBlob::Valid => Ok(true),
            ExistingBlob::Missing | ExistingBlob::CorruptRegular => Ok(false),
        }
    }

    /// Place a verified, read-only (`0444`), private copy of the blob for
    /// `digest` at `dest`, creating parent directories. Uses an O(1) CoW clone
    /// when supported and falls back to a single-pass verified streaming copy
    /// otherwise — never hardlinking to a CAS blob inode so writes or `chmod`
    /// on `dest` cannot corrupt the store.
    ///
    /// Fails with `NotFound` if the blob is absent, `AlreadyExists` if `dest`
    /// already exists (without overwriting or following a symlink at `dest`),
    /// or a typed [`CorruptionError`] (`is_corruption(&err) == true`) on
    /// SHA-256 mismatch without leaving partial/corrupt files at `dest`.
    pub fn link_into(&self, digest: &Digest, dest: &Path) -> io::Result<LinkKind> {
        self.materialize_verified(digest, dest, 0o444, false, false)
    }

    /// Export to a new user-owned path. Verify the private staged bytes
    /// before publishing and refuse to overwrite a destination, even in a race.
    pub fn export_into(&self, digest: &Digest, dest: &Path, executable: bool) -> io::Result<()> {
        let mode = if executable { 0o700 } else { 0o600 };
        self.materialize_verified(digest, dest, mode, false, true)?;
        Ok(())
    }

    /// Place a **writable**, verified copy-on-write clone of `digest` at
    /// `dest`, creating parent directories and atomically replacing any
    /// existing file at `dest`.
    ///
    /// Uses `clonefile(2)` on macOS/APFS and `ioctl(FICLONE)` on Linux
    /// Btrfs/XFS so multiple warm `target/deps/*.rlib` trees share physical
    /// disk blocks with the CAS blob (~0 extra bytes), falling back to a
    /// single-pass verified streaming copy on non-CoW/cross-device filesystems.
    /// **Never hardlinks**, so mutations by Cargo/rustc can never corrupt the
    /// immutable CAS blob.
    pub fn clone_writable_into(
        &self,
        digest: &Digest,
        dest: &Path,
        executable: bool,
    ) -> io::Result<LinkKind> {
        self.clone_private_into(digest, dest, true, executable)
    }

    /// Place a verified private copy of `digest` at `dest` with the requested
    /// writability and executable bits, refreshing mtime and atomically
    /// replacing any existing file at `dest`. Never hardlinks to the CAS blob
    /// and never leaves a corrupt file at `dest` if verification fails.
    pub fn clone_private_into(
        &self,
        digest: &Digest,
        dest: &Path,
        writable: bool,
        executable: bool,
    ) -> io::Result<LinkKind> {
        let mode = match (writable, executable) {
            (true, true) => 0o755,
            (true, false) => 0o644,
            (false, true) => 0o555,
            (false, false) => 0o444,
        };
        self.materialize_verified(digest, dest, mode, true, true)
    }

    /// Ingest a freshly produced file `src` into the CAS using a copy-on-write
    /// clone when the filesystem supports it (1× physical disk blocks even on
    /// first build), hashing the **private cloned temp file** (or hashing
    /// during the single-pass copy fallback) before atomically committing it so
    /// CAS immutability holds even if `src` is later mutated. Existing corrupt
    /// regular blobs at the computed digest are atomically replaced.
    pub fn put_file_cow(&self, src: &Path) -> io::Result<(Digest, LinkKind)> {
        self.ingest_cow(src, true)
            .map(|(digest, kind, _)| (digest, kind))
    }

    /// Check once per batch before reading artifacts on a non-reflink volume.
    pub fn supports_sharing(&self, dir: &Path) -> bool {
        matches!(
            cow_core::probe_cow_support(&self.objects, dir),
            Ok(cow_core::CloneKind::Cloned)
        )
    }

    /// Intern an idle, private build output without creating a cache record.
    /// A first occurrence (or repair of a corrupt regular blob) seeds the CAS.
    /// Only a verified duplicate is replaced. The caller must own the
    /// directory and exclude writers throughout.
    pub fn dedup_artifact(&self, src: &Path) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let original = fs::symlink_metadata(src)?;
        if !original.is_file()
            || original.nlink() != 1
            || original.mode() & 0o7111 != 0
            || original.len() == 0
        {
            return Ok(false);
        }
        let (digest, _, existed) = self.ingest_cow(src, false)?;
        if !existed {
            return Ok(false);
        }
        cow_core::share_identical(&self.blob_path(&digest), src, &original)
    }

    /// Enumerate all committed blobs currently in the CAS. Ignores temp files
    /// (`.tmp.*`), symlinks, and non-hex entries. Used by store stats and
    /// mark-and-sweep GC.
    pub fn list_blobs(&self) -> io::Result<Vec<BlobMeta>> {
        self.list_blobs_with_staging(|_| {})
    }

    /// Also visit private staging names during the same shard walk. A name
    /// alone does not imply a regular file or an abandoned write. The GC
    /// caller checks both under its exclusive store lock before removal.
    pub fn list_blobs_with_staging(
        &self,
        mut visit: impl FnMut(PathBuf),
    ) -> io::Result<Vec<BlobMeta>> {
        let mut out = Vec::new();
        if !verify_real_dir_if_present(&self.objects)? {
            return Ok(out);
        }
        let shards = match fs::read_dir(&self.objects) {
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
            if prefix
                .strip_prefix(".tmp.cow.")
                .or_else(|| prefix.strip_prefix(".tmp.stream."))
                .is_some_and(staging_suffix)
            {
                visit(shard_entry.path());
                continue;
            }
            if prefix.len() != 2 || !shard_entry.file_type()?.is_dir() {
                continue;
            }
            for blob_entry in fs::read_dir(shard_entry.path())? {
                let blob_entry = blob_entry?;
                let file_name = blob_entry.file_name();
                let Some(rest) = file_name.to_str() else {
                    continue;
                };
                if rest.starts_with('.') || rest.len() != 62 {
                    if rest.strip_prefix(".tmp.").is_some_and(staging_suffix)
                        && prefix
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    {
                        visit(blob_entry.path());
                    }
                    continue;
                }
                let mut hex = String::with_capacity(64);
                hex.push_str(prefix);
                hex.push_str(rest);
                let Ok(digest) = Digest::from_hex(&hex) else {
                    continue;
                };
                if !blob_entry.file_type().is_ok_and(|ft| ft.is_file()) {
                    continue;
                }
                let meta = match blob_entry.metadata() {
                    Ok(m) if m.is_file() => m,
                    _ => continue,
                };
                out.push(BlobMeta {
                    digest,
                    size: meta.len(),
                    modified: meta.modified().ok(),
                });
            }
        }
        Ok(out)
    }

    /// Remove a blob from the CAS. Returns `true` if the blob existed and was
    /// removed, `false` if it was already absent. Only call under exclusive store
    /// ownership (e.g. `WorkspaceGuard::gc`) after verifying the blob is unreferenced.
    pub fn remove_blob(&self, digest: &Digest) -> io::Result<bool> {
        let path = self.blob_path(digest);
        let shard = path.parent().expect("blob path always has a shard parent");
        if !verify_real_dir_if_present(&self.objects)? || !verify_real_dir_if_present(shard)? {
            return Ok(false);
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("CAS object path {} is not a regular file", path.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                let _ = fs::remove_dir(shard);
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Open an existing regular CAS blob for reading without following symlinks
    /// at `objects`, the shard directory, or the blob leaf, and without
    /// blocking on FIFOs. Returns the opened file and its `fstat` byte size.
    fn open_existing_blob_with_size(&self, digest: &Digest) -> io::Result<Option<(fs::File, u64)>> {
        self.objects_dir.open_blob(&self.objects, digest)
    }

    /// Inspect and verify any existing entry at `blob_path(digest)`.
    fn inspect_existing_blob(&self, digest: &Digest) -> io::Result<ExistingBlob> {
        let Some((mut file, _size)) = self.open_existing_blob_with_size(digest)? else {
            return Ok(ExistingBlob::Missing);
        };
        match verify_file_digest(&mut file, digest) {
            Ok(()) => Ok(ExistingBlob::Valid),
            Err(e) if is_corruption(&e) => Ok(ExistingBlob::CorruptRegular),
            Err(e) => Err(e),
        }
    }

    /// Write already-hashed `bytes` to a private temp file in the shard and
    /// commit it via [`Self::commit_verified_tmp`].
    fn write_verified_bytes_and_commit(&self, digest: &Digest, bytes: &[u8]) -> io::Result<bool> {
        let path = self.blob_path(digest);
        let shard = path.parent().expect("blob path always has a shard parent");
        ensure_real_dir(&self.objects)?;
        ensure_real_dir(shard)?;

        let (mut tmp_guard, mut tmp_file) = create_unique_temp(shard, ".tmp")?;
        tmp_file.write_all(bytes)?;
        tmp_file.flush()?;
        drop(tmp_file);
        self.commit_verified_tmp(&mut tmp_guard, digest)
    }

    /// Publish a private, already-verified temporary file into `blob_path(digest)`.
    ///
    /// Returns `Ok(true)` if an existing valid regular blob was already present
    /// and kept; returns `Ok(false)` if `tmp_guard` was published (into a
    /// missing slot or atomically replacing a corrupt regular blob). Never
    /// overwrites symlinks or non-regular entries.
    fn commit_verified_tmp(
        &self,
        tmp_guard: &mut TempFileGuard,
        digest: &Digest,
    ) -> io::Result<bool> {
        let path = self.blob_path(digest);
        let shard = path.parent().expect("blob path always has a shard parent");
        ensure_real_dir(&self.objects)?;
        ensure_real_dir(shard)?;

        // Crash-injection point: die after verified data is staged but before
        // publishing it — the "orphaned tmp debris" crash state.
        anneal_core::crash_point("blob-put");

        for _ in 0..4 {
            // Attempt exclusive publish via hard_link first: never overwrites
            // an existing entry, never replaces a symlink, and lets concurrent
            // identical puts converge on one donor inode. Both names are
            // internal to the CAS and `tmp_guard` unlinks the temp name on drop.
            match fs::hard_link(tmp_guard.path(), &path) {
                Ok(()) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) if is_link_unsupported(&e) => {
                    return match self.inspect_existing_blob(digest)? {
                        ExistingBlob::Valid => Ok(true),
                        ExistingBlob::Missing | ExistingBlob::CorruptRegular => {
                            ensure_real_dir(&self.objects)?;
                            ensure_real_dir(shard)?;
                            ensure_missing_or_regular(&path)?;
                            fs::rename(tmp_guard.path(), &path)?;
                            tmp_guard.disarm();
                            Ok(false)
                        }
                    };
                }
                Err(e) => return Err(e),
            }

            // Something already existed at `path`; verify it before deciding.
            match self.inspect_existing_blob(digest)? {
                ExistingBlob::Valid => return Ok(true),
                ExistingBlob::Missing => {
                    // Disappeared concurrently (e.g. GC); retry publish.
                    continue;
                }
                ExistingBlob::CorruptRegular => {
                    // Atomically replace the corrupt regular file with our
                    // verified staging file. Re-verify directory and target
                    // entry types right before rename.
                    ensure_real_dir(&self.objects)?;
                    ensure_real_dir(shard)?;
                    ensure_missing_or_regular(&path)?;
                    fs::rename(tmp_guard.path(), &path)?;
                    tmp_guard.disarm();
                    return Ok(false);
                }
            }
        }

        // Final fallback after repeated concurrent disappearance/recreation.
        match self.inspect_existing_blob(digest)? {
            ExistingBlob::Valid => Ok(true),
            ExistingBlob::Missing | ExistingBlob::CorruptRegular => {
                ensure_real_dir(&self.objects)?;
                ensure_real_dir(shard)?;
                ensure_missing_or_regular(&path)?;
                fs::rename(tmp_guard.path(), &path)?;
                tmp_guard.disarm();
                Ok(false)
            }
        }
    }

    /// Stream-ingest `path` into the CAS in bounded memory (<= 256 KiB RAM),
    /// hashing in a single pass and immune to mid-ingest mutations of `path`.
    fn put_file_streaming(&self, path: &Path) -> io::Result<Digest> {
        let mut src_file = fs::File::open(path)?;
        let mut hasher = DigestHasher::new();
        let mut small = Vec::new();
        let mut buf_guard = IoBufGuard::acquire();
        let buf = buf_guard.as_mut_slice();

        loop {
            let n = src_file.read(buf)?;
            if n == 0 {
                // Entire file fit in SMALL_FILE_THRESHOLD: avoid creating a
                // temp file when an existing valid blob already exists.
                drop(buf_guard);
                let digest = hasher.finalize();
                if matches!(self.inspect_existing_blob(&digest)?, ExistingBlob::Valid) {
                    return Ok(digest);
                }
                self.write_verified_bytes_and_commit(&digest, &small)?;
                return Ok(digest);
            }
            hasher.update(&buf[..n]);
            if small.len().saturating_add(n) <= SMALL_FILE_THRESHOLD {
                small.extend_from_slice(&buf[..n]);
                continue;
            }

            // File exceeds SMALL_FILE_THRESHOLD: spill to a private CAS temp
            // file and continue streaming in 64 KiB chunks.
            ensure_real_dir(&self.objects)?;
            let (mut tmp_guard, mut tmp_file) = create_unique_temp(&self.objects, ".tmp.stream")?;
            tmp_file.write_all(&small)?;
            small.clear();
            small.shrink_to_fit();
            tmp_file.write_all(&buf[..n])?;
            loop {
                let m = src_file.read(buf)?;
                if m == 0 {
                    break;
                }
                hasher.update(&buf[..m]);
                tmp_file.write_all(&buf[..m])?;
            }
            drop(buf_guard);
            tmp_file.flush()?;
            drop(tmp_file);
            let digest = hasher.finalize();
            self.commit_verified_tmp(&mut tmp_guard, &digest)?;
            return Ok(digest);
        }
    }

    fn ingest_cow(&self, src: &Path, allow_copy: bool) -> io::Result<(Digest, LinkKind, bool)> {
        ensure_real_dir(&self.objects)?;
        if !fs::symlink_metadata(src)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("source path {} is not a regular file", src.display()),
            ));
        }

        // First attempt O(1) CoW reflink into a private CAS temp file.
        let mut clone_attempt = None;
        for _ in 0..64 {
            let tmp_path = next_temp_path(&self.objects, ".tmp.cow");
            match cow_core::transfer(src, &tmp_path, false) {
                Ok(kind) => {
                    clone_attempt = Some(Ok((TempFileGuard::new(tmp_path), LinkKind::from(kind))));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    clone_attempt = Some(Err(e));
                    break;
                }
            }
        }

        let (mut tmp_guard, digest, kind) = match clone_attempt {
            Some(Ok((tmp_guard, kind))) => {
                // Stream-hash the private clone (immune to TOCTOU races on
                // `src` and bounded RAM even for 100+ MiB artifacts).
                let (mut cloned, _meta) =
                    open_regular_nofollow(tmp_guard.path())?.ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            "staged CoW temp file disappeared before hashing",
                        )
                    })?;
                let digest = hash_reader_streaming(&mut cloned)?;
                drop(cloned);
                (tmp_guard, digest, kind)
            }
            Some(Err(e)) if allow_copy && is_clone_unsupported(&e) => {
                // Non-CoW fallback: stream-copy and SHA-256 hash in a single
                // pass (no second read over the temp file).
                let (mut src_file, src_meta) = match open_regular_nofollow(src) {
                    Ok(Some(pair)) => pair,
                    Ok(None) => {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("source path {} not found", src.display()),
                        ));
                    }
                    Err(open_err) if open_err.kind() == io::ErrorKind::InvalidData => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("source path {} is not a regular file", src.display()),
                        ));
                    }
                    Err(open_err) => return Err(open_err),
                };
                let src_perms = src_meta.permissions();
                let (tmp_guard, mut tmp_file) = create_unique_temp(&self.objects, ".tmp.cow")?;
                let digest = copy_and_hash_streaming(&mut src_file, &mut tmp_file)?;
                tmp_file.set_permissions(src_perms)?;
                tmp_file.flush()?;
                drop(tmp_file);
                (tmp_guard, digest, LinkKind::Copied)
            }
            Some(Err(e)) => return Err(e),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "unable to allocate unique CoW temp file in {}",
                        self.objects.display()
                    ),
                ));
            }
        };

        let existed = self.commit_verified_tmp(&mut tmp_guard, &digest)?;
        Ok((digest, kind, existed))
    }

    /// Stage a verified private copy of `digest` in `dest`'s parent directory
    /// and atomically publish it at `dest`.
    ///
    /// * On CoW filesystems: O(1) reflink to a private staging file, then
    ///   one bounded-memory streaming SHA-256 verification pass on the private
    ///   staged inode (zero TOCTOU).
    /// * On non-CoW / cross-device filesystems: single-pass streaming copy +
    ///   SHA-256 hash directly from the `O_NOFOLLOW | O_NONBLOCK` blob fd into
    ///   the private staging file (no double read).
    /// * Never hardlinks to the CAS blob inode.
    /// * Never leaves corrupt or partial bytes at `dest`.
    fn materialize_verified(
        &self,
        digest: &Digest,
        dest: &Path,
        mode: u32,
        replace_existing: bool,
        refresh_mtime: bool,
    ) -> io::Result<LinkKind> {
        let Some((src_file, _size)) = self.open_existing_blob_with_size(digest)? else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("CAS blob {digest} not present"),
            ));
        };

        let dest_parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let (mut staged_guard, kind) =
            stage_verified_from_fd(src_file, digest, dest_parent, mode, refresh_mtime)?;

        if replace_existing {
            fs::rename(staged_guard.path(), dest)?;
            staged_guard.disarm();
        } else {
            // Prefer an atomic no-replace rename, with an exclusive link
            // fallback. A check followed by ordinary rename could clobber
            // a concurrent writer on a filesystem without hard links.
            let staged = tempfile::TempPath::try_from_path(staged_guard.path())?;
            staged_guard.disarm();
            staged.persist_noclobber(dest).map_err(|err| err.error)?;
        }

        Ok(kind)
    }

    /// The on-disk path of a blob: `objects/<first 2 hex>/<remaining 62 hex>`.
    /// Prefix sharding keeps any one directory from growing without bound. Private:
    /// the layout is an implementation detail callers must not depend on.
    fn blob_path(&self, digest: &Digest) -> PathBuf {
        let hex = format_digest_hex(digest);
        let hex_str = std::str::from_utf8(&hex).expect("hex digits are ASCII");
        let mut path = PathBuf::with_capacity(self.objects.as_os_str().len() + 66);
        path.push(&self.objects);
        path.push(&hex_str[..2]);
        path.push(&hex_str[2..]);
        path
    }
}

impl Drop for Cas {
    /// Persist the digest cache on the way out (best-effort; it is rebuildable, so a
    /// flush failure or a crash just costs a re-hash on the next build).
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl CacheEntry {
    fn from_identity(id: FileIdentity, digest: Digest) -> Self {
        CacheEntry {
            mtime_nanos: id.mtime_nanos,
            size: id.size,
            ctime: id.ctime,
            inode: id.inode,
            digest,
        }
    }

    fn matches(&self, id: FileIdentity) -> bool {
        self.mtime_nanos == id.mtime_nanos
            && self.size == id.size
            && self.ctime == id.ctime
            && self.inode == id.inode
    }
}

/// The stat-derived identity of one file: `(mtime-nanoseconds, size, ctime,
/// inode)`, or `None` if the platform can't give a stable mtime (then we always
/// read+hash — safe, just not cached).
#[derive(Debug, Clone, Copy)]
struct FileIdentity {
    mtime_nanos: u128,
    size: u64,
    ctime: Option<(i64, u32)>,
    inode: u64,
}

fn file_identity(meta: &fs::Metadata) -> Option<FileIdentity> {
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(FileIdentity {
        mtime_nanos: mtime,
        size: meta.len(),
        ctime: ctime_of(meta),
        inode: inode_of(meta),
    })
}

#[cfg(unix)]
fn ctime_of(meta: &fs::Metadata) -> Option<(i64, u32)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.ctime(), meta.ctime_nsec() as u32))
}

#[cfg(not(unix))]
fn ctime_of(_meta: &fs::Metadata) -> Option<(i64, u32)> {
    None
}

#[cfg(unix)]
fn inode_of(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn inode_of(_meta: &fs::Metadata) -> u64 {
    0
}

/// Load the digest cache from disk. A missing/corrupt file, or any unparseable
/// line, is tolerated: the entry is simply dropped (worst case, a re-hash — the
/// memo's format is deliberately unpromised; changing it costs one re-hash pass,
/// never correctness). Format per line:
/// `<mtime_nanos>\t<size>\t<ctime_secs>\t<ctime_nanos>\t<inode>\t<digest_hex>\t<path>`
/// with `-` for a missing ctime field.
fn load_digest_cache(path: &Path) -> DigestCache {
    let mut entries = HashMap::new();
    if let Ok(text) = fs::read_to_string(path) {
        for line in text.lines() {
            let mut parts = line.splitn(7, '\t');
            let (Some(mt), Some(sz), Some(cts), Some(ctn), Some(ino), Some(dg), Some(p)) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                continue;
            };
            let ctime = match (cts, ctn) {
                ("-", "-") => None,
                (secs, nanos) => match (secs.parse::<i64>(), nanos.parse::<u32>()) {
                    (Ok(secs), Ok(nanos)) => Some((secs, nanos)),
                    _ => continue,
                },
            };
            let (Ok(mtime_nanos), Ok(size), Ok(inode), Ok(digest)) = (
                mt.parse::<u128>(),
                sz.parse::<u64>(),
                ino.parse::<u64>(),
                Digest::from_hex(dg),
            ) else {
                continue;
            };
            entries.insert(
                PathBuf::from(p),
                CacheEntry {
                    mtime_nanos,
                    size,
                    ctime,
                    inode,
                    digest,
                },
            );
        }
    }
    DigestCache {
        entries,
        dirty: false,
    }
}

/// Stage a private verified copy of already-opened `src_file` in `dest_parent`.
///
/// On macOS APFS: uses `fclonefileat(2)` directly from the verified source fd
/// (immune to path rename/symlink races and without extra `lstat`s), then
/// hashes the private staged inode.
/// On Linux: creates the staging file once (`O_RDWR | O_CREAT | O_EXCL`),
/// attempts `ioctl(FICLONE)` directly from `src_file`, and either verifies the
/// same open fd (`Cloned`) or streams into it in one pass (`Copied`) without
/// unlinking/recreating temp files or reopening `src`.
fn stage_verified_from_fd(
    mut src_file: fs::File,
    digest: &Digest,
    dest_parent: &Path,
    mode: u32,
    refresh_mtime: bool,
) -> io::Result<(TempFileGuard, LinkKind)> {
    use std::os::unix::fs::PermissionsExt;

    #[cfg(target_os = "macos")]
    {
        let mut created_parent = false;
        let mut clone_attempt = None;
        for _ in 0..64 {
            let staged_path = next_temp_path(dest_parent, ".anneal-cas-stage");
            match crate::sys::fclonefile_from_fd(&src_file, &staged_path) {
                Ok(()) => {
                    clone_attempt = Some(Ok(TempFileGuard::new(staged_path)));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound && !created_parent => {
                    fs::create_dir_all(dest_parent)?;
                    created_parent = true;
                    continue;
                }
                Err(e) => {
                    clone_attempt = Some(Err(e));
                    break;
                }
            }
        }
        match clone_attempt {
            Some(Ok(staged_guard)) => {
                drop(src_file);
                let (mut staged_file, staged_meta) = open_regular_nofollow(staged_guard.path())?
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            "staged materialized file disappeared before verification",
                        )
                    })?;
                verify_file_digest(&mut staged_file, digest)?;
                if refresh_mtime {
                    staged_file.set_modified(SystemTime::now())?;
                }
                let target_mode = mode & 0o777;
                if (staged_meta.permissions().mode() & 0o7777) != target_mode {
                    staged_file.set_permissions(fs::Permissions::from_mode(target_mode))?;
                }
                drop(staged_file);
                return Ok((staged_guard, LinkKind::Cloned));
            }
            Some(Err(e)) if is_clone_unsupported(&e) => {
                if !created_parent {
                    fs::create_dir_all(dest_parent)?;
                }
            }
            Some(Err(e)) => return Err(e),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "unable to allocate unique staging file in {}",
                        dest_parent.display()
                    ),
                ));
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let (staged_guard, mut staged_file) =
            match crate::sys::create_unique_temp_rw(dest_parent, ".anneal-cas-stage") {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(dest_parent)?;
                    crate::sys::create_unique_temp_rw(dest_parent, ".anneal-cas-stage")?
                }
                Err(e) => return Err(e),
            };
        match crate::sys::ficlone_from_fd(&src_file, &staged_file) {
            Ok(()) => {
                drop(src_file);
                verify_file_digest(&mut staged_file, digest)?;
                if refresh_mtime {
                    staged_file.set_modified(SystemTime::now())?;
                }
                staged_file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
                drop(staged_file);
                Ok((staged_guard, LinkKind::Cloned))
            }
            Err(e) if is_clone_unsupported(&e) => {
                let actual = copy_and_hash_streaming(&mut src_file, &mut staged_file)?;
                staged_file.flush()?;
                if actual != *digest {
                    return Err(corruption_io_error(*digest, actual));
                }
                if refresh_mtime {
                    staged_file.set_modified(SystemTime::now())?;
                }
                staged_file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
                drop(staged_file);
                Ok((staged_guard, LinkKind::Copied))
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let (staged_guard, mut staged_file) =
            match create_unique_temp(dest_parent, ".anneal-cas-stage") {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(dest_parent)?;
                    create_unique_temp(dest_parent, ".anneal-cas-stage")?
                }
                Err(e) => return Err(e),
            };
        let actual = copy_and_hash_streaming(&mut src_file, &mut staged_file)?;
        staged_file.flush()?;
        if actual != *digest {
            return Err(corruption_io_error(*digest, actual));
        }
        if refresh_mtime {
            staged_file.set_modified(SystemTime::now())?;
        }
        staged_file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
        drop(staged_file);
        Ok((staged_guard, LinkKind::Copied))
    }
}

/// Read directly into the result vector and hash only newly read bytes.
/// A concurrent truncate or append must not turn a size hint into EOF.
fn read_file_and_hash(file: &fs::File, size_hint: u64) -> io::Result<(Vec<u8>, Digest)> {
    let cap = size_hint.saturating_add(1).min(GET_CAPACITY_HINT_CAP) as usize;
    let mut bytes = Vec::with_capacity(cap);
    let mut hasher = DigestHasher::new();
    loop {
        if bytes.len() == bytes.capacity() {
            bytes.reserve(STREAM_BUF_BYTES);
        }
        let start = bytes.len();
        let n = rustix::io::retry_on_intr(|| {
            rustix::io::read(file, rustix::buffer::spare_capacity(&mut bytes))
        })?;
        if n == 0 {
            return Ok((bytes, hasher.finalize()));
        }
        hasher.update(&bytes[start..]);
    }
}

/// Hash a reader to EOF without consulting the digest cache.
pub fn hash_reader_streaming<R: io::Read>(reader: &mut R) -> io::Result<Digest> {
    let mut buf_guard = IoBufGuard::acquire();
    let buf = buf_guard.as_mut_slice();
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            return Ok(Digest::of(&buf[..filled]));
        }
        filled += n;
    }
    let mut hasher = DigestHasher::new();
    hasher.update(&buf[..filled]);
    loop {
        let n = reader.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn copy_and_hash_streaming<R: io::Read, W: io::Write>(
    reader: &mut R,
    writer: &mut W,
) -> io::Result<Digest> {
    let mut buf_guard = IoBufGuard::acquire();
    let buf = buf_guard.as_mut_slice();
    let mut hasher = DigestHasher::new();
    loop {
        let n = reader.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
    }
    Ok(hasher.finalize())
}

fn verify_file_digest(file: &mut fs::File, expected: &Digest) -> io::Result<()> {
    let actual = hash_reader_streaming(file)?;
    if actual != *expected {
        return Err(corruption_io_error(*expected, actual));
    }
    Ok(())
}

/// Hash a file directly, bypassing metadata caches and without ingesting it.
pub fn hash_file_streaming(path: &Path) -> io::Result<Digest> {
    let mut file = fs::File::open(path)?;
    hash_reader_streaming(&mut file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_capture_skips_unchanged_binaries_and_recovers_after_gc() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path().join("store")).unwrap();
        let output = dir.path().join("app");
        let bytes = vec![7; 1024 * 1024];
        fs::write(&output, &bytes).unwrap();
        let first = cas.ingest_warm_output(&output).unwrap();
        assert_eq!(first, Digest::of(&bytes));
        assert_eq!(cas.ingest_warm_output(&output).unwrap(), first);
        assert_eq!(cas.reads(), 1);
        #[cfg(target_os = "macos")]
        assert!(
            cow_core::measure_disk_usage(&[dir.path().to_owned()], None, None).duplicate_bytes
                >= bytes.len() as u64
        );
        let time = output.metadata().unwrap().modified().unwrap();
        let next = dir.path().join("new");
        fs::write(&next, vec![6; bytes.len()]).unwrap();
        fs::File::open(&next).unwrap().set_modified(time).unwrap();
        fs::rename(next, &output).unwrap();
        let second = cas.ingest_warm_output(&output).unwrap();
        assert_ne!(first, second);
        assert_eq!(cas.get(&first).unwrap().unwrap(), bytes);
        cas.remove_blob(&second).unwrap();
        assert_eq!(cas.ingest_warm_output(&output).unwrap(), second);
        assert!(cas.has(&second));
        assert_eq!(cas.reads(), 3);
    }

    #[test]
    fn dedup_seeds_only_on_cow_and_never_aliases_writable_outputs() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cas = Cas::open(root.join("store")).unwrap();
        let data = vec![1; 131072];
        let first = root.join("first.rlib");
        let second = root.join("second.rlib");
        fs::write(&first, &data).unwrap();
        fs::write(&second, &data).unwrap();
        let alias = root.join("alias");
        symlink(&first, &alias).unwrap();
        assert!(!cas.dedup_artifact(&alias).unwrap());
        fs::remove_file(&alias).unwrap();
        fs::hard_link(&first, &alias).unwrap();
        assert!(!cas.dedup_artifact(&first).unwrap());
        fs::remove_file(&alias).unwrap();
        assert!(cas.list_blobs().unwrap().is_empty());
        if !cas.supports_sharing(root) {
            assert!(cas.dedup_artifact(&first).is_err());
            assert!(cas.list_blobs().unwrap().is_empty());
            assert_eq!(fs::read(first).unwrap(), data);
            return;
        }
        assert!(!cas.dedup_artifact(&first).unwrap());
        let before = second.metadata().unwrap();
        assert!(cas.dedup_artifact(&second).unwrap());
        let after = second.metadata().unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_ne!(after.ino(), before.ino());
        assert_eq!(after.nlink(), 1);
        assert_eq!(cas.list_blobs().unwrap().len(), 1);
        let digest = Digest::of(&data);
        fs::write(&second, b"edit").unwrap();
        assert_eq!(fs::read(&first).unwrap(), data);
        assert_eq!(cas.get(&digest).unwrap().unwrap(), data);
        // An existing blob with a matching name but different bytes must never win,
        // and dedup heals the corrupt regular blob instead of sharing corrupt bytes.
        fs::write(cas.blob_path(&digest), vec![2; data.len()]).unwrap();
        assert!(!cas.dedup_artifact(&first).unwrap());
        assert_eq!(fs::read(first).unwrap(), data);
        assert_eq!(cas.get(&digest).unwrap().unwrap(), data);
    }

    #[test]
    fn put_get_round_trip_and_addressing() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();

        let digest = cas.put(b"hello world").unwrap();
        assert_eq!(digest, Digest::of(b"hello world"));
        assert!(cas.has(&digest));
        assert!(cas.has_verified(&digest).unwrap());
        assert_eq!(
            cas.get(&digest).unwrap().as_deref(),
            Some(&b"hello world"[..])
        );
    }

    #[test]
    fn bidirectional_cow_clone_preserves_blob_immutability_and_overwrites_stale_dest() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path().join("cas")).unwrap();
        let src = dir.path().join("libfoo.rlib");
        fs::write(&src, b"compiled-rlib-payload").unwrap();

        let (digest, store_kind) = cas.put_file_cow(&src).unwrap();
        assert_eq!(digest, Digest::of(b"compiled-rlib-payload"));
        // Mutating the original file must NOT corrupt the CAS blob.
        fs::write(&src, b"mutated-source").unwrap();
        assert_eq!(
            cas.get(&digest).unwrap().as_deref(),
            Some(&b"compiled-rlib-payload"[..])
        );

        let dest = dir.path().join("warm/deps/libfoo.rlib");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"stale-warm-artifact").unwrap();
        // Backdate the CAS blob's mtime to simulate an old cached crate; the
        // writable clone must still receive a fresh mtime for Cargo fingerprints.
        let old_time = SystemTime::now() - std::time::Duration::from_secs(7 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(cas.blob_path(&digest))
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let fetch_kind = cas.clone_writable_into(&digest, &dest, true).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"compiled-rlib-payload");
        let cloned_mtime = fs::metadata(&dest).unwrap().modified().unwrap();
        assert!(
            cloned_mtime > old_time + std::time::Duration::from_secs(3600),
            "clone_writable_into must refresh mtime on the cloned inode"
        );

        // Mutating the writable clone must NOT corrupt the CAS blob.
        fs::write(&dest, b"cargo-overwrote-me").unwrap();
        assert_eq!(
            cas.get(&digest).unwrap().as_deref(),
            Some(&b"compiled-rlib-payload"[..])
        );

        // On macOS APFS, both directions should CoW-clone when on the same volume.
        if cfg!(target_os = "macos") {
            assert_eq!(store_kind, LinkKind::Cloned);
            assert_eq!(fetch_kind, LinkKind::Cloned);
        }
    }

    #[test]
    fn get_absent_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let absent = Digest::of(b"never stored");
        assert!(!cas.has(&absent));
        assert!(!cas.has_verified(&absent).unwrap());
        assert_eq!(cas.get(&absent).unwrap(), None);
    }

    #[test]
    fn put_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let d1 = cas.put(b"dup").unwrap();
        let d2 = cas.put(b"dup").unwrap();
        assert_eq!(d1, d2);
    }

    #[test]
    fn link_into_places_content_on_private_readonly_inode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let digest = cas.put(b"materialize me").unwrap();

        let dest = dir.path().join("sandbox/nested/file.txt");
        let kind = cas.link_into(&digest, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"materialize me");

        let src_meta = fs::metadata(cas.blob_path(&digest)).unwrap();
        let dest_meta = fs::metadata(&dest).unwrap();
        assert_ne!(
            kind,
            LinkKind::Hardlinked,
            "link_into must not hardlink writable CAS blobs"
        );
        assert_ne!(
            src_meta.ino(),
            dest_meta.ino(),
            "materialized input must use a distinct inode"
        );
        assert_eq!(dest_meta.nlink(), 1);
        assert_eq!(
            dest_meta.permissions().mode() & 0o222,
            0,
            "materialized input is read-only"
        );

        #[cfg(target_os = "macos")]
        assert_eq!(kind, LinkKind::Cloned);
    }

    /// The store must survive a misbehaving action that writes to its inputs
    /// on every platform, even if the read-only bit is cleared.
    #[test]
    fn writing_through_a_materialized_input_cannot_corrupt_the_store() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let digest = cas.put(b"original").unwrap();

        let dest = dir.path().join("sandbox/in.txt");
        cas.link_into(&digest, &dest).unwrap();

        // Clear the read-only bit and overwrite — as a buggy build action might.
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&dest, b"corrupted!!!").unwrap();

        // The materialized file diverged; the store blob is intact.
        assert_eq!(fs::read(&dest).unwrap(), b"corrupted!!!");
        assert_eq!(cas.get(&digest).unwrap().as_deref(), Some(&b"original"[..]));

        // pnpm-style atomic replacement: write a temp file, then rename it over a
        // materialized input. The sandbox path changes; the CAS blob does not.
        let renamed_dest = dir.path().join("sandbox/renamed.txt");
        cas.link_into(&digest, &renamed_dest).unwrap();
        let tmp = dir.path().join("sandbox/renamed.txt.tmp");
        fs::write(&tmp, b"renamed!!!").unwrap();
        fs::rename(&tmp, &renamed_dest).unwrap();

        assert_eq!(fs::read(&renamed_dest).unwrap(), b"renamed!!!");
        assert_eq!(cas.get(&digest).unwrap().as_deref(), Some(&b"original"[..]));
    }

    #[test]
    fn link_into_missing_blob_errors() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let absent = Digest::of(b"absent");
        let err = cas.link_into(&absent, &dir.path().join("x")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!is_corruption(&err));
    }

    #[test]
    fn ingest_file_addresses_like_put_and_caches_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let f = dir.path().join("src.rs");
        fs::write(&f, b"fn main() {}").unwrap();

        let d1 = cas.ingest_file(&f).unwrap();
        assert_eq!(
            d1,
            Digest::of(b"fn main() {}"),
            "ingest addresses by content like put"
        );
        assert_eq!(cas.reads(), 1, "first ingest reads the file");

        // Unchanged file (same mtime + size): a cache hit, no second read of `f`.
        let d2 = cas.ingest_file(&f).unwrap();
        assert_eq!(d2, d1);
        assert_eq!(cas.reads(), 1, "an unchanged file is not re-read/re-hashed");
    }

    #[test]
    fn ingest_file_rehashes_when_content_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let f = dir.path().join("src.rs");
        fs::write(&f, b"v1").unwrap();
        let d1 = cas.ingest_file(&f).unwrap();

        // A real edit moves the mtime (and here the size) → cache miss → fresh digest.
        // Sleep a hair so the mtime is observably different even on coarse clocks.
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&f, b"v2 longer").unwrap();
        let d2 = cas.ingest_file(&f).unwrap();
        assert_ne!(d1, d2, "an edited file must produce a new digest");
        assert_eq!(d2, Digest::of(b"v2 longer"));
        assert_eq!(cas.reads(), 2, "the edit forces a re-read");
    }

    #[test]
    fn digest_cache_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("persisted");
        fs::write(&f, b"persisted").unwrap();

        let d = {
            let cas = Cas::open(dir.path().join("cas")).unwrap();
            let d = cas.ingest_file(&f).unwrap();
            cas.flush().unwrap();
            d
        };

        // A fresh Cas over the same root loads the cache: the unchanged file is a hit.
        let cas2 = Cas::open(dir.path().join("cas")).unwrap();
        let d2 = cas2.ingest_file(&f).unwrap();
        assert_eq!(d, d2);
        assert_eq!(
            cas2.reads(),
            0,
            "a persisted entry means no read after reopen"
        );
    }

    /// The P0 hardening: a content replacement that preserves both size and mtime
    /// must NOT reuse the memoized digest. ctime moves on every write and cannot
    /// be restored by user code, so the swap misses the memo and is re-hashed.
    #[cfg(unix)]
    #[test]
    fn same_size_same_mtime_replacement_is_rehashed() {
        use std::fs::OpenOptions;
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path().join("cas")).unwrap();
        let f = dir.path().join("src.rs");

        // v1: one byte, ingested and memoized.
        fs::write(&f, b"a").unwrap();
        let d1 = cas.ingest_file(&f).unwrap();
        assert_eq!(cas.reads(), 1);

        // Swap in v2 with the SAME size and the mtime restored to v1's.
        let meta = fs::metadata(&f).unwrap();
        let mtime = meta.modified().unwrap();
        let ctime_before = (meta.ctime(), meta.ctime_nsec());
        fs::write(&f, b"b").unwrap();
        // Restore mtime exactly; ctime is kernel-maintained and cannot be restored.
        OpenOptions::new()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let after = fs::metadata(&f).unwrap();
        assert_eq!(
            after.modified().unwrap(),
            mtime,
            "precondition: mtime equal"
        );
        assert_eq!(after.len(), meta.len(), "precondition: size equal");
        assert_ne!(
            (after.ctime(), after.ctime_nsec()),
            ctime_before,
            "precondition: ctime moved"
        );

        let d2 = cas.ingest_file(&f).unwrap();
        assert_eq!(cas.reads(), 2, "the swap must miss the memo and re-hash");
        assert_ne!(d1, d2);
        assert_eq!(d2, Digest::of(b"b"), "the fresh digest reflects v2");
    }

    #[test]
    fn put_verified_reader_streams_verifies_and_rejects_bad_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();

        // Valid multi-chunk payload streams and opens back cleanly.
        let payload: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
        let expected = Digest::of(&payload);
        cas.put_verified_reader(&expected, io::Cursor::new(&payload), 1024 * 1024)
            .unwrap();
        assert!(cas.has(&expected));
        assert!(cas.has_verified(&expected).unwrap());
        let mut streamed_back = Vec::new();
        io::Read::read_to_end(
            &mut cas.open_blob(&expected).unwrap().unwrap(),
            &mut streamed_back,
        )
        .unwrap();
        assert_eq!(streamed_back, payload);

        // Digest mismatch is rejected with a typed corruption error and not admitted.
        let other = Digest::of(b"expected-something-else");
        let err = cas
            .put_verified_reader(&other, io::Cursor::new(b"poisoned"), 1024)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(is_corruption(&err));
        assert!(!cas.has(&other));

        // Payload exceeding max_bytes is rejected (not a digest mismatch) and not admitted.
        let too_big = Digest::of(b"0123456789");
        let err = cas
            .put_verified_reader(&too_big, io::Cursor::new(b"0123456789"), 5)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!is_corruption(&err));
        assert!(!cas.has(&too_big));
    }
}
