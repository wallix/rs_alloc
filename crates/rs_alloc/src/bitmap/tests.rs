//! Unit tests of the v3 bitmaps: word and chunk edges, ranges across chunks,
//! the searches, the bins, and the geometry of this target.

use super::*;

/// A bitmap of `N` chunks, all in use.
fn bitmap<const N: usize>() -> Bitmap<[Bchunk; N]> {
    let b = Bitmap::<[Bchunk; N]>::new();
    (&b as &Bitmap).init(N * BCHUNK_BITS, true);
    b
}

/// A binned bitmap of `N` chunks, all in use.
fn bbitmap<const N: usize>() -> Bbitmap<[Bchunk; N]> {
    let b = Bbitmap::<[Bchunk; N]>::new();
    (&b as &Bbitmap).init(N * BCHUNK_BITS, true);
    b
}

/// The set bits of a bitmap, in order.
fn set_bits(b: &Bitmap) -> Vec<usize> {
    (0..b.max_bits()).filter(|&i| b.is_set(i)).collect()
}

#[test]
fn geometry_of_this_target() {
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(BFIELD_BITS, 64);
        assert_eq!(BCHUNK_BITS, 512);
        assert_eq!(core::mem::offset_of!(Bitmap<[Bchunk; 1]>, chunks), 128);
        assert_eq!(core::mem::offset_of!(Bbitmap<[Bchunk; 1]>, chunks), 448);
    }
    #[cfg(target_pointer_width = "32")]
    {
        assert_eq!(BFIELD_BITS, 32);
        assert_eq!(BCHUNK_BITS, 256);
        assert_eq!(core::mem::offset_of!(Bitmap<[Bchunk; 1]>, chunks), 64);
        assert_eq!(core::mem::offset_of!(Bbitmap<[Bchunk; 1]>, chunks), 224);
    }
    assert_eq!(BCHUNK_FIELDS, 8);
    assert_eq!(core::mem::size_of::<Bchunk>(), BCHUNK_SIZE);
    assert_eq!(core::mem::align_of::<Bchunk>(), BCHUNK_SIZE);
    assert_eq!(BITMAP_MAX_BIT_COUNT, BCHUNK_BITS * BCHUNK_BITS);
    assert_eq!(Bitmap::size(1).1, 1);
    assert_eq!(Bitmap::size(BCHUNK_BITS + 1).1, 2);
    assert_eq!(Bitmap::size(usize::MAX / 2).1, BITMAP_MAX_CHUNK_COUNT);
}

#[test]
fn bfield_helpers() {
    assert_eq!(bfield_mask(0, 3), 0);
    assert_eq!(bfield_mask(1, 0), 1);
    assert_eq!(bfield_mask(3, 4), 0b111_0000);
    assert_eq!(bfield_mask(BFIELD_BITS, 0), Bfield::MAX);
    assert_eq!(bfield_mask(1, BFIELD_BITS - 1), 1 << (BFIELD_BITS - 1));
    assert_eq!(bfield_mask(1, BFIELD_BITS), 0);
    assert_eq!(bfield_find_least_bit(0), None);
    assert_eq!(bfield_find_highest_bit(0), None);
    assert_eq!(bfield_find_highest_bit(Bfield::MAX), Some(BFIELD_BITS - 1));
    assert_eq!(bfield_find_least_bit(0b1000), Some(3));
    let mut x: Bfield = 0b1010;
    assert_eq!(bfield_foreach_bit(&mut x), Some(1));
    assert_eq!(bfield_foreach_bit(&mut x), Some(3));
    assert_eq!(bfield_foreach_bit(&mut x), None);
    assert_eq!(bfield_popcount(Bfield::MAX), BFIELD_BITS);
}

#[test]
fn cycle_start_is_the_u32_modulo() {
    let seeds = [
        0usize,
        1,
        7,
        8,
        63,
        64,
        65,
        1000,
        0xFFFF_FFFF,
        usize::MAX,
        0x1234_5678,
    ];
    for cycle in 1..=BFIELD_BITS {
        for &t in &seeds {
            assert_eq!(
                cycle_start(t, cycle),
                ((t as u32) % (cycle as u32)) as usize,
                "{t} % {cycle}"
            );
        }
    }
    assert_eq!(cycle_start(5, 0), 0);
    assert_eq!(cycle_start(5, BFIELD_BITS + 1), 0);
}

