//! A batch pins only the objects directory, never verification results.
//! Each shard and leaf is resolved afresh and every member is hashed to EOF.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use anneal_core::Digest;

use crate::{is_corruption, verify_file_digest, Cas, ObjectsDir};

impl Cas {
    /// Verify each supplied address in order of first error. Callers can
    /// deduplicate a manifest before calling this. No state survives a call.
    pub fn verify_blobs(&self, digests: &[Digest]) -> io::Result<()> {
        if digests.len() < 4 {
            return digests.iter().try_for_each(|d| self.verify_blob(d));
        }
        // Resolve the current root once. A replacement since Cas::open is
        // legitimate, but a replacement during this check invalidates the hit.
        let meta = self.objects.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(invalid_root());
        }
        let reopened;
        let dir = if self.objects_dir.matches(&meta) {
            &self.objects_dir
        } else {
            reopened = ObjectsDir::open(&self.objects)?;
            &reopened
        };
        verify_members(digests, |d| {
            let (mut file, _) = dir.open_member(d)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("CAS blob {d} not present"))
            })?;
            verify_file_digest(&mut file, d)?;
            Ok(true)
        })?;
        self.check_batch_root(dir)
    }

    fn check_batch_root(&self, dir: &ObjectsDir) -> io::Result<()> {
        let meta = self.objects.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(invalid_root());
        }
        if !dir.matches(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "CAS objects directory changed during verification",
            ));
        }
        Ok(())
    }

    /// Like [`Cas::has_verified`] for one manifest. Missing and damaged blobs
    /// cause a miss. Structural errors and operational failures propagate.
    pub fn has_all_verified(&self, digests: &[Digest]) -> io::Result<bool> {
        match self.verify_blobs(digests) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound || is_corruption(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

fn invalid_root() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "CAS objects root is not a real directory",
    )
}

/// Verify independent tree members with at most two helpers across the
/// process. A miss or error at the earliest input position always wins.
pub fn verify_members<T: Sync>(
    items: &[T],
    check: impl Fn(&T) -> io::Result<bool> + Sync,
) -> io::Result<bool> {
    static HELPERS: OnceLock<AtomicUsize> = OnceLock::new();
    if items.len() < 64 {
        for item in items {
            if !check(item)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let available = HELPERS.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        AtomicUsize::new(cpus.saturating_sub(1).min(2))
    });
    struct Permit(&'static AtomicUsize);
    impl Drop for Permit {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let next = AtomicUsize::new(0);
    let stop = AtomicUsize::new(items.len());
    let worker = || loop {
        let start = next.fetch_add(8, Ordering::Relaxed);
        if start >= stop.load(Ordering::Relaxed) {
            return None;
        }
        for (offset, item) in items[start..].iter().take(8).enumerate() {
            let index = start + offset;
            if index >= stop.load(Ordering::Relaxed) {
                return None;
            }
            match check(item) {
                Ok(true) => {}
                result => {
                    stop.fetch_min(index, Ordering::Relaxed);
                    return Some((index, result));
                }
            }
        }
    };
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..2 {
            if available
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_err()
            {
                break;
            }
            let permit = Permit(available);
            let run = &worker;
            match std::thread::Builder::new().spawn_scoped(scope, move || {
                let _permit = permit;
                run()
            }) {
                Ok(handle) => handles.push(handle),
                Err(_) => break, // The caller can finish alone under resource pressure.
            }
        }
        let own = worker();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .chain(own)
            .min_by_key(|(i, _)| *i)
            .map_or(Ok(true), |(_, result)| result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn batches_recheck_roots_and_never_reuse_a_digest_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path()).unwrap();
        let digests: Vec<_> = (0..80).map(|i| cas.put(&[i]).unwrap()).collect();
        assert!(cas.has_all_verified(&digests).unwrap());
        let first = cas.blob_path(&digests[0]);
        fs::remove_file(&first).unwrap();
        fs::write(&first, [91]).unwrap();
        assert!(!cas.has_all_verified(&digests).unwrap());
        assert!(is_corruption(&cas.verify_blobs(&digests).unwrap_err()));
        fs::remove_file(&first).unwrap();
        symlink(cas.blob_path(&digests[1]), &first).unwrap();
        assert_eq!(
            cas.has_all_verified(&digests).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_file(&first).unwrap();
        cas.put(&[0]).unwrap();
        let old = tmp.path().join("old");
        fs::rename(&cas.objects, &old).unwrap();
        symlink(&old, &cas.objects).unwrap();
        assert_eq!(
            cas.has_all_verified(&digests).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_file(&cas.objects).unwrap();
        fs::create_dir(&cas.objects).unwrap();
        assert_eq!(
            cas.check_batch_root(&cas.objects_dir).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!cas.has_all_verified(&digests).unwrap());
        for i in 0..80 {
            cas.put(&[i]).unwrap();
        }
        assert!(cas.has_all_verified(&digests).unwrap());
    }
}
