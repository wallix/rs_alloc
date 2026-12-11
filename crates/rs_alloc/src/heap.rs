//! The heap: per-bin page queues, the small-size direct table, the generic
//! (heartbeat) allocation path, and free (mirrors `heap.c` + the hot parts of
//! `alloc.c`/`page.c`). There is NO global lock: every thread owns its
//! own heap, `free` routes by the segment's owner id, and cross-thread frees go
//! through the loom-modeled 4-state protocol in `page.rs`.

use core::ptr::{self, NonNull};

use crate::page::{Delayed, DelayedList};
use crate::page_queue::{self, BIN_COUNT};
use crate::raw::live::Freeing;
use crate::raw::page::{DirectTable, PageQueue as Queue, PageRef, Region, Release};
use crate::raw::thread::{ThreadHeap, TlsHeap};
use crate::segment::{self, SegmentKind, SegmentRef, ptr_segment};
use crate::stats::{MI_STAT, stat_counter_increase, stat_increase};
use crate::types::{
    BIN_FULL, BIN_HUGE, MEDIUM_OBJ_SIZE_MAX, MI_GUARDED, PADDING_SIZE, SEGMENT_SLICE_SIZE,
    SMALL_SIZE_MAX, small_request, wsize_from_size,
};

/// Largest bin index actually reachable from a size (the rest are large pages).
pub const MAX_NORMAL_BIN: usize = bins_max();

/// Groups of eight in [`Heap::queues_live`]: one byte per page queue, read
/// back eight at a time as a `u64`. Sixteen groups, so a mark indexes with
/// `bin & 127` and carries no bounds check; the sweep reads only the groups
/// that hold normal bins.
const LIVE_WORDS: usize = 16;
const _: () = assert!(BIN_COUNT <= 8 * LIVE_WORDS);
const SWEEP_WORDS: usize = MAX_NORMAL_BIN / 8 + 1;

/// Group `w` of [`Heap::queues_live`] as one `u64`, byte `k` = bin `8w + k`.
#[inline(always)]
fn live_group(live: &[u8; 8 * LIVE_WORDS], w: usize) -> u64 {
    let mut g = [0u8; 8];
    g.copy_from_slice(&live[w * 8..w * 8 + 8]);
    u64::from_le_bytes(g)
}

/// The bytes of [`Heap::queues_live`] that a collect sweeps, as `u64` masks:
/// bins `1..=MAX_NORMAL_BIN`, the normal bins.
const NORMAL_BIN_BYTES: [u64; LIVE_WORDS] = {
    let mut m = [0u64; LIVE_WORDS];
    let mut b = 1;
    while b <= MAX_NORMAL_BIN {
        m[b / 8] |= 0xFFu64 << ((b % 8) * 8);
        b += 1;
    }
    m
};

const fn bins_max() -> usize {
    // const-eval of page_queue::bin(MEDIUM_OBJ_SIZE_MAX)
    let w = wsize_from_size(MEDIUM_OBJ_SIZE_MAX) - 1;
    let b = (usize::BITS - 1 - w.leading_zeros()) as usize;
    ((b << 2) + ((w >> (b - 2)) & 0x03)) - 3
}

pub use crate::raw::page::PageQueue;

/// The tests' work-parity counters.
#[derive(Clone, Copy, Default)]
pub struct Stats {
    /// Successful allocations.
    pub allocs: u64,
    /// Frees.
    pub frees: u64,
    /// Entries into the generic (slow) path; counted in debug builds only.
    pub generic: u64,
    /// Pages freshly carved.
    pub pages_fresh: u64,
    /// Normal segments reserved from the OS.
    pub segments: u64,
    /// Huge (dedicated-segment) allocations.
    pub huge_allocs: u64,
    /// Free-list extensions performed.
    pub extends: u64,
    /// Large (in-segment span) allocations.
    pub large_allocs: u64,
    /// Pages retired (span returned to the segment).
    pub pages_retired: u64,
    /// Empty segments returned to the OS.
    pub segments_freed: u64,
    /// Reallocs resolved in place (no move).
    pub realloc_in_place: u64,
    /// Reallocs that moved the block.
    pub realloc_moved: u64,
    /// Blocks processed off the delayed (cross-thread) list.
    pub delayed_frees: u64,
    /// Abandoned segments adopted from dead threads.
    pub reclaims: u64,
    /// Guarded objects handed out (secure/guarded builds).
    pub guarded: u64,
    /// Page-sized ranges purged (decommitted/reset) back to the OS.
    pub purges: u64,
}

impl Stats {
    /// Const-init zero stats.
    pub const fn new() -> Stats {
        Stats {
            allocs: 0,
            frees: 0,
            generic: 0,
            pages_fresh: 0,
            segments: 0,
            huge_allocs: 0,
            extends: 0,
            large_allocs: 0,
            pages_retired: 0,
            segments_freed: 0,
            realloc_in_place: 0,
            realloc_moved: 0,
            delayed_frees: 0,
            reclaims: 0,
            guarded: 0,
            purges: 0,
        }
    }
}

/// Immortal, permanently-empty delayed-free list: what `delayed` points at
/// in a heap that has no `HeapBox` yet, so the heartbeat reads the list
/// without a null test. The only heap left holding it is the immortal empty
/// heap, which owns no pages, so nothing can ever push here; every real heap
/// has `delayed` repointed at its own `HeapBox` during init before it is
/// reachable.
///
/// It is not a `HeapBox`: `xheap` doubles as the `HeapBox` address (see
/// `box_of_xheap`), and the empty heap never stores `delayed` into a page
/// because it never owns one.
static EMPTY_DELAYED: DelayedList = DelayedList::new();

/// `mi_collect_t`: what a collect does with the pages of a heap.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Collect {
    /// `MI_NORMAL`: free the empty pages, the full queue left out.
    Normal,
    /// `MI_FORCE`: every queue, and the scheduled purges are forced.
    Force,
    /// `MI_ABANDON`: every queue, and the pages with live blocks are
    /// abandoned.
    Abandon,
}

/// Generic-path trips per administrative tick (`_mi_malloc_generic`'s 100).
pub const GENERIC_TICK: usize = 100;

