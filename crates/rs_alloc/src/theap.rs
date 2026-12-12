//! Thread-local heaps of the v3 core (upstream `mi_theap_t` and `mi_heap_t`
//! of `types.h`, `src/heap/theap.c`, the theap part of `src/heap/heap.c` and
//! `src/heap/process.c`, `src/alloc/page-queue.c`, and the default theap of
//! `include/mimalloc/prim/prim-tls.h`).
//!
//! Each thread allocates from its own [`Theap`]: a direct table from small
//! word sizes to a page with free blocks, and a queue of pages per bin. The
//! thread reaches it through one thread-local slot (`theap_tls`), a `Cell`
//! holding `&'static Theap`, initially the shared empty theap, whose direct
//! entries all point at the empty page: the first allocation of a thread
//! falls to the generic path, which creates the thread's theap
//! ([`thread_init`]). The thread id is the address of that slot, as the
//! generic `_mi_prim_thread_id`.
//!
//! A [`Heap`] is what theaps of many threads share: the main heap
//! ([`heap_main`]), or one of `heap.rs`. It keeps the registry of its
//! theaps, and its pages in the arenas ([`ArenaPages`]: all of them, and the
//! abandoned ones per bin, where allocations look for a page to reclaim),
//! with a list of its abandoned pages outside the arenas. A thread finds its
//! theap of a heap in its own list of theaps ([`heap_theap`]); the default
//! slot holds the main heap's.
//!
//! A theap lives until its thread is done ([`thread_done`], run by a TLS
//! destructor at thread exit) or its heap is deleted: its pages are
//! abandoned first, so that no page names a thread id that a later thread
//! can reuse.

use core::cell::Cell;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicPtr, AtomicUsize, Ordering};

use super::arena::{
    ARENA_BIN_COUNT, ARENA_MIN_OBJ_SIZE, Arena, ArenaPages, MAX_ARENAS, Subproc, arenas_alloc,
    arenas_free, subproc_main,
};
use super::fork::{fork_child_try_collect, fork_epoch};
use super::memid::MemId;
use super::page::{
    BIN_COUNT, BIN_FULL, BIN_HUGE, LARGE_MAX_OBJ_SIZE, PAGES_DIRECT, Page, SMALL_SIZE_MAX, bin,
    bin_size, page_empty, wsize_from_size,
};
use crate::prim::{EFAULT, ENOMEM};
use crate::random::RandomCtx;
use crate::stats::{Stats, stats_merge_into};

/// `MI_DEFAULT_PAGE_FULL_RETAIN` (`page_full_retain`, a v3-only option).
const PAGE_FULL_RETAIN: isize = 2;

/// `MI_XCOLLECT_SCORE_MAX`.
const XCOLLECT_SCORE_MAX: usize = 256;

// ---------------------------------------------------------------------------
// Locks
// ---------------------------------------------------------------------------

/// `mi_lock_t`: a spin lock.
pub struct Lock(AtomicBool);

/// A held [`Lock`], released on drop.
pub struct LockGuard<'a>(&'a AtomicBool);

impl Lock {
    /// An unlocked lock.
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Take the lock, spinning. `Acquire`: what the last holder released.
    pub fn lock(&self) -> LockGuard<'_> {
        loop {
            if let Some(g) = self.try_lock() {
                return g;
            }
            yield_now();
        }
    }

    /// Take the lock if it is free.
    pub fn try_lock(&self) -> Option<LockGuard<'_>> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
            // Lazily: a guard made on failure would release the holder's
            // lock when dropped.
            .then(|| LockGuard(&self.0))
    }
}

impl Default for Lock {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// `_mi_prim_thread_yield`: let another thread run while waiting on one.
#[inline]
pub fn yield_now() {
    #[cfg(feature = "std")]
    std::thread::yield_now();
    #[cfg(not(feature = "std"))]
    core::hint::spin_loop();
}

// ---------------------------------------------------------------------------
// Heap
// ---------------------------------------------------------------------------

/// `mi_heap_t`: the theaps of the threads that use it and its pages.
pub struct Heap {
    /// `cookie`: the handle check ([`heap_cookie`]), 0 once the heap is
    /// deleted.
    cookie: AtomicUsize,
    subproc: &'static Subproc,
    /// `exclusive_arena`: the arena the heap allocates from alone, or null.
    exclusive_arena: AtomicPtr<Arena>,
    /// `heap_seq`: 0 for a main heap, then in creation order within the
    /// subprocess (set by `link`).
    seq: AtomicUsize,
    /// `numa_node`: the preferred NUMA node, -1 for none.
    numa_node: AtomicIsize,
    /// The main heap of the subprocess (whose arena pages are the arenas'
    /// own, and which is never deleted).
    is_main: bool,
    /// `theaps_lock`: guards `theaps`, the `hnext`/`hprev` links and
    /// `is_deleted`.
    lock: Lock,
    /// The first theap of the heap.
    theaps: AtomicPtr<Theap>,
    /// Theaps created.
    theap_count: AtomicUsize,
    /// `is_deleted`: no theap attaches any more (under `lock`).
    is_deleted: AtomicBool,
    /// The consumed handle for the last theap to free, or null. Both
    /// fields are published and taken under `lock`. A pointer derived
    /// from `&Heap` cannot access the block's page metadata on free.
    finish: AtomicPtr<Heap>,
    destroy: AtomicBool,
    /// `reclaim_on_free`, captured at creation (the main heap reads the
    /// option).
    reclaim_on_free: i64,
    /// `abandoned_count`: abandoned pages in the arena maps, per bin.
    abandoned_count: [AtomicUsize; ARENA_BIN_COUNT],
    /// `os_page_count`: pages of the heap outside the arenas.
    os_page_count: AtomicUsize,
    /// `os_abandoned_pages_lock`: guards the list and its `next`/`prev`
    /// links.
    os_abandoned_lock: Lock,
    /// `os_abandoned_pages`: abandoned pages outside the arenas.
    os_abandoned_pages: AtomicPtr<Page>,
    /// `arena_pages_lock`: one thread allocates an arena's page maps.
    arena_pages_lock: Lock,
    /// `arena_pages`: the page maps of the heap per arena (the main heap
    /// uses the arenas' own).
    arena_pages: [AtomicPtr<ArenaPages>; MAX_ARENAS],
    /// `next`, `prev`: the subprocess's list of heaps (under its
    /// `heaps_lock`).
    next: AtomicPtr<Heap>,
    prev: AtomicPtr<Heap>,
    /// `stats`: what the heap's theaps moved here, and what was counted
    /// without a theap of the heap at hand.
    stats: Stats,
}

impl Heap {
    /// A heap of `subproc` with no theap and no page.
    pub(crate) const fn new(
        subproc: &'static Subproc,
        is_main: bool,
        reclaim_on_free: i64,
    ) -> Self {
        Self::new_in_arena(subproc, is_main, reclaim_on_free, None)
    }

    /// As [`Heap::new`], allocating from `exclusive_arena` alone if given.
    pub(crate) const fn new_in_arena(
        subproc: &'static Subproc,
        is_main: bool,
        reclaim_on_free: i64,
        exclusive_arena: Option<&'static Arena>,
    ) -> Self {
        Self {
            cookie: AtomicUsize::new(0),
            subproc,
            exclusive_arena: AtomicPtr::new(match exclusive_arena {
                Some(a) => ptr::from_ref(a).cast_mut(),
                None => ptr::null_mut(),
            }),
            seq: AtomicUsize::new(0),
            numa_node: AtomicIsize::new(-1),
            is_main,
            lock: Lock::new(),
            theaps: AtomicPtr::new(ptr::null_mut()),
            theap_count: AtomicUsize::new(0),
            is_deleted: AtomicBool::new(false),
            finish: AtomicPtr::new(ptr::null_mut()),
            destroy: AtomicBool::new(false),
            reclaim_on_free,
            abandoned_count: [const { AtomicUsize::new(0) }; ARENA_BIN_COUNT],
            os_page_count: AtomicUsize::new(0),
            os_abandoned_lock: Lock::new(),
            os_abandoned_pages: AtomicPtr::new(ptr::null_mut()),
            arena_pages_lock: Lock::new(),
            arena_pages: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
            next: AtomicPtr::new(ptr::null_mut()),
            prev: AtomicPtr::new(ptr::null_mut()),
            stats: Stats::new(),
        }
    }

    /// `heap_seq`.
    #[inline]
    pub fn seq(&self) -> usize {
        self.seq.load(Ordering::Relaxed)
    }

    /// `stats`.
    #[inline]
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Set the cookie that [`Heap::handle_is_valid`] checks
    /// (`_mi_heap_init`); a main heap's is set with the process key.
    pub(crate) fn init_cookie(&self) {
        self.cookie
            .store(heap_cookie(ptr::from_ref(self).addr()), Ordering::Relaxed);
    }

    /// `mi_heap_handle_is_valid` of a heap at hand: its cookie matches its
    /// address (`EFAULT` reported if not: the heap was deleted).
    pub fn handle_is_valid(&self) -> bool {
        // The key first: drawing it sets the process main heap's cookie.
        let expected = heap_cookie(ptr::from_ref(self).addr());
        self.cookie.load(Ordering::Relaxed) == expected || heap_invalid(ptr::from_ref(self))
    }

    /// `exclusive_arena`.
    #[inline]
    pub fn exclusive_arena(&self) -> Option<&'static Arena> {
        // SAFETY: a non-null entry is the `&'static Arena` given at creation.
        unsafe { self.exclusive_arena.load(Ordering::Relaxed).as_ref() }
    }

