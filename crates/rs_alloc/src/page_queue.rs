//! Page queues (`page-queue.c`): the size-class (bin) geometry of `mi_bin`,
//! and the heap's direct table (`mi_heap_queue_first_update`). The queues
//! themselves are `raw::page::PageQueue`.
//!
//! The geometry is the ABI-visible contract (`mi_good_size` pins it against
//! the oracle): words 1..=8 get exact bins, less those the minimal alignment
//! rounds away; above that, four bins per power of two (25% worst-case /
//! 12.5% mean internal fragmentation — consecutive bins step by at most 5/4).
//! Bin NUMBERING is internal and need not match upstream — only the
//! size→good_size mapping must (verified by the differential gate).

#![forbid(unsafe_code)]

use core::ptr;
use core::sync::atomic::Ordering;

use crate::heap::Heap;
use crate::page::pflags;
use crate::raw::page::{DirectPage, PageRef, Unlinked};
use crate::types::{
    BIN_FULL, BIN_HUGE, INTPTR_SIZE, MAX_ALIGN_SIZE, MEDIUM_OBJ_SIZE_MAX, PADDING_SIZE,
    SMALL_SIZE_MAX, wsize_from_size,
};

/// `MI_ALIGN4W`: the minimal alignment is four words, as `MAX_ALIGN_SIZE` is
/// on a 32-bit target. Otherwise it is two (`MI_ALIGN2W`, 64-bit).
const ALIGN4W: bool = MAX_ALIGN_SIZE > 2 * INTPTR_SIZE;
const _: () = assert!(MAX_ALIGN_SIZE > INTPTR_SIZE && MAX_ALIGN_SIZE <= 4 * INTPTR_SIZE);

/// Total number of page queues (bins 0..=BIN_HUGE plus the full queue).
pub const BIN_COUNT: usize = BIN_FULL + 1;

/// Direct-table entries: one per small wsize 0..=128, padding included
/// (`MI_PAGES_DIRECT`).
pub const PAGES_DIRECT: usize = crate::types::SMALL_WSIZE_MAX + crate::types::PADDING_WSIZE + 1;

/// A mask every medium bin index passes unchanged: see [`bin`].
const MEDIUM_BIN_MASK: usize = 63;
// Every bin a size up to the medium maximum maps to passes the mask: bins
// grow with size, so the largest is the bound.
const _: () = assert!(
    bin(MEDIUM_OBJ_SIZE_MAX) <= MEDIUM_BIN_MASK && MEDIUM_BIN_MASK < BIN_HUGE,
    "a medium bin does not fit the mask that bounds it"
);

/// Map a size to its bin index (`mi_bin`). Sizes above [`MEDIUM_OBJ_SIZE_MAX`]
/// map to [`BIN_HUGE`], the dedicated-segment path.
#[inline]
pub const fn bin(size: usize) -> usize {
    let mut wsize = wsize_from_size(size);
    if wsize <= 1 {
        1
    } else if wsize <= (if ALIGN4W { 4 } else { 8 }) {
        // Round to even word counts. With `MI_ALIGN2W` every block of 16
        // bytes or more is 16-aligned (`max_align_t`) and bins 3/5/7
        // (24/40/56 B) do not exist.
        (wsize + 1) & !1
    } else if size > MEDIUM_OBJ_SIZE_MAX {
        BIN_HUGE
    } else {
        // `MI_ALIGN4W`: round to four words up to 16, which keeps blocks of
        // 16 bytes or more 16-aligned where a word is 4 bytes.
        if ALIGN4W && wsize <= 16 {
            wsize = (wsize + 3) & !3;
        }
        // Four bins per power of two: index by the top bit and the next two.
        let w = wsize - 1;
        // bsr(w).
        let b = (usize::BITS - 1 - w.leading_zeros()) as usize;
        // `& MEDIUM_BIN_MASK`: an identity here (the largest medium bin is
        // below it, `const` asserted under this function), and the bound LLVM
        // needs to prove the result below `BIN_COUNT`, which it cannot see
        // through `leading_zeros` and the `- 3`. Without it every index of
        // `Heap::pages` by this bin carries a compare and a branch to
        // `panic_bounds_check`: one of the panic sites an `Allocator` method
        // can reach, which `task no-unwind` holds at zero.
        (((b << 2) + ((w >> (b - 2)) & 0x03)) - 3) & MEDIUM_BIN_MASK
    }
}

