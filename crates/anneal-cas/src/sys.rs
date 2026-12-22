//! Low-level filesystem safety helpers for `anneal-cas`: symlink-safe opens,
//! non-blocking file-type checks, real-directory validation, reusable streaming
//! I/O buffers, and RAII temp file cleanup.

use rustix::{
    fs::{openat, Mode, OFlags, CWD},
    io::Errno,
};
use std::cell::Cell;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anneal_core::Digest;

/// Streaming I/O chunk size used for hashing, copying, and verification.
pub(crate) const STREAM_BUF_BYTES: usize = 64 * 1024;

/// Disambiguates temp file names within a process so concurrent operations
/// never collide.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Per-thread reusable 64 KiB streaming I/O buffer. Eliminates per-call
    /// stack zeroing (`[0u8; 65536]`) and stack probing across thousands of
    /// small-blob verifications while keeping memory strictly bounded.
    static IO_BUF: Cell<Option<Box<[u8; STREAM_BUF_BYTES]>>> = const { Cell::new(None) };
}

/// RAII lease on the thread-local 64 KiB streaming I/O buffer.
///
/// Panic-safe and re-entrancy-safe: nested callers allocate a fallback buffer
/// instead of panicking, and dropping returns the buffer to thread-local storage.
pub(crate) struct IoBufGuard {
    buf: Option<Box<[u8; STREAM_BUF_BYTES]>>,
}

impl IoBufGuard {
    pub(crate) fn acquire() -> Self {
        let buf = IO_BUF
            .try_with(Cell::take)
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                vec![0u8; STREAM_BUF_BYTES]
                    .into_boxed_slice()
                    .try_into()
                    .expect("boxed slice has exact STREAM_BUF_BYTES length")
            });
        Self { buf: Some(buf) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        self.buf
            .as_deref_mut()
            .expect("IoBufGuard buffer still active")
            .as_mut_slice()
    }
}

impl Drop for IoBufGuard {
    fn drop(&mut self) {
        if let Some(buf) = self.buf.take() {
            let _ = IO_BUF.try_with(|slot| {
                slot.set(Some(buf));
            });
        }
    }
}

/// Encodes `digest` into a 64-byte lowercase ASCII hex array on the stack.
pub(crate) fn format_digest_hex(digest: &Digest) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 64];
    for (i, &b) in digest.as_bytes().iter().enumerate() {
        out[2 * i] = HEX[(b >> 4) as usize];
        out[2 * i + 1] = HEX[(b & 0xf) as usize];
    }
    out
}

/// Encodes `digest` into a NUL-terminated relative path `b"xx/yyyy...yyyy\0"`
/// (66 bytes) on the stack — zero heap allocations.
pub(crate) fn format_blob_rel_cstr(digest: &Digest) -> [u8; 66] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = digest.as_bytes();
    let mut out = [0u8; 66];
    out[0] = HEX[(bytes[0] >> 4) as usize];
    out[1] = HEX[(bytes[0] & 0xf) as usize];
    out[2] = b'/';
    for (i, &b) in bytes[1..].iter().enumerate() {
        out[3 + 2 * i] = HEX[(b >> 4) as usize];
        out[3 + 2 * i + 1] = HEX[(b & 0xf) as usize];
    }
    out[65] = 0;
    out
}

/// The descriptor is a starting point for path traversal, never evidence
/// about blob contents. Validate the root per lookup or around a bounded batch.
pub(crate) struct ObjectsDir {
    fd: File,
    dev: u64,
    ino: u64,
}

impl ObjectsDir {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let fd = File::from(openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let meta = fd.metadata()?;
        Ok(Self {
            fd,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    pub(crate) fn open_blob(
        &self,
        objects: &Path,
        digest: &Digest,
    ) -> io::Result<Option<(File, u64)>> {
        let meta = match objects.symlink_metadata() {
            Ok(meta) if meta.is_dir() => meta,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CAS objects root is not a real directory",
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if self.matches(&meta) {
            self.open_member(digest)
        } else {
            // A different process recreated the objects directory.
            Self::open(objects)?.open_member(digest)
        }
    }

    pub(crate) fn matches(&self, meta: &fs::Metadata) -> bool {
        meta.is_dir() && (meta.dev(), meta.ino()) == (self.dev, self.ino)
    }

    pub(crate) fn open_member(&self, digest: &Digest) -> io::Result<Option<(File, u64)>> {
        let root = &self.fd;
        let rel = format_blob_rel_cstr(digest);
        let rel = CStr::from_bytes_with_nul(&rel).expect("hex relative path");
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CAS object path for {digest} is a symlink or non-regular entry"),
            )
        };
        let file = match rustix::io::retry_on_intr(|| open_blob_at(root, rel)) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP) => {
                return Err(invalid())
            }
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(invalid());
        }
        Ok(Some((file, meta.len())))
    }
}

