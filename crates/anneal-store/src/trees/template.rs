//! Sealed private tree templates for whole-directory APFS clone staging.
//!
//! A template is one store-owned materialization of an immutable tree
//! artifact, published at `store/templates/<digest>/root` beside a `seal`
//! that hashes each name, type, inode, mode, size, mtime, ctime, flags
//! and link count of every entry. The template is never trusted by itself.
//! Each use pins the root with a descriptor, clones it with one
//! `fclonefileat(2)` into the caller's private sandbox path, and then walks
//! the pinned template once against its seal. Any write, chmod, chflags,
//! link, rename, add or delete on the template changes an inode's ctime
//! (which an unprivileged process cannot set back) or replaces the inode.
//! A clone taken while the template still matches its seal afterwards is
//! therefore a faithful copy of the verified materialization. Otherwise the
//! clone is discarded, the template is moved aside for garbage collection,
//! and the caller is told to fall back (after one rebuild attempt).
//!
//! The CAS and the action cache stay authoritative: a template is built only
//! from verified blobs through [`anneal_snapshot::tree::materialize`], is
//! never captured from, and may be deleted at any time under exclusive GC.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anneal_core::{Digest, DigestHasher};
use anneal_snapshot::tree::{decode_manifest, link_nodes, link_risk, TreeEntryKind};
use rustix::fs::{openat, statat, AtFlags, Dir, Mode, OFlags, Stat, CWD};
use rustix::io::Errno;

use crate::gc::{store_digest, sweep_entries};
use crate::WorkspaceGuard;

const TEMPLATES: &str = "templates";
const STAGE_PREFIX: &str = ".tmp-";
const STALE_PREFIX: &str = ".stale-";
const SUFFIX_LEN: usize = 6;
const SEAL_MAGIC: &[u8] = b"anneal-tree-template-v2\n";
/// Deeper trees keep the per-file path. This bounds open descriptors
/// (one per level) well below macOS's default 256-descriptor limit.
const MAX_DEPTH: usize = 128;
/// Template directories deny accidental adds and deletes by tools that run
/// outside a sandbox. Clones get ordinary per-file staging modes back.
const TEMPLATE_DIR_MODE: u32 = 0o555;
/// Fallback only; staged directories normally follow the process umask.
const STAGED_DIR_MODE: u32 = 0o755;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// How a tree clone should look to the action. Mirrors the per-file staging
/// rules in `anneal_snapshot::tree::materialize_with_freshness`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CloneMode {
    /// Files become `0644`/`0755` with fresh mtimes, like a writable input.
    writable: bool,
    /// Every file (and symlink) gets a fresh mtime, like `fresh_inputs`.
    fresh: bool,
}

/// A completed template clone. Returned only after the clone was fixed up
/// and the pinned template was proven unchanged since it was sealed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeClone {
    /// Entries in the clone, including directories but not the root.
    pub entries: usize,
    /// This call built and published the template (first use).
    pub built: bool,
    /// A stale or tampered template was moved aside and rebuilt.
    pub rebuilt: bool,
}

/// Why no clone was produced. The caller stages the tree file by file.
pub(crate) mod skip {
    pub const UNSUPPORTED: &str = "unsupported platform";
    pub const TOO_SMALL: &str = "below the entry threshold";
    pub const UNSAFE_LINKS: &str = "absolute, escaping or looping symlink";
    pub const TOO_DEEP: &str = "deeper than the descriptor bound";
    /// The destination volume cannot clone from the store.
    pub const CROSS_VOLUME: &str = "destination cannot clone from the store";
    /// The template changed under us twice, or could not be published.
    pub const UNTRUSTED: &str = "template failed validation";
}

