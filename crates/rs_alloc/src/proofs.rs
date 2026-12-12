//! Kani proof harnesses.
//!
//! Compiled only under `cfg(kani)`, so this module costs the shipped crate
//! nothing. Run with `task kani` (`cargo kani -p rs_alloc -Z stubbing`).
//!
//! **What a proof is for here.** The rest of the gate ladder is empirical:
//! Miri interprets the paths a test happens to take, the fuzzers sample
//! millions of inputs, loom exhausts a small interleaving space. All three
//! answer "no counterexample was FOUND". Kani answers "no counterexample
//! EXISTS" over a symbolic input range, the right instrument for the
//! arithmetic the core's lookups and claims rest on:
//!
//!   * the bitmaps ([`bitmap`]): a field mask is exactly its bit range; a
//!     chunk range set then cleared goes back to what it was and touches no
//!     other bit; a claim (`try_clear_n`, the searches) is all or nothing,
//!     and what a search finds lies in the chunk and was all set; the
//!     chunkmap marks every nonempty chunk after each operation in a
//!     sequence of range sets and clears.
//!   * the page map ([`page_map`]): the top-level and sub map indices of an
//!     address cover the address space one-to-one and stay in their tables;
//!     a registration covers every slice of its page and no more, inside
//!     the map; the aligned metadata index is one-to-one over an area.
//!   * the size classes ([`page`]): every size maps to a real bin whose
//!     blocks hold it, the direct table index of a small request is in
//!     range, `good_size` never shrinks a request, and an arena of any size
//!     uses whole, aligned, as many slices as fit, on every geometry.
//!   * the free-list link encoding: `ptr_decode` inverts `ptr_encode` for
//!     every key, and accepts nothing but an encoding.
//!
//! The page map and size-class constants are the target's (the proofs run
//! on the 64-bit host geometry); [`Geometry`] is proved for every geometry.

#![forbid(unsafe_code)]

use crate::alloc::{good_size, small_padded};
use crate::bitmap::{
    self, BCHUNK_BITS, BCHUNK_FIELDS, BFIELD_BITS, Bchunk, Bfield, Bitmap, bfield_mask,
};
use crate::geometry::{
    GEOMETRY, GEOMETRY_32, GEOMETRY_64, GEOMETRY_FIXED, GEOMETRY_WASM, Geometry,
};
use crate::page::{
    self, BIN_FULL, BIN_HUGE, LARGE_MAX_OBJ_SIZE, PAGES_DIRECT, SMALL_SIZE_MAX, bin, bin_size,
    wsize_from_size,
};
use crate::page_map::{
    self, ARENA_SLICE_SHIFT, ARENA_SLICE_SIZE, LARGE_PAGE_SIZE, MAX_VABITS, PAGE_MAP_COUNT,
    PAGE_MAP_SUB_COUNT, PAGE_MAP_SUB_SHIFT, PAGE_META_ALIGNED_COUNT,
};

// ---------------------------------------------------------------------------
// Bitmaps
// ---------------------------------------------------------------------------

/// Three fields let a run span two partial fields and a full middle one.
/// Two fields per chunk let the summary proof cross both field and chunk
/// boundaries. Applying these bounded results to eight fields assumes
/// that repeating the same per-field step preserves the invariant.
/// Each unwind bound allows one extra iteration for the loop exit test.
const RANGE_FIELDS: usize = 3;

/// The bits of `cidx .. cidx + n` in field `i` of a chunk: the
/// specification the chunk operations are checked against.
fn range_in_field(i: usize, cidx: usize, n: usize) -> Bfield {
    let (lo, hi) = (i * BFIELD_BITS, (i + 1) * BFIELD_BITS);
    let (start, end) = (cidx.max(lo), (cidx + n).min(hi));
    if start >= end {
        return 0;
    }
    let len = end - start;
    let ones = if len == BFIELD_BITS {
        Bfield::MAX
    } else {
        (1 << len) - 1
    };
    ones << (start - lo)
}

/// `chunk` holds `want`, field by field (an array compare is a `memcmp`
/// loop the solver unrolls byte by byte).
fn assert_fields<const N: usize>(chunk: &Bchunk<N>, want: &[Bfield; N]) {
    let got = chunk.load_fields();
    for i in 0..N {
        assert_eq!(got[i], want[i]);
    }
}

/// A chunk of any bits, and its fields.
fn any_chunk<const N: usize>() -> (Bchunk<N>, [Bfield; N]) {
    let f: [Bfield; N] = kani::any();
    (Bchunk::from_fields(f), f)
}