#[test]
fn cycle_iterates_start_to_cycle_first() {
    let all: Vec<usize> = BfieldCycle::new(0b1111_1111, 3, 6).collect();
    assert_eq!(all, [3, 4, 5, 0, 1, 2, 6, 7]);
    let sparse: Vec<usize> = BfieldCycle::new(0b1001_0010, 2, 5).collect();
    assert_eq!(sparse, [4, 1, 7]);
    assert_eq!(BfieldCycle::new(0, 0, 1).count(), 0);
    assert_eq!(
        BfieldCycle::new(Bfield::MAX, 0, BFIELD_BITS).count(),
        BFIELD_BITS
    );
}

#[test]
fn chunk_set_and_clear_at_word_edges() {
    let c = Bchunk::new();
    // Across the first word boundary.
    assert_eq!(c.set_n(BFIELD_BITS - 2, 4), (true, 0));
    assert!(c.is_xset_n(true, BFIELD_BITS - 2, 4));
    assert_eq!(c.popcount_n(BFIELD_BITS - 4, 8), 4);
    assert_eq!(c.set_n(BFIELD_BITS - 3, 2), (false, 1));
    assert_eq!(c.popcount(), 5);
    assert_eq!(c.clear_n(BFIELD_BITS - 3, 5), (true, true));
    assert!(c.all_are_clear_relaxed());
    // The last bit of the chunk.
    assert!(c.set(BCHUNK_BITS - 1));
    assert!(!c.set(BCHUNK_BITS - 1));
    assert_eq!(c.bsr(), Some(BCHUNK_BITS - 1));
    assert_eq!(c.clear(BCHUNK_BITS - 1), (true, true));
    assert_eq!(c.clear(BCHUNK_BITS - 1), (false, true));
    // A whole chunk, then a run spanning every field.
    assert_eq!(c.set_n(0, BCHUNK_BITS), (true, 0));
    assert!(c.all_are_set_relaxed());
    assert_eq!(c.bsr_inv(), None);
    assert_eq!(c.clear_n(1, BCHUNK_BITS - 2), (true, false));
    assert_eq!(c.load_fields()[0], 1);
    assert_eq!(c.load_fields()[BCHUNK_FIELDS - 1], 1 << (BFIELD_BITS - 1));
    assert_eq!(c.bsr_inv(), Some(BCHUNK_BITS - 2));
}

#[test]
fn chunk_ranges_past_the_end_change_nothing() {
    let c = Bchunk::new();
    assert_eq!(c.set_n(BCHUNK_BITS - 1, 2), (false, 0));
    assert!(!c.set(BCHUNK_BITS));
    assert_eq!(c.clear_n(0, BCHUNK_BITS + 1), (false, false));
    assert_eq!(c.popcount_n(BCHUNK_BITS, 1), 0);
    assert!(!c.is_xset_n(false, usize::MAX, 2));
    let mut did = false;
    assert_eq!(
        c.try_clear_n(BCHUNK_BITS - 4, usize::MAX, &mut did),
        (false, false)
    );
    assert!(c.all_are_clear_relaxed());
}

#[test]
fn chunk_try_clear_is_all_or_nothing() {
    let c = Bchunk::new();
    c.set_n(0, BCHUNK_BITS);
    // A hole in the third field: a run over it fails and leaves all set.
    c.clear(2 * BFIELD_BITS + 5);
    let mut did = false;
    assert_eq!(c.try_clear_n(10, 3 * BFIELD_BITS, &mut did), (false, false));
    assert!(did, "the first fields were cleared for a moment");
    assert_eq!(c.popcount(), BCHUNK_BITS - 1);
    // Across two fields (`try_clear_nx`), the second missing a bit.
    let mut did = false;
    assert!(!c.try_clear_n(2 * BFIELD_BITS - 2, 8, &mut did).0);
    assert!(did);
    assert_eq!(c.popcount(), BCHUNK_BITS - 1);
    // A run that is all set clears.
    let mut did = false;
    assert_eq!(
        c.try_clear_n(3 * BFIELD_BITS, 5 * BFIELD_BITS, &mut did),
        (true, true)
    );
    assert!(!did);
    assert_eq!(c.popcount(), 3 * BFIELD_BITS - 1);
}

