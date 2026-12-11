//! Segments: `SEGMENT_SIZE`-aligned reservations cut into slices, after
//! upstream `segment.c`. The alignment is the addressing scheme: `ptr →
//! segment` is a mask, `ptr → page` a table load.
//!
//! A segment is partitioned into spans of slices from [`HEADER_SLICES`] to
//! `Segment::slice_entries`. A span's first slot holds
//! its `slice_count`; `block_size == 0` marks it free. Free spans of the
//! segments a thread owns sit in the thread's [`SegmentsTld`] span queues,
//! binned by length (`tld->spans`), and are coalesced with their free
//! neighbours when a page is freed. Every heap of the thread carves its
//! pages from them, so pages of different heaps share a segment.
//!
//! Which slices are committed is `Segment::commit_mask`, one bit a slice
//! (`MI_COMMIT_SIZE` is the slice size). A page's slices are committed when
//! its span is allocated. A freed span is scheduled in `Segment::purge_mask`
//! and decommitted (or reset) once `purge_expire` passes.
//!
//! Kept differences from upstream:
//! - the owner table (`Segment::page_off`) holds the first slot's pointer
//!   where upstream keeps `slice_offset`, in the same entries (a free span's
//!   first and last, a live span's first `MAX_SLICE_OFFSET_COUNT + 1` and
//!   last); under `secure` every entry of every span;
//! - the header is a fixed [`HEADER_SLICES`] and has no page of its own.
//!
//! A Huge segment ([`segment_huge_page_alloc`]) holds one page of one block.
//! It is as long as the block needs, committed in full, and never purged;
//! its page is in no span queue. Its memory is whole arena chunks when an
//! arena has them.

use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arena::{Held, Hold};
use crate::os;
use crate::page::Page;
use crate::prim::{PrimError, Range};
use crate::raw::page::{PageRef, Region, Release, SpanQueue, Unlinked};
pub use crate::raw::segment::SegmentRef;
use crate::segment_map;
use crate::types::{
    INTPTR_SIZE, MEDIUM_OBJ_SIZE_MAX, SEGMENT_SIZE, SEGMENT_SLICE_SHIFT, SEGMENT_SLICE_SIZE,
    SLICES_PER_SEGMENT,
};

/// What a segment holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SegmentKind {
    /// Sliced segment holding small/medium/large pages.
    Normal = 0xA110C,
    /// Dedicated reservation for one huge block (> 16 MiB).
    Huge = 0x40BE,
}

/// Bits in a [`CommitMask`]: one a slice (`MI_COMMIT_MASK_BITS`, with
/// `MI_COMMIT_SIZE == MI_SEGMENT_SLICE_SIZE`).
pub const COMMIT_MASK_BITS: usize = SLICES_PER_SEGMENT;
const COMMIT_MASK_FIELD_BITS: usize = usize::BITS as usize;
const COMMIT_MASK_FIELD_COUNT: usize = COMMIT_MASK_BITS.div_ceil(COMMIT_MASK_FIELD_BITS);

/// `mi_commit_mask_t`: a set of slices of one segment. Bits at and above
/// [`COMMIT_MASK_BITS`] are never set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitMask([usize; COMMIT_MASK_FIELD_COUNT]);

impl CommitMask {
    /// `mi_commit_mask_create_empty`.
    pub const EMPTY: Self = Self([0; COMMIT_MASK_FIELD_COUNT]);
    /// `mi_commit_mask_create_full`.
    pub const FULL: Self = Self::create(0, COMMIT_MASK_BITS);

    /// `mi_commit_mask_create`: the `bitcount` slices from `bitidx`.
    pub const fn create(bitidx: usize, bitcount: usize) -> Self {
        debug_assert!(bitidx <= COMMIT_MASK_BITS && bitcount <= COMMIT_MASK_BITS - bitidx);
        let mut cm = Self::EMPTY;
        let mut i = bitidx / COMMIT_MASK_FIELD_BITS;
        let mut ofs = bitidx % COMMIT_MASK_FIELD_BITS;
        let mut left = bitcount;
        // The bound on `i` is implied; stating it keeps the index check out
        // of the allocation paths.
        while left > 0 && i < COMMIT_MASK_FIELD_COUNT {
            let avail = COMMIT_MASK_FIELD_BITS - ofs;
            let count = if left > avail { avail } else { left };
            cm.0[i] = if count >= COMMIT_MASK_FIELD_BITS {
                usize::MAX
            } else {
                ((1usize << count) - 1) << ofs
            };
            left -= count;
            ofs = 0;
            i += 1;
        }
        cm
    }

    /// `mi_commit_mask_is_empty`.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.same(&Self::EMPTY)
    }

    /// `mi_commit_mask_is_full`.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.same(&Self::FULL)
    }

    /// `self == other` without a `memcmp` call: OR of the XORed words,
    /// which vectorizes, and reads a mask in place rather than a copy.
    #[inline(always)]
    fn same(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).fold(0, |d, (a, b)| d | (a ^ b)) == 0
    }

    /// `mi_commit_mask_all_set`: every slice of `cm` is in `self`.
    pub fn all_set(&self, cm: &Self) -> bool {
        self.0.iter().zip(&cm.0).all(|(a, b)| a & b == *b)
    }

    /// `mi_commit_mask_any_set`: some slice of `cm` is in `self`.
    pub fn any_set(&self, cm: &Self) -> bool {
        self.0.iter().zip(&cm.0).any(|(a, b)| a & b != 0)
    }

    /// `mi_commit_mask_create_intersect`.
    #[must_use]
    pub fn create_intersect(&self, cm: &Self) -> Self {
        let mut res = *self;
        for (r, b) in res.0.iter_mut().zip(&cm.0) {
            *r &= b;
        }
        res
    }

    /// `mi_commit_mask_clear`: remove the slices of `cm`.
    pub fn clear(&mut self, cm: &Self) {
        for (r, b) in self.0.iter_mut().zip(&cm.0) {
            *r &= !b;
        }
    }

    /// `mi_commit_mask_set`: add the slices of `cm`.
    pub fn set(&mut self, cm: &Self) {
        for (r, b) in self.0.iter_mut().zip(&cm.0) {
            *r |= b;
        }
    }

    /// How many slices are in the set (`_mi_commit_mask_committed_size`, in
    /// slices).
    pub fn count(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// `_mi_commit_mask_next_run`: the first run of consecutive slices at or
    /// after `from`, as (first slice, length).
    pub fn next_run(&self, from: usize) -> Option<(usize, usize)> {
        let mut i = from;
        while i < COMMIT_MASK_BITS {
            let Some(&field) = self.0.get(i / COMMIT_MASK_FIELD_BITS) else {
                break;
            };
            let w = field >> (i % COMMIT_MASK_FIELD_BITS);
            if w != 0 {
                i += w.trailing_zeros() as usize;
                break;
            }
            i = (i / COMMIT_MASK_FIELD_BITS + 1) * COMMIT_MASK_FIELD_BITS;
        }
        if i >= COMMIT_MASK_BITS {
            return None;
        }
        let start = i;
        while i < COMMIT_MASK_BITS {
            let avail = COMMIT_MASK_FIELD_BITS - i % COMMIT_MASK_FIELD_BITS;
            let Some(&field) = self.0.get(i / COMMIT_MASK_FIELD_BITS) else {
                break;
            };
            let w = field >> (i % COMMIT_MASK_FIELD_BITS);
            let ones = w.trailing_ones() as usize;
            i += ones;
            if ones < avail {
                break;
            }
        }
        Some((start, i - start))
    }

    /// `mi_commit_mask_foreach`: the runs of consecutive slices, in order.
    pub fn runs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut from = 0;
        core::iter::from_fn(move || {
            let (idx, count) = self.next_run(from)?;
            from = idx + count;
            Some((idx, count))
        })
    }
}

/// Segment header — occupies slice 0 of the reservation.
#[allow(
    clippy::struct_excessive_bools,
    clippy::struct_field_names,
    reason = "the flags and names of upstream's `mi_segment_t`"
)]
pub struct Segment {
    /// Kind tag (doubles as a magic for `debug_checks`).
    pub kind: SegmentKind,
    /// Total reserved bytes (== SEGMENT_SIZE for Normal; the whole reservation
    /// for Huge — needed to free it).
    pub total_size: usize,
    /// Slices of the segment (`mi_segment_t::segment_slices`):
    /// `SLICES_PER_SEGMENT` for Normal; for Huge the header, the page and
    /// the `secure` guard slice, which can be fewer than the reservation
    /// holds.
    pub segment_slices: usize,
    /// Where the memory came from (`mi_segment_t::memid`): with the base
    /// and `total_size`, the raw parts of the segment's `arena::Claim`.
    pub memid: crate::types::MemId,
    /// Slices that have a slot: spans tile `[HEADER_SLICES, slice_entries)`
    /// (`mi_segment_t::slice_entries`).
    pub slice_entries: u32,
    /// Live pages in this segment (`mi_segment_t::used`).
    pub used_pages: u32,
    /// Owning thread id (`prim::prim_thread_id`); 0 = abandoned. Gates the
    /// local-vs-remote routing in `free::free`.
    pub thread_id: AtomicUsize,
    /// Every free span is known zero: the memory arrived zero and no page
    /// has been freed in it yet (`mi_segment_t::free_is_zero`).
    pub free_is_zero: bool,
    /// Freed spans are purged: the memory is not pinned and
    /// `purge_delay >= 0` when the segment was created
    /// (`mi_segment_t::allow_purge`).
    pub allow_purge: bool,
    /// The committed slices. Full for a Huge segment, whatever its length.
    pub commit_mask: CommitMask,
    /// Committed slices of free spans, to purge once `purge_expire` passes.
    /// Always a subset of `commit_mask`.
    pub purge_mask: CommitMask,
    /// [`clock_now`] time after which `purge_mask` is purged; 0 = nothing
    /// scheduled.
    pub purge_expire: i64,
    /// Live pages that no heap owns any more (`abandoned`, at most
    /// `used_pages`): the segment is abandoned when they are all of them.
    pub abandoned: u32,
    /// Its state in the abandoned registry (`subproc`, the
    /// `abandoned_os_list` links, `abandoned_visits`).
    pub abandon: crate::arena::SegAbandon,
    /// Owned through a reclaim (`was_reclaimed`), counted in the owner's
    /// `SegmentsTld::reclaim_count`.
    pub was_reclaimed: bool,
    /// For the slices of a span that [`span_marked`] names, the `Page` that
    /// owns them: the span's first slot. The other entries of a span keep
    /// whatever was written last. Null for a slice that has no slot (the
    /// header, and anything at or past `slice_entries`).
    ///
    /// It is the same fact upstream keeps as `slice_offset`, in the form the
    /// free path resolves with one load. `segment_is_valid` checks it
    /// against the span layout.
    ///
    /// The last entry is for the address that ends the first `SEGMENT_SIZE`
    /// bytes, where the block of a huge page with a large alignment starts
    /// (upstream's `slices[MI_SLICES_PER_SEGMENT + 1]`); else it is null.
    pub page_off: [OwnerEntry; SLICES_PER_SEGMENT + 1],
    /// One metadata slot per slice; a span's slot is its first slice.
    pub pages: [Page; SLICES_PER_SEGMENT],
}

/// Byte offset from a segment's base to its slot array.
pub const PAGES_OFFSET: usize = core::mem::offset_of!(Segment, pages);

/// The byte offset of slot `start` from its segment's base.
#[inline(always)]
pub const fn page_off_for(start: usize) -> usize {
    PAGES_OFFSET + start * core::mem::size_of::<Page>()
}

/// One [`Segment::page_off`] entry: the owning page's pointer.
pub type OwnerEntry = *mut Page;

/// An index into [`Segment::page_off`]: `0..=SLICES_PER_SEGMENT`. The last
/// entry, [`EntryIdx::SEGMENT_END`], is for the address that ends the first
/// `SEGMENT_SIZE` bytes, where the block of a huge page with a large
/// alignment starts.
///
/// The bound holds by construction: every constructor masks or clamps, and
/// the field is private to this module. The table read
/// ([`crate::raw::segment`]) relies on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryIdx(usize);

impl EntryIdx {
    /// The entry of `seg + SEGMENT_SIZE`.
    pub const SEGMENT_END: Self = Self(SLICES_PER_SEGMENT);

    /// The index, `<= SLICES_PER_SEGMENT`.
    #[inline(always)]
    pub const fn get(self) -> usize {
        self.0
    }

