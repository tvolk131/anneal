//! `anneal-store` — the one crate that owns the `.anneal/` directory
//! (`docs/proposals/anneal-store.md`).
//!
//! Layout (§2 of the proposal):
//!
//! ```text
//! .anneal/
//!   store/               # the transport unit — everything content-addressed
//!     format              # layout-version marker (the import gate)
//!     lock                # shared by split builds, exclusive for GC
//!     objects/            # CAS blobs
//!     actions/            # action-cache entries
//!     claims/             # disposable producer locks, swept by exclusive GC
//!     trees/              # disposable read-only views derived from CAS manifests
//!     snapshots/          # snapshot index (manifests and contents are blobs)
//!   local/                # never leaves this machine
//!     lock                # exclusive per workspace
//!     digest-cache        # (path, mtime, size, ctime, inode) → digest memo
//!     warm/<key16>/       # warm working trees
//!     warm-meta/<key16>/  # warm commit records
//!     sandboxes/          # transient per-action scratch
//!     queries/            # per-identity stable query execution roots
//!     materialized/       # worktree materialization ownership
//!     tmp/                # staging and crash debris
//!   lock                  # original single-root lock (also held for compatibility)
//! ```
//!
//! Placement rule: **if it is addressed by content, it goes in `store/`; if it
//! references mtimes, absolute paths, PIDs, or machine identity, it goes in
//! `local/`.** `store/` is money (portable; losing it costs only time);
//! `local/` is memory (machine-bound).
//!
//! ## Concurrency (§4)
//!
//! Readers are lock-free at both levels: everything reachable without a guard
//! is immutable-once-published, and consumers fail open on absence. Mutators
//! serialize per workspace on an immortal `flock(LOCK_EX)` acquired through
//! [`Store::lock`] → [`WorkspaceGuard`] — the write capability. In-process
//! warm owners serialize on an RAII [`WarmHandle`]. Split stores also have a
//! shared build lock. Per-key producer claims live under it and are swept
//! only while GC holds the exclusive store lock.
//!
//! ## Crash safety (§3)
//!
//! `store/` is safe by ordering — per-file atomic renames, references written
//! back-to-front (blobs before entries), idempotent commutative writes; no
//! journal is needed or used. `local/` is safe by detect-and-degrade — the
//! warm manifest doubles as a transaction commit record, and every torn load
//! returns [`Recovered`] so accelerator state degrades instead of erroring.
//! The `ANNEAL_CRASH_AFTER` hook in `anneal-core` pins all of it by test.

mod action_cache;
pub mod assurance;
#[cfg(target_os = "macos")]
mod cargo_writers;
pub mod challenge;
mod claims;
mod gc;
mod maintenance;
pub mod progress;
mod records;
mod trees;
mod trust;
mod warm;

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_snapshot::SnapshotStore;

pub use action_cache::{
    detect_conflict, is_quarantine_error, parse_entry, parse_quarantine, quarantine_error,
    serialize_entry, serialize_quarantine, ActionCache, ActionEntryMeta, CacheConflictError,
    QuarantineRecord, StoredResult,
};
pub use claims::ProducerClaim;
pub use gc::{DedupStats, GcPolicy, GcReport, StoreAccounting, StoreStats};
pub use maintenance::{
    low_space_advisory, pressure_target, statvfs, DiskProbe, DiskSpace, FreeSpaceFloor, HostDisk,
    MaintenanceOutcome, MaintenancePolicy, PressureOptions, PressureReport, TierOutcome,
    WarmDecision, ADVISORY_FREE_BYTES, MAX_FLOOR_PERCENT, PRESSURE_COOLDOWN, PRESSURE_WARM_GRACE,
};
pub use trust::{CacheTier, EnforcementGrade, Provenance};
pub use warm::{WarmEntry, WarmManifest};

/// The `store/format` marker value. Gates *where files live*; the in-key tags
/// (`anneal-action-v2`, the sandbox version) gate *what entries mean*. Import
/// checks both, and they bump independently.
pub const STORE_FORMAT: &str = "anneal-store-v1";

fn ensure_store_format(root: &Path) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let marker = root.join("format");
    let found = match fs::read_to_string(&marker) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Threads opening the same store share a PID. Stage each write in
            // its own inode and validate the winner if another opener publishes first.
            let mut tmp = tempfile::Builder::new()
                .prefix(".format.tmp.")
                .permissions(fs::Permissions::from_mode(0o666))
                .tempfile_in(root)?;
            tmp.write_all(STORE_FORMAT.as_bytes())?;
            match tmp.persist_noclobber(&marker) {
                Ok(_) => return Ok(()),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                    fs::read_to_string(&marker)?
                }
                Err(e) => return Err(e.error),
            }
        }
        result => result?,
    };
    if found.trim() != STORE_FORMAT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "store format mismatch at {}: found {:?}, this binary expects {STORE_FORMAT:?}",
                marker.display(),
                found.trim()
            ),
        ));
    }
    Ok(())
}

