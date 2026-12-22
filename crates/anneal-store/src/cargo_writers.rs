//! macOS has no equivalent of bubblewrap's --die-with-parent. A sealed
//! Cargo command in its own process group can outlive a killed CLI. Give
//! it an empty read-only stdin with a shared flock. No extra descriptors
//! enter the sandbox. Reacquiring the workspace lock must also wait for
//! these writers before clearing scratch or replacing a warm directory.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::time::{Duration, Instant};

use crate::{Store, WorkspaceGuard};

impl Store {
    fn cargo_writer_file(&self, create: bool) -> io::Result<File> {
        let path = self.local_root().join("cargo-writers");
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(
                libc::O_NOFOLLOW | libc::O_NONBLOCK | if create { libc::O_CREAT } else { 0 },
            )
            .mode(0o400)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != 0 || meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected an empty private Cargo writer lock",
            ));
        }
        Ok(file)
    }

    // Called while holding the exclusive local lock. New writers cannot
    // start until this returns. Never make automatic maintenance block.
    pub(super) fn wait_for_cargo_writers(&self, wait: bool) -> io::Result<()> {
        let file = match self.cargo_writer_file(false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(()),
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
                Err(std::fs::TryLockError::WouldBlock) if !wait => {
                    return Err(io::ErrorKind::WouldBlock.into())
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    if start.elapsed() >= Duration::from_secs(30) {
                        return Err(io::Error::new(io::ErrorKind::TimedOut,
                            "a Cargo process from an interrupted build is still using the workspace"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

impl WorkspaceGuard {
    /// An empty read-only standard input for a sealed Cargo writer.
    pub fn cargo_writer_stdin(&self) -> io::Result<File> {
        let file = self.store().cargo_writer_file(true)?;
        file.try_lock_shared().map_err(io::Error::from)?;
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_waits_for_every_writer_even_after_cli_lock_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let a = guard.cargo_writer_stdin().unwrap();
        let b = guard.cargo_writer_stdin().unwrap();
        drop(guard);
        assert!(store.try_lock_exclusive_store().unwrap().is_none());
        drop(a);
        assert!(store.try_lock_exclusive_store().unwrap().is_none());
        drop(b);
        assert!(store.try_lock_exclusive_store().unwrap().is_some());
    }

    #[test]
    fn workspace_never_supplies_host_content_as_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let path = store.local_root().join("cargo-writers");
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        assert!(guard.cargo_writer_stdin().is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"not empty").unwrap();
        assert!(guard.cargo_writer_stdin().is_err());
    }
}
