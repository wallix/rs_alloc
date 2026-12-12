//! Visitors of the v3 core: the blocks of a theap, of a heap and of a
//! heap's abandoned pages, and the heaps of a subprocess (upstream
//! `mi_theap_visit_blocks` and `_mi_theap_area_visit_blocks` of
//! `src/heap/theap.c`, `mi_heap_visit_blocks` and
//! `mi_heap_visit_abandoned_blocks` of `src/arena/arena-heap.c`,
//! `mi_subproc_visit_heaps` of `src/heap/subproc.c`).
//!
//! A visitor is called with each area (a page: [`HeapArea`]) and a null
//! block, then, if asked, with each block in use of the area; it returns
//! false to stop the visit. It may allocate and free, from any heap: a
//! block it frees is not visited afterwards, a block it allocates may or may
//! not be, and a page that changes hands meanwhile may be visited twice or
//! not at all. It may not end the calling thread's use of a heap: while a
//! visit runs on a thread, [`thread_done`](super::theap::thread_done), a
//! heap release, a theap delete and a heap delete or destroy are refused
//! there (`EINVAL`; upstream aborts on the first and allows the others for
//! heaps other than the visited one), as the visit holds the thread's
//! theaps and the subprocess's list of heaps. A refused delete leaves the
//! heap and its blocks as they were (`HeapHandle::from_raw` finds it
//! again).
//!
//! What a visit reaches is that of a page's holder, never less:
//! - the pages of the calling thread's theaps, which it owns;
//! - an abandoned page, whose ownership the visit claims for as long as it
//!   visits the page (frees meanwhile go to its thread-free list, and no
//!   thread reclaims it); one a concurrent free or search owns is skipped;
//! - the pages other threads own, only through [`heap_visit_blocks_all`],
//!   whose caller vouches that those threads leave the heap alone during
//!   the visit (upstream's contract for every visit).
//!
//! After each call of the visitor a page of the thread's theaps is checked
//! again before it is read: an arena page (whose metadata stays mapped)
//! through the page map, a page from the OS by finding it in its theap's
//! queues; then its owner, heap and block size. A walk of a queue goes on
//! only at a next page still live, so pages the visitor frees or moves may
//! end it early, as upstream. Visiting another thread's pages reads them as
//! they are: their thread-free blocks count as free and nothing is
//! collected.

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr;

use super::arena::{Arena, Subproc};
use super::arena_abandon::{
    abandoned_page_unown, os_list_first, page_free_abandoned, page_unabandon,
};
use super::arena_page::PageMemory;
use super::bitmap::Bitmap;
use super::geometry::SIZE_SIZE;
use super::memid::MemKind;
use super::page::{BIN_FULL, Block, FreeList, Page, SMALL_PAGE_SIZE};
use super::theap::{Heap, Theap, thread_id};
use crate::prim::EINVAL;

/// `mi_heap_area_t`: an area of blocks of one size (a page), as the C ABI
/// lays it out.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HeapArea {
    /// `blocks`: the start of the area's blocks.
    pub blocks: *mut c_void,
    /// `reserved`: bytes reserved for the area.
    pub reserved: usize,
    /// `committed`: bytes of the blocks initialised so far.
    pub committed: usize,
    /// `used`: blocks in use.
    pub used: usize,
    /// `block_size`: a block's usable bytes.
    pub block_size: usize,
    /// `full_block_size`: a block's bytes with its padding.
    pub full_block_size: usize,
    /// `reserved1`: null.
    pub reserved1: *mut c_void,
}

/// `mi_block_visit_fun`: called with the heap, the area, a block in use
/// (null for the area itself) and its usable size; false stops the visit.
pub type BlockVisitor<'a> = dyn FnMut(&Heap, &HeapArea, *mut u8, usize) -> bool + 'a;

rs_thread_local! {
    /// Visits under way on this thread.
    static VISITS: Cell<usize> = const { Cell::new(0) };
}

/// A visit under way on this thread, for as long as it lives.
struct VisitGuard;

impl VisitGuard {
    fn enter() -> Self {
        VISITS.with(|v| v.set(v.get() + 1));
        VisitGuard
    }
}

