//! `anneal-cas` — the content-addressed store (§3.4).
//!
//! A deep module: the public surface is `open` / [`Cas::put`] / [`Cas::get`] /
//! [`Cas::has`] / [`Cas::link_into`]. Everything about *how* blobs are stored —
//! the on-disk directory layout, prefix sharding, atomic writes, and the
//! hardlink-vs-copy fallback — is hidden.
//!
//! ## Why `link_into` lives here, not in the materializer
//!
//! The materializer (`anneal-exec`) decides *which* inputs go *where* in a sandbox.
//! But getting bytes from a CAS blob onto the filesystem cheaply depends on the
//! blob's real on-disk path and on which volume the store lives — both private to
//! this module. So the CAS owns the *mechanism* ([`Cas::link_into`], including the
//! cross-filesystem copy fallback proven necessary in Spike B), and never learns
//! about sandboxes. The materializer never sees a path. This keeps the storage
//! layout fully hidden behind a narrow interface.
//!
//! ## Protecting the store from materialized inputs
//!
//! A materialized input must not be a route to corrupting the immutable store.
//!
//! * **macOS (APFS):** inputs are placed with `clonefile(2)` — a copy-on-write clone
//!   on a *separate inode*. A write to the input COWs and never touches the CAS blob,
//!   and because it is a distinct inode we can also mark it read-only (`0444`) without
//!   affecting the blob. This also sidesteps the per-inode hardlink-limit concern of
//!   Spike B (no shared inode at all).
//! * **Linux/other:** inputs are hardlinked (shared inode) or copied across
//!   filesystems. The CAS does not chmod hardlinks because that would mutate the blob's
//!   own inode; sealed Linux execution protects the shared inode by overmounting each
//!   declared input read-only in the sandbox.
//!
//! Both fall back to a copy across filesystems / on non-CoW volumes.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anneal_core::{Digest, DigestHasher};

/// `EXDEV` ("cross-device link") errno — 18 on Linux. A hardlink across filesystems
/// fails with this; we fall back to a copy (Spike B finding §4).
#[cfg(not(target_os = "macos"))]
const EXDEV: i32 = 18;

