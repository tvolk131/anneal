//! Optional admission limits shared by independent executors using one store.
//! Actions can spawn compilers while holding their permit. Using disjoint pools
//! avoids a deadlock even with a budget of one. A cache hit needs neither.
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anneal_core::Digest;
use anneal_store::{ProducerClaim, WorkspaceGuard};

#[derive(Clone, Copy)]
pub(crate) enum Pool {
    Action,
    Rustc,
}

impl Pool {
    fn key(self, slot: usize) -> Digest {
        let kind = match self {
            Self::Action => "action",
            Self::Rustc => "rustc",
        };
        Digest::of(format!("anneal-budget-v1:{kind}:{slot}").as_bytes())
    }

    pub(crate) fn acquire(
        self,
        guard: &WorkspaceGuard,
        limit: Option<std::num::NonZeroUsize>,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Option<ProducerClaim>> {
        let Some(count) = limit.map(|n| n.get()) else {
            return Ok(None);
        };
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let start = NEXT
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(std::process::id() as usize);
        let mut delay = Duration::from_millis(1);
        loop {
            for i in 0..count {
                if cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let key = self.key(start.wrapping_add(i) % count);
                match guard.claim_producer(&key, Duration::ZERO) {
                    Ok(permit) => return Ok(Some(permit)),
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    Err(e) => return Err(e),
                }
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(25));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_store::Store;
    use std::num::NonZeroUsize;
    #[test]
    fn slots_are_shared_but_nested_pools_and_hits_are_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = |name: &str| {
            Store::open_split(tmp.path().join("store"), tmp.path().join(name))
                .unwrap()
                .lock()
                .unwrap()
        };
        let a = guard("a");
        let b = guard("b");
        let limit = NonZeroUsize::new(2);
        let first = Pool::Action.acquire(&a, limit, || false).unwrap();
        let _second = Pool::Action.acquire(&b, limit, || false).unwrap();
        let _compiler = Pool::Rustc
            .acquire(&b, NonZeroUsize::new(1), || false)
            .unwrap();
        assert!(Pool::Action.acquire(&b, None, || true).unwrap().is_none());
        let attempts = std::cell::Cell::new(0);
        let wait = Pool::Action.acquire(&b, limit, || {
            attempts.set(attempts.get() + 1);
            attempts.get() > 2
        });
        assert!(matches!(wait, Err(e) if e.kind()==io::ErrorKind::Interrupted));
        drop(first);
        let _next = Pool::Action.acquire(&b, limit, || false).unwrap();
    }
}