/// Block size (bytes) served by `bin` (`_mi_bin_size` inverse of [`bin`]).
/// Meaningless for [`BIN_HUGE`]/[`BIN_FULL`].
#[inline]
pub const fn bin_size(bin: usize) -> usize {
    if bin <= 8 {
        return bin * INTPTR_SIZE;
    }
    // Garbage indices (`usize::MAX`) are 0, not `bin + 3` debug overflow or a
    // wrapping shift into a tiny class. Meaningless for
    // [`BIN_HUGE`]/[`BIN_FULL`]; those still take this arm when they fit the
    // formula.
    let Some(t) = bin.checked_add(3) else {
        return 0;
    };
    let b = t >> 2;
    if b < 2 {
        return 0;
    }
    let shift = b - 2;
    match (5 + (t & 3)).checked_shl(shift as u32) {
        Some(w) => w.saturating_mul(INTPTR_SIZE),
        None => 0,
    }
}

/// `mi_good_size`: the size actually allocated for a request — the bin's block
/// size for binned sizes, page-rounded for huge ones.
#[inline]
pub fn good_size(size: usize) -> usize {
    if size <= MEDIUM_OBJ_SIZE_MAX - PADDING_SIZE {
        bin_size(bin(size + PADDING_SIZE))
    } else if size <= crate::types::MAX_ALLOC_SIZE - PADDING_SIZE {
        crate::os::page_align_up(size + PADDING_SIZE)
    } else {
        size
    }
}

/// `n / bsize` when `n` is a KNOWN MULTIPLE of `bsize`, a bin's block size,
/// without a division: the block index of the visitor, where upstream uses
/// `mi_fast_divide` (`_mi_heap_area_visit_blocks`).
///
/// Every bin size is `odd << k` with `odd` in {1, 3, 5, 7}, and dividing an
/// exact multiple of an odd number is a multiplication by its modular
/// inverse. The four inverses are derived at compile time from
/// `odd_mod_inverse`, not transcribed.
///
/// # Correctness
/// `n` **must** be a multiple of `bsize`. For anything else this returns a
/// meaningless value rather than a rounded-down quotient: the inverse maps
/// non-multiples across the whole 64-bit range. Debug builds assert the
/// precondition.
#[inline(always)]
pub(crate) fn exact_div_by_block_size(n: usize, bsize: usize) -> usize {
    const INV3: usize = crate::page::odd_mod_inverse(3);
    const INV5: usize = crate::page::odd_mod_inverse(5);
    const INV7: usize = crate::page::odd_mod_inverse(7);

    let k = bsize.trailing_zeros();
    let odd = bsize >> k;
    debug_assert!(
        bsize != 0 && n.is_multiple_of(bsize),
        "exact_div_by_block_size: {n} is not a multiple of {bsize}"
    );
    let n = n >> k;
    match odd {
        1 => n,
        3 => n.wrapping_mul(INV3),
        5 => n.wrapping_mul(INV5),
        7 => n.wrapping_mul(INV7),
        _ => unreachable!("block_size {bsize} has odd part {odd}, not in {{1,3,5,7}}"),
    }
}

impl Heap {
    /// Refresh the direct table for `bin` to its current queue front. The
    /// tests that leave it as it is are inline; the write is
    /// [`Heap::queue_first_update_slow`].
    #[inline(always)]
    pub(crate) fn queue_first_update(&mut self, bin: usize) {
        // Checked like `queue_at`, into an abort: without it the index here
        // keeps a bounds check (a panic path; `tools/no-unwind-scan.sh`) where
        // the caller's own check does not reach. Where it does, this folds.
        if bin > BIN_FULL {
            crate::abort();
        }
        let bsize = self.pages[bin].block_size;
        // Not a small queue. The full and huge queues have no block size
        // here (0; upstream gives them one above the medium sizes), and
        // must not publish their front as the page of a zero-size request:
        // the wrap sends them the same way.
        if bsize.wrapping_sub(1) >= SMALL_SIZE_MAX {
            return;
        }
        // An empty queue publishes the sentinel, not null, so `malloc` never
        // has to test for a missing page.
        let page = DirectPage::of_queue(&self.pages[bin]);
        let w_hi = bsize / crate::types::INTPTR_SIZE;
        // Nothing to do when the range already points at this page
        // (`mi_heap_queue_first_update`). Every entry in `[w_lo, w_hi]` is
        // written together by the loop below and this function is their
        // only writer, so the top of the range answers for all of it.
        if self.direct[w_hi] == page {
            return;
        }
        self.queue_first_update_slow(bin, w_hi, page);
    }