/// The trust tier of a verification boundary.
///
/// - [`Verify::Stats`] checks presence only, for metadata inspection.
/// - [`Verify::Hash`] rehashes bytes against their name for use as outputs.
///   Callers with a tree contract must also verify its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    Stats,
    Hash,
}

/// The result of loading state that may have been torn by a crash: policy
/// encoded as a type, so "degrade, don't error" for accelerator state is
/// inescapable at every call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovered<T> {
    /// Loaded intact.
    Clean(T),
    /// Loaded with something dropped — `note` says what. Using the value is
    /// sound because the dropped parts fail toward re-work, never staleness.
    Degraded { value: T, note: String },
    /// No usable state (absent or header-corrupt): the caller takes the cold
    /// path.
    Absent,
}

impl<T> Recovered<T> {
    pub fn into_value(self) -> Option<T> {
        match self {
            Recovered::Clean(v) | Recovered::Degraded { value: v, .. } => Some(v),
            Recovered::Absent => None,
        }
    }

    pub fn is_absent(&self) -> bool {
        matches!(self, Recovered::Absent)
    }
}

/// The open `.anneal` store: handles for the transportable half (`store/`) and
/// the machine-bound half (`local/`). Cheap to clone — all state is shared.
///
/// `Store::open` is **read-only**: it creates the layout and opens handles but
/// performs no recovery and takes no lock. Mutation — recovery sweeps and
/// every write — happens behind [`Store::lock`].
pub struct Store {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    cas: Cas,
    actions: ActionCache,
    snapshots: SnapshotStore,
    /// The transportable half (`store/`).
    store_root: PathBuf,
    /// The machine-bound half (`local/`).
    local_root: PathBuf,
    /// Keep the original single-root lock for compatibility with older builds.
    /// Both layouts also lock store/lock and local/lock, since an explicit
    /// store override can share either half with a single-root build.
    single_root_lock: Option<PathBuf>,
    /// Per-warm-key serialization locks: same-key owners share one warm dir
    /// and serialize on it; different keys run free.
    warm_locks: Mutex<HashMap<Digest, Arc<Mutex<()>>>>,
    /// Whether this process currently holds the workspace flock. Guards the
    /// classic `flock` footgun: a second `open` + `LOCK_EX` from the same
    /// process deadlocks rather than recursing, so re-locking is a defined
    /// error instead.
    lock_held: AtomicBool,
}