#[test]
fn chunk_finds() {
    let c = Bchunk::new();
    assert_eq!(c.try_find_and_clear(), None);
    c.set(3 * BFIELD_BITS + 7);
    c.set(5);
    assert_eq!(c.try_find_and_clear(), Some(5));
    assert_eq!(c.try_find_and_clear(), Some(3 * BFIELD_BITS + 7));
    assert_eq!(c.try_find_and_clear(), None);

    // A byte: only an aligned all-set one.
    let mut did = false;
    c.set_n(4, 8);
    assert_eq!(c.try_find_and_clear8(&mut did), None);
    c.set_n(BFIELD_BITS + 8, 8);
    assert_eq!(c.try_find_and_clear8(&mut did), Some(BFIELD_BITS + 8));
    assert!(!did);
    c.clear_n(4, 8);

    // NX: a run of 6 across the first word boundary.
    c.set_n(BFIELD_BITS - 3, 6);
    assert_eq!(c.try_find_and_clear_nx(7, &mut did), None);
    assert_eq!(c.try_find_and_clear_nx(6, &mut did), Some(BFIELD_BITS - 3));
    assert!(c.all_are_clear_relaxed());
    // NX inside a field, after a run too short.
    c.set_n(1, 2);
    c.set_n(10, 4);
    assert_eq!(c.try_find_and_clear_nx(4, &mut did), Some(10));
    assert_eq!(c.try_find_and_clear_nx(BFIELD_BITS + 1, &mut did), None);
    c.clear_n(1, 2);

    // NC: three fields' worth, starting mid-field.
    c.set_n(BFIELD_BITS + 20, 3 * BFIELD_BITS);
    assert_eq!(c.try_find_and_clear_nc(3 * BFIELD_BITS + 1, &mut did), None);
    assert_eq!(
        c.try_find_and_clear_nc(2 * BFIELD_BITS, &mut did),
        Some(BFIELD_BITS + 20)
    );
    assert_eq!(c.popcount(), BFIELD_BITS);
    assert_eq!(
        c.try_find_and_clear_nc(BFIELD_BITS, &mut did),
        Some(3 * BFIELD_BITS + 20)
    );
    assert!(c.all_are_clear_relaxed());
    // NC: the whole chunk.
    c.set_n(0, BCHUNK_BITS);
    assert_eq!(c.try_find_and_clear_nc(BCHUNK_BITS, &mut did), Some(0));
    assert_eq!(c.try_find_and_clear_nc(0, &mut did), None);
    assert!(!did);
}

#[test]
fn clear_once_set_clears_a_set_bit_without_waiting() {
    let c = Bchunk::new();
    c.set(BFIELD_BITS + 1);
    c.clear_once_set(BFIELD_BITS + 1, || panic!("waited on a set bit"));
    assert!(c.all_are_clear_relaxed());
    c.clear_once_set(BCHUNK_BITS, || panic!("waited past the chunk"));
}

#[test]
fn bitmap_set_n_and_clear_n_across_chunks() {
    let s = bitmap::<4>();
    let b: &Bitmap = &s;
    assert_eq!(b.chunk_count(), 4);
    assert!(b.is_all_clear());
    // From the last field of chunk 0 to the first of chunk 2.
    let idx = BCHUNK_BITS - 3;
    let n = BCHUNK_BITS + 10;
    assert_eq!(b.set_n(idx, n), (true, 0));
    assert_eq!(b.popcount(), n);
    assert_eq!(b.popcount_n(0, 4 * BCHUNK_BITS), n);
    assert_eq!(b.chunkmap().load_fields()[0], 0b111);
    assert!(b.is_set_n(idx, n));
    assert!(!b.is_set_n(idx - 1, 2));
    assert_eq!(b.bsr(), Some(idx + n - 1));
    assert_eq!(b.set_n(idx - 1, 3), (false, 2));
    assert!(!b.clear_n(idx - 2, 4));
    assert_eq!(b.popcount(), n - 2);
    assert!(b.clear_n(idx + 2, n - 2));
    assert!(b.is_all_clear());
    // A chunk whose bits all cleared leaves the chunkmap.
    assert_eq!(b.chunkmap().load_fields()[0], 0);
    assert_eq!(b.bsr(), None);
}