/// Owner-thread allocation state. See [`crate::init::create_heap`] for heap creation.
///
/// A `&mut Heap` is made only under the thread's token
/// ([`crate::raw::thread::Owner::heap`]), or by the thread-exit and
/// heap-delete paths of `init`, which own the box by their contracts: the
/// borrow is the owner thread's right to the heap, to the pages of its
/// queues and to the thread's `Tld`, so the methods need no owner-thread
/// contract of their own.
///
/// ```compile_fail,E0616
/// fn replace_direct(heap: &mut rs_alloc::capi::heap::Heap) {
///     heap.direct[0] = core::ptr::null_mut();
/// }
/// ```
///
/// ```compile_fail,E0616
/// fn unlink_thread(heap: &mut rs_alloc::capi::heap::Heap) {
///     heap.thread = core::ptr::null_mut();
/// }
/// ```
// Four flags, each an independent fact read on its own path.
#[allow(clippy::struct_excessive_bools)]
pub struct Heap {
    /// Page queues, indexed by bin; `pages[BIN_FULL]` parks full pages.
    pub(crate) pages: [PageQueue; BIN_COUNT],
    /// `direct[wsize] → page`: the small-malloc fast path (null → generic).
    pub(crate) direct: DirectTable,
    /// Address of this heap's [`DelayedList`] (inside the owning HeapBox);
    /// pages carry it in `xheap` so remote threads can nudge us. Null only
    /// during const bootstrap.
    pub(crate) delayed: *const DelayedList,
    /// Arena restriction: allocate segments only from this arena (−1 = any
    /// arena, then the OS — `mi_heap_new_in_arena`).
    pub(crate) arena_id: i32,
    /// Heap tag stamped on every page (visitor filtering; `mi_heap_new_ex`).
    pub(crate) tag: i32,
    /// `heap->random`: free-list keys, guarded sampling. Initialized when
    /// the heap box is written (`init::heap_init`).
    pub(crate) rng: crate::random::RandomCtx,
    /// Generic-path trips since the last administrative tick
    /// (`heap->generic_count`); one tick every [`GENERIC_TICK`].
    pub(crate) generic_count: usize,
    /// Trips since the last periodic collect (`heap->generic_collect_count`),
    /// counted in whole ticks.
    pub(crate) generic_collect_count: usize,
    /// The bins that may hold a kept empty page (`page_retired_min/max`);
    /// empty when `min > max`.
    pub(crate) page_retired_min: usize,
    /// See `page_retired_min`.
    pub(crate) page_retired_max: usize,
    /// `heap->guarded_sample_rate`: one eligible allocation in N is guarded
    /// (0 = none). Only read under `MI_GUARDED`.
    pub(crate) guarded_rate: usize,
    /// `heap->guarded_sample_count`: countdown to the next guarded object.
    /// 1 in [`Heap::new`], so that the empty heap, whose rate is 0, is never
    /// written (`mi_heap_malloc_use_guarded`).
    pub(crate) guarded_count: usize,
    /// `heap->guarded_size_min`.
    pub(crate) guarded_min: usize,
    /// `heap->guarded_size_max`.
    pub(crate) guarded_max: usize,
    /// Counters.
    pub(crate) stats: Stats,
    /// The thread-local data of the owning thread (`heap->tld`): the
    /// thread's segments ([`Heap::segs`]) and the statistics this heap
    /// counts into. Null in a heap that `init::heap_init` did not
    /// initialise.
    pub(crate) thread: *mut crate::init::Tld,
    /// The free in progress is of a block off the delayed list, whose
    /// statistics the freeing thread adjusted (`mi_free_block_local`'s
    /// `track_stats == false`).
    pub(crate) free_stats_adjusted: bool,
    /// Never take in an abandoned page. Set for a heap that can be DESTROYED
    /// (`mi_heap_new` with `allow_destroy`; `rs_alloc-api`'s
    /// `Heap::new_destroyable`), and it is what makes destroying one sound.
    /// `heap_destroy` frees every page the heap has. A reclaimed page is a
    /// dead thread's, or a deleted heap's, and it holds whatever of its
    /// blocks are still alive: handed to another thread, say, which is
    /// still using them. Such a heap reclaims no segment, and a reclaim of
    /// another heap gives it no page (`Tld::heap_by_tag`). Upstream calls
    /// this `no_reclaim` and sets it for the same reason, but its
    /// `_mi_heap_by_tag` can still give such a heap a page.
    ///
    /// Without it, a destroyable heap would adopt orphans like any other the
    /// first time it needed a span, and its teardown would unmap them under
    /// their owners (the `Allocator` conformance suite covers it: a
    /// destroyable heap and a block that outlives its thread).
    ///
    /// Last, so no other field moves.
    pub(crate) no_reclaim: bool,
    /// One byte per page queue, non-zero when the queue MAY hold a page; zero
    /// means the queue is empty. Set where a page enters an empty bin queue
    /// (a fresh page, an adopted page, a full page returning), cleared only
    /// by the collect sweep when it leaves a queue empty. The sweep visits
    /// the marked queues instead of all `MAX_NORMAL_BIN`. Indexed by
    /// `bin & 127`.
    pub(crate) queues_live: [u8; 8 * LIVE_WORDS],
}

/// The page-queue table every heap starts from, with each bin's block size
/// already filled in. A `const` item, so that it is evaluated at compile
/// time also where `Heap::new` is called at runtime.
/// The pages a heap handed over to another heap of its thread
/// ([`Heap::hand_over`]), out of every queue, for [`Heap::absorb`]; and the
/// delayed list remote frees of them may still be on. Made and consumed in
/// one entry, before the heap that handed them over is freed. Not `Copy`.
pub(crate) struct Absorbed {
    pages: [PageQueue; BIN_COUNT],
    delayed: *const DelayedList,
}

const EMPTY_QUEUES: [PageQueue; BIN_COUNT] = {
    let mut pages = [const { PageQueue::new(0) }; BIN_COUNT];
    let mut i = 1;
    while i <= MAX_NORMAL_BIN {
        pages[i].block_size = page_queue::bin_size(i);
        i += 1;
    }
    pages
};

#[cfg(feature = "__testing")]
impl Heap {
    /// See the field.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }
    /// See the field.
    pub fn pages(&self) -> &[PageQueue; BIN_COUNT] {
        &self.pages
    }
    /// See the field.
    pub fn rng_mut(&mut self) -> &mut crate::random::RandomCtx {
        &mut self.rng
    }
    /// See the field.
    pub fn guarded_count(&self) -> usize {
        self.guarded_count
    }
    /// See the field.
    pub fn delayed_ptr(&self) -> *const DelayedList {
        self.delayed
    }
}

impl Heap {
    /// Small-allocation pages indexed by word size, for inspection.
    pub fn direct(&self) -> &DirectTable {
        &self.direct
    }

    /// Const-init empty heap (static bootstrap: usable before any OS call).
    pub(crate) const fn new() -> Heap {
        Heap {
            pages: EMPTY_QUEUES,
            direct: DirectTable::EMPTY,
            delayed: &raw const EMPTY_DELAYED,
            arena_id: crate::arena::ARENA_ID_NONE,
            tag: 0,
            rng: crate::random::RandomCtx::new(),
            generic_count: 0,
            generic_collect_count: 0,
            page_retired_min: BIN_FULL,
            page_retired_max: 0,
            guarded_rate: 0,
            guarded_count: 1,
            guarded_min: 0,
            guarded_max: 0,
            stats: Stats::new(),
            thread: ptr::null_mut(),
            free_stats_adjusted: false,
            no_reclaim: false,
            queues_live: [0; 8 * LIVE_WORDS],
        }
    }

