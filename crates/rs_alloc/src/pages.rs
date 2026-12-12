//! Page lifecycle and the generic allocation path of the v3 core (upstream
//! `src/alloc/page.c`: fresh, full, retire, collect; `src/alloc/alloc-generic.c`:
//! `mi_find_page`, `_mi_malloc_generic`).

#![forbid(unsafe_code)]

use super::alloc::finish_block;
use super::arena_abandon;
use super::arena_page::{self, PageMemory};
use super::page::bin;
use super::page::{
    BIN_FULL, BIN_HUGE, COUNT_ALLOCS, LARGE_MAX_OBJ_SIZE, MAX_ALLOC_SIZE, PADDING_SIZE, Page,
    SECURE_RANDOM_EXTEND, SECURE_REUSE_DELAY, SECURE_REUSE_DELAY_PAGES, SMALL_MAX_OBJ_SIZE,
    SMALL_SIZE_MAX,
};
#[cfg(feature = "guarded")]
use super::sample;
#[cfg(feature = "guarded")]
use super::theap::thread_init;
use super::theap::{
    PageQueue, Theap, page_theapx, theap_init_default, theap_merge_stats, theapx_stats,
};
use crate::prim::{ENOMEM, EOVERFLOW};
use crate::stats::{STATS, STATS_MERGE_THRESHOLD, churn, page_merge_stats};

/// `MI_RETIRE_CYCLES`.
const RETIRE_CYCLES: u8 = 32;
/// `MI_RETIRE_MAX_PAGES`.
const RETIRE_MAX_PAGES: usize = 3;
/// `MI_FULL_COLLECT_MAX_PAGES`.
const FULL_COLLECT_MAX_PAGES: usize = 8;
/// `page_max_candidates`, a v3-only option: its default.
const PAGE_MAX_CANDIDATES: isize = 4;
/// `MI_XCOLLECT_SCORE_INC`: a page revived by other threads' frees.
const XCOLLECT_SCORE_INC: usize = 8;

// ---------------------------------------------------------------------------
// Page statistics (`page.c`)
// ---------------------------------------------------------------------------

/// `_mi_page_stats_bin`: the bin a page is counted in.
pub fn page_stats_bin(page: &Page) -> usize {
    if page.is_huge() {
        BIN_HUGE
    } else {
        bin(page.block_size())
    }
}

/// `_mi_page_update_stats` (`mi_theap_page_update_stats`): count the
/// allocations and frees of a page the caller owns since the last update,
/// into the calling thread's theap of the page's heap, else into the heap,
/// and the allocations against that theap's sampling countdown. Without
/// [`STATS`] only the countdown, and the count is reset; nothing unless
/// [`COUNT_ALLOCS`].
pub fn page_update_stats(page: &Page) {
    if !COUNT_ALLOCS {
        return;
    }
    let theapx = page_theapx(page);
    let alloc_count = page.alloc_count();
    #[cfg(feature = "guarded")]
    if let Some(t) = theapx {
        theap_adjust_sample_countdown(t, page, alloc_count);
    }
    if !STATS {
        page.reset_alloc_count();
        return;
    }
    let used = page.used();
    // Upstream asserts `last_used + alloc_count >= used`.
    let free_count = (page.last_used() + alloc_count).saturating_sub(used);
    if alloc_count + free_count == 0 {
        return;
    }
    page.reset_alloc_count();
    let (stats, local) = theapx_stats(theapx, arena_abandon::page_heap(page));
    let bsize = page.usable_block_size();
    page_merge_stats(stats, local, bsize, bin(bsize), alloc_count, free_count);
    // Move the theap's statistics into the heap once churn passes the
    // threshold.
    if let Some(t) = theapx
        && churn(t.stats()) >= STATS_MERGE_THRESHOLD
    {
        theap_merge_stats(t);
    }
}

/// `_mi_page_update_sample_countdown`: count the blocks the page of the
/// caller handed out since the last time against its theap's sampling
/// countdown, and update the statistics before the count can overflow.
/// Nothing unless [`COUNT_ALLOCS`].
pub fn page_update_sample_countdown(page: &Page) {
    if !COUNT_ALLOCS {
        return;
    }
    let alloc_count = page.alloc_count();
    if alloc_count == 0 {
        return;
    }
    if alloc_count >= 0x8000 {
        // Takes the countdown's part too.
        page_update_stats(page);
    } else {
        page_take_sample_countdown(page, alloc_count);
    }
}

