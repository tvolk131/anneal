//! Warm-sandbox input sync (`docs/sandboxing.md` §5).
//!
//! A snapshot *owner* can keep its working tree in place across builds instead of
//! re-materializing into a fresh sandbox every time. On reuse we reconcile only the
//! **declared inputs** that actually changed, so the inner tool (cargo, …) sees stable
//! mtimes on everything else and does minimal incremental work.
//!
//! This module is the reconciliation engine — deliberately decoupled from the `Action`
//! model: the caller passes a plain `path -> digest` map of the desired inputs and the
//! previous committed baseline ([`WarmManifest`], owned by `anneal-store`). The three
//! correctness rules from §5.5 live here:
//!
//! * **Unchanged files are left untouched** — *verified*, not assumed: the baseline
//!   records `(mtime, ctime, size)` after staging, and reuse stat-checks each unchanged input.
//!   A mismatch means something touched the file since staging (power loss
//!   tearing a just-placed input, an external edit, a `LoudBestEffort` escape) and
//!   the file is re-placed. The check is content-blind by design — re-place is
//!   always safe, and a re-placed file gets a fresh mtime so the native tool
//!   rebuilds exactly what depended on it.
//! * **Unchanged *and verified* files keep their mtime** — so the inner tool skips
//!   them.
//! * **Added/changed files are placed with a distinct inode and a fresh mtime** —
//!   never a shared-inode hardlink/clone carrying a (possibly stale) CAS-blob mtime.
//!   The mtime experiment proved cargo's freshness check is mtime-based and
//!   content-blind, so a stale mtime on changed content is *silently missed* → a
//!   correctness bug.
//!
//! Only declared input paths are touched — never `target/` (the warm snapshot).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
#[cfg(any(test, target_os = "macos"))]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;

use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_store::WarmManifest;

/// Metadata which a per-file digest diff cannot represent. Rebuild in the
/// same warm slot when the layout changes, so a sequence of edits doesn't
/// strand a separate working tree per revision.
#[derive(Default)]
pub(crate) struct TreeLayout {
    encoded: Vec<u8>,
    dirs: BTreeSet<PathBuf>,
    links: Vec<(PathBuf, String)>,
}

impl TreeLayout {
    fn tag(&mut self, kind: u8, path: &Path) {
        self.encoded.push(kind);
        self.encoded
            .extend_from_slice(path.as_os_str().as_encoded_bytes());
        self.encoded.push(0);
    }

    pub(crate) fn directory(&mut self, path: &Path) {
        self.tag(b'd', path);
        self.dirs.insert(path.to_owned());
    }

    pub(crate) fn executable(&mut self, path: &Path) {
        self.tag(b'x', path);
    }

    pub(crate) fn link(&mut self, path: PathBuf, target: String) {
        self.tag(b'l', &path);
        self.encoded.extend_from_slice(target.as_bytes());
        self.encoded.push(0);
        self.links.push((path, target));
    }

    pub(crate) fn digest(&self) -> Option<Digest> {
        (!self.encoded.is_empty()).then(|| Digest::of(&self.encoded))
    }

    /// A previous tool invocation might have replaced a directory or link.
    /// Check parent directories before touching any of their children.
    pub(crate) fn intact<'a>(
        &'a self,
        root: &Path,
        workdir: &Path,
        files: impl Iterator<Item = &'a PathBuf>,
    ) -> bool {
        if !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
            return false;
        }
        let mut cwd = root.to_owned();
        for component in workdir.components() {
            cwd.push(component);
            if !fs::symlink_metadata(&cwd).is_ok_and(|m| m.is_dir()) {
                return false;
            }
        }
        // A tree may be staged under implicit ancestors, e.g. inputs/api.
        // Check ancestors of removed files too, before sync can unlink them.
        let mut checked = HashSet::new();
        let mut known = HashSet::new();
        for path in files
            .chain(self.dirs.iter())
            .chain(self.links.iter().map(|(p, _)| p))
        {
            let Some(parent) = path.parent() else {
                return false;
            };
            if !self.dirs.is_empty() && self.dirs.contains(parent) {
                known.insert(path.as_path());
            }
            if parent.as_os_str().is_empty() || !checked.insert(parent) {
                continue;
            }
            let mut dir = cwd.clone();
            for component in parent.components() {
                dir.push(component);
                match fs::symlink_metadata(&dir) {
                    Ok(meta) if meta.is_dir() => (),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    _ => return false,
                }
            }
        }
        // A tool can add an undeclared file to a staged tree on hosts without
        // read-only mounts. File sync only reconciles known paths. Discard the
        // sandbox if a directory contains anything else, including a new link.
        for dir in &self.dirs {
            let path = cwd.join(dir);
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                return false;
            }
            let Ok(mut entries) = fs::read_dir(path) else {
                return false;
            };
            if !entries.all(|e| e.is_ok_and(|e| known.contains(dir.join(e.file_name()).as_path())))
            {
                return false;
            }
        }
        self.links.iter().all(|(p, target)| {
            fs::read_link(cwd.join(p)).is_ok_and(|actual| actual.as_os_str() == target.as_str())
        })
    }
}

