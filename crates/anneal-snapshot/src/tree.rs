//! Canonical content-addressed **tree artifacts** (directory outputs/inputs).
//!
//! Unlike mutable tool [`SnapshotStore`](crate::SnapshotStore) trees (which preserve
//! nanosecond mtimes for incremental tools like Cargo), a tree artifact is an
//! **immutable build product** (such as `dist/` or multi-file codegen). Its manifest
//! deliberately omits mtimes and normalizes permissions to the executable bit (like Git
//! trees), so two runs emitting identical directory contents always hash to the exact
//! same [`Digest`].

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anneal_cas::Cas;
use anneal_core::Digest;

const TREE_MAGIC: &[u8] = b"anneal-tree-v1\n";

/// One entry in a canonical tree manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: PathBuf,
    pub kind: TreeEntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeEntryKind {
    Dir,
    File { digest: Digest, executable: bool },
    Symlink(String),
}

/// Capture a directory into the CAS as a canonical tree manifest and return the
/// manifest's content [`Digest`]. Fails with `NotFound` if `dir` does not exist or
/// `InvalidInput` if `dir` is not a directory.
pub fn capture(cas: &Cas, dir: &Path) -> io::Result<Digest> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected directory output at `{}`", dir.display()),
        ));
    }
    let mut entries = Vec::new();
    collect(dir, dir, cas, &mut entries)?;
    cas.put(&encode(&entries))
}

/// Validate, canonically sort, encode, and store a synthesized tree manifest
/// directly into `cas` (used by pure-Rust in-process archive extractors).
pub fn store_manifest(cas: &Cas, mut entries: Vec<TreeEntry>) -> io::Result<Digest> {
    for entry in &entries {
        validate_entry_path(&entry.path)?;
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    cas.put(&encode(&entries))
}

/// Read and decode a tree manifest blob from the CAS.
pub fn decode_manifest(cas: &Cas, digest: &Digest) -> io::Result<Vec<TreeEntry>> {
    let bytes = cas.get(digest)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("tree manifest blob {digest} not present in CAS"),
        )
    })?;
    decode(&bytes)
}

/// If `bytes` is an encoded canonical tree manifest (`anneal-tree-v1\n...`),
/// return all file blob digests referenced by it. Returns `None` if `bytes` is
/// not a tree manifest (or fails to decode). Used by GC mark-and-sweep and
/// remote-cache blob discovery.
pub fn referenced_blobs(bytes: &[u8]) -> Option<Vec<Digest>> {
    if !bytes.starts_with(TREE_MAGIC) {
        return None;
    }
    let entries = decode(bytes).ok()?;
    let mut digests = Vec::new();
    for entry in entries {
        if let TreeEntryKind::File { digest, .. } = entry.kind {
            digests.push(digest);
        }
    }
    Some(digests)
}

/// Materialize a CAS tree artifact at `dest`.
///
/// Read-only non-executable files are linked/cloned from the CAS; writable or
/// executable files are written as private copies so CAS blob permissions are never
/// mutated.
pub fn materialize(cas: &Cas, digest: &Digest, dest: &Path, writable: bool) -> io::Result<()> {
    let entries = decode_manifest(cas, digest)?;
    fs::create_dir_all(dest)?;
    for entry in &entries {
        validate_entry_path(&entry.path)?;
        let path = dest.join(&entry.path);
        match &entry.kind {
            TreeEntryKind::Dir => {
                fs::create_dir_all(&path)?;
            }
            TreeEntryKind::Symlink(target) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                std::os::unix::fs::symlink(target, &path)?;
            }
            TreeEntryKind::File {
                digest: file_digest,
                executable,
            } => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if !writable && !*executable {
                    cas.link_into(file_digest, &path)?;
                } else {
                    let bytes = cas.get(file_digest)?.ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("tree file blob {file_digest} not present in CAS"),
                        )
                    })?;
                    fs::write(&path, &bytes)?;
                    let mode = match (writable, *executable) {
                        (true, true) => 0o755,
                        (true, false) => 0o644,
                        (false, true) => 0o555,
                        (false, false) => 0o444,
                    };
                    fs::set_permissions(&path, Permissions::from_mode(mode))?;
                }
            }
        }
    }
    Ok(())
}

/// Expand all regular files in a tree manifest under `prefix` as `(path, digest)` pairs.
pub fn files_under(
    cas: &Cas,
    digest: &Digest,
    prefix: &Path,
) -> io::Result<Vec<(PathBuf, Digest)>> {
    let entries = decode_manifest(cas, digest)?;
    let mut out = Vec::new();
    for entry in entries {
        validate_entry_path(&entry.path)?;
        if let TreeEntryKind::File {
            digest: file_digest,
            ..
        } = entry.kind
        {
            out.push((prefix.join(entry.path), file_digest));
        }
    }
    Ok(out)
}

/// Check that the tree manifest blob and every file blob it references exist in `cas`.
pub fn has_all_blobs(cas: &Cas, digest: &Digest) -> io::Result<bool> {
    let Some(bytes) = cas.get(digest)? else {
        return Ok(false);
    };
    let Ok(entries) = decode(&bytes) else {
        return Ok(false);
    };
    for entry in entries {
        if let TreeEntryKind::File {
            digest: file_digest,
            ..
        } = entry.kind
        {
            if !cas.has(&file_digest) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn validate_entry_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid tree entry path `{}`", path.display()),
        ));
    }
    for comp in path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "non-normal component in tree entry path `{}`",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