/// Disambiguates temp file names within a process so concurrent `put`s don't collide.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How a blob was placed into the destination by [`Cas::link_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// Hardlinked — O(1), shares the inode with the CAS blob (Linux common case).
    Hardlinked,
    /// Copy-on-write clone — O(1), a separate inode sharing storage (APFS). A write
    /// to the input COWs and cannot corrupt the CAS blob.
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
        fs::create_dir_all(&objects)?;
        let cache_path = memo_path.into();
        if let Some(parent) = cache_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let digest_cache = Mutex::new(load_digest_cache(&cache_path));
        Ok(Cas {
            objects,
            cache_path,
            digest_cache,
            reads: AtomicU64::new(0),
        })
    }

    /// Store `bytes`, returning their content address. Idempotent: storing the same
    /// content twice writes once. Writes are atomic (temp file + rename) so a
    /// concurrent reader never observes a partial blob.
    pub fn put(&self, bytes: &[u8]) -> io::Result<Digest> {
        let digest = Digest::of(bytes);
        let path = self.blob_path(&digest);
        if path.exists() {
            return Ok(digest);
        }
        let shard = path.parent().expect("blob path always has a shard parent");
        fs::create_dir_all(shard)?;

        let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = shard.join(format!(".tmp.{}.{}", std::process::id(), nonce));
        fs::write(&tmp, bytes)?;
        // Crash-injection point: die after the data is written but before the
        // rename publishes it — the "orphaned tmp debris" crash state.
        anneal_core::crash_point("blob-put");
        match fs::rename(&tmp, &path) {
            Ok(()) => Ok(digest),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                // A racing `put` of identical content may have created it first;
                // that is success, not failure (content-addressing makes them equal).
                if path.exists() {
                    Ok(digest)
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Stream bytes from `reader` directly into a temporary blob file while
    /// computing their SHA-256 digest, enforcing a hard `max_bytes` ceiling,
    /// and verifying the result equals `expected` **before** committing the
    /// blob into the store.
    ///
    /// Never buffers the entire payload in memory, and removes the staging
    /// file on any I/O error, size overflow, or digest mismatch.
    pub fn put_verified_reader<R: io::Read>(
        &self,
        expected: &Digest,
        mut reader: R,
        max_bytes: u64,
    ) -> io::Result<()> {
        let path = self.blob_path(expected);
        if path.exists() {
            return Ok(());
        }
        let shard = path.parent().expect("blob path always has a shard parent");
        fs::create_dir_all(shard)?;

        let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = shard.join(format!(".tmp.{}.{}", std::process::id(), nonce));

        let write_result = (|| -> io::Result<Digest> {
            let mut file = fs::File::create(&tmp)?;
            let mut hasher = DigestHasher::new();
            let mut buf = [0u8; 64 * 1024];
            let mut total: u64 = 0;
            loop {
                let n = reader.read(&mut buf)?;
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
                file.write_all(&buf[..n])?;
            }
            file.flush()?;
            Ok(hasher.finalize())
        })();

        let actual = match write_result {
            Ok(d) => d,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };

        if actual != *expected {
            let _ = fs::remove_file(&tmp);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("blob digest mismatch: expected {expected}, got {actual}"),
            ));
        }

        anneal_core::crash_point("blob-put");
        match fs::rename(&tmp, &path) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if path.exists() {
                    Ok(())
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Open a stored blob for streaming reads, or return `Ok(None)` if absent.
    pub fn open_blob(&self, digest: &Digest) -> io::Result<Option<fs::File>> {
        match fs::File::open(self.blob_path(digest)) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Ingest a file *from disk* into the store, returning its content address — the
    /// cached form of `cas.put(&fs::read(path)?)`.
    ///
    /// Reading and SHA-256-ing a file scales with its size and, across a whole input
    /// tree, dominates analysis on a file-heavy repo (vendored deps = thousands of
    /// files). So we cache `(path, mtime, size, ctime, inode) → digest`: if the
    /// file's identity matches a prior ingest *and* that blob is still in the store,
    /// we return the cached digest after only a `stat` — never touching the file
    /// body. On any mismatch (or a missing blob — the cache self-heals against
    /// GC/corruption) we fall back to the full read+hash and refresh the entry.
    ///
    /// ctime is the memo's hardening (see [`CacheEntry`]): it moves on every
    /// content write and cannot be restored by user code, so a same-size,
    /// same-mtime replacement cannot reuse a stale digest.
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

        // Fast path: a matching identity whose blob is still present.
        if let Some(id) = identity {
            let cached = self.digest_cache.lock().unwrap().entries.get(path).copied();
            if let Some(e) = cached {
                if e.matches(id) && self.has(&e.digest) {
                    return Ok(e.digest);
                }
            }
        }

        // Slow path: read + hash + store, then record the identity for next time.
        self.reads.fetch_add(1, Ordering::Relaxed);
        let digest = if output && meta.len() >= 256 * 1024 {
            // Clone-only here. On a volume without CoW, hash before writing
            // so an existing blob incurs no redundant file copy.
            match self.ingest_cow(path, false) {
                Ok((digest, _, _)) => digest,
                Err(_) => self.put(&fs::read(path)?)?,
            }
        } else {
            self.put(&fs::read(path)?)?
        };
        if let Some(id) = identity {
            let mut cache = self.digest_cache.lock().unwrap();
            cache
                .entries
                .insert(path.to_path_buf(), CacheEntry::from_identity(id, digest));
            cache.dirty = true;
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
        let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self.cache_path.with_file_name(format!(
            ".digest-cache.tmp.{}.{}",
            std::process::id(),
            nonce
        ));
        fs::write(&tmp, &buf)?;
        fs::rename(&tmp, &self.cache_path)?;
        cache.dirty = false;
        Ok(())
    }

    /// Fetch the bytes for `digest`, or `None` if absent.
    pub fn get(&self, digest: &Digest) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.blob_path(digest)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether `digest` is present in the store.
    pub fn has(&self, digest: &Digest) -> bool {
        self.blob_path(digest).exists()
    }

    /// Place the blob for `digest` at `dest`, creating parent directories. O(1) via a
    /// CoW clone (macOS/APFS) or a hardlink (elsewhere), falling back to a copy across
    /// filesystems. Errors if the blob is absent. See the module docs for how this
    /// keeps a materialized input from corrupting the store.
    pub fn link_into(&self, digest: &Digest, dest: &Path) -> io::Result<LinkKind> {
        let src = self.blob_path(digest);
        if !src.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("CAS blob {digest} not present"),
            ));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        place_blob(&src, dest)
    }

    /// Place a **writable** copy-on-write clone of `digest` at `dest`, creating parent
    /// directories and replacing any existing file at `dest`.
    ///
    /// Uses `clonefile(2)` on macOS/APFS and `ioctl(FICLONE)` on Linux Btrfs/XFS so
    /// multiple warm `target/deps/*.rlib` trees share physical disk blocks with the
    /// CAS blob (~0 extra bytes), falling back to a copy on non-CoW/cross-device
    /// filesystems. **Never hardlinks**, so mutations by Cargo/rustc can never corrupt
    /// the immutable CAS blob.
    pub fn clone_writable_into(
        &self,
        digest: &Digest,
        dest: &Path,
        executable: bool,
    ) -> io::Result<LinkKind> {
        self.clone_private_into(digest, dest, true, executable)
    }

    pub fn clone_private_into(
        &self,
        digest: &Digest,
        dest: &Path,
        writable: bool,
        executable: bool,
    ) -> io::Result<LinkKind> {
        let src = self.blob_path(digest);
        if !src.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("CAS blob {digest} not present"),
            ));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // `clonefile(2)` fails with `EEXIST` if `dest` already exists (common in
        // warm `target/debug/deps/` directories). Remove any stale file first.
        match fs::remove_file(dest) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mode = match (writable, executable) {
            (true, true) => 0o755,
            (true, false) => 0o644,
            (false, true) => 0o555,
            (false, false) => 0o444,
        };
        cow_core::clone_writable(&src, dest, mode, true).map(Into::into)
    }

    /// Ingest a freshly produced file `src` into the CAS using a copy-on-write
    /// clone when the filesystem supports it (1× physical disk blocks even on
    /// first build), hashing the **private cloned temp file** before atomically
    /// committing it so CAS immutability holds even if `src` is later mutated.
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
    /// A first occurrence seeds the CAS. Only a verified duplicate is replaced.
    /// The caller must own the directory and exclude writers throughout.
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

    fn ingest_cow(&self, src: &Path, allow_copy: bool) -> io::Result<(Digest, LinkKind, bool)> {
        fs::create_dir_all(&self.objects)?;
        let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .objects
            .join(format!(".tmp.cow.{}.{}", std::process::id(), nonce));

        let kind = cow_core::transfer(src, &tmp, allow_copy)?.into();

        // Stream-hash the private clone (immune to TOCTOU races on `src` and
        // bounded RAM even for 100+ MiB `.rlib`s).
        let digest = match hash_file_streaming(&tmp) {
            Ok(d) => d,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };

        let path = self.blob_path(&digest);
        let commit = || -> io::Result<bool> {
            if path.exists() {
                return Ok(true);
            }
            fs::create_dir_all(path.parent().expect("blob has a shard parent"))?;
            anneal_core::crash_point("blob-put");
            // Publish exclusively so concurrent identical compiles converge
            // on the same donor. Both names are private to the CAS.
            match fs::hard_link(&tmp, &path) {
                Ok(()) => Ok(false),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(true),
                Err(_) if allow_copy => fs::rename(&tmp, &path).map(|_| false),
                Err(e) => Err(e),
            }
        };
        let result = commit();
        let _ = fs::remove_file(&tmp);
        result.map(|existed| (digest, kind, existed))
    }

    /// Enumerate all committed blobs currently in the CAS. Ignores temp files
    /// (`.tmp.*`) and non-hex entries. Used by store stats and mark-and-sweep GC.
    pub fn list_blobs(&self) -> io::Result<Vec<BlobMeta>> {
        let mut out = Vec::new();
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
                    continue;
                }
                let mut hex = String::with_capacity(64);
                hex.push_str(prefix);
                hex.push_str(rest);
                let Ok(digest) = Digest::from_hex(&hex) else {
                    continue;
                };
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

    /// The on-disk path of a blob: `objects/<first 2 hex>/<remaining 62 hex>`.
    /// Prefix sharding keeps any one directory from growing without bound. Private:
    /// the layout is an implementation detail callers must not depend on.
    fn blob_path(&self, digest: &Digest) -> PathBuf {
        let hex = digest.to_hex();
        self.objects.join(&hex[..2]).join(&hex[2..])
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

/// Place a blob at `dest` using the cheapest store-safe mechanism for the platform.
///
/// macOS/APFS: `clonefile` (copy-on-write, distinct inode) then mark read-only. A
/// write to the input COWs, so the store blob is never mutated.
#[cfg(target_os = "macos")]
fn place_blob(src: &Path, dest: &Path) -> io::Result<LinkKind> {
    use std::os::unix::fs::PermissionsExt;
    let kind = cow_core::transfer(src, dest, true)?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o444))?;
    Ok(kind.into())
}

