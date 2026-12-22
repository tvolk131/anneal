//! Derived filesystem views of immutable tree artifacts. These are never cache
//! roots: the action result and its CAS manifest remain authoritative.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anneal_core::{Digest, DigestHasher};
use anneal_snapshot::{
    tree::{decode_manifest, TreeEntryKind},
    verify_members,
};
use rustix::{
    fs::{openat, readlinkat, Dir, Mode, OFlags, CWD},
    io::Errno,
};

use crate::gc::{store_digest, sweep_entries};
use crate::WorkspaceGuard;

mod template;

const STAGE_PREFIX: &str = ".tmp-";
const STAGE_SUFFIX_LEN: usize = 6;

impl WorkspaceGuard {
    /// Return a mount source for a **read-only** bind, valid while the store
    /// lock is held. Never expose this directory through a writable mount.
    pub fn tree_mount(&self, digest: &Digest) -> io::Result<PathBuf> {
        self.tree_view(digest, false)
    }

    /// A lower layer for a disposable Linux overlay. Mode bits must permit
    /// writes after copy-up. Never bind this path writable or hand it to
    /// a process outside an overlay.
    #[cfg(target_os = "linux")]
    pub fn tree_overlay_lower(&self, digest: &Digest) -> io::Result<PathBuf> {
        self.tree_view(digest, true)
    }

    fn tree_view(&self, digest: &Digest, overlay: bool) -> io::Result<PathBuf> {
        let name = if overlay {
            format!("overlay-{digest}")
        } else {
            digest.to_hex()
        };
        self.publish_view(
            name,
            None,
            |root_fd| matches_manifest_fd(self.store().cas(), digest, root_fd, overlay),
            |stage| {
                anneal_snapshot::tree::materialize(
                    self.store().cas(),
                    digest,
                    &stage.join("root"),
                    overlay,
                )
            },
        )
    }

