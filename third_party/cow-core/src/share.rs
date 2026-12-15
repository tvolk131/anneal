use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    a.is_file()
        && b.is_file()
        && a.nlink() == 1
        && b.nlink() == 1
        && a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
}

fn identical(mut a: &File, mut b: &File) -> io::Result<bool> {
    let mut left = [0u8; 32768];
    let mut right = [0u8; 32768];
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(b.read(&mut right)? == 0);
        }
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}

/// Replace a private, idle compiler artifact with a byte-identical clone.
/// The caller owns the directory and excludes writers until this returns.
/// `original` is the output's symlink_metadata from before content lookup.
/// Skips changed inputs, special modes, hard links and unsupported filesystems.
/// Preserves mode and mtime. The inode and ctime change. For generated files
/// only, not general-purpose preservation of ACLs or extended attributes.
pub fn share_identical(donor: &Path, output: &Path, original: &Metadata) -> io::Result<bool> {
    if !unchanged(original, &fs::symlink_metadata(output)?) || original.mode() & 0o7000 != 0 {
        return Ok(false);
    }
    let source = fs::symlink_metadata(donor)?;
    if !source.is_file()
        || source.len() != original.len()
        || source.dev() != original.dev()
        || source.ino() == original.ino()
    {
        return Ok(false);
    }
    let dir = tempfile::tempdir_in(output.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let staged = dir.path().join("output");
    if let Err(error) = super::clone_only(donor, &staged) {
        return if super::unsupported(&error) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    let copy = File::open(&staged)?;
    let meta = copy.metadata()?;
    if meta.uid() != original.uid()
        || meta.gid() != original.gid()
        || !identical(&copy, &File::open(output)?)?
    {
        return Ok(false);
    }
    copy.set_permissions(original.permissions())?;
    copy.set_modified(original.modified()?)?;
    let meta = copy.metadata()?;
    if meta.mode() != original.mode()
        || meta.modified()? != original.modified()?
        || !unchanged(original, &fs::symlink_metadata(output)?)
    {
        return Ok(false);
    }
    fs::rename(&staged, output)?;
    Ok(true)
}