#[test]
fn bitmap_ranges_are_cut_at_the_end() {
    let s = bitmap::<2>();
    let b: &Bitmap = &s;
    let max = b.max_bits();
    assert_eq!(b.set_n(max - 2, 10), (true, 0));
    assert_eq!(b.popcount(), 2);
    assert_eq!(b.set_n(max, 1), (false, 0));
    assert!(!b.set(usize::MAX));
    assert!(!b.clear_n(max + 5, usize::MAX));
    assert_eq!(b.popcount_n(max - 1, usize::MAX), 1);
    assert!(!b.is_set_n(max, 1));
}

#[test]
fn bitmap_unsafe_set_n_fills_middle_chunks() {
    let s = bitmap::<4>();
    let b: &Bitmap = &s;
    b.unsafe_set_n(5, 3 * BCHUNK_BITS);
    assert_eq!(b.popcount(), 3 * BCHUNK_BITS);
    assert_eq!(set_bits(b).first(), Some(&5));
    assert_eq!(b.bsr(), Some(5 + 3 * BCHUNK_BITS - 1));
    assert_eq!(b.chunkmap().load_fields()[0], 0b1111);
}

#[test]
fn lazy_init_reads_empty_until_ensured() {
    let s = Bitmap::<[Bchunk; 2]>::new();
    let b: &Bitmap = &s;
    assert_eq!(b.chunk_count(), 0);
    assert!(!b.set(0));
    assert!(b.is_all_clear());
    b.ensure_init(2 * BCHUNK_BITS);
    assert_eq!(b.chunk_count(), 2);
    b.ensure_init(BCHUNK_BITS);
    assert_eq!(b.chunk_count(), 2);
    // More bits than chunks: capped at the chunks it has.
    let s = Bitmap::<[Bchunk; 1]>::new();
    let b: &Bitmap = &s;
    assert_eq!(b.init(10 * BCHUNK_BITS, false), Bitmap::size(BCHUNK_BITS).0);
    assert_eq!(b.chunk_count(), 1);
}

#[test]
fn find_and_claim_respects_the_claim() {
    let s = bitmap::<2>();
    let b: &Bitmap = &s;
    b.set(BCHUNK_BITS + 3);
    b.set(7);
    // Declined, kept set: found again.
    let mut seen = Vec::new();
    let r = b.try_find_and_claim(0, |i, _keep| {
        seen.push(i);
        false
    });
    assert_eq!(r, None);
    assert_eq!(seen, [7, BCHUNK_BITS + 3]);
    assert_eq!(b.popcount(), 2);
    // Declined, not kept: gone.
    let r = b.try_find_and_claim(0, |i, keep| {
        *keep = i != 7;
        false
    });
    assert_eq!(r, None);
    assert!(b.is_clear(7));
    // Accepted.
    assert_eq!(b.try_find_and_claim(1, |_, _| true), Some(BCHUNK_BITS + 3));
    assert!(b.is_all_clear());
    assert_eq!(b.try_find_and_claim(0, |_, _| true), None);
    // The empty chunks left the chunkmap on the way.
    assert_eq!(b.chunkmap().load_fields()[0], 0);
}

#[test]
fn forall_set_visits_each_bit() {
    let s = bitmap::<2>();
    let b: &Bitmap = &s;
    let bits = [
        0,
        BFIELD_BITS - 1,
        BFIELD_BITS,
        BCHUNK_BITS - 1,
        BCHUNK_BITS,
        2 * BCHUNK_BITS - 1,
    ];
    for &i in &bits {
        b.set(i);
    }
    let mut seen = Vec::new();
    assert!(b.forall_set(|i, n| {
        assert_eq!(n, 1);
        seen.push(i);
        true
    }));
    assert_eq!(seen, bits);
    let mut count = 0;
    assert!(!b.forall_set(|_, _| {
        count += 1;
        count < 3
    }));
    assert_eq!(count, 3);
    assert_eq!(b.popcount(), bits.len());
}