    /// `numa_node`: the preferred NUMA node, -1 for none.
    #[inline]
    pub fn numa_node(&self) -> isize {
        self.numa_node.load(Ordering::Relaxed)
    }

    /// Store the preferred NUMA node (`mi_heap_set_numa_affinity`).
    pub(crate) fn set_numa_node(&self, node: isize) {
        self.numa_node.store(node, Ordering::Relaxed);
    }

    /// The heap's subprocess.
    #[inline]
    pub fn subproc(&self) -> &'static Subproc {
        self.subproc
    }

    /// `mi_is_heap_main`.
    #[inline]
    pub fn is_main(&self) -> bool {
        self.is_main
    }

    /// Theaps created in this heap.
    pub fn theap_count(&self) -> usize {
        self.theap_count.load(Ordering::Relaxed)
    }

    /// `mi_heap_reclaim_on_free`: -1 never, 0 into the theap a page came
    /// from, 1 into any theap.
    #[inline]
    pub fn reclaim_on_free(&self) -> i64 {
        if self.is_main {
            crate::options::option_get(crate::options::PAGE_RECLAIM_ON_FREE)
        } else {
            self.reclaim_on_free
        }
    }

    /// `theaps_lock`.
    #[inline]
    pub(crate) fn theaps_lock(&self) -> LockGuard<'_> {
        self.lock.lock()
    }

    /// `is_deleted`.
    #[inline]
    pub(crate) fn is_deleted(&self) -> bool {
        self.is_deleted.load(Ordering::Relaxed)
    }

    /// Mark the heap deleted (under `theaps_lock`).
    pub(crate) fn set_deleted(&self) {
        self.is_deleted.store(true, Ordering::Relaxed);
    }

    /// `abandoned_count[bin]`.
    #[inline]
    pub fn abandoned_count(&self, bin: usize) -> usize {
        self.abandoned_count
            .get(bin)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    /// Count an abandoned page into (`inc`) or out of a bin's map.
    pub(crate) fn abandoned_count_adjust(&self, bin: usize, inc: bool) {
        if let Some(c) = self.abandoned_count.get(bin) {
            // Relaxed: a hint for the search; the maps are the truth.
            if inc {
                c.fetch_add(1, Ordering::Relaxed);
            } else {
                c.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    /// `os_page_count`.
    #[inline]
    pub fn os_page_count(&self) -> usize {
        self.os_page_count.load(Ordering::Acquire)
    }

    /// Count an OS page into (`inc`) or out of the heap.
    pub(crate) fn os_page_count_adjust(&self, inc: bool) {
        if inc {
            self.os_page_count.fetch_add(1, Ordering::Relaxed);
        } else {
            // AcqRel: the last access of a free to the heap (`heap_move_pages`
            // waits for the count to drop to zero).
            self.os_page_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// `os_abandoned_pages_lock` and the list head it guards.
    pub(crate) fn os_abandoned(&self) -> (LockGuard<'_>, &AtomicPtr<Page>) {
        (self.os_abandoned_lock.lock(), &self.os_abandoned_pages)
    }

    /// `mi_heap_arena_pages`: the heap's page maps of `arena`, if any.
    #[inline]
    pub fn arena_pages(&self, arena: &'static Arena) -> Option<&'static ArenaPages> {
        if self.is_main {
            return Some(arena.pages_main());
        }
        let p = self
            .arena_pages
            .get(arena.arena_idx())?
            .load(Ordering::Acquire);
        // SAFETY: a non-null entry is the page maps `heap_ensure_arena_pages`
        // initialised in full before its `Release` store (this `Acquire`
        // load pairs with it); they live until the heap is freed
        // (`heap_free`), after its last page left it, and a caller holds a
        // page of the heap or the heap itself.
        unsafe { p.as_ref() }
    }

    /// The `arena_pages` slot of `arena` and its lock, to fill it.
    pub(crate) fn arena_pages_slot(
        &self,
        arena: &Arena,
    ) -> Option<(LockGuard<'_>, &AtomicPtr<ArenaPages>)> {
        let slot = self.arena_pages.get(arena.arena_idx())?;
        Some((self.arena_pages_lock.lock(), slot))
    }

    /// Every non-null `arena_pages` slot, emptied (`mi_heap_free`).
    pub(crate) fn take_arena_pages(&self) -> impl Iterator<Item = *mut ArenaPages> + '_ {
        self.arena_pages
            .iter()
            .map(|s| s.swap(ptr::null_mut(), Ordering::AcqRel))
            .filter(|p| !p.is_null())
    }

    /// `mi_theap_attach_to_heap`: link `theap` in the registry, unless the
    /// heap is deleted.
    fn attach(&self, theap: &'static Theap) -> bool {
        let _g = self.lock.lock();
        if self.is_deleted() {
            return false;
        }
        let head = self.theaps.load(Ordering::Relaxed);
        theap.hprev.store(ptr::null_mut(), Ordering::Relaxed);
        theap.hnext.store(head, Ordering::Relaxed);
        // SAFETY: a registered theap is live while it is linked (it is
        // unlinked under this lock before it is freed).
        if let Some(h) = unsafe { head.as_ref() } {
            h.hprev
                .store(ptr::from_ref(theap).cast_mut(), Ordering::Relaxed);
        }
        self.theaps
            .store(ptr::from_ref(theap).cast_mut(), Ordering::Relaxed);
        self.theap_count.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// The theap after `prev` in the registry (the first for `None`; none
    /// once `prev` left it), of the thread `tid` only if given: the walk of
    /// a heap visit. A theap stays live while it is linked, and the walk's
    /// caller sees to it that none it holds leaves meanwhile (`visit.rs`).
    pub(crate) fn theap_after(
        &self,
        prev: Option<&Theap>,
        tid: Option<usize>,
    ) -> Option<&'static Theap> {
        let _g = self.lock.lock();
        let mut t = match prev {
            None => self.theaps.load(Ordering::Relaxed),
            Some(p) => p.hnext.load(Ordering::Relaxed),
        };
        // SAFETY: as in `attach`: a linked theap is live under the lock.
        while let Some(theap) = unsafe { t.as_ref() } {
            if tid.is_none_or(|tid| theap.thread_id == tid) {
                return Some(theap);
            }
            t = theap.hnext.load(Ordering::Relaxed);
        }
        None
    }

    /// A theap of the heap is attached (a thread uses the heap).
    pub(crate) fn has_theaps(&self) -> bool {
        let _g = self.lock.lock();
        !self.theaps.load(Ordering::Relaxed).is_null()
    }

    /// `mi_heap_free_theaps`' first step: mark the heap deleted (no theap
    /// attaches any more), its cookie cleared, with what the last theap to
    /// leave finishes. True if no theap is attached: the caller finishes.
    pub(crate) fn mark_deleted(&self, p: ptr::NonNull<Heap>, finish: HeapFinish) -> bool {
        self.cookie.store(0, Ordering::Relaxed);
        let _g = self.lock.lock();
        self.set_deleted();
        let empty = self.theaps.load(Ordering::Relaxed).is_null();
        if !empty {
            self.destroy
                .store(finish == HeapFinish::Destroy, Ordering::Relaxed);
            self.finish.store(p.as_ptr(), Ordering::Relaxed);
        }
        empty
    }

    /// Detach `theap` (`mi_theap_detach_from_heap`); `Some` with what is
    /// left to do when it was the last theap of a deleted heap.
    fn detach_last(&self, theap: &Theap) -> Option<(ptr::NonNull<Heap>, HeapFinish)> {
        let _g = self.lock.lock();
        self.detach_locked(theap);
        if !self.theaps.load(Ordering::Relaxed).is_null() {
            return None;
        }
        let p = ptr::NonNull::new(self.finish.swap(ptr::null_mut(), Ordering::Relaxed))?;
        let finish = if self.destroy.load(Ordering::Relaxed) {
            HeapFinish::Destroy
        } else {
            HeapFinish::Delete
        };
        Some((p, finish))
    }

    /// `mi_theap_detach_from_heap`: unlink `theap` from the registry (under
    /// `theaps_lock`).
    pub(crate) fn detach_locked(&self, theap: &Theap) {
        let prev = theap.hprev.load(Ordering::Relaxed);
        let next = theap.hnext.load(Ordering::Relaxed);
        // SAFETY: as in `attach`: the neighbours are linked, so live.
        unsafe {
            if let Some(n) = next.as_ref() {
                n.hprev.store(prev, Ordering::Relaxed);
            }
            match prev.as_ref() {
                Some(p) => p.hnext.store(next, Ordering::Relaxed),
                None => self.theaps.store(next, Ordering::Relaxed),
            }
        }
        theap.hprev.store(ptr::null_mut(), Ordering::Relaxed);
        theap.hnext.store(ptr::null_mut(), Ordering::Relaxed);
    }

    /// `mi_fork_heap_abandon_dead`: unlink the theaps of threads that do
    /// not exist in this forked child (another fork epoch) and abandon
    /// their pages. Their memory is not freed: the dead threads' lists may
    /// be inconsistent. False if the heap's lock is busy.
    pub(crate) fn fork_abandon_dead(&self) -> bool {
        let Some(_g) = self.lock.try_lock() else {
            return false;
        };
        let epoch = fork_epoch();
        let mut t = self.theaps.load(Ordering::Relaxed);
        // SAFETY: as in `attach`: a linked theap is live under the lock. A
        // theap of another epoch belongs to a thread that does not exist in
        // this process, so nothing else uses it: the unlink under the lock
        // makes it this thread's alone, and it is never freed.
        while let Some(theap) = unsafe { t.as_ref() } {
            t = theap.hnext.load(Ordering::Relaxed);
            if theap.fork_epoch() != epoch {
                self.detach_locked(theap);
                super::pages::theap_abandon_owned_pages(theap);
                stats_merge_into(&self.stats, &theap.stats);
            }
        }
        true
    }

    /// The next heap of the subprocess's list (under its `heaps_lock`).
    pub(crate) fn list_next(&self) -> *mut Heap {
        self.next.load(Ordering::Relaxed)
    }

    /// Push the heap onto its subprocess's list of heaps, with its sequence
    /// number and cookie (`_mi_heap_init`).
    pub(crate) fn link(&'static self) {
        self.init_cookie();
        let subproc = self.subproc;
        let _g = subproc.heaps_lock.lock();
        self.seq.store(
            subproc.heap_total_count.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        let head = subproc.heaps.load(Ordering::Relaxed);
        self.prev.store(ptr::null_mut(), Ordering::Relaxed);
        self.next.store(head, Ordering::Relaxed);
        // SAFETY: a listed heap is live while it is listed (it is unlinked
        // under this lock before it is freed).
        if let Some(h) = unsafe { head.as_ref() } {
            h.prev
                .store(ptr::from_ref(self).cast_mut(), Ordering::Relaxed);
        }
        subproc
            .heaps
            .store(ptr::from_ref(self).cast_mut(), Ordering::Relaxed);
        subproc.stats.heaps.increase(1, false);
    }

    /// Remove the heap from its subprocess's list of heaps (`mi_heap_free`),
    /// its statistics moved into the main heap's.
    pub(crate) fn unlink(&self) {
        let subproc = self.subproc;
        subproc.stats.heaps.decrease(1, false);
        let _g = subproc.heaps_lock_for_unlink();
        stats_merge_into(&subproc.heap_main().stats, &self.stats);
        let prev = self.prev.load(Ordering::Relaxed);
        let next = self.next.load(Ordering::Relaxed);
        // SAFETY: as in `link`: the neighbours are listed, so live.
        unsafe {
            if let Some(n) = next.as_ref() {
                n.prev.store(prev, Ordering::Relaxed);
            }
            match prev.as_ref() {
                Some(p) => p.next.store(next, Ordering::Relaxed),
                None => subproc.heaps.store(next, Ordering::Relaxed),
            }
        }
        self.prev.store(ptr::null_mut(), Ordering::Relaxed);
        self.next.store(ptr::null_mut(), Ordering::Relaxed);
    }
}

/// What a deleted heap's last theap finishes when it leaves
/// ([`Heap::mark_deleted`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HeapFinish {
    /// `mi_heap_delete`: its pages move to the main heap.
    Delete,
    /// `mi_heap_destroy`: its pages are freed with their blocks.
    Destroy,
}

/// Call `f` on every heap of `subproc`, its main heap first, while no heap
/// is made or freed (`mi_subproc_visit_heaps`).
pub(crate) fn heaps_for_each(subproc: &Subproc, mut f: impl FnMut(&'static Heap)) {
    let _g = subproc.heaps_lock.lock();
    heaps_walk(subproc, |h| {
        f(h);
        true
    });
}

/// As [`heaps_for_each`], but false if the list's lock is busy or `f`
/// returned false for some heap.
pub(crate) fn heaps_try_for_each(subproc: &Subproc, f: impl FnMut(&'static Heap) -> bool) -> bool {
    let Some(_g) = subproc.heaps_lock.try_lock() else {
        return false;
    };
    heaps_walk(subproc, f)
}

/// Call `f` on every heap of `subproc`, its main heap first; false if it
/// returned false for some heap. The caller holds `heaps_lock`.
fn heaps_walk(subproc: &Subproc, mut f: impl FnMut(&'static Heap) -> bool) -> bool {
    let mut ok = f(subproc.heap_main());
    let mut h = subproc.heaps.load(Ordering::Relaxed);
    // SAFETY: as in `Heap::link`: a listed heap is live under the lock,
    // which the caller holds.
    while let Some(heap) = unsafe { h.as_ref() } {
        ok &= f(heap);
        h = heap.next.load(Ordering::Relaxed);
    }
    ok
}

/// The main heap of the main subprocess (`heap_main`).
static HEAP_MAIN: Heap = Heap::new(subproc_main(), true, 0);

/// The main heap of the main subprocess (`_mi_subproc_heap_main` of
/// `_mi_subproc_main`).
#[inline]
pub fn heap_main() -> &'static Heap {
    &HEAP_MAIN
}

// ---------------------------------------------------------------------------
// Page queues
// ---------------------------------------------------------------------------

/// `mi_page_queue_t`: the pages of one bin.
pub struct PageQueue {
    first: Cell<Option<&'static Page>>,
    last: Cell<Option<&'static Page>>,
    count: Cell<usize>,
    block_size: usize,
    /// The bin (the queue's index in its theap).
    bin: usize,
    /// `xcollect_score`: how often collecting other threads' frees revived
    /// a page.
    xcollect_score: Cell<usize>,
}

impl PageQueue {
    const fn new(bin: usize) -> Self {
        Self {
            first: Cell::new(None),
            last: Cell::new(None),
            count: Cell::new(0),
            block_size: bin_size(bin),
            bin,
            xcollect_score: Cell::new(0),
        }
    }

    /// The first page.
    #[inline]
    pub fn first(&self) -> Option<&'static Page> {
        self.first.get()
    }

    /// The last page.
    #[inline]
    pub fn last(&self) -> Option<&'static Page> {
        self.last.get()
    }

    /// The pages in the queue.
    #[inline]
    pub fn count(&self) -> usize {
        self.count.get()
    }

    /// The block size of the bin.
    #[inline]
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// The bin.
    #[inline]
    pub fn bin(&self) -> usize {
        self.bin
    }

    /// `xcollect_score`.
    #[inline]
    pub fn xcollect_score(&self) -> usize {
        self.xcollect_score.get()
    }

    /// Raise `xcollect_score` by `inc`, saturating at `MI_XCOLLECT_SCORE_MAX`.
    #[inline]
    pub fn xcollect_score_add(&self, inc: usize) {
        self.xcollect_score
            .set((self.xcollect_score.get() + inc).min(XCOLLECT_SCORE_MAX));
    }

    /// Lower `xcollect_score` by one, if it is not zero.
    #[inline]
    pub fn xcollect_score_dec(&self) {
        self.xcollect_score
            .set(self.xcollect_score.get().saturating_sub(1));
    }

    /// `mi_page_queue_is_huge`.
    #[inline]
    pub fn is_huge(&self) -> bool {
        self.bin == BIN_HUGE
    }

    /// `mi_page_queue_is_full`.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.bin == BIN_FULL
    }

    /// `mi_page_queue_is_special`.
    #[inline]
    pub fn is_special(&self) -> bool {
        self.block_size > LARGE_MAX_OBJ_SIZE
    }

    /// `mi_page_queue_contains`.
    pub fn contains(&self, page: &Page) -> bool {
        let mut p = self.first();
        while let Some(q) = p {
            if ptr::eq(q, page) {
                return true;
            }
            p = q.next();
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Theap
// ---------------------------------------------------------------------------

/// `mi_theap_t`: a thread's heap. Not `Sync` (`Cell`s): it is used by its
/// thread alone, but for the registry links (atomics, under the heap's
/// lock). `#[repr(C)]`: the queues and the direct table first, the
/// statistics last, so that the paths through the queues address them
/// from the theap's start.
#[repr(C)]
pub struct Theap {
    /// `pages`: the page queues, one per bin.
    pages: [PageQueue; BIN_COUNT],
    /// `pages_free_direct`: for each word size up to `SMALL_WSIZE_MAX`, a
    /// page of that size class with a free block, or the empty page.
    pages_free_direct: Cell<[&'static Page; PAGES_DIRECT]>,
    /// `tld->thread_id`: the owner (0 for the empty theap).
    thread_id: usize,
    heap: &'static Heap,
    /// `generic_count`, `generic_collect_count`.
    generic_count: Cell<usize>,
    generic_collect_count: Cell<usize>,
    /// `page_count`: pages in the queues.
    page_count: Cell<usize>,
    /// `page_retired_min`, `page_retired_max`: the bins with retired pages.
    page_retired_min: Cell<usize>,
    page_retired_max: Cell<usize>,
    /// `page_full_retain`.
    page_full_retain: isize,
    /// `random`: page keys.
    random: Cell<RandomCtx>,
    /// `allow_page_reclaim`: the heap's `reclaim_on_free` is not negative.
    allow_page_reclaim: bool,
    /// `allow_page_abandon`: full pages leave the theap (not for a pinned
    /// theap, [`heap_theap_pin`]).
    allow_page_abandon: Cell<bool>,
    /// `tld->thread_seq`: where the thread starts its bitmap searches.
    tseq: usize,
    /// `tld->fork_epoch`: the fork epoch the owning thread lives in (a
    /// theap of another epoch is dead: its thread did not survive a fork).
    /// Written by the owner, read under the heap's lock.
    fork_epoch: AtomicUsize,
    /// `tnext`: the next theap of the same thread (its main theap first).
    tnext: Cell<Option<&'static Theap>>,
    /// `hnext`, `hprev`: the heap's registry (under its lock).
    hnext: AtomicPtr<Theap>,
    hprev: AtomicPtr<Theap>,
    /// The theap's own memory (`memid`), given back when it is freed.
    mem: Cell<(*mut u8, usize, MemId)>,
    /// `cookie`: the handle check ([`theap_cookie`]), 0 for the empty
    /// theap and once the theap is freed.
    cookie: AtomicUsize,
    /// The heaps the thread released (`mi_thread_heap_release`), in its
    /// main theap.
    released: Cell<*mut Released>,
    /// Held by a Rust heap handle ([`heap_theap_pin`]): [`thread_done`]
    /// abandons its pages and leaves it out of the thread's list but does
    /// not free it; [`theap_unpin_free`] does.
    pinned: Cell<bool>,
    /// `sample_countdown`: requested bytes left before the next sample
    /// (`sample.rs`).
    #[cfg(feature = "guarded")]
    pub(super) sample_countdown: Cell<usize>,
    /// `sample_rate`: the sampling rate in requested bytes (0: off).
    #[cfg(feature = "guarded")]
    pub(super) sample_rate: Cell<usize>,
    /// `sample_requested`: requested bytes beyond the countdown.
    #[cfg(feature = "guarded")]
    pub(super) sample_requested: Cell<u64>,
    /// `guarded_sample_rate`, `guarded_sample_countdown`.
    #[cfg(feature = "guarded")]
    pub(super) guarded_sample_rate: Cell<usize>,
    #[cfg(feature = "guarded")]
    pub(super) guarded_sample_countdown: Cell<usize>,
    /// `guarded_size_min`, `guarded_size_max`.
    #[cfg(feature = "guarded")]
    pub(super) guarded_size_min: Cell<usize>,
    #[cfg(feature = "guarded")]
    pub(super) guarded_size_max: Cell<usize>,
    /// `stats`: counted by the owner alone (`local`), moved into the
    /// heap's when the theap is collected or freed.
    stats: Stats,
}

impl Theap {
    /// Whether the theap's random context was seeded without the OS's
    /// entropy.
    #[cfg(test)]
    pub(crate) fn random_is_weak(&self) -> bool {
        let r = self.random.replace(RandomCtx::new());
        let weak = r.is_weak();
        self.random.set(r);
        weak
    }

    /// A theap of `heap` owned by `thread_id`, empty.
    const fn new(thread_id: usize, heap: &'static Heap, tseq: usize) -> Self {
        Self {
            pages_free_direct: Cell::new([&super::page::PAGE_EMPTY.0; PAGES_DIRECT]),
            pages: {
                let mut q = [const { PageQueue::new(0) }; BIN_COUNT];
                let mut i = 0;
                while i < BIN_COUNT {
                    q[i] = PageQueue::new(i);
                    i += 1;
                }
                q
            },
            thread_id,
            heap,
            generic_count: Cell::new(0),
            generic_collect_count: Cell::new(0),
            page_count: Cell::new(0),
            page_retired_min: Cell::new(BIN_FULL),
            page_retired_max: Cell::new(0),
            page_full_retain: PAGE_FULL_RETAIN,
            random: Cell::new(RandomCtx::new()),
            allow_page_reclaim: true,
            allow_page_abandon: Cell::new(PAGE_FULL_RETAIN >= 0),
            tseq,
            fork_epoch: AtomicUsize::new(0),
            tnext: Cell::new(None),
            hnext: AtomicPtr::new(ptr::null_mut()),
            hprev: AtomicPtr::new(ptr::null_mut()),
            mem: Cell::new((ptr::null_mut(), 0, MemId::none())),
            cookie: AtomicUsize::new(0),
            released: Cell::new(ptr::null_mut()),
            pinned: Cell::new(false),
            #[cfg(feature = "guarded")]
            sample_countdown: Cell::new(0),
            #[cfg(feature = "guarded")]
            sample_rate: Cell::new(0),
            #[cfg(feature = "guarded")]
            sample_requested: Cell::new(0),
            #[cfg(feature = "guarded")]
            guarded_sample_rate: Cell::new(0),
            #[cfg(feature = "guarded")]
            guarded_sample_countdown: Cell::new(0),
            #[cfg(feature = "guarded")]
            guarded_size_min: Cell::new(0),
            #[cfg(feature = "guarded")]
            guarded_size_max: Cell::new(0),
            stats: Stats::new(),
        }
    }

    /// `stats`: the theap's statistics, which its thread alone counts into
    /// (`local`).
    #[inline]
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// `allow_page_reclaim`.
    #[inline]
    pub fn allow_page_reclaim(&self) -> bool {
        self.allow_page_reclaim
    }

    /// `allow_page_abandon`.
    #[inline]
    pub fn allow_page_abandon(&self) -> bool {
        self.allow_page_abandon.get()
    }

    /// `tld->thread_seq`.
    #[inline]
    pub fn tseq(&self) -> usize {
        self.tseq
    }

    /// `tld->fork_epoch`.
    #[inline]
    pub fn fork_epoch(&self) -> usize {
        // Relaxed: set before the theap is attached (the heap's lock
        // publishes it), or by the fork child handler while the child has
        // one thread; read under the heap's lock.
        self.fork_epoch.load(Ordering::Relaxed)
    }

    /// The direct table, entry by entry.
    #[inline(always)]
    fn direct(&self) -> &[Cell<&'static Page>] {
        let t: &Cell<[&'static Page]> = &self.pages_free_direct;
        t.as_slice_of_cells()
    }

    /// The owning thread's id.
    #[inline(always)]
    pub fn thread_id(&self) -> usize {
        self.thread_id
    }

    /// `mi_theap_heap`.
    #[inline]
    pub fn heap(&self) -> &'static Heap {
        self.heap
    }

    /// `mi_theap_is_initialized`: not the empty theap.
    #[inline(always)]
    pub fn is_initialized(&self) -> bool {
        !ptr::eq(self, theap_empty())
    }

    /// `mi_theap_handle_is_valid` of an initialized theap: its cookie
    /// matches its address (`EFAULT` reported if not).
    pub fn handle_is_valid(&self) -> bool {
        let expected = theap_cookie(ptr::from_ref(self).addr());
        self.cookie.load(Ordering::Relaxed) == expected || theap_invalid(ptr::from_ref(self))
    }

    /// `mi_theap_should_sample`: the countdown does not cover `req_size`
    /// bytes. Always false without sampling (`MI_SAMPLE` 0).
    #[inline(always)]
    #[cfg_attr(
        not(feature = "guarded"),
        allow(clippy::unused_self, reason = "the countdown is `guarded`'s")
    )]
    pub fn should_sample(&self, req_size: usize) -> bool {
        #[cfg(feature = "guarded")]
        {
            #[allow(clippy::cast_possible_wrap, reason = "upstream's signed compare")]
            let r = (self.sample_countdown.get() as isize) < (req_size as isize);
            r
        }
        #[cfg(not(feature = "guarded"))]
        {
            let _ = req_size;
            false
        }
    }

    /// `mi_theap_get_free_small_page`: the direct page for `size` bytes,
    /// `size <= SMALL_SIZE_MAX`.
    #[inline(always)]
    pub fn free_small_page(&self, size: usize) -> &'static Page {
        match self.direct().get(wsize_from_size(size)) {
            Some(c) => c.get(),
            None => page_empty(),
        }
    }

    /// The page queue of `bin`.
    #[inline]
    pub fn queue(&self, bin: usize) -> &PageQueue {
        match self.pages.get(bin) {
            Some(q) => q,
            None => &self.pages[BIN_FULL],
        }
    }

    /// `mi_page_queue`: the queue for `size` bytes.
    #[inline]
    pub fn queue_for_size(&self, size: usize) -> &PageQueue {
        self.queue(bin(size))
    }

    /// `mi_theap_page_queue_of`.
    #[inline]
    pub fn queue_of(&self, page: &Page) -> &PageQueue {
        let b = if page.is_in_full() {
            BIN_FULL
        } else if page.is_huge() {
            BIN_HUGE
        } else {
            bin(page.block_size())
        };
        self.queue(b)
    }

    /// `page_count`.
    #[inline]
    pub fn page_count(&self) -> usize {
        self.page_count.get()
    }

    /// `generic_count`, incremented: true while under the admin threshold.
    #[inline]
    pub fn generic_count_inc(&self) -> bool {
        let c = self.generic_count.get() + 1;
        self.generic_count.set(c);
        c < 1000
    }

    /// `mi_malloc_generic_admin`'s counters: true when a collect is due.
    pub fn generic_admin(&self) -> Option<bool> {
        if self.generic_count.get() < 1000 {
            return None;
        }
        let total = self.generic_collect_count.get() + self.generic_count.get();
        self.generic_count.set(0);
        if total
            >= crate::options::option_get_clamp(crate::options::GENERIC_COLLECT, 1, 1_000_000)
                as usize
        {
            self.generic_collect_count.set(0);
            Some(true)
        } else {
            self.generic_collect_count.set(total);
            Some(false)
        }
    }

    /// `page_full_retain`.
    #[inline]
    pub fn page_full_retain(&self) -> isize {
        self.page_full_retain
    }

    /// `page_retired_min`, `page_retired_max`.
    #[inline]
    pub fn retired_range(&self) -> (usize, usize) {
        (self.page_retired_min.get(), self.page_retired_max.get())
    }

    /// Set the retired range.
    #[inline]
    pub fn set_retired_range(&self, min: usize, max: usize) {
        self.page_retired_min.set(min);
        self.page_retired_max.set(max);
    }

    /// `_mi_random_reinit_if_weak` of the theap's random context.
    pub fn random_reinit_if_weak(&self) {
        if self.is_initialized() {
            let mut r = self.random.replace(RandomCtx::new());
            r.reinit_if_weak();
            self.random.set(r);
        }
    }

    /// `_mi_theap_random_next`.
    pub fn random_next(&self) -> usize {
        let mut r = self.random.replace(RandomCtx::new());
        let v = r.next_usize();
        self.random.set(r);
        v
    }

    // -- queue operations (`page-queue.c`) ----------------------------------

    /// `mi_theap_queue_first_update`: point the direct entries of `pq`'s
    /// sizes at its first page.
    fn queue_first_update(&self, pq: &PageQueue) {
        let size = pq.block_size;
        if size > SMALL_SIZE_MAX {
            return;
        }
        let page = pq.first().unwrap_or_else(page_empty);
        let idx = wsize_from_size(size);
        let Some(slot) = self.direct().get(idx) else {
            return;
        };
        if ptr::eq(slot.get(), page) {
            return;
        }
        let start = if idx <= 1 {
            0
        } else {
            // The previous size; up to 3 previous bins share the bin.
            let b = bin(size);
            let mut prev = pq.bin.saturating_sub(1);
            while prev > 0 && bin(self.queue(prev).block_size) == b {
                prev -= 1;
            }
            (1 + wsize_from_size(self.queue(prev).block_size)).min(idx)
        };
        for slot in self.direct().get(start..=idx).unwrap_or(&[]) {
            slot.set(page);
        }
    }

    /// `mi_page_queue_remove`.
    pub fn queue_remove(&self, pq: &PageQueue, page: &'static Page) {
        let (prev, next) = (page.prev(), page.next());
        if let Some(p) = prev {
            p.set_next(next);
        }
        if let Some(n) = next {
            n.set_prev(prev);
        }
        if pq.last().is_some_and(|l| ptr::eq(l, page)) {
            pq.last.set(prev);
        }
        if pq.first().is_some_and(|f| ptr::eq(f, page)) {
            pq.first.set(next);
            self.queue_first_update(pq);
        }
        self.page_count.set(self.page_count.get().wrapping_sub(1));
        pq.count.set(pq.count.get().wrapping_sub(1));
        page.set_next(None);
        page.set_prev(None);
        page.set_in_full(false);
    }

    /// `mi_page_queue_push`.
    pub fn queue_push(&self, pq: &PageQueue, page: &'static Page) {
        page.set_in_full(pq.is_full());
        page.set_next(pq.first());
        page.set_prev(None);
        match pq.first() {
            Some(f) => f.set_prev(Some(page)),
            None => pq.last.set(Some(page)),
        }
        pq.first.set(Some(page));
        pq.count.set(pq.count.get() + 1);
        self.queue_first_update(pq);
        self.page_count.set(self.page_count.get() + 1);
    }

    /// `mi_page_queue_push_at_end`.
    pub fn queue_push_at_end(&self, pq: &PageQueue, page: &'static Page) {
        page.set_in_full(pq.is_full());
        page.set_prev(pq.last());
        page.set_next(None);
        match pq.last() {
            Some(l) => {
                l.set_next(Some(page));
                pq.last.set(Some(page));
            }
            None => {
                pq.first.set(Some(page));
                pq.last.set(Some(page));
            }
        }
        pq.count.set(pq.count.get() + 1);
        if pq.first().is_some_and(|f| ptr::eq(f, page)) {
            self.queue_first_update(pq);
        }
        self.page_count.set(self.page_count.get() + 1);
    }

    /// `mi_page_queue_enqueue_from_ex`: move `page` from `from` to `to`, at
    /// its end or front.
    pub fn queue_enqueue_from(
        &self,
        to: &PageQueue,
        from: &PageQueue,
        page: &'static Page,
        at_end: bool,
    ) {
        let (prev, next) = (page.prev(), page.next());
        if let Some(p) = prev {
            p.set_next(next);
        }
        if let Some(n) = next {
            n.set_prev(prev);
        }
        if from.last().is_some_and(|l| ptr::eq(l, page)) {
            from.last.set(prev);
        }
        if from.first().is_some_and(|f| ptr::eq(f, page)) {
            from.first.set(next);
            self.queue_first_update(from);
        }
        from.count.set(from.count.get().wrapping_sub(1));
        to.count.set(to.count.get() + 1);
        if at_end {
            page.set_prev(to.last());
            page.set_next(None);
            match to.last() {
                Some(l) => {
                    l.set_next(Some(page));
                    to.last.set(Some(page));
                }
                None => {
                    to.first.set(Some(page));
                    to.last.set(Some(page));
                    self.queue_first_update(to);
                }
            }
        } else {
            page.set_prev(None);
            page.set_next(to.first());
            match to.first() {
                Some(f) => f.set_prev(Some(page)),
                None => to.last.set(Some(page)),
            }
            to.first.set(Some(page));
            self.queue_first_update(to);
        }
        if !ptr::eq(to, from) {
            page.set_in_full(to.is_full());
        }
    }

    /// `mi_page_queue_move_to_front`.
    pub fn queue_move_to_front(&self, pq: &PageQueue, page: &'static Page) {
        if pq.first().is_some_and(|f| ptr::eq(f, page)) {
            return;
        }
        self.queue_enqueue_from(pq, pq, page, false);
    }

    /// `mi_page_queue_move_to_back`.
    pub fn queue_move_to_back(&self, pq: &PageQueue, page: &'static Page) {
        if pq.last().is_some_and(|l| ptr::eq(l, page)) {
            return;
        }
        self.queue_enqueue_from(pq, pq, page, true);
    }

    /// `mi_page_queue_rotate_to`: make `page` the first of a special queue,
    /// the pages before it moving to the back.
    pub fn queue_rotate_to(pq: &PageQueue, page: &'static Page) {
        let (Some(first), Some(last), Some(prev)) = (pq.first(), pq.last(), page.prev()) else {
            return;
        };
        last.set_next(Some(first));
        first.set_prev(Some(last));
        pq.last.set(Some(prev));
        prev.set_next(None);
        page.set_prev(None);
        pq.first.set(Some(page));
    }
}

/// A theap as a static: `Theap` holds `Cell`s, so it is not `Sync`.
struct EmptyTheap(Theap);

// SAFETY: the empty theap is never written. Every path that writes a theap
// first checks `is_initialized` (the allocation's generic path, which
// creates the thread's theap instead), and the free path writes the theap
// of a page, never the empty one; its direct entries point at the empty
// page, whose `free` is null.
unsafe impl Sync for EmptyTheap {}

/// `_mi_theap_empty`.
static THEAP_EMPTY: EmptyTheap = EmptyTheap(Theap::new(0, &HEAP_MAIN, 0));

/// The empty theap.
#[inline(always)]
pub fn theap_empty() -> &'static Theap {
    &THEAP_EMPTY.0
}

// ---------------------------------------------------------------------------
// The default and main theaps (`prim-tls.h`, `process.c`)
// ---------------------------------------------------------------------------

mod theap_tls {
    use super::Theap;
    use core::cell::Cell;
    use core::ptr::NonNull;

    // Pointers, not `&'static Theap`: a `const` initializer may not hold a
    // reference to the empty theap, whose `Cell`s are mutable memory, before
    // Rust 1.9x; the minimum Rust is older. A pointer costs no instruction.
    rs_thread_local! {
        static THEAP: Cell<NonNull<Theap>> = const { Cell::new(empty()) };
        static THEAP_MAIN: Cell<NonNull<Theap>> = const { Cell::new(empty()) };
        /// The last non-main theap created and its heap's expected cookie.
        static CACHED: Cell<(NonNull<Theap>, usize)> = const { Cell::new((empty(), 0)) };
    }

    const fn empty() -> NonNull<Theap> {
        match NonNull::new(core::ptr::from_ref(&super::THEAP_EMPTY.0).cast_mut()) {
            Some(p) => p,
            None => unreachable!(),
        }
    }

    /// The theap in a slot.
    #[inline(always)]
    fn load(slot: NonNull<Theap>) -> &'static Theap {
        // SAFETY: a slot holds the empty theap or a `&'static Theap` that
        // `set`, `set_main` or `cache` stored, cleared before it is freed.
        unsafe { slot.as_ref() }
    }

    #[inline(always)]
    pub fn get() -> &'static Theap {
        THEAP.with(|c| load(c.get()))
    }

    #[inline(always)]
    pub fn set(theap: &'static Theap) {
        THEAP.with(|c| c.set(NonNull::from(theap)));
    }

    #[inline(always)]
    pub fn cached() -> &'static Theap {
        CACHED.with(|c| load(c.get().0))
    }

    #[inline(always)]
    pub fn cached_cookie() -> usize {
        CACHED.with(|c| c.get().1)
    }

    pub fn cache(theap: &'static Theap, cookie: usize) {
        CACHED.with(|c| c.set((NonNull::from(theap), cookie)));
    }

    /// Address of this thread's slot.
    #[inline(always)]
    pub fn addr() -> usize {
        THEAP.with(|c| core::ptr::from_ref(c).addr())
    }

    #[inline]
    pub fn get_main() -> &'static Theap {
        THEAP_MAIN.with(|c| load(c.get()))
    }

    #[inline]
    pub fn set_main(theap: &'static Theap) {
        THEAP_MAIN.with(|c| c.set(NonNull::from(theap)));
    }
}

