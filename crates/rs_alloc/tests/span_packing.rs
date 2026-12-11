//! Large blocks up to `LARGE_OBJ_SIZE_MAX` are exact-slice spans in shared
//! segments; one byte more is a dedicated huge segment. The observable is the
//! segment base address: allocations whose slice counts sum within
//! `USABLE_SLICES` must come from ONE segment.

use rs_alloc::testing::alloc::malloc;
use rs_alloc::testing::free::{free, usable_size};
use rs_alloc::testing::types::{SEGMENT_SIZE, SEGMENT_SLICE_SIZE};

fn segment_base(p: *mut u8) -> usize {
    p as usize & !(SEGMENT_SIZE - 1)
}

/// Allocate, verify usability, and prove co-tenancy in one segment.
fn assert_share_one_segment(sizes: &[usize]) {
    let blocks: Vec<*mut u8> = sizes
        .iter()
        .map(|&n| {
            let p = malloc(n);
            assert!(!p.is_null(), "malloc({n}) failed");
            // SAFETY: fresh block of at least n bytes from this allocator.
            unsafe {
                assert!(usable_size(p) >= n, "usable_size below request for {n}");
                // Touch both ends so the span is really backed.
                *p = 0xAB;
                *p.add(n - 1) = 0xCD;
            }
            p
        })
        .collect();
    let bases: Vec<usize> = blocks.iter().map(|&p| segment_base(p)).collect();
    for (i, &b) in bases.iter().enumerate() {
        assert_eq!(
            b, bases[0],
            "block {i} ({} bytes) landed in a different segment — span routing \
             regressed to dedicated reservations (the segment tax)",
            sizes[i]
        );
    }
    for (&p, &n) in blocks.iter().zip(sizes) {
        // SAFETY: allocated above, ends still hold the pattern, freed once.
        unsafe {
            assert_eq!(*p, 0xAB);
            assert_eq!(*p.add(n - 1), 0xCD);
            free(p);
        }
    }
}

/// A block of half a segment (16 MiB, 256 slices on 64-bit) leaves a tail
/// that a block an eighth of that smaller (14 MiB, 224 slices; a large page
/// is a whole number of medium pages)
/// shares.
#[test]
fn half_segment_tail_is_usable() {
    // The blocks are those sizes with their padding.
    let pad = rs_alloc::testing::types::PADDING_SIZE;
    let half = SEGMENT_SIZE / 2;
    assert_share_one_segment(&[half - pad, half - SEGMENT_SIZE / 16 - pad]);
}

/// The routing boundary itself: `LARGE_OBJ_SIZE_MAX` is served in-segment.
#[test]
fn largest_large_block_is_a_span() {
    let n = rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX;
    let p = malloc(n);
    assert!(!p.is_null(), "malloc(LARGE_OBJ_SIZE_MAX) failed");
    // SAFETY: fresh block of n bytes.
    unsafe {
        assert!(usable_size(p) >= n);
        *p = 0x5A;
        *p.add(n - 1) = 0xA5;
        assert!(
            p as usize - segment_base(p) >= SEGMENT_SLICE_SIZE,
            "the largest large block was not carved past a segment header"
        );
        assert_eq!(*p, 0x5A);
        assert_eq!(*p.add(n - 1), 0xA5);
        free(p);
    }
}

/// One past the boundary must still work (dedicated huge segment) — the
/// routing cliff exists, but nothing falls off it.
#[test]
fn one_past_the_boundary_is_huge_and_correct() {
    let n = rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX + 1;
    let p = malloc(n);
    assert!(!p.is_null(), "malloc(LARGE_OBJ_SIZE_MAX + 1) failed");
    // SAFETY: fresh block of n bytes.
    unsafe {
        assert!(usable_size(p) >= n);
        *p = 0x11;
        *p.add(n - 1) = 0x22;
        assert_eq!(*p, 0x11);
        assert_eq!(*p.add(n - 1), 0x22);
        free(p);
    }
}