    /// The entry of `p` in `seg`, for `seg == ptr_segment(p)`. Another `seg`
    /// gives a wrong entry, never one outside the table.
    ///
    /// Each arm is the arithmetic of its [`ptr_segment`] arm, which the
    /// optimiser shares with it: nothing is added to the free path.
    #[inline(always)]
    pub fn of(seg: *mut Segment, p: *mut u8) -> Self {
        #[cfg(all(target_arch = "wasm32", not(miri)))]
        {
            // The base table can name a segment longer than `SEGMENT_SIZE`
            // (a huge one): nothing in the arithmetic bounds `p - seg`.
            Self((p.addr().wrapping_sub(seg.addr()) >> SEGMENT_SLICE_SHIFT).min(SLICES_PER_SEGMENT))
        }
        #[cfg(not(all(target_arch = "wasm32", not(miri))))]
        {
            if crate::REGION_STRIDES {
                // `p - seg` is the masked offset `ptr_segment` subtracted, so
                // the mask here folds into that one.
                Self(strided_entry(
                    p.addr().wrapping_sub(seg.addr()),
                    crate::types::SEGMENT_SHIFT,
                    SEGMENT_SLICE_SHIFT,
                ))
            } else {
                let _ = seg;
                Self(masked_entry(
                    p.addr(),
                    crate::types::SEGMENT_SHIFT,
                    SEGMENT_SLICE_SHIFT,
                ))
            }
        }
    }
}

impl From<SlotIdx> for EntryIdx {
    #[inline(always)]
    fn from(i: SlotIdx) -> Self {
        Self(i.0)
    }
}

/// An index into [`Segment::pages`]: `0..SLICES_PER_SEGMENT` by
/// construction (`SLICES_PER_SEGMENT` is a power of two and
/// [`SlotIdx::new`] masks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotIdx(usize);

const _: () = assert!(SLICES_PER_SEGMENT.is_power_of_two());

impl SlotIdx {
    /// Slot `i`, for `i < SLICES_PER_SEGMENT`. A larger `i` fails a debug
    /// assertion and wraps: a wrong slot, never one outside the table.
    #[inline(always)]
    pub const fn new(i: usize) -> Self {
        debug_assert!(i < SLICES_PER_SEGMENT, "SlotIdx: slice index out of range");
        Self(i & (SLICES_PER_SEGMENT - 1))
    }

    /// The index, `< SLICES_PER_SEGMENT`.
    #[inline(always)]
    pub const fn get(self) -> usize {
        self.0
    }
}

/// The segment base of `addr` on a host: `addr - 1` rounded down to
/// `1 << seg_shift` (`_mi_ptr_segment`). The geometry is a parameter so the
/// proofs run both the 32-bit and the 64-bit one through this function.
#[cfg_attr(
    all(target_arch = "wasm32", not(miri)),
    allow(dead_code, reason = "wasm resolves through the base table")
)]
#[inline(always)]
pub const fn masked_base(addr: usize, seg_shift: usize) -> usize {
    addr.wrapping_sub(1) & !((1 << seg_shift) - 1)
}

/// The owner-table entry of `addr` in the segment [`masked_base`] gives:
/// `(addr - base) >> slice_shift`. At most `1 << (seg_shift - slice_shift)`
/// for every `addr`, because `addr - base` is `((addr - 1) & mask) + 1`
/// (`proofs::masked_entry_*`). That form, which states the bound, costs an
/// instruction more on x86-64 than this one, which shares `base` with
/// [`ptr_segment`].
#[cfg_attr(
    all(target_arch = "wasm32", not(miri)),
    allow(dead_code, reason = "wasm resolves through the base table")
)]
#[inline(always)]
pub const fn masked_entry(addr: usize, seg_shift: usize, slice_shift: usize) -> usize {
    addr.wrapping_sub(masked_base(addr, seg_shift)) >> slice_shift
}

/// The owner-table entry of offset `off` into a fixed-region segment: below
/// `1 << (seg_shift - slice_shift)` for every `off`.
#[cfg_attr(
    all(target_arch = "wasm32", not(miri)),
    allow(dead_code, reason = "wasm resolves through the base table")
)]
#[inline(always)]
pub const fn strided_entry(off: usize, seg_shift: usize, slice_shift: usize) -> usize {
    (off & ((1 << seg_shift) - 1)) >> slice_shift
}

/// Slot `idx` of `seg`. Only an address: reading through it needs `seg`
/// live.
#[inline(always)]
pub fn slot_at(seg: *mut Segment, idx: SlotIdx) -> *mut Page {
    seg.cast::<u8>()
        .wrapping_add(page_off_for(idx.get()))
        .cast::<Page>()
}

/// The slot index of `page`, a slot of `seg`'s table: the inverse of
/// [`slot_at`]. Another `page` gives a wrong slot, never one outside the
/// table.
#[inline]
pub fn slice_index(seg: *mut Segment, page: *mut Page) -> SlotIdx {
    let base = seg.addr().wrapping_add(PAGES_OFFSET);
    SlotIdx::new(page.addr().wrapping_sub(base) / core::mem::size_of::<Page>())
}

pub use crate::raw::segment::segment_page_of;

const _: () = assert!(
    core::mem::size_of::<Segment>() <= SEGMENT_SLICE_SIZE,
    "segment header must fit in slice 0"
);

/// A Normal segment may be claimed uncommitted and commit its slices as its
/// spans are allocated (`eager_commit` off, or the `eager_commit_delay`
/// segments of a thread). Where this is false every segment is committed in
/// full when it is reserved.
///
/// Only where commit is a real OS call: the fixed-region, wasm and miri prims
/// commit nothing.
pub const LAZY_COMMIT: bool = cfg!(all(any(windows, unix), not(miri))) && !crate::FIXED_REGION;

/// `_mi_clock_now`: milliseconds of `prim::prim_clock_now`.
#[inline]
pub fn clock_now() -> i64 {
    (crate::prim::prim_clock_now() / 1_000_000) as i64
}

/// Slices reserved for the header.
pub const HEADER_SLICES: usize = 1;

/// Slices a Normal segment gives up at its end under `secure`: the last OS
/// page is a guard page, so the last slice is not used (`MI_SECURE`,
/// `mi_segment_alloc`).
pub const GUARD_SLICES: usize = (cfg!(feature = "secure") && crate::OS_PAGES) as usize;

/// Usable slices in a Normal segment.
pub const USABLE_SLICES: usize = SLICES_PER_SEGMENT - HEADER_SLICES - GUARD_SLICES;

const _: () = assert!(crate::types::LARGE_OBJ_SIZE_MAX <= USABLE_SLICES * SEGMENT_SLICE_SIZE);

/// Recover the owning segment from any pointer into it. `with_addr` keeps
/// provenance so the mask trick is miri-clean.
///
/// Two arms on one predicate. Hosted segments are `SEGMENT_SIZE`-aligned and
/// the mask recovers the base from the address before `p`
/// (`_mi_ptr_segment`): a block is never at its segment's base, and the
/// block of a huge page made for a large alignment starts where the first
/// `SEGMENT_SIZE` bytes of its segment end. On a fixed region
/// (`crate::REGION_STRIDES`) segments stride from the region's BASE, so the
/// mask is applied to the offset from it: that is what lets a firmware's
/// region be `MAX_ALIGN_SIZE`-aligned rather than segment-aligned, with no
/// gap left by the linker in front of an aligned static.
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
#[inline]
pub fn ptr_segment(p: *mut u8) -> *mut Segment {
    if crate::REGION_STRIDES {
        // `wrapping_sub`: a pointer below the base is foreign, and the answer
        // for a foreign pointer is garbage here exactly as the mask's is; the
        // `debug_checks` guard in `free` is what refuses those.
        let base = crate::prim::fixed::stride_base();
        let off = p.addr().wrapping_sub(base) & (SEGMENT_SIZE - 1);
        p.with_addr(p.addr().wrapping_sub(off)).cast()
    } else {
        p.with_addr(masked_base(p.addr(), crate::types::SEGMENT_SHIFT))
            .cast()
    }
}

/// wasm: segments are SLICE-aligned, not SEGMENT_SIZE-aligned, so the mask cannot recover the base — the
/// slice-granular table in `segment_map` does. One load; this platform's
/// free path is plain Rust (the x86 asm fast path is cfg'd out) and
/// single-threaded, so the table lookup is the whole cost of not aligning
/// segments, an alignment that would strand the tail of every ragged
/// reservation.
#[cfg(all(target_arch = "wasm32", not(miri)))]
#[inline]
pub fn ptr_segment(p: *mut u8) -> *mut Segment {
    let base = crate::segment_map::base_of(p.addr());
    debug_assert!(
        base != 0,
        "ptr_segment: unmapped wasm address {:#x}",
        p.addr()
    );
    p.with_addr(base).cast()
}

/// Scrub what the next tenant of a RECYCLED chunk could read before it writes
/// it: the owner table (so an uncarved slice resolves exactly as on fresh
/// memory) and the first `slots` page slots. The rest of `pages` is left as
/// it was: a Huge segment reads only the slot of its one page.
///
/// # Safety
/// `seg` is the base of a mapping at least `size_of::<Segment>()` long that
/// no one else is using.
unsafe fn scrub_recycled(seg: *mut Segment, slots: usize) {
    // SAFETY: per contract, both ranges lie inside the header.
    unsafe {
        let tab = (&raw mut (*seg).page_off).cast::<OwnerEntry>();
        // The whole table: entries past what the last tenant carved are
        // zero already, but nothing here can prove what the last tenant was
        // (a huge block's payload, a caller's own memory), and a stale
        // entry is what turns a dangling `free` from a fault into a write
        // through a live page.
        core::ptr::write_bytes(tab, 0, SLICES_PER_SEGMENT + 1);
        core::ptr::write_bytes((&raw mut (*seg).pages).cast::<Page>(), 0, slots);
    }
}

/// `mi_slice_bin8`: the span-queue bin for a span of `slice_count` slices.
const fn slice_bin8(slice_count: usize) -> usize {
    if slice_count <= 1 {
        return slice_count;
    }
    let c = slice_count - 1;
    // `ilog2` without its zero check: `c >= 1` here.
    let s = (usize::BITS - 1 - (c | 1).leading_zeros()) as usize;
    if s <= 2 {
        return c + 1;
    }
    ((s << 2) | ((c >> (s - 2)) & 0x03)) - 4
}

/// The bin of a whole segment's span (`MI_SEGMENT_BIN_MAX`).
const SEGMENT_BIN_MAX: usize = slice_bin8(SLICES_PER_SEGMENT);

/// `mi_segments_tld_t`: the free spans of the segments one thread owns,
/// binned by length, and how many segments that is. It is part of the
/// thread's [`crate::init::Tld`]; every heap of the thread carves its pages
/// from these spans.
pub struct SegmentsTld {
    spans: [SpanQueue; SEGMENT_BIN_MAX + 1],
    /// Segments owned now.
    pub count: usize,
    /// The most segments owned at once.
    pub peak_count: usize,
    /// Purge calls made on the owner's behalf; a heap folds them into its
    /// statistics.
    pub purges: u64,
    /// Owned segments that were reclaimed (`reclaim_count`).
    pub reclaim_count: usize,
    /// The subprocess (`subproc`): where the thread abandons and reclaims.
    pub subproc: usize,
}

impl SegmentsTld {
    /// No segments.
    pub const fn new() -> Self {
        Self {
            spans: [const { SpanQueue::new() }; SEGMENT_BIN_MAX + 1],
            count: 0,
            peak_count: 0,
            purges: 0,
            reclaim_count: 0,
            subproc: 0,
        }
    }

    /// `mi_segments_track_size`.
    fn segments_track_size(&mut self, added: bool) {
        if added {
            self.count += 1;
            self.peak_count = self.peak_count.max(self.count);
        } else {
            self.count = self.count.saturating_sub(1);
        }
    }

    /// The start of `mi_segment_reclaim`, for a segment the calling thread
    /// has just taken over (`thread_id` set, `was_reclaimed` set): count it
    /// as reclaimed. The caller then walks its spans: each live page to a
    /// heap of the thread, each free span into these queues
    /// ([`segment_span_free_coalesce`]).
    pub fn reclaim_begin(&mut self) {
        self.reclaim_count += 1;
        self.segments_track_size(true);
    }

    /// `mi_span_queue_for`. No span is longer than a segment; the clamp
    /// states it, so the lookup cannot fail.
    fn span_queue_for(&mut self, slice_count: usize) -> &mut SpanQueue {
        let bin = slice_bin8(slice_count).min(SEGMENT_BIN_MAX);
        &mut self.spans[bin]
    }

    /// `mi_span_queue_push` on the queue of `slice_count`: `slice` is the
    /// first slot of a free span of `slice_count` slices, in no queue.
    fn push(&mut self, slice: PageRef<'_>, slice_count: usize) {
        self.span_queue_for(slice_count).push(slice);
    }