/// `_mi_theap_default`: the theap this thread's `malloc` allocates from:
/// its main theap, another theap of the thread ([`theap_set_default`]), or
/// the empty theap before the thread's first allocation (and after it is
/// done).
#[inline(always)]
pub fn theap_default() -> &'static Theap {
    theap_tls::get()
}

/// `_mi_theap_main`: this thread's theap of its subprocess's main heap, or
/// the empty theap before its first allocation (and after it is done).
/// The thread's other theaps follow it in its `tnext` list.
#[inline]
pub fn theap_main() -> &'static Theap {
    theap_tls::get_main()
}

/// `_mi_prim_thread_id`: the address of this thread's theap slot, non-zero,
/// unique among live threads, aligned (its low bits are free for the page
/// flags).
#[inline(always)]
pub fn thread_id() -> usize {
    theap_tls::addr()
}

// ---------------------------------------------------------------------------
// Handle cookies (`heap.h`)
// ---------------------------------------------------------------------------

/// `MI_COOKIE_TAG_HEAP`, `MI_COOKIE_TAG_THEAP`.
const COOKIE_TAG_HEAP: usize = 0x4EA9;
const COOKIE_TAG_THEAP: usize = 0x7EA9;

/// `process_key`: the key of the handle cookies, drawn on first use, odd.
static PROCESS_KEY: AtomicUsize = AtomicUsize::new(0);

