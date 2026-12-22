//! Canonical content-addressed **tree artifacts** (directory outputs/inputs).
//!
//! Unlike mutable tool [`SnapshotStore`](crate::SnapshotStore) trees (which preserve
//! nanosecond mtimes for incremental tools like Cargo), a tree artifact is an
//! **immutable build product** (such as `dist/` or multi-file codegen). Its manifest
//! deliberately omits mtimes and normalizes permissions to the executable bit (like Git
//! trees), so two runs emitting identical directory contents always hash to the exact
//! same [`Digest`].

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anneal_cas::Cas;
use anneal_core::Digest;

use crate::verify::{self, DigestDedup};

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
    let (_, count) = parse_header(bytes).ok()?;
    let mut digests = Vec::with_capacity(count.min(bytes.len() / 43));
    visit_manifest(bytes, |_, kind| {
        if let RawTreeKind::File { digest, .. } = kind {
            digests.push(Digest::from_sha256_bytes(*digest));
        }
    })
    .ok()?;
    Some(digests)
}

/// Materialize a CAS tree artifact at `dest`.
///
/// Read-only non-executable files are linked/cloned from the CAS; writable or
/// executable files are written as private copies so CAS blob permissions are never
/// mutated.
pub fn materialize(cas: &Cas, digest: &Digest, dest: &Path, writable: bool) -> io::Result<()> {
    materialize_with_freshness(cas, digest, dest, writable, false)
}

pub fn materialize_with_freshness(
    cas: &Cas,
    digest: &Digest,
    dest: &Path,
    writable: bool,
    fresh_inputs: bool,
) -> io::Result<()> {
    let entries = decode_manifest(cas, digest)?;
    fs::create_dir_all(dest)?;
    for entry in &entries {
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
                if !writable && !*executable && !fresh_inputs {
                    cas.link_into(file_digest, &path)?;
                } else {
                    cas.clone_private_into(file_digest, &path, writable, *executable)?;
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
    let bytes = cas.get(digest)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("tree manifest blob {digest} not present in CAS"),
        )
    })?;
    let (_, count) = parse_header(&bytes)?;
    let mut out = Vec::with_capacity(count.min(bytes.len() / 43));
    visit_manifest(&bytes, |path, kind| {
        if let RawTreeKind::File {
            digest: raw_digest, ..
        } = kind
        {
            let full = prefix.join(path);
            out.push((full, Digest::from_sha256_bytes(*raw_digest)));
        }
    })?;
    Ok(out)
}

/// One non-directory tree entry, as exported into a checkout by
/// `anneal materialize`. Symlinks are classified against the tree itself, so a
/// consumer never needs to consult the destination filesystem to decide
/// whether a link is safe to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leaf {
    File {
        digest: Digest,
        executable: bool,
    },
    /// A relative link whose full resolution (following every link it passes
    /// through, as the kernel would) stays inside the tree root.
    Symlink {
        target: String,
    },
    /// A link that must never be recreated outside the sandbox.
    UnsafeSymlink {
        target: String,
        risk: LinkRisk,
    },
}

/// Why a tree symlink is unsafe to recreate in a checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkRisk {
    /// `/etc/passwd`-style absolute target.
    Absolute,
    /// Resolution leaves the tree root (`../..`, or through another link).
    Escapes,
    /// More than [`MAX_LINK_HOPS`] links on one resolution path (a cycle).
    Loop,
    /// Empty target or embedded NUL.
    Malformed,
}

impl LinkRisk {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkRisk::Absolute => "absolute target",
            LinkRisk::Escapes => "target escapes the tree",
            LinkRisk::Loop => "symlink loop",
            LinkRisk::Malformed => "malformed target",
        }
    }
}

/// The Linux `MAXSYMLINKS` limit, applied per resolution.
pub const MAX_LINK_HOPS: usize = 40;