    /// `mi_span_queue_delete`, on the queue of the span's length: `slice`
    /// is the first slot of a free span queued there, or in no queue (its
    /// links are null), which is left as it is.
    fn segment_span_remove_from_queue(&mut self, slice: PageRef<'_>) {
        self.span_queue_for(slice.slice_count()).remove(slice);
    }
}

impl Default for SegmentsTld {
    fn default() -> Self {
        Self::new()
    }
}

/// `mi_segment_commit`: commit slices `[idx, idx + count)` and drop them from
/// the scheduled purges. False when the OS refuses, counted in
/// [`crate::stats::commit_failures`]; the masks are then unchanged.
#[inline(never)]
fn segment_commit(seg: SegmentRef<'_>, idx: usize, count: usize) -> bool {
    if count == 0 {
        return true;
    }
    let mask = CommitMask::create(idx, count);
    debug_assert!(seg.commit_mask().all_set(&seg.purge_mask()));
    let mut commit = seg.commit_mask();
    if !commit.all_set(&mask) {
        if !seg.commit_slices(idx, count) {
            crate::stats::commit_failed();
            return false;
        }
        // `os::os_commit` counted the whole range; the slices that were
        // committed already are counted twice.
        crate::stats::main()
            .committed
            .decrease(commit.create_intersect(&mask).count() * SEGMENT_SLICE_SIZE);
        commit.set(&mask);
        seg.set_commit_mask(commit);
    }
    // Part of a scheduled purge is in use again: more allocations are
    // likely, so the rest waits longer.
    let mut purge = seg.purge_mask();
    if purge.any_set(&mask) {
        seg.set_purge_expire((clock_now() + crate::options::option_get(15)).max(1));
        purge.clear(&mask);
        seg.set_purge_mask(purge);
    }
    true
}

/// `mi_segment_ensure_committed`.
fn segment_ensure_committed(seg: SegmentRef<'_>, idx: usize, count: usize) -> bool {
    if seg.commit_mask().is_full() && seg.purge_mask().is_empty() {
        return true;
    }
    segment_commit(seg, idx, count)
}

/// `mi_segment_purge`: give slices `[idx, idx + count)` back to the OS, by
/// decommit or reset (`purge_decommits`), and drop them from the scheduled
/// purges. Returns how many purge calls were made.
///
/// A decommit that fails still clears the commit mask, as upstream's
/// `_mi_os_purge` reports `needs_recommit` then: committing committed memory
/// again is harmless, and reusing decommitted memory is a fault.
///
/// The range lies in the segment's spans and no slice of it holds a live
/// page: the two callers pass a span being freed, or the scheduled purges,
/// which hold only slices of free spans (`purge_mask`: a span leaves it
/// when it is committed for a page, [`segment_commit`]).
fn segment_purge(seg: SegmentRef<'_>, idx: usize, count: usize) -> usize {
    // A purge is a no-op without OS pages (`OS_PAGES`).
    if !crate::OS_PAGES || !seg.allow_purge() || count == 0 {
        return 0;
    }
    let mask = CommitMask::create(idx, count);
    let mut purged = 0;
    let mut commit = seg.commit_mask();
    if commit.any_set(&mask) {
        debug_assert!(idx >= HEADER_SLICES, "purging the segment header");
        let decommits = crate::options::option_is_enabled(5); // purge_decommits
        let start = seg
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(idx * SEGMENT_SLICE_SIZE);
        // SAFETY: the slices lie inside the segment's live reservation,
        // which the calling thread owns or holds (`SegmentRef`), and hold
        // no live page (above): their contents may be destroyed.
        let range = unsafe { Range::from_raw_parts(start, count * SEGMENT_SLICE_SIZE) };
        let res = range.map_or(Err(22), |r| os::os_purge(&r, decommits));
        purged = usize::from(res.is_ok());
        if res == Ok(true) {
            // `os::os_decommit` took the whole range off `committed`; the
            // slices that were not committed go back.
            let was = commit.create_intersect(&mask).count();
            crate::stats::main()
                .committed
                .increase((count - was) * SEGMENT_SLICE_SIZE);
        }
        if res.unwrap_or(decommits) {
            commit.clear(&mask);
            seg.set_commit_mask(commit);
        }
    }
    let mut purge = seg.purge_mask();
    purge.clear(&mask);
    seg.set_purge_mask(purge);
    purged
}

/// `mi_segment_schedule_purge`: slices `[idx, idx + count)`, a span being
/// freed, became free. Under `purge_delay = 0` they are purged now; under a
/// positive delay their committed part joins `purge_mask` and the segment's
/// deadline is set or extended (`purge_extend_delay`). Returns how many
/// purge calls were made.
///
/// A negative `purge_delay` schedules nothing, also on a segment created
/// while purging was on.
fn segment_schedule_purge(seg: SegmentRef<'_>, idx: usize, count: usize) -> usize {
    // A purge is a no-op without OS pages (`OS_PAGES`).
    if !crate::OS_PAGES || !seg.allow_purge() {
        return 0;
    }
    let delay = crate::options::option_get(15); // purge_delay
    if delay == 0 {
        return segment_purge(seg, idx, count);
    }
    if delay < 0 || count == 0 {
        return 0;
    }
    // Only what is committed: a span can reach past it.
    let cmask = seg
        .commit_mask()
        .create_intersect(&CommitMask::create(idx, count));
    let mut purge = seg.purge_mask();
    purge.set(&cmask);
    seg.set_purge_mask(purge);
    let now = clock_now();
    let extend = crate::options::option_get(25); // purge_extend_delay
    let expire = seg.purge_expire();
    if expire == 0 {
        seg.set_purge_expire((now + delay).max(1));
    } else if expire <= now {
        // The scheduled purges have expired already.
        if expire + extend <= now {
            return segment_try_purge(seg, true);
        }
        // Wait a little longer, in case this is one of a run of frees.
        seg.set_purge_expire((now + extend).max(1));
    } else {
        seg.set_purge_expire(expire + extend);
    }
    0
}

/// `mi_segment_try_purge`: purge the scheduled slices if their deadline has
/// passed, or now when `force`. Returns how many purge calls were made.
///
/// Called per page freed and per collect, so the common exits come before
/// the clock is read.
pub fn segment_try_purge(seg: SegmentRef<'_>, force: bool) -> usize {
    // A purge is a no-op without OS pages (`OS_PAGES`).
    if !crate::OS_PAGES
        || !seg.allow_purge()
        || seg.purge_expire() == 0
        || seg.purge_mask().is_empty()
    {
        return 0;
    }
    if !force && clock_now() < seg.purge_expire() {
        return 0;
    }
    let mask = seg.purge_mask();
    seg.set_purge_expire(0);
    seg.set_purge_mask(CommitMask::EMPTY);
    let mut purged = 0;
    for (idx, count) in mask.runs() {
        purged += segment_purge(seg, idx, count);
    }
    purged
}

/// `mi_segment_span_free`: make slices `[idx, idx + count)` one free span,
/// and queue it unless the segment is abandoned. The range lies in
/// `[HEADER_SLICES, slice_entries)`, holds no live page, and none of its
/// slots is queued: a span being freed whole, or the rest of a split one.
fn segment_span_free(
    seg: SegmentRef<'_>,
    idx: usize,
    count: usize,
    allow_purge: bool,
    tld: &mut SegmentsTld,
) {
    debug_assert!(idx >= HEADER_SLICES && idx + count <= seg.slice_entries());
    let slice = seg.slot(SlotIdx::new(idx));
    span_mark(seg, slice, idx, count, false);
    if allow_purge {
        tld.purges += segment_schedule_purge(seg, idx, count) as u64;
    }
    if seg.is_abandoned() {
        slice.clear_links();
        slice.set_block_size(0);
    } else {
        tld.push(slice, count);
    }
}

/// `mi_segment_span_free_coalesce`: free the span at `slice`, merged with
/// the free spans next to it. Returns the merged span's first slot.
///
/// `slice` is the first slot of a span of an owned or held segment that
/// holds no live page (`slice_count` set) and is in no queue; the free
/// spans of the segment are queued in `tld` unless it is abandoned.
fn segment_span_free_coalesce<'a>(mut slice: PageRef<'a>, tld: &mut SegmentsTld) -> PageRef<'a> {
    let seg = slice.segment();
    if seg.kind() == SegmentKind::Huge {
        // Just mark it free: no span of a Huge segment is queued, and the
        // segment is about to be freed.
        slice.set_block_size(0);
        return slice;
    }
    let is_abandoned = seg.is_abandoned();
    let mut idx = slice_index(seg.as_ptr(), slice.as_ptr()).get();
    let mut count = slice.slice_count();
    // `span_next` from the index in hand.
    let next = idx + count;
    if next < seg.slice_entries()
        && let next = seg.slot(SlotIdx::new(next))
        && next.block_size() == 0
    {
        count += next.slice_count();
        if !is_abandoned {
            tld.segment_span_remove_from_queue(next);
        }
    }
    // `mi_slice_first(slice - 1)`: the left neighbour's last entry is
    // marked.
    if idx > HEADER_SLICES
        && let Some(prev) = seg.owner(SlotIdx::new(idx - 1))
        && prev.block_size() == 0
    {
        count += prev.slice_count();
        if !is_abandoned {
            tld.segment_span_remove_from_queue(prev);
        }
        idx = slice_index(seg.as_ptr(), prev.as_ptr()).get();
        slice = prev;
    }
    segment_span_free(seg, idx, count, true, tld);
    slice
}

/// `mi_segment_span_allocate`: turn slices `[idx, idx + count)`, a free
/// span in no queue, into a page, committing them first. `None` when the
/// commit fails; nothing is changed then.
fn segment_span_allocate(seg: SegmentRef<'_>, idx: usize, count: usize) -> Option<PageRef<'_>> {
    if !segment_ensure_committed(seg, idx, count) {
        return None;
    }
    let slice = seg.slot(SlotIdx::new(idx));
    span_mark(seg, slice, idx, count, true);
    slice.set_block_size(count * SEGMENT_SLICE_SIZE);
    slice.set_free_is_zero(seg.free_is_zero());
    seg.set_used_pages(seg.used_pages() + 1);
    Some(slice)
}

/// `mi_segments_page_find_and_allocate`: take a span of `slice_count` slices
/// from the free spans in `tld`, best fit first, splitting a longer one.
/// Returns the page (its `free_is_zero` says whether the memory is zero), or
/// `None` when no span is long enough or the commit failed. The page is in
/// `region`, which the caller's [`Release`] lends.
///
/// A span of a segment whose memory does not suit `req_arena_id`
/// (`_mi_arena_memid_is_suitable`) is passed over: the heaps of a thread
/// share the spans, and each may be restricted to an arena of its own.
pub fn segments_page_find_and_allocate<'a>(
    _region: Region<'a>,
    slice_count: usize,
    req_arena_id: i32,
    tld: &mut SegmentsTld,
) -> Option<PageRef<'a>> {
    let slice_count = slice_count.max(1);
    let first_bin = slice_bin8(slice_count).min(SEGMENT_BIN_MAX);
    // An iterator, not an index: the walk over empty bins is a load and a
    // test per bin.
    for sq in &tld.spans[first_bin..] {
        // SAFETY: a queued slot is the first slot of a free span of a live
        // segment the owner of `tld` owns or holds (`SpanQueue`), and
        // `tld`, not `Send`, is the calling thread's. Nothing is released
        // before the return.
        let mut slice = unsafe { PageRef::new(sq.first()) };
        while let Some(s) = slice {
            let have = s.slice_count();
            let seg = s.segment();
            if have >= slice_count
                && crate::arena::arena_memid_is_suitable(seg.memid(), req_arena_id)
            {
                segment_is_valid(seg, "page_find_and_allocate");
                tld.segment_span_remove_from_queue(s);
                let idx = slice_index(seg.as_ptr(), s.as_ptr()).get();
                if have > slice_count {
                    // `mi_segment_slice_split`: the rest stays free, and is
                    // not purged.
                    segment_span_free(seg, idx + slice_count, have - slice_count, false, tld);
                    s.set_slice_count(slice_count as u16);
                }
                let Some(page) = segment_span_allocate(seg, idx, slice_count) else {
                    // The commit failed: give the span back.
                    segment_span_free_coalesce(s, tld);
                    return None;
                };
                return Some(page);
            }
            slice = s.next();
        }
    }
    None
}