    /// The write of [`Heap::queue_first_update`]: the direct-table entries of
    /// `bin`, up to `w_hi`, point at `page`.
    #[inline(never)]
    fn queue_first_update_slow(&mut self, bin: usize, w_hi: usize, page: DirectPage) {
        // As in `queue_first_update`: the indexes below then keep no bounds check.
        if bin > BIN_FULL || w_hi >= self.direct.len() {
            crate::abort();
        }
        // `mi_heap_queue_first_update`: the range starts past the previous
        // bin's size. The minimal alignment leaves up to three queues below
        // this one that no size maps to (their sizes map here): skip them.
        let w_lo = if w_hi <= 1 {
            0
        } else {
            // `saturating_sub`: `bin` is above 0 here (bin 0 holds no size),
            // which the index below cannot otherwise be shown.
            let mut prev = bin.saturating_sub(1);
            while prev > 0 && self::bin(self.pages[prev].block_size) == bin {
                prev -= 1;
            }
            (1 + self.pages[prev].block_size / crate::types::INTPTR_SIZE).min(w_hi)
        };
        let mut w = w_lo;
        while w <= w_hi {
            self.direct[w] = page;
            w += 1;
        }
    }
}

impl Heap {
    /// Take `pg` out of queue `bin` of this heap and return the right to
    /// it: every removal from a queue of the heap. Aborts unless `pg` is a
    /// page of this heap's queues.
    ///
    /// The front page is the queue's by its `first`, so it is this heap's.
    /// Any other must name this heap (`xheap`), and its links are checked
    /// by [`Queue::remove`]: a page that names the heap is in one of its
    /// queues (the heap's pushes are the only ones that queue a page that
    /// names it), where consistent links unlink it correctly. Without the
    /// name, a page in the middle of a queue of another heap of the thread,
    /// or a free span in the middle of a span queue, would pass the link
    /// check and leave with a right to it.
    #[inline(always)]
    pub(crate) fn take(&mut self, bin: usize, pg: PageRef<'_>) -> Unlinked {
        let own = self.delayed;
        let q = self.queue_at(bin);
        if q.first() != pg.as_ptr() && !ptr::eq(pg.xheap().load(Ordering::Relaxed), own) {
            foreign_page();
        }
        q.remove(pg)
    }

    /// Take `pg`, a page of this heap's queues, out of its queue (the full
    /// queue when it is marked so, else its bin's), and return the right to
    /// it ([`Heap::take`]).
    #[inline(always)]
    pub(crate) fn unlink(&mut self, pg: PageRef<'_>) -> Unlinked {
        let bin = pg.queue_bin();
        pg.flags().fetch_and(!pflags::IN_FULL, Ordering::Relaxed);
        let u = self.take(bin, pg);
        self.queue_first_update(bin);
        u
    }

    /// `mi_page_queue_move_to_front`: `page` is a page of this heap in the
    /// queue of `bin`.
    pub(crate) fn page_queue_move_to_front(&mut self, bin: usize, page: PageRef<'_>) {
        if self.queue_at(bin).first() == page.as_ptr() {
            return;
        }
        let u = self.take(bin, page);
        self.queue_at(bin).push_front(u);
        self.queue_first_update(bin);
    }
}