    /// `mi_heap_guarded_set_sample_rate`: guard 1-in-N eligible objects
    /// (0 disables; 1 guards every one). Only the first countdown is
    /// random, `seed % rate + 1` with the seed drawn from the heap's
    /// generator when 0; after a sample the countdown restarts at `rate`.
    /// A no-op without `MI_GUARDED`.
    pub fn guarded_set_sample_rate(&mut self, rate: usize, seed: usize) {
        if !MI_GUARDED {
            return;
        }
        self.guarded_rate = rate;
        self.guarded_count = rate;
        if rate > 1 {
            let seed = if seed == 0 { self.random_next() } else { seed };
            self.guarded_count = seed % rate + 1;
        }
    }

    /// The thread-local data of the owning thread (`heap->tld`).
    ///
    /// Aborts on a heap that is not in a heap box: only [`Heap::new`]'s
    /// template has no thread, and it allocates nothing.
    #[inline(always)]
    pub(crate) fn thread_data(&mut self) -> &mut crate::init::Tld {
        if self.thread.is_null() {
            crate::abort();
        }
        // SAFETY: `init::heap_init` points `thread` at the thread-local
        // data of the heap's thread, which outlives the thread's heaps. Only
        // that thread reaches it, through its heaps, and each borrow ends
        // with the statement that uses it, so no two are live at once.
        unsafe { &mut *self.thread }
    }

    /// The statistics of the owning thread (`heap->tld->stats`).
    #[inline(always)]
    pub(crate) fn tstats(&mut self) -> &mut crate::stats::MiStats {
        &mut self.thread_data().stats
    }

    /// The segments of the owning thread (`heap->tld->segments`): its span
    /// queues and segment counts, shared by every heap of the thread.
    #[inline(always)]
    pub(crate) fn segs(&mut self) -> &mut segment::SegmentsTld {
        &mut self.thread_data().segments
    }

    /// `mi_heap_reset_pages`, without the delayed list: no page is queued.
    pub(crate) fn reset_pages(&mut self) {
        self.pages = EMPTY_QUEUES;
        self.direct = DirectTable::EMPTY;
        self.queues_live = [0; 8 * LIVE_WORDS];
        self.page_retired_min = BIN_FULL;
        self.page_retired_max = 0;
    }

    /// `_mi_heap_random_next`.
    #[inline]
    pub(crate) fn random_next(&mut self) -> usize {
        self.rng.next_usize()
    }

    /// `mi_heap_guarded_set_size_bound`. A no-op without `MI_GUARDED`.
    pub fn guarded_set_size_bound(&mut self, min: usize, max: usize) {
        if !MI_GUARDED {
            return;
        }
        self.guarded_min = min;
        self.guarded_max = max.max(min);
    }

    /// `mi_heap_malloc_use_guarded`: count down, and on reaching zero guard
    /// this allocation if its size is in bounds, else retry on the next.
    /// Only called under `MI_GUARDED`. [`crate::alloc`] has the raw form for
    /// a heap that may be the empty one.
    #[inline(always)]
    pub(crate) fn malloc_use_guarded(&mut self, size: usize) -> bool {
        let count = self.guarded_count.wrapping_sub(1);
        if count != 0 {
            self.guarded_count = count;
            return false;
        }
        let rate = self.guarded_rate;
        if rate == 0 {
            return false;
        }
        if size >= self.guarded_min && size <= self.guarded_max {
            self.guarded_count = rate;
            true
        } else {
            self.guarded_count = 1;
            false
        }
    }

    /// `_mi_heap_malloc_zero`: allocate `size` bytes, zeroed when `zero`. A
    /// small size is served from its direct page
    /// (`mi_heap_malloc_small_zero`); a page without a free block, and any
    /// other size, go to [`Heap::malloc_generic`].
    #[inline]
    pub fn malloc_zero(&mut self, rel: Release<'_>, size: usize, zero: bool) -> *mut u8 {
        if size <= SMALL_SIZE_MAX {
            let size = small_request(size);
            if MI_GUARDED && self.malloc_use_guarded(size) {
                return self.malloc_guarded(rel, size, zero);
            }
            let padsize = size + PADDING_SIZE;
            // Never null: an empty slot holds the shared empty page
            // (`_mi_page_empty`), whose free list is null.
            let b = self
                .direct
                .view(rel.region(), wsize_from_size(padsize))
                .malloc_zero(padsize, zero);
            if !b.is_null() {
                self.stat_alloc_fast(size);
                return b;
            }
            return self.malloc_generic(rel, padsize, zero, 0);
        }
        if MI_GUARDED && self.malloc_use_guarded(size) {
            return self.malloc_guarded(rel, size, zero);
        }
        // The sum can wrap, which `find_page` detects.
        self.malloc_generic(rel, size.wrapping_add(PADDING_SIZE), zero, 0)
    }

    /// `mi_heap_malloc`.
    #[inline]
    pub fn malloc(&mut self, rel: Release<'_>, size: usize) -> *mut u8 {
        self.malloc_zero(rel, size, false)
    }

    /// `mi_heap_zalloc`.
    #[inline]
    pub fn zalloc(&mut self, rel: Release<'_>, size: usize) -> *mut u8 {
        self.malloc_zero(rel, size, true)
    }