/// A range that lies in a chunk, of at least one bit.
fn any_chunk_range() -> (usize, usize) {
    let (cidx, n): (usize, usize) = (kani::any(), kani::any());
    kani::assume(cidx < BCHUNK_BITS && n >= 1 && n <= BCHUNK_BITS - cidx);
    (cidx, n)
}

/// `bfield_mask(n, s)` is the bits `s .. s + n` of a field (those past it
/// dropped), and 0 for a shift of a whole field: every chunk operation
/// builds its masks with it.
#[kani::proof]
fn bfield_mask_is_its_bit_range() {
    let (n, s, b): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
    kani::assume(n <= BFIELD_BITS && b < BFIELD_BITS);
    let m = bfield_mask(n, s);
    if s >= BFIELD_BITS {
        assert_eq!(m, 0);
    } else {
        assert_eq!((m >> b) & 1 == 1, s <= b && b < s + n);
    }
}

/// On any chunk, `set_n` over a clear range sets it, reports it all clear
/// and touches no other bit; `clear_n` then gives the chunk back, and
/// `maybe_all_clear` only when the fields touched are zero. A range that
/// leaves the chunk changes nothing.
#[kani::proof]
#[kani::unwind(4)]
fn chunk_set_n_then_clear_n_round_trip() {
    const BITS: usize = RANGE_FIELDS * BFIELD_BITS;
    let (chunk, f) = any_chunk::<RANGE_FIELDS>();
    let (cidx, n): (usize, usize) = (kani::any(), kani::any());
    if !(cidx <= BITS && n <= BITS - cidx) {
        assert_eq!(chunk.set_n(cidx, n), (false, 0));
        assert_eq!(chunk.clear_n(cidx, n), (false, false));
        assert_fields(&chunk, &f);
        return;
    }
    kani::assume(n >= 1);
    let r: [Bfield; RANGE_FIELDS] = core::array::from_fn(|i| range_in_field(i, cidx, n));
    for i in 0..RANGE_FIELDS {
        kani::assume(f[i] & r[i] == 0);
    }
    assert!(chunk.is_xset_n(false, cidx, n));
    assert_eq!(chunk.set_n(cidx, n), (true, 0));
    let set = chunk.load_fields();
    for i in 0..RANGE_FIELDS {
        assert_eq!(set[i], f[i] | r[i]);
    }
    assert!(chunk.is_xset_n(true, cidx, n));
    assert_eq!(chunk.popcount_n(cidx, n), n);
    let (all, maybe_all_clear) = chunk.clear_n(cidx, n);
    assert!(all);
    assert_fields(&chunk, &f);
    if maybe_all_clear {
        for i in 0..RANGE_FIELDS {
            assert!(r[i] == 0 || f[i] == 0);
        }
    }
}

/// `set` and `clear` of one bit split its index into field and bit: on any
/// chunk, exactly bit `cidx % BFIELD_BITS` of field `cidx / BFIELD_BITS`
/// changes, and the results say what it was.
#[kani::proof]
#[kani::unwind(10)]
fn chunk_bit_index_split() {
    let (chunk, f) = any_chunk::<BCHUNK_FIELDS>();
    let cidx: usize = kani::any();
    if cidx >= BCHUNK_BITS {
        assert!(!chunk.set(cidx));
        assert_eq!(chunk.clear(cidx), (false, false));
        assert_fields(&chunk, &f);
        return;
    }
    let (i, bit) = (cidx / BFIELD_BITS, 1 << (cidx % BFIELD_BITS));
    assert_eq!(chunk.set(cidx), f[i] & bit == 0);
    let mut want = f;
    want[i] |= bit;
    assert_fields(&chunk, &want);
    assert_eq!(chunk.clear(cidx), (true, f[i] & !bit == 0));
    want[i] &= !bit;
    assert_fields(&chunk, &want);
}

/// A claim of `n` bits is all or nothing: on any chunk, `try_clear_n`
/// clears the range when it is all set and leaves the chunk as it was
/// otherwise (single-threaded, nothing is set back late).
#[kani::proof]
#[kani::unwind(10)]
fn chunk_try_clear_n_is_all_or_nothing() {
    let (chunk, f) = any_chunk::<BCHUNK_FIELDS>();
    let (cidx, n) = any_chunk_range();
    let r: [Bfield; BCHUNK_FIELDS] = core::array::from_fn(|i| range_in_field(i, cidx, n));
    let all_set = (0..BCHUNK_FIELDS).all(|i| f[i] & r[i] == r[i]);
    let mut temp = false;
    let (cleared, _) = chunk.try_clear_n(cidx, n, &mut temp);
    assert_eq!(cleared, all_set);
    let after = chunk.load_fields();
    for i in 0..BCHUNK_FIELDS {
        assert_eq!(after[i], if cleared { f[i] & !r[i] } else { f[i] });
    }
}

