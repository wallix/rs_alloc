//! `n` small round trips (`malloc(size)` then `free`) on the v3 core, for
//! `bench/v3-roundtrip.sh` to count under callgrind beside upstream's
//! (`roundtrip.c`).

use std::hint::black_box;

#[cfg(not(feature = "global"))]
use rs_alloc::tooling::mimalloc as api;

#[cfg(feature = "global")]
#[global_allocator]
static ALLOC: rs_alloc_api::RsAlloc = rs_alloc_api::RsAlloc;

#[inline(always)]
fn roundtrip(size: usize) {
    #[cfg(feature = "global")]
    {
        // SAFETY: main validates the nonzero size and alignment before
        // timing either arm, including the doubled size for growth.
        // black_box returns its input. Use the current layout at each
        // step and free the final successful allocation once.
        unsafe {
            let layout = std::alloc::Layout::from_size_align_unchecked(size, 8);
            let p = if cfg!(feature = "zeroed") {
                std::alloc::alloc_zeroed(layout)
            } else {
                std::alloc::alloc(layout)
            };
            assert!(!p.is_null());
            #[cfg(feature = "grow")]
            let (p, layout) = (
                std::alloc::realloc(black_box(p), layout, 2 * size),
                std::alloc::Layout::from_size_align_unchecked(2 * size, 8),
            );
            #[cfg(feature = "grow")]
            assert!(!p.is_null());
            std::alloc::dealloc(black_box(p), layout);
        }
    }
    #[cfg(not(feature = "global"))]
    {
        let p = if cfg!(feature = "zeroed") {
            api::zalloc(size)
        } else {
            api::malloc(size)
        };
        assert!(!p.is_null());
        #[cfg(feature = "grow")]
        // SAFETY: p is live and not used again after the resize.
        let p = unsafe { api::realloc(black_box(p), 2 * size) };
        #[cfg(feature = "grow")]
        assert!(!p.is_null());
        // SAFETY: a block just allocated, freed once.
        unsafe { api::free(black_box(p)) };
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let n: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(1000);
    let size: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(32);
    assert_ne!(size, 0);
    std::alloc::Layout::from_size_align(size, 8).unwrap();
    #[cfg(feature = "grow")]
    std::alloc::Layout::from_size_align(size.checked_mul(2).unwrap(), 8).unwrap();
    // Warm up: the thread's theap and a page.
    roundtrip(size);
    for _ in 0..n {
        roundtrip(black_box(size));
    }
}
