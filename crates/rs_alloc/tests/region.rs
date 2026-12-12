//! `rs_alloc::fixed`: a `Region` given once, in its own process, and the
//! sizing functions at their edges.
//!
//! The fixed backend registers exactly one region per process, and the unit
//! tests in `prim::fixed` already own that registration. This file is a
//! separate test binary, so `give` can succeed here and the outcome — the
//! usable bytes it returns, the refusal of a second call, the refusal of a
//! second region — is asserted rather than order-dependent.
//!
//! On the host the fixed backend is inert (the OS backend serves the
//! allocator), so registering a region here changes nothing else. The
//! regions are zeroed statics of a few slices of this build's geometry:
//! `.bss` that is never touched. Not under Miri, which would allocate them.
#![cfg(not(miri))]

use rs_alloc::fixed::{
    ARENA_SLICE_SIZE, FERR_REGISTERED, LARGEST_SHARED_ALLOC, MIN_REGION, REGION_ALIGN, Region,
    good_region_size, region_for, region_for_allocs, shape_of, singleton_slices, usable_bytes,
};

/// The smallest region serving three slices of pages.
const N: usize = region_for(3 * ARENA_SLICE_SIZE);

/// A plain `static`, exactly as a firmware declares it: slice-aligned, so
/// the base costs nothing, and `size_of` is the heap it serves.
static HEAP: Region<N> = Region::new();
static OTHER: Region<MIN_REGION> = Region::new();

#[test]
fn a_region_given_once_serves_exactly_what_its_size_says() {
    assert_eq!(N % ARENA_SLICE_SIZE, 0, "whole slices");
    const { assert!(Region::<N>::USABLE >= 3 * ARENA_SLICE_SIZE) };
    assert_eq!(good_region_size(N + ARENA_SLICE_SIZE / 2), N);
    assert_eq!(
        core::mem::size_of::<Region<N>>(),
        N,
        "no padding: whole slices"
    );
    assert_eq!(
        core::mem::align_of::<Region<N>>(),
        REGION_ALIGN,
        "a slice: the page map indexes slices by address"
    );
    assert_eq!(REGION_ALIGN, ARENA_SLICE_SIZE);

    let (heap, other): (&'static Region<N>, &'static Region<MIN_REGION>) = (&HEAP, &OTHER);

    // On the grid by construction, so the real-base answer IS the aligned
    // answer, wherever the linker put it -- and this test does not get to
    // choose where that is, which is the point.
    let base = core::ptr::from_ref(heap).addr();
    assert_eq!(base % REGION_ALIGN, 0);
    assert_eq!(heap.usable(), Region::<N>::USABLE);
    assert_eq!(usable_bytes(base, N), usable_bytes(0, N));

    // The handoff returns what the core can make of it.
    let usable = heap.give().expect("first give of an exact region");
    assert_eq!(usable, Region::<N>::USABLE);

    // Given once: a second call is refused without touching the bytes.
    assert_eq!(heap.give(), Err(FERR_REGISTERED));

    // And so is any other region: one heap per program.
    assert_eq!(other.give(), Err(FERR_REGISTERED));
}

/// `singleton_slices(MAX)` is unrepresentable (`usize::MAX`), not an
/// overflow, and not 0 (which already means "shares a page").
#[test]
fn singleton_slices_max_is_unrepresentable() {
    let r = std::panic::catch_unwind(|| singleton_slices(usize::MAX));
    assert!(r.is_ok(), "singleton_slices(MAX) panicked");
    let n = r.unwrap();
    assert_ne!(n, 0, "singleton_slices(MAX) = 0 would lie as 'shares'");
    assert_eq!(n, usize::MAX);
    assert_eq!(singleton_slices(0), 0);
    assert_eq!(singleton_slices(LARGEST_SHARED_ALLOC), 0);
    assert_ne!(singleton_slices(LARGEST_SHARED_ALLOC + 1), 0);
    let r = std::panic::catch_unwind(|| shape_of(usize::MAX));
    assert!(r.is_ok(), "shape_of(MAX) panicked");
    let shape = r.unwrap();
    assert_eq!(shape.singleton_slices, n);
    assert!(!shape.from_arena);
}

/// `region_for(MAX)` and `region_for_allocs(MAX, _)` are 0, not an
/// overflow; a need of nothing is still the smallest working region.
#[test]
fn region_for_max_is_zero() {
    let r = std::panic::catch_unwind(|| region_for(usize::MAX));
    assert!(r.is_ok(), "region_for(MAX) panicked");
    assert_eq!(r.unwrap(), 0);
    assert_eq!(region_for(0), MIN_REGION);
    assert_eq!(usable_bytes(0, MIN_REGION), ARENA_SLICE_SIZE);
    for (size, count) in [(usize::MAX, 1), (1, usize::MAX), (64 * 1024, usize::MAX)] {
        let r = std::panic::catch_unwind(|| region_for_allocs(size, count));
        assert!(r.is_ok(), "region_for_allocs({size}, {count}) panicked");
        assert_eq!(r.unwrap(), 0, "region_for_allocs({size}, {count})");
    }
    assert_eq!(region_for_allocs(64, 0), MIN_REGION);
    assert_eq!(good_region_size(MIN_REGION - 1), 0);
    assert_eq!(good_region_size(MIN_REGION), MIN_REGION);
}
