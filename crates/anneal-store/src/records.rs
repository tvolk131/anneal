//! Filesystem checks for action-cache, assurance and progress records.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

pub(crate) fn is_real_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn ensure_real_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected real directory at {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                match fs::symlink_metadata(path) {
                    Ok(meta) if meta.is_dir() => Ok(()),
                    Ok(_) => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected real directory at {}", path.display()),
                    )),
                    Err(e) => Err(e),
                }
            }
            Err(create_err) => Err(create_err),
        },
        Err(e) => Err(e),
    }
}

/// Check both the path and the opened file, and bound the read even if the
/// record grows after opening it.
pub(crate) fn read_regular_file_limited(path: &Path, max_bytes: u64) -> io::Result<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_file() || meta.len() > max_bytes {
        return Ok(None);
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::IsADirectory => return Ok(None),
        Err(e) => return Err(e),
    };
    let opened_meta = file.metadata()?;
    if !opened_meta.is_file() || opened_meta.len() > max_bytes {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(opened_meta.len() as usize);
    let read_len = file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if (read_len as u64) > max_bytes {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}
