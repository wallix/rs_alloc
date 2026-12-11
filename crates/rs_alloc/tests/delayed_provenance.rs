//! A heap's delayed list can link pages from independent OS reservations.

use core::sync::atomic::AtomicPtr;
use rs_alloc::testing::{alloc, free, heap, init, options, segment};

#[test]
fn delayed_list_spans_reservations() {
    options::option_set(27, 1); // disallow_arena_alloc
    let a = alloc::malloc(64);
    let heap = init::create_heap(0, true, 0);
    // SAFETY: this thread owns both heaps. Delete transfers b's page to the
    // backing heap. The worker frees each block once, then the owner drains.
    // `b` is huge, so it has a reservation of its own: the heaps of a thread
    // share their segments.
    unsafe {
        let b = alloc::heap_malloc(
            alloc::heap_of(heap),
            rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX + 1,
        );
        assert!(!a.is_null() && !b.is_null());
        assert_ne!(segment::ptr_segment(a), segment::ptr_segment(b));
        init::heap_delete(heap);
        let blocks = [AtomicPtr::new(a), AtomicPtr::new(b)];
        std::thread::spawn(move || {
            for block in blocks {
                free::free(block.into_inner());
            }
        })
        .join()
        .unwrap();

        // Both first remote frees went to the same list. Walk it through
        // the decoded successors, giving every block back, while the owner
        // still holds it.
        let list = &(*init::heap_get_backing()).delayed_list();
        let mut seen = Vec::new();
        assert!(!list.drain_for_test(|blk| {
            seen.push(blk.as_ptr());
            Err(blk)
        }));
        assert_eq!(seen, [b.cast(), a.cast()]);
        heap::collect(true);
    }
}
