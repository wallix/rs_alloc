//! Concurrent chunked bitmaps of the v3 arenas (upstream `src/arena/bitmap.c`,
//! `bitmap.h`, `bitmap-chunk.c`, `bitmap-chunk.h`).
//!
//! - A [`Bfield`] is a machine word of bits; each bit usually stands for one
//!   arena slice.
//! - A [`Bchunk`] is [`BCHUNK_FIELDS`] fields, [`BCHUNK_BITS`] bits (512 on
//!   64-bit, 256 on 32-bit), cache-aligned. A range of bits never crosses a
//!   chunk, except in the `set_n`/`clear_n` of a whole bitmap and the huge
//!   search of [`Bbitmap::try_find_and_clear_n_across`].
//! - The chunkmap of a bitmap is itself a chunk, one bit per chunk, set if the
//!   chunk may have a bit set. It is conservative: a set bit over an empty
//!   chunk is fine, and a clear bit over a chunk with bits set is allowed
//!   only until the setter sets it right after. Clearing it tests the chunk,
//!   clears the bit, then tests again ([`bchunkmap_try_clear`]).
//! - [`Bitmap`] is the plain bitmap (abandoned pages, commit and purge maps);
//!   [`Bbitmap`] is the binned one of the free slices, whose chunks are
//!   reserved per size class ([`ChunkBin`]) through one chunkmap per bin.
//!
//! Both bitmaps are `#[repr(C)]` with the layout of upstream's, and are
//! unsized: `Bitmap<[Bchunk; N]>` is built in Rust and coerces to `&Bitmap`,
//! the type every operation takes. Scalar code only (upstream's SIMD scans
//! are deferred).
//!
//! Every function is safe and total. A chunk-level index or count that does
//! not fit its chunk, a bitmap-level range past the bitmap (clamped as
//! upstream's "paranoia" branch does) or a chunk index past the bitmap
//! changes nothing outside the bitmap and reads as "not done"; where upstream
//! asserts, the result on such input is the one documented here, not C's.
//!
//! Orderings are upstream's but for one strengthening. Every claim and
//! release is a read-modify-write on the field itself, so whoever clears a
//! bit (takes what it stands for) acquires what the thread that set it
//! published. Scans and the chunkmap load `Relaxed`: they only steer the
//! search, and a stale view costs a missed or a retried candidate, never a
//! double claim.
//!
//! The chunkmap protocol is store buffering: a setter sets chunk bits then
//! loads the chunkmap bit ([`bchunkmap_set`]); a clearer clears the chunkmap
//! bit then loads the chunk (`bchunkmap_try_clear`). Both loads are `SeqCst`
//! as upstream's, and so are the RMWs before them here (every RMW that sets
//! chunk bits, and the chunkmap clear), where upstream has `AcqRel`: only
//! with all four `SeqCst` does the memory model forbid both loads missing
//! the other thread's write, which would leave a chunk with bits set and its
//! chunkmap bit clear. Upstream relies on the hardware. A `SeqCst`
//! `fetch_or`/`fetch_and` compiles as the `AcqRel` one on x86-64, AArch64
//! and RISC-V; only the rare restoring `swap` gains an acquire. Loom treats `SeqCst` accesses as `AcqRel`, so under
//! `cfg(loom)` a `SeqCst` fence before each of the two loads stands for that
//! ordering (`tests/loom_bitmap.rs`).

#![forbid(unsafe_code)]

#[cfg(not(loom))]
use core::sync::atomic::{AtomicUsize, Ordering};

#[cfg(loom)]
use crate::loom_sync::{AtomicUsize, Ordering, fence};

/// A word of bits (`mi_bfield_t`).
pub type Bfield = usize;

/// Bits in a [`Bfield`] (`MI_BFIELD_BITS`).
pub const BFIELD_BITS: usize = Bfield::BITS as usize;

/// The low bit of every byte (`MI_BFIELD_LO_BIT8`).
const BFIELD_LO_BIT8: Bfield = Bfield::MAX / 0xFF;

/// The high bit of every byte (`MI_BFIELD_HI_BIT8`).
const BFIELD_HI_BIT8: Bfield = BFIELD_LO_BIT8 << 7;

/// Bits in a chunk (`MI_BCHUNK_BITS`): 512 on 64-bit, 256 on 32-bit, as
/// upstream's default slice size gives (`MI_BCHUNK_BITS_SHIFT`).
pub const BCHUNK_BITS: usize = <Bchunk>::BITS;

/// Bytes in a chunk (`MI_BCHUNK_SIZE`).
pub const BCHUNK_SIZE: usize = BCHUNK_BITS / 8;

/// Fields in a chunk (`MI_BCHUNK_FIELDS`): 8 on 64- and 32-bit.
pub const BCHUNK_FIELDS: usize = 8;

// Keep the production methods non-generic so rustc makes the same
// inlining decisions on the search paths. Under Kani, `FIELDS` is a
// const parameter of the same methods.
#[cfg(not(kani))]
use BCHUNK_FIELDS as FIELDS;

/// Chunks a bitmap can have: one per chunkmap bit
/// (`MI_BITMAP_MAX_CHUNK_COUNT`).
pub const BITMAP_MAX_CHUNK_COUNT: usize = BCHUNK_BITS;

/// Bits a bitmap can have (`MI_BITMAP_MAX_BIT_COUNT`).
pub const BITMAP_MAX_BIT_COUNT: usize = BITMAP_MAX_CHUNK_COUNT * BCHUNK_BITS;

#[cfg(not(loom))]
const _: () = assert!(core::mem::size_of::<Bchunk>() == BCHUNK_SIZE);
#[cfg(not(loom))]
const _: () = assert!(core::mem::align_of::<Bchunk>() == BCHUNK_SIZE);

// ---------------------------------------------------------------------------
// bfields
// ---------------------------------------------------------------------------

/// `mi_bfield_popcount`.
#[inline]
pub const fn bfield_popcount(x: Bfield) -> usize {
    x.count_ones() as usize
}

/// `mi_bfield_clear_least_bit`.
#[inline]
pub const fn bfield_clear_least_bit(x: Bfield) -> Bfield {
    x & x.wrapping_sub(1)
}

/// `mi_bfield_find_least_bit`: the index of the least set bit, if any.
#[inline]
pub const fn bfield_find_least_bit(x: Bfield) -> Option<usize> {
    if x == 0 {
        None
    } else {
        Some(x.trailing_zeros() as usize)
    }
}

/// `mi_bfield_find_highest_bit`: the index of the highest set bit, if any.
#[inline]
pub const fn bfield_find_highest_bit(x: Bfield) -> Option<usize> {
    if x == 0 {
        None
    } else {
        Some(BFIELD_BITS - 1 - x.leading_zeros() as usize)
    }
}

/// `mi_bfield_foreach_bit`: the least set bit of `x`, cleared from `x`.
#[inline]
pub const fn bfield_foreach_bit(x: &mut Bfield) -> Option<usize> {
    let found = bfield_find_least_bit(*x);
    *x = bfield_clear_least_bit(*x);
    found
}

/// `mi_bfield_mask`: `bit_count` bits shifted left by `shiftl`. Zero for a
/// zero count or a shift of a whole field; bits shifted past the field are
/// dropped.
#[inline]
pub const fn bfield_mask(bit_count: usize, shiftl: usize) -> Bfield {
    if shiftl >= BFIELD_BITS {
        return 0;
    }
    let mask0 = if bit_count < BFIELD_BITS {
        (1 << bit_count) - 1
    } else {
        Bfield::MAX
    };
    mask0 << shiftl
}

/// `floor(2^64 / d) + 1` for each divisor `d` of [`cycle_start`] (Lemire's
/// fastmod), so the modulo it takes compiles to multiplies: the shipped
/// object holds no division (`tools/div-scan-targets.sh`).
const CYCLE_MOD: [u64; BFIELD_BITS + 1] = {
    let mut t = [0u64; BFIELD_BITS + 1];
    let mut d = 1;
    while d <= BFIELD_BITS {
        t[d] = (u64::MAX / d as u64).wrapping_add(1);
        d += 1;
    }
    t
};

/// `(uint32_t)tseq % (uint32_t)cycle`, the start of a cycle iteration, for
/// `cycle <= BFIELD_BITS`; 0 for any other cycle.
#[inline]
fn cycle_start(tseq: usize, cycle: usize) -> usize {
    let Some(&m) = CYCLE_MOD.get(cycle) else {
        return 0;
    };
    let low = m.wrapping_mul(u64::from(tseq as u32));
    ((u128::from(low) * cycle as u128) >> 64) as usize
}

/// `mi_bfield_iterate`: the set bits of `bfield`, those in `[start, cycle)`
/// first, then those of `[0, start)` and `[cycle, BFIELD_BITS)`. Threads
/// start at different points to spread contention, and search the accessed
/// part (below `cycle`) first to reuse it.
pub struct BfieldCycle {
    bfield: Bfield,
    cycle_mask: Bfield,
    b: Bfield,
    bcount: usize,
}

impl BfieldCycle {
    /// `mi_bfield_iterate(bfield, start, cycle)`.
    #[inline]
    pub const fn new(bfield: Bfield, start: usize, cycle: usize) -> Self {
        let cycle_mask = bfield_mask(cycle.saturating_sub(start), start);
        Self {
            bfield,
            cycle_mask,
            b: bfield & cycle_mask,
            bcount: bfield_popcount(bfield),
        }
    }
}

impl Iterator for BfieldCycle {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.bcount == 0 {
            return None;
        }
        self.bcount -= 1;
        if self.b == 0 {
            self.b = self.bfield & !self.cycle_mask;
        }
        let idx = bfield_find_least_bit(self.b)?;
        self.b = bfield_clear_least_bit(self.b);
        Some(idx)
    }
}

