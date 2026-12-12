//! An explicit `mi_thread_done` followed by thread exit frees the thread's
//! theaps once: later threads that are alive at the same time each get a
//! main theap of their own.
//!
//! This binary has one test because another test could take a theap's
//! memory freed twice and hide the failure.

use rs_alloc::tooling::mimalloc as mi;
use std::sync::{Arc, Barrier, mpsc};

const LIVE: usize = 8;

#[test]
fn explicit_thread_done_then_exit_releases_the_theap_once() {
    for _ in 0..4 {
        std::thread::spawn(|| {
            let p = mi::malloc(100);
            assert!(!p.is_null());
            // SAFETY: allocated above, freed once.
            unsafe { mi::free(p) };
            mi::thread_done();
            // The exit hook must release only the theap made again here.
            let q = mi::malloc(64);
            assert!(!q.is_null());
            // SAFETY: allocated above, freed once.
            unsafe { mi::free(q) };
        })
        .join()
        .unwrap();
        std::thread::spawn(|| {
            // Without a later allocation, the exit hook has no work.
            // SAFETY: allocated and freed on this thread.
            unsafe { mi::free(mi::malloc(100)) };
            mi::thread_done();
        })
        .join()
        .unwrap();
    }

    // Keep the workers alive until their theap addresses are checked. If
    // two share a theap, their teardown could corrupt it first.
    let barrier = Arc::new(Barrier::new(LIVE + 1));
    let (tx, rx) = mpsc::channel();
    let hs: Vec<_> = (0..LIVE)
        .map(|_| {
            let b = barrier.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                // Only make the theap. Page operations could race before the
                // test reports a duplicate.
                let theap = mi::theap_get_default().expect("a theap");
                tx.send(theap.as_ptr() as usize).unwrap();
                b.wait();
            })
        })
        .collect();
    let mut theaps: Vec<usize> = rx.iter().take(LIVE).collect();
    theaps.sort_unstable();
    theaps.dedup();
    assert_eq!(theaps.len(), LIVE, "two live threads were handed one theap");
    barrier.wait();
    for h in hs {
        h.join().unwrap();
    }
}
