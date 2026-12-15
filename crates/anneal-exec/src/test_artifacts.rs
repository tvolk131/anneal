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
pub(crate) struct Artifacts {
    batch: Arc<Mutex<Option<Batch>>>,
    // Outside the sandbox. Only the compiler cache can add names to this
    // directory, and the guest never gets a writable mount of the source.
    view: Option<Arc<tempfile::TempDir>>,
    published: Option<Arc<BTreeMap<PathBuf, Digest>>>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum Mount<'a> {
    Compile(&'a Path),
    Test(&'a Path),
}

pub(crate) const GUEST_VIEW: &str = "/.anneal-test-deps";

// Small files cost more metadata operations than they save in writes.
const MIN_BYTES: u64 = 16 * 1024;

struct Batch {
    previous: Option<PathBuf>,
    deps: PathBuf,
    files: Candidates,
    published: BTreeMap<PathBuf, Digest>,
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
        Some(Self {
            batch: Arc::new(Mutex::new(Some(Batch {
                previous,
                deps,
                files: Candidates::default(),
                published: BTreeMap::new(),
            }))),
            view: None,
            published: None,
        })
    }

    pub fn with_view(mut self, view: Option<tempfile::TempDir>) -> Self {
        self.view = view.map(Arc::new);
        self
    }

    pub fn mount(&self) -> Option<Mount<'_>> {
        let path = self.view.as_ref()?.path();
        Some(if self.published.is_none() {
            Mount::Compile(path)
        } else {
            Mount::Test(path)
        })
    }

    // No changes to the mounted lower layer after compilation. The guest
    // must independently confirm the overlay contents on any repeat hit.
    pub fn repeat(&self, path: &Path, digest: Digest, executable: bool, guest: &str) -> bool {
        let (Some(hits), Some(view), Some(name), Some(parent)) =
            (&self.published, &self.view, path.file_name(), path.parent())
        else {
            return false;
        };
        if hits.get(path) != Some(&digest)
            || !parent.canonicalize().is_ok_and(|p| p == parent)
            || guest != digest.to_hex()
            || !view.path().join(name).symlink_metadata().is_ok_and(|m| {
                m.is_file() && (m.mode() & 0o7777 == if executable { 0o755 } else { 0o644 })
            })
        {
            return false;
        }
        let expected = Path::new(GUEST_VIEW).join(name);
        path.read_link().is_ok_and(|p| p == expected)
            || std::os::unix::fs::symlink(expected, path).is_ok()
    }

    // Publish only a hit for this invocation. A fresh view starts empty,
    // including after checkout, dependency or compiler changes. Never point
    // a symlink at the host store or expose a whole object shard.
    pub fn share(
        &self,
        cas: &anneal_cas::Cas,
        path: &Path,
        digest: Digest,
        executable: bool,
    ) -> Option<u64> {
        let view = self.view.as_ref()?;
        let mut lock = self.batch.lock().unwrap();
        let batch = lock.as_mut()?;
        if !batch.eligible(path) || batch.deps.canonicalize().ok()? != batch.deps {
            return None;
        }
        let name = path.file_name()?;
        let source = view.path().join(name);
        let meta = cas.open_blob(&digest).ok()??.metadata().ok()?;
        let mode = if executable { 0o755 } else { 0o644 };
        if !meta.is_file()
            || meta.mode() & 0o7777 != mode
            || meta.dev() != view.path().metadata().ok()?.dev()
        {
            return None;
        }
        let kind = cas.link_into(&digest, &source).ok()?;
        if kind != anneal_cas::LinkKind::Hardlinked
            || !source
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.ino() == meta.ino() && m.dev() == meta.dev())
            || std::os::unix::fs::symlink(Path::new(GUEST_VIEW).join(name), path).is_err()
        {
            let _ = fs::remove_file(source);
            return None;
        }
        batch.published.insert(path.to_owned(), digest);
        Some(meta.len())
    }

    /// Close admission before the test starts, including for any late RPCs.
    pub fn finish(mut self) -> (Candidates, Option<Self>) {
        let Some(batch) = self.batch.lock().unwrap().take() else {
            return Default::default();
        };
        if batch.published.is_empty() {
            return (batch.files, None);
        }
        self.published = Some(Arc::new(batch.published));
        (batch.files, Some(self))
    }

    pub fn remember(&self, path: &Path, digest: Digest) {
        let mut lock = self.batch.lock().unwrap();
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
        let lock = self.batch.lock().unwrap();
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

    #[cfg(target_os = "linux")]
    #[test]
    fn views_share_one_blob_and_only_publish_requested_hits() {
        let root = tempfile::tempdir().unwrap();
        let cas = anneal_cas::Cas::open(root.path()).unwrap();
        let blob = root.path().join("lib.rlib");
        write(&blob);
        let (digest, _) = cas.put_file_cow(&blob).unwrap();
        let other = cas.put(b"unrelated").unwrap();
        let meta = cas.open_blob(&digest).unwrap().unwrap().metadata().unwrap();
        let mut views = Vec::new();
        for _ in 0..2 {
            let (tmp, _, dir, batch) = setup();
            let view = tempfile::tempdir_in(root.path()).unwrap();
            let path = dir.join("libfoo.rlib");
            let published = view.path().join("libfoo.rlib");
            let batch = batch.with_view(Some(view));
            assert!(matches!(batch.mount(), Some(Mount::Compile(_))));
            assert_eq!(batch.share(&cas, &path, digest, true), None);
            assert_eq!(batch.share(&cas, &dir.join("file.d"), other, false), None);
            assert_eq!(batch.share(&cas, &path, digest, false), Some(meta.len()));
            assert_eq!(published.metadata().unwrap().ino(), meta.ino());
            assert_eq!(published.parent().unwrap().read_dir().unwrap().count(), 1);
            assert_eq!(
                path.read_link().unwrap(),
                Path::new(GUEST_VIEW).join("libfoo.rlib")
            );
            let late = batch.clone();
            let (files, test) = batch.finish();
            assert!(files.is_empty());
            let test = test.unwrap();
            assert!(matches!(test.mount(), Some(Mount::Test(_))));
            assert_eq!(
                late.share(&cas, &dir.join("late.rlib"), digest, false),
                None
            );
            assert!(!test.repeat(&path, digest, false, &other.to_hex()));
            assert!(!test.repeat(&path, other, false, &other.to_hex()));
            fs::remove_file(&path).unwrap();
            assert!(test.repeat(&path, digest, false, &digest.to_hex()));
            views.push((tmp, test));
        }
        let links = || {
            cas.open_blob(&digest)
                .unwrap()
                .unwrap()
                .metadata()
                .unwrap()
                .nlink()
        };
        assert_eq!(links(), meta.nlink() + 2);
        drop(views);
        assert_eq!(links(), meta.nlink());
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
        batch.finish().0.retain(&slot).unwrap();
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
        let (files, _) = batch.finish();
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
        batch.finish().0.retain(&slot).unwrap();
        assert!(path.exists());
    }
}
