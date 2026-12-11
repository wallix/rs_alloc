//! Reclaiming abandoned segments: the "Reclaim abandoned pages" part of
//! `segment.c` (`mi_segment_check_free`, `mi_segment_reclaim`,
//! `_mi_segment_attempt_reclaim`, `_mi_abandoned_reclaim_all`,
//! `mi_segment_try_reclaim`, `_mi_abandoned_collect`). The abandoned
//! segments themselves are found through `arena::FieldCursor`.
//!
//! A reclaimed segment becomes the calling thread's, and each of its live
//! pages goes to the thread's heap of the page's tag (`_mi_heap_by_tag`).
//! When the thread has no such heap the page goes to the reclaiming heap
//! with an `EFAULT` error, which the default handler turns into an abort in a
//! debug or `secure` build, as upstream.

#![forbid(unsafe_code)]

use crate::arena::{self, FieldCursor, Header, Held, Hold};
use crate::heap::Heap;
use crate::raw::live::Freeing;
use crate::raw::page::{Release, Unlinked};
use crate::raw::thread::ListedHeap;
use crate::segment::{self, SegmentKind, SlotIdx};
use core::sync::atomic::Ordering;

/// What [`Heap::segment_try_reclaim`] did.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reclaimed {
    /// No segment was reclaimed, or the one reclaimed was empty and freed.
    None,
    /// A segment with a free span of the length asked for.
    Segment,
    /// A segment with a page of the block size asked for, which has a free
    /// block and is now queued in the asking heap (`right_page_reclaimed`).
    RightPage,
}

/// `mi_segment_get_reclaim_tries`: `max_segment_reclaim` percent of the
/// abandoned segments, at least 8 (when there are more) and at most 1024.
fn segment_get_reclaim_tries(subproc_id: usize) -> usize {
    let perc = crate::options::option_get(21).clamp(0, 100) as usize; // max_segment_reclaim
    if perc == 0 {
        return 0;
    }
    let total = arena::subproc_from_id(subproc_id)
        .abandoned_count
        .load(Ordering::Relaxed);
    if total == 0 {
        return 0;
    }
    let relative = if total > 10000 {
        (total / 100) * perc
    } else {
        (total * perc) / 100
    };
    let max_tries = relative.clamp(1, 1024);
    if max_tries < 8 && total > 8 {
        8
    } else {
        max_tries
    }
}

impl Heap {
    /// `segment_count_is_within_target`.
    fn segment_count_is_within_target(&mut self) -> bool {
        let target = crate::options::option_get(35).clamp(0, 1024) as usize; // target_segments_per_thread
        target == 0 || self.segs().count < target
    }

    /// `mi_segment_check_free`: collect the cross-thread frees of the held
    /// segment's pages and free the pages that are empty now, then say
    /// whether a span of `slices_needed` or a page of `block_size` with room
    /// is there.
    ///
    /// The segment's `thread_id` is 0, so the page clear keeps the freed
    /// spans off the thread's queues. The walk follows the span partition,
    /// resumed from the span a coalesce returns.
    fn segment_check_free(
        &mut self,
        held: &mut Held,
        slices_needed: usize,
        block_size: usize,
    ) -> bool {
        let mut has_page = false;
        let end = held.seg().slice_entries();
        let mut idx = segment::HEADER_SLICES;
        while idx < end {
            let seg = held.seg();
            let slot = seg.slot(SlotIdx::new(idx));
            if slot.block_size() > 0 {
                slot.lists().collect(false);
                if slot.lists().all_free() {
                    let bsize = slot.block_size();
                    self.tstats()
                        .stat_page_free(bsize, slot.capacity() as usize * bsize);
                    self.tstats().pages_abandoned.decrease(1);
                    seg.set_abandoned(seg.abandoned().saturating_sub(1));
                    let Some(u) = Unlinked::take_abandoned(slot) else {
                        crate::abort();
                    };
                    idx = segment::page_clear(held, u, self.segs()).get();
                    let span = held.seg().slot(SlotIdx::new(idx));
                    if span.slice_count() >= slices_needed {
                        has_page = true;
                    }
                    idx += span.slice_count().max(1);
                    continue;
                } else if slot.block_size() == block_size && slot.used() < slot.reserved() {
                    has_page = true;
                }
            } else if slot.slice_count() >= slices_needed {
                has_page = true;
            }
            idx += slot.slice_count().max(1);
        }
        self.take_purges();
        has_page
    }