impl Clone for Store {
    fn clone(&self) -> Self {
        Store {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Store {
    /// Open (creating if necessary) a single-root store at `root` (`.anneal`),
    /// where `store/`, `local/`, and `lock` all live under `root`.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Store> {
        let root = root.into();
        let store_root = root.join("store");
        let local_root = root.join("local");
        Self::open_inner(store_root, local_root, Some(root.join("lock")))
    }

    /// Open (creating if necessary) a split store: a machine-wide shared
    /// content-addressed `store_root` paired with a per-repository `local_root`.
    ///
    /// Normal builds acquire `LOCK_SH` on `store_root/lock` (allowing multiple
    /// repositories to build and share CAS/action-cache entries concurrently)
    /// plus `LOCK_EX` on `local_root/lock`. Garbage collection uses
    /// [`Store::lock_exclusive_store`] to take `LOCK_EX` on `store_root/lock`.
    pub fn open_split(
        store_root: impl Into<PathBuf>,
        local_root: impl Into<PathBuf>,
    ) -> io::Result<Store> {
        let store_root = store_root.into();
        let local_root = local_root.into();
        Self::open_inner(store_root, local_root, None)
    }

    fn open_inner(
        store_root: PathBuf,
        local_root: PathBuf,
        single_root_lock: Option<PathBuf>,
    ) -> io::Result<Store> {
        for dir in [
            store_root.join("objects"),
            store_root.join("actions"),
            store_root.join("snapshots"),
            local_root.join("warm"),
            local_root.join("warm-meta"),
            local_root.join("sandboxes"),
            local_root.join("queries"),
            local_root.join("tmp"),
        ] {
            fs::create_dir_all(dir)?;
        }
        ensure_store_format(&store_root)?;

        let cas = Cas::open_split(store_root.join("objects"), local_root.join("digest-cache"))?;
        let actions = ActionCache::open(store_root.join("actions"))?;
        let snapshots = SnapshotStore::open(store_root.join("snapshots"))?;
        Ok(Store {
            inner: Arc::new(StoreInner {
                cas,
                actions,
                snapshots,
                single_root_lock,
                store_root,
                local_root,
                warm_locks: Mutex::new(HashMap::new()),
                lock_held: AtomicBool::new(false),
            }),
        })
    }

    /// Whether this store uses a separate shared `store/` directory (split layout).
    pub fn is_split(&self) -> bool {
        self.inner.single_root_lock.is_none()
    }

    /// The CAS — blob storage shared by every zone.
    pub fn cas(&self) -> &Cas {
        &self.inner.cas
    }

    /// The action cache (read view; writes go through a [`WorkspaceGuard`]).
    pub fn actions(&self) -> &ActionCache {
        &self.inner.actions
    }

    /// The snapshot store.
    pub fn snapshots(&self) -> &SnapshotStore {
        &self.inner.snapshots
    }

    /// The transportable half's root (`store/`).
    pub fn store_root(&self) -> &Path {
        &self.inner.store_root
    }

    /// The machine-bound half's root (`local/`).
    pub fn local_root(&self) -> &Path {
        &self.inner.local_root
    }

    /// Transient per-action scratch sandboxes (deletable at any time nothing
    /// is running).
    pub fn sandboxes_root(&self) -> PathBuf {
        self.inner.local_root.join("sandboxes")
    }

    /// Stable per-identity roots for query execution.
    pub fn queries_root(&self) -> PathBuf {
        self.inner.local_root.join("queries")
    }

    /// The warm working tree for a snapshot key.
    pub fn warm_dir(&self, key: &Digest) -> PathBuf {
        self.inner.local_root.join("warm").join(&key.to_hex()[..16])
    }

    /// The warm commit record for a snapshot key.
    pub fn warm_manifest_path(&self, key: &Digest) -> PathBuf {
        self.inner
            .local_root
            .join("warm-meta")
            .join(&key.to_hex()[..16])
            .join("inputs")
    }

    /// Load the warm commit record through the tolerant path: torn or absent
    /// records degrade (`Recovered`), never error — accelerator state must not
    /// fail a build.
    pub fn load_warm_manifest(&self, key: &Digest) -> io::Result<Recovered<WarmManifest>> {
        warm::load_warm_manifest(&self.warm_manifest_path(key))
    }

    /// The per-key serialization lock, created on first use. Keyed by
    /// [`Digest`]: warm-tree transactions and query-identity serialization
    /// both use it (their key spaces are disjoint by construction). Different
    /// keys never contend.
    pub fn key_lock(&self, key: &Digest) -> Arc<Mutex<()>> {
        self.inner
            .warm_locks
            .lock()
            .unwrap()
            .entry(*key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Take the workspace write capability, then perform **boot recovery**
    /// (sweep crash-orphaned sandboxes, query roots, and tmp debris).
    /// The lock lasts until every guard clone drops or the process exits.
    /// A crash leaves no stale lock.
    ///
    /// A second `lock()` while one is held in this process is a defined error,
    /// not a deadlock. If another *process* holds the lock, this blocks (with
    /// a one-line note about the holder).
    pub fn lock(&self) -> io::Result<WorkspaceGuard> {
        self.lock_with_store_mode(!self.is_split(), true)
    }

    /// Take the workspace write capability **plus** an exclusive lock on the
    /// shared `store/` (`LOCK_EX`), blocking until all concurrent builds on
    /// other repositories finish. Required for `WorkspaceGuard::gc` on split
    /// stores.
    pub fn lock_exclusive_store(&self) -> io::Result<WorkspaceGuard> {
        self.lock_with_store_mode(true, true)
    }

    /// Attempt maintenance without waiting, recovering scratch, or printing
    /// contention diagnostics. A busy store or workspace just skips this run.
    fn try_lock_exclusive_store(&self) -> io::Result<Option<WorkspaceGuard>> {
        match self.lock_with_store_mode(true, false) {
            Ok(guard) => Ok(Some(guard)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn lock_with_store_mode(
        &self,
        exclusive_store: bool,
        wait: bool,
    ) -> io::Result<WorkspaceGuard> {
        if self.inner.lock_held.swap(true, Ordering::SeqCst) {
            if !wait {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            return Err(io::Error::other(
                "workspace lock already held by this process",
            ));
        }
        let acquired = (|| {
            let mode = if exclusive_store {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            };
            // Keep store locks before the workspace lock, including the
            // legacy .anneal/lock: it doubles as the store lock for an
            // explicit --store-dir .anneal pointing at this same workspace.
            let mut locks = vec![(self.store_root().join("lock"), mode)];
            if let Some(path) = &self.inner.single_root_lock {
                locks.push((path.clone(), libc::LOCK_EX));
            }
            locks.push((self.local_root().join("lock"), libc::LOCK_EX));
            let files = acquire_flocks(&locks, wait)?;
            #[cfg(target_os = "macos")]
            self.wait_for_cargo_writers(wait)?;
            if wait {
                self.recover()?;
            }
            Ok(WorkspaceGuard {
                store: self.clone(),
                exclusive_store,
                lock: Some(Arc::new(LockHeld {
                    _files: files,
                    clones: AtomicUsize::new(1),
                })),
            })
        })();
        if acquired.is_err() {
            self.inner.lock_held.store(false, Ordering::SeqCst);
        }
        acquired
    }

    /// Boot recovery (§3.2): sweep crash-orphaned scratch. Safe under the
    /// freshly-held lock — no other mutator exists, and the lock-free readers
    /// never touch these directories.
    fn recover(&self) -> io::Result<()> {
        for dir in [
            self.sandboxes_root(),
            self.queries_root(),
            self.inner.local_root.join("tmp"),
        ] {
            // Never treat a substituted scratch root as a directory to sweep.
            let Some(children) = gc::sweep_entries(&dir)? else {
                continue;
            };
            for child in children.flatten() {
                if child.file_type().is_ok_and(|t| t.is_dir()) {
                    #[cfg(target_os = "linux")]
                    remove_legacy_accounts(&child.path());
                    let _ = remove_dir_all_resilient(&child.path());
                } else {
                    let _ = fs::remove_file(child.path());
                }
            }
        }
        Ok(())
    }
}

/// Remove a real managed directory tree, retrying once after relaxing mode bits
/// on read-only real subdirectories if an interrupted build left `0555`/`0500`
/// directories behind. On macOS also clear user immutability on private
/// files and directories. Never follow symlinks or change a shared file.
pub fn remove_dir_all_resilient(root: &Path) -> io::Result<()> {
    match fs::remove_dir_all(root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            relax_real_dir_permissions(root);
            fs::remove_dir_all(root)
        }
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "macos")]
fn clear_private_immutable(path: &Path, meta: &fs::Metadata) {
    use std::os::macos::fs::MetadataExt as _;
    if !(meta.is_dir() || (meta.is_file() && meta.nlink() == 1)) {
        return;
    }
    let flags = meta.st_flags();
    if flags & libc::UF_IMMUTABLE != 0 {
        // The pinned libc lacks Darwin's lchflags binding.
        unsafe extern "C" {
            fn lchflags(path: *const libc::c_char, flags: libc::c_uint) -> libc::c_int;
        }
        if let Ok(name) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
            // SAFETY: name is NUL-terminated. lchflags does not follow a final link.
            unsafe { lchflags(name.as_ptr(), flags & !libc::UF_IMMUTABLE) };
        }
    }
}

fn relax_real_dir_permissions(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        #[cfg(target_os = "macos")]
        clear_private_immutable(&dir, &meta);
        if !meta.is_dir() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(mode | 0o700));
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cfg!(target_os = "macos") || entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
}

/// Older Linux sandboxes left a 0555 directory in the working tree. Even
/// its owner cannot unlink the two 0444 files. Only handle that exact layout
/// under the workspace lock. Never follow a sandbox-supplied directory link.
#[cfg(target_os = "linux")]
fn remove_legacy_accounts(root: &Path) {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = root.join(".anneal-synthetic-etc");
    if !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(dir) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(&path)
    else {
        return;
    };
    if !dir.metadata().is_ok_and(|m| m.mode() & 0o7777 == 0o555) {
        return;
    }
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let files = [
        (
            pinned.join("passwd"),
            "anneal:x:1000:1000:Anneal Sandbox:/home/anneal:/bin/sh\n",
        ),
        (pinned.join("group"), "anneal:x:1000:\n"),
    ];
    if !files.iter().all(|(file, contents)| {
        fs::symlink_metadata(file).is_ok_and(|m| {
            m.is_file() && m.mode() & 0o7777 == 0o444 && m.len() == contents.len() as u64
        }) && fs::read(file).is_ok_and(|data| data == contents.as_bytes())
    }) || !fs::read_dir(&pinned).is_ok_and(|entries| entries.count() == 2)
    {
        return;
    }
    if dir
        .set_permissions(fs::Permissions::from_mode(0o700))
        .is_ok()
    {
        for (file, _) in files {
            let _ = fs::remove_file(file);
        }
        let _ = fs::remove_dir(path);
    }
}

/// Check the actual open descriptors before taking any locks. Two opens
/// of one inode (even via hard links) can block each other indefinitely.
fn acquire_flocks(locks: &[(PathBuf, libc::c_int)], wait: bool) -> io::Result<Vec<fs::File>> {
    let mut files = Vec::with_capacity(locks.len());
    let mut identities = HashMap::new();
    for (path, _) in locks {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        let meta = file.metadata()?;
        if let Some(other) = identities.insert((meta.dev(), meta.ino()), path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "lock paths {} and {} refer to the same file",
                    other.display(),
                    path.display()
                ),
            ));
        }
        files.push(file);
    }
    for ((path, mode), file) in locks.iter().zip(&files) {
        acquire_flock(file, path, *mode, wait)?;
    }
    Ok(files)
}

/// Acquire `flock(mode)`, optionally waiting with a one-line diagnostic.
fn acquire_flock(file: &fs::File, path: &Path, mode: libc::c_int, wait: bool) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid open descriptor owned by `file` for the call's duration.
    if unsafe { libc::flock(fd, mode | libc::LOCK_NB) } != 0 {
        let err = io::Error::last_os_error();
        if !wait || err.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(err);
        }
        let lock_dir = path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| path.display().to_string());
        match fs::read_to_string(path)
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            Some(holder) => eprintln!(
                "Blocking: waiting for another anneal process (PID {}) on {lock_dir}",
                holder.trim()
            ),
            None => eprintln!("Blocking: waiting for another anneal process on {lock_dir}"),
        }
        if unsafe { libc::flock(fd, mode) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if mode == libc::LOCK_EX && wait {
        let _ = fs::write(path, format!("{}\n", std::process::id()));
    }
    Ok(())
}

