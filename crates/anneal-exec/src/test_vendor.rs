//! A single disposable vendor directory per macOS checkout. Move it into a
//! fresh sandbox before validating it. A peer gets either exclusive ownership
//! or a cold materialization, never a path shared with a running test.
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anneal_action::{Action, ArtifactKind, InputSource};
use anneal_core::{Digest, DigestHasher};
use anneal_store::{Recovered, WarmManifest, WorkspaceGuard};

pub(crate) fn enabled(action: &Action) -> bool {
    cfg!(target_os = "macos")
        && action.is_test()
        && crate::rustc_cache::is_eligible(action)
        && action.env().contains_key("ANNEAL_TEST_VENDOR")
        && action.env().contains_key("ANNEAL_CARGO_BUILD_EPOCH")
        && action.config().axes().exec_mode == anneal_core::ExecMode::Incremental
        && action.states().is_empty()
        && action.working_directory() == Path::new(".")
        && action
            .inputs()
            .values()
            .any(|i| i.path.starts_with("vendor"))
        && action
            .inputs()
            .values()
            .filter(|i| i.path.starts_with("vendor"))
            .all(|i| {
                i.path.parent() == Some(Path::new("vendor"))
                    && i.kind == ArtifactKind::Tree
                    && !i.writable
                    && !i.mirror_to_tree
            })
}

fn key() -> Digest {
    Digest::of(b"anneal-mac-test-vendor-v1")
}

// The signature is taken before launching Cargo, never from a test's output.
// The workspace lock excludes other processes. Hold the warm mutex only for
// the move and its commit record, so parallel tests can still run separately.
pub(crate) fn put_back(guard: &WorkspaceGuard, cwd: &Path, stamp: Digest) -> io::Result<()> {
    let warm = guard.warm(&key());
    let txn = warm.lock();
    let slot = txn.warm_dir();
    fs::create_dir_all(&slot)?;
    let dir = cwd.join("vendor");
    if !slot.symlink_metadata()?.is_dir()
        || !dir.symlink_metadata()?.is_dir()
        || slot.join("vendor").try_exists()?
    {
        return Ok(());
    }
    txn.begin()?;
    fs::rename(dir, slot.join("vendor"))?;
    let manifest = WarmManifest::record(
        "cargo test vendor",
        &slot,
        &std::collections::BTreeMap::from([("vendor".into(), stamp)]),
    )?;
    txn.commit(&manifest)
}

pub(crate) fn take(
    guard: &WorkspaceGuard,
    action: &Action,
    cwd: &Path,
) -> io::Result<Option<Digest>> {
    let dest = cwd.join("vendor");
    let previous = {
        let warm = guard.warm(&key());
        let txn = warm.lock();
        let slot = txn.warm_dir();
        let src = slot.join("vendor");
        if !slot.symlink_metadata().is_ok_and(|m| m.is_dir())
            || !src.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            return Ok(None);
        }
        let previous = guard.store().load_warm_manifest(&key());
        if txn.begin().is_err() || fs::rename(src, &dest).is_err() {
            return Ok(None);
        }
        previous
    };
    if let Ok(Recovered::Clean(manifest)) = previous {
        if let Ok(stamp) = signature(action, &dest) {
            if manifest
                .entry(Path::new("vendor"))
                .is_some_and(|entry| entry.digest == stamp)
            {
                return Ok(Some(stamp));
            }
        }
    }
    fs::remove_dir_all(dest)?;
    Ok(None)
}

// Bind the exact names and immutable tree digests to a sorted filesystem
// inventory. As in the source digest cache, ctime catches same-size edits
// even when the original mtime is restored. Never follow links.
pub(crate) fn signature(action: &Action, dir: &Path) -> io::Result<Digest> {
    let mut hash = DigestHasher::new();
    for input in action
        .inputs()
        .values()
        .filter(|i| i.path.starts_with("vendor"))
    {
        let InputSource::Blob(digest) = input.source else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        hash.update(input.path.as_os_str().as_encoded_bytes());
        hash.update(&[0]);
        hash.update(digest.as_bytes());
    }
    hash.update(b"\0inventory\0");
    inventory(dir, &mut hash, 0)?;
    Ok(hash.finalize())
}

fn inventory(path: &Path, hash: &mut DigestHasher, depth: usize) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    if depth > 128 || !(m.is_dir() || (depth != 0 && m.is_file() && m.nlink() == 1)) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for field in [
        m.dev(),
        m.ino(),
        m.mode() as u64,
        m.size(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
    ] {
        hash.update(&field.to_le_bytes());
    }
    // Renaming the top-level directory changes only its own ctime.
    if depth != 0 {
        hash.update(&m.ctime().to_le_bytes());
        hash.update(&m.ctime_nsec().to_le_bytes());
    }
    if m.is_dir() {
        let mut names = fs::read_dir(path)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort_unstable();
        hash.update(&(names.len() as u64).to_le_bytes());
        for name in names {
            hash.update(name.as_encoded_bytes());
            hash.update(&[0]);
            inventory(&path.join(name), hash, depth + 1)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_store::Store;

    #[test]
    fn checkout_is_exclusive_and_rejects_drift_and_incomplete_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let guard = store.lock().unwrap();
        let action = |pin| {
            Action::builder("probe", ["./probe"])
                .data_tree_input(
                    "package",
                    "vendor/pkg",
                    InputSource::Blob(Digest::of(&[pin])),
                )
                .test_action()
                .build()
        };
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let vendor = a.join("vendor");
        let file = vendor.join("pkg/source");
        fs::create_dir_all(&b).unwrap();
        let save = || {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "version one").unwrap();
            let stamp = signature(&action(1), &vendor).unwrap();
            put_back(&guard, &a, stamp).unwrap();
        };
        let checkout = || take(&guard, &action(1), &a).unwrap();
        save();
        let stamp = checkout().unwrap();
        assert!(take(&guard, &action(1), &b).unwrap().is_none());
        assert!(!b.join("vendor").exists());

        // Even a change before publication cannot become the baseline.
        fs::write(vendor.join("extra"), "unexpected").unwrap();
        put_back(&guard, &a, stamp).unwrap();
        assert!(checkout().is_none());
        assert!(!vendor.exists());

        let cached = store.warm_dir(&key()).join("vendor/pkg/source");
        save();
        fs::remove_file(&cached).unwrap();
        assert!(checkout().is_none());
        save();
        fs::remove_file(&cached).unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, "kept").unwrap();
        std::os::unix::fs::symlink(&outside, &cached).unwrap();
        assert!(checkout().is_none());
        assert_eq!(fs::read_to_string(outside).unwrap(), "kept");
        save();
        assert!(take(&guard, &action(2), &a).unwrap().is_none());
        save();
        fs::remove_file(store.warm_manifest_path(&key())).unwrap();
        assert!(checkout().is_none());
        save();
        assert!(checkout().is_some());
    }
}
