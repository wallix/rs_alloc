//! Under `secure` a fresh page hands out its blocks in random order
//! (`mi_page_free_list_extend_secure`), each block exactly once.
#![cfg(feature = "secure")]

use rs_alloc::testing::types::{PADDING_SIZE, SMALL_PAGE_SIZE};
use rs_alloc::testing::{alloc, free, init, segment};

#[test]
fn fresh_page_order_is_randomized() {
    let h = init::create_heap(0, true, 0);
    // SAFETY: this thread owns `h`; every block is freed before the destroy.
    unsafe {
        // 64-byte blocks: the first extend links 4 KiB, 64 blocks, or the
        // whole page when it holds fewer after its start offset.
        let n = (segment::page_start_offset(0, 64, SMALL_PAGE_SIZE)..SMALL_PAGE_SIZE)
            .step_by(64)
            .count()
            .min(64);
        let blocks: Vec<*mut u8> = (0..n)
            .map(|_| alloc::heap_malloc(alloc::heap_of(h), 64 - PADDING_SIZE))
            .collect();
        let mut addrs: Vec<usize> = blocks.iter().map(|b| b.addr()).collect();
        assert!(
            addrs.windows(2).any(|w| w[1] < w[0]),
            "fresh page served in address order"
        );
        addrs.sort_unstable();
        addrs.dedup();
        assert_eq!(addrs.len(), n, "a block was handed out twice");
        assert_eq!(
            addrs[n - 1] - addrs[0],
            (n - 1) * 64,
            "blocks outside one extend"
        );
        for b in blocks {
            free::free(b);
        }
        init::heap_destroy(h);
    }
}