/// `mi_bfield_cycle_iterate`: [`BfieldCycle`] from `tseq % cycle`.
#[inline]
pub fn bfield_cycle_iterate(bfield: Bfield, tseq: usize, cycle: usize) -> BfieldCycle {
    BfieldCycle::new(bfield, cycle_start(tseq, cycle), cycle)
}

// ------- atomic bfields ----------------------------------------------------

/// `mi_bfield_atomic_set`: whether bit `idx` went from 0 to 1. `SeqCst`
/// for the chunkmap protocol (module documentation).
#[inline]
fn bfield_atomic_set(b: &AtomicUsize, idx: usize) -> bool {
    let mask = bfield_mask(1, idx);
    let old = b.fetch_or(mask, Ordering::SeqCst);
    old & mask == 0
}

/// `mi_bfield_atomic_clear`: whether bit `idx` went from 1 to 0, and whether
/// the field is now zero.
#[inline]
fn bfield_atomic_clear(b: &AtomicUsize, idx: usize) -> (bool, bool) {
    let mask = bfield_mask(1, idx);
    let old = b.fetch_and(!mask, Ordering::AcqRel);
    (old & mask == mask, old & !mask == 0)
}

/// `mi_bfield_atomic_clear_once_set`: clear bit `idx`, waiting until it is
/// set, calling `yield_now` while it waits.
#[inline]
fn bfield_atomic_clear_once_set(b: &AtomicUsize, idx: usize, mut yield_now: impl FnMut()) {
    let mask = bfield_mask(1, idx);
    let mut old = b.load(Ordering::Relaxed);
    loop {
        if old & mask == 0 {
            old = b.load(Ordering::Acquire);
            while old & mask == 0 {
                yield_now();
                old = b.load(Ordering::Acquire);
            }
        }
        old = b.fetch_and(!mask, Ordering::AcqRel);
        if old & mask != 0 {
            return;
        }
    }
}

/// `mi_bfield_atomic_set_mask`: whether the `mask` bits all went from 0 to
/// 1, and how many were set already. `SeqCst` as `bfield_atomic_set`.
#[inline]
fn bfield_atomic_set_mask(b: &AtomicUsize, mask: Bfield) -> (bool, usize) {
    let old = b.fetch_or(mask, Ordering::SeqCst);
    (old & mask == 0, bfield_popcount(old & mask))
}

/// `mi_bfield_atomic_clear_mask`: whether the `mask` bits all went from 1 to
/// 0, and whether the field is now zero.
#[inline]
fn bfield_atomic_clear_mask(b: &AtomicUsize, mask: Bfield) -> (bool, bool) {
    let old = b.fetch_and(!mask, Ordering::AcqRel);
    (old & mask == mask, old & !mask == 0)
}

/// `mi_bfield_atomic_setX`: set the whole field.
#[inline]
fn bfield_atomic_set_x(b: &AtomicUsize) {
    // Restores bits a failed claim took: `SeqCst` as `bfield_atomic_set`
    // (upstream: release).
    b.swap(Bfield::MAX, Ordering::SeqCst);
}

/// `mi_bfield_atomic_try_clear_mask_optimistic`: clear `mask` with one
/// `fetch_and`; if not all of it was set, set back the bits it took (and
/// flag `did_temp_clear_bits`). Returns whether all went from 1 to 0, and
/// the previous value.
#[inline]
fn bfield_atomic_try_clear_mask_optimistic(
    b: &AtomicUsize,
    mask: Bfield,
    did_temp_clear_bits: &mut bool,
) -> (bool, Bfield) {
    let old = b.fetch_and(!mask, Ordering::AcqRel);
    if old & mask == mask {
        return (true, old);
    }
    if old & mask != 0 {
        // Restore: `SeqCst` as `bfield_atomic_set`.
        b.fetch_or(old & mask, Ordering::SeqCst);
        *did_temp_clear_bits = true;
    }
    (false, old)
}

/// `mi_bfield_atomic_try_clear8_optimistic`: the byte at `idx`.
#[inline]
fn bfield_atomic_try_clear8_optimistic(
    b: &AtomicUsize,
    idx: usize,
    did_temp_clear_bits: &mut bool,
) -> (bool, Bfield) {
    bfield_atomic_try_clear_mask_optimistic(b, bfield_mask(8, idx), did_temp_clear_bits)
}

/// `mi_bfield_atomic_try_clear_mask`: clear `mask` if all of it is set,
/// leaving the field as is otherwise. Returns whether it cleared, and
/// whether the field is (or, on failure, was) zero.
#[inline]
fn bfield_atomic_try_clear_mask(
    b: &AtomicUsize,
    mask: Bfield,
    did_temp_clear_bits: &mut bool,
) -> (bool, bool) {
    let mut old = b.load(Ordering::Relaxed);
    let mut cleared = false;
    if old & mask == mask {
        (cleared, old) = bfield_atomic_try_clear_mask_optimistic(b, mask, did_temp_clear_bits);
    }
    let all_clear = (if cleared { old & !mask } else { old }) == 0;
    (cleared, all_clear)
}

/// `mi_bfield_atomic_try_clearX`: clear the whole field if all of it is set.
#[inline]
fn bfield_atomic_try_clear_x(b: &AtomicUsize) -> (bool, bool) {
    let old = b.load(Ordering::Relaxed);
    if old == Bfield::MAX {
        match b.compare_exchange(old, 0, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return (true, true),
            Err(cur) => return (false, cur == 0),
        }
    }
    (false, old == 0)
}

/// `mi_bfield_atomic_is_set_mask` / `_is_clear_mask`.
#[inline]
fn bfield_atomic_is_xset_mask(set: bool, b: &AtomicUsize, mask: Bfield) -> bool {
    let x = b.load(Ordering::Acquire);
    if set { x & mask == mask } else { x & mask == 0 }
}

/// `mi_bfield_atomic_popcount_mask`.
#[inline]
fn bfield_atomic_popcount_mask(b: &AtomicUsize, mask: Bfield) -> usize {
    bfield_popcount(b.load(Ordering::Acquire) & mask)
}

// ---------------------------------------------------------------------------
// chunks
// ---------------------------------------------------------------------------

/// `mi_bchunk_t`, aligned to the production chunk size. Only the proofs
/// use fewer than [`BCHUNK_FIELDS`] atomic fields.
#[cfg_attr(target_pointer_width = "64", repr(C, align(64)))]
#[cfg_attr(not(target_pointer_width = "64"), repr(C, align(32)))]
pub struct Bchunk<const N: usize = BCHUNK_FIELDS> {
    bfields: [AtomicUsize; N],
}

/// A chunkmap: one bit per chunk of a bitmap (`mi_bchunkmap_t`).
pub type Bchunkmap<const N: usize = BCHUNK_FIELDS> = Bchunk<N>;

impl<#[cfg(kani)] const FIELDS: usize> Default for Bchunk<FIELDS> {
    fn default() -> Self {
        Self {
            bfields: core::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }
}

impl Bchunk {
    /// An all-clear chunk.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<#[cfg(kani)] const FIELDS: usize> Bchunk<FIELDS> {
    pub(crate) const BITS: usize = FIELDS * BFIELD_BITS;

    /// The per-chunk pieces of the range `idx .. idx + n`: `(chunk, cidx, m)`.
    fn chunk_pieces(idx: usize, n: usize) -> impl Iterator<Item = (usize, usize, usize)> {
        let mut chunk_idx = idx / Self::BITS;
        let mut cidx = idx % Self::BITS;
        let mut n = n;
        core::iter::from_fn(move || {
            if n == 0 {
                return None;
            }
            let m = (Self::BITS - cidx).min(n);
            let piece = (chunk_idx, cidx, m);
            n -= m;
            cidx = 0;
            chunk_idx += 1;
            Some(piece)
        })
    }

    /// Chunks for `bit_count` bits, rounded up and capped at `max`.
    #[inline]
    const fn chunks_for(bit_count: usize, max: usize) -> usize {
        let c = bit_count.div_ceil(Self::BITS);
        if c < max { c } else { max }
    }

    /// Whether `cidx .. cidx + n` lies in a chunk.
    #[inline]
    const fn fits_chunk(cidx: usize, n: usize) -> bool {
        cidx <= Self::BITS && n <= Self::BITS - cidx
    }

    /// A chunk holding `fields`: a symbolic chunk for the proofs.
    #[cfg(kani)]
    pub(crate) fn from_fields(fields: [Bfield; FIELDS]) -> Self {
        Self {
            bfields: fields.map(AtomicUsize::new),
        }
    }

    /// Field `i`. The remainder keeps any index in the chunk and compiles
    /// to a mask for [`BCHUNK_FIELDS`].
    #[inline]
    fn field(&self, i: usize) -> &AtomicUsize {
        const { assert!(FIELDS > 0) };
        &self.bfields[i % FIELDS]
    }

    /// The fields, `Relaxed`: a snapshot for tests and the differential.
    pub fn load_fields(&self) -> [Bfield; FIELDS] {
        core::array::from_fn(|i| self.field(i).load(Ordering::Relaxed))
    }

    /// `mi_bchunk_set`: whether bit `cidx` went from 0 to 1. False and no
    /// change past the chunk.
    #[inline]
    pub fn set(&self, cidx: usize) -> bool {
        if cidx >= Self::BITS {
            return false;
        }
        bfield_atomic_set(self.field(cidx / BFIELD_BITS), cidx % BFIELD_BITS)
    }

    /// `mi_bchunk_setNX`: `n <= BFIELD_BITS` bits, over at most two fields.
    #[inline]
    fn set_nx(&self, cidx: usize, n: usize) -> (bool, usize) {
        let i = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if idx + n <= BFIELD_BITS {
            bfield_atomic_set_mask(self.field(i), bfield_mask(n, idx))
        } else {
            let m = BFIELD_BITS - idx;
            let (all1, set1) = bfield_atomic_set_mask(self.field(i), bfield_mask(m, idx));
            let (all2, set2) = bfield_atomic_set_mask(self.field(i + 1), bfield_mask(n - m, 0));
            (all1 && all2, set1 + set2)
        }
    }