    /// The front page of queue `bin`, in `region`.
    #[inline(always)]
    pub(crate) fn front<'a>(&mut self, region: Region<'a>, bin: usize) -> Option<PageRef<'a>> {
        self.queue_at(bin).front(region)
    }

    /// `mi_segment_huge_page_alloc` and the heap's bookkeeping for the new
    /// segment. Out of line: the segment's `Result` comes back through a
    /// stack slot that would otherwise be part of every caller's frame.
    #[inline(never)]
    pub(crate) fn huge_page_from_segment<'a>(
        &mut self,
        region: Region<'a>,
        bsize: usize,
        page_alignment: usize,
    ) -> Option<PageRef<'a>> {
        let arena_id = self.arena_id;
        let p =
            segment::segment_huge_page_alloc(region, bsize, page_alignment, arena_id, self.segs())
                .ok()?;
        self.stats.segments += 1;
        self.stat_segment_alloc();
        Some(p)
    }

    /// `mi_segments_page_alloc`: a span of `slices` slices from the free
    /// spans of the thread's segments, best fit first; failing that from an
    /// abandoned segment, and failing that from a new segment
    /// (`mi_segment_reclaim_or_alloc`). Returns (span start, span-is-zero).
    /// `None` when out of memory, and when a reclaim queued a page of
    /// `block_size` with a free block: the caller's search then finds it.
    pub(crate) fn segments_page_alloc<'a>(
        &mut self,
        region: Region<'a>,
        slices: usize,
        block_size: usize,
    ) -> Option<(PageRef<'a>, bool)> {
        let arena_id = self.arena_id;
        let mut p = segment::segments_page_find_and_allocate(region, slices, arena_id, self.segs());
        if p.is_none() {
            match self.segment_try_reclaim(slices, block_size) {
                crate::abandon::Reclaimed::RightPage => return None,
                crate::abandon::Reclaimed::Segment => {
                    p = segment::segments_page_find_and_allocate(
                        region,
                        slices,
                        arena_id,
                        self.segs(),
                    );
                }
                crate::abandon::Reclaimed::None => {
                    let seg = segment::segment_alloc(region, arena_id, self.segs()).ok()?;
                    self.stats.segments += 1;
                    self.stat_segment_alloc();
                    p = segment::segments_page_find_and_allocate(
                        region,
                        slices,
                        arena_id,
                        self.segs(),
                    );
                    // Best fit can take an older span instead, one whose
                    // commit was refused a moment ago, and leave the new
                    // segment without a page. Only a page clear frees a
                    // segment and only a live page abandons one, so nothing
                    // would release it, not even the thread's exit: release
                    // it now (`p`, if any, is of another segment). Upstream
                    // keeps it.
                    if seg.release_if_unused(self.segs()) {
                        self.stats.segments_freed += 1;
                        self.stat_segment_free();
                    }
                }
            }
        }
        self.take_purges();
        // `None`: the commit of the span was refused.
        let p = p?;
        // Perform delayed purges.
        self.stats.purges += segment::segment_try_purge(p.segment(), false) as u64;
        Some((p, p.free_is_zero()))
    }

    /// Fold the purges counted in the thread's segments into this heap's
    /// counters.
    #[inline]
    pub(crate) fn take_purges(&mut self) {
        let n = core::mem::take(&mut self.segs().purges);
        self.stats.purges += n;
    }

    /// [`delayed_free_partial`](Self::delayed_free_partial) on the list
    /// `dl`: this heap's own, or that of a heap whose pages this heap has
    /// taken over (`mi_heap_absorb`).
    ///
    /// # Safety
    /// `dl` is a live delayed list whose blocks are dead blocks of pages
    /// this heap owns.
    pub(crate) unsafe fn delayed_free_from(
        &mut self,
        mut rel: Release<'_>,
        dl: *const DelayedList,
    ) -> bool {
        // A single-context build can never receive one: the list is fed only
        // by `RemoteFree::publish`, which only a DIFFERENT thread reaches.
        if crate::ONE_THREAD {
            return true;
        }
        // SAFETY: per contract; `dl` is live, and each block it hands out
        // is a dead block of a page this heap owns, off the list: freed
        // here once, so its bytes are this thread's, and the table names its
        // page, which is not null.
        unsafe {
            (*dl).drain(|block| {
                // `_mi_free_delayed_block`: given back, with nothing done,
                // while another thread still holds the page in
                // `DelayedFreeing`; the block then waits on the list.
                let p = block.as_ptr().cast::<u8>();
                let page =
                    PageRef::new(segment::segment_page_of(ptr_segment(p), p)).unwrap_unchecked();
                // Clear the no-delayed flag so delayed freeing is used again
                // for this page, before collecting: otherwise blocks could
                // sit on the page's thread-free list with none on the heap's
                // delayed list, and the page might never be freed.
                if !page
                    .xthread_free()
                    .try_use_delayed_free(Delayed::UseDelayedFree, false)
                {
                    return Err(block);
                }
                // Collect the other frees from other threads, for an
                // up-to-date `used`.
                page.lists().collect(false);
                // The freeing thread adjusted the statistics.
                self.free_stats_adjusted = true;
                let p = block.into_raw().cast::<u8>();
                crate::free::canary_restore(&mut crate::page::BlockBytes::of(page.as_ptr(), p));
                self.free_block_local(rel.reborrow(), Freeing::new(page, p));
                self.free_stats_adjusted = false;
                #[cfg(debug_assertions)]
                {
                    self.stats.delayed_frees += 1;
                }
                Ok(())
            })
        }
    }

    /// `mi_heap_collect`: drain delayed frees and collect every queued page,
    /// retiring the empties.
    ///
    /// Orphans are reclaimed only by a forced collect of the main thread's
    /// backing heap (`force_main` in `mi_heap_collect_ex`): upstream never
    /// reclaims on collect otherwise and leaves abandoned segments to threads
    /// that need storage.
    pub fn collect(&mut self, rel: Release<'_>, force: bool) {
        let force_main = force && crate::init::is_main_backing(self);
        self.collect_ex(
            rel,
            if force {
                Collect::Force
            } else {
                Collect::Normal
            },
        );
        if force_main {
            // `_mi_thread_data_collect`, at the end of the program.
            crate::init::thread_data_collect();
        }
        // `mi_heap_collect_ex`: `_mi_stats_merge_thread` unless abandoning.
        crate::stats::stats_merge_from(self.tstats());
    }

    /// `_mi_heap_collect_abandon`: free the pages that are empty and abandon
    /// the others, with their segments once no heap of the thread has a page
    /// in them. The heap's queues are empty afterwards.
    pub(crate) fn collect_abandon(&mut self, rel: Release<'_>) {
        self.collect_ex(rel, Collect::Abandon);
    }

    /// The queue of `bin`, a page's own bin, which is never past `BIN_FULL`.
    ///
    /// Checked into an abort, not a bounds-check panic: an `Allocator` method
    /// must not unwind (`tools/no-unwind-scan.sh`), and a bin out of range is
    /// a corrupted page, which the allocator aborts on everywhere else.
    #[inline(always)]
    pub(crate) fn queue_at(&mut self, bin: usize) -> &mut PageQueue {
        if bin > BIN_FULL {
            crate::abort();
        }
        &mut self.pages[bin]
    }

    /// Record that bin queue `bin` may now hold a page (see `queues_live`).
    #[inline(always)]
    pub(crate) fn mark_queue_live(&mut self, bin: usize) {
        self.queues_live[bin & (8 * LIVE_WORDS - 1)] = 1;
    }

    /// `mi_heap_collect_ex`, without the statistics merge and the thread
    /// data collect of [`Heap::collect`].
    fn collect_ex(&mut self, mut rel: Release<'_>, collect: Collect) {
        let force = collect != Collect::Normal;
        // The main thread's forced collect reclaims every abandoned segment
        // first, so the sweep below frees their dead pages in the same pass.
        // Not a destroyable heap (`Heap::no_reclaim`).
        if collect == Collect::Force && crate::init::is_main_backing(self) {
            self.abandoned_reclaim_all();
        }
        if collect == Collect::Abandon {
            // No more delayed frees to this heap: this waits out every
            // `DelayedFreeing` in progress.
            self.visit_pages(rel.region(), |p| {
                p.xthread_free()
                    .use_delayed_free(Delayed::NeverDelayedFree, false);
            });
            // After this nothing refers to the pages through the delayed
            // list.
            self.delayed_free_all(rel.reborrow());
        } else {
            self.delayed_free_partial(rel.reborrow());
        }
        self.collect_retired(rel.reborrow(), force);
        // `mi_heap_page_collect`: collect the frees of `p`; under a forced
        // collect run its segment's scheduled purges (`_mi_segment_collect`);
        // free the page when it is empty, and abandon it otherwise when the
        // heap is abandoned. An all-free page is freed whether or not it is
        // its bin's only one: the keep-one-page-per-bin reuse is
        // `_mi_page_retire`'s policy, on the free path. The sweep takes the
        // pages to free or abandon out of their queues; they are freed and
        // abandoned after it, in sweep order, once no view of a queue is
        // live.
        let mut freed = Queue::new(0);
        let mut abandoned = Queue::new(0);
        let mut page_collect = |h: &mut Heap, p: PageRef<'_>| {
            p.lists().collect(collect != Collect::Normal);
            if collect == Collect::Force {
                h.stats.purges += segment::segment_try_purge(p.segment(), true) as u64;
            }
            if p.lists().all_free() {
                freed.push_back(h.unlink(p));
            } else if collect == Collect::Abandon {
                abandoned.push_back(h.unlink(p));
            }
        };
        // Only the queues `queues_live` marks, in ascending bin order; every
        // other queue is empty by that field's invariant.
        #[cfg(debug_assertions)]
        for b in 1..=MAX_NORMAL_BIN {
            debug_assert!(
                self.queues_live[b] != 0 || self.pages[b].first().is_null(),
                "bin {b} holds a page but is not marked live"
            );
        }
        let region = rel.region();
        let mut w = 0;
        while w < SWEEP_WORDS {
            let mut live = live_group(&self.queues_live, w) & NORMAL_BIN_BYTES[w];
            while live != 0 {
                let k = (live.trailing_zeros() / 8) as usize;
                live &= !(0xFFu64 << (k * 8));
                let bin = w * 8 + k;
                let mut p = self.front(region, bin);
                while let Some(pg) = p {
                    p = pg.next();
                    page_collect(self, pg);
                }
                if self.queue_at(bin).first().is_null() {
                    self.queues_live[bin] = 0;
                }
            }
            w += 1;
        }
        // The large and huge pages, and, unless the collect is a normal one,
        // the full pages (`mi_heap_visit_pages`' `include_full`).
        for bin in [BIN_HUGE, BIN_FULL] {
            if bin == BIN_FULL && !force {
                continue;
            }
            let mut p = self.front(region, bin);
            while let Some(pg) = p {
                p = pg.next();
                page_collect(self, pg);
            }
        }
        while let Some(u) = freed.pop_front() {
            let _ = self.retire_span(rel.reborrow(), u); // terminal: `u` is consumed
        }
        while let Some(u) = abandoned.pop_front() {
            self.tstats().pages_abandoned.increase(1);
            if let Some(held) = segment::segment_page_abandon(rel.reborrow(), u, self.segs()) {
                self.segment_abandoned(held);
            }
        }
        // `_mi_abandoned_collect`: free the abandoned segments that are empty
        // by now and run the others' due purges; forced only by a forced
        // collect, not on abandonment.
        self.abandoned_collect(collect == Collect::Force);
        // `_mi_arenas_collect`: the blocks returned to the arenas (emptied
        // segments, freed huge blocks).
        if crate::OS_PAGES {
            crate::arena::arenas_collect(collect == Collect::Force);
        }
    }

    /// The first page of the heap's queues, the full one included, for
    /// which `f` holds, in `region`.
    pub fn find_queued<'a>(
        &mut self,
        region: Region<'a>,
        mut f: impl FnMut(PageRef<'a>) -> bool,
    ) -> Option<PageRef<'a>> {
        for bin in 0..=BIN_FULL {
            let mut p = self.front(region, bin);
            while let Some(pg) = p {
                if f(pg) {
                    return Some(pg);
                }
                p = pg.next();
            }
        }
        None
    }

    /// Call `f` on every page of the heap's queues, the full queue included
    /// (`mi_heap_visit_pages`), in `region`.
    fn visit_pages(&mut self, region: Region<'_>, mut f: impl FnMut(PageRef<'_>)) {
        for bin in 0..=BIN_FULL {
            let mut p = self.front(region, bin);
            while let Some(pg) = p {
                f(pg);
                p = pg.next();
            }
        }
    }

    /// The tail of `mi_segment_abandon`: `held`, a segment of this thread
    /// whose live pages are all abandoned, is out of the thread's segments
    /// (`segment::segment_page_free`, `segment::segment_page_abandon`); count it and
    /// publish it in the thread's subprocess, where any thread may reclaim
    /// it at once.
    pub(crate) fn segment_abandoned(&mut self, held: crate::arena::Held) {
        self.take_purges();
        self.tstats().segments_abandoned.increase(1);
        self.tstats().segments.decrease(1);
        crate::arena::remark(held);
    }

    /// The first half of `mi_heap_absorb`: hand every page of this heap to
    /// `into`, another heap of the thread. Each page names `into` from now
    /// on (waiting out a `DelayedFreeing` in progress) and leaves this
    /// heap's queues for the returned [`Absorbed`], which [`Heap::absorb`]
    /// queues in `into`; this heap holds no page afterwards.
    ///
    /// `into` is shared: it is only named, and a shared heap cannot lend
    /// its thread's data ([`Heap::thread_data`]), which this heap may.
    pub(crate) fn hand_over(&mut self, mut rel: Release<'_>, into: &Heap) -> Absorbed {
        // Reduce the delayed frees first.
        self.delayed_free_partial(rel.reborrow());
        // `_mi_page_queue_append`: after this only `into` gets delayed frees
        // from these pages.
        self.visit_pages(rel.region(), |pg| {
            pg.rehome(Some(into), Delayed::UseDelayedFree, false);
        });
        let pages = core::mem::replace(&mut self.pages, EMPTY_QUEUES);
        self.reset_pages();
        Absorbed {
            pages,
            delayed: self.delayed,
        }
    }

    /// The second half of `mi_heap_absorb`: queue the pages another heap of
    /// the thread handed over ([`Heap::hand_over`]), and free here the
    /// blocks left on that heap's delayed list. Segment ownership does not
    /// change: both heaps are the thread's.
    pub(crate) fn absorb(&mut self, mut rel: Release<'_>, mut from: Absorbed) {
        for (bin, q) in from.pages.iter_mut().enumerate().take(BIN_FULL + 1) {
            if q.first().is_null() {
                continue;
            }
            let was_empty = self.queue_at(bin).first().is_null();
            self.queue_at(bin).append(q);
            if was_empty {
                self.queue_first_update(bin);
            }
            self.mark_queue_live(bin);
        }
        // The blocks pushed to the other heap's list before its pages moved:
        // their pages are this heap's now.
        // SAFETY: the list of the heap that handed the pages over, in its
        // live box (`Absorbed` does not outlive the entry, and the box is
        // freed after it), whose blocks are dead blocks of pages this heap
        // owns now.
        while !unsafe { self.delayed_free_from(rel.reborrow(), from.delayed) } {
            core::hint::spin_loop();
        }
    }

    /// `_mi_heap_destroy_pages`: free every page of the heap, its live
    /// blocks with it.
    ///
    /// # Safety
    /// Owner thread; no block of this heap is used afterwards.
    pub(crate) unsafe fn destroy_pages(&mut self, mut rel: Release<'_>) {
        for bin in 0..=BIN_FULL {
            while let Some(u) = self.pages[bin].pop_front() {
                let pg = u.get();
                // `_mi_heap_page_destroy`: no more delayed frees.
                pg.xthread_free()
                    .use_delayed_free(Delayed::NeverDelayedFree, false);
                // The frees of other threads, which `segment_page_clear`
                // must not find pending.
                pg.lists().collect(false);
                let bsize = pg.block_size();
                let inuse = pg.used() as usize;
                self.tstats().stat_page_destroy(bsize, inuse);
                // Pretend it is all free now: no block is used any more
                // (contract). The table is reset below.
                pg.set_used(0);
                let _ = self.retire_span(rel.reborrow(), u); // terminal: `u` is consumed
            }
        }
        // `mi_heap_reset_pages`.
        self.reset_pages();
        // Release: publishes nothing; no other thread reads this list now.
        // SAFETY: `delayed` is this heap's own list, or the immortal one.
        unsafe { (*self.delayed).forget() };
    }

    /// Work-parity counters, present only in debug builds, as upstream's
    /// `MI_STAT` is 2 at `MI_DEBUG` > 0 and 0 otherwise.
    #[inline(always)]
    pub(crate) fn stat_alloc(&mut self, bsize: usize) {
        #[cfg(debug_assertions)]
        {
            self.stats.allocs += 1;
        }
        if MI_STAT > 0 {
            self.tstats().stat_malloc(bsize - PADDING_SIZE);
        }
    }

    /// [`stat_alloc`](Self::stat_alloc) on a fast path, which serves the
    /// request `size` from its own bin's page.
    #[inline(always)]
    pub(crate) fn stat_alloc_fast(&mut self, size: usize) {
        #[cfg(debug_assertions)]
        {
            self.stats.allocs += 1;
        }
        if MI_STAT > 0 {
            self.tstats().stat_malloc(
                page_queue::bin_size(page_queue::bin(size + PADDING_SIZE)) - PADDING_SIZE,
            );
            self.tstats().stat_requested(size);
        }
    }

    /// A page's free list was extended over `bytes` (`mi_page_extend_free`).
    #[inline(always)]
    pub(crate) fn stat_extended(&mut self, bytes: usize) {
        stat_counter_increase(&mut self.tstats().pages_extended, 1);
        stat_increase(&mut self.tstats().page_committed, bytes);
    }

    /// A search of a page queue looked at `count` pages
    /// (`mi_page_queue_find_free_ex`).
    #[inline(always)]
    pub(crate) fn stat_searched(&mut self, count: usize) {
        stat_counter_increase(&mut self.tstats().page_searches, count);
        stat_counter_increase(&mut self.tstats().page_searches_count, 1);
    }

    /// A segment was allocated (`mi_segment_alloc`).
    fn stat_segment_alloc(&mut self) {
        self.tstats().segments.increase(1);
        self.tstats()
            .page_committed
            .increase(segment::HEADER_SLICES * SEGMENT_SLICE_SIZE);
    }

    /// A segment was freed (`mi_segment_os_free`).
    pub(crate) fn stat_segment_free(&mut self) {
        self.tstats().segments.decrease(1);
    }

    // realloc/expand/usable_size live in `alloc`: they operate on
    // blocks that may be owned by OTHER threads, so they must not require
    // `&mut` on any particular heap.

    /// `mi_heap_visit_blocks` core: walk every page area of `heap`;
    /// optionally enumerate allocated blocks. The visitor returns false to
    /// stop; the return mirrors that.
    ///
    /// No borrow of the heap is live while the visitor runs, so a visitor
    /// may allocate, free and collect (it re-enters the heap, as upstream's
    /// does). Everything of a page is read before the visitor sees it, and
    /// the walk reads no page that the visitor may have released: when a
    /// page of the heap was freed meanwhile (`pages_retired`), the next
    /// page is looked up again in the queue, and the queue ends where it
    /// is gone. The blocks of a page are those live when its area is
    /// shown; one that the visitor frees before it is shown is shown
    /// freed.
    ///
    /// # Safety
    /// `heap` is a live heap of the calling thread, and no borrow of it is
    /// live.
    pub unsafe fn visit_blocks(
        heap: NonNull<Heap>,
        visit_blocks: bool,
        f: &mut dyn FnMut(&HeapArea, *mut u8, usize) -> bool,
    ) -> bool {
        for bin in 0..=BIN_FULL {
            // The queue's first page and the count of pages the heap has
            // freed.
            // SAFETY: a live heap of this thread (contract); the borrow ends
            // with the statement. Its queued pages are live pages of the
            // thread's segments, whose fields are reached through `PageRef`s
            // only, and none is read after the visitor may have released
            // it.
            let peek = || unsafe {
                let h = heap.as_ptr();
                (
                    PageRef::new((*h).pages[bin].first()),
                    (*h).stats.pages_retired,
                )
            };
            let mut p = peek().0;
            while let Some(pg) = p {
                let next = pg.next();
                let freed = peek().1;
                if !heap_area_visit_blocks(pg, visit_blocks, true, f) {
                    return false;
                }
                let (first, now) = peek();
                p = if now == freed {
                    next
                } else {
                    // The visitor released a page of the heap, `next`
                    // perhaps: it is read only if the queue still holds a
                    // page at its address.
                    let mut q = first;
                    while let Some(c) = q
                        && next.is_some_and(|n| n.as_ptr() != c.as_ptr())
                    {
                        q = c.next();
                    }
                    q.filter(|_| next.is_some())
                };
            }
        }
        true
    }

    /// `mi_unsafe_heap_page_is_under_utilized` for the block `b` (false for
    /// none). False as well for a block of another thread's segment, whose
    /// page is no heap's of this thread.
    pub fn page_is_under_utilized(
        &mut self,
        b: Option<&crate::raw::live::LiveBlock>,
        perc: usize,
    ) -> bool {
        let Some(pg) = b.and_then(|b| b.get().local_use()) else {
            return false;
        };

        if pg.used == pg.capacity || pg.capacity < pg.reserved {
            return false;
        }
        // The head of its queue serves allocations; skip it.
        if pg.front {
            return false;
        }
        if !ptr::eq(pg.heap, self.delayed) {
            return false;
        }
        if pg.capacity == 0 {
            return false;
        }
        if perc >= 100 {
            return true;
        }
        perc >= 100 * pg.used as usize / pg.capacity as usize
    }
}

