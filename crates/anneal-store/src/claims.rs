//! Cross-process duplicate work suppression. These locks are advisory
//! optimizations: the CAS and action cache still publish atomically.
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::time::{Duration, Instant};

use anneal_core::Digest;

use crate::gc::{store_digest, sweep_entries};
use crate::WorkspaceGuard;

/// The file must close before we release the shared store lock. Otherwise
/// GC could unlink an active lock and let two producers use different inodes.
pub struct ProducerClaim {
    file: File,
    _guard: WorkspaceGuard,
}

impl Drop for ProducerClaim {
    fn drop(&mut self) {
        // A concurrent child spawn can briefly inherit the open file
        // description before exec closes it. Release the lock explicitly
        // so waiters don't depend on that last descriptor closing.
        let _ = self.file.unlock();
    }
}

impl WorkspaceGuard {
    /// Claim one producer key until the handle drops. Wait at most `timeout`.
    pub fn claim_producer(&self, key: &Digest, timeout: Duration) -> io::Result<ProducerClaim> {
        self.claim_producer_cancellable(key, timeout, || false)
    }

    /// Like `claim_producer`, but allow a waiting worker to stop on cancellation.
    pub fn claim_producer_cancellable(
        &self,
        key: &Digest,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<ProducerClaim> {
        let dir = self.store().store_root().join("claims");
        fs::create_dir_all(&dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(key.to_hex()))?;
        let start = Instant::now();
        let mut delay = Duration::from_millis(1);
        loop {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match file.try_lock() {
                Ok(()) => {
                    return Ok(ProducerClaim {
                        file,
                        _guard: self.clone(),
                    })
                }
                Err(TryLockError::Error(e)) => return Err(e),
                Err(TryLockError::WouldBlock) => {
                    let Some(remaining) = timeout.checked_sub(start.elapsed()) else {
                        return Err(io::ErrorKind::TimedOut.into());
                    };
                    std::thread::sleep(delay.min(remaining));
                    delay = (delay * 2).min(Duration::from_millis(10));
                }
            }
        }
    }

    /// The exclusive store lock makes it safe to unlink dormant locks.
    /// Never unlink one on release: a waiter may still hold its inode.
    pub(crate) fn sweep_claims(&self) -> io::Result<()> {
        let dir = self.store().store_root().join("claims");
        let Some(entries) = sweep_entries(&dir)? else {
            return Ok(());
        };
        let mut removed = false;
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_str().and_then(store_digest).is_none() {
                continue;
            }
            // Claim files are always empty. DirEntry::metadata does not
            // follow links, even if their targets look like claims.
            let meta = entry.metadata()?;
            if meta.is_file() && meta.len() == 0 {
                fs::remove_file(entry.path())?;
                removed = true;
            }
        }
        if removed {
            // A pre-existing directory may still contain unrelated entries.
            let _ = fs::remove_dir(dir);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    #[test]
    fn cancelled_waiter_leaves_the_producer_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let guard = store.lock().unwrap();
        let key = Digest::of(b"package");
        let producer = guard.claim_producer(&key, Duration::ZERO).unwrap();
        let checked = std::cell::Cell::new(false);
        let waiter = guard
            .claim_producer_cancellable(&key, Duration::from_secs(1), || checked.replace(true));
        assert!(matches!(waiter, Err(e) if e.kind() == io::ErrorKind::Interrupted));
        assert!(
            matches!(guard.claim_producer(&key, Duration::ZERO), Err(e) if e.kind() == io::ErrorKind::TimedOut)
        );
        drop(producer);
        guard.claim_producer(&key, Duration::ZERO).unwrap();
    }
}
