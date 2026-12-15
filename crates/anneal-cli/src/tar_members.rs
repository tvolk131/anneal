//! Streaming inspection of decompressed `.tar` archives without extraction.
//!
//! Lists regular files, directories, and symlinks as canonical
//! [`TreeEntry`](anneal_snapshot::tree::TreeEntry) records paired with their byte
//! sizes, streaming file contents directly through [`DigestHasher`]. Designed for
//! untrusted or build-produced tarballs (`tar_pkg`, OCI outer `.oci.tar`, etc.):
//! raw-mode iteration enforces strict entry, metadata, and stream-byte caps
//! before `tar` can buffer extension headers or sparse maps in memory.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use anneal_core::{Digest, DigestHasher};
use anneal_snapshot::tree::{TreeEntry, TreeEntryKind};
use tar::{Archive, EntryType};

const TAR_BLOCK_SIZE: u64 = 512;
const MAX_ENTRIES: usize = 100_000;
const MAX_METADATA_BYTES: u64 = 64 * 1024;
const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_STREAM_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Limits {
    max_entries: usize,
    max_metadata_bytes: u64,
    max_entry_bytes: u64,
    max_stream_bytes: u64,
}

const DEFAULT_LIMITS: Limits = Limits {
    max_entries: MAX_ENTRIES,
    max_metadata_bytes: MAX_METADATA_BYTES,
    max_entry_bytes: MAX_ENTRY_BYTES,
    max_stream_bytes: MAX_STREAM_BYTES,
};

#[derive(Default)]
struct Extensions {
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    size: Option<u64>,
    pax: bool,
}