/// The sampling part of [`page_update_sample_countdown`]: count the
/// page's allocations against the calling thread's theap of its heap.
#[cfg(feature = "guarded")]
fn page_take_sample_countdown(page: &Page, alloc_count: usize) {
    if let Some(theap) = page_theapx(page) {
        theap_adjust_sample_countdown(theap, page, alloc_count);
        page.set_last_alloc();
    }
}

/// Without sampling: nothing.
#[cfg(not(feature = "guarded"))]
fn page_take_sample_countdown(_page: &Page, _alloc_count: usize) {}

/// The statistics part of `_mi_arenas_page_free_direct`: an unused page
/// the caller owns is freed.
pub fn page_free_stats(page: &Page) {
    let theapx = page_theapx(page);
    let (stats, local) = theapx_stats(theapx, arena_abandon::page_heap(page));
    if let Some(b) = stats.page_bins.get(page_stats_bin(page)) {
        b.decrease(1, local);
    }
    stats.pages.decrease(1, local);
    page_update_stats(page);
}

/// `_mi_page_extend_free`'s statistics: extend the page's free list and
/// count it into `theap`.
pub fn page_extend_free(theap: &Theap, page: &Page) {
    let capacity = page.capacity();
    if capacity >= page.reserved() {
        return;
    }
    page.extend_free(|| theap.random_next());
    let extend = page.capacity() - capacity;
    let stats = theap.stats();
    stats.pages_extended.increase(1, true);
    stats
        .page_committed
        .increase(extend.saturating_mul(page.block_size()), true);
}

// ---------------------------------------------------------------------------
// Fresh, full, free, retire (`page.c`)
// ---------------------------------------------------------------------------

/// `_mi_theap_page_reclaim`: take an abandoned page the caller owns (and
/// took out of the abandoned maps) into `theap`, at the end of its queue.
/// The page's memory if it was unused and so freed.
pub fn theap_page_reclaim(theap: &'static Theap, page: &'static Page) -> Option<PageMemory> {
    page.set_theap(theap);
    page.set_owner_thread(theap.thread_id());
    page.free_collect(false);
    let pq = theap.queue_of(page);
    theap.queue_push_at_end(pq, page);
    if page.all_free() {
        Some(page_free(theap, page, pq))
    } else {
        None
    }
}

/// `_mi_page_abandon`: give up a page of `theap` that still has blocks in
/// use (an unused one is freed): out of its queue, its thread id cleared
/// (its `theap` kept as where it came from), into its heap's abandoned
/// maps. The page's memory if that freed it.
pub fn page_abandon(theap: &Theap, page: &'static Page) -> Option<PageMemory> {
    page.free_collect(false);
    let pq = theap.queue_of(page);
    if page.all_free() {
        return Some(page_free(theap, page, pq));
    }
    theap.queue_remove(pq, page);
    page.set_owner_thread(super::page::THREAD_ID_ABANDONED);
    arena_abandon::page_abandon(page)
}

/// Whether `p` lies in the blocks of a page in `theap`'s queues: a walk of
/// the pages the calling thread owns through it, which no other thread
/// frees, so any address may be asked (abandoned pages are not looked at:
/// all of a pinned theap's pages but those its thread's teardown gave up).
pub fn theap_contains(theap: &Theap, p: *const u8) -> bool {
    (0..=BIN_FULL).any(|bin| {
        let mut page = theap.queue(bin).first();
        while let Some(pg) = page {
            if pg.contains(p) {
                return true;
            }
            page = pg.next();
        }
        false
    })
}

/// `_mi_theap_abandon_owned_pages`: free or abandon every page of `theap`
/// (its thread is done, or the theap is released).
pub fn theap_abandon_owned_pages(theap: &Theap) {
    for bin in 0..=BIN_FULL {
        let pq = theap.queue(bin);
        let mut page = pq.first();
        while let Some(p) = page {
            page = p.next();
            p.free_collect(true);
            let mem = if p.all_free() {
                Some(page_free(theap, p, pq))
            } else {
                page_abandon(theap, p)
            };
            if let Some(mem) = mem {
                mem.release();
            }
        }
    }
}

