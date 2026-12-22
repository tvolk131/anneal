//! Exercise the shared verification budget across multiple concurrent lookups.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Barrier;

use anneal_snapshot::verify_members;

#[test]
fn concurrent_checks_share_helper_limit_and_visit_each_member_once() {
    const CALLERS: usize = 6;
    const MEMBERS: usize = 256;
    let barrier = Barrier::new(CALLERS);
    let active = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..CALLERS {
            scope.spawn(|| {
                let counts: Vec<_> = (0..MEMBERS).map(|_| AtomicUsize::new(0)).collect();
                barrier.wait();
                let ok = verify_members(&counts, |visits| {
                    let live = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(live, Ordering::SeqCst);
                    visits.fetch_add(1, Ordering::Relaxed);
                    std::thread::yield_now();
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(true)
                })
                .unwrap();
                assert!(ok);
                assert!(counts.iter().all(|c| c.load(Ordering::Relaxed) == 1));
            });
        }
    });
    assert!(peak.load(Ordering::SeqCst) <= CALLERS + 2);
}

#[test]
fn strict_verification_retains_the_corruption_error() {
    use anneal_cas::{is_corruption, Cas};
    use anneal_snapshot::tree::{capture, has_all_blobs, verify_all_blobs};
    let root = tempfile::tempdir().unwrap();
    let cas = Cas::open(root.path().join("store")).unwrap();
    let source = root.path().join("src");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("first"), b"same bytes").unwrap();
    std::fs::write(source.join("second"), b"same bytes").unwrap();
    let manifest = capture(&cas, &source).unwrap();
    let content = anneal_core::Digest::of(b"same bytes").to_hex();
    let path = root
        .path()
        .join("store/objects")
        .join(&content[..2])
        .join(&content[2..]);
    verify_all_blobs(&cas, &manifest).unwrap();
    std::fs::write(&path, b"evil bytes").unwrap();
    assert!(!has_all_blobs(&cas, &manifest).unwrap());
    assert!(is_corruption(
        &verify_all_blobs(&cas, &manifest).unwrap_err()
    ));
    cas.put(b"same bytes").unwrap();
    verify_all_blobs(&cas, &manifest).unwrap();
}