impl WorkspaceGuard {
    /// Stage the immutable tree `digest` at `dest` (which must not exist)
    /// with one whole-directory clone of a sealed private template.
    ///
    /// Cleanup of an unsuccessful clone is best effort. Check that `dest`
    /// is absent before falling back to per-file staging. Templates are built
    /// on first use from verified CAS blobs and shared by digest.
    ///
    /// `writable` and `fresh` reproduce per-file staging modes and mtimes.
    /// Trees with fewer than `min_entries` manifest entries are skipped.
    pub fn clone_tree_template(
        &self,
        digest: &Digest,
        dest: &Path,
        writable: bool,
        fresh: bool,
        min_entries: usize,
    ) -> io::Result<Result<TreeClone, &'static str>> {
        let mode = CloneMode { writable, fresh };
        if !cfg!(target_os = "macos") {
            return Ok(Err(skip::UNSUPPORTED));
        }
        let mut built = false;
        let mut rebuilt = false;
        for attempt in 0..2 {
            let template = match self.open_template(digest, min_entries)? {
                Ok(t) => t,
                Err(skip) => return Ok(Err(skip)),
            };
            built |= template.built;
            match clone_dir(&template.root, dest) {
                Ok(()) => {}
                Err(e) if is_cross_volume(&e) => return Ok(Err(skip::CROSS_VOLUME)),
                Err(e) => return Err(e),
            }
            // Validate the pinned template only after the clone exists. Any
            // change before or during the clone is still visible here.
            let current =
                Seal::record(*digest, &template.root).inspect_err(|_| remove_private_tree(dest))?;
            if current.digest != template.seal {
                remove_private_tree(dest);
                self.quarantine(digest, &template.root);
                if attempt == 0 {
                    rebuilt = true;
                    continue;
                }
                return Ok(Err(skip::UNTRUSTED));
            }
            if let Err(e) = fix_up(dest, &current, mode) {
                remove_private_tree(dest);
                return Err(e);
            }
            return Ok(Ok(TreeClone {
                entries: current.entries.len(),
                built,
                rebuilt,
            }));
        }
        unreachable!("the loop returns on its second attempt")
    }

    /// The published template directory for `digest`, if any. Tests and
    /// diagnostics only: never read or clone through this path.
    pub fn tree_template_path(&self, digest: &Digest) -> PathBuf {
        self.templates_root().join(digest.to_hex()).join("root")
    }

    fn templates_root(&self) -> PathBuf {
        self.store().store_root().join(TEMPLATES)
    }

    fn open_template(
        &self,
        digest: &Digest,
        min_entries: usize,
    ) -> io::Result<Result<Template, &'static str>> {
        let dest = self.templates_root().join(digest.to_hex());
        match probe(&dest)? {
            Probe::Found(found) => return Ok(Ok(found)),
            // A damaged envelope (bad seal, link, stray file) is never
            // repaired in place. Move it aside and publish a fresh one.
            Probe::Invalid => self.set_aside(&dest),
            Probe::Missing => {}
        }
        // A cheap eligibility pass over the manifest before any build.
        let entries = decode_manifest(self.store().cas(), digest)?;
        if entries.len() < min_entries.max(1) {
            return Ok(Err(skip::TOO_SMALL));
        }
        if entries
            .iter()
            .any(|e| e.path.components().count() >= MAX_DEPTH)
        {
            return Ok(Err(skip::TOO_DEEP));
        }
        let nodes = link_nodes(&entries);
        if entries.iter().any(|e| match &e.kind {
            TreeEntryKind::Symlink(target) => link_risk(&nodes, &e.path, target).is_some(),
            _ => false,
        }) {
            return Ok(Err(skip::UNSAFE_LINKS));
        }
        drop(nodes);

        // Concurrent first uses build once. Publication stays atomic if
        // the claim is unavailable or times out.
        let mut key = DigestHasher::new();
        key.update(b"anneal-tree-template-v2\0");
        key.update(digest.as_bytes());
        let _claim = self
            .claim_producer(&key.finalize(), Duration::from_secs(30))
            .ok();
        match probe(&dest)? {
            Probe::Found(found) => return Ok(Ok(found)),
            Probe::Invalid => self.set_aside(&dest),
            Probe::Missing => {}
        }

        let templates = self.templates_root();
        fs::create_dir_all(&templates)?;
        let tmp = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .rand_bytes(SUFFIX_LEN)
            .tempdir_in(&templates)?;
        let stage = tmp.path().join("view");
        let built = build(self.store().cas(), digest, &entries, &stage);
        let built = match built {
            Ok(seal) => seal,
            Err(e) => {
                remove_private_tree(tmp.path());
                return Err(e);
            }
        };
        match fs::rename(&stage, &dest) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                ) =>
            {
                remove_private_tree(tmp.path());
                return Ok(match probe(&dest)? {
                    Probe::Found(found) => Ok(found),
                    _ => Err(skip::UNTRUSTED),
                });
            }
            Err(e) => {
                remove_private_tree(tmp.path());
                return Err(e);
            }
        }
        drop(tmp);
        // Re-pin the published envelope rather than trusting the stage fd.
        match probe(&dest)? {
            Probe::Found(mut template) if template.seal == built => {
                template.built = true;
                Ok(Ok(template))
            }
            _ => Ok(Err(skip::UNTRUSTED)),
        }
    }

    /// Move a template that failed validation out of the way, but only if
    /// the published name still refers to the inode we validated. Another
    /// process may be cloning it through its own descriptor; renaming does
    /// not disturb that, and exclusive GC reclaims it later.
    fn quarantine(&self, digest: &Digest, root: &OwnedFd) {
        let templates = self.templates_root();
        let dest = templates.join(digest.to_hex());
        let (Ok(pinned), Ok(current)) = (
            rustix::fs::fstat(root),
            statat(CWD, dest.join("root"), AtFlags::SYMLINK_NOFOLLOW),
        ) else {
            return;
        };
        if pinned.st_ino != current.st_ino || pinned.st_dev != current.st_dev {
            return;
        }
        self.set_aside(&dest);
    }

    /// Rename a published envelope to a unique disposable name. Never
    /// replaces anything, and never edits or deletes the envelope in place.
    fn set_aside(&self, dest: &Path) {
        let templates = self.templates_root();
        for _ in 0..16 {
            let aside = templates.join(format!("{STALE_PREFIX}{}", random_suffix()));
            match rustix::fs::renameat_with(
                CWD,
                dest,
                CWD,
                &aside,
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) | Err(Errno::NOENT) => return,
                Err(Errno::EXIST) => continue,
                Err(_) => return,
            }
        }
    }

    /// Called only by exclusive GC: remove abandoned stages, quarantined
    /// templates and templates of trees that are no longer live. Clears user
    /// flags and relaxes modes first, without following links.
    pub(crate) fn sweep_tree_templates(&self, live: impl Fn(&Digest) -> bool) -> io::Result<()> {
        let templates = self.templates_root();
        let Some(entries) = sweep_entries(&templates)? else {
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
            let disposable = [STAGE_PREFIX, STALE_PREFIX].iter().any(|prefix| {
                name.strip_prefix(prefix).is_some_and(|s| {
                    s.len() == SUFFIX_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            });
            if disposable {
                remove_private_tree(&path);
            } else if let Some(digest) = store_digest(name) {
                let damaged = !matches!(probe(&path)?, Probe::Found(_));
                if (!live(&digest) || damaged) && is_envelope(&path)? {
                    remove_private_tree(&path);
                }
            }
        }
        Ok(())
    }
}

struct Template {
    root: OwnedFd,
    seal: Digest,
    built: bool,
}

enum Probe {
    Missing,
    Invalid,
    Found(Template),
}

/// Open a published envelope and its seal. A symlink in place of any
/// envelope part or a malformed digest invalidates the envelope. The
/// digest binds the tree identity and is checked after cloning.
fn probe(dest: &Path) -> io::Result<Probe> {
    let envelope = match openat(CWD, dest, DIRECTORY, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Probe::Missing),
        Err(Errno::LOOP | Errno::NOTDIR | Errno::ACCESS) => return Ok(Probe::Invalid),
        Err(e) => return Err(e.into()),
    };
    let root = match openat(&envelope, "root", DIRECTORY, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR | Errno::ACCESS) => {
            return Ok(Probe::Invalid)
        }
        Err(e) => return Err(e.into()),
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let seal = match openat(&envelope, "seal", flags, Mode::empty()) {
        Ok(fd) => fs::File::from(fd),
        Err(Errno::NOENT | Errno::LOOP | Errno::ACCESS | Errno::NXIO | Errno::OPNOTSUPP) => {
            return Ok(Probe::Invalid)
        }
        Err(e) => return Err(e.into()),
    };
    let meta = seal.metadata()?;
    if !meta.is_file() || meta.len() != 32 {
        return Ok(Probe::Invalid);
    }
    let mut bytes = [0; 32];
    io::Read::read_exact(&mut &seal, &mut bytes)?;
    Ok(Probe::Found(Template {
        root,
        seal: Digest::from_sha256_bytes(bytes),
        built: false,
    }))
}