/// What the run search finds on any chunk is a range of `n` bits that lies
/// in the chunk, was all set, and is now clear, no other bit changed;
/// finding nothing changes nothing.
fn check_found<const N: usize>(chunk: &Bchunk<N>, f: &[Bfield; N], n: usize, found: Option<usize>) {
    let after = chunk.load_fields();
    let Some(cidx) = found else {
        assert_fields(chunk, f);
        return;
    };
    let bits = N * BFIELD_BITS;
    assert!(cidx < bits && n <= bits - cidx);
    for i in 0..N {
        let r = range_in_field(i, cidx, n);
        assert_eq!(f[i] & r, r);
        assert_eq!(after[i], f[i] & !r);
    }
}

/// [`check_found`] for `try_find_and_clear_nc`, every `n` of a chunk.
#[kani::proof]
#[kani::unwind(4)]
fn chunk_find_and_clear_nc_stays_in_range() {
    let (chunk, f) = any_chunk::<RANGE_FIELDS>();
    let n: usize = kani::any();
    kani::assume(n >= 1 && n <= RANGE_FIELDS * BFIELD_BITS);
    let mut temp = false;
    let found = chunk.try_find_and_clear_nc(n, &mut temp);
    check_found(&chunk, &f, n, found);
}

/// [`check_found`] for `try_find_and_clear` (one bit) and
/// `try_find_and_clear8` (an aligned byte).
#[kani::proof]
#[kani::unwind(10)]
fn chunk_find_and_clear_1_and_8_stay_in_range() {
    let (chunk, f) = any_chunk::<BCHUNK_FIELDS>();
    if kani::any() {
        let found = chunk.try_find_and_clear();
        check_found(&chunk, &f, 1, found);
    } else {
        let mut temp = false;
        let found = chunk.try_find_and_clear8(&mut temp);
        if let Some(cidx) = found {
            assert_eq!(cidx % 8, 0);
        }
        check_found(&chunk, &f, 8, found);
    }
}

/// Every nonempty chunk has its chunkmap bit set.
fn assert_summary<const N: usize>(bm: &Bitmap<[Bchunk<N>], N>) {
    let summary = bm.chunkmap().load_fields();
    for (c, chunk) in bm.chunks().iter().enumerate() {
        let marked = (summary[c / BFIELD_BITS] >> (c % BFIELD_BITS)) & 1 == 1;
        assert!(chunk.all_are_clear_relaxed() || marked);
    }
}

/// Check the summary on two chunks after every operation. Two arbitrary
/// sets, clamped to the bitmap, surround a set and clear of the same
/// in-bounds range. If that range started clear, clearing it reports all
/// bits set and restores both chunks.
#[kani::proof]
#[kani::unwind(3)]
fn chunkmap_summarizes_every_nonempty_chunk() {
    const N: usize = 2;
    const BITS: usize = 2 * N * BFIELD_BITS;
    let bm = Bitmap::<[Bchunk<N>; 2], N>::new();
    let bm: &Bitmap<[Bchunk<N>], N> = &bm;
    bm.ensure_init(BITS);
    assert_eq!(bm.max_bits(), BITS);
    bm.set_n(kani::any(), kani::any());
    assert_summary(bm);
    let (idx, n): (usize, usize) = (kani::any(), kani::any());
    kani::assume(n >= 1 && idx < BITS && n <= BITS - idx);
    let before: [[Bfield; N]; 2] = core::array::from_fn(|c| bm.chunks()[c].load_fields());
    let fresh = bm.is_clear_n(idx, n);
    bm.set_n(idx, n);
    assert_summary(bm);
    let cleared = bm.clear_n(idx, n);
    assert_summary(bm);
    if fresh {
        assert!(cleared);
        for c in 0..2 {
            assert_fields(&bm.chunks()[c], &before[c]);
        }
    }
    bm.set_n(kani::any(), kani::any());
    assert_summary(bm);
}