/// Area descriptor handed to block visitors (mirrors `mi_heap_area_t`).
pub struct HeapArea {
    /// Start of the page's block area.
    pub blocks: *mut u8,
    /// Bytes reserved for this area.
    pub reserved: usize,
    /// Bytes currently usable (committed; == reserved under eager commit).
    pub committed: usize,
    /// Allocated blocks in the area.
    pub used: usize,
    /// Block size.
    pub block_size: usize,
    /// Block size including padding/metadata (== block_size here).
    pub full_block_size: usize,
    /// The owning heap's tag at stamp time.
    pub heap_tag: i32,
}

/// Visit every live page of ONE segment, held by the caller so that no
/// thread reclaims and frees it (`abandoned_visit_blocks`); optionally each
/// allocated block. `tag_filter >= 0` skips pages with a different heap tag.
pub fn segment_visit_blocks(
    seg: SegmentRef<'_>,
    tag_filter: i32,
    visit_blocks: bool,
    f: &mut dyn FnMut(&HeapArea, *mut u8, usize) -> bool,
) -> bool {
    let end = seg.slice_entries();
    let mut idx = segment::HEADER_SLICES;
    while idx < end {
        let slot = seg.slot(segment::SlotIdx::new(idx));
        if slot.block_size() != 0
            && (tag_filter < 0 || slot.heap_tag() == tag_filter)
            && !heap_area_visit_blocks(slot, visit_blocks, false, f)
        {
            return false;
        }
        idx += slot.slice_count().max(1);
    }
    true
}

