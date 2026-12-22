//! Library file trees: the validated, size-bounded unit that is digested,
//! locked, archived and materialized.
//!
//! A library is Starlark only. Every path is a clean relative path of
//! portable components; only `.bzl` sources, the `anneal-library.toml`
//! manifest and documentation files are accepted, so a library can never
//! ship a `BUILD` package, a script or an executable into the consumer.
//! Case-insensitive collisions are rejected so a tree materializes
//! identically on macOS and Linux.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anneal_core::{Digest, DigestHasher};

/// The manifest every library carries at its root.
pub const LIBRARY_MANIFEST: &str = "anneal-library.toml";

/// Upper bounds for one library.
pub const MAX_FILES: usize = 512;
pub const MAX_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_TREE_BYTES: usize = 8 * 1024 * 1024;
const MAX_DEPTH: usize = 16;
const MAX_PATH_BYTES: usize = 200;

const DOC_STEMS: &[&str] = &[
    "README",
    "LICENSE",
    "LICENCE",
    "COPYING",
    "NOTICE",
    "CHANGELOG",
];

/// A content digest of a library tree, rendered `sha256:<hex>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TreeDigest(Digest);

impl TreeDigest {
    /// Parse `sha256:<64 hex>`.
    pub fn parse(text: &str) -> Result<Self, String> {
        parse_sha256(text).map(TreeDigest)
    }

    /// Lowercase hex without the algorithm prefix (the store directory name).
    pub fn hex(&self) -> String {
        self.0.to_hex()
    }
}

impl std::fmt::Display for TreeDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sha256:{}", self.0.to_hex())
    }
}

/// Parse `sha256:<64 lowercase hex>` (also used for archive digests).
pub fn parse_sha256(text: &str) -> Result<Digest, String> {
    let hex = text
        .strip_prefix("sha256:")
        .ok_or_else(|| format!("invalid digest {text:?}: expected `sha256:<64 hex>`"))?;
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!(
            "invalid digest {text:?}: expected `sha256:<64 lowercase hex>`"
        ));
    }
    Digest::from_hex(hex).map_err(|e| format!("invalid digest {text:?}: {e}"))
}

/// Render a digest as `sha256:<hex>`.
pub fn render_sha256(digest: &Digest) -> String {
    format!("sha256:{}", digest.to_hex())
}

/// A validated set of library files keyed by clean `/`-separated paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryTree {
    files: BTreeMap<String, Vec<u8>>,
    total: usize,
    /// Case-folded path (file or directory prefix) -> (original, is_dir).
    folded: BTreeMap<String, (String, bool)>,
}

impl LibraryTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one file after validating its path, kind and size.
    pub fn insert(&mut self, path: &str, bytes: Vec<u8>) -> Result<(), String> {
        validate_path(path)?;
        if !is_allowed_file(path) {
            return Err(format!(
                "library file {path:?} is not allowed: libraries contain only `.bzl` \
                 sources, `{LIBRARY_MANIFEST}` and documentation (README, LICENSE, *.md, *.txt)"
            ));
        }
        if self.files.len() >= MAX_FILES {
            return Err(format!("library has more than {MAX_FILES} files"));
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(format!(
                "library file {path:?} is {} bytes (limit {MAX_FILE_BYTES})",
                bytes.len()
            ));
        }
        let total = self.total + bytes.len();
        if total > MAX_TREE_BYTES {
            return Err(format!("library is larger than {MAX_TREE_BYTES} bytes"));
        }
        let parts: Vec<&str> = path.split('/').collect();
        let mut pending = Vec::new();
        for i in 1..=parts.len() {
            let prefix = parts[..i].join("/");
            let is_dir = i < parts.len();
            let key = prefix.to_lowercase();
            match self.folded.get(&key) {
                Some((orig, dir)) if *dir && is_dir && *orig == prefix => {}
                Some((orig, _)) => {
                    return Err(format!(
                        "library paths {orig:?} and {prefix:?} collide (duplicate, or equal ignoring case)"
                    ))
                }
                None => pending.push((key, (prefix, is_dir))),
            }
        }
        self.folded.extend(pending);
        self.total = total;
        self.files.insert(path.to_owned(), bytes);
        Ok(())
    }

    /// Files keyed by relative path.
    pub fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.files
    }

    /// The library manifest bytes, if present.
    pub fn manifest(&self) -> Option<&[u8]> {
        self.files.get(LIBRARY_MANIFEST).map(Vec::as_slice)
    }

    /// Total content bytes.
    pub fn total_bytes(&self) -> usize {
        self.total
    }

    /// Canonical content digest: domain tag, then per file (sorted by path)
    /// the path, its length and the SHA-256 of its bytes.
    pub fn digest(&self) -> TreeDigest {
        let mut h = DigestHasher::new();
        h.update(b"anneal-library-tree\0v1\0");
        h.update(&(self.files.len() as u64).to_le_bytes());
        for (path, bytes) in &self.files {
            h.update(&(path.len() as u64).to_le_bytes());
            h.update(path.as_bytes());
            h.update(&(bytes.len() as u64).to_le_bytes());
            h.update(Digest::of(bytes).as_bytes());
        }
        TreeDigest(h.finalize())
    }

    /// Read a source directory without following symlinks. Hidden entries
    /// (`.git`, `.DS_Store`, ...) and `__pycache__` are skipped; symlinks and
    /// special files are rejected.
    pub fn from_source_dir(dir: &Path) -> Result<Self, String> {
        let mut tree = LibraryTree::new();
        walk(dir, "", &mut tree, true)?;
        Ok(tree)
    }

    /// Read a materialized store directory exactly: nothing is skipped, so any
    /// added, removed or edited entry changes the digest or fails validation.
    pub fn from_store_dir(dir: &Path) -> Result<Self, String> {
        let mut tree = LibraryTree::new();
        walk(dir, "", &mut tree, false)?;
        Ok(tree)
    }
}