/// `_mi_page_fresh_alloc`: a page in `pq` with a free block: an abandoned
/// page of the heap (reclaimed), or a fresh one.
pub fn page_fresh_alloc(
    theap: &'static Theap,
    pq: &PageQueue,
    block_size: usize,
    page_alignment: usize,
) -> Option<&'static Page> {
    let page = loop {
        let page = arena_page::page_alloc(theap, block_size, page_alignment)?;
        if !page.is_abandoned() {
            theap.queue_push(pq, page);
            return Some(page);
        }
        // Reclaimed; an unused page is freed and the search goes on.
        match theap_page_reclaim(theap, page) {
            Some(mem) => mem.release(),
            None => break page,
        }
    };
    if SECURE_REUSE_DELAY != 0 && !page.immediate_available() && page.has_local_free() {
        page.free_collect(true);
    }
    if !page.immediate_available() {
        if !page.is_expandable() {
            return None;
        }
        page_extend_free(theap, page);
        if !page.immediate_available() {
            if let Some(mem) = page_abandon(theap, page) {
                mem.release();
            }
            return None;
        }
    }
    Some(page)
}

/// `_mi_page_fresh`.
fn page_fresh(theap: &'static Theap, pq: &PageQueue) -> Option<&'static Page> {
    page_fresh_alloc(theap, pq, pq.block_size(), 0)
}

/// `_mi_page_unfull`: back from the full queue to its bin.
pub fn page_unfull(theap: &Theap, page: &'static Page) {
    if !page.is_in_full() {
        return;
    }
    let pqfull = theap.queue(BIN_FULL);
    page.set_in_full(false);
    let pq = theap.queue_of(page);
    page.set_in_full(true);
    theap.queue_enqueue_from(pq, pqfull, page, true);
}

/// `_mi_page_to_full`: a page with no free block is abandoned (so that
/// other threads' frees revive it in the abandoned maps), or, where the
/// theap keeps its pages, moved to the full queue. The page's memory if
/// that freed it.
pub fn page_to_full(theap: &Theap, page: &'static Page, pq: &PageQueue) -> Option<PageMemory> {
    if theap.allow_page_abandon() {
        return page_abandon(theap, page);
    }
    if pq.is_huge() {
        page_update_stats(page);
        return None;
    }
    if page.is_in_full() {
        return None;
    }
    theap.queue_enqueue_from(theap.queue(BIN_FULL), pq, page, true);
    page.free_collect(false);
    // The collect does not visit full pages.
    page_update_stats(page);
    None
}

/// `mi_page_free_direct` / `_mi_page_free`: unlink an unused page and
/// hand out its memory, for the caller to release.
pub fn page_free(theap: &Theap, page: &'static Page, pq: &PageQueue) -> PageMemory {
    page.set_has_interior_pointers(false);
    theap.queue_remove(pq, page);
    page.set_theap(core::ptr::null());
    page.free_collect(false);
    page.check_free_lists();
    page_free_stats(page);
    arena_page::page_free_prim(page)
}

/// `_mi_page_retire`: an unused page stays a few cycles in its queue if it
/// is one of few there, else it is freed and its memory handed out.
pub fn page_retire(theap: &Theap, page: &'static Page) -> Option<PageMemory> {
    if page.retire_expire() != 0 {
        return None;
    }
    page.set_has_interior_pointers(false);
    let pq = theap.queue_of(page);
    let bsize = page.block_size();
    if pq.count() <= RETIRE_MAX_PAGES
        && !pq.is_special()
        && (pq.count() == 1 || bsize < SMALL_SIZE_MAX)
    {
        // With `STATS` only: a round trip on an emptied page retires it.
        if STATS {
            theap.stats().pages_retire.increase(1, true);
        }
        page.set_retire_expire(if bsize <= SMALL_MAX_OBJ_SIZE {
            RETIRE_CYCLES
        } else {
            RETIRE_CYCLES / 4
        });
        let (min, max) = theap.retired_range();
        theap.set_retired_range(min.min(pq.bin()), max.max(pq.bin()));
        return None;
    }
    Some(page_free(theap, page, pq))
}

/// `mi_theap_collect_special_pages`: free or unfull the pages of the full
/// (or huge) queue, a few unless `force`.
fn collect_special_pages(theap: &Theap, pq: &PageQueue, force: bool) {
    let mut page = pq.first();
    let mut budget = FULL_COLLECT_MAX_PAGES;
    let mut count = 0;
    while let Some(p) = page {
        if !(force || count < budget) {
            break;
        }
        let next = p.next();
        p.free_collect(false);
        if p.all_free() {
            budget += FULL_COLLECT_MAX_PAGES;
            page_free(theap, p, pq).release();
        } else if !p.is_mostly_used() {
            budget += FULL_COLLECT_MAX_PAGES;
            page_unfull(theap, p);
        }
        page = next;
        count += 1;
    }
    if let Some(p) = page {
        Theap::queue_rotate_to(pq, p);
    }
}

/// `_mi_theap_collect_huge_pages`: nothing where huge pages are abandoned
/// once full.
fn collect_huge_pages(theap: &Theap) {
    if theap.allow_page_abandon() {
        return;
    }
    collect_special_pages(theap, theap.queue(BIN_HUGE), false);
}

/// `_mi_theap_collect_retired`: free the retired pages whose time is up
/// (all with `force`), and collect the full queue.
pub fn collect_retired(theap: &Theap, force: bool) {
    let (mut min, mut max) = (BIN_FULL, 0);
    let (lo, hi) = theap.retired_range();
    for bin in lo..=hi.min(BIN_FULL) {
        let pq = theap.queue(bin);
        let mut page = pq.first();
        let mut i = 0;
        while let Some(p) = page {
            if i >= RETIRE_MAX_PAGES {
                break;
            }
            let next = p.next();
            if p.retire_expire() != 0 {
                if p.all_free() {
                    p.set_retire_expire(p.retire_expire() - 1);
                    if p.retire_expire() == 0 || force {
                        page_free(theap, p, pq).release();
                    } else {
                        min = min.min(bin);
                        max = max.max(bin);
                    }
                } else {
                    p.set_retire_expire(0);
                }
            }
            page = next;
            i += 1;
        }
    }
    theap.set_retired_range(min, max);
    if !theap.allow_page_abandon() {
        collect_special_pages(theap, theap.queue(BIN_FULL), force);
    }
}

/// `mi_theap_collect_ex`, the local part: call the deferred-free hook,
/// collect every page's local frees and free the unused pages (all
/// retired ones with `force`).
pub fn theap_collect(theap: &Theap, force: bool) {
    if !theap.is_initialized() {
        return;
    }
    crate::options::deferred_free(force);
    collect_retired(theap, force);
    for bin in 0..=BIN_FULL {
        let pq = theap.queue(bin);
        let mut page = pq.first();
        while let Some(p) = page {
            let next = p.next();
            p.free_collect(force);
            page_update_stats(p);
            if p.all_free() {
                page_free(theap, p, pq).release();
            }
            page = next;
        }
    }
    // The arenas are process-wide: their scheduled purges, all of them
    // when forced.
    super::arena::arenas_collect(theap.heap().subproc(), force, force, theap.tseq());
    // `stats_merge_on_collect` (a v3-only option): its default, on.
    theap_merge_stats(theap);
}

// ---------------------------------------------------------------------------
// Finding a page (`alloc-generic.c`)
// ---------------------------------------------------------------------------

/// `mi_page_queue_find_free_ex`: the best page of `pq` with a free block
/// (or room to extend), moving full pages to the full queue; a fresh page
/// when there is none.
fn queue_find_free_ex(
    theap: &'static Theap,
    pq: &PageQueue,
    first_try: bool,
) -> Option<&'static Page> {
    let mut candidate_limit: isize = 0;
    let mut page_full_retain = if pq.block_size() > SMALL_MAX_OBJ_SIZE {
        0
    } else {
        theap.page_full_retain()
    };
    if page_full_retain >= 0 {
        page_full_retain += (pq.xcollect_score() >> 5) as isize;
    }
    let mut candidate: Option<&'static Page> = None;
    // The first page whose freed blocks are delayed, used if there is no
    // other candidate.
    let mut delayed: Option<&'static Page> = None;
    let mut delayed_count = 0;
    let mut page = pq.first();
    let last = pq.last();
    let mut count = 0;
    while let Some(p) = page {
        let next = p.next();
        count += 1;
        candidate_limit -= 1;
        let mut immediate = p.immediate_available();
        if !immediate {
            let collected_xfree = p.free_collect(false);
            immediate = p.immediate_available();
            if collected_xfree && immediate {
                // Another thread's frees revived the page: keeping such
                // pages saves an abandon and reclaim.
                pq.xcollect_score_add(XCOLLECT_SCORE_INC);
            } else {
                pq.xcollect_score_dec();
            }
        }
        if SECURE_REUSE_DELAY != 0 && !immediate && p.has_local_free() && !p.is_expandable() {
            // Reuse is delayed: keep the page, at the back, as a fallback.
            delayed.get_or_insert(p);
            if candidate.is_none() {
                delayed_count += 1;
                if delayed_count >= SECURE_REUSE_DELAY_PAGES {
                    break;
                }
            }
            if !last.is_some_and(|l| core::ptr::eq(l, p))
                && !pq.last().is_some_and(|l| core::ptr::eq(l, p))
            {
                theap.queue_move_to_back(pq, p);
            }
        } else if !immediate && !p.is_expandable() {
            page_full_retain -= 1;
            if page_full_retain < 0 {
                if let Some(mem) = page_to_full(theap, p, pq) {
                    mem.release();
                }
            } else if !last.is_some_and(|l| core::ptr::eq(l, p))
                && !pq.last().is_some_and(|l| core::ptr::eq(l, p))
            {
                theap.queue_move_to_back(pq, p);
            }
        } else {
            match candidate {
                None => {
                    candidate = Some(p);
                    candidate_limit = PAGE_MAX_CANDIDATES;
                }
                Some(c) if c.all_free() => {
                    page_free(theap, c, pq).release();
                    candidate = Some(p);
                }
                Some(c) if p.used() >= c.used() && !p.is_mostly_used() => {
                    candidate = Some(p);
                }
                Some(_) => {}
            }
            if immediate || candidate_limit <= 0 {
                break;
            }
        }
        page = if last.is_some_and(|l| core::ptr::eq(l, p)) {
            None
        } else {
            next
        };
    }
    theap.stats().page_searches.increase(count, true);
    theap.stats().page_searches_count.increase(1, true);
    let mut page = candidate;
    if page.is_none()
        && let Some(d) = delayed
        && delayed_count >= SECURE_REUSE_DELAY_PAGES
    {
        // Too many delayed pages: reuse the first one anyway.
        d.local_free_to_free_now();
        page_update_sample_countdown(d);
        page = Some(d);
    }
    if let Some(p) = page
        && !p.immediate_available()
    {
        page_extend_free(theap, p);
        if !p.immediate_available() {
            page = None;
        }
    }
    match page {
        Some(p) => {
            theap.queue_move_to_front(pq, p);
            p.set_retire_expire(0);
            Some(p)
        }
        None => {
            collect_retired(theap, false);
            if first_try
                && !theap.allow_page_abandon()
                && pq.last().is_some_and(|l| l.immediate_available())
                && let Some(p) = queue_find_free_ex(theap, pq, false)
            {
                // A full page revived by other threads' frees.
                return Some(p);
            }
            let fresh = page_fresh(theap, pq);
            if fresh.is_none() && first_try {
                return queue_find_free_ex(theap, pq, false);
            }
            fresh
        }
    }
}

