//! A `Heap` that outlives its thread's allocator teardown can still
//! allocate, and its drop releases its box once. Explicit teardown gives,
//! on any target that runs these threaded tests, the ordering that
//! `thread_teardown_tls.rs` gets from TLS destructors on musl.

use core::alloc::Layout;
use rs_alloc_api::Heap;
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

/// The calling thread's teardown, as `mi_thread_done` runs it.
fn thread_done() {
    // SAFETY: the tests use only `rs_alloc_api` handles afterwards, whose
    // boxes outlive the teardown.
    unsafe { rs_alloc::capi::init::thread_done() };
}

const LIVE: usize = 8;

fn layout(n: usize) -> Layout {
    Layout::from_size_align(n, 8).unwrap()
}

/// Run `f` on a separate thread. A teardown bug can hang, so bound the wait
/// for completion to 60 seconds.
fn with_watchdog(name: &str, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let h = std::thread::spawn(move || {
        f();
        // The receiver is gone only after the watchdog has already panicked.
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        // Disconnected: `f` panicked before sending; the join re-raises it.
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => h.join().unwrap(),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{name}: no progress in 60 s (a released heap box reused?)")
        }
    }
}

#[test]
fn heap_used_and_dropped_after_explicit_teardown() {
    with_watchdog("heap_used_and_dropped_after_explicit_teardown", || {
        for destroyable in [false, true] {
            std::thread::spawn(move || {
                let heap = if destroyable {
                    Heap::new_destroyable()
                } else {
                    Heap::new()
                };
                let kept = heap.alloc(layout(48)).unwrap();
                // SAFETY: 48 bytes we own.
                unsafe { kept.as_ptr().write_bytes(0x5A, 48) };
                thread_done();
                // The block was abandoned with its segment and stays valid.
                // SAFETY: as above.
                assert_eq!(unsafe { kept.as_ptr().read() }, 0x5A);
                // The handle still allocates, from a heap reset by the teardown.
                let mut blocks = Vec::new();
                for i in 0..200 {
                    let p = heap.alloc(layout(16 + i * 24)).unwrap();
                    // SAFETY: at least 16 bytes we own.
                    unsafe { p.as_ptr().write_bytes(0xA5, 16) };
                    blocks.push(p);
                }
                for p in blocks.drain(..100) {
                    // SAFETY: allocated from `heap` above, freed once.
                    unsafe { heap.dealloc(p) };
                }
                heap.collect();
                drop(heap);
                if !destroyable {
                    // Delete semantics: the survivors migrated to the (re-created)
                    // backing heap and are still usable.
                    for p in blocks {
                        // SAFETY: still live; freed once.
                        unsafe {
                            assert_eq!(p.as_ptr().read(), 0xA5);
                            rs_alloc::capi::free::free(p.as_ptr());
                        }
                    }
                }
            })
            .join()
            .unwrap();
        }
    });
}

/// Teardown followed by drop releases a handle-owned box once: heaps alive
/// at the same time afterwards have distinct boxes.
#[test]
fn teardown_and_drop_release_the_box_once() {
    with_watchdog(
        "teardown_and_drop_release_the_box_once",
        teardown_and_drop_release_the_box_once_body,
    );
}

fn teardown_and_drop_release_the_box_once_body() {
    for _ in 0..4 {
        std::thread::spawn(|| {
            let heap = Heap::new();
            // Gives teardown a live page to abandon; on failure the heap is
            // empty and teardown and drop still run.
            let _ = heap.alloc(layout(64));
            thread_done();
            drop(heap);
        })
        .join()
        .unwrap();
    }
    // Each thread holds a backing heap and an extra heap across the
    // barrier. A duplicate cache entry can give two of them the same box.
    let barrier = Arc::new(Barrier::new(LIVE + 1));
    let hs: Vec<_> = (0..LIVE)
        .map(|_| {
            let b = barrier.clone();
            std::thread::spawn(move || {
                let backing = rs_alloc::capi::init::heap_get_default();
                let extra = rs_alloc::capi::init::create_heap(0, false, 0);
                assert!(!backing.is_null() && !extra.is_null());
                b.wait(); // all alive at once
                b.wait();
                // SAFETY: a live first-class heap of this thread, not the
                // backing one, deleted once.
                unsafe { rs_alloc::capi::init::heap_delete(extra) };
                (backing as usize, extra as usize)
            })
        })
        .collect();
    barrier.wait();
    barrier.wait();
    let mut all: Vec<usize> = Vec::new();
    for h in hs {
        let (a, b) = h.join().unwrap();
        all.push(a);
        all.push(b);
    }
    let n = all.len();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), n, "two live heaps share one heap box");
}
