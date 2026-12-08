//! A thread-local `Heap` dropped by TLS destructors after the allocator's
//! exit hook has torn down its thread keeps a valid box until the drop,
//! which releases it once.
//!
//! Without `__cxa_thread_atexit_impl`, std registers TLS destructors under
//! a pthread key. musl runs key destructors in index order. This test has
//! its own binary so it can use rs_alloc as the global allocator: the first
//! allocation creates its key before a thread-local with a destructor is
//! touched, so teardown runs before the `Heap` drops. glibc runs std's TLS
//! destructors before any key destructor, so CI runs this test on
//! x86_64-unknown-linux-musl.

use core::alloc::Layout;
use rs_alloc_api::Heap;
use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Duration;

#[global_allocator]
static G: rs_alloc_api::RsAlloc = rs_alloc_api::RsAlloc;

thread_local! {
    static TLS_HEAP: RefCell<Option<Heap>> = const { RefCell::new(None) };
}

/// A heap box released while its handle lives can hang the threads. Limit
/// the wait to 60 seconds.
fn with_watchdog(f: impl FnOnce() + Send + 'static) {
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
            panic!("no progress in 60 s (a released heap box reused?)")
        }
    }
}

#[test]
fn thread_local_heap_dropped_by_tls_destructors() {
    with_watchdog(|| {
        for _ in 0..20 {
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    std::thread::spawn(|| {
                        TLS_HEAP.with(|slot| {
                            let heap = Heap::new();
                            // Only needs the heap to own a page.
                            heap.alloc(Layout::from_size_align(64, 8).unwrap()).unwrap();
                            *slot.borrow_mut() = Some(heap);
                        });
                        std::hint::black_box(vec![1u8; 1000]);
                    })
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
        }
    });
}
