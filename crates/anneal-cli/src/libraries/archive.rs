//! Library archives: bounded, symlink-free `.tar.gz` reading into memory and
//! deterministic packing.
//!
//! Nothing is extracted to disk: entries are validated and collected into a
//! [`LibraryTree`] (paths, kinds, sizes, case collisions) and only a tree
//! whose digest matches the lock is ever materialized.

use std::io::{Read, Write};

use anneal_loader::libraries::{LibraryTree, LIBRARY_MANIFEST, MAX_FILE_BYTES, MAX_TREE_BYTES};
use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};

/// Compressed archive size limit.
pub const MAX_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
/// Uncompressed tar stream limit (content plus headers), against gzip bombs.
const MAX_TAR_BYTES: usize = MAX_TREE_BYTES * 2 + 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

/// Read a gzip-compressed tar archive into a validated tree.
///
/// Accepts regular files and directories only. Leading `./` is ignored, and a
/// single top-level wrapper directory (`web_rules-2.0.0/…`) is stripped when
/// the manifest is not at the root. Hidden entries and `__pycache__` are
/// skipped, as for directory sources.
pub fn read_tar_gz(bytes: &[u8]) -> Result<LibraryTree, String> {
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(format!("archive is larger than {MAX_ARCHIVE_BYTES} bytes"));
    }
    let mut tar_bytes = Vec::new();
    GzDecoder::new(bytes)
        .take(MAX_TAR_BYTES as u64 + 1)
        .read_to_end(&mut tar_bytes)
        .map_err(|e| format!("archive is not valid gzip: {e}"))?;
    if tar_bytes.len() > MAX_TAR_BYTES {
        return Err(format!(
            "archive expands beyond {MAX_TAR_BYTES} bytes; refusing (possible decompression bomb)"
        ));
    }
    let mut archive = tar::Archive::new(tar_bytes.as_slice());
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let entries = archive
        .entries()
        .map_err(|e| format!("archive is not a valid tar stream: {e}"))?;
    for (count, entry) in entries.enumerate() {
        if count >= MAX_ENTRIES {
            return Err(format!("archive has more than {MAX_ENTRIES} entries"));
        }
        let mut entry = entry.map_err(|e| format!("archive is not a valid tar stream: {e}"))?;
        let raw = entry.path_bytes().into_owned();
        let path =
            String::from_utf8(raw).map_err(|_| "archive entry name is not UTF-8".to_owned())?;
        let kind = entry.header().entry_type();
        let clean = strip_dot_prefix(&path);
        if kind.is_pax_global_extensions() || (kind.is_dir() && clean.is_empty()) {
            continue;
        }
        reject_unsafe(&path, clean)?;
        if kind.is_dir() {
            continue;
        }
        if !(kind.is_file() || kind.is_contiguous()) {
            return Err(format!(
                "archive entry {path:?} is a {}; libraries may contain only regular files",
                kind_name(kind)
            ));
        }
        if clean
            .split('/')
            .any(|part| part.starts_with('.') || part == "__pycache__")
        {
            continue;
        }
        let size = entry
            .header()
            .size()
            .map_err(|e| format!("archive entry {path:?}: {e}"))?;
        if size > MAX_FILE_BYTES as u64 {
            return Err(format!(
                "archive entry {path:?} is {size} bytes (limit {MAX_FILE_BYTES})"
            ));
        }
        let mut body = Vec::with_capacity(size as usize);
        (&mut entry)
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| format!("reading archive entry {path:?}: {e}"))?;
        files.push((clean.to_owned(), body));
    }

    // Strip one wrapper directory, as GitHub-style release tarballs have.
    let at_root = files.iter().any(|(p, _)| p == LIBRARY_MANIFEST);
    if !at_root {
        let first = files
            .first()
            .and_then(|(p, _)| p.split_once('/'))
            .map(|(dir, _)| dir.to_owned());
        if let Some(dir) = first {
            let prefix = format!("{dir}/");
            if files.iter().all(|(p, _)| p.starts_with(&prefix))
                && files
                    .iter()
                    .any(|(p, _)| p.strip_prefix(&prefix) == Some(LIBRARY_MANIFEST))
            {
                for (p, _) in &mut files {
                    *p = p[prefix.len()..].to_owned();
                }
            }
        }
    }
    let mut tree = LibraryTree::new();
    for (path, body) in files {
        tree.insert(&path, body)?;
    }
    Ok(tree)
}

