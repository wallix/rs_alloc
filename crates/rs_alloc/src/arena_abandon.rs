//! Abandoned pages of the v3 core (upstream `src/arena/arena-page.c`: the
//! heap's page maps in an arena, finding and claiming an abandoned page,
//! abandon, unown, re-abandon and unabandon).
//!
//! A page leaves its theap abandoned: when it is full (`page_to_full`),
//! when its thread is done, or when its theap is released. An abandoned
//! arena page with free blocks is *mapped*: its first slice's bit is set in
//! its heap's abandoned map of its bin ([`ArenaPages::pages_abandoned`]),
//! where an allocation of the heap finds and claims it
//! ([`try_find_abandoned`]). A full arena page, a singleton or an OS page
//! is not mapped (an OS page is linked in its heap's list of abandoned OS
//! pages instead): a free into it takes it over ([`Page::push_thread_free`]
//! finds the owned bit clear) and decides (`alloc::free_try_collect_mt`).
//!
//! Who touches an abandoned page: the thread that holds its owned bit. A
//! search clears the abandoned bit before it claims the page, and sets it
//! again when the claim fails; a free that took the page over waits for
//! that bit to be set before it clears it ([`page_unabandon`]), so a page
//! never leaves the map while a search still reads it.

use super::arena::{ARENA_BIN_COUNT, Arena, ArenaPages, arena_pages_alloc, forall_suitable_arenas};
use super::arena_page::{PageMemory, page_free_prim};
use super::memid::MemKind;
use super::page::{Page, bin};
use super::theap::{Heap, Theap, heap_main, page_theapx, theapx_stats, yield_now};

/// What a step on an owned abandoned page did (`free_try_collect_mt`).
#[must_use]
pub enum Step {
    /// Not taken: the caller still owns the page.
    Declined,
    /// Taken: the page is no longer the caller's; its memory if the step
    /// freed it.
    Done(Option<PageMemory>),
}

/// `mi_page_heap`, for the page's owner: the heap of a page.
pub fn page_heap(page: &Page) -> &'static Heap {
    // SAFETY: a page names its heap from its initialisation on (`page_init`,
    // or `heap::move_page` by its owner), and a heap outlives its pages:
    // `heap::heap_delete` frees a heap only once each of its pages is freed
    // or moved, waiting for the owners of the pages it could not claim. The
    // caller owns the page, so it is in the heap until the caller is done.
    unsafe { page.heap().as_ref() }.unwrap_or_else(heap_main)
}

/// The arena and first slice of an arena page.
pub fn page_arena(page: &Page) -> Option<(&'static Arena, usize)> {
    match page.memid().kind {
        MemKind::Arena {
            arena_idx,
            slice_index,
            ..
        } => page_heap(page)
            .subproc()
            .arena_from_index(arena_idx as usize)
            .map(|a| (a, slice_index as usize)),
        _ => None,
    }
}

/// `_mi_heap_ensure_arena_pages`: the heap's page maps of `arena`, made on
/// first use (the main heap's are the arena's own). `None` when out of
/// memory.
pub fn heap_ensure_arena_pages(heap: &Heap, arena: &'static Arena) -> Option<&'static ArenaPages> {
    if let Some(ap) = heap.arena_pages(arena) {
        return Some(ap);
    }
    let (_guard, slot) = heap.arena_pages_slot(arena)?;
    if let Some(ap) = heap.arena_pages(arena) {
        return Some(ap); // made meanwhile
    }
    let ap = arena_pages_alloc(arena)?;
    // Release: the maps are initialised before other threads see them
    // (`Heap::arena_pages`' acquire).
    slot.store(ap.as_ptr(), core::sync::atomic::Ordering::Release);
    heap.arena_pages(arena)
}

/// The page whose first slice is `slice_index` of `arena`.
///
/// # Safety
/// A page starts at that slice and lives for the returned borrow: its bit
/// is set in one of its heap's maps of the arena and the caller holds that
/// bit set or cleared for itself (a page is freed only once its bits are
/// set, then cleared by its freer).
unsafe fn page_at(arena: &Arena, slice_index: usize) -> Option<&'static Page> {
    // SAFETY: the caller's contract: the page map's entry is the live page.
    unsafe { arena.page_at_slice(slice_index).as_ref() }
}