/// `mi_page_queue_find_free`: the first page if it has a free block, else
/// the search.
#[inline]
fn queue_find_free(theap: &'static Theap, pq: &PageQueue) -> Option<&'static Page> {
    if let Some(p) = pq.first()
        && p.free_quick_collect()
    {
        // `MI_SECURE_RANDOM_EXTEND`: extend half the time, once half the
        // page is in use (so that the working set stays small).
        if SECURE_RANDOM_EXTEND
            && p.is_expandable()
            && p.used() >= p.capacity() / 2
            && theap.random_next() & 1 == 1
        {
            page_extend_free(theap, p);
        }
        p.set_retire_expire(0);
        return Some(p);
    }
    queue_find_free_ex(theap, pq, true)
}

/// `mi_huge_page_alloc`: a singleton page in the huge queue.
fn huge_page_alloc(
    theap: &'static Theap,
    size: usize,
    page_alignment: usize,
) -> Option<&'static Page> {
    collect_huge_pages(theap);
    let block_size = crate::os::os_good_alloc_size(size);
    page_fresh_alloc(theap, theap.queue(BIN_HUGE), block_size, page_alignment)
}

/// `mi_find_page`.
fn find_page(theap: &'static Theap, size: usize, huge_alignment: usize) -> Option<&'static Page> {
    if size > MAX_ALLOC_SIZE {
        crate::options::error_message(EOVERFLOW, "allocation request is too large\n");
        return None;
    }
    let pq = theap.queue_for_size(if huge_alignment > 0 {
        LARGE_MAX_OBJ_SIZE + 1
    } else {
        size
    });
    if pq.is_huge() {
        huge_page_alloc(theap, size, huge_alignment)
    } else {
        queue_find_free(theap, pq)
    }
}

/// `mi_malloc_generic_admin`: the theap to allocate from (the thread's,
/// created on the first call; checked by its cookie), with the periodic
/// collect.
fn generic_admin(arg: &'static Theap) -> Option<&'static Theap> {
    let theap = if arg.is_initialized() && !arg.heap().is_deleted() {
        if !arg.handle_is_valid() {
            return None;
        }
        arg
    } else {
        theap_init_default(arg)?
    };
    if let Some(collect) = theap.generic_admin() {
        // After a fork, abandon the pages of threads the child does not
        // have (`fork.rs`).
        super::fork::fork_child_try_collect();
        // Theaps of heaps other threads deleted (not `arg`, which the
        // callers hold).
        super::theap::thread_reap_deleted(arg);
        if collect {
            theap_collect(theap, false);
        } else {
            crate::options::deferred_free(false);
            collect_retired(theap, false);
        }
    }
    Some(theap)
}

/// `_mi_malloc_generic`: a block of `size` bytes (aligned to
/// `huge_alignment` if non-zero, zeroed if `zero`) when the direct page had
/// none, with its page. `None` when out of memory (`ENOMEM` set).
#[cold]
#[inline(never)]
pub fn malloc_generic(
    theap: &'static Theap,
    size: usize,
    zero: bool,
    huge_alignment: usize,
) -> Option<(*mut u8, &'static Page)> {
    if theap.is_initialized()
        && theap.generic_count_inc()
        && huge_alignment == 0
        && size < SMALL_MAX_OBJ_SIZE
        && !theap.should_sample(size - PADDING_SIZE)
    {
        let pq = theap.queue_for_size(size);
        if let Some(page) = queue_find_free(theap, pq)
            && let Some(block) = page.pop_free()
        {
            return Some((finish_block(page, block, size, zero), page));
        }
    }
    let r = malloc_generic_fallback(theap, size, zero, huge_alignment);
    if r.is_none() {
        crate::prim::set_errno(ENOMEM);
    }
    r
}

/// `mi_malloc_generic_check_size`.
fn malloc_generic_check_size(size: usize) -> bool {
    if size > MAX_ALLOC_SIZE {
        crate::options::error_message(EOVERFLOW, "allocation request is too large\n");
        return false;
    }
    true
}

/// `mi_malloc_generic_fallback_ex`.
#[inline(never)]
fn malloc_generic_fallback(
    theap: &'static Theap,
    size: usize,
    zero: bool,
    huge_alignment: usize,
) -> Option<(*mut u8, &'static Page)> {
    let theap = generic_admin(theap)?;
    if !malloc_generic_check_size(size) {
        return None;
    }
    #[cfg(feature = "guarded")]
    if theap.should_sample(size - PADDING_SIZE) {
        return malloc_generic_sample(theap, size, zero, huge_alignment);
    }
    malloc_generic_from_page(theap, size, zero, huge_alignment)
}

/// `mi_malloc_generic_from_page`: allocate from a page of the size (found
/// or made), without sampling.
fn malloc_generic_from_page(
    theap: &'static Theap,
    size: usize,
    zero: bool,
    huge_alignment: usize,
) -> Option<(*mut u8, &'static Page)> {
    let mut page = find_page(theap, size, huge_alignment);
    if page.is_none() {
        // Out of memory: collect and try once more.
        theap_collect(theap, true);
        page = find_page(theap, size, huge_alignment);
    }
    let Some(page) = page else {
        crate::options::error_message(ENOMEM, "unable to allocate memory\n");
        return None;
    };
    let block = page.pop_free()?;
    // Finish the block while the page is still the thread's.
    let p = finish_block(page, block, size, zero);
    page_update_sample_countdown(page);
    if page.block_size() > SMALL_MAX_OBJ_SIZE
        && page.is_full()
        && let Some(mem) = page_to_full(theap, page, theap.queue_of(page))
    {
        mem.release();
    }
    Some((p, page))
}

/// `mi_malloc_generic_sample`: the countdown is reached: take a sample,
/// or allocate from a page when sampling is off.
#[cfg(feature = "guarded")]
#[cold]
#[inline(never)]
fn malloc_generic_sample(
    theap: &'static Theap,
    size: usize,
    zero: bool,
    huge_alignment: usize,
) -> Option<(*mut u8, &'static Page)> {
    let req_size = size - PADDING_SIZE;
    if huge_alignment == 0 && theap.sample_rate() != 0 {
        return sample::theap_malloc_sampled(theap, req_size, zero);
    }
    if theap.sample_rate() == 0 {
        theap.set_sample_countdown(sample::SAMPLE_COUNTDOWN_MAX);
    }
    malloc_generic_from_page(theap, size, zero, huge_alignment)
}

/// `_mi_malloc_generic_no_sample`: a block of `size` bytes (with padding)
/// that is no sample and is not counted against the countdown (the other
/// allocations counted meanwhile are).
#[cfg(feature = "guarded")]
pub fn malloc_generic_no_sample(
    theap: &'static Theap,
    size: usize,
    zero: bool,
) -> Option<(*mut u8, &'static Page)> {
    let theap = generic_admin(theap)?;
    if !malloc_generic_check_size(size) {
        return None;
    }
    let countdown = theap.sample_countdown();
    theap.set_sample_countdown(sample::SAMPLE_COUNTDOWN_MAX);
    let r = malloc_generic_from_page(theap, size, zero, 0);
    let counted = sample::SAMPLE_COUNTDOWN_MAX - theap.sample_countdown();
    // As counted by `theap_adjust_sample_countdown`.
    let own = r.map_or(0, |(_, page)| page.usable_block_size());
    let rate = theap.sample_rate();
    theap.set_sample_countdown(if rate != 0 && countdown > rate {
        rate
    } else {
        countdown
    });
    if counted > own {
        theap.sample_countdown_sub((counted - own) as u64);
    }
    r
}

// ---------------------------------------------------------------------------
// The sample countdown of a page (`page.c`, `MI_SAMPLE=1`)
// ---------------------------------------------------------------------------

/// `mi_theap_adjust_sample_countdown`: count the blocks `page` handed out
/// since the countdown last took them.
#[cfg(feature = "guarded")]
fn theap_adjust_sample_countdown(theap: &Theap, page: &Page, alloc_count: usize) {
    if theap.sample_rate() == 0 {
        return;
    }
    let last_alloc = page.last_alloc();
    if alloc_count <= last_alloc {
        return;
    }
    let requested = (alloc_count - last_alloc) as u64 * page.usable_block_size() as u64;
    theap.sample_countdown_sub(requested);
}

/// The theap of the calling thread for the slow paths: created if needed.
#[cfg(feature = "guarded")]
pub fn theap_get_or_init() -> Option<&'static Theap> {
    let t = super::theap::theap_default();
    if t.is_initialized() {
        Some(t)
    } else {
        thread_init()
    }
}
