//! Derived filesystem views of immutable tree artifacts. These are never cache
//! roots: the action result and its CAS manifest remain authoritative.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anneal_core::{Digest, DigestHasher};

use crate::gc::{store_digest, sweep_entries};
use crate::WorkspaceGuard;

const STAGE_PREFIX: &str = ".tmp-";
const STAGE_SUFFIX_LEN: usize = 6;

impl WorkspaceGuard {
    /// Return a mount source for a **read-only** bind, valid while the store
    /// lock is held. Never expose this directory through a writable mount.
    pub fn tree_mount(&self, digest: &Digest) -> io::Result<PathBuf> {
        self.publish_view(digest.to_hex(), |stage| {
            anneal_snapshot::tree::materialize(
                self.store().cas(),
                digest,
                &stage.join("root"),
                false,
            )
        })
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
        let root = self
            .store()
            .store_root()
            .join("trees")
            .join(&name)
            .join("root");
        if root.is_dir() {
            return Ok(root);
        }
        let _claim = self
            .claim_producer(&key, std::time::Duration::from_secs(10))
            .ok();
        self.publish_view(name, |stage| {
            // Materialize from the original manifests, without a second copy
            // of the individual package views or any mutable workspace data.
            let root = stage.join("root");
            fs::create_dir_all(&root)?;
            let mut members = String::new();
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
        })
    }

    fn publish_view(
        &self,
        name: String,
        populate: impl FnOnce(&std::path::Path) -> io::Result<()>,
    ) -> io::Result<PathBuf> {
        let views = self.store().store_root().join("trees");
        let dest = views.join(name);
        let root = dest.join("root");
        if root.is_dir() {
            return Ok(root);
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
        match fs::rename(stage, dest) {
            Ok(()) => Ok(root),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                ) && root.is_dir() =>
            {
                Ok(root)
            }
            Err(e) => Err(e),
        }
    }

    /// Called only by exclusive GC, so even abandoned staging dirs are idle.
    pub(crate) fn sweep_tree_mounts(&self, live: impl Fn(&Digest) -> bool) -> io::Result<()> {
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
                    }
                }
            } else if let Some(digest) = store_digest(name) {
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