/// The process key (`_mi_os_init`'s, here drawn on first use).
#[inline]
fn process_key() -> usize {
    // Acquire: pairs with the `Release` store of `process_key_init`, after
    // the process main heap's cookie.
    let k = PROCESS_KEY.load(Ordering::Acquire);
    if k != 0 { k } else { process_key_init() }
}

/// Draw the process key, and set the cookie of the process main heap (a
/// static, which no `link` initialises).
#[cold]
fn process_key_init() -> usize {
    static LOCK: Lock = Lock::new();
    let _g = LOCK.lock();
    let k = PROCESS_KEY.load(Ordering::Acquire);
    if k != 0 {
        return k;
    }
    let mut r = RandomCtx::new();
    r.init();
    let k = r.next_usize() | 1;
    HEAP_MAIN.cookie.store(
        handle_cookie(ptr::from_ref(&HEAP_MAIN).addr(), k, COOKIE_TAG_HEAP),
        Ordering::Relaxed,
    );
    PROCESS_KEY.store(k, Ordering::Release);
    k
}

/// `mi_handle_cookie`: a keyed MAC of a handle's address.
#[inline]
fn handle_cookie(addr: usize, key: usize, tag: usize) -> usize {
    // `mi_salt_of`.
    super::page::keyed_mac(addr, key ^ (tag << 3))
}