fn is_envelope(path: &Path) -> io::Result<bool> {
    let Some(entries) = sweep_entries(path)? else {
        return Ok(false);
    };
    for entry in entries {
        let entry = entry?;
        match entry.file_name().to_str() {
            Some("root") if entry.file_type()?.is_dir() => {}
            Some("seal") if entry.file_type()?.is_file() => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Materialize from verified blobs, lock directories, and seal. The walk
/// must reproduce exactly the manifest's entries (explicit and implicit).
fn build(
    cas: &anneal_cas::Cas,
    digest: &Digest,
    entries: &[anneal_snapshot::tree::TreeEntry],
    stage: &Path,
) -> io::Result<Digest> {
    let root = stage.join("root");
    fs::create_dir_all(stage)?;
    anneal_snapshot::tree::materialize(cas, digest, &root, false)?;

    let mut expected = std::collections::HashMap::with_capacity(entries.len());
    for entry in entries {
        let kind = match &entry.kind {
            TreeEntryKind::Dir => Kind::Dir,
            TreeEntryKind::File { executable, .. } => Kind::File {
                executable: *executable,
            },
            TreeEntryKind::Symlink(_) => Kind::Symlink,
        };
        let mut path = entry.path.as_path();
        expected.insert(path.to_path_buf(), (kind, &entry.kind));
        while let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            expected
                .entry(parent.to_path_buf())
                .or_insert((Kind::Dir, &TreeEntryKind::Dir));
            path = parent;
        }
    }

    let root_fd = openat(CWD, &root, DIRECTORY, Mode::empty())?;
    // Lock every directory through its own descriptor. Files are already
    // 0444/0555 CAS clones. Then seal the locked state.
    let layout = Seal::record(*digest, &root_fd)?;
    let locked = Mode::from_raw_mode(TEMPLATE_DIR_MODE as _);
    for_each_sealed(&root_fd, &layout.entries, |_, _, _, dir| match dir {
        Some(fd) => Ok(rustix::fs::fchmod(fd, locked)?),
        None => Ok(()),
    })?;
    rustix::fs::fchmod(&root_fd, locked)?;

    let seal = Seal::record(*digest, &root_fd)?;
    let mismatch = || io::Error::new(io::ErrorKind::InvalidData, "template differs from manifest");
    if seal.entries.len() != expected.len() || seal.root.flags != 0 {
        return Err(mismatch());
    }
    for_each_sealed(&root_fd, &seal.entries, |parent, name, entry, _| {
        let Some((kind, manifest)) = expected.get(Path::new(OsStr::from_bytes(&entry.path))) else {
            return Err(mismatch());
        };
        if entry.kind() != Some(*kind) || entry.flags != 0 {
            return Err(mismatch());
        }
        if matches!(kind, Kind::File { .. }) && entry.nlink != 1 {
            return Err(mismatch());
        }
        if let TreeEntryKind::Symlink(target) = manifest {
            let link = rustix::fs::readlinkat(parent, name, Vec::new())?;
            if link.as_bytes() != target.as_bytes() {
                return Err(mismatch());
            }
        }
        Ok(())
    })?;

    let seal_path = stage.join("seal");
    fs::write(&seal_path, seal.digest.as_bytes())?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&seal_path, fs::Permissions::from_mode(0o444))?;
    Ok(seal.digest)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File { executable: bool },
    Symlink,
}

/// The stat fields that any mutation of an inode or its directory changes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sealed {
    /// Root-relative path bytes; empty for the root itself.
    path: Vec<u8>,
    ino: u64,
    mode: u32,
    nlink: u32,
    flags: u32,
}