/// Set or lift the `MI_SECURE` guard pages of a segment: the OS page that
/// ends its header slices, when the header leaves it free (upstream grows
/// the header for it), and the last OS page of the segment. False when the
/// OS refused. The segment's header and last slice are committed.
fn segment_guards(seg: SegmentRef<'_>, on: bool) -> bool {
    let ps = os::os_page_size();
    let header_end = HEADER_SLICES * SEGMENT_SLICE_SIZE;
    let base = seg.as_ptr().cast::<u8>();
    let protect = |p: *mut u8| {
        // SAFETY: an OS page inside the segment's live reservation, which
        // the calling thread owns (`SegmentRef`), past the header's last
        // byte and in no span: nothing is stored there.
        unsafe { Range::from_raw_parts(p, ps) }.is_some_and(|r| os::os_protect(&r, on).is_ok())
    };
    let mut ok = true;
    if core::mem::size_of::<Segment>() + ps <= header_end {
        ok &= protect(base.wrapping_add(header_end - ps));
    }
    let size = seg.segment_slices() * SEGMENT_SLICE_SIZE;
    ok &= protect(base.wrapping_add(size - ps));
    ok
}

/// Write every header field of the segment at `seg` but the owner table and
/// the slots (`mi_segment_alloc`'s initialisation): an owned segment of
/// `kind`, with no live page, holding `slice_entries` slices with a slot.
///
/// # Safety
/// `seg` is the base of a committed header slice of a reservation of
/// `total_size` bytes that the calling thread alone uses, whose owner table
/// and slots are zero.
#[allow(clippy::too_many_arguments, reason = "one field each")]
unsafe fn segment_init<'a>(
    seg: *mut Segment,
    kind: SegmentKind,
    total_size: usize,
    segment_slices: usize,
    memid: crate::types::MemId,
    slice_entries: usize,
    allow_purge: bool,
    commit_mask: CommitMask,
) -> SegmentRef<'a> {
    // SAFETY: per contract; every field but the table and the slots is
    // written before the header is read.
    unsafe {
        (*seg).kind = kind;
        (*seg).total_size = total_size;
        (*seg).segment_slices = segment_slices;
        (*seg).memid = memid;
        (*seg).slice_entries = slice_entries as u32;
        (*seg).used_pages = 0;
        (*seg).thread_id = AtomicUsize::new(crate::init::thread_id());
        (*seg).free_is_zero = memid.initially_zero;
        (*seg).allow_purge = allow_purge;
        (*seg).commit_mask = commit_mask;
        (*seg).purge_mask = CommitMask::EMPTY;
        (*seg).purge_expire = 0;
        (*seg).abandoned = 0;
        (*seg).abandon = crate::arena::SegAbandon::new();
        (*seg).was_reclaimed = false;
        // The calling thread owns it from here.
        SegmentRef::new(ptr::NonNull::new_unchecked(seg))
    }
}

/// `mi_segment_alloc` for a Normal segment: reserve it, from an arena when
/// one qualifies (respecting a heap's `arena_id` restriction), else from the
/// OS; register it in the segment map; and queue its slices in `tld` as one
/// free span.
///
/// The segment is committed in full under `eager_commit`, except for the
/// first `eager_commit_delay` segments of a thread once a second thread has a
/// heap (`_mi_current_thread_count() > 1`), which commit only their header. A refused eager commit also falls back to the
/// header.
pub fn segment_alloc<'a>(
    _region: Region<'a>,
    arena_id: i32,
    tld: &mut SegmentsTld,
) -> Result<Fresh<'a>, PrimError> {
    let eager_delay = crate::init::current_thread_count() > 1
        && tld.peak_count < crate::options::option_get(14).clamp(0, 1024) as usize; // eager_commit_delay
    let eager = !eager_delay && crate::options::option_is_enabled(3); // eager_commit
    let commit = eager || !LAZY_COMMIT;
    // `mi_segment_os_alloc`. An arena commits what it can; the memid says
    // whether all of the memory is committed.
    let Some(mut claim) =
        crate::arena::arena_alloc_aligned(SEGMENT_SIZE, SEGMENT_SIZE, 0, commit, false, arena_id)
    else {
        return Err(0);
    };
    let size = SEGMENT_SIZE;
    let memid = claim.memid();
    let mut mask = if memid.initially_committed {
        CommitMask::FULL
    } else {
        CommitMask::EMPTY
    };
    let header = CommitMask::create(0, HEADER_SLICES);
    if !mask.all_set(&header) {
        // At least the header. On refusal the memory goes back untouched.
        if claim
            .range(0, HEADER_SLICES * SEGMENT_SLICE_SIZE)
            .is_none_or(|r| os::os_commit(r.span()).is_err())
        {
            crate::stats::commit_failed();
            claim.release(0);
            return Err(0);
        }
        mask.set(&header);
    }
    // The guard page at the end needs its slice committed. A refusal leaves
    // the segment without guards, as upstream goes on when `_mi_os_protect`
    // fails.
    let last = CommitMask::create(SLICES_PER_SEGMENT - 1, 1);
    if GUARD_SLICES != 0
        && !mask.all_set(&last)
        && claim
            .range(SEGMENT_SIZE - SEGMENT_SLICE_SIZE, SEGMENT_SLICE_SIZE)
            .is_some_and(|r| os::os_commit(r.span()).is_ok())
    {
        mask.set(&last);
    }
    // The header records the claim from here: `segment_os_free` takes it
    // back.
    let (ptr_, _, memid) = claim.into_raw_parts();
    let seg: *mut Segment = ptr_.cast();
    // SAFETY: the header slice is committed and ours; a recycled chunk's
    // owner table and slots are zeroed first, as upstream zeroes the slices
    // of a segment that is not `initially_zero`.
    let s = unsafe {
        if !memid.initially_zero {
            scrub_recycled(seg, SLICES_PER_SEGMENT);
        }
        let allow_purge = !memid.is_pinned && crate::options::option_get(15) >= 0; // purge_delay
        segment_init(
            seg,
            SegmentKind::Normal,
            size,
            SLICES_PER_SEGMENT,
            memid,
            HEADER_SLICES + USABLE_SLICES,
            allow_purge,
            mask,
        )
    };
    if GUARD_SLICES != 0 && mask.all_set(&last) {
        segment_guards(s, true);
    }
    segment_map::segment_map_allocated_at(seg);
    tld.segments_track_size(true);
    // One free span, not purged.
    segment_span_free(s, HEADER_SLICES, USABLE_SLICES, false, tld);
    Ok(Fresh(s))
}

/// A segment [`segment_alloc`] just made, and the right to release it
/// unused. Its view does not leave it. Not `Copy`, neither `Send` nor
/// `Sync`.
pub struct Fresh<'a>(SegmentRef<'a>);

impl Fresh<'_> {
    /// The header, as an address.
    #[cfg(test)]
    pub fn as_ptr(&self) -> *mut Segment {
        self.0.as_ptr()
    }

    /// Release the segment when no page was taken from it, and say so; it
    /// stays the thread's otherwise. A page is the one view of a segment
    /// that leaves the segment module ([`segments_page_find_and_allocate`]),
    /// and an unused segment has none, so the release needs no [`Release`].
    pub fn release_if_unused(self, tld: &mut SegmentsTld) -> bool {
        let seg = self.0;
        if seg.used_pages() != 0 {
            return false;
        }
        let _ = segment_free(seg, tld);
        true
    }
}

/// What [`segment_page_free`] did to the page's segment.
pub enum Retired {
    /// It has live pages left.
    Live,
    /// It had no page left, and is released.
    Freed,
    /// Its live pages are all abandoned: the caller publishes it
    /// ([`crate::arena::remark`]).
    Abandoned(Held),
}

/// `_mi_segment_page_free`: clear the page of `u`, which has no live block
/// ([`segment_page_clear`]), then release its segment when it has no page
/// left, take it out of the thread's segments when the pages left are all
/// abandoned ([`segment_abandon`], the caller publishes the [`Held`]), and
/// run its due purges otherwise (counted in `tld.purges`). `rel` ends
/// every view of the thread's pages; `tld` holds the thread's segments.
#[allow(clippy::needless_pass_by_value, reason = "the right is consumed")]
pub fn segment_page_free(_rel: Release<'_>, u: Unlinked, tld: &mut SegmentsTld) -> Retired {
    let seg = u.get().segment();
    let _ = segment_page_clear(u.get(), tld);
    if seg.used_pages() == 0 {
        let _ = segment_free(seg, tld);
        return Retired::Freed;
    }
    if seg.used_pages() == seg.abandoned() {
        return Retired::Abandoned(abandon_owned(seg, tld));
    }
    tld.purges += segment_try_purge(seg, false) as u64;
    Retired::Live
}

/// `_mi_page_abandon`: the page of `u`, which has live blocks, leaves its
/// heap. It keeps no heap (`xheap` null; the caller set `NeverDelayedFree`
/// and drained the heap's delayed list before) and counts as abandoned in
/// its segment, which is taken out of the thread's segments when no live
/// page of it has a heap any more: the caller publishes the [`Held`].
///
/// The page is also marked `IN_FULL`, which a heap's page has only in the
/// full queue: a free of one of its blocks on this thread, while the thread
/// still owns the segment, takes the generic path, which gives the page to
/// a heap first (`Heap::reclaim_abandoned_page`). Upstream frees such a
/// block into the page's NULL heap.
#[allow(clippy::needless_pass_by_value, reason = "the right is consumed")]
pub fn segment_page_abandon(_rel: Release<'_>, u: Unlinked, tld: &mut SegmentsTld) -> Option<Held> {
    let page = u.get();
    page.set_retire_expire(0);
    page.rehome(None, crate::page::Delayed::NeverDelayedFree, false);
    page.flags()
        .fetch_or(crate::page::pflags::IN_FULL, Ordering::Relaxed);
    let seg = page.segment();
    seg.set_abandoned(seg.abandoned() + 1);
    (seg.abandoned() == seg.used_pages()).then(|| abandon_owned(seg, tld))
}

/// [`segment_abandon`], the subprocess recorded, and the hold on `seg`
/// that publishes it.
fn abandon_owned(seg: SegmentRef<'_>, tld: &mut SegmentsTld) -> Held {
    segment_abandon(seg, tld);
    // Clamped: a corrupt id must not index out of bounds here.
    let sp = tld.subproc.min(crate::arena::MAX_SUBPROCS - 1);
    seg.abandon().subproc.store(sp, Ordering::Relaxed);
    Held::from_owned(seg)
}

/// Clear the page of `u`, a page with no live block of a segment the
/// caller holds (`h`, borrowed so that no view of it lives across): its
/// span goes back to the segment, which stays. Returns the first slot of
/// the free span it is now part of.
#[allow(clippy::needless_pass_by_value, reason = "the right is consumed")]
#[allow(
    clippy::needless_pass_by_ref_mut,
    reason = "the exclusive borrow of the right is the point"
)]
pub fn page_clear<H: Hold>(h: &mut H, u: Unlinked, tld: &mut SegmentsTld) -> SlotIdx {
    let _ = h;
    let span = segment_page_clear(u.get(), tld);
    slice_index(span.segment().as_ptr(), span.as_ptr())
}

/// `mi_segment_span_free_coalesce` of the free span at `idx` of the segment
/// the caller holds (`h`, borrowed as by [`page_clear`]); nothing for a
/// slot that is not a free span. Returns the first slot of the merged span.
#[allow(
    clippy::needless_pass_by_ref_mut,
    reason = "the exclusive borrow of the right is the point"
)]
pub fn span_coalesce<H: Hold>(h: &mut H, idx: SlotIdx, tld: &mut SegmentsTld) -> SlotIdx {
    let seg = h.seg();
    let slice = seg.slot(idx);
    if slice.block_size() != 0 {
        return idx;
    }
    let span = segment_span_free_coalesce(slice, tld);
    slice_index(seg.as_ptr(), span.as_ptr())
}

/// Release `t`, a reclaimed segment, when no page is left in it, and say
/// so: its pages went to the thread's heaps, and an empty one has none.
#[allow(clippy::needless_pass_by_value, reason = "the right is consumed")]
pub fn taken_free_if_empty(t: crate::arena::Taken, tld: &mut SegmentsTld) -> bool {
    let seg = t.seg();
    if seg.used_pages() != 0 {
        return false;
    }
    let _ = segment_free(seg, tld);
    true
}

/// Take the free spans of `seg`, a Normal segment whose free spans are
/// queued in `tld`, out of `tld`'s queues.
fn segment_remove_free_spans(seg: SegmentRef<'_>, tld: &mut SegmentsTld) {
    let end = seg.slice_entries();
    let mut idx = HEADER_SLICES;
    while idx < end {
        let slice = seg.slot(SlotIdx::new(idx));
        if slice.block_size() == 0 {
            tld.segment_span_remove_from_queue(slice);
            slice.set_block_size(0); // but keep it free
        }
        idx += slice.slice_count().max(1);
    }
}

