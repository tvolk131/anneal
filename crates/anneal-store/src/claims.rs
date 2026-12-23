//! Cross-process duplicate work suppression. These locks are advisory
//! optimizations: the CAS and action cache still publish atomically.
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use anneal_core::Digest;

use crate::gc::{store_digest, sweep_entries};
use crate::WorkspaceGuard;

/// Bounded waiter polling interval: starts at 1 ms for fast actions and caps at
/// 16 ms so 10-30 waiting workspaces don't burn kernel CPU while still waking
/// promptly after publication, crash, or cancellation.
const MAX_CLAIM_POLL_DELAY: Duration = Duration::from_millis(16);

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

#[derive(Clone, Copy, PartialEq, Eq)]
struct PublishedStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

fn published_action_stamp(path: &Path) -> Option<PublishedStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    Some(PublishedStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino,
    })
}

fn open_claim_file(dir: &Path, key: &Digest) -> io::Result<File> {
    let path = dir.join(key.to_hex());
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    match opts.open(&path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            opts.open(&path)
        }
        Err(e) => Err(e),
    }
}

impl WorkspaceGuard {
    /// Claim one producer key until the handle drops. Wait at most `timeout`.
    pub fn claim_producer(&self, key: &Digest, timeout: Duration) -> io::Result<ProducerClaim> {
        self.claim_producer_cancellable(key, timeout, || false)
    }

