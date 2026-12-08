//! An abandoned-block visitor can allocate, force a collection and visit
//! again. Unwinding restores its segments for adoption.

use rs_alloc::{alloc, init};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

/// Serialize the tests so each can account for its own `ABANDONED_COUNT` changes.
static SERIAL: Mutex<()> = Mutex::new(());

/// Leave a block live when a thread of `sp` exits, abandoning its segment
/// to `sp`. Return the block's address.
fn abandon_one_block(sp: usize) -> usize {
    std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let p = alloc::malloc(100);
        assert!(!p.is_null());
        p as usize
    })
    .join()
    .unwrap()
}

/// How many times a visit of `sp` reports the block at `addr`.
fn times_visited(sp: usize, addr: usize) -> usize {
    let mut n = 0usize;
    init::abandoned_visit_blocks(sp, -1, true, &mut |_a, b, _s| {
        n += usize::from(b as usize == addr);
        true
    });
    n
}

#[test]
#[cfg_attr(miri, ignore = "the miri mock's thread-exit destructors never fire")]
fn visit_callback_allocates_and_collects() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let sp = init::subproc_new();
    let leaked = abandon_one_block(sp);

    // Reclaim on a thread of `sp` uses the list being visited. Bound the
    // wait in case the callback deadlocks on its lock.
    let (tx, rx) = mpsc::channel();
    let visitor = std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let mut seen = 0usize;
        let mut nested = 0usize;
        let ok = init::abandoned_visit_blocks(sp, -1, true, &mut |_a, b, _s| {
            if b as usize == leaked {
                seen += 1;
                let q = alloc::malloc(64);
                assert!(!q.is_null());
                // SAFETY: allocated just above, freed once.
                unsafe { alloc::free(q) };
                alloc::collect(true);
                // The outer visit still holds the only abandoned segment.
                init::abandoned_visit_blocks(sp, -1, true, &mut |_, b, _| {
                    nested += usize::from(!b.is_null());
                    true
                });
            }
            true
        });
        tx.send((ok, seen, nested)).unwrap();
    });
    let (ok, seen, nested) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("visit thread did not report within 60 s (deadlock or panic)");
    visitor.join().unwrap();
    assert!(ok);
    assert_eq!(seen, 1, "the leaked block was not visited exactly once");
    assert_eq!(nested, 0);

    // The callback could not reclaim the detached segment. Reattachment
    // makes its block visible again.
    assert_eq!(
        times_visited(sp, leaked),
        1,
        "the visited segments were not re-attached"
    );
    // SAFETY: still live (abandoned, not freed), freed once.
    unsafe { alloc::free(leaked as *mut u8) };
}

/// With `panic = "unwind"`, the guard must restore the list or its segments
/// leak while still counted in `ABANDONED_COUNT`.
#[test]
#[cfg_attr(miri, ignore = "the miri mock's thread-exit destructors never fire")]
fn panicking_visitor_leaves_the_segments_adoptable() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let sp = init::subproc_new();
    let leaked = abandon_one_block(sp);
    let abandoned = init::ABANDONED_COUNT.load(Ordering::Relaxed);

    let r = catch_unwind(AssertUnwindSafe(|| {
        init::abandoned_visit_blocks(sp, -1, true, &mut |_a, b, _s| {
            assert!(b as usize != leaked, "visitor panics on the leaked block");
            true
        })
    }));
    assert!(r.is_err(), "the visitor did not panic");
    assert_eq!(
        times_visited(sp, leaked),
        1,
        "the visited segments were not re-attached"
    );

    // A forced collection reclaims orphans in `sp`. Once this thread frees
    // the block, it can exit without abandoning the segment again.
    let after_adopt = std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let q = alloc::malloc(64);
        assert!(!q.is_null());
        // SAFETY: allocated just above, freed once.
        unsafe { alloc::free(q) };
        alloc::collect(true);
        let n = times_visited(sp, leaked);
        // SAFETY: still live (adopted, not freed), freed once.
        unsafe { alloc::free(leaked as *mut u8) };
        n
    })
    .join()
    .unwrap();
    assert_eq!(after_adopt, 0, "the segment was not adoptable");
    assert_eq!(
        init::ABANDONED_COUNT.load(Ordering::Relaxed),
        abandoned - 1,
        "ABANDONED_COUNT does not match the segments abandoned"
    );
}