/// `mi_segment_abandon`, up to the publish: every live page of the segment
/// is abandoned (`used_pages == abandoned`). Take its free spans out of
/// `tld`, stop counting it there, and run its scheduled purges, forced when
/// the memory is not an arena's (only arena segments are found again
/// without a free) or under `abandoned_page_purge`. The caller publishes it
/// (`arena::remark`).
fn segment_abandon(seg: SegmentRef<'_>, tld: &mut SegmentsTld) {
    debug_assert!(seg.used_pages() > 0 && seg.used_pages() == seg.abandoned());
    if seg.kind() == SegmentKind::Normal {
        segment_remove_free_spans(seg, tld);
    }
    tld.segments_track_size(false);
    let force = !seg.memid().is_arena() || crate::options::option_is_enabled(12);
    tld.purges += segment_try_purge(seg, force) as u64;
    seg.abandon().visits.store(1, Ordering::Relaxed);
    if seg.was_reclaimed() {
        tld.reclaim_count = tld.reclaim_count.saturating_sub(1);
        seg.set_was_reclaimed(false);
    }
}

/// `mi_segment_page_clear`: return a page's span to the segment, coalescing
/// with free neighbours and scheduling its purge. Returns the first slot of
/// the free span it is now part of. The caller frees the segment when
/// `used_pages` reaches 0, abandons it when only abandoned pages are left,
/// and otherwise runs [`segment_try_purge`] (`_mi_segment_page_free`):
/// [`segment_page_free`], [`page_clear`].
///
/// `page` is the page of an [`Unlinked`], consumed with it; `tld` is the
/// span queues of the thread that owns its segment (or any, when the
/// segment is abandoned and held by the caller). A page with a live block
/// is a double free or a corrupted count, on which the process aborts.
fn segment_page_clear<'a>(page: PageRef<'a>, tld: &mut SegmentsTld) -> PageRef<'a> {
    let seg = page.segment();
    segment_is_valid(seg, "page_clear:enter");
    if page.used() != 0 {
        crate::free::double_free_abort();
    }
    // A freed page has no live blocks. A block freed by another thread
    // counts toward `used` until it is collected, so the thread-free list
    // must be empty, and no block of the page can be on its way to a heap's
    // delayed list (`DelayedFreeing`) or waiting on one (`NoDelayedFree`).
    // Otherwise a block was freed twice, and a page that reuses the slot
    // could collect a stale block that overlaps a live allocation. Upstream
    // does not check.
    let tfree = page.xthread_free().load(Ordering::Acquire);
    if tfree.block() != 0
        || matches!(
            tfree.delayed(),
            crate::page::Delayed::DelayedFreeing | crate::page::Delayed::NoDelayedFree
        )
    {
        crate::free::double_free_abort();
    }
    // The next page in this slot starts from `UseDelayedFree`; a stale slot
    // cannot pass for a live page.
    page.scrub();
    let span = segment_span_free_coalesce(page, tld);
    seg.set_used_pages(seg.used_pages() - 1);
    seg.set_free_is_zero(false);
    span
}

/// `mi_segment_free` and `mi_segment_os_free`: release a segment with no
/// live page, back to its arena when it came from one, else to the OS. A
/// release operation: [`segment_page_free`], [`Fresh::release_if_unused`],
/// [`taken_free_if_empty`]. Its free spans leave `tld`'s
/// queues. A segment that still has a live page is a corrupted count, on
/// which the process aborts.
#[allow(
    clippy::unnecessary_wraps,
    reason = "`Err` only where the OS can refuse"
)]
fn segment_free(seg: SegmentRef<'_>, tld: &mut SegmentsTld) -> Result<(), PrimError> {
    if seg.used_pages() != 0 {
        crate::abort();
    }
    if seg.kind() == SegmentKind::Huge {
        tld.segments_track_size(false);
        huge_free(seg);
        return Ok(());
    }
    segment_remove_free_spans(seg, tld);
    tld.segments_track_size(false);
    segment_map::segment_map_freed_at(seg.as_ptr());
    let (commit, size, memid) = (seg.commit_mask(), seg.total_size(), seg.memid());
    // The guard pages come off before the memory is used again; they were
    // set only if the last slice is committed.
    let recyclable = GUARD_SLICES == 0
        || !commit.all_set(&CommitMask::create(SLICES_PER_SEGMENT - 1, 1))
        || segment_guards(seg, false);
    if !recyclable {
        crate::stats::commit_failed();
        // A page the OS keeps protected must not reach another tenant. An
        // arena block cannot be released alone, so it stays in use for the
        // life of the process (upstream ignores a failed unprotect); OS
        // memory is unmapped below, which needs no access.
        if memid.is_arena() {
            return Ok(());
        }
    }
    // The arena takes the segment back with the size its commit mask
    // covers, and schedules its purge.
    segment_os_free(seg, (commit.count() * SEGMENT_SLICE_SIZE).min(size));
    Ok(())
}

/// `mi_segment_os_free`, past the guard pages: release the claim the header
/// of `seg` records (`segment_alloc`, `segment_huge_page_alloc`), of which
/// `committed` bytes are committed. The segment holds no live page.
fn segment_os_free(seg: SegmentRef<'_>, committed: usize) {
    let (base, size, memid) = (seg.as_ptr().cast(), seg.total_size(), seg.memid());
    // SAFETY: the header's base, `total_size` and memid are the raw parts of
    // the claim made for the segment, recorded once and taken back once
    // here: by the release rule nothing refers into the segment after this
    // call, and its header is not read again.
    let claim = unsafe { crate::arena::Claim::from_raw_parts(base, size, memid) };
    if let Some(claim) = claim {
        claim.release(committed);
    }
}

/// `MI_MAX_SLICE_OFFSET_COUNT`: the slices after a live span's first one
/// whose owner-table entries are written. A block, or an aligned pointer
/// into one, starts less than `BLOCK_ALIGNMENT_MAX` into its page, so these
/// and the span's first entry cover every pointer `free` can be given.
pub const MAX_SLICE_OFFSET_COUNT: usize =
    crate::types::BLOCK_ALIGNMENT_MAX / SEGMENT_SLICE_SIZE - 1;

/// Every owner-table entry of a span is written, free spans included
/// (`secure`): a dangling `free` into freed memory then resolves to a dead
/// slot and aborts. Elsewhere a free span's interior entries keep naming
/// whichever slot owned them last, which can be a live page again, as
/// upstream's `slice_offset`.
const MARK_EVERY_SLICE: bool = cfg!(feature = "secure");

/// The owner-table entries a span at `idx` of `len` slices writes, as the
/// half-open range `[idx, prefix_end)` and its last entry: a free span its
/// first and last (`mi_segment_span_free`), a live span its first
/// `MAX_SLICE_OFFSET_COUNT + 1` and last (`mi_segment_span_allocate`).
#[inline]
const fn span_marked(idx: usize, len: usize, used: bool) -> (usize, usize) {
    let prefix = if MARK_EVERY_SLICE {
        len
    } else if used {
        if len > MAX_SLICE_OFFSET_COUNT + 1 {
            MAX_SLICE_OFFSET_COUNT + 1
        } else {
            len
        }
    } else {
        1
    };
    (idx + prefix, idx + len - 1)
}

/// Write the span markers for a span at `idx` of `len` slices, `len > 0`,
/// in `[HEADER_SLICES, slice_entries)`: its length and payload in its first
/// slot `head`, and the owner-table entries [`span_marked`] names pointing
/// at that slot. `used` is whether the span becomes a page.
fn span_mark(seg: SegmentRef<'_>, head: PageRef<'_>, idx: usize, len: usize, used: bool) {
    debug_assert_eq!(
        head.as_ptr(),
        slot_at(seg.as_ptr(), SlotIdx::new(idx)),
        "span_mark: `head` is not slot `idx`"
    );
    let head = seg.slot(SlotIdx::new(idx));
    head.set_slice_count(len as u16);
    // Cached while `idx` is an integer (see `Page::area`).
    head.set_area(
        seg.as_ptr()
            .cast::<u8>()
            .wrapping_add(idx * SEGMENT_SLICE_SIZE),
    );
    let (prefix_end, last) = span_marked(idx, len, used);
    seg.set_owners(idx, prefix_end, Some(head));
    seg.set_owners(last, last + 1, Some(head));
}

/// `debug_checks` (`mi_segment_is_valid`): the spans tile
/// `[HEADER_SLICES, slice_entries)`, the entries [`span_marked`] names
/// name their span's first slot, the live spans are as many as `used_pages`, and nothing is
/// scheduled for purge that is not committed.
pub fn segment_is_valid(seg: SegmentRef<'_>, where_: &str) {
    #[cfg(feature = "debug_checks")]
    {
        assert!(
            seg.commit_mask().all_set(&seg.purge_mask()),
            "{where_}: purge scheduled for uncommitted slices"
        );
        let end = seg.slice_entries();
        let mut idx = HEADER_SLICES;
        let mut used = 0;
        while idx < end {
            let slot = seg.slot(SlotIdx::new(idx));
            assert_eq!(
                seg.owner(SlotIdx::new(idx)).map(PageRef::as_ptr),
                Some(slot.as_ptr()),
                "{where_}: slice {idx} is not a span start (layout not tiled)"
            );
            let len = slot.slice_count();
            assert!(
                len > 0 && idx + len <= end,
                "{where_}: slice {idx} has bad slice_count {len} (end {end})"
            );
            let (prefix_end, last) = span_marked(idx, len, slot.block_size() > 0);
            for j in (idx + 1..prefix_end).chain([last]) {
                assert_eq!(
                    seg.owner(SlotIdx::new(j)).map(PageRef::as_ptr),
                    Some(slot.as_ptr()),
                    "{where_}: slice {j} lost its back-pointer"
                );
            }
            if slot.block_size() > 0 {
                used += 1;
            }
            idx += len;
        }
        assert_eq!(idx, end, "{where_}: spans do not tile the segment");
        assert_eq!(
            used,
            seg.used_pages(),
            "{where_}: live spans disagree with used_pages"
        );
    }
    #[cfg(not(feature = "debug_checks"))]
    {
        let _ = (seg, where_);
    }
}

