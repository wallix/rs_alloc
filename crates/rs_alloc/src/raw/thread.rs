//! The calling thread's right to its own allocator state: its heaps, and
//! through them its thread-local data (`Tld`: the span queues, the
//! segments whose `thread_id` is the thread's, the statistics).
//!
//! Three views of a heap box, kept apart:
//! - [`TlsHeap`], what the default-heap slot holds: the thread's heap box or
//!   the shared empty sentinel (`_mi_heap_empty`). Read-only: it has no way
//!   to a `&mut Heap`, and the malloc fast path reads its direct table
//!   through it, whatever it is;
//! - [`ThreadHeap`], a real heap box of the calling thread, not yet entered;
//! - the remote view, [`HeapBox::delayed`], the one field another thread
//!   touches (an atomic list, `crate::page::DelayedList`).
//!
//! An [`Owner`] token is minted once per allocator entry
//! ([`ThreadHeap::enter`]) and stands for the thread's `Tld`. Its lifetime
//! is generative (invariant, chosen by the entry), so a heap handle of one
//! entry ([`OwnedHeap`]) cannot be used with the token of another; it is
//! zero-sized, not `Copy`, and neither `Send` nor `Sync`. A `&mut Heap` is
//! made from a `&mut Owner` only, so one token gives one heap at a time, or
//! one and another shared ([`Owner::heap_and_peer`]): exclusivity covers
//! every heap of the thread and the `Tld` they share, which only a
//! `&mut Heap` lends, not only the thread. Every
//! `&mut Heap` of the allocator comes from here; the methods of `Heap` rely
//! on it instead of an "owner thread" contract of their own.
//!
//! The write right ends with the borrow of the token. The deferred-free
//! hook is fired when the entry that found it due ends, once the token is
//! gone (`options::mark_deferred`); the entry reads no heap afterwards,
//! since the hook may end the thread's heaps.
//! An error reported, or a line written for the output hook (`out_fmt`),
//! under a token reaches the registered hook when the entry ends
//! (`options::under_token`): a hook that allocated there re-entered a heap
//! the token borrows. One found under a page view with no token (the malloc
//! fast path's pop, a free's checks) waits for the end of the thread's next
//! token entry (`options::error_deferred`). A block visitor runs between
//! borrows of the heap it walks (`Heap::visit_blocks`).
//!
//! The fast paths take no token ([`TlsHeap::pop_direct`],
//! `LocalFree::free`), and a release build does not refuse them under one:
//! the pop reads the heap's direct table and a free that empties a page
//! writes the heap's retired range, which a `&mut Heap` of the entry
//! covers. So code that runs under the token makes no allocator entry.
//! That code is the crate's own: the closures of [`ThreadHeap::enter`],
//! and the hooks run once the token is gone. It is an invariant of the
//! crate, not of a type: a check on the fast paths costs instructions on
//! every allocation and free. Debug and `debug_checks` builds make it
//! (`options::debug_no_token`, `tests/token_fast_path.rs`), so every test,
//! Miri and loom run aborts on such an entry.
//!
//! ```
//! use rs_alloc::testing::thread::ThreadHeap;
//! let th = ThreadHeap::current().unwrap();
//! // SAFETY: the closure makes no allocator entry.
//! let n = unsafe { th.enter_unsealed(|mut o, h| o.heap(h).stats().allocs) };
//! # let _ = n;
//! ```
//!
//! The token does not cross threads:
//!
//! ```compile_fail,E0277
//! use rs_alloc::testing::thread::{Owner, ThreadHeap};
//! fn send<T: Send>(_: T) {}
//! let th = ThreadHeap::current().unwrap();
//! unsafe { th.enter_unsealed(|o, _| send(o)) };
//! ```
//!
//! A heap handle does not outlive its entry:
//!
//! ```compile_fail
//! use rs_alloc::testing::thread::ThreadHeap;
//! let th = ThreadHeap::current().unwrap();
//! let h = unsafe { th.enter_unsealed(|_, h| h) };
//! ```
//!
//! nor serves the token of another entry:
//!
//! ```compile_fail,E0521
//! use rs_alloc::testing::thread::ThreadHeap;
//! let th = ThreadHeap::current().unwrap();
//! // The nesting does not compile (and would abort at run time).
//! unsafe { th.enter_unsealed(|_, h| th.enter_unsealed(|mut o2, _| { o2.heap(h); })) };
//! ```
//!
//! A page or segment view lives in a [`Region`](crate::raw::page::Region) borrowed from the entry's
//! [`Release`], so none survives a release operation:
//!
//! ```compile_fail,E0502
//! use rs_alloc::testing::segment::{SegmentsTld, segments_page_find_and_allocate};
//! use rs_alloc::testing::thread::ThreadHeap;
//! let th = ThreadHeap::current().unwrap();
//! unsafe { th.enter_unsealed(|mut o, h| {
//!     let (heap, mut rel) = o.heap_rel(h);
//!     let mut tld = SegmentsTld::new();
//!     let p = segments_page_find_and_allocate(rel.region(), 1, -1, &mut tld);
//!     heap.collect(rel.reborrow(), true); // may free `p`'s segment
//!     let _ = p.map(|p| p.block_size());
//! }) };
//! ```
//!
//! nor leaves its entry, a walk of the heap's queues included
//! (`Heap::find_queued`, which `mi_heap_check_owned` uses):
//!
//! ```compile_fail,E0515
//! use rs_alloc::testing::thread::ThreadHeap;
//! let th = ThreadHeap::current().unwrap();
//! let page = unsafe { th.enter_unsealed(|mut o, h| {
//!     let (heap, rel) = o.heap_rel(h);
//!     heap.find_queued(rel.region(), |_| true)
//! }) };
//! ```
//!
//! and the right is not copied:
//!
//! ```compile_fail,E0382
//! use rs_alloc::testing::thread::ThreadHeap;
//! let th = ThreadHeap::current().unwrap();
//! unsafe { th.enter_unsealed(|mut o, h| {
//!     let (heap, rel) = o.heap_rel(h);
//!     let copy = rel;
//!     heap.collect(rel, true);
//!     heap.collect(copy, true);
//! }) };
//! ```
//!
//! The sentinel cannot be written: a [`TlsHeap`] has no way to a heap.
//!
//! ```compile_fail,E0599
//! use rs_alloc::testing::thread::TlsHeap;
//! let tls = TlsHeap::current();
//! unsafe { tls.enter_unsealed(|mut o, h| o.heap(h).stats()) };
//! ```