    /// `_mi_heap_by_tag` for a page being reclaimed: this heap (`None`) if
    /// it has `tag`, else the first heap of the thread with it. A
    /// destroyable heap (`Heap::no_reclaim`) is never one: destroying it
    /// would free the page's live blocks. With none, the page goes to this
    /// heap, or to the thread's backing heap when this one is destroyable,
    /// and the mismatch is reported as `EFAULT`.
    ///
    /// `report` is false for a page this thread abandoned itself
    /// ([`Heap::reclaim_abandoned_page`]): its blocks are freed, not reused
    /// by another thread, and no error is reported.
    fn reclaim_target(&mut self, tag: i32, report: bool) -> Option<ListedHeap> {
        if tag == self.tag && !self.no_reclaim {
            return None;
        }
        let tld = self.thread_data();
        if let Some(h) = tld.heap_by_tag(tag) {
            return Some(h);
        }
        let backing = tld.backing();
        if report {
            crate::options::error_message(
                crate::prim::EFAULT,
                "page cannot be reclaimed by a heap with the same tag (using another heap tag instead)\n",
            );
        }
        self.no_reclaim.then_some(backing)
    }

    /// Run `f` on `target`, this heap (`None`) or another heap of the
    /// thread, borrowed through this one.
    fn on_heap<R>(&mut self, target: Option<ListedHeap>, f: impl FnOnce(&mut Heap) -> R) -> R {
        match target {
            None => f(self),
            Some(h) => h.with(self, f),
        }
    }

    /// `mi_segment_reclaim`: take over the held segment. Each live page goes
    /// to the thread's heap of its tag, an empty one is freed, and the free
    /// spans join the thread's queues. Returns whether the segment is still
    /// live (it is freed when no page is left), and whether a page of
    /// `requested_block_size` with a free block went to this heap.
    fn segment_reclaim(&mut self, held: Held, requested_block_size: usize) -> (bool, bool) {
        self.stats.reclaims += 1;
        self.tstats().segments_abandoned.decrease(1);
        self.tstats().segments.increase(1);
        // The segment is this thread's from here and on no queue; the walk
        // follows the span partition, resumed from the span a coalesce
        // returns.
        let mut taken = held.take();
        let mut right_page = false;
        taken.seg().set_was_reclaimed(true);
        self.segs().reclaim_begin();
        let end = taken.seg().slice_entries();
        let mut idx = segment::HEADER_SLICES;
        while idx < end {
            let seg = taken.seg();
            let slot = seg.slot(SlotIdx::new(idx));
            let span = if slot.block_size() > 0 {
                self.tstats().pages_abandoned.decrease(1);
                seg.set_abandoned(seg.abandoned().saturating_sub(1));
                let target = self.reclaim_target(slot.heap_tag(), true);
                let (bsize, capacity) = (slot.block_size(), slot.capacity());
                match self.on_heap(target, |h| h.page_reclaim(slot)) {
                    Ok(()) => {
                        if target.is_none()
                            && slot.block_size() == requested_block_size
                            && slot.used() < slot.reserved()
                        {
                            right_page = true;
                        }
                        SlotIdx::new(idx)
                    }
                    Err(u) => {
                        self.tstats()
                            .stat_page_free(bsize, capacity as usize * bsize);
                        segment::page_clear(&mut taken, u, self.segs())
                    }
                }
            } else {
                segment::span_coalesce(&mut taken, SlotIdx::new(idx), self.segs())
            };
            idx = span.get() + taken.seg().slot(span).slice_count().max(1);
        }
        debug_assert_eq!(taken.seg().abandoned(), 0);
        self.take_purges();
        if taken.seg().used_pages() != 0 {
            segment::segment_is_valid(taken.seg(), "reclaim");
        }
        if segment::taken_free_if_empty(taken, self.segs()) {
            self.stats.segments_freed += 1;
            self.stat_segment_free();
            return (false, false);
        }
        (true, right_page)
    }

    /// Mark a held segment that is not reclaimed abandoned again, after its
    /// scheduled purges (`force`d, or those due).
    fn segment_remark(&mut self, held: Held, force: bool) {
        let seg = held.seg();
        if seg.kind() == SegmentKind::Normal {
            self.stats.purges += segment::segment_try_purge(seg, force) as u64;
        }
        arena::remark(held);
    }

    /// `mi_segment_try_reclaim`: look at up to `max_segment_reclaim` percent
    /// of the abandoned segments of this thread's subprocess. Empty ones are
    /// freed; the first suitable one with a span of `slices_needed` or a page
    /// of `block_size` with room is reclaimed, and the search ends; one seen
    /// more than three times is reclaimed if suitable.
    pub fn segment_try_reclaim(&mut self, slices_needed: usize, block_size: usize) -> Reclaimed {
        // A destroyable heap must not take in others' blocks (see
        // `Heap::no_reclaim`; upstream reclaims there, a defect at the pin).
        if crate::ONE_THREAD || self.no_reclaim {
            return Reclaimed::None;
        }
        let sp = self.segs().subproc;
        let mut max_tries = segment_get_reclaim_tries(sp);
        if max_tries == 0 {
            return Reclaimed::None;
        }
        let mut cursor = FieldCursor::new(Some((self.arena_id, self.random_next())), sp, false);
        while self.segment_count_is_within_target() && max_tries > 0 {
            max_tries -= 1;
            let Some(mut held) = cursor.next() else {
                break;
            };
            let visits = held.visit();
            let is_suitable = arena::arena_memid_is_suitable(held.memid(), self.arena_id);
            let has_page = self.segment_check_free(&mut held, slices_needed, block_size);
            if held.used_pages() == 0 {
                // Free it, so that its memory goes back to the arena.
                let _ = self.segment_reclaim(held, 0); // terminal: `held` is consumed
            } else if has_page && is_suitable {
                return match self.segment_reclaim(held, block_size) {
                    (_, true) => Reclaimed::RightPage,
                    (true, false) => Reclaimed::Segment,
                    (false, false) => Reclaimed::None,
                };
            } else if visits > 3 && is_suitable {
                // Bound the number of abandoned segments.
                let _ = self.segment_reclaim(held, 0); // terminal: `held` is consumed
            } else {
                // Not suitable: does not count as a try.
                max_tries += 1;
                self.segment_remark(held, false);
            }
        }
        Reclaimed::None
    }