/// `mi_segment_huge_page_alloc`: a segment of its own for one page that
/// holds one block of at least `required` bytes. Returns the page, whose
/// `block_size` is the size of the whole page, in the region of the thread's
/// segments. The caller links the segment.
///
/// The segment is `mi_segment_alloc`'s for a huge page: the header slice,
/// the page in whole slices and, under `secure`, one more slice that ends in
/// a guard page (the OS page that ends the header is one too). Only its
/// first `SLICES_PER_SEGMENT` slices have an owner-table entry, and the
/// page's `slice_count` stops with them.
///
/// With a `page_alignment` (a power of two above `BLOCK_ALIGNMENT_MAX`, else
/// 0) the block is long enough to hold `required` bytes from the address
/// `SEGMENT_SIZE` past the segment's base, and that address is a multiple of
/// the alignment (`mi_segment_os_alloc`'s `align_offset`). The memory is
/// then a reservation of the OS.
pub fn segment_huge_page_alloc<'a>(
    _region: Region<'a>,
    required: usize,
    page_alignment: usize,
    arena_id: i32,
    tld: &mut SegmentsTld,
) -> Result<PageRef<'a>, PrimError> {
    debug_assert!(page_alignment == 0 || (PAGE_ALIGNMENT && page_alignment >= SEGMENT_SIZE));
    // An unsatisfiable size (`malloc(usize::MAX)`) is an error, not an
    // overflow or a wrapped small reservation.
    let good = os::os_good_alloc_size(required.max(1));
    // The block's bytes in front of the aligned address
    // (`mi_segment_os_alloc`'s `extra`), added after the rounding to a good
    // size as upstream's `mi_large_huge_page_alloc` rounds first.
    let extra = if page_alignment > 0 {
        SEGMENT_SIZE - HEADER_SLICES * SEGMENT_SLICE_SIZE
    } else {
        0
    };
    let Some(psize) = good
        .checked_add(extra)
        .and_then(|s| s.checked_add(SEGMENT_SLICE_SIZE - 1))
        .map(|s| s & !(SEGMENT_SLICE_SIZE - 1))
    else {
        return Err(0);
    };
    let Some(size) = psize.checked_add((HEADER_SLICES + GUARD_SLICES) * SEGMENT_SLICE_SIZE) else {
        return Err(0);
    };
    let want = os::page_align_up(size);
    if want < size {
        return Err(0);
    }
    // `mi_segment_os_alloc` for a huge segment, with the owning heap's
    // `arena_id` as for a Normal one: from an arena (whole blocks) or the
    // OS, and committed in full. With a `page_alignment` the address
    // `SEGMENT_SIZE` past the base is the aligned one (`align_offset`),
    // which only the OS serves.
    let (alignment, align_offset) = if page_alignment > 0 {
        (page_alignment, SEGMENT_SIZE)
    } else {
        (SEGMENT_SIZE, 0)
    };
    let Some(claim) =
        crate::arena::arena_alloc_aligned(want, alignment, align_offset, true, false, arena_id)
    else {
        return Err(0);
    };
    if !claim.memid().initially_committed {
        // Huge segments must be fully committed.
        claim.release(0);
        return Err(0);
    }
    // The header records the claim from here: `segment_os_free` takes it
    // back. `total` is what it holds: whole arena blocks, or the rest of
    // the OS reservation.
    let (bptr, total, memid) = claim.into_raw_parts();
    let seg: *mut Segment = bptr.cast();
    let segment_slices = size / SEGMENT_SLICE_SIZE;
    let slice_entries = (segment_slices - GUARD_SLICES).min(SLICES_PER_SEGMENT);
    segment_map::register_range(seg.addr(), total);
    // SAFETY: a committed reservation of at least `size` bytes that this
    // call owns; a recycled chunk's owner table and the slots a Huge
    // segment reads are zeroed before the header is written.
    let s = unsafe {
        if !memid.initially_zero {
            scrub_recycled(seg, HEADER_SLICES + 1);
        }
        segment_init(
            seg,
            SegmentKind::Huge,
            total,
            segment_slices,
            memid,
            slice_entries,
            false,
            CommitMask::FULL,
        )
    };
    // As upstream, the segment goes on without guards when the OS refuses
    // them.
    if GUARD_SLICES != 0 {
        segment_guards(s, true);
    }
    tld.segments_track_size(true);
    // Cannot fail: the segment is committed.
    let Some(page) = segment_span_allocate(s, HEADER_SLICES, slice_entries - HEADER_SLICES) else {
        return Err(0);
    };
    page.set_block_size(psize);
    if page_alignment > 0 {
        // The aligned address resolves to the page too.
        let end = EntryIdx::SEGMENT_END.get();
        s.set_owners(end, end + 1, Some(page));
    }
    Ok(page)
}

/// Whether an alignment above `BLOCK_ALIGNMENT_MAX` can be served: where
/// [`ptr_segment`] is the mask of a `SEGMENT_SIZE`-aligned segment.
pub const PAGE_ALIGNMENT: bool =
    !crate::REGION_STRIDES && cfg!(not(all(target_arch = "wasm32", not(miri))));

/// `_mi_segment_huge_page_reset`: the block `b`, of a page of a Huge
/// segment, is being freed by a thread that does not own it, so the page
/// stays until its owner frees it. Reset the block's memory meanwhile, past
/// the word that links it. `b` is held (not `Send`) and handed over next.
#[cold]
#[inline(never)]
pub(crate) fn segment_huge_page_reset(b: &crate::raw::live::LiveBlock) {
    if !crate::OS_PAGES {
        return;
    }
    let ps = os::os_page_size();
    let block = b.start();
    // SAFETY: `block` is the start of the held block, of its live huge
    // segment; the range is inside the block, which no one else reads or
    // writes until the owner frees the page (the holder hands it over).
    unsafe {
        // Whole OS pages inside the block, up to its usable size: the
        // padding after it stays.
        let start = (block.addr() + size_of::<usize>() + ps - 1) & !(ps - 1);
        let end = (block.addr() + crate::free::usable_size(block)) & !(ps - 1);
        if start < end
            && let Some(r) = Range::from_raw_parts(block.with_addr(start), end - start)
        {
            let _ = os::os_purge(&r, false);
        }
    }
}

/// Free a huge segment with no live page (`mi_segment_os_free`): its arena
/// blocks are scheduled for a purge and made available again; OS memory is
/// released.
fn huge_free(seg: SegmentRef<'_>) {
    let (size, memid) = (seg.total_size(), seg.memid());
    segment_map::unregister_range(seg.as_ptr().addr(), size);
    // The `secure` guard pages come off before the memory is used again. A
    // guard page the OS keeps protected must not reach another tenant: arena
    // blocks then stay in use for the life of the process, and OS memory is
    // unmapped, which needs no access.
    let unguarded = GUARD_SLICES == 0 || segment_guards(seg, false);
    if !unguarded && memid.is_arena() {
        return;
    }
    segment_os_free(seg, size);
}

/// Offset of a page's first block from `pstart`, the start of its first
/// slice (`_mi_segment_page_start_from_slice`). `psize` is the page size in
/// bytes.
///
/// A block up to [`MEDIUM_OBJ_SIZE_MAX`] (`MI_MAX_ALIGN_GUARANTEE`) starts
/// at a multiple of its size, which is what makes a plain allocation
/// naturally aligned. The small classes then skip a few blocks so that
/// pages of different classes do not share cache and OS page offsets.
pub fn page_start_offset(pstart: usize, bsize: usize, psize: usize) -> usize {
    let mut offset = 0;
    if bsize > 0 && bsize <= MEDIUM_OBJ_SIZE_MAX {
        let adjust = bsize - pstart % bsize;
        if adjust < bsize && psize >= bsize + adjust {
            offset += adjust;
        }
    }
    if bsize >= INTPTR_SIZE {
        if bsize <= 64 {
            offset += 3 * bsize;
        } else if bsize <= 512 {
            offset += bsize;
        }
    }
    (offset + crate::types::MAX_ALIGN_SIZE - 1) & !(crate::types::MAX_ALIGN_SIZE - 1)
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    /// The bounds `proofs::masked_entry_*` and `strided_entry_is_a_slot`
    /// prove, sampled at the edges of each segment on both geometries.
    #[test]
    fn entry_bounds_at_the_edges() {
        for (seg_shift, slice_shift) in [(25, 16), (22, 15)] {
            let size = 1usize << seg_shift;
            let slices = size >> slice_shift;
            for seg in [0, size, 7 * size, u32::MAX as usize - 2 * size + 1] {
                for off in [1, (1 << slice_shift) - 1, 1 << slice_shift, size - 1, size] {
                    let p = seg + off;
                    assert_eq!(masked_base(p, seg_shift), seg);
                    let e = masked_entry(p, seg_shift, slice_shift);
                    assert_eq!(e, off >> slice_shift);
                    assert!(if off < size { e < slices } else { e == slices });
                    assert!(strided_entry(off, seg_shift, slice_shift) < slices);
                }
            }
            assert!(masked_entry(0, seg_shift, slice_shift) <= slices);
            assert!(masked_entry(usize::MAX, seg_shift, slice_shift) <= slices);
        }
    }

    /// `slice_index` inverts `slot_at` on every slot; `SlotIdx` and
    /// `EntryIdx` stay inside their tables.
    #[test]
    fn slot_round_trip() {
        let seg = core::ptr::without_provenance_mut::<Segment>(3 * SEGMENT_SIZE);
        for i in 0..SLICES_PER_SEGMENT {
            let idx = SlotIdx::new(i);
            assert_eq!(slice_index(seg, slot_at(seg, idx)), idx);
            assert_eq!(EntryIdx::from(idx).get(), i);
        }
        assert_eq!(EntryIdx::SEGMENT_END.get(), SLICES_PER_SEGMENT);
        if !crate::REGION_STRIDES {
            let base = seg.cast::<u8>();
            assert_eq!(
                EntryIdx::of(seg, base.wrapping_add(SEGMENT_SIZE)),
                EntryIdx::SEGMENT_END
            );
            assert_eq!(
                EntryIdx::of(seg, base.wrapping_add(SEGMENT_SLICE_SIZE)).get(),
                1
            );
        }
    }
}

#[cfg(test)]
mod commit_mask_tests {
    use super::*;

    #[test]
    fn a_range_is_its_run() {
        assert!(CommitMask::EMPTY.is_empty());
        assert_eq!(CommitMask::EMPTY.next_run(0), None);
        assert!(CommitMask::FULL.is_full());
        assert_eq!(CommitMask::FULL.count(), COMMIT_MASK_BITS);
        assert_eq!(CommitMask::FULL.next_run(0), Some((0, COMMIT_MASK_BITS)));
        assert_eq!(CommitMask::create(0, COMMIT_MASK_BITS), CommitMask::FULL);
        assert_eq!(CommitMask::create(3, 0), CommitMask::EMPTY);

        let m = CommitMask::create(3, 5);
        assert_eq!(m.count(), 5);
        assert_eq!(m.next_run(0), Some((3, 5)));
        assert_eq!(m.next_run(4), Some((4, 4)));
        assert_eq!(m.next_run(8), None);

        // The last slices, and a run across a field boundary.
        let tail = CommitMask::create(COMMIT_MASK_BITS - 2, 2);
        assert_eq!(tail.next_run(0), Some((COMMIT_MASK_BITS - 2, 2)));
        if COMMIT_MASK_BITS > COMMIT_MASK_FIELD_BITS + 8 {
            let across = CommitMask::create(COMMIT_MASK_FIELD_BITS - 4, 12);
            assert_eq!(across.count(), 12);
            assert_eq!(
                across.runs().collect::<Vec<_>>(),
                [(COMMIT_MASK_FIELD_BITS - 4, 12)]
            );
        }
    }

    #[test]
    fn set_operations() {
        let mut m = CommitMask::create(1, 2);
        m.set(&CommitMask::create(5, 1));
        assert_eq!(m.runs().collect::<Vec<_>>(), [(1, 2), (5, 1)]);
        assert!(m.all_set(&CommitMask::create(2, 1)));
        assert!(!m.all_set(&CommitMask::create(2, 2)));
        assert!(m.any_set(&CommitMask::create(2, 2)));
        assert!(!m.any_set(&CommitMask::create(3, 2)));
        assert_eq!(m.create_intersect(&CommitMask::create(2, 4)), {
            let mut r = CommitMask::create(2, 1);
            r.set(&CommitMask::create(5, 1));
            r
        });
        m.clear(&CommitMask::create(0, 3));
        assert_eq!(m, CommitMask::create(5, 1));
        assert!(CommitMask::FULL.all_set(&m));
    }

    /// `mi_slice_bin8`: one bin a length up to 8 slices, then four bins a
    /// doubling, never decreasing.
    #[test]
    fn span_bins() {
        for n in 0..=8.min(SLICES_PER_SEGMENT) {
            assert_eq!(slice_bin8(n), n);
        }
        for n in 1..SLICES_PER_SEGMENT {
            assert!(slice_bin8(n) <= slice_bin8(n + 1));
        }
        assert_eq!(slice_bin8(SLICES_PER_SEGMENT), SEGMENT_BIN_MAX);
        assert_eq!(slice_bin8(9), 8);
        assert_eq!(slice_bin8(11), 9);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(slice_bin8(512), 31);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(slice_bin8(128), 23);
    }
}

/// Segments of this module's own, from an exclusive arena, with their own
/// span queues: commit, purge scheduling, coalescing and hand-over.
#[cfg(all(test, feature = "std"))]
mod span_tests {
    use super::*;
    use crate::os::test_hooks::{committed_bytes, fail_next_commits};

    /// One exclusive reserve-only arena of one block for these tests: the
    /// arena table is never emptied.
    fn arena() -> i32 {
        static ID: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        *ID.get_or_init(|| {
            crate::arena::reserve_os_memory_ex(SEGMENT_SIZE, false, false, true)
                .expect("reserve-only arena")
        })
    }

    /// Sets process-wide options and puts them back when dropped. Held with
    /// the arena tests' lock, which serialises every test that sets options.
    struct Options {
        saved: Vec<(usize, i64)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Options {
        fn set(values: &[(usize, i64)]) -> Self {
            let lock = crate::arena::adopt_tests::lock();
            let saved = values
                .iter()
                .map(|&(o, v)| {
                    let old = crate::options::option_get(o);
                    crate::options::option_set(o, v);
                    (o, old)
                })
                .collect();
            Self { saved, _lock: lock }
        }
    }

    impl Drop for Options {
        fn drop(&mut self) {
            for &(o, v) in &self.saved {
                crate::options::option_set(o, v);
            }
        }
    }

    /// The slot at `p`.
    ///
    /// # Safety
    /// `p` is a slot of a live segment of this test.
    unsafe fn pr<'a>(p: *mut Page) -> PageRef<'a> {
        // SAFETY: caller contract.
        unsafe { PageRef::new(p) }.expect("a slot")
    }