use core::marker::PhantomData;
use core::sync::atomic::Ordering;

use crate::heap::Heap;
use crate::init::{self, HeapBox};
use crate::raw::live::{Freeing, LocalFree, LocalPage};
use crate::raw::page::{DirectView, Release};

/// The brand of one entry: invariant in `'id`.
type Brand<'id> = PhantomData<fn(&'id ()) -> &'id ()>;

/// The default heap of the calling thread as its TLS slot holds it (or
/// another heap box of the thread, see [`from_raw`](Self::from_raw)): a
/// heap box of the thread, or the shared empty sentinel. Read-only, and
/// neither `Send` nor `Sync`.
#[derive(Clone, Copy)]
pub struct TlsHeap(*mut HeapBox);

impl TlsHeap {
    /// The slot's value: one TLS load.
    #[inline(always)]
    pub fn current() -> TlsHeap {
        TlsHeap(init::prim_get_default_heap())
    }

    /// The view of `hb`.
    ///
    /// # Safety
    /// `hb` is a live heap box of the calling thread, or the sentinel, and
    /// stays live while the view is used.
    #[inline(always)]
    pub unsafe fn from_raw(hb: *mut HeapBox) -> TlsHeap {
        TlsHeap(hb)
    }

    /// The box, for its address.
    #[inline(always)]
    pub fn as_ptr(self) -> *mut HeapBox {
        self.0
    }

    /// Entry `wsize` of the direct table: a live page of the heap, or the
    /// empty page, whose free list is null. The sentinel's entries are all
    /// the empty page, so a pop from the result fails before it writes.
    /// Private: the view has the lifetime its caller gives it, and is used
    /// at once.
    #[inline(always)]
    fn direct<'a>(self, wsize: usize) -> DirectView<'a> {
        crate::options::debug_no_token();
        // SAFETY: the slot holds the thread's live heap box or the immortal
        // sentinel (a box stops being the default before it is freed), so
        // the table is mapped and initialised. A raw read: no reference to
        // the heap is formed, and the sentinel is never written.
        let page = unsafe { (*(*self.0).heap.get()).direct.0[wsize] };
        DirectView::of_entry(page)
    }