    /// `_mi_abandoned_reclaim_all`: reclaim every abandoned segment of this
    /// thread's subprocess (the main thread's backing heap, on a forced
    /// collect).
    pub fn abandoned_reclaim_all(&mut self) {
        if crate::ONE_THREAD || self.no_reclaim {
            return;
        }
        let sp = self.segs().subproc;
        if arena::subproc_from_id(sp)
            .abandoned_count
            .load(Ordering::Relaxed)
            == 0
        {
            return;
        }
        let mut cursor = FieldCursor::new(Some((self.arena_id, self.random_next())), sp, true);
        while let Some(held) = cursor.next() {
            let _ = self.segment_reclaim(held, 0); // terminal: `held` is consumed
        }
    }

    /// `_mi_abandoned_collect`: free the abandoned segments that are empty
    /// by now and run the others' scheduled purges, `force`d on a forced
    /// collect. Up to 1024 segments, or all of them when forced.
    pub fn abandoned_collect(&mut self, force: bool) {
        if crate::ONE_THREAD {
            return;
        }
        let sp = self.segs().subproc;
        let count = arena::subproc_from_id(sp)
            .abandoned_count
            .load(Ordering::Relaxed);
        if count == 0 {
            return;
        }
        let mut max_tries = if force { count } else { 1024 };
        let mut cursor = FieldCursor::new(Some((self.arena_id, self.random_next())), sp, force);
        while max_tries > 0 {
            max_tries -= 1;
            let Some(mut held) = cursor.next() else {
                break;
            };
            let _ = self.segment_check_free(&mut held, 0, 0);
            if held.used_pages() == 0 {
                let _ = self.segment_reclaim(held, 0); // terminal: `held` is consumed
            } else {
                self.segment_remark(held, force);
            }
        }
    }

    /// `_mi_segment_attempt_reclaim`: reclaim the abandoned segment of
    /// `hdr`, a block of which this thread frees
    /// (`abandoned_reclaim_on_free`). True when it is now this thread's.
    pub fn segment_attempt_reclaim(&mut self, hdr: Header<'_>) -> bool {
        if hdr.thread_id() != 0
            || hdr.subproc_id() != self.segs().subproc
            || self.no_reclaim
            || !arena::arena_memid_is_suitable(hdr.memid(), self.arena_id)
        {
            return false;
        }
        let target = crate::options::option_get(35); // target_segments_per_thread
        if target > 0 && target as usize <= self.segs().count {
            return false;
        }
        // Not more than half the segments from frees, so that a thread that
        // only frees does not come to own too many; except outside the
        // arenas, where this is the only way back.
        if hdr.memid().is_arena() && self.segs().reclaim_count * 2 > self.segs().count {
            return false;
        }
        let Some(held) = arena::arena_segment_clear_abandoned(hdr) else {
            return false;
        };
        // The block being freed is live, so the segment stays.
        self.segment_reclaim(held, 0).0
    }

    /// The block of `f` is freed on this thread, which owns its segment,
    /// but its page was abandoned with its heap (`_mi_page_abandon`, a heap
    /// deleted while the thread runs; its `xheap` is null): give the page to
    /// the thread's heap of its tag first, or to this heap when there is
    /// none, and free the block on that heap (`Heap::free_block_local`).
    /// Upstream frees the block into the page's NULL heap.
    pub(crate) fn reclaim_abandoned_page(&mut self, rel: Release<'_>, f: Freeing) {
        let tag = {
            let pg = f.page(rel.region());
            let seg = pg.segment();
            seg.set_abandoned(seg.abandoned().saturating_sub(1));
            pg.heap_tag()
        };
        self.tstats().pages_abandoned.decrease(1);
        let target = self.reclaim_target(tag, false);
        self.on_heap(target, move |h| {
            // The block being freed is live, so the page is queued: an empty
            // one is a corrupted count.
            if h.page_reclaim(f.page(rel.region())).is_err() {
                crate::abort();
            }
            h.free_block_local(rel, f);
        });
    }
}

/// `abandoned_reclaim_on_free` is set.
#[inline]
pub fn reclaim_on_free() -> bool {
    crate::options::option_get(26) != 0 // abandoned_reclaim_on_free
}
