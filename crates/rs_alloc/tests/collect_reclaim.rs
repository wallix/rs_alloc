//! A forced collect reclaims the abandoned segments only on the main
//! thread's backing heap (`force_main` in `mi_heap_collect_ex`). Without the
//! test harness, whose tests run off the main thread: `main` runs on the
//! thread that loaded the allocator, or else is the first to make a heap.
//!
//! Native only: under miri's mock backend a thread's exit hook never runs,
//! so nothing is abandoned.

#[cfg(miri)]
fn main() {}

#[cfg(not(miri))]
fn main() {
    native::only_the_main_threads_forced_collect_reclaims();
    println!("collect_reclaim: ok");
}

#[cfg(not(miri))]
mod native {
    use rs_alloc::testing::{alloc, free, heap, init, options, segment};
    use std::sync::atomic::Ordering;

    const MAX_SEGMENT_RECLAIM: usize = 21;

    /// `thread_id` of the segment of the live block `p`.
    fn owner_of(p: usize) -> usize {
        let seg = segment::ptr_segment(p as *mut u8);
        // SAFETY: `p` is a live block, so its segment is mapped.
        unsafe { (*seg).thread_id.load(Ordering::Acquire) }
    }

    pub fn only_the_main_threads_forced_collect_reclaims() {
        // This thread is the main thread.
        let _ = init::heap_get_default();
        let sp = init::subproc_new();
        // No reclaim on allocation: only a collect may take the segment.
        options::option_set(MAX_SEGMENT_RECLAIM, 0);
        let (p, q) = std::thread::spawn(move || {
            init::subproc_add_current_thread(sp);
            let (p, q) = (alloc::malloc(100), alloc::malloc(100));
            assert!(!p.is_null() && !q.is_null());
            (p as usize, q as usize)
        })
        .join()
        .unwrap();
        assert_eq!(owner_of(p), 0, "setup: the segment was not abandoned");
        let owner = std::thread::spawn(move || {
            init::subproc_add_current_thread(sp);
            let _ = init::heap_get_default();
            heap::collect(true);
            owner_of(p)
        })
        .join()
        .unwrap();
        assert_eq!(owner, 0, "a forced collect reclaimed off the main thread");
        init::subproc_add_current_thread(sp);
        heap::collect(true);
        assert_eq!(
            owner_of(p),
            init::thread_id(),
            "the main thread's forced collect did not reclaim"
        );
        options::option_set(MAX_SEGMENT_RECLAIM, 10);
        // SAFETY: each block is live and freed once.
        unsafe {
            free::free(p as *mut u8);
            free::free(q as *mut u8);
        }
    }
}
