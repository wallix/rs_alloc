//! Explicit teardown (`mi_thread_done`) followed by thread exit frees the
//! thread's data once: later threads that are alive at the same time each
//! get a heap box of their own.
//!
//! This binary has one test because another test could take a duplicate
//! entry from the process-wide cache and hide the failure.

use rs_alloc::testing::{alloc, free, init};
use std::sync::{Arc, Barrier, mpsc};

const LIVE: usize = 8;

#[test]
fn explicit_thread_done_then_exit_releases_the_box_once() {
    for _ in 0..4 {
        std::thread::spawn(|| {
            let p = alloc::malloc(100);
            assert!(!p.is_null());
            // SAFETY: allocated above, freed once.
            unsafe { free::free(p) };
            // SAFETY: no handle to a heap of this thread is used afterwards.
            unsafe { init::thread_done() };
            // The exit hook must release only the newly installed heap.
            let q = alloc::malloc(64);
            assert!(!q.is_null());
            // SAFETY: allocated above, freed once.
            unsafe { free::free(q) };
        })
        .join()
        .unwrap();
        std::thread::spawn(|| {
            // Without a later allocation, the exit hook has no work.
            // SAFETY: allocated and freed on this thread.
            unsafe { free::free(alloc::malloc(100)) };
            // SAFETY: no handle to a heap of this thread is used afterwards.
            unsafe { init::thread_done() };
        })
        .join()
        .unwrap();
    }

    // Keep the workers alive until their cached box addresses are checked.
    // If two share a box, their teardown could corrupt it first.
    let barrier = Arc::new(Barrier::new(LIVE + 1));
    let (tx, rx) = mpsc::channel();
    let hs: Vec<_> = (0..LIVE)
        .map(|_| {
            let b = barrier.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                // Only bootstrap the heap. Page operations could race before
                // the test reports a duplicate.
                tx.send(init::heap_get_default() as usize).unwrap();
                b.wait();
            })
        })
        .collect();
    let mut boxes: Vec<usize> = rx.iter().take(LIVE).collect();
    boxes.sort_unstable();
    boxes.dedup();
    assert_eq!(
        boxes.len(),
        LIVE,
        "two live threads were handed one heap box"
    );
    barrier.wait();
    for h in hs {
        h.join().unwrap();
    }
}