#[allow(clippy::unnecessary_cast)]
impl Sealed {
    fn kind(&self) -> Option<Kind> {
        match self.mode & libc::S_IFMT as u32 {
            m if m == libc::S_IFDIR as u32 => Some(Kind::Dir),
            m if m == libc::S_IFREG as u32 => Some(Kind::File {
                executable: self.mode & 0o111 != 0,
            }),
            m if m == libc::S_IFLNK as u32 => Some(Kind::Symlink),
            _ => None,
        }
    }
}

#[cfg(target_os = "macos")]
fn stat_flags(st: &Stat) -> u32 {
    st.st_flags
}

#[cfg(not(target_os = "macos"))]
fn stat_flags(_: &Stat) -> u32 {
    0
}

/// Persist one digest. Reconstruct the fix-up list from the pinned tree
/// itself, and only use it after its metadata agrees with that digest.
struct Seal {
    digest: Digest,
    root: Sealed,
    entries: Vec<Sealed>,
}

impl Seal {
    #[allow(clippy::unnecessary_cast)]
    fn record(tree: Digest, root: &OwnedFd) -> io::Result<Self> {
        let mut entries = Vec::new();
        let mut root_entry = None;
        let mut hash = DigestHasher::new();
        hash.update(SEAL_MAGIC);
        hash.update(tree.as_bytes());
        walk(root, |path, st, children| {
            hash.update(&(path.len() as u64).to_le_bytes());
            hash.update(path);
            hash.update(&st.st_dev.to_le_bytes());
            hash.update(&st.st_ino.to_le_bytes());
            hash.update(&st.st_size.to_le_bytes());
            hash.update(&st.st_mtime.to_le_bytes());
            hash.update(&st.st_mtime_nsec.to_le_bytes());
            hash.update(&st.st_ctime.to_le_bytes());
            hash.update(&st.st_ctime_nsec.to_le_bytes());
            hash.update(&st.st_mode.to_le_bytes());
            hash.update(&st.st_nlink.to_le_bytes());
            hash.update(&stat_flags(st).to_le_bytes());
            hash.update(&children.to_le_bytes());
            let sealed = Sealed {
                path: path.to_vec(),
                ino: st.st_ino as u64,
                mode: st.st_mode as u32,
                nlink: st.st_nlink as u32,
                flags: stat_flags(st),
            };
            if path.is_empty() {
                root_entry = Some(sealed);
            } else {
                entries.push(sealed);
            }
            Ok(true)
        })?;
        Ok(Self {
            digest: hash.finalize(),
            root: root_entry.ok_or(io::ErrorKind::InvalidData)?,
            entries,
        })
    }
}

