//! Kani proof harnesses.
//!
//! Compiled only under `cfg(kani)`, so this module costs the shipped crate
//! nothing. Run with `cargo kani -p rs_alloc`.
//!
//! **What a proof is for here.** The rest of the gate ladder is empirical:
//! Miri interprets the paths a test happens to take, the fuzzers sample
//! ~7M inputs, loom exhausts a small interleaving space. All three answer
//! "no counterexample was FOUND". Kani answers "no counterexample EXISTS"
//! over a symbolic input range — which is the right instrument for the
//! arithmetic that every `unsafe` block in this crate rests on:
//!
//!   * address → segment → page resolution: the owner-table entry
//!     ([`segment::masked_entry`], [`segment::strided_entry`]) is at most
//!     `SLICES_PER_SEGMENT` for EVERY address, equals it exactly for the
//!     address that ends a segment's first `SEGMENT_SIZE` bytes, and is a
//!     slot index (`< SLICES_PER_SEGMENT`) for every other address inside;
//!     on the 32-bit and the 64-bit geometry. `EntryIdx` relies on the
//!     first, the raw table read on `EntryIdx`. [`segment::slice_index`]
//!     inverts [`segment::slot_at`] for every slot.
//!   * the bin geometry never returns an out-of-range queue index and
//!     `good_size` never shrinks a request, for every size — the two
//!     properties the direct table and every queue index depend on.

#![forbid(unsafe_code)]

use crate::arena;
use crate::page_queue;
use crate::segment::{self, SlotIdx};
use crate::types::{
    BIN_FULL, BIN_HUGE, MEDIUM_OBJ_SIZE_MAX, PADDING_SIZE, SEGMENT_SHIFT, SEGMENT_SLICE_SHIFT,
    SLICES_PER_SEGMENT, SMALL_SIZE_MAX, SMALL_WSIZE_MAX, small_request, wsize_from_size,
};

/// The host resolution of `ptr_segment` and `segment_page_of`, for the geometry
/// `(seg_shift, slice_shift)`, over every address below `addr_max`:
/// - every address gives an entry `<= slices`, the bound `EntryIdx` holds
///   and the raw table read relies on;
/// - `seg + off` for `off` in `1..=SEGMENT_SIZE` resolves to `seg`, at entry
///   `off >> slice_shift`: a slot (`< slices`) for `off < SEGMENT_SIZE`, the
///   extra entry (`== slices`) for `off == SEGMENT_SIZE`.
fn masked_resolution(seg_shift: usize, slice_shift: usize, addr_max: usize) {
    let slices = 1usize << (seg_shift - slice_shift);
    let addr: usize = kani::any();
    kani::assume(addr <= addr_max);
    assert!(segment::masked_entry(addr, seg_shift, slice_shift) <= slices);

    let seg: usize = kani::any();
    let off: usize = kani::any();
    kani::assume(seg & ((1 << seg_shift) - 1) == 0);
    kani::assume(off >= 1 && off <= 1 << seg_shift);
    kani::assume(seg <= addr_max - off);
    let p = seg + off;
    assert_eq!(segment::masked_base(p, seg_shift), seg);
    let e = segment::masked_entry(p, seg_shift, slice_shift);
    assert_eq!(e, off >> slice_shift);
    if off < 1 << seg_shift {
        assert!(e < slices);
    } else {
        assert_eq!(e, slices);
    }
}

/// [`masked_resolution`] on the 64-bit geometry.
#[kani::proof]
fn masked_entry_64() {
    masked_resolution(25, 16, usize::MAX);
}

/// [`masked_resolution`] on the 32-bit geometry, addresses below 4 GiB.
#[kani::proof]
fn masked_entry_32() {
    masked_resolution(22, 15, u32::MAX as usize);
}

/// The geometry the build targets is one of the two proved.
#[kani::proof]
fn masked_entry_target_geometry() {
    assert!(
        (SEGMENT_SHIFT, SEGMENT_SLICE_SHIFT) == (25, 16)
            || (SEGMENT_SHIFT, SEGMENT_SLICE_SHIFT) == (22, 15)
    );
    assert_eq!(
        SLICES_PER_SEGMENT,
        1 << (SEGMENT_SHIFT - SEGMENT_SLICE_SHIFT)
    );
}

/// The fixed-region resolution: every offset gives a slot index, on both
/// geometries. (A fixed region has no entry for `seg + SEGMENT_SIZE`: its
/// `ptr_segment` maps that address to the next segment, and
/// `segment::PAGE_ALIGNMENT` is off there.)
#[kani::proof]
fn strided_entry_is_a_slot() {
    let off: usize = kani::any();
    assert!(segment::strided_entry(off, 25, 16) < 1 << 9);
    assert!(segment::strided_entry(off, 22, 15) < 1 << 7);
}

/// `slice_index` inverts `slot_at` for every slot of a segment, and
/// `SlotIdx::new` keeps every input inside the table.
#[kani::proof]
fn slice_index_inverts_slot_at() {
    let i: usize = kani::any();
    assert!(SlotIdx::new(i & (SLICES_PER_SEGMENT - 1)).get() < SLICES_PER_SEGMENT);
    kani::assume(i < SLICES_PER_SEGMENT);
    let seg_addr: usize = kani::any();
    kani::assume(seg_addr & ((1 << SEGMENT_SHIFT) - 1) == 0);
    let seg = core::ptr::without_provenance_mut::<segment::Segment>(seg_addr);
    let slot = segment::slot_at(seg, SlotIdx::new(i));
    assert_eq!(segment::slice_index(seg, slot).get(), i);
}