    /// The header of `seg`.
    ///
    /// # Safety
    /// `seg` is a live segment of this test.
    unsafe fn sr<'a>(seg: *mut Segment) -> SegmentRef<'a> {
        // SAFETY: caller contract.
        unsafe { SegmentRef::new(ptr::NonNull::new(seg).expect("a segment")) }
    }

    const EAGER_COMMIT: usize = 3;
    const ABANDONED_PAGE_PURGE: usize = 12;
    const EAGER_COMMIT_DELAY: usize = 14;
    const PURGE_DELAY: usize = 15;

    /// What a lazily committed segment has committed when its first
    /// `slices` slices are: those, and the slice of the end guard page.
    fn committed_prefix(slices: usize) -> CommitMask {
        let mut mask = CommitMask::create(0, slices);
        mask.set(&CommitMask::create(
            SLICES_PER_SEGMENT - GUARD_SLICES,
            GUARD_SLICES,
        ));
        mask
    }

    /// Claim the arena's block without committing it and give it back
    /// marked uncommitted. Returns its address and whether the arena had it
    /// committed.
    /// The caller holds the options lock and the block is free.
    fn reset_block() -> (*mut u8, bool) {
        let (p, memid) = crate::arena::adopt_tests::alloc(SEGMENT_SIZE, false, false, arena())
            .expect("the arena's block");
        crate::arena::adopt_tests::release(p, SEGMENT_SIZE, 0, memid);
        (p, memid.initially_committed)
    }

    /// A segment from the arena whose block starts with nothing committed,
    /// whatever an earlier test left in it.
    ///
    /// # Safety
    /// The caller holds the options lock and frees the segment empty.
    unsafe fn fresh_segment(tld: &mut SegmentsTld) -> *mut Segment {
        if LAZY_COMMIT {
            reset_block();
        }
        segment_alloc(Release::for_test().region(), arena(), tld)
            .expect("segment from the arena")
            .as_ptr()
    }

    /// A page of `slices` slices, every byte of it written: an uncommitted
    /// slice faults here.
    ///
    /// # Safety
    /// `tld` holds segments this test owns.
    unsafe fn page(tld: &mut SegmentsTld, slices: usize, fill: u8) -> *mut Page {
        // SAFETY: caller contract.
        unsafe {
            let pg =
                segments_page_find_and_allocate(Release::for_test().region(), slices, arena(), tld)
                    .unwrap_or_else(|| panic!("span of {slices} slices refused"))
                    .as_ptr();
            assert_eq!((*pg).slice_count as usize, slices);
            ptr::write_bytes((*pg).area, fill, slices * SEGMENT_SLICE_SIZE);
            pg
        }
    }

    /// Free every page and then the segment, which must be one free span.
    ///
    /// # Safety
    /// `pages` are the live pages of `seg`, a segment of `tld`.
    unsafe fn release(seg: *mut Segment, pages: &[*mut Page], tld: &mut SegmentsTld) {
        // SAFETY: caller contract.
        unsafe {
            for &pg in pages {
                let _ = segment_page_clear(pr(pg), tld);
            }
            assert_eq!((*seg).used_pages, 0);
            let whole = slot_at(seg, SlotIdx::new(HEADER_SLICES));
            assert_eq!((*whole).block_size, 0, "the segment is not free");
            assert_eq!(
                (*whole).slice_count as usize,
                USABLE_SLICES,
                "the free spans did not coalesce"
            );
            segment_free(sr(seg), tld).expect("free");
            assert_eq!(tld.count, 0);
        }
    }

    /// The free-span half of `mi_segment_reclaim`: take the abandoned `seg`
    /// back on this thread and queue its free spans in `tld`.
    ///
    /// # Safety
    /// `seg` is abandoned and this test's.
    unsafe fn reclaim_free_spans(seg: *mut Segment, tld: &mut SegmentsTld) {
        // SAFETY: caller contract; the walk resumes from the span a coalesce
        // returns.
        unsafe {
            (*seg)
                .thread_id
                .store(crate::init::thread_id(), Ordering::Relaxed);
            (*seg).was_reclaimed = true;
            tld.reclaim_begin();
            let end = (*seg).slice_entries as usize;
            let mut idx = HEADER_SLICES;
            while idx < end {
                let mut slice = slot_at(seg, SlotIdx::new(idx));
                if (*slice).block_size == 0 {
                    slice = segment_span_free_coalesce(pr(slice), tld).as_ptr();
                    idx = slice_index(seg, slice).get();
                }
                idx += ((*slice).slice_count as usize).max(1);
            }
        }
    }

    /// With `eager_commit` off a segment commits its header when claimed and
    /// each span as it is allocated; freed partly committed, its block goes
    /// back to the arena as not committed.
    #[test]
    fn a_lazy_segment_commits_the_spans_it_allocates() {
        if !LAZY_COMMIT {
            return;
        }
        let _o = Options::set(&[(EAGER_COMMIT, 0), (PURGE_DELAY, -1)]);
        let mut tld = SegmentsTld::new();
        // SAFETY: segments of our own exclusive arena, this thread only.
        unsafe {
            let seg = fresh_segment(&mut tld);
            assert_eq!((tld.count, tld.peak_count), (1, 1));
            assert_eq!((*seg).commit_mask, committed_prefix(HEADER_SLICES));
            let a = page(&mut tld, 3, 0xA5);
            assert_eq!(
                slice_index(seg, a).get(),
                HEADER_SLICES,
                "not the front of the span"
            );
            assert_eq!((*seg).commit_mask, committed_prefix(HEADER_SLICES + 3));
            let b = page(&mut tld, 1, 0x5A);
            assert_eq!((*seg).commit_mask, committed_prefix(HEADER_SLICES + 4));
            release(seg, &[a, b], &mut tld);

            let (p, committed) = reset_block();
            assert_eq!(p, seg.cast(), "the arena has one block");
            assert!(
                !committed,
                "a partly committed segment left its block marked committed"
            );
        }
    }

    /// Under `eager_commit` a segment past the delayed ones is committed in
    /// full, and its block goes back committed.
    #[test]
    fn an_eager_segment_is_committed_in_full() {
        let _o = Options::set(&[
            (EAGER_COMMIT, 1),
            (EAGER_COMMIT_DELAY, 0),
            (PURGE_DELAY, -1),
        ]);
        let mut tld = SegmentsTld::new();
        // SAFETY: as above.
        unsafe {
            let seg = fresh_segment(&mut tld);
            assert!((*seg).commit_mask.is_full());
            let before = committed_bytes();
            let a = page(&mut tld, USABLE_SLICES.min(8), 1);
            assert_eq!(
                committed_bytes(),
                before,
                "an eager segment committed a span"
            );
            release(seg, &[a], &mut tld);
            if LAZY_COMMIT {
                let (_, committed) = reset_block();
                assert!(
                    committed,
                    "a fully committed segment lost its block's commit"
                );
            }
        }
    }

    /// A refused commit is a failed span: no page, the failure counted, and
    /// the span back in the queues whole, so the next attempt takes it.
    #[test]
    fn a_refused_commit_is_a_failed_span_and_the_span_is_restored() {
        if !LAZY_COMMIT {
            return;
        }
        let _o = Options::set(&[(EAGER_COMMIT, 0), (PURGE_DELAY, -1)]);
        let mut tld = SegmentsTld::new();
        // SAFETY: as above.
        unsafe {
            let seg = fresh_segment(&mut tld);
            let failures = crate::stats::commit_failures();
            fail_next_commits(1);
            let pg =
                segments_page_find_and_allocate(Release::for_test().region(), 2, arena(), &mut tld)
                    .is_some();
            fail_next_commits(0);
            assert!(!pg, "a page was made of uncommitted memory");
            assert_eq!(crate::stats::commit_failures(), failures + 1);
            assert_eq!((*seg).used_pages, 0);
            assert_eq!((*seg).commit_mask, committed_prefix(HEADER_SLICES));
            let whole = slot_at(seg, SlotIdx::new(HEADER_SLICES));
            assert_eq!(
                ((*whole).block_size, (*whole).slice_count as usize),
                (0, USABLE_SLICES),
                "the split span was not put back together"
            );
            let pg = page(&mut tld, 2, 7);
            assert_eq!(slice_index(seg, pg).get(), HEADER_SLICES);
            release(seg, &[pg], &mut tld);
        }
    }

    /// Under a positive `purge_delay` a freed span is scheduled, not purged;
    /// reusing it inside the delay unschedules it; an unforced pass before
    /// the deadline does nothing and a forced one purges. The purged span is
    /// usable again.
    #[test]
    fn a_freed_span_is_scheduled_and_purged_when_forced() {
        let _o = Options::set(&[
            (EAGER_COMMIT, 1),
            (EAGER_COMMIT_DELAY, 0),
            (PURGE_DELAY, 60_000),
        ]);
        let mut tld = SegmentsTld::new();
        // SAFETY: as above.
        unsafe {
            let seg = fresh_segment(&mut tld);
            assert!((*seg).allow_purge);
            let a = page(&mut tld, 1, 1);
            let v = page(&mut tld, 4, 2);
            let b = page(&mut tld, 1, 3);
            let iv = slice_index(seg, v).get();
            let span = CommitMask::create(iv, 4);
            assert!((*seg).purge_mask.is_empty(), "a split scheduled a purge");

            let _ = segment_page_clear(pr(v), &mut tld);
            assert_eq!((*seg).purge_mask, span);
            assert_ne!((*seg).purge_expire, 0, "no deadline was set");
            assert_eq!(tld.purges, 0, "a delayed purge ran at once");

            let v = page(&mut tld, 4, 4);
            assert_eq!(
                slice_index(seg, v).get(),
                iv,
                "the freed span was not the best fit"
            );
            assert!(
                (*seg).purge_mask.is_empty(),
                "a reused span stayed scheduled"
            );

            let _ = segment_page_clear(pr(v), &mut tld);
            assert_eq!(
                segment_try_purge(sr(seg), false),
                0,
                "purged before its deadline"
            );
            assert_eq!((*seg).purge_mask, span);
            assert_eq!(segment_try_purge(sr(seg), true), 1, "a forced pass waited");
            assert!((*seg).purge_mask.is_empty());
            assert_eq!((*seg).purge_expire, 0, "the deadline was not cleared");
            assert!((*seg).commit_mask.all_set(&CommitMask::create(0, iv)));

            // The purged span is taken back in two parts.
            let one = page(&mut tld, 1, 5);
            assert!((iv..iv + 4).contains(&slice_index(seg, one).get()));
            let v = page(&mut tld, 3, 6);
            assert!((*seg).commit_mask.all_set(&span));
            release(seg, &[a, one, v, b], &mut tld);
        }
    }

    /// Once the deadline has passed, an unforced pass purges.
    #[test]
    #[cfg_attr(miri, ignore)] // real time: the mock prim's clock counts calls
    fn an_expired_deadline_purges_without_force() {
        let _o = Options::set(&[(EAGER_COMMIT, 1), (EAGER_COMMIT_DELAY, 0), (PURGE_DELAY, 2)]);
        let mut tld = SegmentsTld::new();
        // SAFETY: as above.
        unsafe {
            let seg = fresh_segment(&mut tld);
            let a = page(&mut tld, 1, 1);
            let v = page(&mut tld, 4, 2);
            let b = page(&mut tld, 1, 3);
            let _ = segment_page_clear(pr(v), &mut tld);
            assert!(!(*seg).purge_mask.is_empty());
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert_eq!(
                segment_try_purge(sr(seg), false),
                1,
                "the expired span was kept"
            );
            assert!((*seg).purge_mask.is_empty());
            release(seg, &[a, b], &mut tld);
        }
    }

    /// Under `purge_delay = 0` a freed span is purged as it is freed, and
    /// taking part of it back commits it.
    #[test]
    fn purge_delay_zero_purges_a_freed_span_at_once() {
        let _o = Options::set(&[(EAGER_COMMIT, 1), (EAGER_COMMIT_DELAY, 0), (PURGE_DELAY, 0)]);
        let mut tld = SegmentsTld::new();
        // SAFETY: as above.
        unsafe {
            let seg = fresh_segment(&mut tld);
            let a = page(&mut tld, 1, 1);
            let v = page(&mut tld, 4, 2);
            let b = page(&mut tld, 1, 3);
            let iv = slice_index(seg, v).get();
            let _ = segment_page_clear(pr(v), &mut tld);
            assert_eq!(tld.purges, 1, "the freed span was not purged");
            assert!((*seg).purge_mask.is_empty());
            assert_eq!((*seg).purge_expire, 0);
            // Windows decommits; Linux and the mock keep the range usable.
            if cfg!(windows) {
                assert!(!(*seg).commit_mask.any_set(&CommitMask::create(iv, 4)));
            }
            let v = page(&mut tld, 2, 4);
            assert_eq!(slice_index(seg, v).get(), iv);
            assert!((*seg).commit_mask.all_set(&CommitMask::create(iv, 2)));
            release(seg, &[a, v, b], &mut tld);
        }
    }