/// Expand every file and symlink of a tree manifest under `prefix`, in
/// manifest order. Each symlink is classified with [`link_risk`] relative to
/// the tree root (not `prefix`), so a link can never reach a sibling of the
/// tree in the destination checkout.
pub fn leaves_under(cas: &Cas, digest: &Digest, prefix: &Path) -> io::Result<Vec<(PathBuf, Leaf)>> {
    let entries = decode_manifest(cas, digest)?;
    let nodes = link_nodes(&entries);
    let mut out = Vec::with_capacity(entries.len());
    for entry in &entries {
        let leaf = match &entry.kind {
            TreeEntryKind::Dir => continue,
            TreeEntryKind::File { digest, executable } => Leaf::File {
                digest: *digest,
                executable: *executable,
            },
            TreeEntryKind::Symlink(target) => match link_risk(&nodes, &entry.path, target) {
                None => Leaf::Symlink {
                    target: target.clone(),
                },
                Some(risk) => Leaf::UnsafeSymlink {
                    target: target.clone(),
                    risk,
                },
            },
        };
        out.push((prefix.join(&entry.path), leaf));
    }
    Ok(out)
}

/// What a resolution step can find at a tree path.
#[derive(Clone, Copy)]
pub enum LinkNode<'a> {
    File,
    Link(&'a str),
}

/// Index the files and links of a decoded manifest for [`link_risk`].
/// Directories and absent paths are both traversable and need no entry.
pub fn link_nodes(entries: &[TreeEntry]) -> std::collections::HashMap<&Path, LinkNode<'_>> {
    entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            TreeEntryKind::Dir => None,
            TreeEntryKind::File { .. } => Some((entry.path.as_path(), LinkNode::File)),
            TreeEntryKind::Symlink(target) => {
                Some((entry.path.as_path(), LinkNode::Link(target.as_str())))
            }
        })
        .collect()
}

/// Resolve the symlink at `link` (tree-relative) with target `target`
/// physically against `nodes`, following every intermediate and final link
/// the way the kernel would, and report why it is unsafe (or `None`).
///
/// Lexical normalization alone is unsound: `d/up -> ../..` followed by
/// `x -> d/up/..` normalizes to `d` but physically resolves above the root.
/// Here each `..` pops the *resolved* location, so any step above the tree
/// root is [`LinkRisk::Escapes`]. Components missing from the tree are
/// treated lexically (the kernel would stop with `ENOENT`), which can only
/// make the verdict stricter. Traversing a regular file stops resolution
/// (`ENOTDIR`).
pub fn link_risk(
    nodes: &std::collections::HashMap<&Path, LinkNode<'_>>,
    link: &Path,
    target: &str,
) -> Option<LinkRisk> {
    use std::collections::VecDeque;
    fn split(target: &str) -> Result<VecDeque<&str>, LinkRisk> {
        if target.is_empty() || target.contains('\0') {
            return Err(LinkRisk::Malformed);
        }
        if target.starts_with('/') {
            return Err(LinkRisk::Absolute);
        }
        Ok(target.split('/').collect())
    }
    let mut pending = match split(target) {
        Ok(parts) => parts,
        Err(risk) => return Some(risk),
    };
    let mut cur = link.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut hops = 0usize;
    while let Some(part) = pending.pop_front() {
        match part {
            "" | "." => {}
            ".." => {
                if !cur.pop() {
                    return Some(LinkRisk::Escapes);
                }
            }
            name => {
                cur.push(name);
                match nodes.get(cur.as_path()) {
                    Some(LinkNode::Link(next)) => {
                        hops += 1;
                        if hops > MAX_LINK_HOPS {
                            return Some(LinkRisk::Loop);
                        }
                        cur.pop();
                        let mut expanded = match split(next) {
                            Ok(parts) => parts,
                            Err(risk) => return Some(risk),
                        };
                        expanded.extend(pending.drain(..));
                        pending = expanded;
                    }
                    Some(LinkNode::File) if !pending.is_empty() => return None,
                    _ => {}
                }
            }
        }
    }
    None
}