/// `mi_heap_cookie`.
#[inline]
pub(crate) fn heap_cookie(addr: usize) -> usize {
    handle_cookie(addr, process_key(), COOKIE_TAG_HEAP)
}

/// `mi_theap_cookie`.
#[inline]
pub(crate) fn theap_cookie(addr: usize) -> usize {
    handle_cookie(addr, process_key(), COOKIE_TAG_THEAP)
}

/// `_mi_heap_invalid`: report `EFAULT`; false.
#[cold]
fn heap_invalid(_heap: *const Heap) -> bool {
    crate::options::error_message(
        EFAULT,
        "invalid heap handle (the heap was deleted or the handle was corrupted)\n",
    );
    false
}

/// `_mi_theap_invalid`: report `EFAULT`; false.
#[cold]
fn theap_invalid(_theap: *const Theap) -> bool {
    crate::options::error_message(
        EFAULT,
        "invalid theap handle (the theap was deleted or the handle was corrupted)\n",
    );
    false
}

/// The heap a C handle names, if its cookie matches (`mi_heap_handle_is_valid`,
/// `EFAULT` reported if not): null, a deleted heap and most stray pointers
/// are refused.
///
/// # Safety
/// `p` is null or valid for reads of a [`Heap`]: a live or deleted heap
/// (whose memory is still mapped), or other aligned storage of that size permitting an atomic cookie load.
/// The reference is not used once the heap is deleted (a deleted heap is
/// refused, but a heap made later at the same address is accepted).
pub unsafe fn heap_from_ptr<'a>(p: *const Heap) -> Option<&'a Heap> {
    // SAFETY: the caller's contract is `heap_ptr_is_valid`'s.
    if !unsafe { heap_ptr_is_valid(p) } {
        heap_invalid(p);
        return None;
    }
    // SAFETY: a matching cookie is a heap's, live by the contract (a
    // deleted heap's cookie is cleared before its memory is given back).
    Some(unsafe { &*p })
}