    /// Count the block of `size` bytes that a pop from this box's table
    /// returned (`Heap::stat_alloc_fast`).
    #[inline(always)]
    fn count_direct(self, size: usize) {
        // SAFETY: the block came from a page of the box's table, which
        // holds only the empty page in the sentinel: the box is a real
        // heap of the calling thread, live (`TlsHeap`), and no reference
        // to it is live on the fast path that reads its table.
        unsafe { (*(*self.0).heap.get()).stat_alloc_fast(size) };
    }

    /// `mi_heap_malloc_small_zero`'s pop: a block of `padsize` bytes (the
    /// request `size` with its padding) off entry `wsize` of the direct
    /// table ([`DirectView::malloc_zero`]), counted on the heap; null when
    /// the entry has no free block, always on the sentinel. The entry is
    /// read and used here, so no view of it outlives its page.
    #[inline(always)]
    pub fn pop_direct(self, wsize: usize, padsize: usize, size: usize, zero: bool) -> *mut u8 {
        let b = self.direct(wsize).malloc_zero(padsize, zero);
        if !b.is_null() {
            self.count_direct(size);
        }
        b
    }

    /// [`pop_direct`](Self::pop_direct) when the block at the head of the
    /// entry's free list, `offset` bytes in, is aligned to `mask + 1`
    /// (`mi_heap_malloc_zero_aligned_at`'s peek); null otherwise.
    #[inline(always)]
    pub fn pop_direct_aligned(
        self,
        wsize: usize,
        padsize: usize,
        size: usize,
        zero: bool,
        offset: usize,
        mask: usize,
    ) -> *mut u8 {
        let p = self.direct(wsize);
        let b = p.free_head();
        if b.is_null() || b.addr().wrapping_add(offset) & mask != 0 {
            return core::ptr::null_mut();
        }
        let b = p.malloc_zero(padsize, zero);
        if !b.is_null() {
            self.count_direct(size);
        }
        b
    }

    /// This box as a [`ThreadHeap`], unless it is the sentinel (the thread
    /// has no heap yet).
    #[inline(always)]
    pub fn initialized(self) -> Option<ThreadHeap> {
        (self.0 != init::empty_heap_box_ptr()).then_some(ThreadHeap(self.0))
    }

    /// The thread's heap: this box, or a new one when this is the
    /// sentinel (`mi_heap_is_initialized`, then `mi_thread_init`). `None`
    /// when the OS refuses the memory; the slot then keeps the sentinel, so
    /// a later call tries again.
    #[inline(always)]
    pub fn ensure(self) -> Option<ThreadHeap> {
        if self.0 != init::empty_heap_box_ptr() {
            return Some(ThreadHeap(self.0));
        }
        let hb = init::thread_init();
        if hb.is_null() {
            None
        } else {
            Some(ThreadHeap(hb))
        }
    }
}

/// A live heap box of the calling thread, not the sentinel. Neither `Send`
/// nor `Sync`. Grants nothing on its own: [`enter`](Self::enter) it.
///
/// It carries no lifetime, so the type does not end with its box. What
/// frees a box states it as its contract: `init::thread_done`,
/// `init::heap_delete`, `init::heap_destroy` and `init::process_done` are
/// `unsafe`, and none of them is followed by a use of a handle made before
/// it. A deferred-free hook may call one: it runs at the end of a token
/// entry ([`enter`](Self::enter)), which reads no handle afterwards, and
/// neither do the allocation entries that call it (`alloc::alloc_entry`:
/// each returns the block, and a reallocation gives up its heap with the
/// one allocation it makes, `alloc::Target::malloc`). The
/// thread's exit runs the same teardown with no caller to hold the
/// contract: a handle kept in a thread-local and used from a destructor
/// that runs after the allocator's would dangle. The crate keeps none (the
/// default-heap slot holds the sentinel by then), and only a lifetime that
/// every entry point takes in a closure would let the type refuse it;
/// [`current`](Self::current) is not part of the Rust API
/// (`rs_alloc_api`).
#[derive(Clone, Copy)]
pub struct ThreadHeap(*mut HeapBox);

impl ThreadHeap {
    /// The calling thread's default heap, made if it has none. `None` when
    /// that fails.
    #[inline]
    pub fn current() -> Option<ThreadHeap> {
        TlsHeap::current().ensure()
    }

    /// The heap box at `hb`.
    ///
    /// # Safety
    /// `hb` is a live heap box of the calling thread (not the sentinel), and
    /// stays live while the handle is used.
    #[inline(always)]
    pub unsafe fn from_raw(hb: *mut HeapBox) -> ThreadHeap {
        ThreadHeap(hb)
    }