/// One held workspace flock: the file descriptor(s) keep the `flock` alive (the
/// fields are read by `Drop` semantics, not by code), and `clones` counts guards
/// sharing it — the flag clears when the last drops.
struct LockHeld {
    _files: Vec<fs::File>,
    clones: AtomicUsize,
}

/// The workspace **write capability**: handed out by [`Store::lock`], and the
/// only route to mutating the store. Clones share the same flock; the lock is
/// released when the last clone drops.
///
/// A detached guard (no flock) exists for embedders that manage cross-process
/// exclusion themselves — see [`WorkspaceGuard::detached`]. Mutating methods
/// take `&self` (not `&mut`): the guard proves *this process* holds the lock,
/// while per-warm-key granularity lives in the [`WarmHandle`] below.
pub struct WorkspaceGuard {
    store: Store,
    exclusive_store: bool,
    lock: Option<Arc<LockHeld>>,
}

impl WorkspaceGuard {
    /// A guard that holds no flock. For embedders (library use, executor
    /// tests) where cross-process exclusion is managed by the caller or
    /// unnecessary; the CLI always takes the real [`Store::lock`].
    pub fn detached(store: &Store) -> WorkspaceGuard {
        WorkspaceGuard {
            store: store.clone(),
            exclusive_store: true,
            lock: None,
        }
    }