/// `bchunkmap_try_clear` clears a chunk's summary bit exactly when the
/// chunk is all clear (single-threaded), and touches no other bit.
#[kani::proof]
#[kani::unwind(10)]
fn chunkmap_try_clear_only_over_an_empty_chunk() {
    let (chunk, f) = any_chunk::<BCHUNK_FIELDS>();
    let (cmap, m) = any_chunk::<BCHUNK_FIELDS>();
    let c: usize = kani::any();
    kani::assume(c < BCHUNK_BITS);
    let (i, bit) = (c / BFIELD_BITS, 1 << (c % BFIELD_BITS));
    bitmap::bchunkmap_set(&cmap, c);
    let mut want = m;
    want[i] |= bit;
    assert_fields(&cmap, &want);
    let empty = f.iter().all(|&x| x == 0);
    assert_eq!(bitmap::bchunkmap_try_clear(&cmap, c, &chunk), empty);
    if empty {
        want[i] &= !bit;
    }
    assert_fields(&cmap, &want);
    assert_fields(&chunk, &f);
}

// ---------------------------------------------------------------------------
// Page map
// ---------------------------------------------------------------------------

/// `page_map_index` splits every address below `2^MAX_VABITS` into a
/// top-level index and a sub map index in their tables, which put back
/// together are the address's slice: one-to-one over slices. An address
/// above gets a top-level index past the table, which the lookup reads as
/// not in the heap.
#[kani::proof]
fn page_map_index_covers_the_address_space() {
    let addr: usize = kani::any();
    let (idx, sub) = page_map::page_map_index(addr);
    assert!(sub < PAGE_MAP_SUB_COUNT);
    if addr >> MAX_VABITS == 0 {
        assert!(idx < PAGE_MAP_COUNT);
        assert_eq!((idx << PAGE_MAP_SUB_SHIFT) | sub, addr >> ARENA_SLICE_SHIFT);
    } else {
        assert!(idx >= PAGE_MAP_COUNT);
    }
}

/// `page_map_get_idx(area, size)` of a page inside the address space:
/// the slices it registers start at `area`'s, cover every byte of the
/// page's first `min(size, LARGE_PAGE_SIZE - ARENA_SLICE_SIZE)` (at least
/// one), end at the slice of the last such byte, and lie in the map: at
/// most a large page of slices, one more where `area` is not on a slice
/// boundary.
#[kani::proof]
fn page_map_get_idx_covers_the_page() {
    let (area, size): (usize, usize) = (kani::any(), kani::any());
    let top = 1usize << MAX_VABITS;
    kani::assume(area < top && size <= top - area);
    let (first, count) = page_map::page_map_get_idx(area, size);
    let covered = if size > LARGE_PAGE_SIZE {
        LARGE_PAGE_SIZE - ARENA_SLICE_SIZE
    } else {
        size.max(1)
    };
    assert_eq!(first, area >> ARENA_SLICE_SHIFT);
    let unaligned = usize::from(area & (ARENA_SLICE_SIZE - 1) != 0);
    assert!(count >= 1 && count <= (LARGE_PAGE_SIZE >> ARENA_SLICE_SHIFT) + unaligned);
    let off: usize = kani::any();
    kani::assume(off < covered);
    let s = area.saturating_add(off) >> ARENA_SLICE_SHIFT;
    assert!(s >= first && s < first + count);
    let last = first + count - 1;
    assert_eq!(last, area.saturating_add(covered - 1) >> ARENA_SLICE_SHIFT);
    assert!(last < PAGE_MAP_COUNT << PAGE_MAP_SUB_SHIFT);
}

/// `page_meta_aligned_index` gives every slice an entry of its aligned
/// area, and two slices of an area different entries.
#[kani::proof]
fn page_meta_aligned_index_is_one_to_one() {
    let (i, j): (usize, usize) = (kani::any(), kani::any());
    let (a, b) = (
        page_map::page_meta_aligned_index(i),
        page_map::page_meta_aligned_index(j),
    );
    assert!(a < PAGE_META_ALIGNED_COUNT);
    if (i ^ j) & (PAGE_META_ALIGNED_COUNT - 1) != 0 {
        assert_ne!(a, b);
    }
}

// ---------------------------------------------------------------------------
// Size classes
// ---------------------------------------------------------------------------

/// Every size maps to a bin the theap has: `1..BIN_HUGE` for a size up to
/// `LARGE_MAX_OBJ_SIZE`, whose blocks hold it, and `BIN_HUGE` past it.
#[kani::proof]
fn bin_is_a_real_bin_that_holds_the_size() {
    let size: usize = kani::any();
    let b = bin(size);
    assert!(b >= 1 && b <= BIN_HUGE && b < BIN_FULL);
    if size <= LARGE_MAX_OBJ_SIZE {
        assert!(b < BIN_HUGE);
        assert!(bin_size(b) >= size);
    } else {
        assert_eq!(b, BIN_HUGE);
    }
}