/// Check the content address of the manifest and each distinct file it references.
pub fn has_all_blobs(cas: &Cas, digest: &Digest) -> io::Result<bool> {
    let bytes = match cas.get(digest) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(false),
        Err(e) if anneal_cas::is_corruption(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    let Ok(members) = distinct_members(&bytes) else {
        return Ok(false);
    };
    cas.has_all_verified(&members)
}

/// Strict preflight for challenges and publication. Report the first
/// missing or corrupt member as an error instead of treating it as a miss.
pub fn verify_all_blobs(cas: &Cas, digest: &Digest) -> io::Result<()> {
    let bytes = cas.get(digest)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("tree manifest blob {digest} not present in CAS"),
        )
    })?;
    cas.verify_blobs(&distinct_members(&bytes)?)
}

fn distinct_members(bytes: &[u8]) -> io::Result<Vec<Digest>> {
    let (_, count) = parse_header(bytes)?;
    let mut dedup = DigestDedup::new(count.min(bytes.len() / 43));
    visit_manifest(bytes, |_, kind| {
        if let RawTreeKind::File { digest, .. } = kind {
            dedup.insert(digest);
        }
    })?;
    Ok(dedup.into_vec())
}

fn validate_entry_path(path: &Path) -> io::Result<()> {
    verify::validate_entry_path(path, "tree")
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

enum RawTreeKind<'a> {
    Dir,
    File {
        digest: &'a [u8; 32],
        executable: bool,
    },
    Symlink(&'a [u8]),
}

#[inline]
fn parse_header(bytes: &[u8]) -> io::Result<(Cursor<'_>, usize)> {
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
    if count > (rest.len() / 9) as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid tree entry count",
        ));
    }
    Ok((cur, count as usize))
}

fn visit_manifest<'a>(
    bytes: &'a [u8],
    mut on_entry: impl FnMut(&Path, RawTreeKind<'a>),
) -> io::Result<()> {
    let (mut cur, count) = parse_header(bytes)?;
    let mut paths = Vec::with_capacity(count);

    for _ in 0..count {
        let raw_path = cur.bytes()?;
        let kind = match cur.u8()? {
            0 => RawTreeKind::Dir,
            1 => {
                let executable = match cur.u8()? {
                    0 => false,
                    1 => true,
                    other => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("bad executable flag {other}"),
                        ));
                    }
                };
                let raw: &'a [u8; 32] = cur.take(32)?.try_into().unwrap();
                RawTreeKind::File {
                    digest: raw,
                    executable,
                }
            }
            2 => RawTreeKind::Symlink(cur.bytes()?),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad tree entry tag {other}"),
                ));
            }
        };
        let is_dir = matches!(kind, RawTreeKind::Dir);
        let name = String::from_utf8_lossy(raw_path);
        let path = Path::new(name.as_ref());
        verify::validate_entry_path(path, "tree")?;
        on_entry(path, kind);
        paths.push((name, is_dir));
    }
    verify::validate_paths(&paths, "tree")?;
    if cur.pos != cur.bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in tree manifest",
        ));
    }
    Ok(())
}

