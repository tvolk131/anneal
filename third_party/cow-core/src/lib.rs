//! Copy-on-Write filesystem primitives (`clonefile(2)` on macOS APFS,
//! `ioctl(FICLONE)` on Linux Btrfs/XFS, copy fallback — never hardlinks)
//! and estimated physical APFS disk-usage measurement.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Whether a file transfer succeeded via O(1) CoW reflink or fell back to a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneKind {
    Cloned,
    Copied,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Allocation {
    pub allocated: u64,
    pub private_single_link: u64,
    pub unknown: bool,
}

impl Allocation {
    fn include(&mut self, other: Self) {
        self.allocated = self.allocated.saturating_add(other.allocated);
        self.private_single_link = self
            .private_single_link
            .saturating_add(other.private_single_link);
        self.unknown |= other.unknown;
    }
}

#[derive(Debug, Default)]
pub struct DiskUsage {
    pub targets: Allocation,
    pub cache: Allocation,
    pub per_target: Vec<Allocation>,
    pub groups: BTreeMap<&'static str, Allocation>,
    pub duplicate_bytes: u64,
    pub cache_overlap: u64,
    pub incomplete: bool,
}

impl DiskUsage {
    /// Allocated file blocks before accounting for clones. Excludes directory metadata.
    pub fn allocated(&self) -> u64 {
        self.targets.allocated.saturating_add(self.cache.allocated)
    }

    /// APFS estimate. Partially diverged clones can escape clone-ID grouping.
    pub fn estimated_physical(&self) -> Option<u64> {
        (cfg!(target_os = "macos")
            && !self.incomplete
            && !self.cache.unknown
            && !self.targets.unknown)
            .then(|| self.allocated().saturating_sub(self.duplicate_bytes))
    }
}

#[derive(Default)]
struct CloneGroup {
    targets: u64,
    cache: u64,
}

impl CloneGroup {
    fn include(&mut self, in_cache: bool, shared: u64) -> u64 {
        let duplicate = shared.min(self.targets.max(self.cache));
        if in_cache {
            self.cache = self.cache.max(shared);
        } else {
            self.targets = self.targets.max(shared);
        }
        duplicate
    }
}

pub fn available_bytes(path: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    let available = u128::from(stats.f_bavail) * u128::from(stats.f_frsize);
    Ok(available.min(u128::from(u64::MAX)) as u64)
}

/// Transfer a regular file into an absent name in a caller-controlled
/// directory. A fallback copy must never follow or truncate an existing name.
pub fn transfer(src: &Path, dest: &Path, allow_copy: bool) -> io::Result<CloneKind> {
    if !fs::symlink_metadata(src)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    match clone_only(src, dest) {
        Ok(()) => Ok(CloneKind::Cloned),
        Err(err) if allow_copy && unsupported(&err) => {
            let mut input = fs::File::open(src)?;
            let mut output = fs::File::create_new(dest)?;
            let result = io::copy(&mut input, &mut output)
                .and_then(|_| output.set_permissions(input.metadata()?.permissions()));
            if let Err(err) = result {
                let _ = fs::remove_file(dest);
                return Err(err);
            }
            Ok(CloneKind::Copied)
        }
        Err(err) => Err(err),
    }
}

fn unsupported(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Unsupported
        || matches!(
            err.raw_os_error(),
            Some(
                libc::ENOTSUP
                    | libc::EXDEV
                    | libc::ENOSYS
                    | libc::ENOTTY
                    | libc::EINVAL
                    | libc::EPERM
            )
        )
}

/// Restore the requested Unix mode and refresh the timestamp for build tools.
pub fn clone_writable(
    src: &Path,
    dest: &Path,
    mode: u32,
    allow_copy: bool,
) -> io::Result<CloneKind> {
    use std::os::unix::fs::PermissionsExt;
    let kind = transfer(src, dest, allow_copy)?;
    let result = fs::File::open(dest).and_then(|file| {
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
        file.set_modified(SystemTime::now())
    });
    if let Err(error) = result {
        let _ = fs::remove_file(dest);
        return Err(error);
    }
    Ok(kind)
}