impl Drop for VisitGuard {
    fn drop(&mut self) {
        VISITS.with(|v| v.set(v.get().saturating_sub(1)));
    }
}

/// Whether a visit or the deferred-free hook runs on this thread, reported
/// as `EINVAL`: what ends the thread's use of a heap checks it, and does
/// nothing then. The visit, or the entry that fired the hook, goes on with
/// the theap that would be freed.
pub(crate) fn refuse_in_callback() -> bool {
    if VISITS.with(Cell::get) == 0 && !crate::options::in_deferred_free() {
        return false;
    }
    crate::options::error_message(
        EINVAL,
        "cannot end the use of a heap from within a visit or a deferred-free hook (a heap release, a theap delete, a heap delete or destroy, or the thread's end)\n",
    );
    true
}

/// `_mi_heap_area_init`.
fn heap_area_init(page: &Page) -> HeapArea {
    let bsize = page.block_size();
    HeapArea {
        blocks: page.page_start().cast(),
        reserved: page.reserved().saturating_mul(bsize),
        committed: page.capacity().saturating_mul(bsize),
        used: page.used(),
        block_size: page.usable_block_size(),
        full_block_size: bsize,
        reserved1: ptr::null_mut(),
    }
}

// ---------------------------------------------------------------------------
// A page under visit
// ---------------------------------------------------------------------------

/// How the visit holds a page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// One of the calling thread's theaps owns it.
    Theap,
    /// An abandoned page whose ownership the visit claimed.
    Claimed,
    /// Another thread's ([`heap_visit_blocks_all`]'s contract).
    Foreign,
}

/// How to find a page of the calling thread's theaps again.
#[derive(Clone, Copy)]
enum Loc<'a> {
    /// Reacquire the slice bit before inspecting an arena page.
    Mapped(&'static Arena, &'static Bitmap, usize),
    /// Look up the address in the calling thread's queues.
    Queue(&'a Theap),
    /// Claimed and foreign pages stay live throughout the callback.
    Held(&'static Page),
}

/// A visitor may free both the current and the next page. Keep their
/// addresses for comparison and get fresh references from the owner.
struct Visited<'a> {
    page: *const Page,
    heap: &'a Heap,
    hold: Hold,
    loc: Loc<'a>,
    start: *mut u8,
    bsize: usize,
}

impl<'a> Visited<'a> {
    fn new(page: &'static Page, heap: &'a Heap, hold: Hold, loc: Loc<'a>) -> Self {
        Visited {
            page,
            heap,
            hold,
            loc: if hold == Hold::Theap {
                loc
            } else {
                Loc::Held(page)
            },
            start: page.page_start(),
            bsize: page.block_size(),
        }
    }

    /// `mi_page_ref_is_live`: only inspect owner fields after verifying
    /// ownership. A recycled address alone does not identify a page.
    fn live_page(&self) -> Option<&'static Page> {
        let same = |p: &&Page| {
            ptr::eq(*p, self.page)
                && p.thread_id() == thread_id()
                && ptr::eq(p.heap(), self.heap)
                && p.page_start() == self.start
                && p.block_size() == self.bsize
        };
        match self.loc {
            Loc::Mapped(arena, pages, slice) => {
                with_arena_page(arena, pages, slice, |p| p.filter(same)).flatten()
            }
            Loc::Queue(theap) => {
                for bin in 0..=BIN_FULL {
                    let mut page = theap.queue(bin).first();
                    while let Some(p) = page {
                        if ptr::eq(p, self.page) {
                            return page.filter(same);
                        }
                        page = p.next();
                    }
                }
                None
            }
            Loc::Held(page) => Some(page),
        }
    }
}

