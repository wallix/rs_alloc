//! Cross-thread frees racing with `heap_delete` must reach the backing heap
//! or be collected before the old heap is released.
//!
//! Large and huge single-block pages keep DELAYED, so a remote free can push
//! to the old heap's delayed list after `collect_for_teardown` drains it.
//! The test frees such blocks remotely while deleting the heap, then checks
//! that a forced collect leaves no span or huge segment carved.
//!
//! This test needs its own binary because other allocations can change the
//! backing heap's live span count.

use rs_alloc::{alloc, init};
use std::sync::{Arc, Barrier};

/// Live spans and huge segments the calling thread's backing heap holds.
fn backing_counts() -> (usize, usize) {
    // SAFETY: the calling thread's own backing heap, read on that thread.
    unsafe {
        let h = (*init::backing_heap()).heap.get();
        let mut used = 0usize;
        let mut s = (*h).segments;
        while !s.is_null() {
            used += (*s).used_pages as usize;
            s = (*s).next;
        }
        let mut huge = 0usize;
        let mut s = (*h).huge_segments;
        while !s.is_null() {
            huge += 1;
            s = (*s).next;
        }
        (used, huge)
    }
}

/// Small blocks kept live in the heap being deleted.
const BALLAST: usize = 2000;

fn race(size: usize, per_iter: usize, iters: usize) {
    for it in 0..iters {
        let h = init::create_heap(0, false, -1);
        assert!(!h.is_null());
        let blocks: Vec<usize> = (0..per_iter)
            .map(|_| {
                // SAFETY: `h` is a live heap of this thread.
                let p = unsafe { alloc::heap_malloc(h, size) };
                assert!(!p.is_null());
                // SAFETY: `size` bytes we own.
                unsafe { p.write(1) };
                p as usize
            })
            .collect();
        // Collection and adoption walk these live pages, widening the window
        // for a remote free to reach the old list after the first drain.
        let ballast: Vec<usize> = (0..BALLAST)
            .map(|i| {
                // SAFETY: `h` is a live heap of this thread.
                let p = unsafe { alloc::heap_malloc(h, 16 + (i % 400) * 40) };
                assert!(!p.is_null());
                p as usize
            })
            .collect();
        let barrier = Arc::new(Barrier::new(2));
        let b2 = barrier.clone();
        let t = std::thread::spawn(move || {
            b2.wait();
            for p in blocks {
                // SAFETY: allocated above, freed once (cross-thread).
                unsafe { alloc::free(p as *mut u8) };
            }
        });
        barrier.wait();
        for _ in 0..(it % 50) * 20 {
            std::hint::spin_loop();
        }
        // SAFETY: a live first-class heap of this thread, used never again.
        unsafe { init::heap_delete(h) };
        t.join().unwrap();
        for p in ballast {
            // SAFETY: allocated above, freed once (its page is backing's now).
            unsafe { alloc::free(p as *mut u8) };
        }
        // Every block is freed: a forced collect must leave nothing carved.
        alloc::collect(true);
        alloc::collect(true);
        let (used, huge) = backing_counts();
        assert_eq!(
            (used, huge),
            (0, 0),
            "iteration {it}: cross-thread frees racing heap_delete were lost"
        );
    }
}

#[cfg_attr(miri, ignore)] // hundreds of 200 KiB and 33 MiB blocks
#[test]
fn heap_delete_loses_no_racing_remote_free() {
    // SAFETY: allocated and freed here; makes sure the backing heap exists.
    unsafe { alloc::free(alloc::malloc(64)) };
    race(200 << 10, 64, 300);
    race(33 << 20, 8, 40);
}