#[test]
fn forall_setc_ranges_clears_runs_within_fields() {
    let s = bitmap::<2>();
    let b: &Bitmap = &s;
    b.set_n(BFIELD_BITS - 2, 5);
    b.set_n(BCHUNK_BITS + 10, 3);
    let mut seen = Vec::new();
    assert!(b.forall_setc_ranges(|i, n| {
        seen.push((i, n));
        true
    }));
    assert_eq!(
        seen,
        [
            (BFIELD_BITS - 2, 2),
            (BFIELD_BITS, 3),
            (BCHUNK_BITS + 10, 3)
        ]
    );
    assert!(b.is_all_clear());
    assert_eq!(b.chunkmap().load_fields()[0], 0);
    // Stopping early sets back what was not visited.
    b.set_n(0, 4);
    b.set_n(8, 4);
    b.set_n(BFIELD_BITS, 1);
    assert!(!b.forall_setc_ranges(|_, _| false));
    assert_eq!(set_bits(b), [8, 9, 10, 11, BFIELD_BITS]);
}

#[test]
fn forall_setc_rangesn_visits_aligned_runs_only() {
    let s = bitmap::<1>();
    let b: &Bitmap = &s;
    b.set_n(2, 14); // [2, 16): the aligned run of 4 at 4, 8, 12
    b.set_n(BFIELD_BITS - 4, 4);
    let mut seen = Vec::new();
    assert!(b.forall_setc_rangesn(4, |i, n| {
        seen.push((i, n));
        true
    }));
    assert_eq!(seen, [(4, 4), (8, 4), (12, 4), (BFIELD_BITS - 4, 4)]);
    assert_eq!(set_bits(b), [2, 3]);
    // A size that does not divide a field keeps the top bits.
    b.set_n(0, BFIELD_BITS);
    let mut seen = Vec::new();
    assert!(b.forall_setc_rangesn(BFIELD_BITS / 2 + 1, |i, n| {
        seen.push((i, n));
        true
    }));
    assert_eq!(seen, [(0, BFIELD_BITS / 2 + 1)]);
    assert_eq!(b.popcount(), BFIELD_BITS / 2 - 1);
    // Stopping early.
    b.set_n(0, BFIELD_BITS);
    // The run it stopped on stays clear; the ones after are set back.
    assert!(!b.forall_setc_rangesn(8, |i, _| i < 16));
    assert_eq!(b.popcount(), BFIELD_BITS - 24);
    assert!(b.is_clear_n(0, 24));
}

#[test]
fn chunkbin_of_sizes() {
    assert_eq!(chunkbin_of(1), ChunkBin::Small);
    assert_eq!(chunkbin_of(8), ChunkBin::Medium);
    assert_eq!(chunkbin_of(2), ChunkBin::Other);
    assert_eq!(chunkbin_of(BFIELD_BITS), ChunkBin::Other);
    assert_eq!(chunkbin_of(BCHUNK_BITS), ChunkBin::Other);
    assert_eq!(chunkbin_of(BCHUNK_BITS + 1), ChunkBin::Huge);
    assert_eq!(ChunkBin::Small.inc(), ChunkBin::Other);
    assert_eq!(ChunkBin::Huge.inc(), ChunkBin::None);
    assert_eq!(ChunkBin::SIZED.len() + 1, CBIN_COUNT);
}

#[test]
fn bbitmap_bins_reserve_chunks() {
    let s = bbitmap::<3>();
    let b: &Bbitmap = &s;
    b.unsafe_set_n(0, 3 * BCHUNK_BITS);
    for c in 0..3 {
        assert_eq!(b.debug_get_bin(c), ChunkBin::None);
    }
    // A block at the start of a free chunk reserves it for its bin.
    assert_eq!(b.try_find_and_clear_n(0, 3), Some(0));
    assert_eq!(b.debug_get_bin(0), ChunkBin::Other);
    // A small block skips the Other chunk, free slices and all.
    assert_eq!(b.try_find_and_clear_n(0, 1), Some(BCHUNK_BITS));
    assert_eq!(b.debug_get_bin(1), ChunkBin::Small);
    assert_eq!(b.try_find_and_clear_n(0, 1), Some(BCHUNK_BITS + 1));
    // A larger class searches the smaller bins first: a medium block goes
    // in the Small chunk, which keeps its bin.
    assert_eq!(b.try_find_and_clear_n(0, 8), Some(BCHUNK_BITS + 8));
    assert_eq!(b.debug_get_bin(1), ChunkBin::Small);
    assert_eq!(b.try_find_and_clear_n(0, 3), Some(BCHUNK_BITS + 2));
    assert_eq!(b.debug_get_bin(2), ChunkBin::None);
    // Freeing all of a chunk returns it to None.
    assert_eq!(b.chunk_max_accessed(), 0);
    assert!(b.set_n(BCHUNK_BITS, 5));
    assert_eq!(b.debug_get_bin(1), ChunkBin::Small);
    assert!(b.set_n(BCHUNK_BITS + 8, 8));
    assert_eq!(b.debug_get_bin(1), ChunkBin::None);
    assert_eq!(b.chunk_max_accessed(), 1);
}