/// Depth-first walk from a pinned root. Every open is `O_NOFOLLOW`
/// relative to its parent descriptor, so a swapped-in link is reported as a
/// symlink rather than followed. `visit(path, stat, children)` returns
/// whether to continue. Directories are visited before their entries.
fn walk(
    root: &OwnedFd,
    mut visit: impl FnMut(&[u8], &Stat, u32) -> io::Result<bool>,
) -> io::Result<()> {
    struct Frame {
        dir: Dir,
        prefix: Vec<u8>,
        names: std::vec::IntoIter<Vec<u8>>,
    }
    /// Read entries through the directory's own descriptor, which then
    /// serves the `*at` calls for its children. `Dir::read_from` would open
    /// and close a second descriptor for every directory.
    fn list(fd: OwnedFd) -> io::Result<(Dir, Vec<Vec<u8>>)> {
        let mut dir = Dir::new(fd)?;
        let mut names = Vec::new();
        for entry in dir.by_ref() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                names.push(name.to_vec());
            }
        }
        names.sort_unstable();
        Ok((dir, names))
    }
    let st = rustix::fs::fstat(root)?;
    let (dir, names) = list(openat(root, ".", DIRECTORY, Mode::empty())?)?;
    if !visit(b"", &st, names.len() as u32)? {
        return Ok(());
    }
    let mut stack = vec![Frame {
        dir,
        prefix: Vec::new(),
        names: names.into_iter(),
    }];
    loop {
        let depth = stack.len();
        let Some(frame) = stack.last_mut() else {
            break;
        };
        let Some(name) = frame.names.next() else {
            stack.pop();
            continue;
        };
        let mut path = frame.prefix.clone();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&name);
        let parent = frame.dir.fd()?;
        let st = statat(parent, name.as_slice(), AtFlags::SYMLINK_NOFOLLOW)?;
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            if depth >= MAX_DEPTH {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "tree too deep"));
            }
            let fd = openat(parent, name.as_slice(), DIRECTORY, Mode::empty())?;
            // The descriptor must be the inode just checked.
            let opened = rustix::fs::fstat(&fd)?;
            if opened.st_ino != st.st_ino || opened.st_dev != st.st_dev {
                return Err(Errno::NOENT.into());
            }
            let (dir, names) = list(fd)?;
            if !visit(&path, &st, names.len() as u32)? {
                return Ok(());
            }
            stack.push(Frame {
                dir,
                prefix: path,
                names: names.into_iter(),
            });
        } else if !visit(&path, &st, 0)? {
            return Ok(());
        }
    }
    Ok(())
}