#[cfg(target_os = "macos")]
fn clone_only(src: &Path, dest: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let to_cstring = |p: &Path| {
        CString::new(p.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
    };
    let src_c = to_cstring(src)?;
    let dst_c = to_cstring(dest)?;

    // SAFETY: both arguments are valid NUL-terminated paths; flags 0 is default.
    let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn clone_only(src: &Path, dest: &Path) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;

    let src_file = fs::File::open(src)?;
    let dst_file = fs::File::create_new(dest)?;
    // SAFETY: both fds are open valid descriptors for the duration of the ioctl.
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), libc::FICLONE, src_file.as_raw_fd()) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    drop(dst_file);
    let _ = fs::remove_file(dest);
    Err(err)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_only(_src: &Path, _dest: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn probe_cow_support(dir_a: &Path, dir_b: &Path) -> io::Result<CloneKind> {
    fs::create_dir_all(dir_a)?;
    let src = tempfile::NamedTempFile::new_in(dir_a)?;
    fs::write(src.path(), b"cow-core probe")?;
    let dst = tempfile::tempdir_in(dir_b)?;
    transfer(src.path(), &dst.path().join("probe"), true)
}

mod share;
pub use share::share_identical;

/// Application-defined labels for (relative path, in store, hard linked).
pub type Classifier = fn(&Path, bool, bool) -> &'static str;

/// Walk the union once, ignoring symlinks and counting hard links once.
/// Only report clone savings when `DiskUsage::estimated_physical` is known.
pub fn measure_disk_usage(
    targets: &[PathBuf],
    cache: Option<&Path>,
    classify: Option<Classifier>,
) -> DiskUsage {
    const MAX_ENTRIES: usize = 1_000_000;
    const MAX_DEPTH: usize = 64;

    let mut usage = DiskUsage {
        per_target: vec![Allocation::default(); targets.len()],
        ..DiskUsage::default()
    };
    let roots = targets
        .iter()
        .enumerate()
        .map(|(index, path)| (path.as_path(), Some(index)))
        .chain(cache.map(|path| (path, None)));
    let root_paths: HashSet<_> = roots.clone().map(|(path, _)| path).collect();
    let mut seen = HashSet::new();
    let mut clones = HashMap::<(u64, u64), CloneGroup>::new();
    let mut remaining = MAX_ENTRIES;
    'roots: for (root, target) in roots {
        let Some(metadata) = root.symlink_metadata().ok().filter(fs::Metadata::is_dir) else {
            usage.incomplete = true;
            continue;
        };
        if !seen.insert((metadata.dev(), metadata.ino())) {
            continue;
        }
        let Ok(entries) = fs::read_dir(root) else {
            usage.incomplete = true;
            continue;
        };
        let mut stack = vec![entries];
        while let Some(entries) = stack.last_mut() {
            let Some(entry) = entries.next() else {
                stack.pop();
                continue;
            };
            if remaining == 0 {
                usage.incomplete = true;
                break 'roots;
            }
            remaining -= 1;
            let Ok(entry) = entry else {
                usage.incomplete = true;
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                usage.incomplete = true;
                continue;
            };
            let path = entry.path();
            if meta.is_dir() {
                if root_paths.contains(path.as_path()) || !seen.insert((meta.dev(), meta.ino())) {
                    continue;
                }
                if stack.len() < MAX_DEPTH {
                    if let Ok(children) = fs::read_dir(path) {
                        stack.push(children);
                        continue;
                    }
                }
                usage.incomplete = true;
                continue;
            }
            if !meta.is_file() || (meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino()))) {
                continue;
            }
            let mut file = Allocation::default();
            if let Some((allocated, private, clone_id)) = apfs_allocation(&path) {
                file.allocated = allocated;
                if meta.nlink() == 1 {
                    file.private_single_link = private;
                }
                if allocated > private {
                    let group = clones.entry((meta.dev(), clone_id)).or_default();
                    usage.duplicate_bytes = usage
                        .duplicate_bytes
                        .saturating_add(group.include(target.is_none(), allocated - private));
                }
            } else {
                file.allocated = meta.blocks().saturating_mul(512);
                file.unknown = file.allocated > 0;
            }
            if let Some(index) = target {
                usage.per_target[index].include(file);
                usage.targets.include(file);
            } else {
                usage.cache.include(file);
            }
            if let Some(classify) = classify.filter(|_| file.allocated > 0) {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                let group = classify(relative, target.is_none(), meta.nlink() > 1);
                usage.groups.entry(group).or_default().include(file);
            }
        }
    }
    usage.cache_overlap = clones.values().fold(0u64, |total, group| {
        total.saturating_add(group.targets.min(group.cache))
    });
    usage
}