    /// The write path to the action cache.
    pub fn actions(&self) -> &ActionCache {
        self.store.actions()
    }

    /// The RAII handle to one warm key's transaction: acquiring the inner
    /// lock serializes same-key owners while different keys run free.
    pub fn warm(&self, key: &Digest) -> WarmHandle {
        WarmHandle {
            guard: self.clone(),
            key: *key,
            mutex: self.store.key_lock(key),
        }
    }

    /// The store this guard writes (read view included).
    pub fn store(&self) -> &Store {
        &self.store
    }
}

impl Clone for WorkspaceGuard {
    fn clone(&self) -> Self {
        if let Some(held) = &self.lock {
            held.clones.fetch_add(1, Ordering::SeqCst);
        }
        WorkspaceGuard {
            store: self.store.clone(),
            exclusive_store: self.exclusive_store,
            lock: self.lock.clone(),
        }
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        if let Some(held) = &self.lock {
            // The last clone clears the in-process held flag; dropping the
            // `Arc` (and with it the fd) releases the flock.
            if held.clones.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.store.inner.lock_held.store(false, Ordering::SeqCst);
            }
        }
    }
}

/// A per-warm-key transaction handle: [`WarmHandle::lock`] acquires the key's
/// serialization mutex for the handle's lifetime (RAII — the BEGIN/sync/run/
/// COMMIT sequence cannot forget it).
pub struct WarmHandle {
    // Keep maintenance excluded even if the caller drops its original guard.
    guard: WorkspaceGuard,
    key: Digest,
    mutex: Arc<Mutex<()>>,
}