impl Extensions {
    // Use raw entries so the archive library cannot buffer an unbounded
    // extension or sparse map before we have checked its declared size.
    fn read(
        &mut self,
        kind: EntryType,
        reader: &mut impl Read,
        len: u64,
        limit: u64,
    ) -> Result<(), String> {
        if len > limit {
            return Err("oversized tar extension".into());
        }
        let mut data = vec![0; len as usize];
        reader.read_exact(&mut data).map_err(|e| e.to_string())?;
        let set = |slot: &mut Option<Vec<u8>>, bytes: &[u8]| -> Result<(), String> {
            if slot.is_some() {
                return Err("ambiguous tar extension".into());
            }
            *slot = Some(bytes.to_owned());
            Ok(())
        };
        match kind {
            EntryType::GNULongName => set(&mut self.path, data.strip_suffix(&[0]).unwrap_or(&data)),
            EntryType::GNULongLink => set(&mut self.link, data.strip_suffix(&[0]).unwrap_or(&data)),
            EntryType::XHeader => {
                if self.pax
                    || !data.ends_with(b"\n")
                    || data.starts_with(b"\n")
                    || data.windows(2).any(|b| b == b"\n\n")
                {
                    return Err("invalid PAX extension".into());
                }
                self.pax = true;
                for field in tar::PaxExtensions::new(&data) {
                    let field = field.map_err(|e| e.to_string())?;
                    let value = field.value_bytes();
                    match field.key_bytes() {
                        b"path" => set(&mut self.path, value)?,
                        b"linkpath" => set(&mut self.link, value)?,
                        b"size" => {
                            self.size = Some(
                                field
                                    .value()
                                    .ok()
                                    .and_then(|s| s.parse().ok())
                                    .ok_or("invalid PAX size")?,
                            )
                        }
                        key if key.starts_with(b"GNU.sparse.") => {
                            return Err("unsupported sparse tar member".into())
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            _ => unreachable!(),
        }
    }
}

fn member_path(bytes: &[u8], directory: bool) -> Result<PathBuf, String> {
    let name = std::str::from_utf8(bytes).map_err(|_| "non-UTF-8 tar path")?;
    if directory && matches!(name, "." | "./") {
        return Ok(PathBuf::new());
    }
    let name = name.trim_start_matches("./");
    let name = if directory {
        name.strip_suffix('/').unwrap_or(name)
    } else {
        name
    };
    if name.len() > 4096
        || name.contains(['\0', '\\'])
        || name.as_bytes().get(1) == Some(&b':')
        || name.split('/').count() > 128
        || name.split('/').any(|s| matches!(s, "" | "." | ".."))
    {
        return Err(format!("invalid tar path {name:?}"));
    }
    Ok(name.into())
}

pub fn inspect(reader: impl Read) -> Result<Vec<(TreeEntry, u64)>, String> {
    inspect_with_limits(reader, DEFAULT_LIMITS)
}

fn inspect_with_limits(reader: impl Read, limits: Limits) -> Result<Vec<(TreeEntry, u64)>, String> {
    let cap = limits.max_stream_bytes + 1;
    let mut archive = Archive::new(reader.take(cap));
    let mut members = BTreeMap::new();
    let mut parents = HashSet::new();
    let mut pending = None;
    let mut end = 0;
    for entry in archive.entries().map_err(|e| e.to_string())?.raw(true) {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        if size > limits.max_entry_bytes {
            return Err("oversized tar member".into());
        }
        end = entry.raw_file_position() + size.next_multiple_of(TAR_BLOCK_SIZE);
        if end > limits.max_stream_bytes {
            return Err("tar stream exceeds inspection limit".into());
        }
        if matches!(
            kind,
            EntryType::GNULongName | EntryType::GNULongLink | EntryType::XHeader
        ) {
            pending.get_or_insert_with(Extensions::default).read(
                kind,
                &mut entry,
                size,
                limits.max_metadata_bytes,
            )?;
            continue;
        }
        let extension = pending.take().unwrap_or_default();
        if extension.size.is_some_and(|n| n != size)
            || (!kind.is_file() && size != 0)
            || (!kind.is_symlink() && extension.link.is_some())
        {
            return Err("tar header disagrees with member size or kind".into());
        }
        let path = member_path(
            extension
                .path
                .as_deref()
                .unwrap_or(&entry.header().path_bytes()),
            kind.is_dir(),
        )?;
        if members.len() >= limits.max_entries {
            return Err("too many tar members".into());
        }
        if members.contains_key(&path) || (!kind.is_dir() && parents.contains(&path)) {
            return Err(format!("conflicting tar member {path:?}"));
        }
        for ancestor in path.ancestors().skip(1) {
            if members
                .get(ancestor)
                .is_some_and(|(kind, _)| !matches!(kind, TreeEntryKind::Dir))
            {
                return Err(format!("non-directory tar parent {ancestor:?}"));
            }
            parents.insert(ancestor.to_owned());
            if parents.len() > limits.max_entries {
                return Err("too many tar directories".into());
            }
        }
        let parsed = match kind {
            EntryType::Regular => {
                let mode = entry.header().mode().map_err(|e| e.to_string())?;
                TreeEntryKind::File {
                    digest: hash_entry_stream(&mut entry, size)?,
                    executable: mode & 0o111 != 0,
                }
            }
            EntryType::Directory => TreeEntryKind::Dir,
            EntryType::Symlink => {
                let raw = extension
                    .link
                    .map(std::borrow::Cow::Owned)
                    .or_else(|| entry.header().link_name_bytes())
                    .ok_or("missing tar symlink target")?;
                let target =
                    std::str::from_utf8(&raw).map_err(|_| "non-UTF-8 tar symlink target")?;
                if target.is_empty() || target.contains('\0') {
                    return Err("invalid tar symlink target".into());
                }
                TreeEntryKind::Symlink(target.to_owned())
            }
            _ => return Err(format!("unsupported tar member type {kind:?}")),
        };
        members.insert(path, (parsed, size));
    }
    if pending.is_some() {
        return Err("tar extension without a following member".into());
    }
    // tar stops at the first zero block. Drain through the gzip trailer so
    // decompression errors and truncated end markers cannot look successful.
    let mut tail = archive.into_inner();
    if cap - tail.limit() != end + TAR_BLOCK_SIZE {
        return Err("missing tar end marker".into());
    }
    let mut buf = [0; 8192];
    loop {
        let n = tail.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Err("unexpected data after tar end marker".into());
        }
    }
    let total = cap - tail.limit();
    if tail.limit() == 0
        || total < end + 2 * TAR_BLOCK_SIZE
        || !total.is_multiple_of(TAR_BLOCK_SIZE)
    {
        return Err("oversized or truncated tar stream".into());
    }
    members.remove(Path::new(""));
    Ok(members
        .into_iter()
        .map(|(path, (kind, n))| (TreeEntry { path, kind }, n))
        .collect())
}

fn hash_entry_stream(entry: &mut impl Read, expected_size: u64) -> Result<Digest, String> {
    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 32 * 1024];
    let mut total = 0u64;
    loop {
        let n = entry
            .read(&mut buf)
            .map_err(|e| format!("reading tar member payload: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| "tar member payload size overflow".to_owned())?;
    }
    if total != expected_size {
        return Err(format!(
            "truncated tar member payload: read {total} bytes, expected {expected_size}"
        ));
    }
    Ok(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use tar::{Builder, Header};

    fn raw_ustar_header(
        name: &[u8],
        entry_type: EntryType,
        mode: u32,
        size: u64,
        linkname: &[u8],
    ) -> Header {
        let mut h = Header::new_ustar();
        assert!(name.len() <= 100);
        assert!(linkname.len() <= 100);
        h.as_mut_bytes()[..name.len()].copy_from_slice(name);
        h.set_mode(mode);
        h.set_size(size);
        h.set_entry_type(entry_type);
        h.as_mut_bytes()[157..157 + linkname.len()].copy_from_slice(linkname);
        h.set_cksum();
        h
    }

    fn raw_gnu_header(
        name: &[u8],
        entry_type: EntryType,
        mode: u32,
        size: u64,
        linkname: &[u8],
    ) -> Header {
        let mut h = Header::new_gnu();
        assert!(name.len() <= 100);
        assert!(linkname.len() <= 100);
        h.as_mut_bytes()[..name.len()].copy_from_slice(name);
        h.set_mode(mode);
        h.set_size(size);
        h.set_entry_type(entry_type);
        h.as_mut_bytes()[157..157 + linkname.len()].copy_from_slice(linkname);
        h.set_cksum();
        h
    }

    fn single_raw_entry(
        name: &[u8],
        entry_type: EntryType,
        mode: u32,
        data: &[u8],
        linkname: &[u8],
    ) -> Vec<u8> {
        let mut b = Builder::new(Vec::new());
        let h = raw_ustar_header(name, entry_type, mode, data.len() as u64, linkname);
        b.append(&h, data).unwrap();
        b.into_inner().unwrap()
    }

    #[test]
    fn inspects_files_dirs_symlinks_exec_dot_slash_and_oci_layout() {
        let mut b = Builder::new(Vec::new());
        let blob_hex = "a".repeat(64);
        let blob_path = format!("blobs/sha256/{blob_hex}");

        // Root dir `./` is skipped; `./` prefixes on members are stripped.
        b.append(
            &raw_ustar_header(b"./", EntryType::Directory, 0o755, 0, b""),
            io::empty(),
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"./bin/", EntryType::Directory, 0o755, 0, b""),
            io::empty(),
        )
        .unwrap();
        let script = b"#!/bin/sh\necho ok\n";
        b.append(
            &raw_ustar_header(
                b"./bin/run.sh",
                EntryType::Regular,
                0o755,
                script.len() as u64,
                b"",
            ),
            &script[..],
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"./bin/latest", EntryType::Symlink, 0o777, 0, b"run.sh"),
            io::empty(),
        )
        .unwrap();
        let readme = b"hello tar\n";
        b.append(
            &raw_ustar_header(
                b"README.md",
                EntryType::Regular,
                0o644,
                readme.len() as u64,
                b"",
            ),
            &readme[..],
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"empty.txt", EntryType::Regular, 0o600, 0, b""),
            io::empty(),
        )
        .unwrap();

        // OCI outer tar structure.
        b.append(
            &raw_ustar_header(b"blobs/", EntryType::Directory, 0o755, 0, b""),
            io::empty(),
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"blobs/sha256/", EntryType::Directory, 0o755, 0, b""),
            io::empty(),
        )
        .unwrap();
        let blob_data = b"{\"schemaVersion\":2}";
        b.append(
            &raw_ustar_header(
                blob_path.as_bytes(),
                EntryType::Regular,
                0o644,
                blob_data.len() as u64,
                b"",
            ),
            &blob_data[..],
        )
        .unwrap();
        let layout = b"{\"imageLayoutVersion\":\"1.0.0\"}";
        b.append(
            &raw_ustar_header(
                b"oci-layout",
                EntryType::Regular,
                0o644,
                layout.len() as u64,
                b"",
            ),
            &layout[..],
        )
        .unwrap();

        let tar_bytes = b.into_inner().unwrap();
        let entries = inspect(&tar_bytes[..]).unwrap();

        assert_eq!(
            entries,
            vec![
                (
                    TreeEntry {
                        path: PathBuf::from("README.md"),
                        kind: TreeEntryKind::File {
                            digest: Digest::of(readme),
                            executable: false,
                        },
                    },
                    readme.len() as u64,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from("bin"),
                        kind: TreeEntryKind::Dir,
                    },
                    0,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from("bin/latest"),
                        kind: TreeEntryKind::Symlink("run.sh".to_owned()),
                    },
                    0,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from("bin/run.sh"),
                        kind: TreeEntryKind::File {
                            digest: Digest::of(script),
                            executable: true,
                        },
                    },
                    script.len() as u64,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from("blobs"),
                        kind: TreeEntryKind::Dir,
                    },
                    0,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from("blobs/sha256"),
                        kind: TreeEntryKind::Dir,
                    },
                    0,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from(&blob_path),
                        kind: TreeEntryKind::File {
                            digest: Digest::of(blob_data),
                            executable: false,
                        },
                    },
                    blob_data.len() as u64,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from("empty.txt"),
                        kind: TreeEntryKind::File {
                            digest: Digest::of(b""),
                            executable: false,
                        },
                    },
                    0,
                ),
                (
                    TreeEntry {
                        path: PathBuf::from("oci-layout"),
                        kind: TreeEntryKind::File {
                            digest: Digest::of(layout),
                            executable: false,
                        },
                    },
                    layout.len() as u64,
                ),
            ]
        );
    }

    #[test]
    fn supports_pax_and_gnu_long_names_and_links() {
        let mut b = Builder::new(Vec::new());

        // PAX extended header with >100-byte path and benign extra metadata.
        let pax_path = format!("pax/{}/file.txt", "d".repeat(110));
        let pax_body = b"pax-payload";
        b.append_pax_extensions([
            ("path", pax_path.as_bytes()),
            ("mtime", &b"1700000000.123"[..]),
            ("LIBARCHIVE.xattr.user.tag", &b"ok"[..]),
        ])
        .unwrap();
        b.append(
            &raw_ustar_header(
                b"truncated",
                EntryType::Regular,
                0o644,
                pax_body.len() as u64,
                b"",
            ),
            &pax_body[..],
        )
        .unwrap();

        // PAX symlink with >100-byte linkpath.
        let pax_target = format!("../{}/target", "t".repeat(110));
        b.append_pax_extensions([("linkpath", pax_target.as_bytes())])
            .unwrap();
        b.append(
            &raw_ustar_header(b"pax-link", EntryType::Symlink, 0o777, 0, b"short"),
            io::empty(),
        )
        .unwrap();

        // GNU LongName (`L`) + GNU LongLink (`K`).
        let gnu_path = format!("gnu/{}/link", "g".repeat(110));
        let gnu_target = format!("targets/{}/dest", "k".repeat(110));
        let mut gnu_path_nul = gnu_path.as_bytes().to_vec();
        gnu_path_nul.push(0);
        let mut gnu_target_nul = gnu_target.as_bytes().to_vec();
        gnu_target_nul.push(0);
        b.append(
            &raw_gnu_header(
                b"././@LongLink",
                EntryType::GNULongName,
                0o644,
                gnu_path_nul.len() as u64,
                b"",
            ),
            &gnu_path_nul[..],
        )
        .unwrap();
        b.append(
            &raw_gnu_header(
                b"././@LongLink",
                EntryType::GNULongLink,
                0o644,
                gnu_target_nul.len() as u64,
                b"",
            ),
            &gnu_target_nul[..],
        )
        .unwrap();
        b.append(
            &raw_gnu_header(b"short", EntryType::Symlink, 0o777, 0, b"short"),
            io::empty(),
        )
        .unwrap();

        let tar_bytes = b.into_inner().unwrap();
        let entries = inspect(&tar_bytes[..]).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0.path, Path::new(&gnu_path));
        assert_eq!(entries[0].0.kind, TreeEntryKind::Symlink(gnu_target));
        assert_eq!(entries[2].0.path, Path::new("pax-link"));
        assert_eq!(entries[2].0.kind, TreeEntryKind::Symlink(pax_target));
        assert_eq!(entries[1].0.path, Path::new(&pax_path));
        assert_eq!(
            entries[1].0.kind,
            TreeEntryKind::File {
                digest: Digest::of(pax_body),
                executable: false,
            }
        );
        assert_eq!(entries[1].1, pax_body.len() as u64);
    }

    #[test]
    fn rejects_unsafe_member_paths() {
        let unsafe_cases: &[(&[u8], EntryType)] = &[
            (&b"/etc/passwd"[..], EntryType::Regular),
            (&b"../escape"[..], EntryType::Regular),
            (&b"./../escape"[..], EntryType::Regular),
            (&b"a/../b"[..], EntryType::Regular),
            (&b"a/./b"[..], EntryType::Regular),
            (&b"a//b"[..], EntryType::Regular),
            (&b"a\\b"[..], EntryType::Regular),
            (&b"C:/evil"[..], EntryType::Regular),
            (&b"./C:/evil"[..], EntryType::Regular),
            (&b"file/"[..], EntryType::Regular),
            (&b"dir//"[..], EntryType::Directory),
            (&b"."[..], EntryType::Regular),
            (&b"./"[..], EntryType::Regular),
            (&b""[..], EntryType::Regular),
            (&b"bad/\xff.txt"[..], EntryType::Regular),
        ];
        for &(name, ty) in unsafe_cases {
            let tar_bytes = single_raw_entry(name, ty, 0o644, b"", b"");
            assert!(
                inspect(&tar_bytes[..]).is_err(),
                "expected error for unsafe path {:?}",
                String::from_utf8_lossy(name)
            );
        }

        // Embedded NUL via PAX path.
        let mut b = Builder::new(Vec::new());
        b.append_pax_extensions([("path", &b"a\0b"[..])]).unwrap();
        b.append(
            &raw_ustar_header(b"safe", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());
    }

    #[test]
    fn rejects_duplicates_and_path_conflicts() {
        // Normalized duplicate (`./a.txt` and `a.txt`).
        let mut b = Builder::new(Vec::new());
        b.append(
            &raw_ustar_header(b"./a.txt", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"a.txt", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        // Symlink ancestor followed by child path.
        let mut b = Builder::new(Vec::new());
        b.append(
            &raw_ustar_header(b"a", EntryType::Symlink, 0o777, 0, b"other"),
            io::empty(),
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"a/b", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        // Child path followed by file at ancestor path.
        let mut b = Builder::new(Vec::new());
        b.append(
            &raw_ustar_header(b"a/b", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"a", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        // Duplicate root dir (`./` and `.`).
        let mut b = Builder::new(Vec::new());
        b.append(
            &raw_ustar_header(b"./", EntryType::Directory, 0o755, 0, b""),
            io::empty(),
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b".", EntryType::Directory, 0o755, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        // Child path followed by explicit parent dir IS valid.
        let mut b = Builder::new(Vec::new());
        b.append(
            &raw_ustar_header(b"a/b", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"a/", EntryType::Directory, 0o755, 0, b""),
            io::empty(),
        )
        .unwrap();
        let entries = inspect(&b.into_inner().unwrap()[..]).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0.path, Path::new("a"));
        assert_eq!(entries[1].0.path, Path::new("a/b"));
    }

    #[test]
    fn rejects_unsupported_entry_types() {
        for &(ty, link) in &[
            (EntryType::Link, &b"target"[..]),
            (EntryType::Fifo, &b""[..]),
            (EntryType::Char, &b""[..]),
            (EntryType::Block, &b""[..]),
            (EntryType::Continuous, &b""[..]),
            (EntryType::XGlobalHeader, &b""[..]),
        ] {
            let tar_bytes = single_raw_entry(b"item", ty, 0o644, b"", link);
            assert!(
                inspect(&tar_bytes[..]).is_err(),
                "expected error for entry type {ty:?}"
            );
        }

        // GNU sparse header rejected before sparse-map parsing.
        let mut b = Builder::new(Vec::new());
        b.append(
            &raw_gnu_header(b"sparse", EntryType::GNUSparse, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        // PAX sparse marker rejected.
        let mut b = Builder::new(Vec::new());
        b.append_pax_extensions([("GNU.sparse.major", &b"1"[..])])
            .unwrap();
        b.append(
            &raw_ustar_header(b"sparse", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());
    }

    #[test]
    fn rejects_malformed_and_truncated_streams() {
        // Empty stream is invalid; two zero blocks is a valid empty tar.
        assert!(inspect(io::empty()).is_err());
        assert!(inspect(&[0u8; 512][..]).is_err());
        assert_eq!(inspect(&[0u8; 1024][..]).unwrap(), vec![]);

        let valid = single_raw_entry(b"hello.txt", EntryType::Regular, 0o644, b"hello", b"");
        assert_eq!(inspect(&valid[..]).unwrap().len(), 1);

        // Truncated header, payload, padding, and missing EOF zero blocks.
        assert!(inspect(&valid[..100]).is_err());
        assert!(inspect(&valid[..515]).is_err());
        assert!(inspect(&valid[..700]).is_err());
        assert!(inspect(&valid[..1024]).is_err());
        assert!(inspect(&valid[..1536]).is_err());

        // Non-zero byte in EOF trailer.
        let mut bad_trailer = valid.clone();
        bad_trailer[1536] = 1;
        assert!(inspect(&bad_trailer[..]).is_err());

        // Corrupt header checksum.
        let mut bad_cksum = valid.clone();
        bad_cksum[0] ^= 0xff;
        assert!(inspect(&bad_cksum[..]).is_err());

        // Malformed PAX record syntax and PAX size mismatch.
        let mut b = Builder::new(Vec::new());
        let bad_pax = b"99 path=a\n";
        b.append(
            &raw_ustar_header(
                b"PaxHeader/a",
                EntryType::XHeader,
                0o644,
                bad_pax.len() as u64,
                b"",
            ),
            &bad_pax[..],
        )
        .unwrap();
        b.append(
            &raw_ustar_header(b"a", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        let mut b = Builder::new(Vec::new());
        b.append_pax_extensions([("size", &b"10"[..])]).unwrap();
        b.append(
            &raw_ustar_header(b"a", EntryType::Regular, 0o644, 0, b""),
            io::empty(),
        )
        .unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        // Dangling PAX header with no following member.
        let mut b = Builder::new(Vec::new());
        b.append_pax_extensions([("path", &b"orphan"[..])]).unwrap();
        assert!(inspect(&b.into_inner().unwrap()[..]).is_err());

        // Non-zero size on directory or symlink, and symlink with empty target.
        let dir_with_data = single_raw_entry(b"d/", EntryType::Directory, 0o755, b"abc", b"");
        assert!(inspect(&dir_with_data[..]).is_err());
        let link_with_data = single_raw_entry(b"l", EntryType::Symlink, 0o777, b"abc", b"t");
        assert!(inspect(&link_with_data[..]).is_err());
        let empty_link = single_raw_entry(b"l", EntryType::Symlink, 0o777, b"", b"");
        assert!(inspect(&empty_link[..]).is_err());
    }

    #[test]
    fn enforces_entry_metadata_and_stream_byte_caps() {
        // Entry count cap.
        let mut b = Builder::new(Vec::new());
        for name in [b"a", b"b", b"c"] {
            b.append(
                &raw_ustar_header(name, EntryType::Regular, 0o644, 0, b""),
                io::empty(),
            )
            .unwrap();
        }
        let three = b.into_inner().unwrap();
        let entry_cap = Limits {
            max_entries: 2,
            ..DEFAULT_LIMITS
        };
        assert!(inspect_with_limits(&three[..], entry_cap).is_err());

        // Per-entry payload cap.
        let big_file = single_raw_entry(b"f", EntryType::Regular, 0o644, &[b'x'; 32], b"");
        let file_cap = Limits {
            max_entry_bytes: 16,
            ..DEFAULT_LIMITS
        };
        assert!(inspect_with_limits(&big_file[..], file_cap).is_err());

        // Metadata cap rejects huge declared PAX/LongName size before allocation.
        let mut fake_huge_meta = Vec::new();
        let h = raw_gnu_header(
            b"././@LongLink",
            EntryType::GNULongName,
            0o644,
            1024 * 1024 * 1024,
            b"",
        );
        fake_huge_meta.extend_from_slice(h.as_bytes());
        assert!(inspect(&fake_huge_meta[..]).is_err());

        // Stream cap includes headers, 512-byte padding, and trailing zero blocks.
        let small = single_raw_entry(b"a", EntryType::Regular, 0o644, b"x", b"");
        assert_eq!(small.len(), 2048);
        let exact_cap = Limits {
            max_stream_bytes: 2048,
            ..DEFAULT_LIMITS
        };
        assert!(inspect_with_limits(&small[..], exact_cap).is_ok());

        let mut padded_extra = small;
        padded_extra.extend_from_slice(&[0u8; 512]);
        assert!(inspect_with_limits(&padded_extra[..], exact_cap).is_err());
    }
}
