//! Cross-thread frees racing with `heap_delete` must reach the backing heap
//! or be collected before the old heap is released.
//!
//! The first free into a full page from another thread goes to the owning
//! heap's delayed list, so one can push to the old heap's list until the
//! page names the backing heap. The test frees small, large and huge blocks
//! remotely while deleting the heap, then checks that a forced collect
//! leaves no page or huge segment.
//!
//! This test needs its own binary because other allocations can change the
//! backing heap's live span count.

use rs_alloc::testing::{alloc, free, heap, init};
use std::sync::{Arc, Barrier};

/// Pages of Normal segments, and pages of Huge segments, in the calling
/// thread's backing heap.
fn backing_counts() -> (usize, usize) {
    // SAFETY: the calling thread's own backing heap, read on that thread.
    unsafe {
        let h = (*init::heap_get_backing()).heap_ptr();
        let (mut used, mut huge) = (0usize, 0usize);
        for q in (*h).pages() {
            let mut p = q.first();
            while !p.is_null() {
                let s = rs_alloc::testing::segment::ptr_segment(p.cast());
                if (*s).kind == rs_alloc::testing::segment::SegmentKind::Huge {
                    huge += 1;
                } else {
                    used += 1;
                }
                p = (*p).next;
            }
        }
        (used, huge)
    }
}

/// Small blocks kept live in the heap being deleted.
const BALLAST: usize = 2000;

fn race(size: usize, per_iter: usize, iters: usize) {
    for it in 0..iters {
        let h = init::create_heap(0, false, 0);
        assert!(!h.is_null());
        let blocks: Vec<usize> = (0..per_iter)
            .map(|_| {
                // SAFETY: `h` is a live heap of this thread.
                let p = unsafe { alloc::heap_malloc(alloc::heap_of(h), size) };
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
                let p = unsafe { alloc::heap_malloc(alloc::heap_of(h), 16 + (i % 400) * 40) };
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
                unsafe { free::free(p as *mut u8) };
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
            unsafe { free::free(p as *mut u8) };
        }
        // Every block is freed: a forced collect must leave nothing carved.
        heap::collect(true);
        heap::collect(true);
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
    unsafe { free::free(alloc::malloc(64)) };
    // Small blocks fill their pages, which move to the full queue and take
    // the first remote free of each on the heap's delayed list.
    race(64, 4096, 300);
    race(200 << 10, 64, 300);
    race(33 << 20, 8, 40);
}