/// The cookie at `p` matches its address (no report).
///
/// # Safety
/// As [`heap_from_ptr`].
pub(crate) unsafe fn heap_ptr_is_valid(p: *const Heap) -> bool {
    if p.is_null() {
        return false;
    }
    let expected = heap_cookie(p.addr());
    // SAFETY: by the contract, `p` is valid for reads of a `Heap`; only the
    // atomic cookie is read.
    unsafe { (*p).cookie.load(Ordering::Relaxed) == expected }
}

/// The theap a C handle names, if its cookie matches
/// (`mi_theap_handle_is_valid`, `EFAULT` reported if not), or the empty
/// theap.
///
/// # Safety
/// `p` is null or valid for reads of a [`Theap`], including an atomic cookie load.
/// The reference is used on
/// the theap's thread or, for [`theap_collect`](crate::mimalloc::theap_collect)
/// and [`theap_quiescent_abandon`], while that thread is quiescent (not in
/// the allocator); and not once the theap is freed ([`theap_delete`],
/// [`thread_done`], [`thread_heap_release`], or a delete of its heap seen
/// by its thread).
pub unsafe fn theap_from_ptr<'a>(p: *const Theap) -> Option<&'a Theap> {
    if ptr::eq(p, theap_empty()) {
        return Some(theap_empty());
    }
    // SAFETY: the caller's contract is `theap_ptr_is_valid`'s.
    if !unsafe { theap_ptr_is_valid(p) } {
        theap_invalid(p);
        return None;
    }
    // SAFETY: a matching cookie is a live theap's (it is cleared before the
    // theap's memory is given back); its use is the contract's.
    Some(unsafe { &*p })
}

/// The cookie at `p` matches its address (no report).
///
/// # Safety
/// As [`theap_from_ptr`].
pub(crate) unsafe fn theap_ptr_is_valid(p: *const Theap) -> bool {
    if p.is_null() {
        return false;
    }
    let expected = theap_cookie(p.addr());
    // SAFETY: by the contract, `p` is valid for reads of a `Theap`; only
    // the atomic cookie is read.
    unsafe { (*p).cookie.load(Ordering::Relaxed) == expected }
}

// ---------------------------------------------------------------------------
// Theap lifetime (`theap.c`, `process.c`)
// ---------------------------------------------------------------------------

/// The memory of a theap that left its heap and thread, not yet given
/// back (see [`PageMemory`](super::arena_page::PageMemory) for why the
/// release is a step of its own).
#[must_use = "the theap's memory leaks unless released"]
pub struct TheapMemory(&'static Subproc, *mut u8, usize, MemId);

impl TheapMemory {
    /// `mi_theap_free_mem`: give the memory back. No reference to the
    /// theap is used from here on.
    pub fn release(self) {
        // SAFETY: the raw parts of the claim `theap_new` made for the theap
        // in its heap's subprocess (recorded in its `mem`), taken back once:
        // `theap_take_memory` makes a `TheapMemory` once per theap, and it
        // has left every list before release.
        unsafe { arenas_free(self.0, self.1, self.2, self.3) };
    }
}

/// `_mi_theap_init` and `mi_theap_attach_to_heap`: a fresh theap of `heap`
/// for the calling thread, in arena memory of its own. `None` when out of
/// memory or when the heap is deleted. Not linked in the thread's list.
fn theap_new(
    heap: &'static Heap,
    tseq: usize,
    random: Option<RandomCtx>,
) -> Option<&'static Theap> {
    let size = core::mem::size_of::<Theap>().next_multiple_of(ARENA_MIN_OBJ_SIZE);
    let claim = arenas_alloc(heap.subproc(), size, true, false, None, tseq)?;
    if claim.size() < core::mem::size_of::<Theap>()
        || !claim
            .ptr()
            .addr()
            .is_multiple_of(core::mem::align_of::<Theap>())
    {
        claim.release();
        return None;
    }
    let (p, size, memid) = claim.into_raw_parts();
    let slot = p.cast::<Theap>();
    // SAFETY: `slot` is the start of committed arena memory this thread
    // just claimed, large and aligned enough for a `Theap` (checked), given
    // back only by `TheapMemory::release` once the theap left its heap's
    // registry and its thread's list (`theap_free`, `thread_done`): writing
    // it and lending it as `&'static` aliases nothing, and no reference is
    // used past the release.
    let theap: &'static Theap = unsafe {
        slot.write(Theap {
            allow_page_reclaim: heap.reclaim_on_free() >= 0,
            // A pool worker gives full pages up sooner.
            page_full_retain: if in_threadpool() {
                PAGE_FULL_RETAIN / 4
            } else {
                PAGE_FULL_RETAIN
            },
            fork_epoch: AtomicUsize::new(fork_epoch()),
            ..Theap::new(thread_id(), heap, tseq)
        });
        &*slot
    };
    theap.mem.set((p, size, memid));
    theap
        .cookie
        .store(theap_cookie(slot.addr()), Ordering::Relaxed);
    heap.subproc().stats.theaps.increase(1, false);
    if super::page::ENCODE_FREELIST || super::page::GUARDED {
        let r = random.unwrap_or_else(|| {
            let mut r = RandomCtx::new();
            r.init();
            r
        });
        theap.random.set(r);
    }
    // Needs `random`.
    #[cfg(feature = "guarded")]
    super::sample::theap_guarded_init(theap);
    if !heap.attach(theap) {
        theap_take_memory(theap).release();
        return None;
    }
    Some(theap)
}

/// Take a theap's memory and merge its statistics before detaching it:
/// the last detach can let another thread finish the heap immediately.
fn theap_take_memory(theap: &Theap) -> TheapMemory {
    theap_merge_stats(theap);
    theap.cookie.store(0, Ordering::Relaxed);
    theap.heap.subproc().stats.theaps.decrease(1, false);
    let (p, size, memid) = theap.mem.replace((ptr::null_mut(), 0, MemId::none()));
    TheapMemory(theap.heap.subproc(), p, size, memid)
}

