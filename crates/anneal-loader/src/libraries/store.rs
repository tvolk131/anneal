//! The per-workspace library store: `.anneal/libraries/<tree hex>/`.
//!
//! Directories are content addressed by the tree digest, so switching the
//! lock between versions (for example by reverting it with Git) needs no
//! fetch while the older tree is still present. Every load verifies the
//! complete tree against the lock before evaluating any file in it, so an
//! edited, added or removed store file fails closed.
//!
//! Materialization writes into a fresh temporary directory with
//! exclusive-create files, marks files read-only, and renames the directory
//! into place. Symlinked store ancestors are refused, both for reading and
//! writing.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::tree::{LibraryTree, TreeDigest};

/// Workspace-relative store directory.
pub const STORE_DIR: &str = ".anneal/libraries";

static NONCE: AtomicU64 = AtomicU64::new(0);

/// Why a locked tree cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The directory does not exist (never synced, or garbage collected).
    Missing,
    /// The directory exists but does not match the locked digest.
    Tampered(String),
}

/// Workspace-relative path of a tree's store directory.
pub fn store_rel(tree: &TreeDigest) -> String {
    format!("{STORE_DIR}/{}", tree.hex())
}

/// Absolute path of a tree's store directory.
pub fn store_path(workspace_root: &Path, tree: &TreeDigest) -> PathBuf {
    workspace_root.join(STORE_DIR).join(tree.hex())
}

/// Refuse a store reached through a symlinked `.anneal` or `.anneal/libraries`.
fn check_ancestors(workspace_root: &Path, create: bool) -> Result<PathBuf, String> {
    let mut dir = workspace_root.to_path_buf();
    for part in STORE_DIR.split('/') {
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{} is not a real directory (symlinks are refused)",
                    dir.display()
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
                fs::create_dir(&dir)
                    .or_else(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })
                    .map_err(|e| format!("creating {}: {e}", dir.display()))?;
                if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                    return Err(format!("{} is not a real directory", dir.display()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(String::new());
            }
            Err(e) => return Err(format!("reading {}: {e}", dir.display())),
        }
    }
    Ok(dir)
}

/// Verify the store copy of `tree`, returning its directory.
pub fn verify(workspace_root: &Path, tree: &TreeDigest) -> Result<PathBuf, StoreError> {
    match check_ancestors(workspace_root, false) {
        Ok(_) => {}
        Err(e) if e.is_empty() => return Err(StoreError::Missing),
        Err(e) => return Err(StoreError::Tampered(e)),
    }
    let dir = store_path(workspace_root, tree);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(StoreError::Tampered(
                "store entry is not a directory".into(),
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(StoreError::Missing),
        Err(e) => return Err(StoreError::Tampered(e.to_string())),
    }
    let actual = LibraryTree::from_store_dir(&dir).map_err(StoreError::Tampered)?;
    let digest = actual.digest();
    if digest != *tree {
        return Err(StoreError::Tampered(format!("content digest is {digest}")));
    }
    Ok(dir)
}

/// Read and verify the store copy of `tree`.
pub fn read(workspace_root: &Path, tree: &TreeDigest) -> Result<LibraryTree, StoreError> {
    let dir = verify(workspace_root, tree)?;
    LibraryTree::from_store_dir(&dir).map_err(StoreError::Tampered)
}

/// Materialize `tree` (whose digest the caller already checked against the
/// lock). Returns `true` when files were written, `false` when an intact copy
/// already existed. A tampered copy is replaced.
pub fn materialize(workspace_root: &Path, tree: &LibraryTree) -> Result<bool, String> {
    let digest = tree.digest();
    match verify(workspace_root, &digest) {
        Ok(_) => return Ok(false),
        Err(StoreError::Missing) => {}
        Err(StoreError::Tampered(_)) => {}
    }
    let base = check_ancestors(workspace_root, true)?;
    let final_dir = base.join(digest.hex());
    let tmp = base.join(format!(
        ".tmp-{}-{}-{}",
        digest.hex().get(..12).unwrap_or_default(),
        std::process::id(),
        NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&tmp).map_err(|e| format!("creating {}: {e}", tmp.display()))?;
    let result = write_tree(&tmp, tree);
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    // Move a tampered copy aside, then install ours.
    if fs::symlink_metadata(&final_dir).is_ok() {
        let stale = base.join(format!(
            ".stale-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::rename(&final_dir, &stale).is_ok() {
            remove_tree(&stale);
        }
    }
    match fs::rename(&tmp, &final_dir) {
        Ok(()) => Ok(true),
        Err(e) => {
            remove_tree(&tmp);
            // A concurrent sync may have installed the same tree first.
            match verify(workspace_root, &digest) {
                Ok(_) => Ok(false),
                Err(_) => Err(format!("installing {}: {e}", final_dir.display())),
            }
        }
    }
}

fn write_tree(dir: &Path, tree: &LibraryTree) -> Result<(), String> {
    for (rel, bytes) in tree.files() {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            // Parents are created inside our fresh temporary directory only.
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        let mut file =
            fs::File::create_new(&path).map_err(|e| format!("writing {}: {e}", path.display()))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("writing {}: {e}", path.display()))?;
        set_read_only(&path);
    }
    Ok(())
}

#[cfg(unix)]
fn set_read_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o444));
}

#[cfg(not(unix))]
fn set_read_only(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_readonly(true);
        let _ = fs::set_permissions(path, perms);
    }
}

/// Remove a store directory (read-only files included) without following symlinks.
fn remove_tree(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

/// Remove store entries (and leftover temporaries) not in `keep`.
/// Returns the removed directory names.
pub fn gc(workspace_root: &Path, keep: &BTreeSet<TreeDigest>) -> Result<Vec<String>, String> {
    let base = match check_ancestors(workspace_root, false) {
        Ok(base) => base,
        Err(e) if e.is_empty() => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let keep: BTreeSet<String> = keep.iter().map(TreeDigest::hex).collect();
    let mut removed = Vec::new();
    let mut names: Vec<String> = fs::read_dir(&base)
        .map_err(|e| format!("reading {}: {e}", base.display()))?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    for name in names {
        if keep.contains(&name) {
            continue;
        }
        let path = base.join(&name);
        let is_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if is_dir {
            remove_tree(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
        removed.push(name);
    }
    Ok(removed)
}