#[cfg(target_os = "macos")]
pub fn apfs_allocation(path: &Path) -> Option<(u64, u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    struct AttrBuf {
        length: u32,
        returned: [u32; 5],
        alloc_size: u64,
        private_size: u64,
        clone_id: u64,
    }

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
    const ATTR_CMNEXT_CLONEID: u32 = 0x0000_0100;
    const FSOPT_NOFOLLOW: u32 = 0x01;
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x20;

    if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
        let mut al = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: ATTR_CMN_RETURNED_ATTRS,
            volattr: 0,
            dirattr: 0,
            fileattr: ATTR_FILE_ALLOCSIZE,
            forkattr: ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_CLONEID,
        };
        let mut buf = std::mem::MaybeUninit::<AttrBuf>::zeroed();
        // SAFETY: `cpath` is NUL-terminated, `al` and `buf` are properly aligned and sized.
        let rc = unsafe {
            libc::getattrlist(
                cpath.as_ptr(),
                (&mut al as *mut AttrList).cast::<libc::c_void>(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                std::mem::size_of::<AttrBuf>(),
                FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        if rc == 0 {
            let out = unsafe { buf.assume_init() };
            if out.length as usize != std::mem::size_of::<AttrBuf>()
                || out.returned[3] & ATTR_FILE_ALLOCSIZE == 0
                || out.returned[4] & al.forkattr != al.forkattr
                || (out.clone_id == 0 && out.private_size != out.alloc_size)
                || out.private_size > out.alloc_size
            {
                return None;
            }
            return Some((out.alloc_size, out.private_size, out.clone_id));
        }
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn apfs_allocation(_path: &Path) -> Option<(u64, u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_writable_refreshes_mtime_and_preserves_source() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.rlib");
        let dst = tmp.path().join("dst.rlib");
        let payload = vec![0xABu8; 256 * 1024];
        fs::write(&src, &payload).unwrap();

        let old = SystemTime::now() - std::time::Duration::from_secs(10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let kind = clone_writable(&src, &dst, 0o644, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), payload);
        let dst_mtime = fs::metadata(&dst).unwrap().modified().unwrap();
        assert!(dst_mtime > old + std::time::Duration::from_secs(3600));

        if cfg!(target_os = "macos") {
            assert_eq!(kind, CloneKind::Cloned);
            let usage = measure_disk_usage(&[tmp.path().to_path_buf()], None, None);
            assert!(
                usage.duplicate_bytes > 0,
                "APFS clones must deduplicate physical bytes: {usage:?}"
            );
            assert!(!usage.targets.unknown);
        }

        // Mutating `dst` must not corrupt `src`.
        fs::write(&dst, b"mutated").unwrap();
        assert_eq!(fs::read(&src).unwrap(), payload);
    }
}

#[cfg(test)]
mod safety {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn transfer_never_overwrites_or_follows_a_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let dst = tmp.path().join("destination");
        let alias = tmp.path().join("alias");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        symlink(&dst, &alias).unwrap();
        for copy in [false, true] {
            assert!(transfer(&src, &dst, copy).is_err());
            assert!(transfer(&src, &alias, copy).is_err());
            assert!(transfer(&alias, &src, copy).is_err());
        }
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        assert_eq!(fs::read(&src).unwrap(), b"new");
    }

    #[test]
    fn sharing_checks_bytes_and_identity_and_preserves_mode_and_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("donor");
        let dst = tmp.path().join("artifact");
        let link = tmp.path().join("link");
        let data = vec![7; 131072];
        fs::write(&src, &data).unwrap();
        fs::write(&dst, vec![8; data.len()]).unwrap();
        let old = fs::metadata(&dst).unwrap();
        assert!(!share_identical(&src, &dst, &old).unwrap());
        assert_eq!(fs::read(&dst).unwrap()[0], 8);
        fs::rename(&dst, &link).unwrap();
        fs::write(&dst, &data).unwrap();
        assert!(!share_identical(&src, &dst, &old).unwrap());
        fs::remove_file(&link).unwrap();
        fs::hard_link(&dst, &link).unwrap();
        assert!(!share_identical(&src, &dst, &fs::metadata(&dst).unwrap()).unwrap());
        fs::remove_file(&link).unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o640)).unwrap();
        let before = fs::metadata(&dst).unwrap();
        let supported = probe_cow_support(tmp.path(), tmp.path()).unwrap() == CloneKind::Cloned;
        assert_eq!(share_identical(&src, &dst, &before).unwrap(), supported);
        let after = fs::metadata(&dst).unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(after.mode(), before.mode());
        assert_ne!(after.ino(), fs::metadata(&src).unwrap().ino());
        assert_eq!(fs::read(&dst).unwrap(), data);
        fs::write(&dst, b"changed").unwrap();
        assert_eq!(fs::read(&src).unwrap(), data);
    }

    #[test]
    fn scan_counts_hard_links_once_and_flags_missing_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        fs::create_dir(&cache).unwrap();
        let file = tmp.path().join("file");
        fs::write(&file, vec![1; 32768]).unwrap();
        fs::hard_link(&file, cache.join("file")).unwrap();
        symlink(tmp.path(), cache.join("cycle")).unwrap();
        let usage = measure_disk_usage(&[tmp.path().to_owned()], Some(&cache), None);
        assert!(!usage.incomplete);
        assert_eq!(
            usage.allocated(),
            fs::metadata(&file).unwrap().blocks() * 512
        );
        let partial = measure_disk_usage(&[tmp.path().join("missing")], None, None);
        assert!(partial.incomplete && partial.estimated_physical().is_none());
    }
}