/// Hold the bit of `slice` in `pages` (a heap's page map of `arena`) and
/// call `f` with the page that starts there, if any; `None` when the bit is
/// clear (no page, or one being freed or held by another walk). `f` reads
/// only the page's atomics, unless the calling thread owns the page or
/// [`heap_visit_blocks_all`]'s contract covers it; past `f`, the reference
/// is used only for a page the visit owns or that contract covers.
fn with_arena_page<R>(
    arena: &Arena,
    pages: &Bitmap,
    slice: usize,
    f: impl FnOnce(Option<&'static Page>) -> R,
) -> Option<R> {
    if !pages.clear(slice) {
        return None;
    }
    // SAFETY: the bit was set and this thread cleared it: a page starts at
    // the slice and is not freed until the bit is set again
    // (`page_free_prim` waits for it), below, after `f` ran. Its metadata
    // lives in the arena's info, aligned array or slices, which stay
    // mapped. Past that, the reference is used only while no other thread
    // frees the page: the visit owns it (a claim, or a theap of this
    // thread, checked again by `Visited::live_page` after each visitor call)
    // or its owner leaves it alone (`heap_visit_blocks_all`'s contract).
    let page = unsafe { arena.page_at_slice(slice).as_ref() };
    let r = f(page);
    pages.set(slice);
    Some(r)
}

/// The end of a claimed page's visit: free it if it has no block in use,
/// else give its ownership up. Its memory, for the caller to release.
fn finish_claimed(page: &'static Page) -> Option<PageMemory> {
    if page.all_free() {
        page_unabandon(page);
        Some(page_free_abandoned(page))
    } else {
        abandoned_page_unown(page)
    }
}

/// `mi_heap_visit_page` and `mi_theap_visit_page`: visit the area of a
/// page, then its blocks if `visit_blocks`. A page the visit owns is
/// collected first, so that `used` is exact; a claimed page with no block
/// in use is not visited (the caller frees it).
fn visit_page(
    page: &'static Page,
    v: &Visited<'_>,
    visit_blocks: bool,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    if v.hold != Hold::Foreign {
        page.free_collect(true);
        if v.hold == Hold::Claimed && page.all_free() {
            return true;
        }
    }
    let area = heap_area_init(page);
    if !visitor(v.heap, &area, ptr::null_mut(), area.block_size) {
        return false;
    }
    if visit_blocks && let Some(live) = v.live_page() {
        return area_visit_blocks(live, v, &area, visitor);
    }
    true
}

// ---------------------------------------------------------------------------
// The blocks of a page
// ---------------------------------------------------------------------------

/// `MI_MAX_BLOCKS`: the most blocks a page holds (the smallest blocks of a
/// small page).
const MAX_BLOCKS: usize = SMALL_PAGE_SIZE / SIZE_SIZE;
/// Words of a free map.
const MAP_WORDS: usize = MAX_BLOCKS.div_ceil(usize::BITS as usize);
const _: () = assert!(MAP_WORDS > 0);

/// `mi_visit_free_map_t`: which blocks of a page under visit are free,
/// kept up to date as the visitor frees and allocates.
struct FreeMap {
    /// A set bit for a free block (or one past the capacity).
    map: [usize; MAP_WORDS],
    /// The capacity when the visit started: later blocks are not visited.
    capacity: usize,
    pstart: *mut u8,
    bsize: usize,
    /// The page's state at the last update.
    used: usize,
    heads: [*mut Block; 3],
}

const LISTS: [FreeList; 3] = [FreeList::Free, FreeList::LocalFree, FreeList::ThreadFree];

impl FreeMap {
    /// `mi_visit_mark_free`: mark the blocks of `list` up to `upto`. The
    /// count, or `None` when `upto` was not reached or a block was marked
    /// already (with `warn`, reported as a corrupt list).
    fn mark(&mut self, page: &Page, list: FreeList, upto: *mut Block, warn: bool) -> Option<usize> {
        let mut twice = false;
        let r = page.walk_free_list(list, upto, |b| {
            let offset = b.addr().wrapping_sub(self.pstart.addr());
            let Some(idx) = offset.checked_div(self.bsize) else {
                return false;
            };
            if idx >= self.capacity {
                return true; // an extension of the page
            }
            let bits = usize::BITS as usize;
            let mask = 1usize << (idx % bits);
            let Some(field) = self.map.get_mut(idx / bits) else {
                return false;
            };
            if *field & mask != 0 {
                twice = true;
                return false;
            }
            *field |= mask;
            true
        });
        if twice && warn {
            crate::options::warning_message(
                "rs_alloc: warning: corrupted free list (possibly due to a double free)\n",
            );
        }
        r
    }

    /// `mi_visit_free_map_save`.
    fn save(&mut self, page: &Page) {
        self.used = page.used();
        self.heads = LISTS.map(|l| page.free_list_head(l));
    }

    /// `mi_visit_free_map_build`: the map from the page's free lists. The
    /// blocks past the page's capacity (a page reused with less) are free;
    /// on a corrupt list the blocks not marked yet are visited as in use.
    fn build(&mut self, page: &Page) {
        let capacity = page.capacity().min(self.capacity);
        let bits = usize::BITS as usize;
        for (i, w) in self.map.iter_mut().enumerate() {
            let start = i * bits;
            *w = if capacity <= start {
                usize::MAX
            } else if capacity - start >= bits {
                0
            } else {
                usize::MAX << (capacity - start)
            };
        }
        self.save(page);
        if self
            .mark(page, FreeList::Free, ptr::null_mut(), true)
            .is_some()
            && self
                .mark(page, FreeList::LocalFree, ptr::null_mut(), true)
                .is_some()
        {
            let _ = self.mark(page, FreeList::ThreadFree, ptr::null_mut(), true);
        }
    }

    /// `mi_visit_free_map_update`, for a page still live: mark what the
    /// visitor freed since the last update (pushed on the local or thread
    /// free lists), else rebuild the map.
    fn update(&mut self, page: &Page) {
        let heads = LISTS.map(|l| page.free_list_head(l));
        if heads == self.heads && page.used() == self.used {
            return;
        }
        let [free, local, thread] = self.heads;
        let local_count = if heads[0] == free {
            self.mark(page, FreeList::LocalFree, local, false)
        } else {
            None
        };
        let consistent = local_count.is_some_and(|n| self.used == page.used() + n)
            && self
                .mark(page, FreeList::ThreadFree, thread, false)
                .is_some();
        if consistent {
            self.save(page);
        } else {
            self.build(page);
        }
    }
}

/// `_mi_theap_area_visit_blocks`: call the visitor on each block in use of
/// the page of `v`, skipping those the visitor frees meanwhile; stop when
/// the page is gone.
fn area_visit_blocks(
    page: &Page,
    v: &Visited<'_>,
    area: &HeapArea,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    if page.used() == 0 {
        return true;
    }
    let pstart = page.page_start();
    let bsize = page.block_size();
    let ubsize = page.usable_block_size();
    if page.capacity() == 1 {
        return visitor(v.heap, area, pstart, ubsize);
    }
    // Not reached: no page holds more blocks than the smallest of a small
    // page.
    let capacity = page.capacity().min(MAX_BLOCKS);
    let mut vf = FreeMap {
        map: [0; MAP_WORDS],
        capacity,
        pstart,
        bsize,
        used: 0,
        heads: [ptr::null_mut(); 3],
    };
    vf.build(page);
    let bits = usize::BITS as usize;
    for i in 0..capacity.div_ceil(bits) {
        let mut m = !vf.map.get(i).copied().unwrap_or(usize::MAX);
        while m != 0 {
            let bit = m.trailing_zeros() as usize;
            let block = pstart.wrapping_add((i * bits + bit) * bsize);
            if !visitor(v.heap, area, block, ubsize) {
                return false;
            }
            let Some(live) = v.live_page() else {
                return true;
            };
            vf.update(live);
            let after = usize::MAX.checked_shl(bit as u32 + 1).unwrap_or(0);
            m = !vf.map.get(i).copied().unwrap_or(usize::MAX) & after;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Theaps
// ---------------------------------------------------------------------------

/// Visit the pages of `theap`'s queues (only those from the OS with
/// `os_only`), held as `hold`. A page the visitor frees or moves ends the
/// walk of its queue (`mi_page_list_visit`).
fn theap_visit_pages(
    theap: &Theap,
    heap: &Heap,
    hold: Hold,
    os_only: bool,
    visit_blocks: bool,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    for bin in 0..=BIN_FULL {
        let mut page = theap.queue(bin).first();
        while let Some(p) = page {
            let next = p
                .next()
                .map(|n| Visited::new(n, heap, hold, Loc::Queue(theap)));
            let is_arena = matches!(p.memid().kind, MemKind::Arena { .. });
            if !(os_only && is_arena) {
                let v = Visited::new(p, heap, hold, Loc::Queue(theap));
                if !visit_page(p, &v, visit_blocks, visitor) {
                    return false;
                }
            }
            page = next.and_then(|n| n.live_page());
        }
    }
    true
}

/// `mi_theap_visit_blocks`: visit the areas of `theap`, a theap of the
/// calling thread, and with `visit_blocks` their blocks in use. False when
/// the visitor stopped, or when `theap` is not an initialised theap of this
/// thread.
pub fn theap_visit_blocks(
    theap: &Theap,
    visit_blocks: bool,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    if !theap.is_initialized() || theap.thread_id() != thread_id() {
        return false;
    }
    let _g = VisitGuard::enter();
    theap_visit_pages(
        theap,
        theap.heap(),
        Hold::Theap,
        false,
        visit_blocks,
        visitor,
    )
}

// ---------------------------------------------------------------------------
// Heaps
// ---------------------------------------------------------------------------

/// How a heap visit treats the pages it finds.
#[derive(Clone, Copy)]
struct HeapVisit {
    /// The abandoned pages only.
    abandoned_only: bool,
    /// The pages other threads own too.
    foreign: bool,
    visit_blocks: bool,
}

/// How the visit may hold `page`, a page of a heap's map: claimed if it is
/// abandoned and unowned, the thread's own, another thread's (`foreign`);
/// `None` to skip it. Atomics only.
fn page_hold(page: &Page, heap: &Heap, mode: HeapVisit, tid: usize) -> Option<Hold> {
    if !ptr::eq(page.heap(), heap) {
        return None;
    }
    if page.is_abandoned() {
        return page.claim_ownership().then_some(Hold::Claimed);
    }
    if mode.abandoned_only {
        None
    } else if page.thread_id() == tid {
        Some(Hold::Theap)
    } else if mode.foreign {
        Some(Hold::Foreign)
    } else {
        None
    }
}

/// `mi_heap_visit_page_at`: visit the page at `slice` of `arena`, found in
/// one of the heap's maps.
fn visit_arena_slice(
    heap: &Heap,
    arena: &'static Arena,
    pages: &'static Bitmap,
    slice: usize,
    mode: HeapVisit,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    let tid = thread_id();
    let found = with_arena_page(arena, pages, slice, |p| {
        let p = p?;
        page_hold(p, heap, mode, tid).map(|hold| (p, hold))
    })
    .flatten();
    let Some((page, hold)) = found else {
        return true;
    };
    let v = Visited::new(page, heap, hold, Loc::Mapped(arena, pages, slice));
    let ok = visit_page(page, &v, mode.visit_blocks, visitor);
    if hold == Hold::Claimed
        && let Some(mem) = finish_claimed(page)
    {
        mem.release();
    }
    ok
}

/// `mi_heap_visit_arena`: visit the pages of `heap` in `arena`, all of them
/// or the abandoned ones. Both walk the heap's page map: the abandoned
/// maps hold only the pages with free blocks of the bins with maps, and an
/// abandoned visit shows the full pages and singletons too (upstream walks
/// the abandoned maps).
fn heap_visit_arena(
    heap: &Heap,
    arena: &'static Arena,
    mode: HeapVisit,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    let Some(ap) = heap.arena_pages(arena) else {
        return true;
    };
    let pages = ap.pages;
    pages.forall_set(|slice: usize, _: usize| {
        visit_arena_slice(heap, arena, pages, slice, mode, visitor)
    })
}

/// Visit the heap's abandoned pages from the OS, claiming each in turn: a
/// claimed page stays in the list, so its successor is read there.
fn heap_visit_os_abandoned(heap: &Heap, mode: HeapVisit, visitor: &mut BlockVisitor<'_>) -> bool {
    let mut cur: Option<&'static Page> = None;
    loop {
        let next = {
            let (_guard, list) = heap.os_abandoned();
            let mut p = match cur {
                None => os_list_first(list),
                Some(c) => c.next(),
            };
            while let Some(q) = p {
                if q.claim_ownership() {
                    break;
                }
                p = q.next();
            }
            p
        };
        if let Some(c) = cur
            && let Some(mem) = finish_claimed(c)
        {
            mem.release();
        }
        let Some(page) = next else {
            return true;
        };
        cur = Some(page);
        let v = Visited::new(page, heap, Hold::Claimed, Loc::Held(page));
        if !visit_page(page, &v, mode.visit_blocks, visitor) {
            if let Some(mem) = finish_claimed(page) {
                mem.release();
            }
            return false;
        }
    }
}

/// `_mi_heap_visit_blocks`: the arenas' pages of `heap`, its abandoned
/// pages from the OS, then those of its theaps (this thread's, and with
/// `foreign` the others').
fn heap_visit(heap: &Heap, mode: HeapVisit, visitor: &mut BlockVisitor<'_>) -> bool {
    let _g = VisitGuard::enter();
    let subproc = heap.subproc();
    for i in 0..subproc.arenas_get_count() {
        if let Some(arena) = subproc.arena_from_index(i)
            && !heap_visit_arena(heap, arena, mode, visitor)
        {
            return false;
        }
    }
    if !heap_visit_os_abandoned(heap, mode, visitor) {
        return false;
    }
    if mode.abandoned_only {
        return true;
    }
    // Without `foreign`, only this thread's theaps, which stay attached
    // during the visit (their release is refused); with it, the others too,
    // which the contract keeps.
    let tid = thread_id();
    let only = (!mode.foreign).then_some(tid);
    let mut t = heap.theap_after(None, only);
    while let Some(theap) = t {
        if theap.page_count() > 0 {
            let hold = if theap.thread_id() == tid {
                Hold::Theap
            } else {
                Hold::Foreign
            };
            if !theap_visit_pages(theap, heap, hold, true, mode.visit_blocks, visitor) {
                return false;
            }
        }
        t = heap.theap_after(Some(theap), only);
    }
    true
}

/// `mi_heap_visit_blocks` for the pages the calling thread may read on its
/// own: those of its theaps of `heap` and the abandoned ones it can claim;
/// with `visit_blocks` the blocks in use of each. Pages other threads own
/// are skipped. False when the visitor stopped.
pub fn heap_visit_blocks(heap: &Heap, visit_blocks: bool, visitor: &mut BlockVisitor<'_>) -> bool {
    let mode = HeapVisit {
        abandoned_only: false,
        foreign: false,
        visit_blocks,
    };
    heap_visit(heap, mode, visitor)
}

/// `mi_heap_visit_blocks`: every page of `heap`, those other threads own
/// included, and with `visit_blocks` the blocks in use of each.
///
/// # Safety
/// Upstream's contract: no other thread allocates in the heap, frees a
/// block of it, collects, releases or deletes it, or ends, during the
/// call, and what the threads with a theap of the heap did before is
/// ordered before the call (they synchronised with the caller since).
pub unsafe fn heap_visit_blocks_all(
    heap: &Heap,
    visit_blocks: bool,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    let mode = HeapVisit {
        abandoned_only: false,
        foreign: true,
        visit_blocks,
    };
    heap_visit(heap, mode, visitor)
}

/// `mi_heap_visit_abandoned_blocks`: the abandoned pages of `heap`, each
/// claimed while it is visited (one a concurrent free or search owns is
/// skipped), and with `visit_blocks` their blocks in use.
pub fn heap_visit_abandoned_blocks(
    heap: &Heap,
    visit_blocks: bool,
    visitor: &mut BlockVisitor<'_>,
) -> bool {
    let mode = HeapVisit {
        abandoned_only: true,
        foreign: false,
        visit_blocks,
    };
    heap_visit(heap, mode, visitor)
}

// ---------------------------------------------------------------------------
// The heaps of a subprocess
// ---------------------------------------------------------------------------

/// `mi_subproc_visit_heaps`: call `visitor` on each heap of `subproc`,
/// newest first and its main heap last, until it returns false; false
/// then. The list lock is not held while the visitor runs: heaps made
/// meanwhile are not visited, and a heap delete waits for the visit to end
/// (on the visiting thread it is refused, as in any visit).
pub fn subproc_visit_heaps(subproc: &Subproc, visitor: &mut dyn FnMut(&Heap) -> bool) -> bool {
    let _g = VisitGuard::enter();
    let _visitors = HeapsVisit::enter(subproc);
    let mut h = {
        let _l = subproc.heaps_lock.lock();
        heap_listed(subproc.heaps.load(core::sync::atomic::Ordering::Relaxed))
    };
    while let Some(heap) = h {
        if !visitor(heap) {
            return false;
        }
        let _l = subproc.heaps_lock.lock();
        h = heap_listed(heap.list_next());
    }
    visitor(subproc.heap_main())
}

/// A listed heap, live while a visit of the list runs.
fn heap_listed<'a>(p: *mut Heap) -> Option<&'a Heap> {
    // SAFETY: `p` is null or a heap read from the list under its lock; a
    // listed heap is freed only after it leaves the list, which waits for
    // the visit (`Subproc::heaps_lock_for_unlink`) that the caller runs.
    unsafe { p.as_ref() }
}

/// A visit of a subprocess's heaps, counted for as long as it lives.
struct HeapsVisit<'a>(&'a Subproc);

impl<'a> HeapsVisit<'a> {
    fn enter(subproc: &'a Subproc) -> Self {
        let _l = subproc.heaps_lock.lock();
        // Relaxed: under the lock, which an unlink checks the count under.
        subproc
            .heaps_visitors
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        HeapsVisit(subproc)
    }
}

impl Drop for HeapsVisit<'_> {
    fn drop(&mut self) {
        // Release: the visit's reads of the heaps come before an unlink
        // that sees the count drop (its lock's acquire).
        self.0
            .heaps_visitors
            .fetch_sub(1, core::sync::atomic::Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// The Rust surface
// ---------------------------------------------------------------------------

impl Heap {
    /// [`heap_visit_blocks`] of this heap (a heap a subprocess visit
    /// shows).
    pub fn visit_blocks(
        &self,
        visit_blocks: bool,
        mut visitor: impl FnMut(&HeapArea, *mut u8, usize) -> bool,
    ) -> bool {
        heap_visit_blocks(self, visit_blocks, &mut |_, a, b, n| visitor(a, b, n))
    }
}

impl super::heap::HeapHandle {
    /// `mi_heap_visit_blocks` of the pages this thread may read on its own
    /// ([`heap_visit_blocks`]): `visitor` gets each area with a null block,
    /// then with `visit_blocks` each block in use and its usable size.
    pub fn visit_blocks(
        &self,
        visit_blocks: bool,
        mut visitor: impl FnMut(&HeapArea, *mut u8, usize) -> bool,
    ) -> bool {
        heap_visit_blocks(self.heap(), visit_blocks, &mut |_, a, b, n| {
            visitor(a, b, n)
        })
    }

    /// `mi_heap_visit_blocks` of every page of the heap, other threads'
    /// included ([`heap_visit_blocks_all`]).
    ///
    /// # Safety
    /// As [`heap_visit_blocks_all`]: the other threads leave the heap alone
    /// during the call, and what they did in it is ordered before it.
    pub unsafe fn visit_blocks_all(
        &self,
        visit_blocks: bool,
        mut visitor: impl FnMut(&HeapArea, *mut u8, usize) -> bool,
    ) -> bool {
        // SAFETY: the caller's contract is `heap_visit_blocks_all`'s.
        unsafe {
            heap_visit_blocks_all(self.heap(), visit_blocks, &mut |_, a, b, n| {
                visitor(a, b, n)
            })
        }
    }

    /// `mi_heap_visit_abandoned_blocks` ([`heap_visit_abandoned_blocks`]).
    pub fn visit_abandoned_blocks(
        &self,
        visit_blocks: bool,
        mut visitor: impl FnMut(&HeapArea, *mut u8, usize) -> bool,
    ) -> bool {
        heap_visit_abandoned_blocks(self.heap(), visit_blocks, &mut |_, a, b, n| {
            visitor(a, b, n)
        })
    }
}

#[cfg(all(test, feature = "std"))]
#[path = "visit/tests.rs"]
mod tests;
