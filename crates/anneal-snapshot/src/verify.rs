//! Shared validation for snapshot and artifact manifests.
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Component, Path};

use anneal_core::Digest;

// Keep the first occurrence for deterministic miss and error ordering. Borrow
// the wire bytes for the set, so full digests are only stored once.
pub(crate) struct DigestDedup<'a> {
    distinct: Vec<Digest>,
    seen: HashSet<&'a [u8; 32]>,
}

impl<'a> DigestDedup<'a> {
    pub(crate) fn new(max_files: usize) -> Self {
        let cap = max_files.min(1024);
        Self {
            distinct: Vec::with_capacity(cap),
            seen: HashSet::with_capacity(cap),
        }
    }

    pub(crate) fn insert(&mut self, raw: &'a [u8; 32]) {
        if self.seen.insert(raw) {
            self.distinct.push(Digest::from_sha256_bytes(*raw));
        }
    }

    pub(crate) fn into_vec(self) -> Vec<Digest> {
        self.distinct
    }
}

pub(crate) fn validate_entry_path(path: &Path, label: &str) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {label} entry path `{}`", path.display()),
        ));
    }
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "non-normal component in {label} entry path `{}`",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Compare paths using the same normalized components as materialization.
/// In sorted order, all descendants follow their parent contiguously, so
/// only the immediate successor can be the first conflicting descendant.
pub(crate) fn validate_paths(paths: &[(Cow<'_, str>, bool)], label: &str) -> io::Result<()> {
    if paths.windows(2).all(|pair| {
        let (prev, dir) = &pair[0];
        let prev = Path::new(prev.as_ref());
        let curr = Path::new(pair[1].0.as_ref());
        prev < curr && (*dir || !curr.starts_with(prev))
    }) {
        return Ok(());
    }
    // Unsorted manifests are valid too. Check the entire ancestor chain.
    let mut kinds = HashMap::with_capacity(paths.len());
    for (name, is_dir) in paths {
        if kinds.insert(Path::new(name.as_ref()), *is_dir).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("duplicate {label} path"),
            ));
        }
    }
    for path in kinds.keys() {
        if path
            .ancestors()
            .skip(1)
            .any(|p| kinds.get(p) == Some(&false))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-directory {label} parent"),
            ));
        }
    }
    Ok(())
}