impl WarmHandle {
    pub fn key(&self) -> &Digest {
        &self.key
    }

    /// Whether the key's mutex is free right now — diagnostics and tests.
    pub fn mutex_try_lock(&self) -> bool {
        self.mutex.try_lock().is_ok()
    }

    /// Begin the transaction: holds the key's mutex until the returned
    /// [`WarmTxn`] drops.
    pub fn lock(&self) -> WarmTxn<'_> {
        WarmTxn {
            handle: self,
            _guard: self.mutex.lock().unwrap(),
        }
    }
}

/// An in-progress warm transaction: the key's mutex is held; `begin`/`commit`
/// drive the manifest-as-commit-record protocol (§3.2).
pub struct WarmTxn<'a> {
    handle: &'a WarmHandle,
    _guard: std::sync::MutexGuard<'a, ()>,
}

impl WarmTxn<'_> {
    /// The warm working tree this transaction owns.
    pub fn warm_dir(&self) -> PathBuf {
        self.handle.guard.store.warm_dir(&self.handle.key)
    }

    fn manifest_path(&self) -> PathBuf {
        self.handle.guard.store.warm_manifest_path(&self.handle.key)
    }

    /// BEGIN: destroy the commit record *before* any mutation of the tree.
    /// From here until [`WarmTxn::commit`], the tree is officially unproven —
    /// a crash means the next run cold-populates rather than trusting a
    /// half-synced tree.
    pub fn begin(&self) -> io::Result<()> {
        match fs::remove_file(self.manifest_path()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Crash-injection point: after the record is destroyed, before the
        // tree is touched — the "unproven tree" crash state.
        anneal_core::crash_point("warm-begin");
        #[cfg(target_os = "linux")]
        remove_legacy_accounts(&self.warm_dir());
        Ok(())
    }

    /// COMMIT (on success only): atomically publish the new baseline. The
    /// manifest's presence marks the tree clean.
    pub fn commit(&self, manifest: &WarmManifest) -> io::Result<()> {
        // Crash-injection point: after a successful run, before the record is
        // written — the run is lost to a crash, never half-recorded.
        anneal_core::crash_point("warm-commit");
        manifest.save_atomic(&self.manifest_path())
    }

    /// Remove the commit record without holding the transaction lock — the
    /// verifier's `fresh = true` path.
    pub fn discard_record(&self) {
        let _ = fs::remove_file(self.manifest_path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn store(tmp: &tempfile::TempDir) -> Store {
        Store::open(tmp.path().join(".anneal")).unwrap()
    }

    const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

    // A blocking flock regression must fail the test without hanging the suite.
    fn start_lock(
        store: &Store,
        lock: fn(&Store) -> io::Result<WorkspaceGuard>,
    ) -> mpsc::Receiver<io::Result<WorkspaceGuard>> {
        let store = store.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(lock(&store));
        });
        rx
    }

    #[test]
    fn local_build_takes_legacy_lock_before_workspace_like_explicit_anneal_gc() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".anneal");
        let local = Store::open(&root).unwrap();
        let explicit = Store::open_split(&root, local.local_root()).unwrap();

        // Hold the last lock so the order is observable without racing two
        // builds. A legacy reader must already be excluded at this point.
        let workspace = fs::File::create(local.local_root().join("lock")).unwrap();
        workspace.try_lock().unwrap();
        let legacy = fs::File::create_new(root.join("lock")).unwrap();
        let build = start_lock(&local, Store::lock);
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            match legacy.try_lock_shared() {
                Err(fs::TryLockError::WouldBlock) => break,
                Err(e) => panic!("probing legacy lock: {e}"),
                Ok(()) => legacy.unlock().unwrap(),
            }
            assert!(
                Instant::now() < deadline,
                "legacy lock was not acquired first"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(build.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(workspace);
        let guard = build.recv_timeout(LOCK_TIMEOUT).unwrap().unwrap();
        assert!(explicit.try_lock_exclusive_store().unwrap().is_none());
        let gc = start_lock(&explicit, Store::lock_exclusive_store);
        drop(guard);
        let guard = gc.recv_timeout(LOCK_TIMEOUT).unwrap().unwrap();
        assert!(local.try_lock_exclusive_store().unwrap().is_none());
        guard.gc(&GcPolicy::default()).unwrap();
    }

    #[test]
    fn identical_lock_files_are_rejected_before_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let local = store(&tmp);
        let split = Store::open_split(local.local_root(), local.local_root()).unwrap();
        let legacy = tmp.path().join(".anneal/lock");
        fs::File::create(&legacy).unwrap();
        fs::hard_link(&legacy, local.local_root().join("lock")).unwrap();
        for store in [&split, &local] {
            for lock in [Store::lock, Store::lock_exclusive_store] {
                let err = start_lock(store, lock)
                    .recv_timeout(LOCK_TIMEOUT)
                    .unwrap()
                    .err()
                    .expect("duplicate lock must fail");
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
            }
            let err = store.try_lock_exclusive_store().err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        }
        fs::remove_file(legacy).unwrap();
        assert!(local.try_lock_exclusive_store().unwrap().is_some());
    }

    #[test]
    fn open_creates_the_layout_and_format_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(&tmp);
        let root = tmp.path().join(".anneal");
        assert_eq!(
            fs::read_to_string(root.join("store/format")).unwrap(),
            STORE_FORMAT
        );
        for dir in [
            s.store_root().join("objects"),
            s.store_root().join("actions"),
            s.store_root().join("snapshots"),
            s.local_root().join("warm"),
            s.local_root().join("warm-meta"),
            s.local_root().join("sandboxes"),
            s.local_root().join("queries"),
            s.local_root().join("tmp"),
        ] {
            assert!(dir.is_dir(), "{} must exist", dir.display());
        }
    }

    #[test]
    fn simultaneous_openers_never_share_a_staged_format_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Model a paused writer with the old PID-only name. Its open handle
        // must never become a handle to the published marker.
        let pending =
            fs::File::create(root.join(format!(".format.tmp.{}", std::process::id()))).unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    ensure_store_format(root).unwrap();
                });
            }
        });
        pending.set_len(0).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("format")).unwrap(),
            STORE_FORMAT
        );
    }

    #[test]
    fn mismatched_format_marker_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".anneal");
        fs::create_dir_all(root.join("store")).unwrap();
        fs::write(root.join("store/format"), "anneal-store-v0").unwrap();
        let err = Store::open(&root)
            .err()
            .expect("format mismatch must error");
        assert!(err.to_string().contains("format mismatch"));
    }

    #[test]
    fn second_lock_in_one_process_is_a_defined_error_not_a_deadlock() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(&tmp);
        let _guard = s.lock().unwrap();
        let err = s.lock().err().expect("re-lock must error");
        assert!(err.to_string().contains("already held"));
        // Drop, then re-locking works.
        drop(_guard);
        assert!(s.lock().is_ok());
    }

    #[test]
    fn guard_clones_release_the_lock_only_when_the_last_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(&tmp);
        let guard = s.lock().unwrap();
        let clone = guard.clone();
        drop(guard);
        // The clone still holds it.
        assert!(s.lock().is_err());
        drop(clone);
        assert!(s.lock().is_ok());
    }

    #[test]
    fn detached_guard_never_holds_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(&tmp);
        let _detached = WorkspaceGuard::detached(&s);
        assert!(s.lock().is_ok(), "a detached guard must not hold the flock");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recovery_clears_private_immutable_files_and_preserves_external_links() {
        use std::os::macos::fs::MetadataExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("local")).unwrap();
        let retired = store.sandboxes_root().join(".retired-interrupted");
        fs::create_dir(&retired).unwrap();
        let private = retired.join("immutable");
        let external = tmp.path().join("external");
        for path in [&private, &external] {
            let file = fs::File::create(path).unwrap();
            // SAFETY: file owns the open descriptor.
            assert_eq!(
                unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) },
                0
            );
        }
        std::os::unix::fs::symlink(&external, retired.join("link")).unwrap();
        let result = store.lock();
        let file = fs::File::open(external).unwrap();
        let flags = file.metadata().unwrap().st_flags();
        // SAFETY: file owns the open descriptor.
        assert_eq!(unsafe { libc::fchflags(file.as_raw_fd(), 0) }, 0);
        assert_ne!(flags & libc::UF_IMMUTABLE, 0);
        assert!(result.is_ok());
        assert!(!retired.exists());
    }

    #[test]
    fn recovery_sweeps_crash_orphaned_scratch() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(&tmp);
        let orphan = s.sandboxes_root().join("dead-beef-123");
        fs::create_dir_all(&orphan).unwrap();
        fs::write(orphan.join("partial"), b"debris").unwrap();
        let query_orphan = s.queries_root().join("abc");
        fs::create_dir_all(&query_orphan).unwrap();

        let loose_file = s.queries_root().join("interrupted");
        fs::write(&loose_file, b"partial").unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("keep")).unwrap();
        let scratch = s.local_root().join("tmp");
        if scratch.exists() {
            fs::remove_dir(&scratch).unwrap();
        }
        std::os::unix::fs::symlink(&outside, &scratch).unwrap();
        std::os::unix::fs::symlink(&outside, s.sandboxes_root().join("link")).unwrap();
        let _guard = s.lock().unwrap();
        assert!(outside.join("keep").is_dir());
        assert!(!loose_file.exists());
        assert!(!orphan.exists(), "recovery must sweep sandbox debris");
        assert!(!query_orphan.exists(), "recovery must sweep query roots");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn warm_upgrade_removes_only_the_legacy_account_directory() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let s = store(&tmp);
        let guard = s.lock().unwrap();
        let warm = guard.warm(&Digest::of(b"upgrade"));
        let txn = warm.lock();
        let etc = txn.warm_dir().join(".anneal-synthetic-etc");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(txn.warm_dir()).unwrap();
        fs::create_dir(&outside).unwrap();
        for (name, text) in [
            (
                "passwd",
                "anneal:x:1000:1000:Anneal Sandbox:/home/anneal:/bin/sh\n",
            ),
            ("group", "anneal:x:1000:\n"),
        ] {
            fs::write(outside.join(name), text).unwrap();
            fs::set_permissions(outside.join(name), fs::Permissions::from_mode(0o444)).unwrap();
        }
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
        symlink(&outside, &etc).unwrap();
        txn.begin().unwrap();
        assert!(etc.is_symlink() && outside.join("passwd").exists());
        fs::remove_file(&etc).unwrap();
        // Moving a directory between parents updates its ".." entry.
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&outside, &etc).unwrap();
        fs::set_permissions(&etc, fs::Permissions::from_mode(0o555)).unwrap();
        txn.begin().unwrap();
        assert!(!etc.exists());
    }

    #[test]
    fn warm_handle_serializes_same_key_and_frees_different_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(&tmp);
        let guard = s.lock().unwrap();
        let key = Digest::of(b"key");
        let warm = guard.warm(&key);
        let txn = warm.lock();
        // Same key: a second transaction cannot start while the first lives.
        assert!(!guard.warm(&key).mutex_try_lock());
        // A different key runs free.
        let other_handle = guard.warm(&Digest::of(b"other"));
        let other = other_handle.lock();
        drop(other);
        drop(other_handle);
        drop(txn);
        drop(warm);
        assert!(guard.warm(&key).mutex_try_lock());
    }

    #[test]
    fn split_store_allows_concurrent_repo_builds_and_gates_gc_on_exclusive_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let shared_store = tmp.path().join("shared-store");
        let repo_a = Store::open_split(&shared_store, tmp.path().join("repo-a/local")).unwrap();
        let repo_b = Store::open_split(&shared_store, tmp.path().join("repo-b/local")).unwrap();
        assert!(repo_a.is_split());

        // Repo A and Repo B both take LOCK_SH on `shared_store` and LOCK_EX on
        // their own `local/` simultaneously without blocking each other.
        let guard_a = repo_a.lock().unwrap();
        let guard_b = repo_b.lock().unwrap();

        // A blob written by Repo A is immediately readable by Repo B.
        let digest = repo_a.cas().put(b"shared-crate-rlib").unwrap();
        assert_eq!(
            repo_b.cas().get(&digest).unwrap().unwrap(),
            b"shared-crate-rlib"
        );

        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("lib"), b"shared-crate-rlib").unwrap();
        let manifest = anneal_snapshot::tree::capture(repo_a.cas(), &src).unwrap();
        let view = guard_a.tree_mount(&manifest).unwrap();
        assert_eq!(view, guard_b.tree_mount(&manifest).unwrap());

        // GC refuses to run under a shared-store read lock (`lock()`).
        let err = guard_a.gc(&GcPolicy::default()).unwrap_err();
        assert!(
            err.to_string().contains("lock_exclusive_store"),
            "unexpected error: {err}"
        );

        drop(guard_a);
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(shared_store.join("lock"))
            .unwrap();
        assert!(matches!(
            probe.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        assert!(view.join("lib").is_file());
        drop(guard_b);

        // Once both builds finish, `lock_exclusive_store()` acquires LOCK_EX and runs GC.
        let gc_guard = repo_a.lock_exclusive_store().unwrap();
        let report = gc_guard.gc(&GcPolicy::default()).unwrap();
        assert_eq!(report.blobs_removed, 2);
        assert!(!view.exists());
    }
}
