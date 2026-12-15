//! Avoid copying the same writable compiler hits into every fresh Linux
//! sandbox on a filesystem without reflinks. Only the compile-only session
//! can register candidates. The test has no access to the checkpoint.
//! After it exits we move unchanged private files out of the doomed sandbox.
//! Nothing is restored until a new compiler lookup independently identifies
//! the expected digest. No Cargo fingerprints are carried across edits.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anneal_core::Digest;

#[derive(Clone)]
pub(crate) struct Artifacts(Arc<Mutex<Option<Batch>>>);

// Small files cost more metadata operations than they save in writes.
const MIN_BYTES: u64 = 16 * 1024;

struct Batch {
    previous: Option<PathBuf>,
    deps: PathBuf,
    files: Candidates,
}

impl Batch {
    fn eligible(&self, path: &Path) -> bool {
        path.parent() == Some(self.deps.as_path())
            && matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("rlib" | "rmeta" | "so")
            )
    }
}

#[derive(Default)]
pub(crate) struct Candidates(BTreeMap<PathBuf, (Digest, Identity)>);

#[derive(PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    mode: u32,
    changed: (i64, i64),
    modified: (i64, i64),
}

fn identity(path: &Path) -> Option<Identity> {
    let m = path.symlink_metadata().ok()?;
    if !m.is_file() || m.nlink() != 1 || m.len() < MIN_BYTES {
        return None;
    }
    Some(Identity {
        device: m.dev(),
        inode: m.ino(),
        size: m.len(),
        mode: m.mode() & 0o7777,
        changed: (m.ctime(), m.ctime_nsec()),
        modified: (m.mtime(), m.mtime_nsec()),
    })
}

impl Artifacts {
    pub fn new(cwd: &Path, slot: &Path, consumed: bool) -> Option<Self> {
        let deps = cwd.canonicalize().ok()?.join("target/debug/deps");
        let previous = consumed.then(|| slot.join("artifacts"));
        Some(Self(Arc::new(Mutex::new(Some(Batch {
            previous,
            deps,
            files: Candidates::default(),
        })))))
    }

    /// Close admission before the test starts, including for any late RPCs.
    pub fn finish(self) -> Candidates {
        self.0
            .lock()
            .unwrap()
            .take()
            .map(|b| b.files)
            .unwrap_or_default()
    }

    pub fn remember(&self, path: &Path, digest: Digest) {
        let mut lock = self.0.lock().unwrap();
        let Some(batch) = lock.as_mut() else { return };
        if batch.eligible(path) {
            if let Some(id) = identity(path) {
                batch.files.0.insert(path.to_owned(), (digest, id));
            }
        }
    }

    /// The old checkpoint has already been invalidated. On any mismatch
    /// the caller materializes a fresh private copy from the ordinary CAS.
    pub fn restore(&self, path: &Path, digest: Digest, executable: bool) -> Option<u64> {
        let lock = self.0.lock().unwrap();
        let batch = lock.as_ref()?;
        if !batch.eligible(path) || batch.deps.canonicalize().ok()? != batch.deps {
            return None;
        }
        let previous = batch.previous.as_ref()?;
        if !previous.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let source = previous.join(digest.to_hex());
        let id = identity(&source)?;
        let expected_mode = if executable { 0o755 } else { 0o644 };
        if id.mode != expected_mode || anneal_cas::hash_file_streaming(&source).ok()? != digest {
            return None;
        }
        fs::File::open(&source)
            .ok()?
            .set_modified(SystemTime::now())
            .ok()?;
        fs::rename(source, path).ok()?;
        Some(id.size)
    }
}