/// `tld->thread_seq`'s source.
static THREAD_SEQ: AtomicUsize = AtomicUsize::new(0);

/// `_mi_thread_init`: create this thread's main theap, in the main heap of
/// the main subprocess, and make it the default. `None` when out of memory
/// (the slots keep the empty theap, and a later call retries).
#[cold]
pub fn thread_init() -> Option<&'static Theap> {
    thread_init_with_heap(heap_main())
}

/// `_mi_thread_init_with_heap`: as [`thread_init`], in `heap_main`, the
/// main heap of the subprocess the thread joins. The main theap if the
/// thread has one already.
#[cold]
pub fn thread_init_with_heap(heap_main: &'static Heap) -> Option<&'static Theap> {
    super::process::process_init();
    let current = theap_main();
    if current.is_initialized() {
        return Some(current);
    }
    let tseq = THREAD_SEQ.fetch_add(1, Ordering::Relaxed);
    let theap = theap_new(heap_main, tseq, None)?;
    theap_tls::set_main(theap);
    theap_tls::set(theap);
    theap.heap.subproc().stats.threads.increase(1, false);
    thread_done_arm();
    // With the theap in place: registering may allocate.
    super::fork::fork_init();
    // In a forked child, a dead theap may have this thread's id.
    fork_child_try_collect();
    Some(theap)
}

/// `_mi_fork_child`'s part for the forking thread, which survives: its
/// theaps move to the child's epoch, and their page keys are drawn anew
/// (as `init::fork_child_reset_rngs`), so that children forked from one
/// parent do not repeat its key stream.
#[cfg(all(unix, not(miri)))]
pub(crate) fn thread_fork_child(epoch: usize) {
    let mut t = Some(theap_main()).filter(|t| t.is_initialized());
    while let Some(theap) = t {
        theap.fork_epoch.store(epoch, Ordering::Relaxed);
        if super::page::ENCODE_FREELIST {
            let mut r = theap.random.replace(RandomCtx::new());
            r.init_in_fork_child();
            theap.random.set(r);
        }
        t = theap.tnext.get();
    }
}

/// Allocate on a hit in this thread's heap cache. Only compare the address
/// supplied by C. The attached theap keeps the heap live, and its cookie
/// must still match (a delete clears it). A miss takes the checked lookup.
#[inline(always)]
pub fn heap_malloc_zero_cached(p: *const Heap, size: usize, zero: bool) -> Option<*mut u8> {
    let t = theap_tls::cached();
    // As in handle_is_valid, the cookie guards identity, not publication.
    if !ptr::eq(p, t.heap)
        || t.heap.cookie.load(Ordering::Relaxed) != theap_tls::cached_cookie()
        || size > SMALL_SIZE_MAX
    {
        return None;
    }
    // The empty sentinel has no free blocks. A miss always takes the
    // normal checked path, even before the main cookie is initialized.
    super::alloc::theap_malloc_small_zero(t, super::alloc::small_padded(size), zero)
}

/// `_mi_heap_theap_peek`: this thread's theap of `heap`, if it has one.
pub fn heap_theap_peek(heap: &Heap) -> Option<&'static Theap> {
    let mut t = Some(theap_main()).filter(|t| t.is_initialized());
    while let Some(theap) = t {
        if ptr::eq(theap.heap, heap) {
            return Some(theap);
        }
        t = theap.tnext.get();
    }
    None
}

/// `_mi_heap_theap`: this thread's theap of `heap`, created on first use.
/// `None` when out of memory, when the heap is deleted, or when the thread
/// released it ([`thread_heap_release`]).
#[inline]
pub fn heap_theap(heap: &'static Heap) -> Option<&'static Theap> {
    if let Some(t) = heap_theap_peek(heap) {
        return Some(t);
    }
    heap_theap_init(heap)
}

/// `_mi_heap_theap_get_or_init`'s creation: a theap of `heap` for the
/// calling thread, after its theaps of deleted heaps are freed.
#[cold]
fn heap_theap_init(heap: &'static Heap) -> Option<&'static Theap> {
    let main = thread_init()?;
    if heap.is_main() {
        return Some(main);
    }
    if heap_is_released(main, heap) {
        return None;
    }
    thread_reap_deleted(ptr::null());
    // Keys split from the main theap's, as `_mi_random_split`.
    let random = if super::page::ENCODE_FREELIST {
        let mut r = main.random.replace(RandomCtx::new());
        let mut split = RandomCtx::new();
        r.split(&mut split);
        main.random.set(r);
        Some(split)
    } else {
        None
    };
    let theap = theap_new(heap, main.tseq, random)?;
    theap.tnext.set(main.tnext.get());
    main.tnext.set(Some(theap));
    theap_tls::cache(theap, heap_cookie(ptr::from_ref(heap).addr()));
    Some(theap)
}

/// Unlink `theap` (not the main theap) from the calling thread's list.
fn thread_unlink(theap: &Theap) {
    if ptr::eq(theap_tls::cached(), theap) {
        theap_tls::cache(theap_empty(), 0);
    }
    let mut prev = theap_main();
    while let Some(t) = prev.tnext.get() {
        if ptr::eq(t, theap) {
            prev.tnext.set(theap.tnext.get());
            theap.tnext.set(None);
            return;
        }
        prev = t;
    }
}

/// `_mi_theap_release` of a theap of the calling thread that is not its
/// main theap: its pages abandoned (their blocks stay valid), it leaves the
/// thread's list and its heap's registry, and is freed. The default goes
/// back to the main theap if it was this one. The last theap of a deleted
/// heap finishes the heap ([`heap_finish`](super::heap::heap_finish)).
///
/// Takes a pointer: the theap and possibly its heap are freed before the
/// call returns.
fn theap_free(p: ptr::NonNull<Theap>) {
    let (mem, finish) = {
        // SAFETY: a theap of the calling thread, in its list or pinned
        // (`theap_unpin_free`), live until its memory is released below,
        // after this borrow.
        let theap: &'static Theap = unsafe { p.as_ref() };
        if ptr::eq(theap_default(), theap) {
            theap_tls::set(theap_main());
        }
        super::pages::theap_abandon_owned_pages(theap);
        thread_unlink(theap);
        let mem = theap_take_memory(theap);
        (mem, theap.heap.detach_last(theap))
    };
    mem.release();
    if let Some((heap, finish)) = finish {
        super::heap::heap_finish(heap, finish);
    }
}

/// Free the calling thread's theaps of deleted heaps, but `keep`: another
/// thread deleted or destroyed their heap while they were attached.
pub(crate) fn thread_reap_deleted(keep: *const Theap) {
    let mut t = Some(theap_main())
        .filter(|t| t.is_initialized())
        .and_then(|m| m.tnext.get());
    while let Some(theap) = t {
        t = theap.tnext.get();
        if theap.heap.is_deleted() && !ptr::eq(theap, keep) {
            theap_free(ptr::NonNull::from(theap));
        }
    }
}

/// `_mi_theap_release` of the calling thread's theap of `heap` (not a main
/// heap), if it has one.
pub fn heap_release_theap(heap: &Heap) {
    if heap.is_main() || super::visit::refuse_in_callback() {
        return;
    }
    if let Some(theap) = heap_theap_peek(heap) {
        theap_free(ptr::NonNull::from(theap));
    }
}

/// A heap the thread released ([`thread_heap_release`]): its address and
/// sequence number (which a later heap at the same address does not
/// share). A block of the thread's main theap, in its `released` list.
struct Released {
    heap: usize,
    seq: usize,
    next: *mut Released,
}

/// The thread released `heap`.
fn heap_is_released(main: &Theap, heap: &Heap) -> bool {
    let (addr, seq) = (ptr::from_ref(heap).addr(), heap.seq());
    let mut r = main.released.get();
    // SAFETY: the nodes are blocks that `released_push` wrote and only
    // `released_clear` frees, both on this thread (the list's owner).
    while let Some(n) = unsafe { r.as_ref() } {
        if n.heap == addr && n.seq == seq {
            return true;
        }
        r = n.next;
    }
    false
}

/// Record `heap` as released by the thread. False when out of memory.
fn released_push(main: &'static Theap, heap: &Heap) -> bool {
    let p = super::alloc::theap_malloc_zero(main, core::mem::size_of::<Released>(), false)
        .cast::<Released>();
    if p.is_null() || !p.is_aligned() {
        return false;
    }
    let node = Released {
        heap: ptr::from_ref(heap).addr(),
        seq: heap.seq(),
        next: main.released.get(),
    };
    // SAFETY: a fresh block of at least `size_of::<Released>()` bytes,
    // aligned (checked), this thread's alone.
    unsafe { p.write(node) };
    main.released.set(p);
    true
}

/// Free the thread's `released` list.
fn released_clear(main: &Theap) {
    let mut r = main.released.replace(ptr::null_mut());
    while !r.is_null() {
        // SAFETY: a node `released_push` wrote, unlinked above and freed
        // once, here.
        unsafe {
            let next = (*r).next;
            super::alloc::free(r.cast());
            r = next;
        }
    }
}

/// `mi_thread_heap_release`: the calling thread gives its theap of `heap`
/// up (its pages abandoned, their blocks still valid) and allocates from
/// the heap no more, from now on: a later allocation from it fails, even
/// when the thread never used the heap before. A thread that is done and
/// starts over can use it again.
pub fn thread_heap_release(heap: &Heap) {
    if !heap.handle_is_valid() || super::visit::refuse_in_callback() {
        return;
    }
    if heap.is_main() {
        crate::options::warning_message("cannot release the main heap\n");
        return;
    }
    let Some(main) = thread_init() else {
        return;
    };
    if heap_is_released(main, heap) {
        return;
    }
    heap_release_theap(heap);
    if !released_push(main, heap) {
        crate::options::error_message(ENOMEM, "unable to record a released heap\n");
    }
}

/// `mi_theap_init` (`alloc-generic.c`): the theap a generic allocation
/// through `theap`, uninitialised or of a deleted heap, goes on with. For
/// the thread's default, its main theap (made first if needed); a default
/// of a heap another thread deleted is replaced by the main theap. For
/// another theap, none: the allocation fails.
#[cold]
pub fn theap_init_default(theap: &'static Theap) -> Option<&'static Theap> {
    if !ptr::eq(theap, theap_default()) {
        return None;
    }
    if theap.is_initialized() {
        let main = theap_main();
        theap_tls::set(main);
        return Some(main);
    }
    thread_init()
}

/// `mi_theap_get_default`: the theap this thread's `malloc` allocates
/// from, the thread initialised first. `None` when out of memory.
pub fn theap_get_default() -> Option<&'static Theap> {
    let t = theap_default();
    if t.is_initialized() {
        Some(t)
    } else {
        thread_init()
    }
}

/// The calling thread's theap at `theap`: its main theap or one in its
/// list. Compares addresses only.
fn thread_theap_find(theap: *const Theap) -> Option<&'static Theap> {
    let mut t = Some(theap_main()).filter(|t| t.is_initialized());
    while let Some(x) = t {
        if ptr::eq(x, theap) {
            return Some(x);
        }
        t = x.tnext.get();
    }
    None
}

/// `mi_theap_set_default`: make `theap` the theap this thread's `malloc`
/// allocates from (`None`: the main theap). Nothing changes if it is not a
/// theap of the calling thread, or its heap is deleted. The previous
/// default; `None` when out of memory.
pub fn theap_set_default(theap: Option<&Theap>) -> Option<&'static Theap> {
    let previous = theap_get_default()?;
    let new = match theap {
        None => Some(theap_main()),
        Some(t) => thread_theap_find(t).filter(|t| t.handle_is_valid()),
    };
    if let Some(t) = new.filter(|t| !t.heap.is_deleted()) {
        theap_tls::set(t);
    }
    Some(previous)
}

