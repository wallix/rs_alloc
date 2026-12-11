//! A block visitor runs between borrows of the heap it walks, and may free
//! and collect: the walk reads no page that the visitor released. Under
//! Miri, Stacked and Tree Borrows.

use core::ptr::NonNull;

use rs_alloc::testing::heap::Heap;
use rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX;
use rs_alloc::testing::{alloc, free, heap, init, options};

/// Two huge blocks, each the one block of a page in a segment of its own,
/// in one queue. The visitor frees the other block when it is shown the
/// first page: the other page and its segment are released, and the walk
/// goes on without them.
fn visitor_that_frees_the_next_page() {
    options::option_set(23, 0); // arena_reserve: segments straight from the OS
    let size = LARGE_OBJ_SIZE_MAX + 4096;
    let (a, b) = (alloc::malloc(size), alloc::malloc(size));
    assert!(!a.is_null() && !b.is_null());
    let mut seen = 0;
    let mut kept: *mut u8 = core::ptr::null_mut();
    let heap = NonNull::new(init::box_heap(init::heap_get_default())).unwrap();
    // SAFETY: the thread's live default heap, borrowed by nothing. The
    // visitor frees a live block once, and not the one it is shown.
    let done = unsafe {
        Heap::visit_blocks(heap, true, &mut |area, block, _| {
            if block.is_null() && (area.blocks == a || area.blocks == b) {
                seen += 1;
                if kept.is_null() {
                    kept = area.blocks;
                    let other = if area.blocks == a { b } else { a };
                    free::free(other);
                    heap::collect(true);
                }
            }
            true
        })
    };
    assert!(done);
    assert_eq!(seen, 1, "the freed page was visited");
    // SAFETY: the block the visitor kept, live, freed once.
    unsafe { free::free(kept) };
}

#[test]
fn a_visitor_may_free_the_next_page() {
    std::thread::spawn(visitor_that_frees_the_next_page)
        .join()
        .unwrap();
}
