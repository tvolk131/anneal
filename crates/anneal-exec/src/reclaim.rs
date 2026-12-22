//! Retire transient roots while other actions run. Keep all work under the
//! workspace lock and existing crash sweep, including interrupted renames.
use std::ffi::{CStr, CString};
use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, OnceLock};
use std::thread;

use anneal_store::{remove_dir_all_resilient, statvfs, ADVISORY_FREE_BYTES};
use rustix::fs::{openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, CWD};

/// APFS deletion is bound by per-inode metadata work. Two threads on
/// disjoint subtrees removed clone trees about 1.7x sooner for the same CPU
/// (docs/benchmarks/confidence-macos.md). More threads added little.
const REMOVERS: usize = 2;
/// Expand at most this many levels looking for this many subtrees. With
/// [`MAX_DEPTH`] this holds at most about 60 descriptors at once, well below
/// macOS's default limit of 256 that concurrent actions share.
const SPLIT_LEVELS: usize = 4;
const SPLIT_SUBTREES: usize = 8;
/// Deeper subtrees are left whole for the resilient remover.
const MAX_DEPTH: usize = 16;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Default)]
pub(crate) struct Reclaimer(OnceLock<Option<Worker>>);

struct Worker {
    sender: mpsc::SyncSender<PathBuf>,
    thread: thread::JoinHandle<()>,
}

fn remove(root: &Path) {
    remove_split(root);
    if let Err(err) = remove_dir_all_resilient(root) {
        if err.kind() != std::io::ErrorKind::NotFound {
            eprintln!("warning: cannot reclaim sandbox {}: {err}", root.display());
        }
    }
}

/// Best effort: spread one tree over [`REMOVERS`] threads. Directories are
/// expanded breadth-first until there are enough independent subtrees, so a
/// single `node_modules` or `target/debug` is still split. Every step opens
/// or unlinks one name relative to a descriptor opened without following
/// links, so a directory swapped for a link is never traversed. Anything
/// left, including entries a restrictive mode or flag protects, goes to the
/// resilient remover afterwards.
fn remove_split(root: &Path) {
    let Ok(top) = openat(CWD, root, DIRECTORY, Mode::empty()) else {
        return;
    };
    let mut items: Vec<_> = entries(&top).into_iter().map(|(n, k)| (0, n, k)).collect();
    let mut parents = vec![top];
    for _ in 0..SPLIT_LEVELS {
        if items.iter().filter(|i| i.2 == FileType::Directory).count() >= SPLIT_SUBTREES {
            break;
        }
        let mut deeper = Vec::with_capacity(items.len());
        for (parent, name, kind) in items {
            if kind == FileType::Directory {
                if let Ok(dir) = openat(&parents[parent], name.as_c_str(), DIRECTORY, Mode::empty())
                {
                    let index = parents.len();
                    deeper.extend(entries(&dir).into_iter().map(|(n, k)| (index, n, k)));
                    parents.push(dir);
                    continue;
                }
            }
            deeper.push((parent, name, kind));
        }
        items = deeper;
    }
    if items.len() < 2 {
        return;
    }
    let next = AtomicUsize::new(0);
    let drain = || {
        while let Some((parent, name, kind)) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
            remove_at(&parents[*parent], name, *kind, 0);
        }
    };
    thread::scope(|scope| {
        for _ in 1..REMOVERS {
            scope.spawn(drain);
        }
        drain();
    });
}

fn remove_at(parent: &OwnedFd, name: &CStr, kind: FileType, depth: usize) {
    if kind != FileType::Directory {
        let _ = unlinkat(parent, name, AtFlags::empty());
        return;
    }
    if depth < MAX_DEPTH {
        if let Ok(dir) = openat(parent, name, DIRECTORY, Mode::empty()) {
            for (child, kind) in entries(&dir) {
                remove_at(&dir, &child, kind, depth + 1);
            }
        }
    }
    let _ = unlinkat(parent, name, AtFlags::REMOVEDIR);
}

fn entries(dir: &OwnedFd) -> Vec<(CString, FileType)> {
    let Ok(listing) = Dir::read_from(dir) else {
        return Vec::new();
    };
    listing
        .flatten()
        .filter(|e| !matches!(e.file_name().to_bytes(), b"." | b".."))
        .map(|e| {
            let kind = match e.file_type() {
                FileType::Unknown => statat(dir, e.file_name(), AtFlags::SYMLINK_NOFOLLOW)
                    .map_or(FileType::Unknown, |st| FileType::from_raw_mode(st.st_mode)),
                kind => kind,
            };
            (e.file_name().to_owned(), kind)
        })
        .collect()
}