    /// `mi_bchunk_xsetNC`: set or clear `n` bits field by field. Returns
    /// whether all transitioned, how many were set already (set) and whether
    /// every field touched is now zero (clear).
    fn xset_nc(&self, set: bool, cidx: usize, mut n: usize) -> (bool, usize, bool) {
        let mut all_transition = true;
        let mut maybe_all_clear = true;
        let mut total_already_set = 0;
        let mut idx = cidx % BFIELD_BITS;
        let mut field = cidx / BFIELD_BITS;
        while n > 0 {
            let m = (BFIELD_BITS - idx).min(n);
            let mask = bfield_mask(m, idx);
            let (transition, already_set, all_clear) = if set {
                let (t, s) = bfield_atomic_set_mask(self.field(field), mask);
                (t, s, false)
            } else {
                let (t, c) = bfield_atomic_clear_mask(self.field(field), mask);
                (t, 0, c)
            };
            all_transition = all_transition && transition;
            total_already_set += already_set;
            maybe_all_clear = maybe_all_clear && all_clear;
            field += 1;
            idx = 0;
            n -= m;
        }
        (all_transition, total_already_set, maybe_all_clear)
    }

    /// `mi_bchunk_setN`: whether the `n` bits at `cidx` all went from 0 to
    /// 1, and how many were set already. `(false, 0)` and no change if the
    /// range leaves the chunk.
    pub fn set_n(&self, cidx: usize, n: usize) -> (bool, usize) {
        if !Self::fits_chunk(cidx, n) {
            return (false, 0);
        }
        if n == 1 {
            let was_clear = self.set(cidx);
            return (was_clear, usize::from(!was_clear));
        }
        if n <= BFIELD_BITS {
            return self.set_nx(cidx, n);
        }
        let (all, already_set, _) = self.xset_nc(true, cidx, n);
        (all, already_set)
    }

    /// `mi_bchunk_clear`: whether bit `cidx` went from 1 to 0, and whether
    /// its field is now zero. `(false, false)` past the chunk.
    #[inline]
    pub fn clear(&self, cidx: usize) -> (bool, bool) {
        if cidx >= Self::BITS {
            return (false, false);
        }
        bfield_atomic_clear(self.field(cidx / BFIELD_BITS), cidx % BFIELD_BITS)
    }

    /// `mi_bchunk_clearN`: whether the `n` bits at `cidx` all went from 1 to
    /// 0, and whether the fields touched may all be zero now.
    /// `(false, false)` and no change if the range leaves the chunk.
    pub fn clear_n(&self, cidx: usize, n: usize) -> (bool, bool) {
        if !Self::fits_chunk(cidx, n) {
            return (false, false);
        }
        if n == 1 {
            return self.clear(cidx);
        }
        let (all, _, maybe_all_clear) = self.xset_nc(false, cidx, n);
        (all, maybe_all_clear)
    }

    /// `mi_bchunk_popcountNC`.
    fn popcount_nc(&self, mut field_idx: usize, mut idx: usize, mut n: usize) -> usize {
        let mut count = 0;
        while n > 0 {
            let m = (BFIELD_BITS - idx).min(n);
            count += bfield_atomic_popcount_mask(self.field(field_idx), bfield_mask(m, idx));
            field_idx += 1;
            idx = 0;
            n -= m;
        }
        count
    }

    /// `mi_bchunk_popcountN`: set bits among the `n` at `cidx`. 0 if the
    /// range leaves the chunk.
    pub fn popcount_n(&self, cidx: usize, n: usize) -> usize {
        if n == 0 || !Self::fits_chunk(cidx, n) {
            return 0;
        }
        let i = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if n == 1 {
            return usize::from(bfield_atomic_is_xset_mask(
                true,
                self.field(i),
                bfield_mask(1, idx),
            ));
        }
        if idx + n <= BFIELD_BITS {
            return bfield_atomic_popcount_mask(self.field(i), bfield_mask(n, idx));
        }
        self.popcount_nc(i, idx, n)
    }

    /// `mi_bchunk_is_xsetNC`.
    fn is_xset_nc(&self, set: bool, mut field_idx: usize, mut idx: usize, mut n: usize) -> bool {
        while n > 0 {
            let m = (BFIELD_BITS - idx).min(n);
            if !bfield_atomic_is_xset_mask(set, self.field(field_idx), bfield_mask(m, idx)) {
                return false;
            }
            field_idx += 1;
            idx = 0;
            n -= m;
        }
        true
    }

    /// `mi_bchunk_is_xsetN`: whether the `n` bits at `cidx` are all set
    /// (`set`) or all clear. False if the range leaves the chunk.
    pub fn is_xset_n(&self, set: bool, cidx: usize, n: usize) -> bool {
        if !Self::fits_chunk(cidx, n) {
            return false;
        }
        if n == 0 {
            return true;
        }
        let i = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if idx + n <= BFIELD_BITS {
            return bfield_atomic_is_xset_mask(set, self.field(i), bfield_mask(n, idx));
        }
        self.is_xset_nc(set, i, idx, n)
    }

    /// `mi_bchunk_try_clearNX`: `n <= BFIELD_BITS` bits over at most two
    /// fields, all or none.
    #[inline]
    fn try_clear_nx(&self, cidx: usize, n: usize, did_temp_clear_bits: &mut bool) -> (bool, bool) {
        let i = cidx / BFIELD_BITS;
        let idx = cidx % BFIELD_BITS;
        if idx + n <= BFIELD_BITS {
            return bfield_atomic_try_clear_mask(
                self.field(i),
                bfield_mask(n, idx),
                did_temp_clear_bits,
            );
        }
        let m = BFIELD_BITS - idx;
        let (ok1, clear1) =
            bfield_atomic_try_clear_mask(self.field(i), bfield_mask(m, idx), did_temp_clear_bits);
        if !ok1 {
            return (false, false);
        }
        let (ok2, clear2) = bfield_atomic_try_clear_mask(
            self.field(i + 1),
            bfield_mask(n - m, 0),
            did_temp_clear_bits,
        );
        if !ok2 {
            bfield_atomic_set_mask(self.field(i), bfield_mask(m, idx));
            *did_temp_clear_bits = true;
            return (false, false);
        }
        (true, clear1 && clear2)
    }

    /// `mi_bchunk_try_clearNC`: any `n` bits, all or none; a field that fails
    /// sets back the fields before it.
    fn try_clear_nc(
        &self,
        cidx: usize,
        mut n: usize,
        did_temp_clear_bits: &mut bool,
    ) -> (bool, bool) {
        if n == 0 {
            return (true, true);
        }
        let start_idx = cidx % BFIELD_BITS;
        let start_field = cidx / BFIELD_BITS;
        let mut field = start_field;
        let m = (BFIELD_BITS - start_idx).min(n);
        let mask_start = bfield_mask(m, start_idx);
        let (ok, mut maybe_all_clear) =
            bfield_atomic_try_clear_mask(self.field(field), mask_start, did_temp_clear_bits);
        if !ok {
            return (false, false);
        }
        n -= m;
        let mut failed = false;
        while n >= BFIELD_BITS {
            field += 1;
            let (ok, field_is_clear) = bfield_atomic_try_clear_x(self.field(field));
            if !ok {
                failed = true;
                break;
            }
            maybe_all_clear = maybe_all_clear && field_is_clear;
            n -= BFIELD_BITS;
        }
        if !failed && n > 0 {
            field += 1;
            let (ok, field_is_clear) = bfield_atomic_try_clear_mask(
                self.field(field),
                bfield_mask(n, 0),
                did_temp_clear_bits,
            );
            if ok {
                maybe_all_clear = maybe_all_clear && field_is_clear;
            } else {
                failed = true;
            }
        }
        if !failed {
            return (true, maybe_all_clear);
        }
        // `field` failed: set back every field before it.
        *did_temp_clear_bits = true;
        while field > start_field {
            field -= 1;
            if field == start_field {
                bfield_atomic_set_mask(self.field(field), mask_start);
            } else {
                bfield_atomic_set_x(self.field(field));
            }
        }
        (false, false)
    }

    /// `mi_bchunk_try_clearN`: clear the `n` bits at `cidx` if all are set,
    /// leaving them as they were otherwise. Returns whether it cleared, and
    /// whether the fields touched may all be zero now. `did_temp_clear_bits`
    /// is set when bits were cleared for a moment and set back (a concurrent
    /// search may have cleared the chunkmap bit meanwhile). `(false, false)`
    /// and no change if the range leaves the chunk.
    pub fn try_clear_n(
        &self,
        cidx: usize,
        n: usize,
        did_temp_clear_bits: &mut bool,
    ) -> (bool, bool) {
        if !Self::fits_chunk(cidx, n) {
            return (false, false);
        }
        if n <= BFIELD_BITS {
            return self.try_clear_nx(cidx, n, did_temp_clear_bits);
        }
        self.try_clear_nc(cidx, n, did_temp_clear_bits)
    }

    /// `mi_bchunk_try_find_and_clear_at`: clear the least set bit of field
    /// `i`, trying at most five times.
    #[inline]
    fn try_find_and_clear_at(&self, i: usize) -> Option<usize> {
        let bfield = self.field(i);
        let mut b = bfield.load(Ordering::Relaxed);
        let mut tries = 0;
        while b != 0 {
            let mask = b & b.wrapping_neg();
            b = bfield.fetch_and(!mask, Ordering::AcqRel);
            if b & mask == mask {
                return Some(i * BFIELD_BITS + mask.trailing_zeros() as usize);
            }
            tries += 1;
            if tries > 4 {
                break;
            }
        }
        None
    }