fn collect(root: &Path, current: &Path, cas: &Cas, out: &mut Vec<TreeEntry>) -> io::Result<()> {
    let mut children: Vec<_> = fs::read_dir(current)?.collect::<Result<_, _>>()?;
    children.sort_by_key(|e| e.file_name());

    for child in children {
        let path = child.path();
        let rel = path
            .strip_prefix(root)
            .expect("child is under root")
            .to_path_buf();
        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();

        if file_type.is_dir() {
            out.push(TreeEntry {
                path: rel,
                kind: TreeEntryKind::Dir,
            });
            collect(root, &path, cas, out)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&path)?.to_string_lossy().into_owned();
            out.push(TreeEntry {
                path: rel,
                kind: TreeEntryKind::Symlink(target),
            });
        } else if file_type.is_file() {
            let digest = cas.put(&fs::read(&path)?)?;
            let executable = meta.permissions().mode() & 0o111 != 0;
            out.push(TreeEntry {
                path: rel,
                kind: TreeEntryKind::File { digest, executable },
            });
        }
    }
    Ok(())
}

fn encode(entries: &[TreeEntry]) -> Vec<u8> {
    let mut buf = Vec::from(TREE_MAGIC);
    put_u64(&mut buf, entries.len() as u64);
    for entry in entries {
        put_bytes(&mut buf, entry.path.to_string_lossy().as_bytes());
        match &entry.kind {
            TreeEntryKind::Dir => buf.push(0),
            TreeEntryKind::File { digest, executable } => {
                buf.push(1);
                buf.push(u8::from(*executable));
                buf.extend_from_slice(digest.as_bytes());
            }
            TreeEntryKind::Symlink(target) => {
                buf.push(2);
                put_bytes(&mut buf, target.as_bytes());
            }
        }
    }
    buf
}

fn decode(bytes: &[u8]) -> io::Result<Vec<TreeEntry>> {
    let Some(rest) = bytes.strip_prefix(TREE_MAGIC) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing anneal-tree-v1 header",
        ));
    };
    let mut cur = Cursor {
        bytes: rest,
        pos: 0,
    };
    let count = cur.u64()?;
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let path = PathBuf::from(String::from_utf8_lossy(cur.bytes()?).into_owned());
        let kind = match cur.u8()? {
            0 => TreeEntryKind::Dir,
            1 => {
                let executable = match cur.u8()? {
                    0 => false,
                    1 => true,
                    other => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("bad executable flag {other}"),
                        ))
                    }
                };
                let raw = cur.take(32)?;
                let mut arr = [0u8; 32];
                arr.copy_from_slice(raw);
                TreeEntryKind::File {
                    digest: Digest::from_hex(&hex(&arr)).expect("32 bytes is valid"),
                    executable,
                }
            }
            2 => TreeEntryKind::Symlink(String::from_utf8_lossy(cur.bytes()?).into_owned()),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad tree entry tag {other}"),
                ))
            }
        };
        entries.push(TreeEntry { path, kind });
    }
    if cur.pos != cur.bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in tree manifest",
        ));
    }
    Ok(entries)
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(buf: &mut Vec<u8>, b: &[u8]) {
    put_u64(buf, b.len() as u64);
    buf.extend_from_slice(b);
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        let end = self.pos.checked_add(n).filter(|e| *e <= self.bytes.len());
        match end {
            Some(end) => {
                let slice = &self.bytes[self.pos..end];
                self.pos = end;
                Ok(slice)
            }
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated tree manifest",
            )),
        }
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> io::Result<&[u8]> {
        let len = self.u64()? as usize;
        self.take(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn tree_capture_is_mtime_invariant_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();

        let src_a = tmp.path().join("a");
        fs::create_dir_all(src_a.join("sub")).unwrap();
        fs::write(src_a.join("index.js"), b"export const x = 1;\n").unwrap();
        fs::write(src_a.join("sub/run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(src_a.join("sub/run.sh"), Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("index.js", src_a.join("latest.js")).unwrap();

        let src_b = tmp.path().join("b");
        fs::create_dir_all(src_b.join("sub")).unwrap();
        fs::write(src_b.join("index.js"), b"export const x = 1;\n").unwrap();
        // Different mtime and different non-exec mode (0600 vs 0644) must still hash identically.
        fs::set_permissions(src_b.join("index.js"), Permissions::from_mode(0o600)).unwrap();
        OpenOptions::new()
            .write(true)
            .open(src_b.join("index.js"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        fs::write(src_b.join("sub/run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(src_b.join("sub/run.sh"), Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink("index.js", src_b.join("latest.js")).unwrap();

        let d_a = capture(&cas, &src_a).unwrap();
        let d_b = capture(&cas, &src_b).unwrap();
        assert_eq!(d_a, d_b, "tree digest must be invariant to mtime and umask");
        assert!(has_all_blobs(&cas, &d_a).unwrap());

        let dst = tmp.path().join("out");
        materialize(&cas, &d_a, &dst, false).unwrap();
        assert_eq!(
            fs::read(dst.join("index.js")).unwrap(),
            b"export const x = 1;\n"
        );
        assert_eq!(
            fs::metadata(dst.join("sub/run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        assert_eq!(
            fs::read_link(dst.join("latest.js")).unwrap(),
            PathBuf::from("index.js")
        );
    }

    #[test]
    fn empty_directory_captures_and_materializes() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();

        let d = capture(&cas, &empty).unwrap();
        let dst = tmp.path().join("restored");
        materialize(&cas, &d, &dst, false).unwrap();
        assert!(dst.is_dir());
    }
}