static DETACH_NONCE: AtomicU64 = AtomicU64::new(0);

// The fingerprint, build, deps and incremental passes can run concurrently.
// Share a helper budget across all of them. Callers always participate, so
// exhaustion (or a failed OS thread spawn) simply means less parallelism.
static HELPERS: AtomicUsize = AtomicUsize::new(0);
struct HelperPermit;
impl Drop for HelperPermit {
    fn drop(&mut self) {
        HELPERS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn for_indices(
    len: usize,
    min_per_worker: usize,
    f: impl Fn(usize) -> io::Result<()> + Sync,
) -> io::Result<()> {
    let batches = len / min_per_worker.max(1);
    if batches < 2 {
        return (0..len).try_for_each(f);
    }
    let cap = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8)
        - 1;
    let next = AtomicUsize::new(0);
    let error = OnceLock::new();
    let work = || {
        while error.get().is_none() {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= len {
                break;
            }
            if let Err(e) = f(i) {
                let _ = error.set(e);
                break;
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..cap.min(batches - 1) {
            if next.load(Ordering::Relaxed) >= len
                || HELPERS
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        (n < cap).then_some(n + 1)
                    })
                    .is_err()
            {
                break;
            }
            let permit = HelperPermit;
            let run = &work;
            if std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let _permit = permit;
                    run();
                })
                .is_err()
            {
                break;
            }
        }
        work();
    });
    error.into_inner().map_or(Ok(()), Err)
}

pub(crate) fn parallel_for_each<T: Sync>(
    items: &[T],
    min_per_worker: usize,
    f: impl Fn(&T) -> io::Result<()> + Sync,
) -> io::Result<()> {
    for_indices(items.len(), min_per_worker, |i| f(&items[i]))
}

/// Preserve input order independently of worker completion order.
pub(crate) fn parallel_map<T: Sync, R: Send + Sync>(
    items: &[T],
    min_per_worker: usize,
    f: impl Fn(&T) -> io::Result<R> + Sync,
) -> io::Result<Vec<R>> {
    if items.len() / min_per_worker.max(1) < 2 {
        return items.iter().map(f).collect();
    }
    let slots: Vec<_> = (0..items.len()).map(|_| OnceLock::new()).collect();
    for_indices(items.len(), min_per_worker, |i| {
        let _ = slots[i].set(f(&items[i])?);
        Ok(())
    })?;
    slots
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .ok_or_else(|| io::ErrorKind::InvalidData.into())
        })
        .collect()
}

/// Keep only staged inputs for a warm action with no persistent output
/// paths. Tree inputs have their own inventory in `TreeLayout::intact`, so
/// skip their contents here. Only descend into real input parent directories.
/// A previous command may have replaced any other entry with a symlink.
pub(crate) fn retain_inputs<'a>(
    root: &Path,
    inputs: impl Iterator<Item = &'a Path>,
) -> io::Result<()> {
    let mut leaves = HashSet::new();
    let mut parents = HashSet::new();
    for path in inputs {
        leaves.insert(path);
        parents.extend(path.ancestors().skip(1));
    }
    let mut dirs = vec![PathBuf::new()];
    while let Some(dir) = dirs.pop() {
        // Finish enumeration before unlinking anything, including on APFS.
        let entries = fs::read_dir(root.join(&dir))?.collect::<io::Result<Vec<_>>>()?;
        for entry in entries {
            let rel = dir.join(entry.file_name());
            if leaves.contains(rel.as_path()) {
                continue;
            }
            if parents.contains(rel.as_path()) && entry.file_type()?.is_dir() {
                dirs.push(rel);
            } else {
                remove_entry_nofollow(&entry.path())?;
            }
        }
    }
    Ok(())
}