/// Visit the area of one live page; optionally each allocated block.
/// `owner` collects the page first, for an exact snapshot; a read-only walk
/// (an abandoned segment the caller holds) does not.
fn heap_area_visit_blocks(
    slot: PageRef<'_>,
    visit_blocks: bool,
    owner: bool,
    f: &mut dyn FnMut(&HeapArea, *mut u8, usize) -> bool,
) -> bool {
    let len = slot.slice_count().max(1);
    if owner {
        slot.lists().collect(true);
    }
    let bsize = slot.block_size();
    let area_ptr = slot.area();
    let area = HeapArea {
        blocks: area_ptr,
        // A huge page can be longer than the slices its segment has entries
        // for.
        reserved: (len * SEGMENT_SLICE_SIZE).max(bsize),
        committed: (len * SEGMENT_SLICE_SIZE).max(bsize),
        used: slot.used() as usize,
        block_size: bsize - PADDING_SIZE,
        full_block_size: bsize,
        heap_tag: slot.heap_tag(),
    };
    // Read before the visitor runs: it may free the page's blocks, and the
    // page with them.
    let cap = slot.capacity() as usize;
    // Free-mark bitmap over capacity blocks (≤ 8192 → 1 KiB stack).
    let mut freemap = [0u64; 128];
    let blocks = visit_blocks && slot.used() > 0;
    if blocks {
        // Links are decoded by the lists: they are ENCODED in secure builds.
        // The cross-thread chain is walked from one snapshot of its head;
        // its nodes are stable once pushed (never unlinked until a collect).
        slot.lists().mark_free(&mut freemap);
    }
    if !f(&area, ptr::null_mut(), 0) {
        return false;
    }
    if blocks {
        for i in 0..cap {
            if freemap[i / 64] & (1 << (i % 64)) == 0 {
                let block = area_ptr.wrapping_add(i * bsize);
                if !f(&area, block, bsize - PADDING_SIZE) {
                    return false;
                }
            }
        }
    }
    true
}