/// [`Heap::take`] of a page that is not the heap's.
#[cold]
#[inline(never)]
fn foreign_page() -> ! {
    crate::abort()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::page_start_offset;

    /// The sizes `1..=max`: every one natively; under Miri every one up to
    /// 1 KiB and then every 61st, which still lands in each bin (above 1 KiB
    /// a bin spans at least 256 bytes) at a different offset each time.
    fn sizes_up_to(max: usize) -> impl Iterator<Item = usize> {
        let (dense, step) = if cfg!(miri) { (1024, 61) } else { (max, 1) };
        (1..=dense.min(max)).chain((dense + 1..=max).step_by(step))
    }

    #[test]
    fn bin_size_of_no_bin_is_zero() {
        assert_eq!(bin_size(usize::MAX), 0);
        assert_eq!(bin_size(0), 0);
    }

    #[test]
    fn page_start_offset_aligns_blocks_to_their_size() {
        const SLICE: usize = crate::types::SEGMENT_SLICE_SIZE;
        for b in 1..crate::types::BIN_HUGE {
            let bsize = bin_size(b);
            if bsize > MEDIUM_OBJ_SIZE_MAX {
                break;
            }
            if bin(bsize) != b {
                continue; // an odd word count below 8: no size maps to it
            }
            let psize = if bsize <= crate::types::SMALL_OBJ_SIZE_MAX {
                SLICE
            } else {
                crate::types::MEDIUM_PAGE_SIZE
            };
            for slice in [1usize, 2, 3, 7, 100, 511] {
                for base in [0usize, (0x7f12_3400_0000_u64 as usize) & !0xf, 0x10] {
                    let pstart = base + slice * SLICE;
                    let off = page_start_offset(pstart, bsize, psize);
                    assert!(off < SLICE && off + bsize <= psize, "bin {b}: {off}");
                    assert_eq!(off % crate::types::MAX_ALIGN_SIZE, 0);
                    if bsize >= crate::types::MAX_ALIGN_SIZE {
                        assert_eq!((pstart + off) % bsize, 0, "bin {b} at {pstart:#x}");
                    }
                }
            }
        }
        // `_mi_segment_page_start_from_slice`, slice-aligned `pstart`.
        assert_eq!(page_start_offset(SLICE, 8, SLICE), 32);
        assert_eq!(page_start_offset(SLICE, 64, SLICE), 192);
        assert_eq!(page_start_offset(SLICE, 80, SLICE), (80 - SLICE % 80) + 80);
        assert_eq!(page_start_offset(SLICE, 1024, SLICE), 0);
    }

    #[test]
    fn bin_size_inverts_bin() {
        // For every bin reachable from a size, bin_size must be the largest
        // size mapping to that bin, and a request that fills a block up to
        // its padding has that block as its good size.
        for size in sizes_up_to(MEDIUM_OBJ_SIZE_MAX) {
            let b = bin(size);
            let bs = bin_size(b);
            assert!(bs >= size, "bin_size({b}) = {bs} < size {size}");
            assert_eq!(bin(bs), b, "bin_size({b}) = {bs} maps to bin {}", bin(bs));
            // The one-word bin is smaller than the padding on 32-bit.
            if bs >= PADDING_SIZE {
                assert_eq!(good_size(bs - PADDING_SIZE), bs);
            }
            if size > PADDING_SIZE {
                assert_eq!(good_size(size - PADDING_SIZE), bs);
            }
        }
    }

    #[test]
    fn known_size_classes() {
        // Spot values of `mi_bin` and the queue sizes of `init.c` (the
        // differential pins the full range against upstream on 64-bit; these
        // check the formula without the oracle). Sizes above
        // MEDIUM_OBJ_SIZE_MAX are page-rounded and belong in
        // `good_size_above_binned_range_is_page_rounded`.
        #[cfg(target_pointer_width = "64")]
        let table = [
            (1, 8),
            (8, 8),
            (9, 16),
            (17, 32), // ALIGN2W: no 24-byte bin
            (24, 32),
            (33, 48), // no 40-byte bin
            (56, 64), // no 56-byte bin
            (64, 64),
            (65, 80),
            (72, 80),
            (80, 80),
            (100, 112),
            (128, 128),
            (129, 160),
            (256, 256),
            (257, 320),
            (1024, 1024),
            (1025, 1280),
            (4097, 5120),
            (65536, 65536), // last binned size
        ];
        // ALIGN4W: even word counts up to four words, then four-word steps
        // up to sixteen.
        #[cfg(target_pointer_width = "32")]
        let table = [
            (1, 4),
            (4, 4),
            (5, 8),
            (8, 8),
            (9, 16), // no 12-byte bin
            (16, 16),
            (17, 32), // no 20-, 24- or 28-byte bin
            (32, 32),
            (33, 48),
            (49, 64),
            (64, 64),
            (65, 80),
            (80, 80),
            (100, 112),
            (128, 128),
            (129, 160),
            (256, 256),
            (257, 320),
            (1024, 1024),
            (1025, 1280),
            (4097, 5120),
            (32768, 32768), // last binned size
        ];
        for (size, good) in table {
            assert_eq!(bin_size(bin(size)), good, "bin_size(bin({size}))");
            if size > PADDING_SIZE {
                let req = size - PADDING_SIZE;
                assert_eq!(good_size(req), good, "good_size({req})");
            }
        }
    }

    #[test]
    fn good_size_above_binned_range_is_page_rounded() {
        // Above MEDIUM_OBJ_SIZE_MAX, good_size rounds to whole OS pages, so the
        // expected value is a function of the RUNTIME page size — 4 KiB on
        // x86-64 Linux/Windows, but 16 KiB on Apple Silicon (and on any
        // CONFIG_ARM64_16K_PAGES kernel). Assert the property, never a literal:
        // a hardcoded 4 KiB expectation here fails on aarch64-apple-darwin.
        let ps = crate::os::os_page_size();
        assert!(
            ps.is_power_of_two() && ps >= 4096,
            "implausible page size {ps}"
        );

        for size in [
            MEDIUM_OBJ_SIZE_MAX + 1,
            MEDIUM_OBJ_SIZE_MAX + ps - 1,
            2 * MEDIUM_OBJ_SIZE_MAX,
            1024 * 1024 + 1,
        ] {
            let g = good_size(size);
            let padded = size + PADDING_SIZE;
            assert_eq!(g, crate::os::page_align_up(padded), "good_size({size})");
            assert!(g >= padded, "good_size({size}) = {g} < size");
            assert_eq!(g % ps, 0, "good_size({size}) = {g} is not page-aligned");
            assert!(g - padded < ps, "good_size({size}) = {g} over-rounded");
            assert_eq!(
                good_size(g - PADDING_SIZE),
                g,
                "good_size({g}) with its padding"
            );
        }
    }

    #[test]
    fn fragmentation_bound() {
        // 4 linear bins per doubling: consecutive bin sizes step by ≤ 5/4, so
        // worst-case waste is 25% (hit just above each bin boundary).
        for size in sizes_up_to(MEDIUM_OBJ_SIZE_MAX - PADDING_SIZE).skip(64) {
            let g = good_size(size);
            assert!(
                g - size <= size / 4 + 16 + 2 * PADDING_SIZE,
                "waste {g}-{size} too large"
            );
        }
    }
}

#[cfg(test)]
mod div_helper_tests {
    use super::*;

    /// The identity `exact_div_by_block_size` rests on.
    #[test]
    fn every_bin_size_has_odd_part_in_1_3_5_7() {
        for bin in 1..BIN_COUNT {
            let bs = bin_size(bin);
            if bs == 0 {
                continue;
            }
            let odd = bs >> bs.trailing_zeros();
            assert!(
                matches!(odd, 1 | 3 | 5 | 7),
                "bin {bin} size {bs} has odd part {odd}"
            );
        }
    }
}

#[cfg(test)]
mod exact_div_tests {
    use super::{bin_size, exact_div_by_block_size};

    /// The inverses are derived, so prove the derivation: for every bin size
    /// and every exact multiple, the cheap form must equal real division.
    #[test]
    fn exact_form_matches_real_division_for_every_bin() {
        for bin in 1..=40usize {
            let bs = bin_size(bin);
            if bs == 0 {
                continue;
            }
            for k in [0usize, 1, 2, 3, 17, 255, 4095] {
                let n = k * bs;
                assert_eq!(
                    exact_div_by_block_size(n, bs),
                    n / bs,
                    "bin {bin} bsize {bs} multiple {k}"
                );
            }
        }
    }
}
