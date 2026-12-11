//! `pages_free_direct` stays in step with the queue fronts after a heap's
//! segments are adopted (`mi_heap_delete` into the backing heap).

use rs_alloc::testing::{alloc, free, heap, init, page, page_queue};

/// Every direct entry is its bin's queue front, or the empty sentinel.
///
/// # Safety
/// `hb` is this thread's live heap.
unsafe fn assert_direct_consistent(hb: *mut init::HeapBox) {
    // SAFETY: owner thread, read only.
    let heap = unsafe { &*(*hb).heap_ptr() };
    for w in 0..page_queue::PAGES_DIRECT {
        let bin = page_queue::bin(w.max(1) * size_of::<usize>());
        let d = heap.direct()[w].as_ptr();
        assert!(
            d == page::empty_page_ptr() || d == heap.pages()[bin].first(),
            "direct[{w}] holds {d:p}, bin {bin} front is {:p}",
            heap.pages()[bin].first()
        );
    }
}

/// The adopt rebuild must not publish the empty ALIGN2W gap bins: with a
/// 64-byte page live, bin 7 would overwrite `direct[6]`, so freeing and
/// retiring the adopted 40-byte page would leave `direct[5]` pointing at the
/// freed span.
#[test]
fn adopted_page_leaves_no_stale_direct_entry() {
    std::thread::spawn(|| {
        // SAFETY: this thread owns both heaps; blocks are freed once.
        unsafe {
            // A 64-byte page makes `direct[7]` non-empty, so the bin 7
            // rebuild does not stop at its own early return.
            let keep = alloc::malloc(64);
            let hb = init::prim_get_default_heap();
            let h = init::create_heap(0, true, 0);
            let p = alloc::heap_malloc(alloc::heap_of(h), 40);
            let pin = alloc::heap_malloc(alloc::heap_of(h), 16);
            init::heap_delete(h);
            assert_direct_consistent(hb);
            free::free(p);
            heap::collect(true);
            assert_direct_consistent(hb);
            free::free(pin);
            free::free(keep);
        }
    })
    .join()
    .unwrap();
}