fn remove_entry_nofollow(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => anneal_store::remove_dir_all_resilient(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Remove the contents of a Cargo `target` directory in parallel without
/// following symlinks at any level, leaving the `target` directory itself in
/// place. Speeds up sandbox teardown on large multi-crate workspaces.
pub(crate) fn remove_dir_contents_parallel(dir: &Path) -> io::Result<()> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if !meta.is_dir() {
        return Ok(());
    }
    let debug = dir.join("debug");
    if debug.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        for sub in ["deps", ".fingerprint", "build", "incremental"] {
            let sub_dir = debug.join(sub);
            if sub_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                let entries: Vec<PathBuf> = fs::read_dir(&sub_dir)?
                    .map(|e| e.map(|e| e.path()))
                    .collect::<io::Result<Vec<_>>>()?;
                parallel_for_each(&entries, 8, |p| remove_entry_nofollow(p))?;
            }
        }
    }
    let top: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    parallel_for_each(&top, 4, |p| remove_entry_nofollow(p))
}

/// Copy a Cargo target without sharing writable inodes or following links.
/// Preserve fingerprint mtimes even on filesystems without reflinks.
pub(crate) fn copy_private(source: &Path, dest: &Path) -> io::Result<()> {
    private_tree(source, dest, true)
}

/// Clone a single file or directory privately without walking the clone to
/// rewrite directory mtimes. Callers must either clone from a tree already
/// validated by `WarmManifest::private_inventory` or validate the destination
/// with `private_inventory` before trusting it.
pub(crate) fn clone_entry(source: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if !meta.is_dir() && !meta.is_file() {
        return Err(io::Error::other("unsupported Cargo target entry"));
    }
    #[cfg(target_os = "macos")]
    if clone_path(source, dest)? {
        return Ok(());
    }
    copy_tree(source, dest, false)
}

/// Detach a hard-linked regular file in place so it has `nlink == 1`,
/// preserving its permissions and mtime without creating a temporary directory.
pub(crate) fn detach_file(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let nonce = DETACH_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".anneal-detach-{}-{nonce}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    #[cfg(target_os = "macos")]
    {
        if clone_path(path, &tmp)? {
            return match fs::rename(&tmp, path) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    Err(e)
                }
            };
        }
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let result = (|| -> io::Result<()> {
        cow_core::transfer(path, &tmp, true)?;
        fs::set_permissions(&tmp, meta.permissions())?;
        fs::File::open(&tmp)?.set_modified(meta.modified()?)?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn private_tree(source: &Path, dest: &Path, allow_copy: bool) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if source.symlink_metadata()?.is_dir() && clone_path(source, dest)? {
        return validate_clone(source, dest, 0);
    }
    copy_tree(source, dest, allow_copy)
}

// APFS can clone a complete Cargo target or file in one syscall. A failed clone
// leaves the destination absent, so other volumes can use the portable path.
#[cfg(target_os = "macos")]
pub(crate) fn clone_path(source: &Path, dest: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src = CString::new(source.as_os_str().as_bytes())?;
    let dst = CString::new(dest.as_os_str().as_bytes())?;
    const CLONE_NOFOLLOW: u32 = 1;
    // SAFETY: both NUL-terminated paths live through this synchronous call.
    Ok(unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) } == 0)
}

// clonefile copies symlinks as links and changes nonempty directory mtimes.
// Reject anything the portable copy would reject before exposing the clone.
#[cfg(target_os = "macos")]
fn validate_clone(source: &Path, dest: &Path, depth: usize) -> io::Result<()> {
    if depth > 128 || !dest.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for entry in fs::read_dir(dest)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            validate_clone(&source.join(entry.file_name()), &entry.path(), depth + 1)?;
        } else if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    fs::File::open(dest)?.set_modified(source.symlink_metadata()?.modified()?)
}

fn copy_tree(source: &Path, dest: &Path, allow_copy: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        fs::create_dir(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dest.join(entry.file_name()), allow_copy)?;
        }
    } else if meta.is_file() {
        // Individual hard-linked objects are detached outside the directory
        // clone path. Prefer a private reflink for those files too.
        cow_core::transfer(source, dest, allow_copy)?;
        fs::set_permissions(dest, meta.permissions())?;
    } else {
        return Err(io::Error::other("unsupported Cargo target entry"));
    }
    fs::File::open(dest)?.set_modified(meta.modified()?)
}