impl Worker {
    fn start() -> Option<Self> {
        // One deletion in progress and at most one waiting. On saturation
        // producers do their own deletion before admitting further work.
        let (sender, receiver) = mpsc::sync_channel::<PathBuf>(1);
        let thread = thread::Builder::new()
            .name("anneal-reclaim".into())
            .spawn(move || {
                for root in receiver {
                    remove(&root);
                }
            })
            .ok()?;
        Some(Self { sender, thread })
    }
}

impl Reclaimer {
    pub(crate) fn retire(&self, root: &Path) {
        let Some(parent) = root.parent() else { return };
        let space = statvfs(parent).is_ok_and(|s| s.available >= ADVISORY_FREE_BYTES);
        self.retire_with_space(root, parent, space);
    }

    fn retire_with_space(&self, root: &Path, parent: &Path, space: bool) {
        let Some(worker) = space
            .then(|| self.0.get_or_init(Worker::start).as_ref())
            .flatten()
        else {
            return remove(root);
        };
        // Reserve an empty sibling. Reused query and test paths can be
        // staged again as soon as rename succeeds. The worker never
        // opens the original path, even if delivery fails.
        let Ok(slot) = tempfile::Builder::new()
            .prefix(".retired-")
            .tempdir_in(parent)
        else {
            return remove(root);
        };
        if fs::rename(root, slot.path()).is_err() {
            return remove(root);
        }
        use mpsc::TrySendError::{Disconnected, Full};
        if let Err(Full(path) | Disconnected(path)) = worker.sender.try_send(slot.keep()) {
            remove(&path);
        }
    }
}

impl Drop for Reclaimer {
    fn drop(&mut self) {
        if let Some(Some(worker)) = self.0.take() {
            drop(worker.sender);
            let _ = worker.thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_reuse_and_shutdown_leave_only_current_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let reaper = Reclaimer::default();
        let parent = dir.path();
        let sentinel = parent.join("keep");
        fs::write(&sentinel, "outside").unwrap();
        thread::scope(|scope| {
            for i in 0..8 {
                let root = parent.join(i.to_string());
                let reaper = &reaper;
                let sentinel = &sentinel;
                scope.spawn(move || {
                    for _ in 0..12 {
                        fs::create_dir(&root).unwrap();
                        std::os::unix::fs::symlink(sentinel, root.join("link")).unwrap();
                        reaper.retire_with_space(&root, parent, true);
                        assert!(!root.exists());
                    }
                    fs::create_dir(&root).unwrap();
                    fs::write(root.join("active"), "new").unwrap();
                });
            }
        });
        drop(reaper);
        assert_eq!(fs::read_dir(parent).unwrap().count(), 9);
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "outside");
        for i in 0..8 {
            assert_eq!(
                fs::read_to_string(parent.join(format!("{i}/active"))).unwrap(),
                "new"
            );
        }
    }

    #[test]
    fn split_removal_never_follows_links_and_clears_protected_entries() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("pkg/lib")).unwrap();
        fs::write(outside.join("pkg/lib/keep"), "host").unwrap();
        let root = dir.path().join(".retired-test");
        for p in 0..24 {
            let lib = root.join(format!("node_modules/pkg{p}/lib"));
            fs::create_dir_all(&lib).unwrap();
            fs::write(lib.join("f.js"), "x").unwrap();
        }
        // Links to the outside at every split level, in place of directories.
        symlink(&outside, root.join("escape")).unwrap();
        symlink(&outside, root.join("node_modules/escape")).unwrap();
        symlink(
            outside.join("pkg"),
            root.join("node_modules/pkg0/lib/escape"),
        )
        .unwrap();
        fs::remove_dir_all(root.join("node_modules/pkg1")).unwrap();
        symlink(&outside, root.join("node_modules/pkg1")).unwrap();
        // Entries the split pass cannot unlink are left for the resilient pass.
        let locked = root.join("node_modules/pkg2/lib");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(
            root.join("node_modules/pkg3"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            let file = fs::File::open(root.join("node_modules/pkg4/lib/f.js")).unwrap();
            // SAFETY: file owns the open descriptor.
            assert_eq!(
                unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) },
                0
            );
        }
        remove(&root);
        assert!(!root.exists());
        assert_eq!(
            fs::read_to_string(outside.join("pkg/lib/keep")).unwrap(),
            "host"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn low_space_skips_worker_and_recovers_restrictive_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sandbox");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("closed"), "unused").unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
        let reaper = Reclaimer::default();
        reaper.retire_with_space(&root, dir.path(), false);
        assert!(reaper.0.get().is_none());
        assert!(!root.exists());
    }
}