fn strip_dot_prefix(path: &str) -> &str {
    let mut p = path;
    while let Some(rest) = p.strip_prefix("./") {
        p = rest;
    }
    p.trim_end_matches('/')
}

/// Reject traversal and absolute names before any other processing, using the
/// raw entry name rather than a normalized path.
fn reject_unsafe(raw: &str, clean: &str) -> Result<(), String> {
    if raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
        || clean.split('/').any(|p| p == ".." || p.is_empty())
        || (raw.len() > 1 && raw.as_bytes()[1] == b':')
    {
        return Err(format!(
            "unsafe archive entry {raw:?}: absolute paths, `..` and backslashes are not allowed"
        ));
    }
    Ok(())
}

fn kind_name(kind: tar::EntryType) -> &'static str {
    if kind.is_symlink() {
        "symlink"
    } else if kind.is_hard_link() {
        "hard link"
    } else if kind.is_character_special() || kind.is_block_special() {
        "device"
    } else if kind.is_fifo() {
        "fifo"
    } else {
        "special entry"
    }
}

/// Deterministic `.tar.gz` of a tree: sorted paths, mode 0644, zero
/// timestamps and owners, fixed gzip header.
pub fn pack(tree: &LibraryTree) -> Result<Vec<u8>, String> {
    let mut builder = tar::Builder::new(Vec::new());
    builder.mode(tar::HeaderMode::Deterministic);
    for (path, bytes) in tree.files() {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        builder
            .append_data(&mut header, path, bytes.as_slice())
            .map_err(|e| format!("archiving {path}: {e}"))?;
    }
    let tar_bytes = builder
        .into_inner()
        .map_err(|e| format!("finishing archive: {e}"))?;
    let mut gz = GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(Vec::new(), Compression::best());
    gz.write_all(&tar_bytes)
        .map_err(|e| format!("compressing archive: {e}"))?;
    gz.finish().map_err(|e| format!("compressing archive: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_is_deterministic_and_round_trips() {
        let mut tree = LibraryTree::new();
        tree.insert(
            LIBRARY_MANIFEST,
            b"[library]\nname = \"a\"\nversion = \"1.0.0\"\n".to_vec(),
        )
        .unwrap();
        tree.insert("rules/defs.bzl", b"def f():\n    pass\n".to_vec())
            .unwrap();
        let a = pack(&tree).unwrap();
        let b = pack(&tree).unwrap();
        assert_eq!(a, b);
        let back = read_tar_gz(&a).unwrap();
        assert_eq!(back.digest(), tree.digest());
    }

    #[test]
    fn wrapper_directory_is_stripped_and_garbage_refused() {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, body) in [
            (
                "lib-1.0.0/anneal-library.toml",
                &b"[library]\nname = \"lib\"\nversion = \"1.0.0\"\n"[..],
            ),
            ("lib-1.0.0/defs.bzl", b"X = 1\n"),
            ("lib-1.0.0/.git/config", b"ignored"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            builder.append_data(&mut header, path, body).unwrap();
        }
        let mut gz = GzBuilder::new().write(Vec::new(), Compression::fast());
        gz.write_all(&builder.into_inner().unwrap()).unwrap();
        let tree = read_tar_gz(&gz.finish().unwrap()).unwrap();
        let paths: Vec<_> = tree.files().keys().cloned().collect();
        assert_eq!(paths, ["anneal-library.toml", "defs.bzl"]);

        assert!(read_tar_gz(b"not gzip").unwrap_err().contains("gzip"));
        let bomb = {
            let mut gz = GzBuilder::new().write(Vec::new(), Compression::best());
            gz.write_all(&vec![0u8; MAX_TAR_BYTES + 10]).unwrap();
            gz.finish().unwrap()
        };
        assert!(read_tar_gz(&bomb).unwrap_err().contains("bomb"));
    }
}