    /// The box.
    #[inline(always)]
    pub fn as_ptr(self) -> *mut HeapBox {
        self.0
    }

    /// The read-only view of the fast paths: a live box of the thread is
    /// what [`TlsHeap`] may hold.
    #[inline(always)]
    pub fn tls(self) -> TlsHeap {
        TlsHeap(self.0)
    }

    /// Mint the thread's token for one entry and run `f` with it and this
    /// heap. The token is the thread's only one: an entry made while the
    /// thread holds it (code that runs under a token re-entering the
    /// allocator) aborts the process ([`crate::options::under_token`]).
    /// `f` makes no allocator entry: one that stays on a fast path is
    /// refused in debug builds only (see the module docs).
    ///
    /// Not exported: every entry is an operation of the crate, whose
    /// closure is the crate's code.
    #[inline(always)]
    pub(crate) fn enter<R>(self, f: impl for<'id> FnOnce(Owner<'id>, OwnedHeap<'id>) -> R) -> R {
        crate::options::under_token(|| {
            f(
                Owner {
                    _id: PhantomData,
                    _thread: PhantomData,
                },
                OwnedHeap {
                    hb: self.0,
                    _id: PhantomData,
                },
            )
        })
    }
}

#[cfg(feature = "__testing")]
impl ThreadHeap {
    /// [`enter`](Self::enter) for the tests: of the types an entry hands
    /// out (the module docs), and of what the token refuses
    /// (`tests/token_nesting.rs`, `tests/token_fast_path.rs`).
    ///
    /// # Safety
    /// `f` makes no allocator entry that the build lets through: one that
    /// takes the token aborts in every build, one that stays on a fast
    /// path aborts in debug and `debug_checks` builds only.
    pub unsafe fn enter_unsealed<R>(
        self,
        f: impl for<'id> FnOnce(Owner<'id>, OwnedHeap<'id>) -> R,
    ) -> R {
        self.enter(f)
    }
}

/// The calling thread's right to its heaps and the `Tld` they share, for
/// one entry. See the module docs.
pub struct Owner<'id> {
    _id: Brand<'id>,
    /// `!Send`, `!Sync`.
    _thread: PhantomData<*mut ()>,
}

/// A live heap box of the thread whose [`Owner`] has brand `'id`.
#[derive(Clone, Copy)]
pub struct OwnedHeap<'id> {
    hb: *mut HeapBox,
    _id: Brand<'id>,
}

#[allow(
    clippy::unused_self,
    clippy::needless_pass_by_ref_mut,
    reason = "the token's borrow is the right: `&mut self` makes the heap borrows exclusive"
)]
impl<'id> Owner<'id> {
    /// The heap of `h`, borrowed for as long as the token is.
    #[inline(always)]
    pub fn heap(&mut self, h: OwnedHeap<'id>) -> &mut Heap {
        // SAFETY: `h` is a live heap box of this thread (its brand is this
        // token's), and the token is the thread's only one (`enter`): every
        // `&mut Heap` of the thread borrows it, so none other is live.
        unsafe { &mut *init::box_heap(h.hb) }
    }

    /// The heap of `h` and the thread's [`Release`], both borrowed for as
    /// long as the token is: the one right of the entry to release pages
    /// and segments.
    #[inline(always)]
    pub fn heap_rel(&mut self, h: OwnedHeap<'id>) -> (&mut Heap, Release<'_>) {
        (self.heap(h), Release::mint())
    }

    /// The heap of `a`, and that of `b` shared (`mi_heap_absorb` names the
    /// heap it moves pages to); `None` when `a` and `b` are the same. Only
    /// a `&mut Heap` lends the thread's data ([`Heap::thread_data`]), so the
    /// two cannot both lend it.
    #[inline]
    pub fn heap_and_peer(
        &mut self,
        a: OwnedHeap<'id>,
        b: OwnedHeap<'id>,
    ) -> Option<(&mut Heap, &Heap, Release<'_>)> {
        if a.hb == b.hb {
            return None;
        }
        // SAFETY: as `heap`, for two distinct boxes, whose heaps are
        // disjoint; the second only shared.
        unsafe {
            Some((
                &mut *init::box_heap(a.hb),
                &*init::box_heap(b.hb),
                Release::mint(),
            ))
        }
    }