/// `mi_collect`: drain cross-thread frees and retire empty pages of the
/// calling thread's heap.
pub fn collect(force: bool) {
    if ThreadHeap::current().is_none() {
        return; // heapless thread: nothing to collect
    }
    // `mi_heap_collect_ex` calls the deferred-free hook first; here, before
    // any `&mut Heap` exists.
    crate::options::deferred_free(force);
    // The default heap after the hook, which may have ended the thread's
    // heaps (`mi_thread_done`) or changed the default.
    let Some(th) = ThreadHeap::current() else {
        return;
    };
    th.enter(|mut o, h| {
        let (h, rel) = o.heap_rel(h);
        h.collect(rel, force);
    });
}

/// `mi_heap_collect`.
pub fn heap_collect(th: ThreadHeap, force: bool) {
    // `mi_heap_collect_ex`: the deferred-free hook first, as in [`collect`].
    // `th` stays live across it: a heap handle's box survives the thread's
    // end (`init::heap_free`), and a `mi_heap_t*` is the C caller's word.
    crate::options::deferred_free(force);
    th.enter(|mut o, h| {
        let (h, rel) = o.heap_rel(h);
        h.collect(rel, force);
    });
}

/// Find the page of this heap containing `addr` and run `f` on it: a walk
/// of the heap's pages, as `mi_heap_check_owned` visits the heap's areas.
/// Only the address is compared until a page of the heap is found to hold
/// it. An entry of its own, under the token: the page is a view in the
/// entry's region, which `f` cannot keep.
fn with_owned_page<R>(
    th: ThreadHeap,
    addr: usize,
    f: impl for<'a> FnOnce(PageRef<'a>) -> R,
) -> Option<R> {
    th.enter(|mut o, h| {
        let (heap, rel) = o.heap_rel(h);
        let page = heap.find_queued(rel.region(), |pg| {
            let seg = pg.segment();
            let idx = addr.wrapping_sub(seg.as_ptr().addr()) / crate::types::SEGMENT_SLICE_SIZE;
            let end = seg.segment_slices() - segment::GUARD_SLICES;
            // The span of `pg`, not the owner table: an interior entry of a
            // free span can name a live page.
            let span = if seg.kind() == SegmentKind::Huge {
                segment::HEADER_SLICES..end
            } else {
                let first = segment::slice_index(seg.as_ptr(), pg.as_ptr()).get();
                first..first + pg.slice_count()
            };
            span.contains(&idx)
        });
        page.map(f)
    })
}

