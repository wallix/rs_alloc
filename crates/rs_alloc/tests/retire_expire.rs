//! A kept empty page ages out (`_mi_page_retire`, `_mi_heap_collect_retired`).
//!
//! Its own binary: it raises `generic_collect` so only the expiry, not the
//! periodic collect, can retire the page.

use rs_alloc::testing::{alloc, free, init, options};

#[test]
fn a_kept_empty_page_is_retired_after_its_cycles() {
    options::option_set(options::GENERIC_COLLECT, 1_000_000);
    let h = init::create_heap(0, true, 0);
    // SAFETY: this thread owns `h` and destroys it last.
    unsafe {
        let heap = (*h).heap_ptr();
        // The sole page of its bin empties: kept, not retired.
        let p = alloc::heap_malloc(alloc::heap_of(h), 64);
        assert!(!p.is_null());
        free::free(p);
        let kept = (*heap).stats().pages_retired;
        // Fresh pages of other bins, each one a `collect_retired` tick.
        let mut fresh = 0;
        for i in 0..64usize {
            // Bin sizes, padding included.
            let size = 128 + i * 64 - rs_alloc::testing::types::PADDING_SIZE;
            let before = (*heap).stats().pages_retired;
            let q = alloc::heap_malloc(alloc::heap_of(h), size);
            assert!(!q.is_null());
            free::free(q);
            fresh += 1;
            if (*heap).stats().pages_retired > before {
                break;
            }
        }
        assert!(
            (*heap).stats().pages_retired > kept,
            "a kept empty page must be retired once its count runs out"
        );
        assert!(
            fresh >= 16,
            "retired after {fresh} fresh pages, before its 16 cycles"
        );
        init::heap_destroy(h);
    }
}