// The only permitted relative path is the generated xx/yyyy... address.
// Anchor both components at the open root and refuse symlinks throughout.
fn open_blob_at(root: &File, rel: &CStr) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    #[cfg(target_os = "macos")]
    {
        // Darwin O_NOFOLLOW_ANY is not yet exposed as a named rustix flag.
        let nofollow_any = OFlags::from_bits_retain(0x2000_0000);
        openat(root, rel, flags | nofollow_any, Mode::empty())
    }
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{openat2, ResolveFlags};
        static UNSUPPORTED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !UNSUPPORTED.load(Ordering::Relaxed) {
            match openat2(
                root,
                rel,
                flags | OFlags::NOFOLLOW,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
            ) {
                Err(Errno::NOSYS | Errno::PERM | Errno::INVAL) => {
                    UNSUPPORTED.store(true, Ordering::Relaxed)
                }
                result => return result,
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let path = rel.to_bytes();
        let shard = openat(
            root,
            &path[..2],
            flags | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        openat(shard, &path[3..], flags | OFlags::NOFOLLOW, Mode::empty())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn fclonefile_from_fd(src: &File, dst: &Path) -> io::Result<()> {
    Ok(rustix::fs::fclonefileat(
        src,
        CWD,
        dst,
        rustix::fs::CloneFlags::empty(),
    )?)
}

#[cfg(target_os = "linux")]
pub(crate) fn ficlone_from_fd(src: &File, dst: &File) -> io::Result<()> {
    Ok(rustix::fs::ioctl_ficlone(dst, src)?)
}

/// Reflinks can also fail when the source filesystem lacks the clone ioctl.
pub(crate) fn is_clone_unsupported(err: &io::Error) -> bool {
    is_link_unsupported(err) || matches!(err.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL))
}

pub(crate) fn is_link_unsupported(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Unsupported
        || err.raw_os_error().is_some_and(|code| {
            // ENOTSUP and EOPNOTSUPP are aliases on Linux.
            [
                libc::ENOTSUP,
                libc::EOPNOTSUPP,
                libc::EXDEV,
                libc::EPERM,
                libc::ENOSYS,
            ]
            .contains(&code)
        })
}

/// RAII cleanup guard for staging / temporary files. Unlinks the file on drop
/// unless [`TempFileGuard::disarm`] is called (e.g., after an atomic `rename`).
pub(crate) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn path(&self) -> &Path {
        self.path.as_deref().expect("temp file guard still armed")
    }

    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Generate a fresh temporary file path inside `dir` with the given `prefix`.
pub(crate) fn next_temp_path(dir: &Path, prefix: &str) -> PathBuf {
    let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{prefix}.{}.{}", std::process::id(), nonce))
}

/// Atomically create a brand-new temporary file in `dir` using `create_new`
/// (`O_CREAT | O_EXCL`), retrying on name collisions (e.g. stale crash debris
/// after PID reuse) and never following a symlink.
pub(crate) fn create_unique_temp(dir: &Path, prefix: &str) -> io::Result<(TempFileGuard, File)> {
    for _ in 0..64 {
        let candidate = next_temp_path(dir, prefix);
        match File::create_new(&candidate) {
            Ok(file) => return Ok((TempFileGuard::new(candidate), file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("unable to allocate unique temp file in {}", dir.display()),
    ))
}

/// Same as [`create_unique_temp`], but opens the new temporary file read-write
/// (`O_RDWR | O_CREAT | O_EXCL`) so callers (e.g. Linux `FICLONE`) can verify
/// the cloned bytes on the same descriptor without a second `open`.
#[cfg(target_os = "linux")]
pub(crate) fn create_unique_temp_rw(dir: &Path, prefix: &str) -> io::Result<(TempFileGuard, File)> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    for _ in 0..64 {
        let candidate = next_temp_path(dir, prefix);
        match opts.open(&candidate) {
            Ok(file) => return Ok((TempFileGuard::new(candidate), file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("unable to allocate unique temp file in {}", dir.display()),
    ))
}

/// Verify that `path`, if present, is a real directory (not a symlink or file).
/// Returns `Ok(true)` if it exists as a real directory, `Ok(false)` if missing,
/// and `Err(InvalidData)` if it is a symlink or non-directory.
pub(crate) fn verify_real_dir_if_present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("CAS directory {} is not a real directory", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Ensure `path` exists as a real directory (never following a symlink at `path`).
pub(crate) fn ensure_real_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("CAS directory {} is not a real directory", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                match fs::symlink_metadata(path) {
                    Ok(meta) if meta.is_dir() => Ok(()),
                    Ok(_) => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("CAS directory {} is not a real directory", path.display()),
                    )),
                    Err(e) => Err(e),
                }
            }
            Err(create_err) => Err(create_err),
        },
        Err(e) => Err(e),
    }
}

/// Verify that `path` is either absent or a regular file (not a symlink,
/// directory, FIFO, socket, or device).
pub(crate) fn ensure_missing_or_regular(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("CAS object path {} is not a regular file", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Open `path` for reading only if it is a regular file, refusing to follow a
/// symlink at the leaf (`O_NOFOLLOW`) and refusing to block on a FIFO
/// (`O_NONBLOCK`). Returns `Ok(None)` if absent, `Err(InvalidData)` if `path`
/// is a symlink or non-regular file, and propagates genuine I/O errors (such
/// as `PermissionDenied`).
pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<Option<(File, fs::Metadata)>> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CAS object path {} is a symlink", path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::IsADirectory => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CAS object path {} is a directory", path.display()),
            ));
        }
        Err(e) => {
            // On macOS/Linux, opening a Unix domain socket or special file
            // may fail with EOPNOTSUPP / ENXIO. Classify non-regular
            // entries consistently as InvalidData while preserving genuine
            // errors like PermissionDenied on regular files.
            if let Ok(meta) = fs::symlink_metadata(path) {
                if !meta.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("CAS object path {} is not a regular file", path.display()),
                    ));
                }
            }
            return Err(e);
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("CAS object path {} is not a regular file", path.display()),
        ));
    }
    Ok(Some((file, meta)))
}