/// Per-sync outcome counts (observability and tests).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SyncStats {
    /// Unchanged and stat-verified — left untouched (same inode, same mtime).
    pub left: usize,
    /// Digest changed, newly declared, **or failed the drift check** — re-placed.
    pub replaced: usize,
    pub added: usize,
    pub removed: usize,
}

/// Reconcile the warm working tree at `cwd` from the committed `old` manifest to
/// `desired` (`path -> digest`). Returns the per-category counts. Touches only
/// the paths in `old` and `desired` — never `target/` or anything else in the
/// tree.
#[cfg(test)]
pub(crate) fn sync(
    cas: &Cas,
    cwd: &Path,
    old: &WarmManifest,
    desired: &BTreeMap<PathBuf, Digest>,
    writable: &BTreeSet<PathBuf>,
) -> io::Result<SyncStats> {
    sync_with_executables(cas, cwd, old, desired, writable, &BTreeSet::new())
}

pub(crate) fn sync_with_executables(
    cas: &Cas,
    cwd: &Path,
    old: &WarmManifest,
    desired: &BTreeMap<PathBuf, Digest>,
    writable: &BTreeSet<PathBuf>,
    executable: &BTreeSet<PathBuf>,
) -> io::Result<SyncStats> {
    let items: Vec<(&PathBuf, Digest)> = desired.iter().map(|(p, d)| (p, *d)).collect();
    if items.len() >= 16 {
        let mut parents = HashSet::new();
        for &(rel, digest) in &items {
            let needs_place =
                writable.contains(rel) || old.entry(rel).is_none_or(|prev| prev.digest != digest);
            if needs_place {
                if let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
                    if parents.insert(parent) {
                        fs::create_dir_all(cwd.join(parent))?;
                    }
                }
            }
        }
    }

    let left = AtomicUsize::new(0);
    let replaced = AtomicUsize::new(0);
    let added = AtomicUsize::new(0);

    // Added / changed / unchanged (drift-checked).
    parallel_for_each(&items, 16, |&(rel, digest)| {
        let is_writable = writable.contains(rel);
        let is_executable = executable.contains(rel);
        let dest = cwd.join(rel);
        match old.entry(rel) {
            Some(prev) if prev.digest == digest && !is_writable => {
                // Drift check: the baseline says this digest is already placed;
                // verify the file on disk still carries the committed stat
                // facts. Any mismatch re-places — self-healing, in the safe
                // direction (a fresh mtime forces the tool to reconsider).
                if prev.matches_input(&dest, Some(is_executable)) {
                    left.fetch_add(1, Ordering::Relaxed);
                } else {
                    place_fresh(cas, &dest, &digest, is_writable, is_executable)?;
                    replaced.fetch_add(1, Ordering::Relaxed);
                }
            }
            Some(_) => {
                place_fresh(cas, &dest, &digest, is_writable, is_executable)?;
                replaced.fetch_add(1, Ordering::Relaxed);
            }
            None => {
                place_fresh(cas, &dest, &digest, is_writable, is_executable)?;
                added.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    })?;

    // Removed: present last time, not declared now. Leaving a stale source file behind
    // is a phantom compile, so this is correctness, not tidiness.
    let removals: Vec<&PathBuf> = old
        .iter()
        .filter_map(|(rel, _)| (!desired.contains_key(rel)).then_some(rel))
        .collect();
    parallel_for_each(&removals, 16, |rel| remove(&cwd.join(rel)))?;

    Ok(SyncStats {
        left: left.into_inner(),
        replaced: replaced.into_inner(),
        added: added.into_inner(),
        removed: removals.len(),
    })
}

/// Place `digest`'s content at `dest` as a **fresh** file with a distinct inode and
/// mtime = now, which is the freshness cargo's mtime-based check requires (§5.5).
fn place_fresh(
    cas: &Cas,
    dest: &Path,
    digest: &Digest,
    writable: bool,
    executable: bool,
) -> io::Result<()> {
    // Crash-injection point: after the old file is removed and before the new
    // bytes land — the "torn warm input" crash state. The commit record is
    // already gone (BEGIN), so the next run cold-populates rather than trust
    // this tree.
    anneal_core::crash_point("warm-input-place");
    cas.clone_private_into(digest, dest, writable, executable)?;
    Ok(())
}

/// Remove a file if present (idempotent). Works on a read-only file — removal needs write
/// permission on the parent directory, not on the file.
fn remove(dest: &Path) -> io::Result<()> {
    match fs::remove_file(dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_store::WarmEntry;
    use std::fs::OpenOptions;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    #[test]
    fn input_only_reuse_discards_nested_writes_without_following_links() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("work");
        fs::create_dir_all(root.join("src/out")).unwrap();
        fs::create_dir_all(root.join("deps")).unwrap();
        fs::write(root.join("src/lib"), "source").unwrap();
        fs::write(root.join("deps/archive"), "dep").unwrap();
        fs::write(tmp.path().join("outside"), "safe").unwrap();
        fs::write(root.join("src/out/stray"), "untracked").unwrap();
        std::os::unix::fs::symlink(tmp.path(), root.join("src/link")).unwrap();
        retain_inputs(&root, [Path::new("src/lib"), Path::new("deps")].into_iter()).unwrap();
        assert!(!root.join("src/out").exists());
        assert!(root.join("src/link").symlink_metadata().is_err());
        assert_eq!(fs::read(tmp.path().join("outside")).unwrap(), b"safe");
        assert_eq!(fs::read(root.join("src/lib")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("deps/archive")).unwrap(), b"dep");
    }

    #[test]
    fn nested_parallel_passes_preserve_order_and_propagate_failures() {
        let items: Vec<_> = (0..128).collect();
        let sums = parallel_map(&items, 8, |a| {
            let vals = parallel_map(&items, 32, |b| Ok(a + b))?;
            Ok(vals.into_iter().sum::<usize>())
        })
        .unwrap();
        assert_eq!(
            sums,
            items.iter().map(|i| 8128 + 128 * i).collect::<Vec<_>>()
        );
        let err = parallel_for_each(&items, 4, |i| {
            if *i == 33 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    fn setup() -> (tempfile::TempDir, Cas, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        (tmp, cas, cwd)
    }

    /// A committed baseline for `pairs`, recording each file's real stat — the
    /// shape a COMMIT produces via [`WarmManifest::record`].
    fn manifest(cwd: &Path, pairs: &[(&str, Digest)]) -> WarmManifest {
        let desired: BTreeMap<PathBuf, Digest> =
            pairs.iter().map(|(p, d)| (PathBuf::from(p), *d)).collect();
        WarmManifest::record("test-owner", cwd, &desired).unwrap()
    }

    fn desired(pairs: &[(&str, Digest)]) -> BTreeMap<PathBuf, Digest> {
        pairs.iter().map(|(p, d)| (PathBuf::from(p), *d)).collect()
    }

    fn writable(paths: &[&str]) -> BTreeSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn mtime(p: &Path) -> SystemTime {
        fs::metadata(p).unwrap().modified().unwrap()
    }

    #[test]
    fn private_tree_preserves_times_and_breaks_aliases_without_following_links() {
        let (_tmp, _, cwd) = setup();
        let src = cwd.join("source");
        let dest = cwd.join("dest");
        fs::create_dir_all(src.join("deps")).unwrap();
        let file = src.join("deps/file");
        fs::write(&file, b"original").unwrap();
        fs::hard_link(&file, src.join("alias")).unwrap();
        for path in [&file, &src.join("deps"), &src] {
            fs::File::open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100))
                .unwrap();
        }
        copy_private(&src, &dest).unwrap();
        for path in ["", "deps", "deps/file"] {
            assert_eq!(mtime(&src.join(path)), mtime(&dest.join(path)));
        }
        fs::write(dest.join("deps/file"), b"changed").unwrap();
        assert_eq!(fs::read(file).unwrap(), b"original");
        assert_eq!(fs::read(dest.join("alias")).unwrap(), b"original");
        std::os::unix::fs::symlink(&dest, src.join("deps/link")).unwrap();
        assert!(copy_private(&src, &cwd.join("bad")).is_err());
    }

    #[test]
    fn detach_file_breaks_hardlinks_and_preserves_metadata() {
        let (_tmp, _, cwd) = setup();
        let file = cwd.join("obj.o");
        let alias = cwd.join("alias.o");
        fs::write(&file, b"compiled-object").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(12345);
        fs::File::open(&file).unwrap().set_modified(stamp).unwrap();
        fs::hard_link(&file, &alias).unwrap();
        assert_eq!(fs::symlink_metadata(&file).unwrap().nlink(), 2);

        detach_file(&file).unwrap();
        assert_eq!(fs::symlink_metadata(&file).unwrap().nlink(), 1);
        assert_eq!(fs::symlink_metadata(&alias).unwrap().nlink(), 1);
        assert_eq!(fs::read(&file).unwrap(), b"compiled-object");
        assert_eq!(mtime(&file), stamp);
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o640
        );
        fs::write(&alias, b"mutated").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"compiled-object");
        assert_eq!(fs::read_dir(&cwd).unwrap().count(), 2);
    }

    #[test]
    fn clone_entry_rejects_symlinks() {
        let (_tmp, _, cwd) = setup();
        let target = cwd.join("real");
        let link = cwd.join("link");
        fs::write(&target, b"data").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(clone_entry(&link, &cwd.join("out")).is_err());
    }

    fn inode(p: &Path) -> u64 {
        fs::metadata(p).unwrap().ino()
    }

    #[test]
    fn unchanged_file_is_left_untouched() {
        // An unchanged, drift-verified file must keep its identity (same inode)
        // and mtime, so the inner tool's fingerprint skips it.
        let (_t, cas, cwd) = setup();
        let d = cas.put(b"hello").unwrap();
        place_fresh(&cas, &cwd.join("src/lib.rs"), &d, false, false).unwrap();
        let before_ino = inode(&cwd.join("src/lib.rs"));
        let before_mtime = mtime(&cwd.join("src/lib.rs"));

        let stats = sync(
            &cas,
            &cwd,
            &manifest(&cwd, &[("src/lib.rs", d)]),
            &desired(&[("src/lib.rs", d)]),
            &writable(&[]),
        )
        .unwrap();

        assert_eq!(
            stats,
            SyncStats {
                left: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            inode(&cwd.join("src/lib.rs")),
            before_ino,
            "unchanged file must not be rewritten"
        );
        assert_eq!(
            mtime(&cwd.join("src/lib.rs")),
            before_mtime,
            "unchanged file must keep its mtime"
        );
    }

    #[test]
    fn drifted_unchanged_file_is_replaced() {
        // The manifest says digest D at stat S, but the file on disk was
        // touched since the commit (here: same bytes, new mtime — the drift
        // check is content-blind by design). Sync must re-place it: a fresh
        // inode and mtime, so the native tool reconsiders it.
        let (_t, cas, cwd) = setup();
        let d = cas.put(b"hello").unwrap();
        let p = cwd.join("src/lib.rs");
        place_fresh(&cas, &p, &d, false, false).unwrap();
        let committed = manifest(&cwd, &[("src/lib.rs", d)]);

        // Simulate drift: touch the file's mtime without changing content.
        // (Inputs are placed 0444; make this one writable first so the test
        // can open it — an external mutator would have the same effect.)
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        let future = SystemTime::now() + Duration::from_secs(3600);
        OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(future)
            .unwrap();

        let stats = sync(
            &cas,
            &cwd,
            &committed,
            &desired(&[("src/lib.rs", d)]),
            &writable(&[]),
        )
        .unwrap();
        assert_eq!(
            stats,
            SyncStats {
                replaced: 1,
                ..Default::default()
            },
            "drifted input must be re-placed"
        );
        assert!(mtime(&p) <= SystemTime::now() + Duration::from_secs(1));
    }

    #[test]
    fn changed_file_gets_new_content_and_a_fresh_mtime() {
        // The mtime-hazard fix: even if the on-disk file carries a STALE mtime (as a
        // hardlink/clone of an old CAS blob would), after sync the changed file must have
        // current content AND a fresh mtime — or cargo would silently skip the change.
        let (_t, cas, cwd) = setup();
        let old = cas.put(b"const V: u32 = 1;").unwrap();
        let new = cas.put(b"const V: u32 = 2;").unwrap();
        let p = cwd.join("src/lib.rs");

        // Stage an old file and backdate its mtime by an hour (simulate the stale blob).
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"const V: u32 = 1;").unwrap();
        let stale = SystemTime::now() - Duration::from_secs(3600);
        OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(stale)
            .unwrap();
        assert!(
            mtime(&p) < SystemTime::now() - Duration::from_secs(1800),
            "precondition: mtime is stale"
        );

        let before = SystemTime::now();
        let stats = sync(
            &cas,
            &cwd,
            &manifest(&cwd, &[("src/lib.rs", old)]),
            &desired(&[("src/lib.rs", new)]),
            &writable(&[]),
        )
        .unwrap();

        assert_eq!(
            stats,
            SyncStats {
                replaced: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            fs::read(&p).unwrap(),
            b"const V: u32 = 2;",
            "content must be the new blob"
        );
        assert!(
            mtime(&p) >= before,
            "changed file must get a fresh mtime, not the stale one"
        );
        // Read-only, like a materialized input.
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }

    #[test]
    fn added_file_is_created_and_removed_file_is_unlinked() {
        let (_t, cas, cwd) = setup();
        let keep = cas.put(b"keep").unwrap();
        let gone = cas.put(b"gone").unwrap();
        let fresh = cas.put(b"fresh").unwrap();
        place_fresh(&cas, &cwd.join("keep.rs"), &keep, false, false).unwrap();
        place_fresh(&cas, &cwd.join("gone.rs"), &gone, false, false).unwrap();

        let stats = sync(
            &cas,
            &cwd,
            &manifest(&cwd, &[("keep.rs", keep), ("gone.rs", gone)]),
            &desired(&[("keep.rs", keep), ("new.rs", fresh)]),
            &writable(&[]),
        )
        .unwrap();

        assert_eq!(
            stats,
            SyncStats {
                left: 1,
                added: 1,
                removed: 1,
                ..Default::default()
            }
        );
        assert!(cwd.join("new.rs").exists(), "added file must be created");
        assert!(
            !cwd.join("gone.rs").exists(),
            "removed file must be unlinked"
        );
        assert_eq!(fs::read(cwd.join("new.rs")).unwrap(), b"fresh");
    }

    #[test]
    fn replacing_a_read_only_file_succeeds() {
        // place_fresh leaves files 0444; the next sync must still be able to replace them.
        let (_t, cas, cwd) = setup();
        let a = cas.put(b"a").unwrap();
        let b = cas.put(b"b").unwrap();
        place_fresh(&cas, &cwd.join("x.rs"), &a, false, false).unwrap();
        assert_eq!(
            fs::metadata(cwd.join("x.rs")).unwrap().permissions().mode() & 0o777,
            0o444
        );

        sync(
            &cas,
            &cwd,
            &manifest(&cwd, &[("x.rs", a)]),
            &desired(&[("x.rs", b)]),
            &writable(&[]),
        )
        .unwrap();
        assert_eq!(fs::read(cwd.join("x.rs")).unwrap(), b"b");
    }

    #[test]
    fn writable_input_is_refreshed_even_when_digest_is_unchanged() {
        // A mutable input may have been edited by the prior warm run, so the next reuse
        // cannot trust the on-disk bytes just because the desired digest is unchanged.
        let (_t, cas, cwd) = setup();
        let lock = cas.put(b"lockfile").unwrap();
        let p = cwd.join("pnpm-lock.yaml");
        place_fresh(&cas, &p, &lock, true, false).unwrap();
        fs::write(&p, b"mutated by tool").unwrap();

        let stats = sync(
            &cas,
            &cwd,
            &manifest(&cwd, &[("pnpm-lock.yaml", lock)]),
            &desired(&[("pnpm-lock.yaml", lock)]),
            &writable(&["pnpm-lock.yaml"]),
        )
        .unwrap();

        assert_eq!(
            stats,
            SyncStats {
                replaced: 1,
                ..Default::default()
            }
        );
        assert_eq!(fs::read(&p).unwrap(), b"lockfile");
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn baseline_without_stat_facts_still_replaces() {
        // A hand-built entry with zeroed stat facts (a file that could not be
        // stat'd at commit) must fail the drift check and re-place — the
        // fail-safe direction for missing information.
        let (_t, cas, cwd) = setup();
        let d = cas.put(b"x").unwrap();
        let p = cwd.join("a.rs");
        place_fresh(&cas, &p, &d, false, false).unwrap();
        let baseline = WarmManifest::new(
            "owner",
            [(
                PathBuf::from("a.rs"),
                WarmEntry {
                    digest: d,
                    mtime_nanos: 0,
                    ctime_nanos: 0,
                    size: 0,
                },
            )]
            .into_iter()
            .collect(),
        );
        let stats = sync(
            &cas,
            &cwd,
            &baseline,
            &desired(&[("a.rs", d)]),
            &writable(&[]),
        )
        .unwrap();
        assert_eq!(stats.replaced, 1);
    }

    #[test]
    fn parallel_sync_reconciles_large_tree_with_drift_writable_added_and_removed() {
        let (_t, cas, cwd) = setup();
        let mut initial = BTreeMap::new();
        for i in 0..72 {
            let rel = PathBuf::from(format!("pkg/g{:02}/f_{i:03}.rs", i / 12));
            let body = format!("pub const N: usize = {i};\n");
            let d = cas.put(body.as_bytes()).unwrap();
            place_fresh(&cas, &cwd.join(&rel), &d, i == 5, false).unwrap();
            initial.insert(rel, d);
        }
        let committed = WarmManifest::record("parallel-sync", &cwd, &initial).unwrap();
        let unchanged_path = cwd.join("pkg/g00/f_000.rs");
        let unchanged_ino = inode(&unchanged_path);
        let unchanged_mtime = mtime(&unchanged_path);

        // Simulate drift on f_010 (same bytes, future mtime) and mutation on writable f_005.
        let drifted = cwd.join("pkg/g00/f_010.rs");
        fs::set_permissions(&drifted, fs::Permissions::from_mode(0o644)).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&drifted)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        fs::write(cwd.join("pkg/g00/f_005.rs"), b"mutated").unwrap();

        let mut next = initial.clone();
        // Edit f_020
        let edited_d = cas.put(b"pub const N: usize = 999;\n").unwrap();
        next.insert(PathBuf::from("pkg/g01/f_020.rs"), edited_d);
        // Remove f_070 and f_071
        next.remove(&PathBuf::from("pkg/g05/f_070.rs"));
        next.remove(&PathBuf::from("pkg/g05/f_071.rs"));
        // Add 2 new files in a brand-new directory
        let added_d = cas.put(b"pub const ADDED: bool = true;\n").unwrap();
        next.insert(PathBuf::from("pkg/new_dir/a.rs"), added_d);
        next.insert(PathBuf::from("pkg/new_dir/b.rs"), added_d);

        let stats = sync_with_executables(
            &cas,
            &cwd,
            &committed,
            &next,
            &writable(&["pkg/g00/f_005.rs"]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(
            stats,
            SyncStats {
                left: 67,
                replaced: 3, // f_005 (writable), f_010 (drifted), f_020 (changed)
                added: 2,
                removed: 2,
            }
        );
        assert_eq!(inode(&unchanged_path), unchanged_ino);
        assert_eq!(mtime(&unchanged_path), unchanged_mtime);
        assert_eq!(
            fs::read_to_string(cwd.join("pkg/g00/f_005.rs")).unwrap(),
            "pub const N: usize = 5;\n"
        );
        assert_eq!(
            fs::read_to_string(cwd.join("pkg/g01/f_020.rs")).unwrap(),
            "pub const N: usize = 999;\n"
        );
        assert!(!cwd.join("pkg/g05/f_070.rs").exists());
        assert!(!cwd.join("pkg/g05/f_071.rs").exists());
        assert_eq!(
            fs::read_to_string(cwd.join("pkg/new_dir/a.rs")).unwrap(),
            "pub const ADDED: bool = true;\n"
        );
    }

    #[test]
    fn remove_dir_contents_parallel_clears_target_without_following_symlinks() {
        let (_t, _, cwd) = setup();
        let outside_dir = cwd.join("outside_dir");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("keep.txt");
        fs::write(&outside_file, b"precious").unwrap();

        let target = cwd.join("target");
        for sub in ["deps", ".fingerprint", "build", "incremental"] {
            let dir = target.join("debug").join(sub);
            fs::create_dir_all(&dir).unwrap();
            for i in 0..24 {
                fs::write(dir.join(format!("item-{i:02}")), b"artifact").unwrap();
            }
        }
        std::os::unix::fs::symlink(&outside_dir, target.join("debug/deps/escape-dir")).unwrap();
        std::os::unix::fs::symlink(&outside_file, target.join("debug/escape-file")).unwrap();
        fs::write(target.join(".rustc_info.json"), b"{}").unwrap();

        remove_dir_contents_parallel(&target).unwrap();
        assert!(target.is_dir(), "target root directory must remain");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert_eq!(
            fs::read(&outside_file).unwrap(),
            b"precious",
            "symlink targets outside cwd/target must never be deleted"
        );
    }
}
