//! One checkout-local, private source directory for selected Cargo tests.
//! Large workspaces otherwise pay for thousands of clone/unlink pairs per
//! edit. Never expose a live sandbox to a peer or retain a guest's changes.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anneal_action::{Action, ArtifactKind, InputSource};
use anneal_core::{Digest, DigestHasher};
use anneal_store::{Recovered, WarmEntry, WarmManifest, WorkspaceGuard};

const OWNER: &str = "cargo test sources";
const MIN_FILES: usize = 64;

fn key() -> Digest {
    Digest::of(b"anneal-test-sources-v1")
}

pub(crate) struct Sources {
    dir: PathBuf,
    files: BTreeMap<PathBuf, Digest>,
    /// Verified `(inventory_digest, logical_bytes)` when `refresh` left the
    /// restored tree untouched, avoiding a redundant full tree walk in `staged`.
    verified_inventory: Cell<Option<(Digest, u64)>>,
}

pub(crate) struct Staged {
    dir: PathBuf,
    stamp: Digest,
    manifest: WarmManifest,
}

// Bind the entire previous input map to the filesystem inventory. A partial
// record or a file touched since staging invalidates the whole directory.
fn signature(files: &BTreeMap<PathBuf, Digest>, inventory: Digest) -> Digest {
    let mut hash = DigestHasher::new();
    hash.update(inventory.as_bytes());
    for (path, digest) in files {
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(&[0]);
        hash.update(digest.as_bytes());
    }
    hash.finalize()
}

impl Sources {
    pub fn candidate(action: &Action) -> Option<Self> {
        let mut counts = BTreeMap::new();
        for input in action.inputs().values() {
            let mut parts = input.path.iter();
            let name = parts.next()?.to_str()?;
            if parts.next().is_some()
                && !name.starts_with('.')
                && !matches!(name, "vendor" | "target")
            {
                *counts.entry(name).or_insert(0usize) += 1;
            }
        }
        let (name, count) = counts.into_iter().max_by_key(|(_, n)| *n)?;
        if count < MIN_FILES || action.outputs().values().any(|p| p.starts_with(name)) {
            return None;
        }
        let mut files = BTreeMap::new();
        for input in action
            .inputs()
            .values()
            .filter(|i| i.path.starts_with(name))
        {
            let InputSource::Blob(digest) = input.source else {
                return None;
            };
            if input.kind != ArtifactKind::File || input.mirror_to_tree || input.writable {
                return None;
            }
            files.insert(input.path.clone(), digest);
        }
        Some(Self {
            dir: name.into(),
            files,
            verified_inventory: Cell::new(None),
        })
    }

