//! `_mi_thread_done` on the main thread: its other heaps are deleted into
//! the main heap, which is neither abandoned nor freed and stays the default
//! heap (`_mi_thread_heap_done`'s `heap != &_mi_heap_main`). Without the
//! test harness, whose tests run off the main thread.
//!
//! Native only: under miri's mock backend a thread's exit hook never runs.

#[cfg(miri)]
fn main() {}

#[cfg(not(miri))]
fn main() {
    native::the_main_heap_outlives_thread_done();
    println!("main_thread_done: ok");
}

#[cfg(not(miri))]
mod native {
    use rs_alloc::testing::{alloc, free, init, segment};
    use std::sync::atomic::Ordering;

    /// `thread_id` of the segment of the live block `p`; 0 when abandoned.
    fn owner_of(p: *mut u8) -> usize {
        let seg = segment::ptr_segment(p);
        // SAFETY: `p` is a live block, so its segment is mapped.
        unsafe { (*seg).thread_id.load(Ordering::Acquire) }
    }

    pub fn the_main_heap_outlives_thread_done() {
        let p = alloc::malloc(100);
        assert!(!p.is_null());
        let main_heap = init::prim_get_default_heap();
        assert_eq!(init::heap_get_backing(), main_heap);
        let h = init::create_heap(0, false, 0);
        // SAFETY: a live heap of this thread.
        let q = unsafe { alloc::heap_malloc(alloc::heap_of(h), 5000) };
        assert!(!q.is_null());

        // Any other thread's end abandons its heap.
        let leaked = std::thread::spawn(|| alloc::malloc(100) as usize)
            .join()
            .unwrap() as *mut u8;
        assert_eq!(owner_of(leaked), 0, "a thread's exit did not abandon");

        // SAFETY: no handle to a heap of this thread is used afterwards.
        unsafe { init::thread_done() };
        assert_eq!(
            init::prim_get_default_heap(),
            main_heap,
            "the main heap is not the default heap any more"
        );
        assert_eq!(init::heap_get_backing(), main_heap);
        assert_eq!(owner_of(p), init::thread_id(), "the main heap abandoned");
        assert_eq!(
            owner_of(q),
            init::thread_id(),
            "the other heap's page did not move to the main heap"
        );
        // Again, with nothing but the main heap left.
        // SAFETY: no handle to a heap of this thread is used afterwards.
        unsafe { init::thread_done() };
        assert_eq!(init::prim_get_default_heap(), main_heap);

        let r = alloc::malloc(100);
        assert!(!r.is_null());
        // SAFETY: each block is live and freed once.
        unsafe {
            free::free(p);
            free::free(q);
            free::free(r);
            free::free(leaked);
        }
    }
}