/// Bins are monotone: a larger size never gets a smaller bin, so a queue
/// serves the sizes between two neighbors' block sizes.
#[kani::proof]
fn bin_is_monotone() {
    let (s, t): (usize, usize) = (kani::any(), kani::any());
    kani::assume(s <= t);
    assert!(bin(s) <= bin(t));
}

/// The small-allocation fast path reads `direct[wsize_from_size(padded)]`:
/// for every size it takes, the index is in the table.
#[kani::proof]
fn direct_table_index_is_in_range() {
    let size: usize = kani::any();
    kani::assume(size <= SMALL_SIZE_MAX);
    assert!(wsize_from_size(small_padded(size)) < PAGES_DIRECT);
}

/// `good_size`, the usable size a caller sizes buffers against, never
/// returns less than asked, for every size and any power-of-two OS page
/// size (seeded: `os_init`'s OS queries are not modeled).
#[kani::proof]
fn good_size_never_shrinks_a_request() {
    let shift: u32 = kani::any();
    kani::assume(shift <= 30);
    crate::os::seed_page_size(1 << shift);
    let size: usize = kani::any();
    assert!(good_size(size) >= size);
}

/// [`Geometry::usable_slices`] of an arena of `size` bytes: whole slices
/// that fit the size, a multiple of the arena alignment, and no aligned
/// group more would fit.
fn usable_slices_fit(g: Geometry) {
    let size: usize = kani::any();
    let n = g.usable_slices(size);
    let align = g.slice_count_align();
    assert_eq!(n % align, 0);
    assert!(n <= size >> g.slice_shift);
    assert!((size >> g.slice_shift) - n < align);
}

/// [`usable_slices_fit`] on every geometry; the target's is one of them.
#[kani::proof]
fn usable_slices_fit_every_geometry() {
    usable_slices_fit(GEOMETRY_64);
    usable_slices_fit(GEOMETRY_32);
    usable_slices_fit(GEOMETRY_WASM);
    usable_slices_fit(GEOMETRY_FIXED);
    assert!([GEOMETRY_64, GEOMETRY_32, GEOMETRY_WASM, GEOMETRY_FIXED].contains(&GEOMETRY));
}

// ---------------------------------------------------------------------------
// Free-list links
// ---------------------------------------------------------------------------

/// The keyed MAC of the 64-bit link, for the codec proofs. Both proofs
/// hold for ANY function in its place: encode and decode only need to
/// compute the same MAC of the same `(offset, block)`. The real one, a
/// 64x64-bit product, makes the solver prove two multipliers equal, which
/// it does not do in usable time; this one keeps every input bit.
fn keyed_mac_stub(value: usize, salt: usize) -> usize {
    value.rotate_left(29) ^ salt
}

/// `ptr_decode` inverts `ptr_encode` for any keys and page: the end of the
/// list, and every link within 2 GiB of its block (a block of the same
/// page), the reach of the 64-bit encoding's 32-bit offset. Block and link
/// are addresses of the address space (below `2^MAX_VABITS`), as a page's
/// are: the solver's pointer model has no room for a wrap past zero.
#[kani::proof]
#[kani::stub(crate::page::keyed_mac, keyed_mac_stub)]
fn free_list_link_round_trip() {
    let keys: [usize; 2] = kani::any();
    let (pg, start, baddr): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
    let top = 1usize << MAX_VABITS;
    kani::assume(baddr != 0 && baddr < top);
    let next: usize = if kani::any() {
        0
    } else {
        let off: isize = kani::any();
        kani::assume(off >= i32::MIN as isize && off <= i32::MAX as isize && off != -1);
        let next = baddr.wrapping_add_signed(off);
        kani::assume(next != 0 && next < top);
        next
    };
    let x = page::ptr_encode(keys, pg, start, baddr, next);
    assert_eq!(page::ptr_decode(keys, pg, start, baddr, x), Some(next));
}

/// `ptr_decode` accepts only an encoding: a word it decodes to a link is
/// what `ptr_encode` stores for that link, so a corrupted word decodes to
/// nothing or to the link whose encoding it is.
#[kani::proof]
#[kani::stub(crate::page::keyed_mac, keyed_mac_stub)]
fn free_list_decode_accepts_only_encodings() {
    let keys: [usize; 2] = kani::any();
    let (pg, start, baddr, x): (usize, usize, usize, usize) =
        (kani::any(), kani::any(), kani::any(), kani::any());
    if let Some(next) = page::ptr_decode(keys, pg, start, baddr, x) {
        kani::assume(next != 0);
        assert_eq!(page::ptr_encode(keys, pg, start, baddr, next), x);
    }
}