/// Linux/other: hardlink (shared inode), copy across filesystems. The shared inode is
/// left as-is; sealed Linux execution overmounts declared inputs read-only.
#[cfg(not(target_os = "macos"))]
fn place_blob(src: &Path, dest: &Path) -> io::Result<LinkKind> {
    match fs::hard_link(src, dest) {
        Ok(()) => Ok(LinkKind::Hardlinked),
        Err(e) if e.raw_os_error() == Some(EXDEV) => {
            fs::copy(src, dest)?;
            Ok(LinkKind::Copied)
        }
        Err(e) => Err(e),
    }
}

/// Hash a file directly, bypassing metadata caches and without ingesting it.
pub fn hash_file_streaming(path: &Path) -> io::Result<Digest> {
    use std::io::Read as _;
    let mut file = fs::File::open(path)?;
    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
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
        // An existing blob with a matching name but different bytes must never win.
        fs::write(cas.blob_path(&digest), vec![2; data.len()]).unwrap();
        assert!(!cas.dedup_artifact(&first).unwrap());
        assert_eq!(fs::read(first).unwrap(), data);
    }

    #[test]
    fn put_get_round_trip_and_addressing() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();

        let digest = cas.put(b"hello world").unwrap();
        assert_eq!(digest, Digest::of(b"hello world"));
        assert!(cas.has(&digest));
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
    fn link_into_places_content() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let digest = cas.put(b"materialize me").unwrap();

        let dest = dir.path().join("sandbox/nested/file.txt");
        let kind = cas.link_into(&digest, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"materialize me");

        use std::os::unix::fs::MetadataExt;
        let src_ino = fs::metadata(cas.blob_path(&digest)).unwrap().ino();
        let dest_ino = fs::metadata(&dest).unwrap().ino();

        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(kind, LinkKind::Cloned);
            assert_ne!(src_ino, dest_ino, "a CoW clone is a distinct inode");
            let mode = fs::metadata(&dest).unwrap().permissions().mode();
            assert_eq!(mode & 0o222, 0, "materialized input is read-only");
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(kind, LinkKind::Hardlinked);
            assert_eq!(src_ino, dest_ino, "hardlink shares the inode");
        }
    }

    /// The store must survive a misbehaving action that writes to its inputs. On
    /// APFS, copy-on-write guarantees this even if the read-only bit is cleared.
    #[cfg(target_os = "macos")]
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

        // The clone diverged; the store blob is intact.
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

        // Unchanged file (same mtime + size): a cache hit, no second read.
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
        let mut streamed_back = Vec::new();
        io::Read::read_to_end(
            &mut cas.open_blob(&expected).unwrap().unwrap(),
            &mut streamed_back,
        )
        .unwrap();
        assert_eq!(streamed_back, payload);

        // Digest mismatch is rejected and not admitted to the CAS.
        let other = Digest::of(b"expected-something-else");
        let err = cas
            .put_verified_reader(&other, io::Cursor::new(b"poisoned"), 1024)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!cas.has(&other));

        // Payload exceeding max_bytes is rejected and not admitted.
        let too_big = Digest::of(b"0123456789");
        let err = cas
            .put_verified_reader(&too_big, io::Cursor::new(b"0123456789"), 5)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!cas.has(&too_big));
    }
}