    /// `mi_bchunk_try_find_and_clear`: find a set bit and clear it; its index.
    pub fn try_find_and_clear(&self) -> Option<usize> {
        (0..FIELDS).find_map(|i| self.try_find_and_clear_at(i))
    }

    /// `mi_bchunk_try_find_and_clear8_at`: clear the least all-set aligned
    /// byte of field `i`.
    #[inline]
    fn try_find_and_clear8_at(&self, i: usize, did_temp_clear_bits: &mut bool) -> Option<usize> {
        let bfield = self.field(i);
        let mut b = bfield.load(Ordering::Relaxed);
        let mut tries = 0;
        while b != 0 {
            // The low bit of each byte that is 0xFF. Exact for the least such
            // byte, which is the only one used.
            let has_set8 = ((!b).wrapping_sub(BFIELD_LO_BIT8) & (b & BFIELD_HI_BIT8)) >> 7;
            let bitidx = bfield_find_least_bit(has_set8)?;
            let cleared;
            (cleared, b) = bfield_atomic_try_clear8_optimistic(bfield, bitidx, did_temp_clear_bits);
            if cleared {
                return Some(i * BFIELD_BITS + bitidx);
            }
            tries += 1;
            if tries > 4 {
                break;
            }
        }
        None
    }

    /// `mi_bchunk_try_find_and_clear8`: find an aligned byte with all bits
    /// set and clear it; the index of its first bit.
    pub fn try_find_and_clear8(&self, did_temp_clear_bits: &mut bool) -> Option<usize> {
        (0..FIELDS).find_map(|i| self.try_find_and_clear8_at(i, did_temp_clear_bits))
    }

    /// `mi_bchunk_try_find_and_clearNX`: find `0 < n <= BFIELD_BITS` set bits
    /// (crossing at most one field boundary) and clear them; their index.
    pub fn try_find_and_clear_nx(&self, n: usize, did_temp_clear_bits: &mut bool) -> Option<usize> {
        if n == 0 || n > BFIELD_BITS {
            return None;
        }
        let mask = bfield_mask(n, 0);
        for i in 0..FIELDS {
            let mut b = self.field(i).load(Ordering::Relaxed);
            // A run inside the field?
            while let Some(idx) = bfield_find_least_bit(b) {
                if idx + n > BFIELD_BITS {
                    break;
                }
                let bmask = mask << idx;
                if b & bmask == bmask {
                    let (cleared, prev) = bfield_atomic_try_clear_mask_optimistic(
                        self.field(i),
                        bmask,
                        did_temp_clear_bits,
                    );
                    if cleared {
                        return Some(i * BFIELD_BITS + idx);
                    }
                    b = prev;
                } else {
                    // Drop the least run of ones.
                    b &= b.wrapping_add(1 << idx);
                }
            }
            // A run crossing into the next field?
            if b != 0 && i < FIELDS - 1 {
                let post = b.leading_ones() as usize;
                if post > 0 {
                    let pre = self.field(i + 1).load(Ordering::Relaxed).trailing_ones() as usize;
                    if post + pre >= n {
                        let cidx = i * BFIELD_BITS + (BFIELD_BITS - post);
                        if self.try_clear_nx(cidx, n, did_temp_clear_bits).0 {
                            return Some(cidx);
                        }
                    }
                }
            }
        }
        None
    }

    /// `mi_bchunk_try_find_and_clearNC`: find `0 < n <= Self::BITS` set bits
    /// and clear them; their index. Scans for a run first, then claims it.
    pub fn try_find_and_clear_nc(&self, n: usize, did_temp_clear_bits: &mut bool) -> Option<usize> {
        if n == 0 || n > Self::BITS {
            return None;
        }
        let skip_count = (n - 1) / BFIELD_BITS;
        let mut i = 0;
        while i < FIELDS - skip_count {
            let mut m = n;
            let b = self.field(i).load(Ordering::Relaxed);
            let mut ones = b.leading_ones() as usize;
            let cidx = i * BFIELD_BITS + (BFIELD_BITS - ones);
            if ones >= m {
                m = 0;
            } else if ones > 0 {
                m -= ones;
                let mut j = 1;
                while i + j < FIELDS {
                    let b = self.field(i + j).load(Ordering::Relaxed);
                    ones = b.trailing_ones() as usize;
                    if ones >= m {
                        m = 0;
                        break;
                    } else if ones == BFIELD_BITS {
                        j += 1;
                        m -= BFIELD_BITS;
                    } else {
                        // Too short: go on from the last field scanned.
                        i = i + j - 1;
                        break;
                    }
                }
            }
            if m == 0 && self.try_clear_n(cidx, n, did_temp_clear_bits).0 {
                return Some(cidx);
            }
            i += 1;
        }
        None
    }

    /// `mi_bchunk_clear_once_set`: clear bit `cidx` once it is set, calling
    /// `yield_now` while it is clear (an abandoned page being claimed is
    /// freed meanwhile). Nothing past the chunk.
    pub fn clear_once_set(&self, cidx: usize, yield_now: impl FnMut()) {
        if cidx >= Self::BITS {
            return;
        }
        bfield_atomic_clear_once_set(
            self.field(cidx / BFIELD_BITS),
            cidx % BFIELD_BITS,
            yield_now,
        );
    }

    /// `mi_bchunk_all_are_clear_relaxed`.
    pub fn all_are_clear_relaxed(&self) -> bool {
        self.bfields.iter().all(|b| b.load(Ordering::Relaxed) == 0)
    }

    /// `mi_bchunk_all_are_clear_seq_cst` (`bitmap.c`): see the module
    /// documentation for the pairing.
    fn all_are_clear_seq_cst(&self) -> bool {
        self.bfields.iter().all(|b| b.load(Ordering::SeqCst) == 0)
    }

    /// `mi_bchunk_all_are_set_relaxed`.
    pub fn all_are_set_relaxed(&self) -> bool {
        self.bfields
            .iter()
            .all(|b| b.load(Ordering::Relaxed) == Bfield::MAX)
    }

    /// `mi_bchunk_bsr`: the highest set bit.
    pub fn bsr(&self) -> Option<usize> {
        (0..FIELDS).rev().find_map(|i| {
            bfield_find_highest_bit(self.field(i).load(Ordering::Relaxed))
                .map(|idx| i * BFIELD_BITS + idx)
        })
    }

    /// `mi_bchunk_bsr_inv`: the highest clear bit.
    pub fn bsr_inv(&self) -> Option<usize> {
        (0..FIELDS).rev().find_map(|i| {
            bfield_find_highest_bit(!self.field(i).load(Ordering::Relaxed))
                .map(|idx| i * BFIELD_BITS + idx)
        })
    }

    /// `mi_bchunk_popcount`.
    pub fn popcount(&self) -> usize {
        self.bfields
            .iter()
            .map(|b| bfield_popcount(b.load(Ordering::Relaxed)))
            .sum()
    }

    /// Clear every bit, `Relaxed` (`mi_memzero_aligned` of a bitmap's
    /// init).
    fn zero(&self) {
        for b in &self.bfields {
            b.store(0, Ordering::Relaxed);
        }
    }
}

/// `mi_bchunks_unsafe_setN`: set `n` bits at `idx` across `chunks`, and the
/// chunkmap bits of the chunks touched. Not atomic as a whole (upstream's
/// `unsafe`): only for a bitmap no other thread sees yet. The callers cut
/// the range at the bitmap's end.
fn bchunks_unsafe_set_n(chunks: &[Bchunk], cmap: &Bchunkmap, idx: usize, mut n: usize) {
    if n == 0 {
        return;
    }
    let mut chunk_idx = idx / BCHUNK_BITS;
    let cidx = idx % BCHUNK_BITS;
    let ccount = (cidx + n - 1) / BCHUNK_BITS + 1;
    cmap.set_n(chunk_idx, ccount);
    let m = (BCHUNK_BITS - cidx).min(n);
    if let Some(c) = chunks.get(chunk_idx) {
        c.set_n(cidx, m);
    }
    chunk_idx += 1;
    n -= m;
    let mid_chunks = n / BCHUNK_BITS;
    for c in chunks.iter().skip(chunk_idx).take(mid_chunks) {
        for b in &c.bfields {
            b.store(Bfield::MAX, Ordering::Relaxed);
        }
    }
    chunk_idx += mid_chunks;
    n -= mid_chunks * BCHUNK_BITS;
    if n > 0
        && let Some(c) = chunks.get(chunk_idx)
    {
        c.set_n(0, n);
    }
}

// ---------------------------------------------------------------------------
// chunkmaps
// ---------------------------------------------------------------------------

/// `mi_bchunkmap_is_set_relaxed`.
#[inline]
fn bchunkmap_is_set_relaxed(cmap: &Bchunkmap, chunk_idx: usize) -> bool {
    let b = cmap.field(chunk_idx / BFIELD_BITS).load(Ordering::Relaxed);
    b & bfield_mask(1, chunk_idx % BFIELD_BITS) != 0
}

/// `mi_bchunkmap_is_set_seq_cst`: see the module documentation.
#[inline]
fn bchunkmap_is_set_seq_cst<#[cfg(kani)] const FIELDS: usize>(
    cmap: &Bchunkmap<FIELDS>,
    chunk_idx: usize,
) -> bool {
    #[cfg(loom)]
    fence(Ordering::SeqCst);
    let b = cmap.field(chunk_idx / BFIELD_BITS).load(Ordering::SeqCst);
    b & bfield_mask(1, chunk_idx % BFIELD_BITS) != 0
}

/// `mi_bchunkmap_set`: set a chunkmap bit after setting bits in its chunk,
/// without writing the shared map when it is set already.
#[inline]
pub fn bchunkmap_set<#[cfg(kani)] const FIELDS: usize>(cmap: &Bchunkmap<FIELDS>, chunk_idx: usize) {
    if !bchunkmap_is_set_seq_cst(cmap, chunk_idx) {
        cmap.set(chunk_idx);
    }
}