    /// The backing heap of the thread of `h` (`tld->heap_backing`), which
    /// outlives every other heap of the thread.
    #[inline]
    pub fn backing(&self, h: OwnedHeap<'id>) -> OwnedHeap<'id> {
        OwnedHeap {
            // SAFETY: `h` is a live heap box of this thread (its brand),
            // whose thread-local data is live with it and names a live
            // backing heap: it is freed last, when the thread ends.
            hb: unsafe { (*(*h.hb).tld).heap_backing },
            _id: PhantomData,
        }
    }
}

/// A heap of the calling thread's list (`Tld::heaps`), as
/// [`Tld::heap_by_tag`] and [`Tld::backing`] name it. A name, not a
/// borrow: [`with`](Self::with) borrows the heap through the borrow of
/// another heap of the thread, which is the token's. Neither `Send` nor
/// `Sync`. Used within the allocator entry that named it, during which no
/// heap of the thread is freed (a heap is freed by `init::heap_free`, at
/// the end of an entry of its own).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ListedHeap(*mut HeapBox);

impl ListedHeap {
    /// Run `f` on this heap, borrowed through `this`, a heap of the same
    /// thread (`mi_heap_absorb`'s and `_mi_heap_by_tag`'s other heap);
    /// on `this` when it is this heap.
    #[inline]
    pub fn with<R>(self, this: &mut Heap, f: impl FnOnce(&mut Heap) -> R) -> R {
        let h = init::box_heap(self.0);
        if core::ptr::eq(h, this) {
            return f(this);
        }
        // SAFETY: a live heap box on the calling thread's list (the type),
        // distinct from `this`. Every `&mut Heap` of the thread is made
        // under its one token (`Owner`), whose borrow `this` holds for the
        // call: no other borrow of this heap is live, as for
        // `Owner::heap_pair`.
        f(unsafe { &mut *h })
    }
}

impl init::Tld {
    /// `_mi_heap_by_tag` over the heaps of the thread: the first one with
    /// `tag` that may take in reclaimed pages (not destroyable).
    pub(crate) fn heap_by_tag(&self, tag: i32) -> Option<ListedHeap> {
        let mut curr = self.heaps;
        while !curr.is_null() {
            // SAFETY: the heaps on a thread's list are live boxes of the
            // thread, whose `tag`, `allow_destroy` and `next` only the thread
            // writes; the thread-local data is reached only on its thread.
            // Fields of the box, beside the heap: a heap the caller borrows
            // is not read (`Heap::no_reclaim` is the box's `allow_destroy`).
            let (box_tag, no_reclaim, next) =
                unsafe { ((*curr).tag, (*curr).allow_destroy, (*curr).next) };
            if box_tag == tag && !no_reclaim {
                return Some(ListedHeap(curr));
            }
            curr = next;
        }
        None
    }

    /// The thread's backing heap (`heap_backing`).
    pub(crate) fn backing(&self) -> ListedHeap {
        ListedHeap(self.heap_backing)
    }
}

#[cfg_attr(
    not(all(unix, not(miri))),
    allow(
        clippy::elidable_lifetime_names,
        reason = "`for_each_heap` names `'id` on unix"
    )
)]
impl<'id> Owner<'id> {
    /// Run `f` on every heap of the thread, `h`'s own included.
    #[cfg(all(unix, not(miri)))]
    #[allow(
        clippy::needless_pass_by_ref_mut,
        clippy::unused_self,
        reason = "the token's borrow is the right: `&mut self` makes the heap borrows exclusive"
    )]
    pub fn for_each_heap(&mut self, h: OwnedHeap<'id>, mut f: impl FnMut(&mut Heap)) {
        // SAFETY: `h` is a live heap box of this thread (its brand), whose
        // thread-local data is live with it, and the heaps on the thread's
        // list are live boxes of the thread. The token is the thread's only
        // one, so no other `&mut Heap` is live, and each one formed here
        // ends before the next.
        unsafe {
            let mut curr = (*(*h.hb).tld).heaps;
            while !curr.is_null() {
                f(&mut *init::box_heap(curr));
                curr = (*curr).next;
            }
        }
    }
}

