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
//!   records `(mtime, size)` at commit, and reuse stat-checks each unchanged input.
//!   A mismatch means something touched the file since the commit (power loss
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

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
#[cfg(any(test, target_os = "macos"))]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_store::WarmManifest;

/// Copy a Cargo target without sharing writable inodes or following links.
/// Preserve fingerprint mtimes even on filesystems without reflinks.
pub(crate) fn copy_private(source: &Path, dest: &Path) -> io::Result<()> {
    private_tree(source, dest, true)
}

/// Preserve the last successful checkpoint only when every file can be
/// cloned. Falling back to copying a large rustc query graph is too costly.
pub(crate) fn clone_private(source: &Path, dest: &Path) -> io::Result<()> {
    private_tree(source, dest, false)
}

fn private_tree(source: &Path, dest: &Path, allow_copy: bool) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if source.symlink_metadata()?.is_dir() && clone_directory(source, dest)? {
        return validate_clone(source, dest, 0);
    }
    copy_tree(source, dest, allow_copy)
}

// APFS can clone a complete Cargo target in one syscall. A failed clone
// leaves the destination absent, so other volumes can use the file path.
#[cfg(target_os = "macos")]
fn clone_directory(source: &Path, dest: &Path) -> io::Result<bool> {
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
        if allow_copy {
            fs::copy(source, dest)?;
        } else {
            cow_core::transfer(source, dest, false)?;
            fs::set_permissions(dest, meta.permissions())?;
        }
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
    let mut stats = SyncStats::default();

    // Added / changed / unchanged.
    for (rel, digest) in desired {
        let is_writable = writable.contains(rel);
        let is_executable = executable.contains(rel);
        match old.entry(rel) {
            Some(prev) if prev.digest == *digest && !is_writable => {
                // Drift check: the baseline says this digest is already placed;
                // verify the file on disk still carries the committed stat
                // facts. Any mismatch re-places — self-healing, in the safe
                // direction (a fresh mtime forces the tool to reconsider).
                if prev.matches_file(&cwd.join(rel)) {
                    stats.left += 1;
                } else {
                    place_fresh(cas, &cwd.join(rel), digest, is_writable, is_executable)?;
                    stats.replaced += 1;
                }
            }
            Some(_) => {
                place_fresh(cas, &cwd.join(rel), digest, is_writable, is_executable)?;
                stats.replaced += 1;
            }
            None => {
                place_fresh(cas, &cwd.join(rel), digest, is_writable, is_executable)?;
                stats.added += 1;
            }
        }
    }

    // Removed: present last time, not declared now. Leaving a stale source file behind
    // is a phantom compile, so this is correctness, not tidiness.
    for (rel, _) in old.iter() {
        if !desired.contains_key(rel) {
            remove(&cwd.join(rel))?;
            stats.removed += 1;
        }
    }

    Ok(stats)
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
}