/// `mi_bchunkmap_try_clear`: clear the chunkmap bit of `chunk` if it is all
/// clear, and set it back if a bit was set in the chunk meanwhile. Whether
/// it stayed clear.
pub fn bchunkmap_try_clear<#[cfg(kani)] const FIELDS: usize>(
    cmap: &Bchunkmap<FIELDS>,
    chunk_idx: usize,
    chunk: &Bchunk<FIELDS>,
) -> bool {
    if !chunk.all_are_clear_relaxed() {
        return false;
    }
    // `SeqCst`: the chunkmap protocol (module documentation).
    let mask = bfield_mask(1, chunk_idx % BFIELD_BITS);
    cmap.field(chunk_idx / BFIELD_BITS)
        .fetch_and(!mask, Ordering::SeqCst);
    #[cfg(loom)]
    fence(Ordering::SeqCst);
    if !chunk.all_are_clear_seq_cst() {
        cmap.set(chunk_idx);
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// bitmap
// ---------------------------------------------------------------------------

/// An atomic bitmap of up to [`BITMAP_MAX_CHUNK_COUNT`] chunks with its
/// chunkmap (`mi_bitmap_t`). `C` is an array of chunks to build one, a
/// slice to use it. The chunks and their map each have `N` fields.
#[repr(C)]
pub struct Bitmap<C: ?Sized = [Bchunk], const N: usize = BCHUNK_FIELDS> {
    /// Chunks in use, at most `chunks.len()`; 0 until (lazily) initialized.
    chunk_count: AtomicUsize,
    chunkmap: Bchunkmap<N>,
    chunks: C,
}

impl<#[cfg(kani)] const FIELDS: usize, const COUNT: usize> Bitmap<[Bchunk<FIELDS>; COUNT], FIELDS> {
    /// A zeroed bitmap of `COUNT` chunks with no chunk in use: memory as an
    /// arena hands it to [`Bitmap::init`] or [`Bitmap::ensure_init`].
    pub fn new() -> Self {
        Self {
            chunk_count: AtomicUsize::new(0),
            chunkmap: Bchunk::default(),
            chunks: core::array::from_fn(|_| Bchunk::default()),
        }
    }
}

impl<#[cfg(kani)] const FIELDS: usize, const COUNT: usize> Default
    for Bitmap<[Bchunk<FIELDS>; COUNT], FIELDS>
{
    fn default() -> Self {
        Self::new()
    }
}

impl Bitmap {
    /// `mi_bitmap_size`: bytes and chunks of a bitmap of `bit_count` bits
    /// (rounded up to whole chunks, at most [`BITMAP_MAX_CHUNK_COUNT`]).
    pub const fn size(bit_count: usize) -> (usize, usize) {
        let chunk_count = <Bchunk>::chunks_for(bit_count, BITMAP_MAX_CHUNK_COUNT);
        (
            core::mem::offset_of!(Bitmap<[Bchunk; 1]>, chunks) + chunk_count * BCHUNK_SIZE,
            chunk_count,
        )
    }

    /// `mi_bitmap_init`: all clear, with the chunks of `bit_count` bits in
    /// use (at most the chunks it has); skips the zeroing if
    /// `already_zero`. Returns its size.
    pub fn init(&self, bit_count: usize, already_zero: bool) -> usize {
        let chunk_count =
            <Bchunk>::chunks_for(bit_count, BITMAP_MAX_CHUNK_COUNT.min(self.chunks.len()));
        if !already_zero {
            self.chunkmap.zero();
            for c in self.chunks.iter().take(chunk_count) {
                c.zero();
            }
        }
        // Release: publishes the zeroing to the threads that load the count.
        self.chunk_count.store(chunk_count, Ordering::Release);
        Self::size(chunk_count * BCHUNK_BITS).0
    }

    /// `mi_bitmap_unsafe_setN`: see `bchunks_unsafe_set_n`.
    pub fn unsafe_set_n(&self, idx: usize, n: usize) {
        let Some(n) = self.clamp(idx, n) else { return };
        bchunks_unsafe_set_n(&self.chunks, &self.chunkmap, idx, n);
    }
}

impl<#[cfg(kani)] const FIELDS: usize> Bitmap<[Bchunk<FIELDS>], FIELDS> {
    /// `mi_bitmap_ensure_init`: put the chunks of `bit_count` bits in use if
    /// none are (zeroed memory reads as an empty bitmap until then).
    /// Idempotent, so racing callers are fine.
    pub fn ensure_init(&self, bit_count: usize) {
        if self.chunk_count.load(Ordering::Relaxed) == 0 {
            let chunk_count = Bchunk::<FIELDS>::chunks_for(
                bit_count,
                Bchunkmap::<FIELDS>::BITS.min(self.chunks.len()),
            );
            // Release: pairs with the loads of the count, as in `init`.
            self.chunk_count.store(chunk_count, Ordering::Release);
        }
    }

    /// `mi_bitmap_chunk_count`.
    #[inline]
    pub fn chunk_count(&self) -> usize {
        self.chunk_count.load(Ordering::Relaxed)
    }

    /// `mi_bitmap_max_bits`.
    #[inline]
    pub fn max_bits(&self) -> usize {
        self.chunk_count() * Bchunk::<FIELDS>::BITS
    }

    /// The chunkmap: for tests and the differential.
    pub const fn chunkmap(&self) -> &Bchunkmap<FIELDS> {
        &self.chunkmap
    }

    /// The chunks: for tests and the differential.
    pub const fn chunks(&self) -> &[Bchunk<FIELDS>] {
        &self.chunks
    }

    /// `mi_bitmap_chunkmap_set`.
    #[inline]
    fn chunkmap_set(&self, chunk_idx: usize) {
        bchunkmap_set(&self.chunkmap, chunk_idx);
    }

    /// `mi_bitmap_chunkmap_try_clear`.
    #[inline]
    fn chunkmap_try_clear(&self, chunk_idx: usize) -> bool {
        self.chunks
            .get(chunk_idx)
            .is_some_and(|c| bchunkmap_try_clear(&self.chunkmap, chunk_idx, c))
    }

    /// The range `idx .. idx + n` cut at the bitmap's end, upstream's
    /// "paranoia" branch: `None` if `idx` is past it.
    #[inline]
    fn clamp(&self, idx: usize, n: usize) -> Option<usize> {
        let maxbits = self.max_bits();
        if idx.saturating_add(n) > maxbits {
            if idx >= maxbits {
                return None;
            }
            return Some(maxbits - idx);
        }
        Some(n)
    }

    /// `mi_bitmap_setN`: whether the `n` bits at `idx` (which may cross
    /// chunks) all went from 0 to 1, and how many were set already.
    pub fn set_n(&self, idx: usize, n: usize) -> (bool, usize) {
        let Some(n) = self.clamp(idx, n) else {
            return (false, 0);
        };
        let mut were_allclear = true;
        let mut already_set = 0;
        for (chunk_idx, cidx, m) in Bchunk::<FIELDS>::chunk_pieces(idx, n) {
            let Some(chunk) = self.chunks.get(chunk_idx) else {
                break;
            };
            let (allclear, set) = chunk.set_n(cidx, m);
            were_allclear = allclear && were_allclear;
            already_set += set;
            self.chunkmap_set(chunk_idx);
        }
        (were_allclear, already_set)
    }

    /// `mi_bitmap_clearN`: whether the `n` bits at `idx` (which may cross
    /// chunks) all went from 1 to 0.
    pub fn clear_n(&self, idx: usize, n: usize) -> bool {
        let Some(n) = self.clamp(idx, n) else {
            return false;
        };
        let mut were_allset = true;
        for (chunk_idx, cidx, m) in Bchunk::<FIELDS>::chunk_pieces(idx, n) {
            let Some(chunk) = self.chunks.get(chunk_idx) else {
                break;
            };
            let (allset, maybe_all_clear) = chunk.clear_n(cidx, m);
            were_allset = allset && were_allset;
            if maybe_all_clear {
                self.chunkmap_try_clear(chunk_idx);
            }
        }
        were_allset
    }

    /// `mi_bitmap_popcountN`: set bits among the `n` at `idx`.
    pub fn popcount_n(&self, idx: usize, n: usize) -> usize {
        let Some(n) = self.clamp(idx, n) else {
            return 0;
        };
        Bchunk::<FIELDS>::chunk_pieces(idx, n)
            .map(|(chunk_idx, cidx, m)| {
                self.chunks
                    .get(chunk_idx)
                    .map_or(0, |c| c.popcount_n(cidx, m))
            })
            .sum()
    }

    /// `mi_bitmap_set`: whether bit `idx` went from 0 to 1.
    pub fn set(&self, idx: usize) -> bool {
        self.set_n(idx, 1).0
    }

    /// `mi_bitmap_clear`: whether bit `idx` went from 1 to 0.
    pub fn clear(&self, idx: usize) -> bool {
        self.clear_n(idx, 1)
    }

    /// `mi_bitmap_is_xsetN`: whether the `n` bits at `idx` are all set
    /// (`set`) or all clear.
    pub fn is_xset_n(&self, set: bool, idx: usize, n: usize) -> bool {
        let Some(n) = self.clamp(idx, n) else {
            return false;
        };
        Bchunk::<FIELDS>::chunk_pieces(idx, n).all(|(chunk_idx, cidx, m)| {
            self.chunks
                .get(chunk_idx)
                .is_some_and(|c| c.is_xset_n(set, cidx, m))
        })
    }

    /// `mi_bitmap_is_setN`.
    pub fn is_set_n(&self, idx: usize, n: usize) -> bool {
        self.is_xset_n(true, idx, n)
    }

    /// `mi_bitmap_is_clearN`.
    pub fn is_clear_n(&self, idx: usize, n: usize) -> bool {
        self.is_xset_n(false, idx, n)
    }
}