    // Take exclusive possession before validation. A concurrent checkout
    // miss is harmless. Never construct a destination from cached paths.
    pub fn restore(&self, guard: &WorkspaceGuard, cwd: &Path) -> io::Result<bool> {
        let dest = cwd.join(&self.dir);
        let previous = {
            let warm = guard.warm(&key());
            let txn = warm.lock();
            let slot = txn.warm_dir();
            if !slot.symlink_metadata().is_ok_and(|m| m.is_dir())
                || !slot
                    .join("files")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_dir())
                || dest.symlink_metadata().is_ok()
            {
                return Ok(false);
            }
            let old = guard.store().load_warm_manifest(&key());
            if txn.begin().is_err() || fs::rename(slot.join("files"), &dest).is_err() {
                return Ok(false);
            }
            old
        };
        if let Ok(Recovered::Clean(old)) = previous {
            if self.refresh(guard, cwd, &old).is_ok() {
                return Ok(true);
            }
        }
        fs::remove_dir_all(dest)?;
        Ok(false)
    }

    fn refresh(&self, guard: &WorkspaceGuard, cwd: &Path, old: &WarmManifest) -> io::Result<()> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let stamp = old.entry(&self.dir).ok_or_else(invalid)?;
        if old.owner() != OWNER {
            return Err(invalid());
        }
        let mut previous = BTreeMap::new();
        for (path, entry) in old.iter() {
            if path == &self.dir {
                continue;
            }
            if !path.starts_with(&self.dir)
                || !path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return Err(invalid());
            }
            previous.insert(path.clone(), entry.digest);
        }
        let root = cwd.join(&self.dir);
        let (inventory, bytes) = WarmManifest::private_inventory(&root)?;
        if signature(&previous, inventory) != stamp.digest {
            return Err(invalid());
        }
        let to_update: Vec<(&PathBuf, Digest)> = self
            .files
            .iter()
            .filter_map(|(path, digest)| {
                (previous.get(path) != Some(digest)).then_some((path, *digest))
            })
            .collect();
        let mut mutated = !to_update.is_empty();
        if !to_update.is_empty() {
            if to_update.len() >= 16 {
                let mut parents = std::collections::HashSet::new();
                for &(path, _) in &to_update {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        if parents.insert(parent) {
                            fs::create_dir_all(cwd.join(parent))?;
                        }
                    }
                }
            }
            let cas = guard.store().cas();
            crate::warm::parallel_for_each(&to_update, 8, |&(path, digest)| {
                cas.clone_private_into(&digest, &cwd.join(path), false, false)?;
                Ok(())
            })?;
        }
        for path in previous.keys() {
            if !self.files.contains_key(path) {
                let target = cwd.join(path);
                match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                // Prune any now-empty parent directories strictly inside `root`
                // so deleted subdirectories do not leave phantom empty dirs.
                let mut parent = target.parent();
                while let Some(dir) = parent {
                    if dir == root || !dir.starts_with(&root) {
                        break;
                    }
                    if fs::remove_dir(dir).is_err() {
                        break;
                    }
                    parent = dir.parent();
                }
                mutated = true;
            }
        }
        self.verified_inventory
            .set((!mutated).then_some((inventory, bytes)));
        Ok(())
    }

    pub fn covers(&self, path: &Path) -> bool {
        path.starts_with(&self.dir)
    }

    pub fn staged(mut self, cwd: &Path) -> Option<Staged> {
        let (stamp, bytes) = match self.verified_inventory.get() {
            Some(cached) => cached,
            None => WarmManifest::private_inventory(&cwd.join(&self.dir)).ok()?,
        };
        if bytes > 128 * 1024 * 1024 {
            return None;
        }
        self.files
            .insert(self.dir.clone(), signature(&self.files, stamp));
        // refresh verifies the entire private inventory. Per-file stat
        // hints would duplicate that walk and are never consulted here.
        let entries = self
            .files
            .into_iter()
            .map(|(path, digest)| {
                (
                    path,
                    WarmEntry {
                        digest,
                        mtime_nanos: 0,
                        ctime_nanos: 0,
                        size: 0,
                    },
                )
            })
            .collect();
        Some(Staged {
            dir: self.dir,
            stamp,
            manifest: WarmManifest::new(OWNER, entries),
        })
    }
}