fn walk(dir: &Path, rel: &str, tree: &mut LibraryTree, skip_hidden: bool) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("non-UTF-8 file name {n:?} in {}", dir.display()))?;
        names.push(name);
    }
    names.sort();
    for name in names {
        if skip_hidden && (name.starts_with('.') || name == "__pycache__") {
            continue;
        }
        let path = dir.join(&name);
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if child.split('/').count() > MAX_DEPTH {
            return Err(format!("library path {child:?} is nested too deeply"));
        }
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let kind = meta.file_type();
        if kind.is_symlink() {
            return Err(format!(
                "library entry {child:?} is a symlink; libraries may contain only regular files"
            ));
        } else if kind.is_dir() {
            validate_path(&child)?;
            walk(&path, &child, tree, skip_hidden)?;
        } else if kind.is_file() {
            if meta.len() as usize > MAX_FILE_BYTES {
                return Err(format!(
                    "library file {child:?} is {} bytes (limit {MAX_FILE_BYTES})",
                    meta.len()
                ));
            }
            let bytes = fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            tree.insert(&child, bytes)?;
        } else {
            return Err(format!(
                "library entry {child:?} is not a regular file or directory"
            ));
        }
    }
    Ok(())
}

/// Validate a clean, portable, relative library path.
pub fn validate_path(path: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("unsafe library path {path:?}: {why}"));
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return bad("empty or too long");
    }
    if path.starts_with('/') {
        return bad("absolute paths are not allowed");
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() > MAX_DEPTH {
        return bad("nested too deeply");
    }
    for part in parts {
        if part.is_empty() || part == "." || part == ".." {
            return bad("empty, `.` or `..` components are not allowed");
        }
        if part.starts_with('.') {
            return bad("hidden components are not allowed");
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        {
            return bad("only ASCII letters, digits and `._+-` are allowed");
        }
    }
    Ok(())
}

/// Whether a (validated) path names a file a library may ship.
pub fn is_allowed_file(path: &str) -> bool {
    if path == LIBRARY_MANIFEST {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.ends_with(".bzl") || name.ends_with(".md") || name.ends_with(".txt") {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name);
    DOC_STEMS.contains(&stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_and_disallowed_paths() {
        let mut t = LibraryTree::new();
        for bad in [
            "../evil.bzl",
            "/etc/passwd.bzl",
            "a//b.bzl",
            "./a.bzl",
            "a/../b.bzl",
            ".hidden.bzl",
            "a\\b.bzl",
            "sp ace.bzl",
            "BUILD",
            "BUILD.anneal",
            "tool.sh",
            "tool.py",
            "sub/anneal-library.toml",
        ] {
            assert!(t.insert(bad, b"x".to_vec()).is_err(), "{bad}");
        }
        t.insert("defs.bzl", b"x".to_vec()).unwrap();
        assert!(t.insert("DEFS.bzl", b"y".to_vec()).is_err());
        assert!(t.insert("defs.bzl", b"y".to_vec()).is_err());
        t.insert("rules/a.bzl", b"x".to_vec()).unwrap();
        assert!(t.insert("Rules/b.bzl", b"x".to_vec()).is_err());
        assert!(t.insert("rules", b"x".to_vec()).is_err());
        t.insert("README.md", vec![]).unwrap();
        t.insert("LICENSE", vec![]).unwrap();
        assert!(t.insert("big.bzl", vec![0; MAX_FILE_BYTES + 1]).is_err());
    }

    #[test]
    fn digest_is_content_and_path_sensitive() {
        let mut a = LibraryTree::new();
        a.insert("a.bzl", b"X = 1\n".to_vec()).unwrap();
        let mut b = LibraryTree::new();
        b.insert("a.bzl", b"X = 2\n".to_vec()).unwrap();
        let mut c = LibraryTree::new();
        c.insert("b.bzl", b"X = 1\n".to_vec()).unwrap();
        assert_ne!(a.digest(), b.digest());
        assert_ne!(a.digest(), c.digest());
        assert_eq!(a.digest(), a.clone().digest());
        let rendered = a.digest().to_string();
        assert_eq!(TreeDigest::parse(&rendered).unwrap(), a.digest());
        assert!(TreeDigest::parse("sha256:../../etc").is_err());
        assert!(TreeDigest::parse(&rendered.to_uppercase()).is_err());
    }
}
