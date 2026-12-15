//! Cross-process duplicate work suppression. These locks are advisory
//! optimizations: the CAS and action cache still publish atomically.
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::time::{Duration, Instant};

use anneal_core::Digest;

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
        match fs::remove_dir_all(self.store().store_root().join("claims")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GcPolicy, Store};
    use std::io::{BufRead, BufReader, Write};
    use std::path::Path;
    use std::process::{Command, Stdio};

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

    #[test]
    fn killed_producer_releases_only_its_claim() {
        const CHILD: &str = "ANNEAL_TEST_CLAIM_ROOT";
        let key = Digest::of(b"crate");
        if let Some(path) = std::env::var_os(CHILD) {
            let store = Store::open_split(
                Path::new(&path).join("store"),
                Path::new(&path).join("local-a"),
            )
            .unwrap();
            let guard = store.lock().unwrap();
            let _held = guard.claim_producer(&key, Duration::ZERO).unwrap();
            println!("claimed");
            std::io::stdout().flush().unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let store =
            Store::open_split(tmp.path().join("store"), tmp.path().join("local-b")).unwrap();
        let guard = store.lock().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "claims::tests::killed_producer_releases_only_its_claim",
                "--nocapture",
            ])
            .env(CHILD, tmp.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        assert!(reader.lines().any(|s| s.unwrap().contains("claimed")));
        let busy = guard.claim_producer(&key, Duration::from_millis(5));
        let other = guard
            .claim_producer(&Digest::of(b"other"), Duration::ZERO)
            .unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(busy, Err(e) if e.kind() == io::ErrorKind::TimedOut));
        guard.claim_producer(&key, Duration::ZERO).unwrap();
        drop(other);
        drop(guard);
        let gc = store.lock_exclusive_store().unwrap();
        let dir = store.store_root().join("claims");
        gc.gc(&GcPolicy {
            dry_run: true,
            ..Default::default()
        })
        .unwrap();
        assert!(dir.is_dir());
        gc.gc(&GcPolicy::default()).unwrap();
        assert!(!dir.exists());
    }
}