/// `mi_heap_contains_block`: whether the page holding `p` belongs to `th`.
/// Only the address of `p` is used.
pub fn heap_contains_block(th: ThreadHeap, p: *const u8) -> bool {
    with_owned_page(th, p.addr(), |_| ()).is_some()
}

/// `mi_heap_check_owned`: `p` is word-aligned and inside the carved blocks
/// (`[start, start + capacity * block_size)`) of a page of `th`. Only the
/// address of `p` is used.
pub fn heap_check_owned(th: ThreadHeap, p: *const u8) -> bool {
    if p.addr() & (size_of::<usize>() - 1) != 0 {
        return false;
    }
    with_owned_page(th, p.addr(), |pg| {
        p.addr().wrapping_sub(pg.area().addr()) < pg.capacity() as usize * pg.block_size()
    }) == Some(true)
}

/// `mi_check_owned`: [`heap_check_owned`] on the calling thread's default
/// heap.
pub fn check_owned(p: *const u8) -> bool {
    TlsHeap::current()
        .initialized()
        .is_some_and(|th| heap_check_owned(th, p))
}

#[cfg(test)]
mod direct_tests {
    use super::*;
    use crate::types::SMALL_WSIZE_MAX;

    /// Largest bin whose block size still fits the `direct[]` fast-path table:
    /// `queue_first_update` returns immediately for anything above it. Const-evaluated
    /// from the same `bin_size` the check itself uses, so the two cannot drift
    /// apart.
    const MAX_DIRECT_BIN: usize = {
        let mut b = 1;
        while b < MAX_NORMAL_BIN && page_queue::bin_size(b + 1) <= SMALL_SIZE_MAX {
            b += 1;
        }
        b
    };

    /// `mi_heap_queue_first_update`: a queue's front is the page of every
    /// word size that maps to its bin and of no other, at either minimal
    /// alignment. The full and huge queues publish nothing.
    #[test]
    fn a_queue_front_serves_the_word_sizes_of_its_bin() {
        // Never dereferenced: `queue_first_update` compares and stores pointers.
        let fake = |bin: usize| ptr::without_provenance_mut::<crate::page::Page>((bin + 1) << 12);
        let mut h = Box::new(Heap::new());
        for bin in (1..=MAX_DIRECT_BIN).chain([BIN_HUGE, BIN_FULL]) {
            if bin > MAX_DIRECT_BIN || page_queue::bin(page_queue::bin_size(bin)) == bin {
                h.pages[bin].set_first_unlinked(fake(bin));
                h.queue_first_update(bin);
            }
        }
        for (w, &page) in h.direct.iter().enumerate().take(SMALL_WSIZE_MAX + 1) {
            let bin = page_queue::bin(w * crate::types::INTPTR_SIZE);
            assert_eq!(page.as_ptr(), fake(bin), "word size {w}");
        }
        for bin in (1..=MAX_DIRECT_BIN).chain([BIN_HUGE, BIN_FULL]) {
            h.pages[bin].set_first_unlinked(ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod guarded_seed_tests {
    use super::*;

    fn samples(seed: usize, key: u8, size: usize) -> Vec<bool> {
        let mut h = Box::new(Heap::new());
        h.rng.chacha_init(&[key; 32], u64::from(key));
        h.guarded_set_size_bound(16, 1024);
        h.guarded_set_sample_rate(3, seed);
        (0..12).map(|_| h.malloc_use_guarded(size)).collect()
    }

    /// `mi_heap_guarded_set_sample_rate` and `mi_heap_malloc_use_guarded`:
    /// a nonzero seed fixes the first countdown at `seed % rate + 1`, every
    /// later one is `rate`, independent of the heap key.
    #[test]
    fn seeded_sampling_follows_upstream_countdown() {
        if !MI_GUARDED {
            return;
        }
        // 4 % 3 + 1 = 2: the second allocation, then every third.
        let want: Vec<bool> = (0..12).map(|i| i % 3 == 1).collect();
        assert_eq!(samples(4, 1, 64), want);
        assert_eq!(samples(4, 2, 64), want);
        // Out of bounds at zero rewinds to 1, so nothing is ever sampled.
        assert!(samples(4, 1, 8).iter().all(|&s| !s));
    }

    /// `mi_heap_guarded_set_size_bound` raises `max` to `min`.
    #[test]
    fn size_bound_keeps_min_at_most_max() {
        if !MI_GUARDED {
            return;
        }
        let mut h = Box::new(Heap::new());
        h.guarded_set_size_bound(100, 10);
        assert_eq!((h.guarded_min, h.guarded_max), (100, 100));
    }
}

#[cfg(test)]
mod foreign_page_tests {
    use super::*;
    use crate::raw::thread::ThreadHeap;
    use std::process::Command;

    const MARKER: &str = "RS_ALLOC_FOREIGN_PAGE_CHILD";

    /// A heap takes out of its queues only a page that is its own: a page
    /// in the middle of a queue of another heap of the thread has
    /// consistent links, which `PageQueue::remove` accepts, and would
    /// leave with a right to it in a heap it does not name. The abort
    /// kills the process, so the test re-runs itself as a child.
    // Miri cannot spawn the child.
    #[cfg_attr(miri, ignore)]
    #[test]
    fn unlinking_a_page_of_another_heap_aborts() {
        const NAME: &str = "heap::foreign_page_tests::unlinking_a_page_of_another_heap_aborts";
        if std::env::var_os(MARKER).is_some() {
            let a = crate::init::create_heap(0, true, 0);
            // SAFETY: `a` is a live heap of this thread.
            let ta = unsafe { ThreadHeap::from_raw(a) };
            // Fill at least three pages of `a`: they sit in its full queue
            // in order, the second between the other two.
            for _ in 0..4096 {
                assert!(!crate::alloc::heap_malloc(ta, 64).is_null());
            }
            ta.enter(|mut o, h| {
                let backing = o.backing(h);
                let (b, a, rel) = o.heap_and_peer(backing, h).unwrap();
                let mid = a.pages[BIN_FULL]
                    .front(rel.region())
                    .and_then(PageRef::next)
                    .unwrap();
                assert!(mid.in_full() && !mid.next_ptr().is_null());
                let _ = b.unlink(mid);
            });
            std::process::exit(97);
        }
        let exe = std::env::current_exe().expect("current_exe");
        let out = Command::new(exe)
            .env(MARKER, "1")
            .args(["--exact", NAME, "--test-threads=1"])
            .output()
            .expect("spawn child");
        assert!(!out.status.success(), "the foreign page was unlinked");
        assert_ne!(
            out.status.code(),
            Some(97),
            "unlink returned for a page of another heap"
        );
    }
}