impl Staged {
    pub fn put_back(self, guard: &WorkspaceGuard, cwd: &Path) -> io::Result<()> {
        let dir = cwd.join(&self.dir);
        if WarmManifest::private_inventory(&dir)?.0 != self.stamp {
            return Ok(());
        }
        let warm = guard.warm(&key());
        let txn = warm.lock();
        let slot = txn.warm_dir();
        fs::create_dir_all(&slot)?;
        if !slot.symlink_metadata()?.is_dir() || slot.join("files").symlink_metadata().is_ok() {
            return Ok(());
        }
        txn.begin()?;
        fs::rename(dir, slot.join("files"))?;
        txn.commit(&self.manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt};

    #[test]
    fn only_intact_sources_move_between_sandboxes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = anneal_store::Store::open(tmp.path().join("store")).unwrap();
        let guard = store.lock().unwrap();
        let original = store.cas().put(b"original").unwrap();
        let edited = store.cas().put(b"modified").unwrap();
        let sources = |digest, n| {
            let mut builder = Action::builder("probe", ["./probe"]);
            for i in 0..n {
                builder = builder.source_input(
                    format!("src{i}"),
                    format!("src/{i}.rs"),
                    if i == 0 { digest } else { original },
                );
            }
            Sources::candidate(&builder.build())
        };
        assert!(sources(original, MIN_FILES - 1).is_none());
        let cwd = tmp.path().join("work");
        let peer = tmp.path().join("peer");
        fs::create_dir(&peer).unwrap();
        let dir = cwd.join("src");
        let save = || {
            let plan = sources(original, MIN_FILES).unwrap();
            for (path, digest) in &plan.files {
                store
                    .cas()
                    .clone_private_into(digest, &cwd.join(path), false, false)
                    .unwrap();
            }
            let inode = dir.join("1.rs").metadata().unwrap().ino();
            plan.staged(&cwd).unwrap().put_back(&guard, &cwd).unwrap();
            assert!(!dir.exists());
            inode
        };
        let inode = save();
        let plan = sources(edited, MIN_FILES).unwrap();
        assert!(plan.restore(&guard, &cwd).unwrap());
        assert_eq!(fs::read(dir.join("0.rs")).unwrap(), b"modified");
        assert_eq!(dir.join("1.rs").metadata().unwrap().ino(), inode);
        assert!(!plan.restore(&guard, &peer).unwrap());
        let clean = plan.staged(&cwd).unwrap();
        fs::write(dir.join("scratch"), b"test").unwrap();
        clean.put_back(&guard, &cwd).unwrap();
        assert!(dir.exists());
        fs::remove_dir_all(&dir).unwrap();

        let cached = store.warm_dir(&key()).join("files");
        let plan = sources(original, MIN_FILES).unwrap();
        let rejected = || {
            assert!(!plan.restore(&guard, &cwd).unwrap());
            assert!(!dir.exists());
        };
        save();
        let path = cached.join("1.rs");
        let mtime = path.metadata().unwrap().modified().unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"tampered").unwrap();
        fs::set_permissions(&path, cached.join("0.rs").metadata().unwrap().permissions()).unwrap();
        fs::File::open(&path).unwrap().set_modified(mtime).unwrap();
        rejected();
        save();
        fs::create_dir(cached.join("empty")).unwrap();
        rejected();
        save();
        fs::remove_file(cached.join("1.rs")).unwrap();
        rejected();
        save();
        symlink(&peer, cached.join("escape")).unwrap();
        rejected();
        assert!(peer.is_dir());
        save();
        fs::remove_file(store.warm_manifest_path(&key())).unwrap();
        rejected();
        save();
        // Adding a file reconciles incrementally while keeping unchanged inodes.
        let added_plan = sources(original, MIN_FILES + 1).unwrap();
        assert!(added_plan.restore(&guard, &cwd).unwrap());
        assert_eq!(
            fs::read(dir.join(format!("{MIN_FILES}.rs"))).unwrap(),
            b"original"
        );
        added_plan
            .staged(&cwd)
            .unwrap()
            .put_back(&guard, &cwd)
            .unwrap();

        // Deleting a file unlinks it while preserving the rest of the tree.
        let removed_plan = sources(original, MIN_FILES).unwrap();
        assert!(removed_plan.restore(&guard, &cwd).unwrap());
        assert!(!dir.join(format!("{MIN_FILES}.rs")).exists());
        assert_eq!(fs::read(dir.join("0.rs")).unwrap(), b"original");
        fs::remove_dir_all(&dir).unwrap();

        // A truncated manifest (missing an entry) still fails signature verification.
        save();
        let manifest_path = store.warm_manifest_path(&key());
        let text = fs::read_to_string(&manifest_path).unwrap();
        let truncated: String = text
            .lines()
            .filter(|line| !line.ends_with("\tsrc/1.rs"))
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(&manifest_path, truncated).unwrap();
        rejected();
    }
}