fn decode(bytes: &[u8]) -> io::Result<Vec<TreeEntry>> {
    let (_, count) = parse_header(bytes)?;
    let mut entries = Vec::with_capacity(count);
    visit_manifest(bytes, |path, kind| {
        let path = path.to_owned();
        let kind = match kind {
            RawTreeKind::Dir => TreeEntryKind::Dir,
            RawTreeKind::File { digest, executable } => TreeEntryKind::File {
                digest: Digest::from_sha256_bytes(*digest),
                executable,
            },
            RawTreeKind::Symlink(target) => {
                TreeEntryKind::Symlink(String::from_utf8_lossy(target).into_owned())
            }
        };
        entries.push(TreeEntry { path, kind });
    })?;
    Ok(entries)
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

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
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
    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = usize::try_from(self.u64()?)
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated tree manifest"))?;
        self.take(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs::{OpenOptions, Permissions};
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

    fn blob_path(cas_root: &Path, digest: &Digest) -> PathBuf {
        let hex = digest.to_hex();
        cas_root.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    #[test]
    fn decode_enforces_path_duplicate_and_symlink_parent_integrity() {
        let d = Digest::of(b"payload");
        let file = |p: &str| TreeEntry {
            path: PathBuf::from(p),
            kind: TreeEntryKind::File {
                digest: d,
                executable: false,
            },
        };
        let dir = |p: &str| TreeEntry {
            path: PathBuf::from(p),
            kind: TreeEntryKind::Dir,
        };
        let sym = |p: &str| TreeEntry {
            path: PathBuf::from(p),
            kind: TreeEntryKind::Symlink("target".to_owned()),
        };

        // Sorted manifest with sibling prefix ("a" symlink + "a-b" file) is valid.
        let valid_sibling = encode(&[sym("a"), file("a-b")]);
        assert_eq!(decode(&valid_sibling).unwrap().len(), 2);
        assert_eq!(referenced_blobs(&valid_sibling), Some(vec![d]));

        // Unsorted valid manifest succeeds via fallback.
        let unsorted = encode(&[file("z"), file("a/b"), dir("a")]);
        assert_eq!(decode(&unsorted).unwrap().len(), 3);

        // Non-canonical duplicate paths are rejected.
        for dup in ["a//b", "a/./b", "a/b/"] {
            let bytes = encode(&[file("a/b"), file(dup)]);
            let err = decode(&bytes).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("duplicate tree path"), "{err}");
            assert!(referenced_blobs(&bytes).is_none());
        }

        // Symlink-parent traversal attempts: sorted, out-of-order, prefix-interleaved, non-canonical.
        let symlink_attacks = [
            vec![sym("a"), file("a/escape")],
            vec![file("a/escape"), sym("a")],
            vec![sym("a"), file("a-b"), file("a/escape")],
            vec![sym("a"), file("a//escape")],
            vec![file("a"), file("a/sub/escape")],
        ];
        for entries in symlink_attacks {
            let bytes = encode(&entries);
            let err = decode(&bytes).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                err.to_string().contains("non-directory tree parent"),
                "{err}"
            );
            assert!(referenced_blobs(&bytes).is_none());
        }

        // Invalid path components are rejected.
        for bad in ["", "/etc/passwd", ".", "./a", "..", "a/../b"] {
            let bytes = encode(&[file(bad)]);
            assert_eq!(
                decode(&bytes).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(referenced_blobs(&bytes).is_none());
        }

        // Trailing bytes are rejected.
        let mut trailing = encode(&[file("a")]);
        trailing.push(0);
        let err = decode(&trailing).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("trailing bytes"), "{err}");
        assert!(referenced_blobs(&trailing).is_none());
    }

    #[test]
    fn has_all_blobs_verifies_every_distinct_blob_without_memoization() {
        let tmp = tempfile::tempdir().unwrap();
        let cas_root = tmp.path().join("cas");
        let cas = Cas::open(&cas_root).unwrap();

        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        // 160 distinct blobs (above PARALLEL_MIN_BLOBS) + 20 duplicate copies of blob 0.
        let mut digests = Vec::new();
        for i in 0..160u32 {
            let payload = format!("distinct-tree-payload-{i:04}");
            fs::write(src.join(format!("f_{i:04}.txt")), &payload).unwrap();
            digests.push(Digest::of(payload.as_bytes()));
        }
        for i in 0..20u32 {
            fs::write(
                src.join(format!("dup_{i:04}.txt")),
                "distinct-tree-payload-0000",
            )
            .unwrap();
        }

        let tree_digest = capture(&cas, &src).unwrap();
        assert!(has_all_blobs(&cas, &tree_digest).unwrap());

        // Corrupt the last distinct blob: immediate re-check must detect it (no memoization).
        let last = *digests.last().unwrap();
        let last_path = blob_path(&cas_root, &last);
        let orig_bytes = fs::read(&last_path).unwrap();
        fs::write(&last_path, b"corrupted").unwrap();
        assert!(!has_all_blobs(&cas, &tree_digest).unwrap());

        // Restore valid content: immediate re-check succeeds again.
        fs::write(&last_path, &orig_bytes).unwrap();
        assert!(has_all_blobs(&cas, &tree_digest).unwrap());

        // Corrupt the heavily-duplicated blob 0: must be detected.
        let shared_path = blob_path(&cas_root, &digests[0]);
        fs::write(&shared_path, b"bad-shared").unwrap();
        assert!(!has_all_blobs(&cas, &tree_digest).unwrap());
    }

    #[test]
    fn has_all_blobs_preserves_deterministic_lowest_index_error_order() {
        let tmp = tempfile::tempdir().unwrap();
        let cas_root = tmp.path().join("cas");
        let cas = Cas::open(&cas_root).unwrap();

        let mut entries = Vec::new();
        let mut digests = Vec::new();
        for i in 0..160u32 {
            let payload = format!("order-payload-{i:04}");
            let d = cas.put(payload.as_bytes()).unwrap();
            digests.push(d);
            entries.push(TreeEntry {
                path: PathBuf::from(format!("f_{i:04}")),
                kind: TreeEntryKind::File {
                    digest: d,
                    executable: false,
                },
            });
        }
        let tree_digest = store_manifest(&cas, entries).unwrap();
        assert!(has_all_blobs(&cas, &tree_digest).unwrap());

        let early = digests[3];
        let late = digests[140];
        let early_path = blob_path(&cas_root, &early);
        let late_path = blob_path(&cas_root, &late);
        let early_bytes = fs::read(&early_path).unwrap();
        let late_bytes = fs::read(&late_path).unwrap();

        // Case A: early is missing (Ok(false)), late is symlink-tampered (Err(InvalidData)).
        // Lowest index wins -> must deterministically return Ok(false).
        fs::remove_file(&early_path).unwrap();
        fs::remove_file(&late_path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &late_path).unwrap();
        for _ in 0..10 {
            assert!(!has_all_blobs(&cas, &tree_digest).unwrap());
        }

        // Case B: early is symlink-tampered (Err(InvalidData)), late is missing (Ok(false)).
        // Lowest index wins -> must deterministically return Err(InvalidData).
        fs::remove_file(&late_path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &early_path).unwrap();
        for _ in 0..10 {
            let err = has_all_blobs(&cas, &tree_digest).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }

        // Restore both blobs and confirm clean hit again.
        fs::remove_file(&early_path).unwrap();
        fs::write(&early_path, &early_bytes).unwrap();
        fs::write(&late_path, &late_bytes).unwrap();
        assert!(has_all_blobs(&cas, &tree_digest).unwrap());
    }

    fn link_tree(links: &[(&str, &str)], files: &[&str]) -> Vec<TreeEntry> {
        let mut entries: Vec<TreeEntry> = files
            .iter()
            .map(|p| TreeEntry {
                path: PathBuf::from(p),
                kind: TreeEntryKind::File {
                    digest: Digest::of(p.as_bytes()),
                    executable: false,
                },
            })
            .collect();
        entries.extend(links.iter().map(|(p, t)| TreeEntry {
            path: PathBuf::from(p),
            kind: TreeEntryKind::Symlink((*t).to_owned()),
        }));
        entries
    }

    fn risk_of(entries: &[TreeEntry], link: &str) -> Option<LinkRisk> {
        let nodes = link_nodes(entries);
        let target = match &entries
            .iter()
            .find(|e| e.path == Path::new(link))
            .unwrap()
            .kind
        {
            TreeEntryKind::Symlink(t) => t.clone(),
            _ => unreachable!(),
        };
        link_risk(&nodes, Path::new(link), &target)
    }

    #[test]
    fn outcome_fidelity_link_risk_follows_links_physically() {
        let entries = link_tree(
            &[
                // commander.js fixtures: file link and a two-hop chain.
                ("fixtures/pmlink", "./pm"),
                ("fixtures/other-dir/pm", "../pm"),
                ("fixtures/another-dir/pm", "../other-dir/pm"),
                // serde-style crate links to the repository root.
                ("serde/LICENSE-MIT", "../LICENSE-MIT"),
                ("crates/a/docs", "../../docs"),
                ("dangling", "missing/file"),
                ("d/e/up", "../.."),
                ("root", "."),
                // Unsafe forms.
                ("abs", "/etc/passwd"),
                ("esc", "../outside"),
                ("deep/esc", "../../x"),
                // Lexically `d`, physically the parent of the root.
                ("trick", "d/e/up/.."),
                ("via_abs", "abs/x"),
                ("loop_a", "loop_b"),
                ("loop_b", "loop_a"),
                ("self", "self"),
                ("empty", ""),
                ("nul", "a\0b"),
                ("through_file", "LICENSE-MIT/../../x"),
            ],
            &["fixtures/pm", "LICENSE-MIT", "docs/index.md"],
        );
        for ok in [
            "fixtures/pmlink",
            "fixtures/other-dir/pm",
            "fixtures/another-dir/pm",
            "serde/LICENSE-MIT",
            "crates/a/docs",
            "dangling",
            "d/e/up",
            "root",
            "through_file",
        ] {
            assert_eq!(risk_of(&entries, ok), None, "{ok}");
        }
        for (bad, risk) in [
            ("abs", LinkRisk::Absolute),
            ("esc", LinkRisk::Escapes),
            ("deep/esc", LinkRisk::Escapes),
            ("trick", LinkRisk::Escapes),
            ("via_abs", LinkRisk::Absolute),
            ("loop_a", LinkRisk::Loop),
            ("self", LinkRisk::Loop),
            ("empty", LinkRisk::Malformed),
            ("nul", LinkRisk::Malformed),
        ] {
            assert_eq!(risk_of(&entries, bad), Some(risk), "{bad}");
        }
    }

    #[test]
    fn outcome_fidelity_leaves_under_keeps_modes_and_classifies_links() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::create_dir_all(src.join("fixtures/other-dir")).unwrap();
        fs::write(src.join("bin/tool"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("bin/tool"), Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("fixtures/pm"), "pm").unwrap();
        std::os::unix::fs::symlink("./pm", src.join("fixtures/pmlink")).unwrap();
        std::os::unix::fs::symlink("../pm", src.join("fixtures/other-dir/pm")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", src.join("hosts")).unwrap();
        let digest = capture(&cas, &src).unwrap();
        let leaves: BTreeMap<_, _> = leaves_under(&cas, &digest, Path::new("out"))
            .unwrap()
            .into_iter()
            .collect();
        assert!(matches!(
            leaves[Path::new("out/bin/tool")],
            Leaf::File {
                executable: true,
                ..
            }
        ));
        assert!(matches!(
            leaves[Path::new("out/fixtures/pm")],
            Leaf::File {
                executable: false,
                ..
            }
        ));
        assert_eq!(
            leaves[Path::new("out/fixtures/pmlink")],
            Leaf::Symlink {
                target: "./pm".into()
            }
        );
        assert_eq!(
            leaves[Path::new("out/fixtures/other-dir/pm")],
            Leaf::Symlink {
                target: "../pm".into()
            }
        );
        assert_eq!(
            leaves[Path::new("out/hosts")],
            Leaf::UnsafeSymlink {
                target: "/etc/hosts".into(),
                risk: LinkRisk::Absolute
            }
        );
        // Directories are implied by their children and never listed.
        assert_eq!(leaves.len(), 5);
    }
}