impl LocalPage<'_> {
    /// The heap box that owns the page (`xheap`), or, for a page with no
    /// heap (abandoned while its segment stayed, `segment::segment_page_abandon`), the
    /// thread's default box, made if the thread has none: null when that
    /// fails.
    #[inline(always)]
    fn owner_box(self) -> (*mut HeapBox, bool) {
        let xh = self.get().xheap().load(Ordering::Acquire);
        if xh.is_null() {
            (init::heap_get_default(), false)
        } else {
            // An address computation (the list is at offset 0 of its box,
            // and its provenance covers the box).
            (init::box_of_xheap(xh), true)
        }
    }

    /// `_mi_page_retire` of the emptied page, on the heap that owns it;
    /// nothing for a page with no heap. Keeping the page reports nothing,
    /// so it runs without the token; freeing it may, and takes the token
    /// out of line.
    #[inline(always)]
    fn retire(self) {
        let xh = self.get().xheap().load(Ordering::Acquire);
        if xh.is_null() {
            return;
        }
        let pg = self.get();
        // SAFETY: the page is of a segment the calling thread owns, whose
        // pages belong to heaps of the thread: `xh` names a live box of the
        // thread (a box is freed only after its pages are re-pointed). No
        // other `&mut Heap` of the thread is live: a free is not made under
        // the token (`ThreadHeap::enter`). The page has no live block and
        // the call releases it last.
        let h = unsafe { &mut *init::box_heap(init::box_of_xheap(xh)) };
        if !h.page_retire_kept(pg) {
            // The entry's release right: minted under the token, once.
            crate::options::under_token_cold(move || h.page_free(Release::mint(), pg));
        }
    }

    /// `Heap::stat_free` on the heap that owns the page, or the thread's
    /// default heap for a page with no heap, without the token: counters
    /// only, on the free fast path of builds that count. Nothing when the
    /// thread has no heap.
    #[inline(always)]
    fn stat_free(self, bsize: usize) {
        let (hb, _) = self.owner_box();
        if !hb.is_null() {
            // SAFETY: as `retire`; the borrow ends with the call, which
            // reports nothing.
            unsafe { (*init::box_heap(hb)).stat_free(bsize) };
        }
    }
}

impl LocalFree {
    /// `mi_free_block_local` for a plain page: push on `local_free`,
    /// decrement `used`, and retire the page when it empties. A count that
    /// goes negative is a double free and aborts (an rs_alloc check
    /// upstream does not make). The page is read and written here and
    /// nowhere else: the free hands out no view of it.
    #[inline(always)]
    pub(crate) fn free(self) {
        crate::options::debug_no_token();
        let page = self.page();
        if cfg!(debug_assertions) || crate::stats::MI_STAT > 0 {
            page.stat_free(page.get().block_size());
        }
        let was = self.into_inner().push_local();
        if (was as i32) <= 1 {
            retire_or_abort(page);
        }
    }

    /// Run `f` under the thread's token on the heap that owns the block's
    /// page, with `true`; for a page with no heap, on the thread's default
    /// heap, with `false`. `f` takes the entry's release right and the
    /// free, whose page it reaches in a region of that right. Aborts when
    /// the thread has no heap, which a thread that owns a segment always
    /// has, and when the thread holds its token already.
    #[inline(always)]
    pub(crate) fn with_heap<R>(
        self,
        f: impl FnOnce(&mut Heap, bool, Release<'_>, Freeing) -> R,
    ) -> R {
        crate::options::under_token(|| {
            let (hb, owned) = self.page().owner_box();
            if hb.is_null() {
                crate::abort();
            }
            // SAFETY: the page is of a segment the calling thread owns,
            // whose pages belong to heaps of the thread: a page's `xheap`
            // names a live box of the thread (a box is freed only after its
            // pages are re-pointed), and else `hb` is the thread's live
            // default box. The token is the thread's only one
            // (`under_token`): no other `&mut Heap` of the thread is live,
            // as under `Owner::heap`.
            // The entry's release right: minted under the token, once.
            f(
                unsafe { &mut *init::box_heap(hb) },
                owned,
                Release::mint(),
                self.into_inner(),
            )
        })
    }
}

/// Cold tail of a fast-path free whose decrement went non-positive: 0 means
/// the page just emptied (retire it), negative means the count wrapped — a
/// DOUBLE FREE — and the process aborts.
#[cold]
#[inline(never)]
fn retire_or_abort(page: LocalPage<'_>) {
    let pg = page.get();
    match pg.used() as i32 {
        n if n < 0 => crate::free::double_free_abort(),
        // The page just emptied: a page of its heap's queues with no live
        // block, which this call releases last. A plain page has its heap.
        0 => page.retire(),
        _ => {}
    }
}