#[test]
fn bbitmap_search_sizes() {
    let s = bbitmap::<2>();
    let b: &Bbitmap = &s;
    assert_eq!(b.try_find_and_clear_n(0, 1), None);
    b.unsafe_set_n(0, 2 * BCHUNK_BITS);
    assert!(b.is_set_n(0, 2 * BCHUNK_BITS));
    assert_eq!(b.try_find_and_clear_n(0, 0), None);
    assert_eq!(b.try_find_and_clear_nx(0, BFIELD_BITS), Some(0));
    assert_eq!(
        b.try_find_and_clear_nc(0, 2 * BFIELD_BITS),
        Some(BFIELD_BITS)
    );
    assert_eq!(b.debug_get_bin(0), ChunkBin::Other);
    assert_eq!(b.try_find_and_clear_nc(0, BCHUNK_BITS), Some(BCHUNK_BITS));
    assert!(b.is_clear_n(BCHUNK_BITS, BCHUNK_BITS));
    assert_eq!(b.try_find_and_clear_n(0, BCHUNK_BITS), None);
    assert_eq!(b.bsr_inv(), Some(2 * BCHUNK_BITS - 1));
}

#[test]
fn bbitmap_huge_spans_chunks_and_rolls_back() {
    let s = bbitmap::<4>();
    let b: &Bbitmap = &s;
    b.unsafe_set_n(0, 4 * BCHUNK_BITS);
    // Chunk 0 is not all free: the huge search starts at chunk 1.
    assert!(b.try_clear_nc(3, 1));
    let n = BCHUNK_BITS + 5;
    assert_eq!(b.try_find_and_clear_n(0, n), Some(BCHUNK_BITS));
    assert_eq!(b.debug_get_bin(1), ChunkBin::Huge);
    assert_eq!(b.debug_get_bin(2), ChunkBin::None);
    assert!(b.is_clear_n(BCHUNK_BITS, n));
    assert!(b.is_set_n(BCHUNK_BITS + n, BCHUNK_BITS - 5));
    // Two whole chunks are no longer free in a row.
    assert_eq!(b.try_find_and_clear_n(0, 2 * BCHUNK_BITS), None);
    assert!(b.set_n(BCHUNK_BITS, n));
    assert_eq!(
        b.try_find_and_clear_n(0, 3 * BCHUNK_BITS),
        Some(BCHUNK_BITS)
    );
    for c in 1..4 {
        assert_eq!(b.debug_get_bin(c), ChunkBin::Huge);
    }
    // A failed multi-chunk claim sets back the chunks it cleared.
    assert!(b.set_n(BCHUNK_BITS, 3 * BCHUNK_BITS));
    assert!(b.try_clear_nc(3 * BCHUNK_BITS + 7, 1));
    assert!(!b.try_clear_n_across(1, 3 * BCHUNK_BITS));
    assert!(b.is_set_n(BCHUNK_BITS, 2 * BCHUNK_BITS));
    assert_eq!(b.chunkmap().load_fields()[0] & 0b1110, 0b1110);
}

#[test]
fn bbitmap_try_clear_nc_stays_in_a_chunk() {
    let s = bbitmap::<2>();
    let b: &Bbitmap = &s;
    b.unsafe_set_n(0, 2 * BCHUNK_BITS);
    assert!(!b.try_clear_nc(BCHUNK_BITS - 1, 2));
    assert!(!b.try_clear_nc(2 * BCHUNK_BITS, 1));
    assert!(b.try_clear_nc(0, BCHUNK_BITS));
    // The chunk is empty: off the chunkmap.
    assert_eq!(b.chunkmap().load_fields()[0], 0b10);
    assert!(!b.try_clear_nc(0, 1));
}
