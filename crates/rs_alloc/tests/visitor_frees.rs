//! A block visitor may free and collect: the walk reads no page that the
//! visitor released. Under Miri, Stacked and Tree Borrows.

use rs_alloc::tooling::mimalloc as mi;
use rs_alloc::tooling::page::LARGE_MAX_OBJ_SIZE;

/// Two huge blocks, each the one block of a page of its own; full, the
/// pages are abandoned in the main heap, whose visit shows them. The
/// visitor frees the other block when it is shown the first page: the
/// other page is released, and the walk goes on without it.
fn visitor_that_frees_the_next_page() {
    let size = LARGE_MAX_OBJ_SIZE + 4096;
    let (a, b) = (mi::malloc(size), mi::malloc(size));
    assert!(!a.is_null() && !b.is_null());
    let mut seen = 0;
    let mut kept: *mut u8 = core::ptr::null_mut();
    // The visitor frees a live block once, and not the one it is shown.
    let done = mi::heap_main_visit_blocks(true, |area, block, _| {
        let start = area.blocks.cast::<u8>();
        if block.is_null() && (start == a || start == b) {
            seen += 1;
            if kept.is_null() {
                kept = start;
                let other = if start == a { b } else { a };
                // SAFETY: a live block, freed once.
                unsafe { mi::free(other) };
                mi::collect(true);
            }
        }
        true
    });
    assert!(done);
    assert_eq!(seen, 1, "the freed page was visited");
    // SAFETY: the block the visitor kept, live, freed once.
    unsafe { mi::free(kept) };
}

#[test]
fn a_visitor_may_free_the_next_page() {
    std::thread::spawn(visitor_that_frees_the_next_page)
        .join()
        .unwrap();
}

/// The page of the live block `p`.
fn page_of(p: *mut u8) -> usize {
    rs_alloc::tooling::page_map::safe_ptr_page(p)
        .expect("a block of the allocator")
        .as_ptr() as usize
}

/// Two pages of one size class in the thread's queue of it. The visitor
/// of the thread's theap frees every block of the other page when it is
/// shown the first one, and collects: the other page is freed while the
/// walk holds it as the next, and the walk goes on without it.
fn theap_visitor_that_frees_the_next_page() {
    const SIZE: usize = 1024;
    // Two pages' worth: the first page fills, the second takes the rest.
    let mut blocks: Vec<*mut u8> = Vec::new();
    while blocks
        .iter()
        .map(|&p| page_of(p))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        < 2
    {
        let p = mi::malloc(SIZE);
        assert!(!p.is_null());
        blocks.push(p);
    }
    let (first, second) = (page_of(blocks[0]), page_of(*blocks.last().unwrap()));
    // A free in the full first page brings it back to the size's queue.
    // SAFETY: a live block, freed once.
    unsafe { mi::free(blocks.remove(0)) };
    let mut shown = Vec::new();
    let mut freed = None;
    let done = mi::theap_visit_blocks(false, |area, _, _| {
        let page = page_of(area.blocks.cast());
        if page == first || page == second {
            shown.push(page);
            if freed.is_none() {
                let other = if page == first { second } else { first };
                freed = Some(other);
                blocks.retain(|&p| {
                    let keep = page_of(p) != other;
                    if !keep {
                        // SAFETY: a live block, freed once.
                        unsafe { mi::free(p) };
                    }
                    keep
                });
                mi::collect(true);
            }
        }
        true
    });
    assert!(done);
    assert_eq!(shown.len(), 1, "the freed page was visited");
    for p in blocks {
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
    }
}

#[test]
fn a_theap_visitor_may_free_the_next_page() {
    std::thread::spawn(theap_visitor_that_frees_the_next_page)
        .join()
        .unwrap();
}