/// `mi_theap_delete`: free a theap of the calling thread, its pages
/// abandoned (their blocks stay valid; the heap stays); for the main
/// theap, only abandon its pages. Nothing but a verbose message if
/// `theap` is not one of the thread's.
pub fn theap_delete(theap: *const Theap) {
    let main = theap_main();
    if !main.is_initialized() || super::visit::refuse_in_callback() {
        crate::options::warning_message("cannot delete a theap on an uninitialized thread\n");
        return;
    }
    match thread_theap_find(theap) {
        Some(t) if ptr::eq(t, main) => {
            super::pages::theap_abandon_owned_pages(main);
            theap_merge_stats(main);
        }
        Some(t) => theap_free(ptr::NonNull::from(t)),
        None => crate::options::verbose_message(format_args!(
            "theap {theap:p} is no longer owned by this thread\n"
        )),
    }
}

/// `mi_theap_quiescent_abandon`: abandon the theap's pages (their blocks
/// stay valid); the theap stays, for later allocations. On another thread
/// than the theap's, that thread is quiescent (see [`theap_from_ptr`]).
pub fn theap_quiescent_abandon(theap: &Theap) {
    if !theap.is_initialized() || !theap.handle_is_valid() {
        return;
    }
    super::pages::theap_abandon_owned_pages(theap);
    theap_merge_stats(theap);
}

/// `_mi_theap_merge_stats`: move a theap's statistics into its heap's.
pub fn theap_merge_stats(theap: &Theap) {
    if theap.is_initialized() {
        stats_merge_into(&theap.heap.stats, &theap.stats);
    }
}

/// `mi_theap_of_page`: the calling thread's theap of the page's heap, if
/// it has one, which the page's statistics count into (the page's own
/// theap when the thread owns the page: a thread has one theap per heap).
pub fn page_theapx(page: &Page) -> Option<&'static Theap> {
    heap_theap_peek(super::arena_abandon::page_heap(page))
}

/// The `mi_theapx_stat_*` target: `theapx`'s statistics (counted
/// `local`), or `heap`'s.
#[inline]
pub fn theapx_stats<'a>(theapx: Option<&'a Theap>, heap: &'a Heap) -> (&'a Stats, bool) {
    match theapx {
        Some(t) => (&t.stats, true),
        None => (&heap.stats, false),
    }
}

/// `_mi_thread_done`: abandon the pages of every theap of the calling
/// thread and free them; the thread's slots go back to the empty theap. A
/// later allocation starts the thread over.
pub fn thread_done() {
    let main = theap_main();
    if !main.is_initialized() || super::visit::refuse_in_callback() {
        return;
    }
    theap_tls::set(main);
    while let Some(t) = main.tnext.get() {
        if t.pinned.get() {
            super::pages::theap_abandon_owned_pages(t);
            thread_unlink(t);
        } else {
            theap_free(ptr::NonNull::from(t));
        }
    }
    released_clear(main);
    super::pages::theap_abandon_owned_pages(main);
    main.heap.subproc().stats.threads.decrease(1, false);
    {
        let _g = main.heap.theaps_lock();
        main.heap.detach_locked(main);
    }
    theap_tls::set(theap_empty());
    theap_tls::set_main(theap_empty());
    theap_take_memory(main).release();
}

rs_thread_local! {
    /// `tld->is_in_threadpool`.
    static IN_THREADPOOL: Cell<bool> = const { Cell::new(false) };
}

/// `tld->is_in_threadpool`: the calling thread is a pool worker
/// ([`set_in_threadpool`]).
pub fn in_threadpool() -> bool {
    IN_THREADPOOL.with(Cell::get)
}

/// `mi_thread_set_in_threadpool`'s mark on the calling thread.
pub fn set_in_threadpool() {
    IN_THREADPOOL.with(|c| c.set(true));
}

/// [`heap_theap`] of a heap other than a main heap, pinned for a Rust
/// heap handle that keeps it until [`theap_unpin_free`]: [`thread_done`]
/// abandons its pages but does not free it, and it allocates afterwards
/// as before. It keeps its full pages in its full queue (no
/// `allow_page_abandon`), so that every page it holds is in its queues.
/// `None` as [`heap_theap`], for a main heap, or for a theap pinned
/// already.
pub fn heap_theap_pin(heap: &'static Heap) -> Option<&'static Theap> {
    if heap.is_main() {
        return None;
    }
    let theap = heap_theap(heap)?;
    if theap.pinned.replace(true) {
        return None;
    }
    theap.allow_page_abandon.set(false);
    Some(theap)
}

/// Free a theap [`heap_theap_pin`] gave, whether or not the thread still
/// lists it (after [`thread_done`]): its pages are abandoned, and a
/// deleted heap whose last theap it was is finished.
///
/// # Safety
/// `theap` came from [`heap_theap_pin`] on the calling thread, and is not
/// used afterwards.
pub unsafe fn theap_unpin_free(theap: &'static Theap) {
    theap.pinned.set(false);
    theap_free(ptr::NonNull::from(theap));
}

/// Leave the calling thread with the empty theap in both slots, its
/// theaps forgotten, without touching them (their memory is gone,
/// `subprocs_unsafe_destroy_all`): its exit and a later allocation see an
/// uninitialised thread.
pub(crate) fn thread_forget() {
    theap_tls::set(theap_empty());
    theap_tls::set_main(theap_empty());
}

/// Ask for [`thread_done`] at the calling thread's exit.
fn thread_done_arm() {
    if let Some(slot) = done_slot() {
        slot.set(ptr::without_provenance_mut(1));
    }
}

/// The TLS slot whose destructor runs [`thread_done`] (`_mi_prim_thread_init_auto_done`);
/// made at its first use. `None` if the OS has no slot left (the thread's
/// theaps then leak at its exit, their pages owned by a dead id).
fn done_slot() -> Option<crate::prim::TlsSlot> {
    static RAW: AtomicUsize = AtomicUsize::new(0);
    static LOCK: Lock = Lock::new();
    let mut raw = RAW.load(Ordering::Acquire);
    if raw == 0 {
        let _g = LOCK.lock();
        raw = RAW.load(Ordering::Acquire);
        if raw == 0 {
            // SAFETY: `thread_done_cb` ignores the slot's value and only
            // ends the calling thread's use of the v3 core, sound at any
            // thread exit; the slot does not leave this function.
            let slot = unsafe { crate::prim::TlsSlot::new(Some(thread_done_cb)) }?;
            raw = slot.into_raw() + 1; // 0 is the unset sentinel.
            RAW.store(raw, Ordering::Release);
        }
    }
    // SAFETY: `raw - 1` is the `into_raw` of the slot made above.
    Some(unsafe { crate::prim::TlsSlot::from_raw(raw - 1) })
}

#[cfg(all(windows, not(miri)))]
unsafe extern "system" fn thread_done_cb(_v: *const core::ffi::c_void) {
    // At process exit the other threads are gone wherever they stood (a
    // lock held among them): there is nothing to give back to.
    if crate::prim::process_exiting() {
        return;
    }
    thread_done();
}

#[cfg(any(not(windows), miri))]
unsafe extern "C" fn thread_done_cb(_v: *mut core::ffi::c_void) {
    thread_done();
}

#[cfg(test)]
mod tests;
