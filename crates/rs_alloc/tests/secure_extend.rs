//! Under `secure` a fresh page hands out its blocks in random order
//! (`mi_page_free_list_extend_secure`), each block exactly once.
#![cfg(feature = "secure")]

use rs_alloc::api::free;
use rs_alloc::tooling::mimalloc::Heap;
use rs_alloc::tooling::page::PADDING_SIZE;

/// `MI_MAX_EXTEND_SIZE`: one extend stays inside one aligned 8 KiB run.
const MAX_EXTEND_SIZE: usize = 8 * 1024;

#[test]
fn fresh_page_order_is_randomized() {
    let h = Heap::new().expect("a heap");
    // 64-byte blocks: the first extend links at least `MI_MIN_EXTEND`, 32
    // of them, so the first 32 allocations come from it.
    let n = 32;
    let blocks: Vec<*mut u8> = (0..n).map(|_| h.malloc(64 - PADDING_SIZE)).collect();
    assert!(blocks.iter().all(|b| !b.is_null()));
    let mut addrs: Vec<usize> = blocks.iter().map(|b| b.addr()).collect();
    assert!(
        addrs.windows(2).any(|w| w[1] < w[0]),
        "fresh page served in address order"
    );
    addrs.sort_unstable();
    addrs.dedup();
    assert_eq!(addrs.len(), n, "a block was handed out twice");
    assert!(
        addrs.iter().all(|a| (a - addrs[0]).is_multiple_of(64)),
        "blocks of different pages"
    );
    assert!(
        addrs[n - 1] - addrs[0] < MAX_EXTEND_SIZE,
        "blocks outside one extend"
    );
    for b in blocks {
        // SAFETY: live, freed once.
        unsafe { free(b) };
    }
    h.delete();
}