    /// Publish one immutable directory for an exact set of named sibling
    /// trees. Only these packages are visible inside the sandbox. Neither
    /// workspace labels nor package order affect the view's identity.
    pub fn tree_set_mount(&self, packages: &BTreeMap<PathBuf, Digest>) -> io::Result<PathBuf> {
        let mut hash = DigestHasher::new();
        hash.update(b"anneal-tree-set-v1\0");
        for (name, digest) in packages {
            if name.file_name() != Some(name.as_os_str()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected one tree name",
                ));
            }
            let bytes = name.as_os_str().as_encoded_bytes();
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
            hash.update(digest.as_bytes());
        }
        let key = hash.finalize();
        let name = format!("set-{key}");
        // Concurrent cold checkouts should only link the package set once.
        // Publication is still atomic if locks are unavailable or time out.
        self.publish_view(
            name,
            Some(&key),
            |root_fd| matches_tree_set_fd(self.store().cas(), packages, root_fd),
            |stage| {
                // Materialize from the original manifests, without a second copy
                // of the individual package views or any mutable workspace data.
                let root = stage.join("root");
                fs::create_dir_all(&root)?;
                let mut members = String::with_capacity(packages.len().saturating_mul(65));
                for (name, digest) in packages {
                    anneal_snapshot::tree::materialize(
                        self.store().cas(),
                        digest,
                        &root.join(name),
                        false,
                    )?;
                    members.push_str(&digest.to_hex());
                    members.push('\n');
                }
                fs::write(stage.join("members"), members)
            },
        )
    }

    fn publish_view(
        &self,
        name: String,
        claim_key: Option<&Digest>,
        validate: impl Fn(OwnedFd) -> io::Result<bool>,
        populate: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<PathBuf> {
        let views = self.store().store_root().join("trees");
        let dest = views.join(name);
        let root = dest.join("root");

        let mut existing = probe_view_root(&dest)?;
        let _claim = if matches!(existing, ViewProbe::Missing) {
            if let Some(key) = claim_key {
                let claim = self
                    .claim_producer(key, std::time::Duration::from_secs(10))
                    .ok();
                existing = probe_view_root(&dest)?;
                claim
            } else {
                None
            }
        } else {
            None
        };

        match existing {
            ViewProbe::Root(root_fd) => {
                if validate(root_fd)? {
                    return Ok(root);
                }
                return self.recover_view(populate);
            }
            ViewProbe::Invalid => {
                return self.recover_view(populate);
            }
            ViewProbe::Missing => {}
        }

        fs::create_dir_all(&views)?;
        let tmp = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .rand_bytes(STAGE_SUFFIX_LEN)
            .tempdir_in(&views)?;
        let stage = tmp.path().join("view");
        populate(&stage)?;
        // Publish a nonempty envelope even for an empty tree. A competing
        // checkout cannot replace a published view, including during a bind.
        match fs::rename(stage, &dest) {
            Ok(()) => Ok(root),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                ) =>
            {
                match probe_view_root(&dest)? {
                    ViewProbe::Root(root_fd) => {
                        if validate(root_fd)? {
                            Ok(root)
                        } else {
                            Err(e)
                        }
                    }
                    _ => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn recover_view(&self, populate: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
        // A concurrent process can still be mounting this directory.
        // Don't edit or delete it. Reconstruct a private replacement
        // from verified objects, swept on the next workspace lock.
        let tmp = tempfile::Builder::new()
            .prefix("tree-recovery-")
            .tempdir_in(self.store().sandboxes_root())?;
        populate(tmp.path())?;
        Ok(tmp.keep().join("root"))
    }

    /// Called only by exclusive GC, so even abandoned staging dirs are idle.
    pub(crate) fn sweep_tree_mounts(&self, live: impl Fn(&Digest) -> bool) -> io::Result<()> {
        self.sweep_tree_templates(&live)?;
        let views = self.store().store_root().join("trees");
        let Some(entries) = sweep_entries(&views)? else {
            return Ok(());
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if let Some(suffix) = name.strip_prefix(STAGE_PREFIX) {
                if suffix.len() == STAGE_SUFFIX_LEN
                    && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    let stage = path.join("view");
                    if view_layout(&stage)?.is_some() {
                        fs::remove_dir_all(stage)?;
                        let _ = fs::remove_dir(path);
                    } else {
                        // A crash right after renaming `view` into place (or
                        // before populating it) leaves an empty `.tmp-XXXXXX`
                        // envelope. `remove_dir` succeeds only when empty, so
                        // non-empty foreign directories are never disturbed.
                        let _ = fs::remove_dir(path);
                    }
                }
            } else if let Some(digest) = store_digest(name.strip_prefix("overlay-").unwrap_or(name))
            {
                if !live(&digest) && view_layout(&path)? == Some(View::Single) {
                    fs::remove_dir_all(path)?;
                }
            } else if name.strip_prefix("set-").and_then(store_digest).is_some()
                && view_layout(&path)? == Some(View::Set)
            {
                // Missing or malformed indexes don't establish ownership.
                // Validate all members before acting on a dead one.
                let Ok(members) = fs::read_to_string(path.join("members")) else {
                    continue;
                };
                let Some(digests) = members
                    .lines()
                    .map(store_digest)
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                if digests.iter().any(|d| !live(d)) {
                    fs::remove_dir_all(path)?;
                }
            }
        }
        Ok(())
    }
}

enum ViewProbe {
    Missing,
    Invalid,
    Root(OwnedFd),
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// An unrelated entry, a missing member, or a symlink in place of a
/// directory invalidates the view. Propagate other I/O failures.
fn probe_view_root(dest: &Path) -> io::Result<ViewProbe> {
    let envelope = match openat(CWD, dest, DIRECTORY, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(ViewProbe::Missing),
        Err(Errno::LOOP | Errno::NOTDIR | Errno::ACCESS) => return Ok(ViewProbe::Invalid),
        Err(e) => return Err(e.into()),
    };
    match openat(envelope, "root", DIRECTORY, Mode::empty()) {
        Ok(fd) => Ok(ViewProbe::Root(fd)),
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR | Errno::ACCESS) => Ok(ViewProbe::Invalid),
        Err(e) => Err(e.into()),
    }
}

// Walk from an already-open root one component at a time. A malicious
// manifest must not force recursion or one live file descriptor per level.
fn open_directory(root: &OwnedFd, path: &Path) -> io::Result<Option<OwnedFd>> {
    let mut current = None;
    for part in path.iter() {
        let parent = current.as_ref().unwrap_or(root);
        match openat(parent, part, DIRECTORY, Mode::empty()) {
            Ok(fd) => current = Some(fd),
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(current)
}

/// Exact byte names matter even on case-insensitive filesystems.
fn exact_members(
    dir: &OwnedFd,
    expected: usize,
    contains: impl Fn(&OsStr) -> bool,
) -> io::Result<bool> {
    let mut count = 0;
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        count += 1;
        if count > expected || !contains(OsStr::from_bytes(bytes)) {
            return Ok(false);
        }
    }
    Ok(count == expected)
}

fn matches_tree_set_fd(
    cas: &anneal_cas::Cas,
    packages: &BTreeMap<PathBuf, Digest>,
    root: OwnedFd,
) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    if rustix::fs::fstat(&root)?.st_flags != 0 {
        return Ok(false);
    }
    if !exact_members(&root, packages.len(), |name| {
        packages.contains_key(Path::new(name))
    })? {
        return Ok(false);
    }
    let packages: Vec<_> = packages.iter().collect();
    verify_members(&packages, |(name, digest)| {
        let Some(package) = open_directory(&root, name)? else {
            return Ok(false);
        };
        matches_manifest_fd(cas, digest, package, false)
    })
}

// Group entries by parent once, including implicit directories. Each worker
// checks one directory relative to the pinned root. A large flat directory
// can use the same bounded helper budget to hash files in parallel.
fn matches_manifest_fd(
    cas: &anneal_cas::Cas,
    digest: &Digest,
    root: OwnedFd,
    overlay: bool,
) -> io::Result<bool> {
    let entries = decode_manifest(cas, digest)?;
    let mut dirs: HashMap<&Path, HashMap<&OsStr, &TreeEntryKind>> = HashMap::new();
    dirs.entry(Path::new("")).or_default();
    for entry in &entries {
        let mut path = entry.path.as_path();
        let mut kind = &entry.kind;
        if matches!(kind, TreeEntryKind::Dir) {
            dirs.entry(path).or_default();
        }
        while let Some(parent) = path.parent() {
            let children = dirs.entry(parent).or_default();
            let name = path.file_name().expect("validated normal path");
            if children.insert(name, kind).is_some() {
                break;
            }
            path = parent;
            kind = &TreeEntryKind::Dir;
        }
    }
    let dirs: Vec<_> = dirs.into_iter().collect();
    verify_members(&dirs, |(path, children)| {
        let opened = open_directory(&root, path)?;
        if opened.is_none() && !path.as_os_str().is_empty() {
            return Ok(false);
        }
        let dir = opened.as_ref().unwrap_or(&root);
        #[cfg(target_os = "macos")]
        if rustix::fs::fstat(dir)?.st_flags != 0 {
            return Ok(false);
        }
        if overlay && rustix::fs::fstat(dir)?.st_mode & 0o700 != 0o700 {
            return Ok(false);
        }
        if !exact_members(dir, children.len(), |n| children.contains_key(n))? {
            return Ok(false);
        }
        let entries: Vec<_> = children.iter().collect();
        verify_members(&entries, |(name, kind)| match kind {
            TreeEntryKind::Dir => Ok(true), // opened and checked separately, including empty dirs
            TreeEntryKind::Symlink(target) => match readlinkat(dir, **name, Vec::new()) {
                Ok(link) => Ok(link.as_bytes() == target.as_bytes()),
                Err(Errno::INVAL | Errno::NOENT) => Ok(false),
                Err(e) => Err(e.into()),
            },
            TreeEntryKind::File { digest, executable } => {
                let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
                let mut file = match openat(dir, **name, flags, Mode::empty()) {
                    Ok(fd) => fs::File::from(fd),
                    Err(
                        Errno::NOENT | Errno::LOOP | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP,
                    ) => return Ok(false),
                    Err(e) => return Err(e.into()),
                };
                let meta = file.metadata()?;
                #[cfg(target_os = "macos")]
                {
                    use std::os::macos::fs::MetadataExt as _;
                    if meta.st_flags() != 0 || meta.st_nlink() != 1 {
                        return Ok(false);
                    }
                }
                let expected =
                    (if *executable { 0o555 } else { 0o444 }) | if overlay { 0o200 } else { 0 };
                Ok(meta.is_file()
                    && meta.permissions().mode() & 0o7777 == expected
                    && anneal_cas::hash_reader_streaming(&mut file)? == *digest)
            }
        })
    })
}

#[derive(PartialEq, Eq)]
enum View {
    Single,
    Set,
}

/// Only a real root directory and an optional regular members index belong
/// in a view envelope. A digest or temporary name alone isn't sufficient.
fn view_layout(path: &Path) -> io::Result<Option<View>> {
    let Some(entries) = sweep_entries(path)? else {
        return Ok(None);
    };
    let mut root = false;
    let mut view = View::Single;
    for entry in entries {
        let entry = entry?;
        match entry.file_name().to_str() {
            Some("root") if entry.file_type()?.is_dir() => root = true,
            Some("members") if entry.file_type()?.is_file() => view = View::Set,
            _ => return Ok(None),
        }
    }
    Ok(root.then_some(view))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GcPolicy, Store, StoredResult};
    use std::fs;

    #[test]
    fn stale_derived_views_are_never_mounted_after_repair() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let dir = tmp.path().join("src");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("lib"), b"good").unwrap();
        let digest = anneal_snapshot::tree::capture(store.cas(), &dir).unwrap();
        let view = guard.tree_mount(&digest).unwrap();
        fs::remove_file(view.join("lib")).unwrap();
        fs::write(view.join("lib"), b"evil").unwrap();
        let fresh = guard.tree_mount(&digest).unwrap();
        assert_ne!(fresh, view);
        assert_eq!(fs::read(fresh.join("lib")).unwrap(), b"good");
        let packages = BTreeMap::from([(PathBuf::from("pkg"), digest)]);
        let set = guard.tree_set_mount(&packages).unwrap();
        let file = set.join("pkg/lib");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let repaired = guard.tree_set_mount(&packages).unwrap();
        assert_ne!(repaired, set);
        assert!(repaired
            .join("pkg/lib")
            .metadata()
            .unwrap()
            .permissions()
            .readonly());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::write(set.join("stray"), b"unexpected").unwrap();
        let fresh = guard.tree_set_mount(&packages).unwrap();
        assert!(!fresh.join("stray").exists());
        assert_eq!(fs::read(fresh.join("pkg/lib")).unwrap(), b"good");
    }

    #[test]
    fn exact_tree_sets_are_atomic_and_gc_tracks_every_member() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let package = |text: &str| {
            let src = tmp.path().join(text);
            fs::create_dir(&src).unwrap();
            fs::write(src.join("lib"), text).unwrap();
            anneal_snapshot::tree::capture(store.cas(), &src).unwrap()
        };
        let a = package("alpha");
        let b = package("beta");
        let set = |name: &str, tree| {
            BTreeMap::from([(PathBuf::from("a"), a), (PathBuf::from(name), tree)])
        };
        assert!(guard
            .tree_set_mount(&set("b", Digest::of(b"missing")))
            .is_err());
        assert!(guard.tree_set_mount(&set("../outside", b)).is_err());
        assert_eq!(
            fs::read_dir(store.store_root().join("trees"))
                .unwrap()
                .count(),
            0
        );
        let one = guard.tree_set_mount(&set("b", b)).unwrap();
        let two = guard.tree_set_mount(&set("c", b)).unwrap();
        let three = guard.tree_set_mount(&set("c", a)).unwrap();
        assert_eq!(one, guard.tree_set_mount(&set("b", b)).unwrap());
        assert_ne!(one, two);
        assert_ne!(two, three);
        assert_eq!(fs::read(two.join("c/lib")).unwrap(), b"beta");
        assert!(!one.join("c").exists() && !two.join("b").exists());
        assert!(!one.join("members").exists());
        guard
            .actions()
            .insert(
                &Digest::of(b"live"),
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("out".into(), a)]),
                    provenance: None,
                },
            )
            .unwrap();
        guard.gc(&GcPolicy::default()).unwrap();
        assert!(!one.exists() && !two.exists());
        assert!(three.join("c/lib").is_file());
    }

    #[test]
    fn mounts_publish_once_and_failed_placements_leave_no_view() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("file"), b"contents").unwrap();
        let tree = anneal_snapshot::tree::capture(store.cas(), &src).unwrap();
        let child = anneal_core::Digest::of(b"contents");
        store.cas().remove_blob(&child).unwrap();
        assert!(guard.tree_mount(&tree).is_err());
        let views = store.store_root().join("trees");
        assert_eq!(fs::read_dir(&views).unwrap().count(), 0);
        store.cas().put(b"contents").unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let path = guard.tree_mount(&tree).unwrap();
                    assert_eq!(fs::read(path.join("file")).unwrap(), b"contents");
                });
            }
        });
        assert_eq!(fs::read_dir(&views).unwrap().count(), 1);
        guard
            .gc(&GcPolicy {
                dry_run: true,
                ..GcPolicy::default()
            })
            .unwrap();
        assert_eq!(fs::read_dir(&views).unwrap().count(), 1);
        guard.gc(&GcPolicy::default()).unwrap();
        assert_eq!(fs::read_dir(views).unwrap().count(), 0);
    }
}