impl Bitmap {
    /// `mi_bitmap_is_set`.
    pub fn is_set(&self, idx: usize) -> bool {
        self.is_set_n(idx, 1)
    }

    /// `mi_bitmap_is_clear`.
    pub fn is_clear(&self, idx: usize) -> bool {
        self.is_clear_n(idx, 1)
    }

    /// `mi_bitmap_is_all_clear`.
    pub fn is_all_clear(&self) -> bool {
        self.is_xset_n(false, 0, self.max_bits())
    }

    /// `mi_bitmap_find`: call `on_find` on each chunk the chunkmap marks, in
    /// the cycle order of `tseq`, until it returns an index.
    #[inline]
    fn find(&self, tseq: usize, mut on_find: impl FnMut(usize) -> Option<usize>) -> Option<usize> {
        let chunkmap_max = self.chunk_count().div_ceil(BFIELD_BITS);
        for i in 0..chunkmap_max {
            let cmap_entry = self.chunkmap.field(i).load(Ordering::Relaxed);
            let Some(hi) = bfield_find_highest_bit(cmap_entry) else {
                continue;
            };
            // `tseq % 8`: eight start points, to bound the memory touched.
            for eidx in bfield_cycle_iterate(cmap_entry, tseq % 8, hi + 1) {
                if let Some(found) = on_find(i * BFIELD_BITS + eidx) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// `mi_bitmap_try_find_and_claim`: find a set bit, clear it, and offer
    /// its index to `claim`. If `claim` declines, the bit is set again unless
    /// `claim` cleared its `keep_set` argument. The index `claim` accepted.
    pub fn try_find_and_claim(
        &self,
        tseq: usize,
        mut claim: impl FnMut(usize, &mut bool) -> bool,
    ) -> Option<usize> {
        self.find(tseq, |chunk_idx| {
            let chunk = self.chunks.get(chunk_idx)?;
            if let Some(cidx) = chunk.try_find_and_clear() {
                let slice_index = chunk_idx * BCHUNK_BITS + cidx;
                let mut keep_set = true;
                if claim(slice_index, &mut keep_set) {
                    return Some(slice_index);
                }
                if keep_set {
                    chunk.set(cidx);
                    self.chunkmap_set(chunk_idx);
                }
            } else {
                // The chunkmap is conservative: an empty chunk found late is
                // fine.
                self.chunkmap_try_clear(chunk_idx);
            }
            None
        })
    }

    /// `mi_bitmap_clear_once_set`: clear bit `idx` once it is set, calling
    /// `yield_now` while it waits. Nothing past the bitmap.
    pub fn clear_once_set(&self, idx: usize, yield_now: impl FnMut()) {
        if idx >= self.max_bits() {
            return;
        }
        if let Some(chunk) = self.chunks.get(idx / BCHUNK_BITS) {
            chunk.clear_once_set(idx % BCHUNK_BITS, yield_now);
        }
    }

    /// `mi_bitmap_bsr`: the highest set bit. Scans every chunk below the
    /// highest marked one, in case the chunkmap is stale.
    pub fn bsr(&self) -> Option<usize> {
        let chunkmap_max = self.chunk_count().div_ceil(BFIELD_BITS);
        for i in (0..chunkmap_max).rev() {
            let cmap = self.chunkmap.field(i).load(Ordering::Relaxed);
            let Some(cmap_idx) = bfield_find_highest_bit(cmap) else {
                continue;
            };
            for j in (0..=cmap_idx).rev() {
                let chunk_idx = i * BFIELD_BITS + j;
                if let Some(cidx) = self.chunks.get(chunk_idx).and_then(Bchunk::bsr) {
                    return Some(chunk_idx * BCHUNK_BITS + cidx);
                }
            }
        }
        None
    }

    /// The chunks the chunkmap marks, in order, read with `order`.
    fn marked_chunks(&self, order: Ordering) -> impl Iterator<Item = (usize, &Bchunk)> {
        let chunkmap_max = self.chunk_count().div_ceil(BFIELD_BITS);
        (0..chunkmap_max)
            .flat_map(move |i| {
                let mut cmap_entry = self.chunkmap.field(i).load(order);
                core::iter::from_fn(move || {
                    bfield_foreach_bit(&mut cmap_entry).map(|j| i * BFIELD_BITS + j)
                })
            })
            .filter_map(|chunk_idx| self.chunks.get(chunk_idx).map(|c| (chunk_idx, c)))
    }

    /// `mi_bitmap_popcount`: set bits in the chunks the chunkmap marks.
    pub fn popcount(&self) -> usize {
        self.marked_chunks(Ordering::Relaxed)
            .map(|(_, c)| c.popcount())
            .sum()
    }

    /// `_mi_bitmap_forall_set`: `visit(idx, 1)` for each set bit until it
    /// returns false; whether it never did. Loads `Acquire`, cleared bits
    /// included: heap deletion synchronizes with concurrent page releases.
    pub fn forall_set(&self, mut visit: impl FnMut(usize, usize) -> bool) -> bool {
        for (chunk_idx, chunk) in self.marked_chunks(Ordering::Acquire) {
            for j in 0..BCHUNK_FIELDS {
                let base_idx = chunk_idx * BCHUNK_BITS + j * BFIELD_BITS;
                let mut b = chunk.field(j).load(Ordering::Acquire);
                while let Some(bidx) = bfield_foreach_bit(&mut b) {
                    if !visit(base_idx + bidx, 1) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// `_mi_bitmap_forall_setc_ranges`: clear the set bits field by field and
    /// `visit(idx, count)` each run of them (never across a field) until it
    /// returns false, setting back the bits not visited yet; whether it never
    /// did. Purging uses it to purge whole ranges.
    pub fn forall_setc_ranges(&self, mut visit: impl FnMut(usize, usize) -> bool) -> bool {
        for (chunk_idx, chunk) in self.marked_chunks(Ordering::Relaxed) {
            for j in 0..BCHUNK_FIELDS {
                let base_idx = chunk_idx * BCHUNK_BITS + j * BFIELD_BITS;
                let field = chunk.field(j);
                if field.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                // Relaxed: the visitor (purge) works on slices it owns
                // through the arena, not through this map; upstream's
                // ordering.
                let mut b = field.swap(0, Ordering::Relaxed);
                while let Some(bidx) = bfield_find_least_bit(b) {
                    let rng = (b >> bidx).trailing_ones() as usize;
                    b &= !bfield_mask(rng, bidx);
                    if !visit(base_idx + bidx, rng) {
                        if b != 0 {
                            field.fetch_or(b, Ordering::Relaxed);
                        }
                        return false;
                    }
                }
            }
            self.chunkmap_try_clear(chunk_idx);
        }
        true
    }

    /// `_mi_bitmap_forall_setc_rangesn`: as [`Bitmap::forall_setc_ranges`],
    /// but visits only aligned runs of `rngslices` bits (at most a field) and
    /// sets back the bits outside them. Purging uses it to keep transparent
    /// huge pages whole.
    pub fn forall_setc_rangesn(
        &self,
        rngslices: usize,
        mut visit: impl FnMut(usize, usize) -> bool,
    ) -> bool {
        if rngslices <= 1 {
            return self.forall_setc_ranges(visit);
        }
        let rngslices = rngslices.min(BFIELD_BITS);
        for (chunk_idx, chunk) in self.marked_chunks(Ordering::Relaxed) {
            for j in 0..BCHUNK_FIELDS {
                let base_idx = chunk_idx * BCHUNK_BITS + j * BFIELD_BITS;
                let field = chunk.field(j);
                if field.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                // Relaxed, as in `forall_setc_ranges`.
                let b = field.swap(0, Ordering::Relaxed);
                let mut skipped: Bfield = 0;
                let mut shift = 0;
                while rngslices + shift <= BFIELD_BITS {
                    let rngmask = bfield_mask(rngslices, shift);
                    if b & rngmask == rngmask {
                        if !visit(base_idx + shift, rngslices) {
                            let notyet_visited = if rngslices + shift < BFIELD_BITS {
                                b & (Bfield::MAX << (shift + rngslices))
                            } else {
                                0
                            };
                            if notyet_visited | skipped != 0 {
                                field.fetch_or(notyet_visited | skipped, Ordering::Relaxed);
                            }
                            return false;
                        }
                    } else {
                        skipped |= b & rngmask;
                    }
                    shift += rngslices;
                }
                if shift < BFIELD_BITS {
                    // The top bits when `rngslices` does not divide a field.
                    skipped |= b & (Bfield::MAX << shift);
                }
                if skipped != 0 {
                    field.fetch_or(skipped, Ordering::Relaxed);
                }
            }
            self.chunkmap_try_clear(chunk_idx);
        }
        true
    }
}

// ---------------------------------------------------------------------------
// binned bitmap
// ---------------------------------------------------------------------------

/// The size class a chunk of a [`Bbitmap`] is reserved for
/// (`mi_chunkbin_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ChunkBin {
    /// One slice.
    Small = 0,
    /// Any other count up to a chunk.
    Other = 1,
    /// Eight slices.
    Medium = 2,
    /// A field of slices (upstream's `MI_ENABLE_LARGE_PAGES`, off).
    Large = 3,
    /// More than a chunk.
    Huge = 4,
    /// No bin yet: the chunk is completely free.
    None = 5,
}

/// `MI_CBIN_COUNT`.
pub const CBIN_COUNT: usize = 6;

impl ChunkBin {
    /// The bins with a chunkmap, `Small` to `Huge`.
    pub const SIZED: [Self; CBIN_COUNT - 1] = [
        Self::Small,
        Self::Other,
        Self::Medium,
        Self::Large,
        Self::Huge,
    ];

    /// `mi_chunkbin_inc`: the next bin; `None` stays `None`.
    #[inline]
    #[must_use]
    pub const fn inc(self) -> Self {
        match self {
            Self::Small => Self::Other,
            Self::Other => Self::Medium,
            Self::Medium => Self::Large,
            Self::Large => Self::Huge,
            Self::Huge | Self::None => Self::None,
        }
    }
}

/// `mi_chunkbin_of`: the bin of a request of `slice_count` slices.
#[inline]
pub const fn chunkbin_of(slice_count: usize) -> ChunkBin {
    match slice_count {
        1 => ChunkBin::Small,
        8 => ChunkBin::Medium,
        n if n > BCHUNK_BITS => ChunkBin::Huge,
        _ => ChunkBin::Other,
    }
}

/// An atomic bitmap of free slices whose chunks are reserved per size class
/// (`mi_bbitmap_t`). `C` as for [`Bitmap`].
#[repr(C)]
pub struct Bbitmap<C: ?Sized = [Bchunk]> {
    /// Chunks in use, at most `chunks.len()`.
    chunk_count: AtomicUsize,
    /// The highest chunk index once set or cleared.
    chunk_max_accessed: AtomicUsize,
    chunkmap: Bchunkmap,
    /// Per [`ChunkBin::SIZED`] bin, the chunks reserved for it.
    chunkmap_bins: [Bchunkmap; CBIN_COUNT - 1],
    chunks: C,
}

impl<const N: usize> Bbitmap<[Bchunk; N]> {
    /// A zeroed binned bitmap of `N` chunks with no chunk in use.
    pub fn new() -> Self {
        Self {
            chunk_count: AtomicUsize::new(0),
            chunk_max_accessed: AtomicUsize::new(0),
            chunkmap: Bchunk::new(),
            chunkmap_bins: core::array::from_fn(|_| Bchunk::new()),
            chunks: core::array::from_fn(|_| Bchunk::new()),
        }
    }
}

impl<const N: usize> Default for Bbitmap<[Bchunk; N]> {
    fn default() -> Self {
        Self::new()
    }
}

impl Bbitmap {
    /// `mi_bbitmap_size`: bytes and chunks of a binned bitmap of `bit_count`
    /// bits.
    pub const fn size(bit_count: usize) -> (usize, usize) {
        let chunk_count = <Bchunk>::chunks_for(bit_count, BITMAP_MAX_CHUNK_COUNT);
        (
            core::mem::offset_of!(Bbitmap<[Bchunk; 1]>, chunks) + chunk_count * BCHUNK_SIZE,
            chunk_count,
        )
    }

    /// `mi_bbitmap_init`: as [`Bitmap::init`]. Upstream's `subproc` (for the
    /// chunk-bin statistics) is not taken.
    pub fn init(&self, bit_count: usize, already_zero: bool) -> usize {
        let chunk_count =
            <Bchunk>::chunks_for(bit_count, BITMAP_MAX_CHUNK_COUNT.min(self.chunks.len()));
        if !already_zero {
            self.chunk_max_accessed.store(0, Ordering::Relaxed);
            self.chunkmap.zero();
            for c in &self.chunkmap_bins {
                c.zero();
            }
            for c in self.chunks.iter().take(chunk_count) {
                c.zero();
            }
        }
        // Release: publishes the zeroing, as in `Bitmap::init`.
        self.chunk_count.store(chunk_count, Ordering::Release);
        Self::size(chunk_count * BCHUNK_BITS).0
    }

    /// `mi_bbitmap_chunk_count`.
    #[inline]
    pub fn chunk_count(&self) -> usize {
        self.chunk_count.load(Ordering::Relaxed)
    }

    /// `mi_bbitmap_max_bits`.
    #[inline]
    pub fn max_bits(&self) -> usize {
        self.chunk_count() * BCHUNK_BITS
    }

    /// The highest chunk index once set or cleared: for tests and the
    /// differential.
    pub fn chunk_max_accessed(&self) -> usize {
        self.chunk_max_accessed.load(Ordering::Relaxed)
    }

    /// The chunkmap: for tests and the differential.
    pub const fn chunkmap(&self) -> &Bchunkmap {
        &self.chunkmap
    }

    /// The chunkmap of each sized bin: for tests and the differential.
    pub const fn chunkmap_bins(&self) -> &[Bchunkmap; CBIN_COUNT - 1] {
        &self.chunkmap_bins
    }

    /// The chunks: for tests and the differential.
    pub const fn chunks(&self) -> &[Bchunk] {
        &self.chunks
    }

    /// The chunkmap of a sized bin; `None` for [`ChunkBin::None`].
    #[inline]
    fn bin_map(&self, bin: ChunkBin) -> Option<&Bchunkmap> {
        self.chunkmap_bins.get(bin as usize)
    }

    /// The range `idx .. idx + n` cut at the end, as [`Bitmap`]'s.
    #[inline]
    fn clamp(&self, idx: usize, n: usize) -> Option<usize> {
        let maxbits = self.max_bits();
        if idx.saturating_add(n) > maxbits {
            if idx >= maxbits {
                return None;
            }
            return Some(maxbits - idx);
        }
        Some(n)
    }

    /// `mi_bbitmap_unsafe_setN`: see `bchunks_unsafe_set_n`.
    pub fn unsafe_set_n(&self, idx: usize, n: usize) {
        let Some(n) = self.clamp(idx, n) else { return };
        bchunks_unsafe_set_n(&self.chunks, &self.chunkmap, idx, n);
    }

    /// `mi_bbitmap_bsr_inv`: the highest clear bit, scanning every chunk
    /// (the chunkmap only says where bits may be set). Used for debug
    /// output.
    pub fn bsr_inv(&self) -> Option<usize> {
        let chunk_count = self.chunk_count();
        self.chunks
            .iter()
            .take(chunk_count)
            .enumerate()
            .rev()
            .find_map(|(i, c)| c.bsr_inv().map(|cidx| i * BCHUNK_BITS + cidx))
    }

    /// `mi_bbitmap_set_chunk_bin`: reserve chunk `chunk_idx` for `bin`,
    /// writing only the bin maps that change. Upstream's chunk-bin
    /// statistics are not kept.
    fn set_chunk_bin(&self, chunk_idx: usize, bin: ChunkBin) {
        for ibin in ChunkBin::SIZED {
            let Some(map) = self.bin_map(ibin) else {
                continue;
            };
            if bchunkmap_is_set_relaxed(map, chunk_idx) == (ibin == bin) {
                continue;
            }
            if ibin == bin {
                map.set(chunk_idx);
            } else {
                map.clear(chunk_idx);
            }
        }
    }

    /// `mi_bbitmap_debug_get_bin`: the bin chunk `chunk_idx` is reserved
    /// for.
    pub fn debug_get_bin(&self, chunk_idx: usize) -> ChunkBin {
        ChunkBin::SIZED
            .into_iter()
            .find(|&ibin| {
                self.bin_map(ibin)
                    .is_some_and(|m| m.is_xset_n(true, chunk_idx, 1))
            })
            .unwrap_or(ChunkBin::None)
    }

    /// `mi_bbitmap_chunkmap_set_max`: raise the highest accessed chunk.
    #[inline]
    fn chunkmap_set_max(&self, chunk_idx: usize) {
        let oldmax = self.chunk_max_accessed.load(Ordering::Relaxed);
        if chunk_idx > oldmax {
            // Relaxed, one attempt: a hint for where searches start. A lost
            // race leaves the other thread's value, as upstream.
            let _ = self.chunk_max_accessed.compare_exchange(
                oldmax,
                chunk_idx,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }

    /// `mi_bbitmap_chunkmap_set`: mark chunk `chunk_idx`, and with
    /// `check_all_set` return it to [`ChunkBin::None`] if it is all free.
    fn chunkmap_set(&self, chunk_idx: usize, check_all_set: bool) {
        if check_all_set
            && self
                .chunks
                .get(chunk_idx)
                .is_some_and(Bchunk::all_are_set_relaxed)
        {
            self.set_chunk_bin(chunk_idx, ChunkBin::None);
        }
        bchunkmap_set(&self.chunkmap, chunk_idx);
        self.chunkmap_set_max(chunk_idx);
    }

    /// `mi_bbitmap_chunkmap_try_clear`.
    fn chunkmap_try_clear(&self, chunk_idx: usize) -> bool {
        let Some(chunk) = self.chunks.get(chunk_idx) else {
            return false;
        };
        if !bchunkmap_try_clear(&self.chunkmap, chunk_idx, chunk) {
            return false;
        }
        self.chunkmap_set_max(chunk_idx);
        true
    }

    /// `mi_bbitmap_setN`: whether the `n` bits at `idx` (which may cross
    /// chunks) all went from 0 to 1.
    pub fn set_n(&self, idx: usize, n: usize) -> bool {
        let Some(n) = self.clamp(idx, n) else {
            return false;
        };
        let mut were_allclear = true;
        for (chunk_idx, cidx, m) in <Bchunk>::chunk_pieces(idx, n) {
            let Some(chunk) = self.chunks.get(chunk_idx) else {
                break;
            };
            were_allclear = chunk.set_n(cidx, m).0 && were_allclear;
            self.chunkmap_set(chunk_idx, true);
        }
        were_allclear
    }

    /// `mi_bbitmap_try_clearNC`: clear the `n` bits at `idx`, which must not
    /// cross a chunk, if all are set. Leaves the chunk's bin alone (purging
    /// uses it).
    pub fn try_clear_nc(&self, idx: usize, n: usize) -> bool {
        let chunk_idx = idx / BCHUNK_BITS;
        let cidx = idx % BCHUNK_BITS;
        if n > BCHUNK_BITS - cidx || chunk_idx >= self.chunk_count() {
            return false;
        }
        let Some(chunk) = self.chunks.get(chunk_idx) else {
            return false;
        };
        let mut did_temp_clear_bits = false;
        let (cleared, maybe_all_clear) = chunk.try_clear_n(cidx, n, &mut did_temp_clear_bits);
        if cleared && maybe_all_clear {
            self.chunkmap_try_clear(chunk_idx);
        } else if did_temp_clear_bits {
            // May have raced a search that cleared the chunkmap bit.
            self.chunkmap_set(chunk_idx, false);
        }
        cleared
    }

    /// `mi_bbitmap_is_xsetN`.
    pub fn is_xset_n(&self, set: bool, idx: usize, n: usize) -> bool {
        let Some(n) = self.clamp(idx, n) else {
            return false;
        };
        <Bchunk>::chunk_pieces(idx, n).all(|(chunk_idx, cidx, m)| {
            self.chunks
                .get(chunk_idx)
                .is_some_and(|c| c.is_xset_n(set, cidx, m))
        })
    }

    /// `mi_bbitmap_is_setN`.
    pub fn is_set_n(&self, idx: usize, n: usize) -> bool {
        self.is_xset_n(true, idx, n)
    }

    /// `mi_bbitmap_is_clearN`.
    pub fn is_clear_n(&self, idx: usize, n: usize) -> bool {
        self.is_xset_n(false, idx, n)
    }

    /// `mi_bbitmap_try_find_and_clear_generic`: find `n` set bits with
    /// `on_find` and clear them. Visits the chunkmap entries from the
    /// accessed part on, and in each the chunks of `n`'s bin first, then the
    /// unassigned ones, which the first block from their start reserves for
    /// that bin.
    fn try_find_and_clear_generic(
        &self,
        tseq: usize,
        n: usize,
        on_find: impl Fn(&Bchunk, usize, &mut bool) -> Option<usize>,
    ) -> Option<usize> {
        let cmap_max_count = self.chunk_count().div_ceil(BFIELD_BITS);
        let chunk_acc = self.chunk_max_accessed.load(Ordering::Relaxed);
        let cmap_acc = chunk_acc / BFIELD_BITS;
        let cmap_acc_bits = 1 + chunk_acc % BFIELD_BITS;
        let cmap_mask = bfield_mask(cmap_max_count, 0);
        let cmap_cycle = cmap_acc + 1;
        let bbin = chunkbin_of(n);
        for cmap_idx in bfield_cycle_iterate(cmap_mask, tseq, cmap_cycle) {
            let cmap_entry = self.chunkmap.field(cmap_idx).load(Ordering::Relaxed);
            let cmap_entry_cycle = if cmap_idx == cmap_acc {
                cmap_acc_bits
            } else {
                BFIELD_BITS
            };
            if cmap_entry == 0 {
                continue;
            }
            // The marked chunks of each bin in this entry.
            let mut cmap_bins = [0; CBIN_COUNT];
            let mut none = cmap_entry;
            for ibin in ChunkBin::SIZED {
                let cmap_bin = self
                    .bin_map(ibin)
                    .map_or(0, |m| m.field(cmap_idx).load(Ordering::Relaxed));
                if let Some(slot) = cmap_bins.get_mut(ibin as usize) {
                    *slot = cmap_bin & cmap_entry;
                }
                none &= !cmap_bin;
            }
            if let Some(slot) = cmap_bins.get_mut(ChunkBin::None as usize) {
                *slot = none;
            }
            // `bbin`'s chunks and the smaller bins', then the unassigned
            // ones: a small block never goes in a chunk of a larger class.
            let mut ibin = ChunkBin::Small;
            loop {
                let cmap_bin = cmap_bins.get(ibin as usize).copied().unwrap_or(0);
                for eidx in bfield_cycle_iterate(cmap_bin, tseq, cmap_entry_cycle) {
                    let chunk_idx = cmap_idx * BFIELD_BITS + eidx;
                    let Some(chunk) = self.chunks.get(chunk_idx) else {
                        continue;
                    };
                    let mut did_temp_clear_bits = false;
                    let found = on_find(chunk, n, &mut did_temp_clear_bits);
                    if did_temp_clear_bits {
                        // A concurrent claim may have cleared the chunkmap
                        // bit: restore it.
                        self.chunkmap_set(chunk_idx, false);
                    }
                    if let Some(cidx) = found {
                        if cidx == 0 && ibin == ChunkBin::None {
                            // Only a block at its start reserves a chunk.
                            self.set_chunk_bin(chunk_idx, bbin);
                        }
                        return Some(chunk_idx * BCHUNK_BITS + cidx);
                    }
                    if !did_temp_clear_bits {
                        // The chunkmap is conservative: an empty chunk found
                        // late is fine.
                        self.chunkmap_try_clear(chunk_idx);
                    }
                }
                if ibin == ChunkBin::None {
                    break;
                }
                ibin = if ibin == bbin {
                    ChunkBin::None
                } else {
                    ibin.inc()
                };
            }
        }
        None
    }

    /// `mi_bbitmap_try_find_and_clear`: one bit.
    pub fn try_find_and_clear(&self, tseq: usize) -> Option<usize> {
        self.try_find_and_clear_generic(tseq, 1, |c, _, _| c.try_find_and_clear())
    }

    /// `mi_bbitmap_try_find_and_clear8`: an aligned byte.
    pub fn try_find_and_clear8(&self, tseq: usize) -> Option<usize> {
        self.try_find_and_clear_generic(tseq, 8, |c, _, did| c.try_find_and_clear8(did))
    }

    /// `mi_bbitmap_try_find_and_clearNX`: `n <= BFIELD_BITS` bits.
    pub fn try_find_and_clear_nx(&self, tseq: usize, n: usize) -> Option<usize> {
        self.try_find_and_clear_generic(tseq, n, |c, n, did| c.try_find_and_clear_nx(n, did))
    }

    /// `mi_bbitmap_try_find_and_clearNC`: `n <= BCHUNK_BITS` bits.
    pub fn try_find_and_clear_nc(&self, tseq: usize, n: usize) -> Option<usize> {
        self.try_find_and_clear_generic(tseq, n, |c, n, did| c.try_find_and_clear_nc(n, did))
    }

    /// `mi_bbitmap_try_clearN_`: clear `n` bits from the start of chunk
    /// `chunk_idx` on, across chunks, all or none.
    fn try_clear_n_across(&self, chunk_idx: usize, n: usize) -> bool {
        let mut m = n;
        let mut count = 0;
        while m > 0 {
            let Some(chunk) = self.chunks.get(chunk_idx + count) else {
                break;
            };
            let mut did_temp_clear_bits = false;
            if !chunk
                .try_clear_n(0, m.min(BCHUNK_BITS), &mut did_temp_clear_bits)
                .0
            {
                if did_temp_clear_bits {
                    // May have raced a search that cleared the chunkmap bit.
                    self.chunkmap_set(chunk_idx + count, false);
                }
                break;
            }
            m = m.saturating_sub(BCHUNK_BITS);
            count += 1;
        }
        if m == 0 {
            return true;
        }
        // Set back the chunks cleared whole.
        while count > 0 {
            count -= 1;
            if let Some(chunk) = self.chunks.get(chunk_idx + count) {
                chunk.set_n(0, BCHUNK_BITS);
            }
            // We may race a clear: mark conservatively.
            self.chunkmap_set(chunk_idx + count, false);
        }
        false
    }

    /// `mi_bbitmap_try_find_and_clearN_`: `n > BCHUNK_BITS` bits, from the
    /// start of a run of all-free chunks, searched from the first chunk.
    /// Chunks used whole become [`ChunkBin::Huge`]; a partial last one stays
    /// [`ChunkBin::None`] so its tail can still be found.
    pub fn try_find_and_clear_n_across(&self, _tseq: usize, n: usize) -> Option<usize> {
        if n == 0 {
            return None;
        }
        let chunk_max = self.chunk_count();
        let chunk_req = n.div_ceil(BCHUNK_BITS);
        if chunk_max < chunk_req {
            return None;
        }
        // Skip the unavailable prefix through the chunkmap.
        let mut chunk_idx = 0;
        while chunk_idx <= chunk_max - chunk_req {
            let cmap_entry = self
                .chunkmap
                .field(chunk_idx / BFIELD_BITS)
                .load(Ordering::Relaxed);
            if let Some(skip) = bfield_find_least_bit(cmap_entry) {
                chunk_idx += skip;
                break;
            }
            chunk_idx += BFIELD_BITS;
        }
        while chunk_idx <= chunk_max - chunk_req {
            let mut count = 0;
            while count < chunk_req
                && self
                    .chunks
                    .get(chunk_idx + count)
                    .is_some_and(Bchunk::all_are_set_relaxed)
            {
                count += 1;
            }
            if count == chunk_req {
                if self.try_clear_n_across(chunk_idx, n) {
                    let last_is_full = n.is_multiple_of(BCHUNK_BITS);
                    for i in 0..count {
                        let is_full = i + 1 < count || last_is_full;
                        self.set_chunk_bin(
                            chunk_idx + i,
                            if is_full {
                                ChunkBin::Huge
                            } else {
                                ChunkBin::None
                            },
                        );
                    }
                    return Some(chunk_idx * BCHUNK_BITS);
                }
                // Contended: retry from the next chunk, for progress.
                count = 0;
            }
            chunk_idx += count + 1;
        }
        None
    }

    /// `mi_bbitmap_try_find_and_clearN`: find `n` set bits and clear them,
    /// with the search for `n`'s size; their index.
    pub fn try_find_and_clear_n(&self, tseq: usize, n: usize) -> Option<usize> {
        match n {
            0 => None,
            1 => self.try_find_and_clear(tseq),
            8 => self.try_find_and_clear8(tseq),
            n if n <= BFIELD_BITS => self.try_find_and_clear_nx(tseq, n),
            n if n <= BCHUNK_BITS => self.try_find_and_clear_nc(tseq, n),
            n => self.try_find_and_clear_n_across(tseq, n),
        }
    }
}

// A path relative to this file, so it resolves the same where
// `tests/loom_bitmap.rs` includes this file.
#[cfg(all(test, not(loom)))]
#[path = "bitmap/tests.rs"]
mod tests;