/// Visit sealed entries (pre-order, as recorded) with the descriptor of
/// their parent directory and their single-component name, so no operation
/// ever resolves a multi-component path or follows a link. Directories are
/// opened `O_NOFOLLOW` and passed to `f` as well.
fn for_each_sealed(
    root: &OwnedFd,
    entries: &[Sealed],
    mut f: impl FnMut(&OwnedFd, &[u8], &Sealed, Option<&OwnedFd>) -> io::Result<()>,
) -> io::Result<()> {
    let mut stack: Vec<(&[u8], OwnedFd)> =
        vec![(b"", openat(root, ".", DIRECTORY, Mode::empty())?)];
    for entry in entries {
        let (parent, name) = match entry.path.iter().rposition(|b| *b == b'/') {
            Some(i) => (&entry.path[..i], &entry.path[i + 1..]),
            None => (&b""[..], entry.path.as_slice()),
        };
        while stack.last().is_some_and(|(prefix, _)| *prefix != parent) {
            stack.pop();
        }
        let Some((_, top)) = stack.last() else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "seal order"));
        };
        if entry.kind() == Some(Kind::Dir) {
            let fd = openat(top, name, DIRECTORY, Mode::empty())?;
            f(top, name, entry, Some(&fd))?;
            stack.push((entry.path.as_slice(), fd));
        } else {
            f(top, name, entry, None)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clone_dir(root: &OwnedFd, dest: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let dst = std::ffi::CString::new(dest.as_os_str().as_bytes())?;
    const CLONE_NOFOLLOW: u32 = 0x0001;
    const CLONE_NOOWNERCOPY: u32 = 0x0002;
    // SAFETY: the descriptor is open and the path is NUL-terminated for the
    // duration of this synchronous call.
    let rc = unsafe {
        libc::fclonefileat(
            root.as_raw_fd(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_dir(_: &OwnedFd, _: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
}

fn is_cross_volume(e: &io::Error) -> bool {
    e.raw_os_error()
        .is_some_and(|code| [libc::EXDEV, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code))
}

/// Give the private clone ordinary staging semantics. Paths come from the
/// validated walk. Every change is `AT_SYMLINK_NOFOLLOW` relative to the clone root.
fn fix_up(dest: &Path, seal: &Seal, mode: CloneMode) -> io::Result<()> {
    let root = openat(CWD, dest, DIRECTORY, Mode::empty())?;
    let pinned = rustix::fs::fstat(&root)?;
    if pinned.st_ino as u64 == seal.root.ino {
        // Never modify the template through an unexpected alias.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "clone shares the template inode",
        ));
    }
    let now = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_OMIT,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_NOW,
        },
    };
    let dir_mode = Mode::from_raw_mode(staged_dir_mode(dest)? as _);
    for_each_sealed(&root, &seal.entries, |parent, name, entry, dir| {
        match (entry.kind(), dir) {
            (Some(Kind::Dir), Some(fd)) => rustix::fs::fchmod(fd, dir_mode)?,
            (Some(Kind::File { executable }), None) => {
                if mode.writable {
                    let m = if executable { 0o755 } else { 0o644 };
                    rustix::fs::chmodat(
                        parent,
                        name,
                        Mode::from_raw_mode(m),
                        AtFlags::SYMLINK_NOFOLLOW,
                    )?;
                }
                // Per-file staging refreshes executables and every private copy.
                if mode.writable || mode.fresh || executable {
                    rustix::fs::utimensat(parent, name, &now, AtFlags::SYMLINK_NOFOLLOW)?;
                }
            }
            (Some(Kind::Symlink), None) => {
                if mode.fresh {
                    rustix::fs::utimensat(parent, name, &now, AtFlags::SYMLINK_NOFOLLOW)?;
                }
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(())
    })?;
    rustix::fs::fchmod(&root, dir_mode)?;
    Ok(())
}

/// Per-file staging creates directories with `create_dir_all`, so their
/// mode is `0777` less the process umask. Read the umask without changing
/// it (which would race other threads) by creating one probe directory
/// beside the clone.
fn staged_dir_mode(dest: &Path) -> io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    let parent = dest.parent().ok_or(io::ErrorKind::InvalidInput)?;
    for _ in 0..16 {
        let probe = parent.join(format!(".anneal-umask-{}", random_suffix()));
        match fs::create_dir(&probe) {
            Ok(()) => {
                let mode = fs::symlink_metadata(&probe).map(|m| m.permissions().mode() & 0o777);
                fs::remove_dir(&probe)?;
                return mode;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(STAGED_DIR_MODE)
}

/// Use the store's resilient remover for sealed directories and cloned flags.
fn remove_private_tree(path: &Path) {
    let _ = crate::remove_dir_all_resilient(path);
}

fn random_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hash = DigestHasher::new();
    hash.update(&std::process::id().to_le_bytes());
    hash.update(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hash.update(&nanos.to_le_bytes());
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    hash.finalize().as_bytes()[..SUFFIX_LEN]
        .iter()
        .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
        .collect()
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::Store;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn tree(store: &Store, root: &Path, files: usize) -> Digest {
        fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
        for i in 0..files {
            let dir = root.join(format!("node_modules/pkg{}", i % 8));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("f{i}.js")), format!("module {i}")).unwrap();
        }
        fs::write(root.join("node_modules/pkg0/cli.js"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(
            root.join("node_modules/pkg0/cli.js"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("../pkg0/cli.js", root.join("node_modules/.bin/cli")).unwrap();
        anneal_snapshot::tree::capture(store.cas(), root).unwrap()
    }

    #[test]
    fn corrupt_digest_requires_rebuilding_the_template() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let digest = tree(&store, &tmp.path().join("src"), 32);
        let dest = tmp.path().join("clone");
        guard
            .clone_tree_template(&digest, &dest, false, false, 1)
            .unwrap()
            .unwrap();
        let seal_path = guard.templates_root().join(digest.to_hex()).join("seal");
        let mut bytes = fs::read(&seal_path).unwrap();
        assert_eq!(bytes.len(), 32);
        bytes[3] ^= 1;
        fs::remove_file(&seal_path).unwrap();
        fs::write(&seal_path, bytes).unwrap();
        let other = tmp.path().join("second");
        let stats = guard
            .clone_tree_template(&digest, &other, false, false, 1)
            .unwrap()
            .unwrap();
        assert!(stats.rebuilt);
        assert_eq!(
            fs::read(other.join("node_modules/pkg0/f0.js")).unwrap(),
            b"module 0"
        );
        crate::remove_dir_all_resilient(&guard.templates_root()).unwrap();
    }

    #[test]
    fn walk_reports_a_swapped_link_without_following_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/f"), "x").unwrap();
        let fd = openat(CWD, &root, DIRECTORY, Mode::empty()).unwrap();
        let mut paths = Vec::new();
        walk(&fd, |p, _, _| {
            paths.push(p.to_vec());
            Ok(true)
        })
        .unwrap();
        assert_eq!(paths, [b"".to_vec(), b"a".to_vec(), b"a/f".to_vec()]);
        fs::remove_dir_all(root.join("a")).unwrap();
        symlink(tmp.path(), root.join("a")).unwrap();
        let mut kinds = Vec::new();
        walk(&fd, |p, st, _| {
            kinds.push((p.to_vec(), st.st_mode as u32 & libc::S_IFMT as u32));
            Ok(true)
        })
        .unwrap();
        assert_eq!(kinds.len(), 2, "never descends through the link");
        assert_eq!(kinds[1].1, libc::S_IFLNK as u32);
    }
}
