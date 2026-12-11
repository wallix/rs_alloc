//! The owner-table read of address → segment → page resolution
//! (`_mi_segment_page_of`), and the owner's view of a segment header
//! ([`SegmentRef`]).
//!
//! The arithmetic is safe and lives in [`crate::segment`]: `ptr_segment`,
//! and the index types [`EntryIdx`] and [`SlotIdx`], whose bounds hold by
//! construction. What is left here is the one fact no type carries: that
//! `seg` is a live segment, so its header can be read.

use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arena::SegAbandon;
use crate::page::Page;
use crate::raw::page::PageRef;
use crate::segment::{
    CommitMask, EntryIdx, OwnerEntry, Segment, SegmentKind, SlotIdx, slice_index, slot_at,
};
use crate::types::{MemId, SEGMENT_SLICE_SIZE, SLICES_PER_SEGMENT};

/// Resolve a block pointer to its page slot (`_mi_segment_page_of`): one
/// load from the owner table, at the entry [`EntryIdx::of`] computes. The
/// answer is the page for a pointer less than `BLOCK_ALIGNMENT_MAX` into a
/// live page, which every block and aligned pointer is; elsewhere it is
/// whatever the entry last named, as upstream's `slice_offset`.
///
/// # Safety
/// `seg == ptr_segment(p)`, and `p` points into a live segment owned by this
/// allocator or is the address that ends its first `SEGMENT_SIZE` bytes.
#[inline]
pub unsafe fn segment_page_of(seg: *mut Segment, p: *mut u8) -> *mut Page {
    // SAFETY: `seg` is live per the contract.
    unsafe { slice_owner(seg, EntryIdx::of(seg, p)) }
}

/// The page that owns entry `at` of `seg`'s owner table: its span's first
/// slot, or null for a slice that has no slot. Only the entries
/// `segment::span_marked` names are kept current; another entry inside a
/// span names whatever slot it last named.
///
/// # Safety
/// `seg` is a live segment.
#[inline(always)]
pub unsafe fn slice_owner(seg: *mut Segment, at: impl Into<EntryIdx>) -> *mut Page {
    let at = at.into();
    // SAFETY: `seg` is live (contract), so its header is mapped and its table
    // initialised (`scrub_recycled`, `span_mark`). `at.get()` and
    // `head.get()` are at most `SLICES_PER_SEGMENT` (`EntryIdx`, `SlotIdx`),
    // inside the `SLICES_PER_SEGMENT + 1` entries. `add` on the field pointer
    // keeps the header's provenance; `[at.get()]` would keep a bounds check
    // the optimiser cannot discharge once the index has crossed the type.
    unsafe {
        let tab = (&raw const (*seg).page_off).cast::<OwnerEntry>();
        let pg = tab.add(at.get()).read();
        // The table is the only record of the span layout (see `span_mark`),
        // so the check left is on its shape: an entry names a span START, a
        // slot whose own slice names it too. Free in release.
        debug_assert!(
            pg.is_null() || {
                let head = slice_index(seg, pg);
                head.get() <= at.get()
                    && slot_at(seg, head) == pg
                    && tab.add(head.get()).read() == pg
            },
            "segment_page_of: the owner table names a slot that is not a span start"
        );
        pg
    }
}

/// The header of a live segment that the calling thread owns (its
/// `thread_id`) or holds alone (abandoned and held, `arena::Held`), as
/// [`PageRef`] is for a slot: `Copy`, neither `Send` nor `Sync`, and for
/// `'a` the segment is not released, abandoned or handed to another thread
/// but by a release operation (the release rule of [`PageRef`]). Its
/// owner-only fields are read and written as raw places; `thread_id` and
/// `abandon`, which other threads use, are only shared.
#[derive(Clone, Copy)]
pub struct SegmentRef<'a> {
    seg: NonNull<Segment>,
    _region: PhantomData<(&'a Segment, *mut ())>,
}

/// A field of [`Segment`], as [`SegmentRef`]'s primitives take it: offset
/// and type from the field's name, so they cannot disagree.
macro_rules! field {
    ($f:ident) => {
        (core::mem::offset_of!(Segment, $f), |s: &Segment| &s.$f)
    };
}