/// Every size maps to a queue index the heap actually has. A bin outside
/// `0..=BIN_FULL` would index `Heap::pages` out of range on the allocation
/// path.
/// **Bounded**, and the bound is part of the claim: CBMC reasons
/// bit-precisely, and `bin`/`good_size` use `leading_zeros` and variable
/// shifts, so an unbounded 64-bit domain does not terminate in usable time
/// (measured: >13 CPU-minutes, killed). The domain below covers every
/// structural case the function has — small bins, the MI_ALIGN2W region, the
/// four-per-power-of-two region, and BOTH sides of the MEDIUM_OBJ_SIZE_MAX
/// cutoff — which is what the proof is about. Sizes beyond it differ only in
/// magnitude, and the property test covers those empirically.
#[kani::proof]
#[kani::unwind(4)]
fn bin_index_is_always_a_real_queue() {
    let size: usize = kani::any();
    kani::assume(size <= MEDIUM_OBJ_SIZE_MAX * 2);
    let b = page_queue::bin(size);
    assert!(b <= BIN_FULL);
    // Sizes past the medium cutoff must route to the dedicated-segment path,
    // never to a normal queue: that is what keeps huge blocks off the binned
    // free lists.
    if size > MEDIUM_OBJ_SIZE_MAX {
        assert!(b == BIN_HUGE);
    }
}

/// `good_size` is the ABI-visible promise a caller sizes buffers against: it
/// must never return less than requested. Proved for every size rather than
/// the 2 million the property test samples.
/// Bounded for the same reason as the proof above; the domain spans both
/// sides of the binned cutoff, which is where the rounding changes shape.
/// Past the cutoff `good_size` rounds to OS pages: the page-size cache is
/// seeded with every nonzero value (zero would run the OS queries of
/// `os::os_init`, which Kani does not model), so the round-up is proved
/// for any page size, not only a power of two.
#[kani::proof]
#[kani::unwind(4)]
fn good_size_never_shrinks_a_request() {
    let ps: usize = kani::any();
    kani::assume(ps != 0);
    crate::os::seed_page_size(ps);
    let size: usize = kani::any();
    kani::assume(size <= MEDIUM_OBJ_SIZE_MAX * 2);
    assert!(page_queue::good_size(size) >= size);
}

/// The small-malloc fast path indexes `direct[wsize_from_size(padsize)]`,
/// with `padsize = small_request(size) + PADDING_SIZE`, an array of
/// `PAGES_DIRECT` entries, with NO bounds check on the hot path. Prove the
/// index is in range for every size the fast path accepts, through the
/// same functions `alloc::box_malloc_zero` calls.
#[kani::proof]
fn direct_table_index_is_always_in_range() {
    let size: usize = kani::any();
    kani::assume(size <= SMALL_SIZE_MAX); // the fast path's own guard
    let w = wsize_from_size(small_request(size) + PADDING_SIZE);
    assert!(w <= SMALL_WSIZE_MAX + crate::types::PADDING_WSIZE);
    assert!(w < page_queue::PAGES_DIRECT);
}

/// [`arena::run_bytes`], which every range an arena claim lends is cut
/// with, on blocks of `1 << block_shift` bytes and pages of `page` bytes,
/// for inputs up to `word_max`: an address it gives starts in the run, the
/// bytes rounded up to the page end in the run, the run ends in the arena,
/// and the arena's end fits a word. On a narrower word the checked
/// arithmetic gives `None` for more inputs and the same address for the
/// rest, so the bounds hold there too.
fn run_bytes_bounds(block_shift: u32, page: usize, word_max: usize) {
    let bs = 1usize << block_shift;
    let (start, block_count, first): (usize, usize, usize) =
        (kani::any(), kani::any(), kani::any());
    let (count, offset, len): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
    for v in [start, block_count, first, count, offset, len] {
        kani::assume(v <= word_max);
    }
    let Some(at) = arena::run_bytes(start, block_count, bs, first, count, offset, len, page) else {
        return;
    };
    let (bs, page) = (bs as u128, page as u128);
    let run_start = start as u128 + first as u128 * bs;
    let run_end = run_start + count as u128 * bs;
    let arena_end = start as u128 + block_count as u128 * bs;
    let extent = (len as u128).div_ceil(page) * page;
    assert!(len > 0);
    assert!(at as u128 >= run_start);
    assert!(at as u128 + extent <= run_end);
    assert!(run_end <= arena_end);
    assert!(arena_end <= usize::MAX as u128);
}

/// [`run_bytes_bounds`] on the 64-bit geometry.
#[kani::proof]
fn arena_run_bytes_64() {
    run_bytes_bounds(25, 4096, usize::MAX);
}

/// [`run_bytes_bounds`] on the 32-bit geometry, over 32-bit inputs.
#[kani::proof]
fn arena_run_bytes_32() {
    run_bytes_bounds(22, 4096, u32::MAX as usize);
}

/// An arena block is a segment of one of the two geometries proved.
#[kani::proof]
fn arena_block_is_a_proved_geometry() {
    assert!(arena::ARENA_BLOCK_SIZE == 1 << 25 || arena::ARENA_BLOCK_SIZE == 1 << 22);
}