    /// A purge the OS refuses leaves the span marked uncommitted when purges
    /// decommit, so its reuse commits it.
    #[test]
    fn a_failed_decommit_is_committed_again_on_reuse() {
        let _o = Options::set(&[
            (EAGER_COMMIT, 1),
            (EAGER_COMMIT_DELAY, 0),
            (PURGE_DELAY, 0),
            (5, 1), // purge_decommits
        ]);
        let mut tld = SegmentsTld::new();
        // SAFETY: as above.
        unsafe {
            let seg = fresh_segment(&mut tld);
            let a = page(&mut tld, 1, 1);
            let v = page(&mut tld, 4, 2);
            let iv = slice_index(seg, v).get();
            crate::os::test_hooks::fail_next_purges(1);
            let _ = segment_page_clear(pr(v), &mut tld);
            crate::os::test_hooks::fail_next_purges(0);
            assert!(!(*seg).commit_mask.any_set(&CommitMask::create(iv, 4)));
            let before = committed_bytes();
            let v = page(&mut tld, 4, 3);
            assert_eq!(slice_index(seg, v).get(), iv);
            assert!(
                committed_bytes() > before,
                "the span was reused uncommitted"
            );
            release(seg, &[a, v], &mut tld);
        }
    }

    /// Free spans are zero until the first page of the segment is freed.
    #[test]
    fn a_span_is_zero_until_a_page_is_freed() {
        let _o = Options::set(&[(PURGE_DELAY, -1)]);
        let mut tld = SegmentsTld::new();
        // SAFETY: as above.
        unsafe {
            let seg = fresh_segment(&mut tld);
            // Whatever the chunk was: the pages are not read here.
            (*seg).free_is_zero = true;
            let a = page(&mut tld, 1, 0);
            let b = page(&mut tld, 1, 0);
            assert!((*a).free_is_zero && (*b).free_is_zero);
            let _ = segment_page_clear(pr(a), &mut tld);
            assert!(!(*seg).free_is_zero);
            let c = page(&mut tld, 1, 0);
            assert!(!(*c).free_is_zero, "a span was zero after a page was freed");
            release(seg, &[b, c], &mut tld);
        }
    }

    /// Detached, a segment's free spans are in no queue; reclaimed into
    /// another heap's queues, they are found there. Abandoning under
    /// `abandoned_page_purge` runs the scheduled purges; without it an arena
    /// segment keeps them scheduled.
    #[test]
    fn a_segment_takes_its_free_spans_to_its_next_owner() {
        let _o = Options::set(&[
            (EAGER_COMMIT, 1),
            (EAGER_COMMIT_DELAY, 0),
            (PURGE_DELAY, 60_000),
            (ABANDONED_PAGE_PURGE, 0),
        ]);
        let mut tld = SegmentsTld::new();
        let mut next = SegmentsTld::new();
        // SAFETY: as above; the segment keeps this thread's id throughout, as
        // in a hand-over between two heaps of one thread.
        unsafe {
            let seg = fresh_segment(&mut tld);
            let a = page(&mut tld, 1, 1);
            let v = page(&mut tld, 2, 2);
            let b = page(&mut tld, 1, 3);
            let iv = slice_index(seg, v).get();
            let _ = segment_page_clear(pr(v), &mut tld);

            (*seg).abandoned = (*seg).used_pages;
            segment_abandon(sr(seg), &mut tld);
            (*seg).thread_id.store(0, Ordering::Relaxed);
            assert_eq!(tld.count, 0);
            assert!(
                segments_page_find_and_allocate(Release::for_test().region(), 1, arena(), &mut tld)
                    .is_none(),
                "an abandoned segment's span was still queued"
            );
            assert_eq!(
                (*seg).purge_mask,
                CommitMask::create(iv, 2),
                "an arena segment's purges were forced on abandon"
            );

            reclaim_free_spans(seg, &mut next);
            assert_eq!(next.count, 1);
            let v = page(&mut next, 2, 4);
            assert_eq!(
                slice_index(seg, v).get(),
                iv,
                "the free span was not reclaimed"
            );
            let _ = segment_page_clear(pr(v), &mut next);

            crate::options::option_set(ABANDONED_PAGE_PURGE, 1);
            segment_abandon(sr(seg), &mut next);
            (*seg).thread_id.store(0, Ordering::Relaxed);
            assert!(
                (*seg).purge_mask.is_empty(),
                "abandoned_page_purge left a purge scheduled"
            );
            reclaim_free_spans(seg, &mut tld);
            (*seg).abandoned = 0;
            release(seg, &[a, b], &mut tld);
        }
    }
}

/// Commit and purge through the heap.
#[cfg(all(test, feature = "std"))]
mod heap_tests {
    use super::*;
    use crate::alloc::malloc;
    use crate::free::{free, usable_size};
    use crate::heap::collect;
    use crate::os::test_hooks::fail_next_commits;
    use crate::types::MEDIUM_PAGE_SLICES;

    /// A purged span whose re-commit FAILS must not be handed out: the
    /// allocation moves on, and the span is usable once commit is available.
    #[test]
    fn a_failed_recommit_is_not_an_unbacked_block() {
        // Serialised with the other tests that set process-wide options, and
        // with the arena adoption tests (they allocate segments, which can
        // take a chunk from an arena one of those tests just adopted).
        let _g = crate::arena::adopt_tests::lock();
        let span = SEGMENT_SLICE_SIZE * MEDIUM_PAGE_SLICES + SEGMENT_SLICE_SIZE;
        if span > crate::types::LARGE_OBJ_SIZE_MAX {
            return;
        }
        let delay = crate::options::option_get(15);
        crate::options::option_set(15, 0); // purge_delay: purge at once
        let h = crate::init::create_heap(0, true, 0);
        // SAFETY: the heap is this thread's; each block is live when written
        // and freed once.
        unsafe {
            let segments = (*(*h).heap.get()).segs().count;
            let pin = crate::alloc::heap_malloc(crate::alloc::heap_of(h), span);
            let p1 = crate::alloc::heap_malloc(crate::alloc::heap_of(h), span);
            assert!(!pin.is_null() && !p1.is_null());
            pin.write_bytes(1, span);
            p1.write_bytes(1, span);
            let purges = (*(*h).heap.get()).stats.purges;
            free(p1);
            crate::heap::heap_collect(crate::alloc::heap_of(h), true);
            assert!(
                (*(*h).heap.get()).stats.purges > purges,
                "setup: p1's span was not purged"
            );

            let failures = crate::stats::commit_failures();
            fail_next_commits(1);
            let p2 = crate::alloc::heap_malloc(crate::alloc::heap_of(h), span);
            fail_next_commits(0);
            if cfg!(windows) {
                // The purge decommitted the span, so taking it back commits.
                assert_eq!(crate::stats::commit_failures(), failures + 1);
            }
            assert!(!p2.is_null(), "a failed re-commit must move on");
            p2.write_bytes(2, span);
            let p3 = crate::alloc::heap_malloc(crate::alloc::heap_of(h), span);
            assert!(!p3.is_null());
            p3.write_bytes(3, span);
            free(p3);
            free(p2);
            free(pin);
            // The segment made after the refusal is not left without a
            // page when p2 takes the old span (i686 with `secure`):
            // nothing would release it, and the thread's exit asserts.
            assert_eq!((*(*h).heap.get()).segs().count, segments);
            crate::init::heap_destroy(h);
        }
        crate::options::option_set(15, delay);
    }

    /// With `eager_commit` off, blocks of every kind are writable to the
    /// last byte of the size they report.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes
    fn lazily_committed_blocks_are_backed_to_their_usable_size() {
        let _g = crate::arena::adopt_tests::lock();
        let eager = crate::options::option_get(3);
        crate::options::option_set(3, 0); // eager_commit
        let h = crate::init::create_heap(0, true, 0);
        let sizes = [
            48,
            1_100,
            crate::types::SMALL_OBJ_SIZE_MAX,
            crate::types::MEDIUM_OBJ_SIZE_MAX,
            crate::types::MEDIUM_OBJ_SIZE_MAX + 1,
            3 * SEGMENT_SLICE_SIZE + 5,
            crate::types::LARGE_OBJ_SIZE_MAX,
        ];
        // SAFETY: the heap is this thread's; each block is written within
        // its usable size and freed once.
        unsafe {
            for (i, size) in sizes.into_iter().enumerate() {
                let count = if size <= crate::types::SMALL_OBJ_SIZE_MAX {
                    3 * SEGMENT_SLICE_SIZE / size + 3
                } else {
                    3
                };
                let blocks: Vec<*mut u8> = (0..count)
                    .map(|_| {
                        let p = crate::alloc::heap_malloc(crate::alloc::heap_of(h), size);
                        assert!(!p.is_null(), "size {size}");
                        assert!(usable_size(p) >= size);
                        p.write_bytes(i as u8, usable_size(p));
                        p
                    })
                    .collect();
                for p in blocks {
                    assert_eq!(p.add(size - 1).read(), i as u8);
                    free(p);
                }
            }
            crate::init::heap_destroy(h);
        }
        crate::options::option_set(3, eager);
    }

    /// A 1 MiB buffer freed and allocated again 200 times under a 10 s delay
    /// purges nothing, and a forced collect afterwards purges the span.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes per round: too slow under miri
    fn a_large_buffer_loop_under_a_delay_never_purges_until_collected() {
        let _g = crate::arena::adopt_tests::lock();
        let size = (MEDIUM_PAGE_SLICES + 8) * SEGMENT_SLICE_SIZE;
        if size > crate::types::LARGE_OBJ_SIZE_MAX {
            return; // a huge block in this geometry: released, not purged
        }
        let delay = crate::options::option_get(15);
        crate::options::option_set(15, 10_000);
        let h = crate::init::create_heap(0, true, 0);
        // SAFETY: the heap is this thread's; live blocks, freed once.
        unsafe {
            let pin = crate::alloc::heap_malloc(crate::alloc::heap_of(h), 64);
            let before = (*(*h).heap.get()).stats.purges;
            for i in 0..200u8 {
                let p = crate::alloc::heap_malloc(crate::alloc::heap_of(h), size);
                assert!(!p.is_null());
                p.write_bytes(i, size);
                free(p);
            }
            assert_eq!(
                (*(*h).heap.get()).stats.purges,
                before,
                "the loop purged under a delay"
            );
            crate::heap::heap_collect(crate::alloc::heap_of(h), true);
            assert!(
                (*(*h).heap.get()).stats.purges > before,
                "a forced collect did not purge the span"
            );
            free(pin);
            crate::init::heap_destroy(h);
        }
        crate::options::option_set(15, delay);
    }

    /// The same loop for a huge buffer (a dedicated segment, released to the
    /// arena on every free): under a delay its blocks go back scheduled and
    /// committed, so 20 rounds purge nothing; a forced collect then purges
    /// them through the arena pass.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes per round: too slow under miri
    fn a_huge_buffer_loop_under_a_delay_never_purges_until_collected() {
        let _g = crate::arena::adopt_tests::lock();
        let size = crate::types::LARGE_OBJ_SIZE_MAX + SEGMENT_SIZE / 2;
        let delay = crate::options::option_get(15);
        crate::options::option_set(15, 10_000);
        let mut block = ptr::null_mut();
        for i in 0..20u8 {
            let p = malloc(size);
            assert!(!p.is_null());
            assert!(
                crate::arena::arena_contains(p),
                "setup: the huge block is not arena memory"
            );
            block = p;
            // SAFETY: a live block of `size` bytes, freed once; one byte per
            // OS page is enough to make it resident.
            unsafe {
                let mut o = 0;
                while o < size {
                    p.add(o).write(i);
                    o += 4096;
                }
                free(p);
            }
        }
        assert_eq!(
            crate::arena::adopt_tests::block_state(block),
            Some((true, true)),
            "the huge loop purged under a delay"
        );
        // Another thread's pass can hold the purge guard: try again.
        let purged = (0..1000).any(|_| {
            collect(true);
            let scheduled = crate::arena::adopt_tests::block_state(block).is_some_and(|s| s.1);
            if scheduled {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            !scheduled
        });
        assert!(purged, "a forced collect did not purge the blocks");
        crate::options::option_set(15, delay);
    }
}