impl<'a> SegmentRef<'a> {
    /// The header at `seg`.
    ///
    /// # Safety
    /// `seg` is a live segment whose header is initialised, which the
    /// calling thread owns or holds alone, and the type's invariant holds
    /// for `'a` (the region and release rule of [`PageRef::new`]).
    #[inline(always)]
    pub unsafe fn new(seg: NonNull<Segment>) -> SegmentRef<'a> {
        SegmentRef {
            seg,
            _region: PhantomData,
        }
    }

    /// The segment of `slot`, in its region.
    #[inline(always)]
    pub(in crate::raw) fn of_slot(slot: PageRef<'a>) -> SegmentRef<'a> {
        // A slot is inside its segment's header, past its base: the mask
        // gives the base, which is not null.
        let seg = crate::segment::ptr_segment(slot.as_ptr().cast());
        SegmentRef {
            seg: NonNull::new(seg).unwrap_or(NonNull::dangling()),
            _region: PhantomData,
        }
    }

    /// The header.
    #[inline(always)]
    pub fn as_ptr(self) -> *mut Segment {
        self.seg.as_ptr()
    }

    /// The header, not null.
    #[inline(always)]
    pub fn as_non_null(self) -> NonNull<Segment> {
        self.seg
    }

    /// Read a plain field, named by [`field!`].
    #[inline(always)]
    fn get<T: Copy>(self, (off, _): (usize, fn(&Segment) -> &T)) -> T {
        // SAFETY: `off` is the offset of a field of type `T` (`field!`) of a
        // live, initialised header whose owner-only fields are this
        // thread's and not borrowed (type invariant). A raw read: no
        // reference is formed.
        unsafe { self.as_ptr().wrapping_byte_add(off).cast::<T>().read() }
    }

    /// Write a plain field, named by [`field!`].
    #[inline(always)]
    fn set<T>(self, (off, _): (usize, fn(&Segment) -> &T), v: T) {
        // SAFETY: as `get`; a raw write of a plain field.
        unsafe { self.as_ptr().wrapping_byte_add(off).cast::<T>().write(v) }
    }

    /// A shared reference to a field other threads use atomically.
    #[inline(always)]
    fn shared<T>(self, (off, _): (usize, fn(&Segment) -> &T)) -> &'a T {
        // SAFETY: as `get`, the header live for `'a`; only `thread_id` and
        // `abandon` are passed, which are atomics and only ever shared.
        unsafe { &*self.as_ptr().wrapping_byte_add(off).cast::<T>() }
    }

    /// What the segment holds.
    #[inline(always)]
    pub fn kind(self) -> SegmentKind {
        self.get(field!(kind))
    }

    /// Reserved bytes (`total_size`).
    #[inline(always)]
    pub fn total_size(self) -> usize {
        self.get(field!(total_size))
    }

    /// `segment_slices`.
    #[inline(always)]
    pub fn segment_slices(self) -> usize {
        self.get(field!(segment_slices))
    }

    /// Where the memory came from.
    #[inline(always)]
    pub fn memid(self) -> MemId {
        self.get(field!(memid))
    }

    /// The slices that have a slot.
    #[inline(always)]
    pub fn slice_entries(self) -> usize {
        self.get(field!(slice_entries)) as usize
    }

    /// Live pages.
    #[inline(always)]
    pub fn used_pages(self) -> u32 {
        self.get(field!(used_pages))
    }

    /// See [`used_pages`](Self::used_pages).
    #[inline(always)]
    pub fn set_used_pages(self, n: u32) {
        self.set(field!(used_pages), n);
    }

    /// Live pages no heap owns.
    #[inline(always)]
    pub fn abandoned(self) -> u32 {
        self.get(field!(abandoned))
    }

    /// See [`abandoned`](Self::abandoned).
    #[inline(always)]
    pub fn set_abandoned(self, n: u32) {
        self.set(field!(abandoned), n);
    }

    /// The owning thread's id, 0 while abandoned.
    #[inline(always)]
    pub fn thread_id(self) -> &'a AtomicUsize {
        self.shared(field!(thread_id))
    }

    /// `mi_segment_is_abandoned`.
    #[inline(always)]
    pub fn is_abandoned(self) -> bool {
        self.thread_id().load(Ordering::Relaxed) == 0
    }

    /// The segment's state in the abandoned registry.
    #[inline(always)]
    pub fn abandon(self) -> &'a SegAbandon {
        self.shared(field!(abandon))
    }

    /// Every free span is known zero.
    #[inline(always)]
    pub fn free_is_zero(self) -> bool {
        self.get(field!(free_is_zero))
    }

    /// See [`free_is_zero`](Self::free_is_zero).
    #[inline(always)]
    pub fn set_free_is_zero(self, z: bool) {
        self.set(field!(free_is_zero), z);
    }

    /// Freed spans are purged.
    #[inline(always)]
    pub fn allow_purge(self) -> bool {
        self.get(field!(allow_purge))
    }

    /// The committed slices.
    #[inline(always)]
    pub fn commit_mask(self) -> CommitMask {
        self.get(field!(commit_mask))
    }

    /// See [`commit_mask`](Self::commit_mask).
    #[inline(always)]
    pub fn set_commit_mask(self, m: CommitMask) {
        self.set(field!(commit_mask), m);
    }

    /// The slices scheduled for a purge.
    #[inline(always)]
    pub fn purge_mask(self) -> CommitMask {
        self.get(field!(purge_mask))
    }

    /// See [`purge_mask`](Self::purge_mask).
    #[inline(always)]
    pub fn set_purge_mask(self, m: CommitMask) {
        self.set(field!(purge_mask), m);
    }

    /// When the scheduled purges are due; 0 for none.
    #[inline(always)]
    pub fn purge_expire(self) -> i64 {
        self.get(field!(purge_expire))
    }

    /// See [`purge_expire`](Self::purge_expire).
    #[inline(always)]
    pub fn set_purge_expire(self, t: i64) {
        self.set(field!(purge_expire), t);
    }

    /// Owned through a reclaim.
    #[inline(always)]
    pub fn was_reclaimed(self) -> bool {
        self.get(field!(was_reclaimed))
    }

    /// See [`was_reclaimed`](Self::was_reclaimed).
    #[inline(always)]
    pub fn set_was_reclaimed(self, r: bool) {
        self.set(field!(was_reclaimed), r);
    }

    /// Slot `idx`, in the segment's region.
    #[inline(always)]
    pub fn slot(self, idx: SlotIdx) -> PageRef<'a> {
        // Inside the header, past its base, so not null.
        let p = slot_at(self.as_ptr(), idx);
        PageRef::in_region(NonNull::new(p).unwrap_or(NonNull::dangling()))
    }

    /// The slot entry `at` of the owner table names, in the segment's
    /// region; see [`slice_owner`] for which entries are current.
    #[inline(always)]
    pub fn owner(self, at: impl Into<EntryIdx>) -> Option<PageRef<'a>> {
        // SAFETY: the segment is live (type invariant).
        let p = unsafe { slice_owner(self.as_ptr(), at) };
        NonNull::new(p).map(PageRef::in_region)
    }

    /// Point the owner-table entries `[from, to)` at `head`, a slot of this
    /// segment, or clear them with `None`. The range is clipped to the
    /// table.
    #[inline(always)]
    pub fn set_owners(self, from: usize, to: usize, head: Option<PageRef<'_>>) {
        const ENTRIES: usize = SLICES_PER_SEGMENT + 1;
        let head = head.map_or(core::ptr::null_mut(), PageRef::as_ptr);
        debug_assert!(
            head.is_null() || crate::segment::ptr_segment(head.cast()) == self.as_ptr(),
            "set_owners: a slot of another segment"
        );
        // SAFETY: the header is live and its owner table this thread's
        // (type invariant), and each entry written is below `ENTRIES`. A
        // raw write: no reference to the table is formed.
        unsafe {
            let tab = (&raw mut (*self.as_ptr()).page_off).cast::<OwnerEntry>();
            // One entry, the common call (a span's last slot, a free span's
            // first): one test and one store once inlined.
            if to == from.wrapping_add(1) {
                if from < ENTRIES {
                    tab.add(from).write(head);
                }
            } else {
                for at in from..to.min(ENTRIES) {
                    tab.add(at).write(head);
                }
            }
        }
    }

    /// Commit slices `[idx, idx + count)` (`_mi_os_commit`). False when the
    /// OS refuses, or for a range that is not the segment's.
    #[inline]
    pub fn commit_slices(self, idx: usize, count: usize) -> bool {
        if idx
            .checked_add(count)
            .is_none_or(|end| end > self.segment_slices())
        {
            return false;
        }
        let start = self
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(idx * SEGMENT_SLICE_SIZE);
        // SAFETY: the slices lie inside the segment's live reservation,
        // which the calling thread owns or holds (type invariant), and a
        // commit does not change what the range holds.
        let range =
            unsafe { crate::prim::Range::from_raw_parts(start, count * SEGMENT_SLICE_SIZE) };
        range.is_some_and(|r| crate::os::os_commit(r.span()).is_ok())
    }
}