/// `_mi_arenas_page_try_find_abandoned`: claim an abandoned page of the
/// heap of `theap` for blocks of `block_size`. The page is owned by the
/// caller, out of the maps, still abandoned, its thread-free list
/// collected.
pub fn try_find_abandoned(theap: &Theap, block_size: usize) -> Option<&'static Page> {
    let heap = theap.heap();
    let b = bin(block_size);
    if b >= ARENA_BIN_COUNT || heap.abandoned_count(b) == 0 {
        return None;
    }
    let tseq = theap.tseq();
    forall_suitable_arenas(
        heap.subproc(),
        heap.exclusive_arena(),
        tseq,
        true,
        |arena| {
            let ap = heap.arena_pages(arena)?;
            let map = ap.pages_abandoned.get(b)?;
            let slice_index = map.try_find_and_claim(tseq, |slice_index, keep| {
                // SAFETY: the abandoned bit of `slice_index` was set, and this
                // search cleared it: the page there is live until the bit is
                // set again (by `keep`), or until this thread, its new owner,
                // frees it.
                let Some(page) = (unsafe { page_at(arena, slice_index) }) else {
                    *keep = true;
                    return false;
                };
                // A free that took the page over waits for the bit to be set
                // again (`page_unabandon`), so keep it set on failure.
                *keep = !page.claim_ownership();
                !*keep
            })?;
            // SAFETY: as above: this thread owns the page now.
            let page = unsafe { page_at(arena, slice_index) }?;
            page.clear_abandoned_mapped();
            heap.abandoned_count_adjust(b, false);
            theap.stats().pages_abandoned.decrease(1, true);
            theap.stats().pages_reclaim_on_alloc.increase(1, true);
            page.free_collect(false);
            Some(page)
        },
    )
}

/// `_mi_abandoned_page_unown`: give up the ownership of an abandoned page,
/// or free it if it has no block in use (an unused singleton is never
/// found again; any page may lose its last blocks to frees meanwhile). The
/// page's memory if it was freed.
pub fn abandoned_page_unown(page: &'static Page) -> Option<PageMemory> {
    if page.is_huge() && page.all_free() {
        page_unabandon(page);
        return Some(page_free_abandoned(page));
    }
    loop {
        while !page.thread_free().is_null() {
            page.free_collect(false);
            if page.all_free() {
                page_unabandon(page);
                return Some(page_free_abandoned(page));
            }
        }
        // On failure a block came in: collect it.
        if page.try_unown_empty().is_ok() {
            return None;
        }
    }
}

/// `_mi_arenas_page_abandon`: the page's owner (which cleared its thread
/// id) makes it abandoned: mapped if it is an arena page with free blocks
/// of a bin with maps, else linked in its heap's OS list if it is an OS
/// page; then gives it up. The page's memory if that freed it.
pub fn page_abandon(page: &'static Page) -> Option<PageMemory> {
    let heap = page_heap(page);
    // Count what the page did so far where it was used.
    super::pages::page_update_stats(page);
    let (stats, local) = theapx_stats(page_theapx(page), heap);
    if !page.is_full()
        && let Some((arena, slice_index)) = page_arena(page)
    {
        let b = bin(page.block_size());
        if b < ARENA_BIN_COUNT
            && let Some(ap) = heap.arena_pages(arena)
            && let Some(map) = ap.pages_abandoned.get(b)
        {
            page.set_abandoned_mapped();
            map.ensure_init(arena.slice_count());
            map.set(slice_index);
            heap.abandoned_count_adjust(b, true);
            stats.pages_abandoned.increase(1, local);
            return abandoned_page_unown(page);
        }
    }
    if page_arena(page).is_none() {
        // The links are the page's `next`/`prev`, which only the holder of
        // this lock touches while the page is abandoned.
        let (_guard, list) = heap.os_abandoned();
        let first = os_list_first(list);
        page.set_prev(None);
        page.set_next(first);
        if let Some(f) = first {
            f.set_prev(Some(page));
        }
        list.store(
            core::ptr::from_ref(page).cast_mut(),
            core::sync::atomic::Ordering::Relaxed,
        );
        stats.pages_os_abandoned.increase(1, local);
    }
    stats.pages_abandoned.increase(1, local);
    abandoned_page_unown(page)
}

/// The first page of a heap's OS list (under its lock).
pub(crate) fn os_list_first(head: &core::sync::atomic::AtomicPtr<Page>) -> Option<&'static Page> {
    let p = head.load(core::sync::atomic::Ordering::Relaxed);
    // SAFETY: the list holds abandoned OS pages of the heap, each unlinked
    // under the lock (`page_unabandon`) before it is freed, and the caller
    // holds the lock.
    unsafe { p.as_ref() }
}

/// `_mi_arenas_page_try_reabandon_to_mapped`: a page, abandoned unmapped
/// and owned by the caller, that is no longer full and has maps, goes back
/// into the abandoned maps (when it does not qualify, the caller still
/// owns it).
pub fn try_reabandon_to_mapped(page: &'static Page) -> Step {
    if page.is_mostly_used() || page.is_abandoned_mapped() || page_arena(page).is_none() {
        return Step::Declined;
    }
    let (stats, local) = theapx_stats(page_theapx(page), page_heap(page));
    stats.pages_reabandon_full.increase(1, local);
    // Not abandoned afresh.
    stats.pages_abandoned.adjust_decrease(1, local);
    Step::Done(page_abandon(page))
}