    /// Return `true` iff another producer currently holds an exclusive claim on
    /// `key`. Never creates claim files or directories.
    pub fn is_producer_claimed(&self, key: &Digest) -> bool {
        let path = self.store().store_root().join("claims").join(key.to_hex());
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let Ok(file) = File::open(&path) else {
            return false;
        };
        match file.try_lock_shared() {
            Ok(()) => {
                let _ = file.unlock();
                false
            }
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(_)) => false,
        }
    }

    /// Return `true` iff another producer currently holds `claim_key` and no
    /// committed action-cache record yet exists at `action_key`. Never creates
    /// files or directories.
    pub fn is_producer_in_flight(&self, claim_key: &Digest, action_key: &Digest) -> bool {
        let action_path = self.store().actions().entry_path(action_key);
        if published_action_stamp(&action_path).is_some() {
            return false;
        }
        self.is_producer_claimed(claim_key)
    }

    /// Like `claim_producer`, but allow a waiting worker to stop on cancellation.
    ///
    /// When waiting behind an active producer for an action-cache key, if a
    /// fresh atomic action record appears while waiting, return `TimedOut`
    /// without re-locking the claim so all waiting peers can verify and reuse
    /// the published result in parallel instead of serializing one by one.
    pub fn claim_producer_cancellable(
        &self,
        key: &Digest,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<ProducerClaim> {
        self.claim_producer_for_action(key, key, timeout, cancelled, || true)
    }

    /// Like `claim_producer_cancellable`, but permits the claim lock key
    /// (`claim_key`) to differ from the published action-cache entry key
    /// (`action_key`) — e.g. for state-bearing actions — and requires `ready()`
    /// to hold before waking waiters in parallel on a newly published entry.
    ///
    /// If `action_key` changes on disk while `ready()` is still `false` (for
    /// example, an incremental peer published a `warm_state` entry while a
    /// hermetic waiter is waiting for a hermetic producer), the observed stamp
    /// advances and the waiter continues waiting cleanly instead of stampeding.
    pub fn claim_producer_for_action(
        &self,
        claim_key: &Digest,
        action_key: &Digest,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
        ready: impl Fn() -> bool,
    ) -> io::Result<ProducerClaim> {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let dir = self.store().store_root().join("claims");
        let file = open_claim_file(&dir, claim_key)?;

        // Uncontended fast path: avoid touching action-cache metadata or timers.
        match file.try_lock() {
            Ok(()) => {
                return Ok(ProducerClaim {
                    file,
                    _guard: self.clone(),
                });
            }
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) => {
                if timeout.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }

        let action_path = self.store().actions().entry_path(action_key);
        let mut initial_stamp = published_action_stamp(&action_path);
        let start = Instant::now();
        let mut delay = Duration::from_millis(1);
        loop {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let Some(remaining) = timeout.checked_sub(start.elapsed()) else {
                return Err(io::ErrorKind::TimedOut.into());
            };
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(delay.min(remaining));
            delay = (delay * 2).min(MAX_CLAIM_POLL_DELAY);
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // If a producer published a fresh atomic action cache record while
            // we were waiting, verify `ready()` and wake immediately without
            // taking the exclusive lock so all peers verify and hit concurrently.
            let current_stamp = published_action_stamp(&action_path);
            if current_stamp.is_some() && current_stamp != initial_stamp {
                if ready() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                initial_stamp = current_stamp;
            }
            match file.try_lock() {
                Ok(()) => {
                    return Ok(ProducerClaim {
                        file,
                        _guard: self.clone(),
                    });
                }
                Err(TryLockError::Error(e)) => return Err(e),
                Err(TryLockError::WouldBlock) => {}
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

    #[test]
    fn zero_timeout_fails_immediately_while_producer_holds_claim() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let guard = store.lock().unwrap();
        let key = Digest::of(b"zero-timeout");
        let _producer = guard.claim_producer(&key, Duration::ZERO).unwrap();
        let started = Instant::now();
        let err = guard
            .claim_producer(&key, Duration::ZERO)
            .err()
            .expect("expected timeout");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "zero timeout took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn published_action_wakes_all_waiters_in_parallel_without_serializing() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Barrier};

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let producer_guard = Store::open_split(&store_dir, tmp.path().join("p"))
            .unwrap()
            .lock()
            .unwrap();
        let key = Digest::of(b"shared-cold-action");
        let producer_claim = producer_guard.claim_producer(&key, Duration::ZERO).unwrap();

        let waiters = 12usize;
        let ready = Arc::new(Barrier::new(waiters + 1));
        let mut handles = Vec::with_capacity(waiters);
        for i in 0..waiters {
            let sd = store_dir.clone();
            let ws = tmp.path().join(format!("w{i}"));
            let ready = Arc::clone(&ready);
            handles.push(std::thread::spawn(move || {
                let store = Store::open_split(&sd, &ws).unwrap();
                let guard = store.lock().unwrap();
                ready.wait();
                let res = guard.claim_producer_cancellable(&key, Duration::from_secs(5), || false);
                let hit = store.actions().lookup(&key).unwrap().is_some();
                (res.err().map(|e| e.kind()), hit, Instant::now())
            }));
        }

        ready.wait();
        std::thread::sleep(Duration::from_millis(25));

        let published_at = Instant::now();
        let stored = crate::StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("out".into(), Digest::of(b"payload"))]),
            provenance: None,
        };
        producer_guard.actions().insert(&key, &stored).unwrap();

        // Keep producer_claim held while waiters wake to prove they do not
        // serialize on the exclusive flock once the atomic action record exists.
        let mut finish_times = Vec::with_capacity(waiters);
        for h in handles {
            let (err_kind, hit, finished) = h.join().unwrap();
            assert_eq!(err_kind, Some(io::ErrorKind::TimedOut));
            assert!(hit, "waiter should immediately see the published entry");
            finish_times.push(finished.saturating_duration_since(published_at));
        }
        drop(producer_claim);

        let max_wake = finish_times.into_iter().max().unwrap();
        assert!(
            max_wake < Duration::from_secs(2),
            "parallel wakeup took too long: {max_wake:?}"
        );
    }

    #[test]
    fn producer_drop_without_publication_hands_claim_to_exactly_one_successor() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let producer_guard = Store::open_split(&store_dir, tmp.path().join("p"))
            .unwrap()
            .lock()
            .unwrap();
        let key = Digest::of(b"crash-recovery-key");
        let producer_claim = producer_guard.claim_producer(&key, Duration::ZERO).unwrap();

        let waiters = 6usize;
        let ready = Arc::new(Barrier::new(waiters + 1));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let acquired = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(waiters);

        for i in 0..waiters {
            let sd = store_dir.clone();
            let ws = tmp.path().join(format!("w{i}"));
            let ready = Arc::clone(&ready);
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let acquired = Arc::clone(&acquired);
            let finished = Arc::clone(&finished);
            handles.push(std::thread::spawn(move || {
                let guard = Store::open_split(&sd, &ws).unwrap().lock().unwrap();
                ready.wait();
                // Keep trying for a while after another waiter succeeds, then
                // give up. The successor holds its claim until every other
                // waiter has, so a late thread cannot become a second one.
                let checks = std::cell::Cell::new(0);
                let give_up = || {
                    if acquired.load(Ordering::SeqCst) > 0 {
                        checks.set(checks.get() + 1);
                    }
                    checks.get() > 12
                };
                if let Ok(claim) =
                    guard.claim_producer_cancellable(&key, Duration::from_secs(30), give_up)
                {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(cur, Ordering::SeqCst);
                    acquired.fetch_add(1, Ordering::SeqCst);
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while finished.load(Ordering::SeqCst) + acquired.load(Ordering::SeqCst)
                        < waiters
                        && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(claim);
                } else {
                    finished.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }

        ready.wait();
        std::thread::sleep(Duration::from_millis(15));
        drop(producer_claim);

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_active.load(Ordering::SeqCst), 1, "claims overlapped");
        assert_eq!(acquired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn preexisting_action_entry_does_not_bypass_claim_lock() {
        use std::collections::BTreeMap;

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let g1 = Store::open_split(&store_dir, tmp.path().join("a"))
            .unwrap()
            .lock()
            .unwrap();
        let g2 = Store::open_split(&store_dir, tmp.path().join("b"))
            .unwrap()
            .lock()
            .unwrap();
        let key = Digest::of(b"preexisting-entry");
        let stored = crate::StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("out".into(), Digest::of(b"old"))]),
            provenance: None,
        };
        g1.actions().insert(&key, &stored).unwrap();

        let _claim = g1.claim_producer(&key, Duration::ZERO).unwrap();
        let started = Instant::now();
        let err = g2
            .claim_producer_cancellable(&key, Duration::from_millis(45), || false)
            .err()
            .expect("should wait out timeout when entry did not change");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() >= Duration::from_millis(35),
            "returned prematurely in {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn claim_producer_for_action_wakes_on_distinct_action_key_only_when_ready() {
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let producer = Store::open_split(&store_dir, tmp.path().join("p"))
            .unwrap()
            .lock()
            .unwrap();
        let claim_key = Digest::of(b"mutate-claim-key");
        let action_key = Digest::of(b"shared-action-key");
        let held = producer
            .claim_producer_for_action(&claim_key, &action_key, Duration::ZERO, || false, || true)
            .unwrap();

        let ready_flag = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(2));
        let waiter_handle = {
            let sd = store_dir.clone();
            let ws = tmp.path().join("w");
            let ready_flag = Arc::clone(&ready_flag);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let guard = Store::open_split(&sd, &ws).unwrap().lock().unwrap();
                barrier.wait();
                let err = guard
                    .claim_producer_for_action(
                        &claim_key,
                        &action_key,
                        Duration::from_secs(5),
                        || false,
                        || ready_flag.load(Ordering::Acquire),
                    )
                    .err()
                    .expect("expected parallel wake via TimedOut");
                (err.kind(), Instant::now())
            })
        };

        barrier.wait();
        std::thread::sleep(Duration::from_millis(20));

        // First publication is not yet ready (e.g. warm_state entry rejected by
        // hermetic waiter): waiter must stay parked until a ready publication.
        let unready = crate::StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("out".into(), Digest::of(b"payload"))]),
            provenance: Some(crate::Provenance {
                platform: "test".into(),
                grade: crate::EnforcementGrade::Enforced,
                tier: crate::CacheTier::Local,
                warm_state: true,
            }),
        };
        producer.actions().insert(&action_key, &unready).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            !waiter_handle.is_finished(),
            "waiter woke before ready() became true"
        );

        // Upgrade to a ready publication: waiter must wake promptly even while
        // the producer still holds `held`.
        ready_flag.store(true, Ordering::Release);
        let ready_entry = crate::StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("out".into(), Digest::of(b"payload"))]),
            provenance: Some(crate::Provenance {
                platform: "test".into(),
                grade: crate::EnforcementGrade::Enforced,
                tier: crate::CacheTier::Promotable,
                warm_state: false,
            }),
        };
        let upgraded_at = Instant::now();
        producer
            .actions()
            .insert(&action_key, &ready_entry)
            .unwrap();

        let (kind, woke_at) = waiter_handle.join().unwrap();
        drop(held);
        assert_eq!(kind, io::ErrorKind::TimedOut);
        assert!(
            woke_at.saturating_duration_since(upgraded_at) < Duration::from_secs(2),
            "ready wake took too long"
        );
    }

    #[test]
    fn is_producer_claimed_and_in_flight_are_non_destructive_and_accurate() {
        use std::collections::BTreeMap;

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let guard = Store::open_split(&store_dir, tmp.path().join("a"))
            .unwrap()
            .lock()
            .unwrap();
        let claim_key = Digest::of(b"probe-claim");
        let action_key = Digest::of(b"probe-action");

        assert!(!guard.is_producer_claimed(&claim_key));
        assert!(!guard.is_producer_in_flight(&claim_key, &action_key));
        assert!(
            !store_dir.join("claims").exists(),
            "read-only probe must not create claims/ directory"
        );

        let claim = guard.claim_producer(&claim_key, Duration::ZERO).unwrap();
        assert!(guard.is_producer_claimed(&claim_key));
        assert!(guard.is_producer_in_flight(&claim_key, &action_key));

        let stored = crate::StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("out".into(), Digest::of(b"done"))]),
            provenance: None,
        };
        guard.actions().insert(&action_key, &stored).unwrap();
        assert!(guard.is_producer_claimed(&claim_key));
        assert!(
            !guard.is_producer_in_flight(&claim_key, &action_key),
            "once published, peers can take immediate cache hit without deferring"
        );

        drop(claim);
        assert!(!guard.is_producer_claimed(&claim_key));
        assert!(!guard.is_producer_in_flight(&claim_key, &action_key));
    }
}