impl Candidates {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn retain(self, slot: &Path) -> io::Result<()> {
        let dir = slot.join("artifacts");
        fs::create_dir(&dir)?;
        for (path, (digest, before)) in self.0 {
            // Test code may have removed or replaced any ancestor or
            // modified the file in place. Never follow a substituted path.
            if path
                .parent()
                .is_some_and(|p| p.canonicalize().is_ok_and(|c| c == p))
                && identity(&path).as_ref() == Some(&before)
            {
                let _ = fs::rename(path, dir.join(digest.to_hex()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const DATA: &[u8] = &[42; 32768];

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, Artifacts) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let slot = root.join("slot");
        let dir = root.join("target/debug/deps");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&slot).unwrap();
        let batch = Artifacts::new(&root, &slot, true).unwrap();
        (tmp, slot, dir, batch)
    }

    fn write(path: &Path) {
        fs::write(path, DATA).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn private_file_is_moved_only_for_matching_digest_and_mode() {
        let (tmp, slot, dir, batch) = setup();
        let path = dir.join("libdep.rlib");
        write(&path);
        let original = identity(&path).unwrap();
        let digest = Digest::of(DATA);
        batch.remember(&path, digest);
        let late = batch.clone();
        batch.finish().retain(&slot).unwrap();
        assert!(!path.exists());
        assert_eq!(late.restore(&path, digest, false), None);
        let next = Artifacts::new(tmp.path(), &slot, true).unwrap();
        let cold = Artifacts::new(tmp.path(), &slot, false).unwrap();
        assert_eq!(cold.restore(&path, digest, false), None);
        assert_eq!(next.restore(&path, Digest::of(b"repin"), false), None);
        assert_eq!(next.restore(&path, digest, true), None);
        assert_eq!(next.restore(&path, digest, false), Some(original.size));
        assert_eq!(identity(&path).unwrap().inode, original.inode);
        assert_eq!(fs::read(&path).unwrap(), DATA);
        assert_eq!(next.restore(&path, digest, false), None);
    }

    #[test]
    fn drift_links_and_changed_test_outputs_are_discarded() {
        let (_tmp, slot, dir, batch) = setup();
        let digest = Digest::of(DATA);
        for name in [
            "changed.rlib",
            "replaced.rlib",
            "symlink.rlib",
            "hardlink.rlib",
            "gone.rlib",
        ] {
            let path = dir.join(name);
            write(&path);
            batch.remember(&path, digest);
        }
        let files = batch.finish();
        fs::write(dir.join("changed.rlib"), b"edited").unwrap();
        write(&dir.join("other"));
        fs::rename(dir.join("other"), dir.join("replaced.rlib")).unwrap();
        fs::remove_file(dir.join("symlink.rlib")).unwrap();
        symlink(dir.join("replaced.rlib"), dir.join("symlink.rlib")).unwrap();
        fs::hard_link(dir.join("hardlink.rlib"), dir.join("alias")).unwrap();
        fs::remove_file(dir.join("gone.rlib")).unwrap();
        files.retain(&slot).unwrap();
        assert_eq!(fs::read_dir(slot.join("artifacts")).unwrap().count(), 0);
    }

    #[test]
    fn same_size_corruption_and_parent_redirection_cannot_supply_a_hit() {
        let (_tmp, slot, dir, batch) = setup();
        let digest = Digest::of(DATA);
        let path = dir.join("libdep.rlib");
        let saved = slot.join("artifacts").join(digest.to_hex());
        fs::create_dir(slot.join("artifacts")).unwrap();
        write(&saved);
        fs::write(&saved, vec![7; DATA.len()]).unwrap();
        assert_eq!(batch.restore(&path, digest, false), None);
        write(&saved);
        let other = dir.with_file_name("other");
        fs::rename(&dir, &other).unwrap();
        symlink(&other, &dir).unwrap();
        assert_eq!(batch.restore(&path, digest, false), None);
        assert!(!path.exists());
        write(&path);
        batch.remember(&path, digest);
        fs::remove_dir_all(slot.join("artifacts")).unwrap();
        batch.finish().retain(&slot).unwrap();
        assert!(path.exists());
    }
}