/// `_mi_arenas_page_unabandon`: take an abandoned page its caller owns out
/// of its heap's abandoned map (waiting for a search that holds its bit),
/// or out of its heap's OS list.
pub fn page_unabandon(page: &'static Page) {
    let heap = page_heap(page);
    let (stats, local) = theapx_stats(page_theapx(page), heap);
    if page.is_abandoned_mapped() {
        let b = bin(page.block_size());
        if let Some((arena, slice_index)) = page_arena(page)
            && let Some(ap) = heap.arena_pages(arena)
            && let Some(map) = ap.pages_abandoned.get(b)
        {
            map.clear_once_set(slice_index, yield_now);
        }
        page.clear_abandoned_mapped();
        heap.abandoned_count_adjust(b, false);
    } else if page_arena(page).is_none() {
        let (_guard, list) = heap.os_abandoned();
        let (prev, next) = (page.prev(), page.next());
        if let Some(p) = prev {
            p.set_next(next);
        }
        if let Some(n) = next {
            n.set_prev(prev);
        }
        if os_list_first(list).is_some_and(|f| core::ptr::eq(f, page)) {
            list.store(
                next.map_or(core::ptr::null_mut(), |n| core::ptr::from_ref(n).cast_mut()),
                core::sync::atomic::Ordering::Relaxed,
            );
        }
        page.set_next(None);
        page.set_prev(None);
        stats.pages_os_abandoned.decrease(1, local);
    }
    stats.pages_abandoned.decrease(1, local);
}

/// `_mi_arenas_page_free` / `_mi_arenas_page_free_direct`: free a page the
/// caller owns, out of every abandoned registry, with no block in use.
pub fn page_free_abandoned(page: &'static Page) -> PageMemory {
    page.free_collect(false);
    super::pages::page_free_stats(page);
    page_free_prim(page)
}

// ---------------------------------------------------------------------------
// Moving or destroying a heap's pages (`arena-heap.c`)
// ---------------------------------------------------------------------------

/// `mi_heap_move_page`: move a page of `heap` that the caller claimed (it
/// is abandoned) to `target`, or free it (unused, or with no target: the
/// heap is destroyed and its blocks with it).
fn move_page(heap: &Heap, target: Option<&'static Heap>, page: &'static Page) {
    page.free_collect(true);
    page_unabandon(page);
    if page.used() == 0 {
        page_free_abandoned(page).release();
        return;
    }
    let Some(target) = target else {
        // Its guard pages go with the blocks.
        #[cfg(feature = "guarded")]
        super::sample::page_unguard_all(page);
        // The thread-free list first, while `used` still counts it.
        page.free_collect(false);
        page.used_reset();
        page_free_abandoned(page).release();
        return;
    };
    match page_arena(page) {
        Some((arena, slice_index)) => {
            if let Some(ap) = heap.arena_pages(arena) {
                ap.pages.clear(slice_index);
            }
            // The main heap's maps are the arena's own: never missing.
            let target = match heap_ensure_arena_pages(target, arena) {
                Some(ap) => {
                    ap.pages.set(slice_index);
                    target
                }
                None => {
                    let main = heap.subproc().heap_main();
                    if let Some(ap) = main.arena_pages(arena) {
                        ap.pages.set(slice_index);
                    }
                    main
                }
            };
            page.set_heap(target);
        }
        None => {
            heap.os_page_count_adjust(false);
            target.os_page_count_adjust(true);
            page.set_heap(target);
        }
    }
    if let Some(mem) = page_abandon(page) {
        mem.release();
    }
}

/// `mi_heap_move_pages`: move every page of `heap`, whose theaps are all
/// gone (so each page is abandoned), to `target`, or destroy them. A page a
/// concurrent free owns is retried in a next round, until the heap has no
/// page left and no free still reads it (`os_page_count`).
pub fn heap_move_pages(heap: &Heap, target: Option<&'static Heap>) {
    let subproc = heap.subproc();
    loop {
        let mut retry = false;
        for i in 0..subproc.arenas_get_count() {
            let Some(arena) = subproc.arena_from_index(i) else {
                continue;
            };
            let Some(ap) = heap.arena_pages(arena) else {
                continue;
            };
            ap.pages.forall_set(|slice_index, _| {
                // Clearing the bit holds off the page's free
                // (`page_free_prim` waits for it to be set again).
                if !ap.pages.clear(slice_index) {
                    return true; // freed meanwhile
                }
                // SAFETY: this thread cleared the page's bit in its heap's
                // map: the page cannot be freed until it is set again.
                let page = unsafe { page_at(arena, slice_index) };
                let claimed = page.is_some_and(Page::claim_ownership);
                ap.pages.set(slice_index);
                match page {
                    Some(page) if claimed => move_page(heap, target, page),
                    _ => retry = true,
                }
                true
            });
        }
        while let Some(page) = os_abandoned_try_claim(heap, &mut retry) {
            move_page(heap, target, page);
        }
        if heap.os_page_count() > 0 {
            retry = true; // a free of an unlinked OS page may read the heap
        }
        if !retry {
            return;
        }
        yield_now();
    }
}

/// `mi_heap_os_abandoned_page_try_claim`: claim the first page of the
/// heap's OS list that no free owns (`retry` set when one does).
fn os_abandoned_try_claim(heap: &Heap, retry: &mut bool) -> Option<&'static Page> {
    let (_guard, list) = heap.os_abandoned();
    let mut p = os_list_first(list);
    while let Some(page) = p {
        if page.claim_ownership() {
            return Some(page);
        }
        *retry = true;
        p = page.next();
    }
    None
}
