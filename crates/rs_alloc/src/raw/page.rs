//! The owner's view of a page slot's metadata (`mi_page_t` as its thread
//! sees it), and the queues that link slots: a heap's page queues
//! (`mi_page_queue_t`) and the thread's span queues (`mi_span_queue_t`).
//!
//! What no type outside this module carries is that a slot is live and the
//! calling thread's to write: [`PageRef::new`] takes it once, for a region
//! in which nothing is released; every read and write of the owner-only
//! fields, and every queue operation, is safe afterwards. A queue's links
//! are private here, so the one way to change them is through these
//! operations, which keep the queue invariant.
//!
//! The local free lists are [`crate::raw::block::PageLists`]'; the words
//! other threads use are [`crate::raw::remote`]'s (`xthread_free`, `xheap`)
//! and `flags`, which is reached as a shared reference.

use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU8, Ordering};

use crate::page::{HeapLink, Page, PageLists, ThreadFreeWord, key_pair, pflags, ptr_encode_canary};
use crate::raw::segment::SegmentRef;
use crate::types::{
    DEBUG_PADDING, DEBUG_UNINIT, MAX_ALIGN_SIZE, MI_DEBUG_FILL, MI_PADDING, MI_PADDING_CHECK,
    MI_SECURE, PADDING_SIZE,
};

/// A slot of a live segment that the calling thread owns or holds alone:
/// a page (span start), or the first slot of a free span. Not the empty
/// page. `Copy`, and neither `Send` nor `Sync`.
///
/// For `'a` no page and no segment of the thread is released, abandoned or
/// handed to another thread, so every slot it reaches through its queue
/// links, and its segment ([`segment`](Self::segment)), are live too. Its
/// owner-only fields are read and written as raw places, never borrowed: a
/// [`PageLists`](crate::raw::block::PageLists) borrows them for one
/// operation only, and nothing runs meanwhile.
///
/// **The release rule.** The one exception to the region is a release
/// operation, which takes a slot by value: `Heap::page_retire`,
/// `Heap::page_free`, `Heap::retire_span`, `segment::segment_page_clear`,
/// `segment::segment_free` and the abandon transfer (`arena::Held`). Such
/// an operation can release the page, or its segment, or hand the segment
/// to another thread; after it, no `PageRef` or
/// [`SegmentRef`](crate::raw::segment::SegmentRef) of that segment made
/// before it is used, except what it returns. It is the contract of
/// [`new`](Self::new) and of `SegmentRef::new`, the only places it is
/// stated; the operations themselves are safe.
///
/// What else the release operations rely on is the state of the slot: a
/// page of a heap is queued where its bin and its `IN_FULL` flag say, a free
/// span of an owned segment is in the span queue of its length, and a page's
/// lists hold the list invariant of `PageLists::of`. Only the safe
/// operations of this module, [`crate::raw::block`] and the allocator's
/// algorithms change that state, and they keep it.
#[derive(Clone, Copy)]
pub struct PageRef<'a> {
    p: NonNull<Page>,
    _region: PhantomData<(&'a Page, *mut ())>,
}

/// A field of [`Page`], as the offset and type [`PageRef`]'s primitives
/// take: both from the field's name, so they cannot disagree.
macro_rules! field {
    ($f:ident) => {
        (core::mem::offset_of!(Page, $f), |p: &Page| &p.$f)
    };
}

impl<'a> PageRef<'a> {
    /// The slot at `p`, or `None` for null.
    ///
    /// # Safety
    /// `p` is null or a slot of a live segment the calling thread owns or
    /// holds alone, not the empty page, and the type's invariant holds for
    /// `'a`: no page or segment of the thread is released, abandoned or
    /// given to another thread meanwhile but by a release operation, after
    /// which the caller follows the release rule; the slot's owner-only
    /// fields are not borrowed while it is used.
    #[inline(always)]
    pub unsafe fn new(p: *mut Page) -> Option<PageRef<'a>> {
        NonNull::new(p).map(|p| PageRef {
            p,
            _region: PhantomData,
        })
    }

    /// A slot of the same region: the same thread's, live for `'a`.
    /// For [`crate::raw::segment::SegmentRef`], whose slots are its
    /// region's.
    #[inline(always)]
    pub(in crate::raw) fn in_region(p: NonNull<Page>) -> PageRef<'a> {
        PageRef {
            p,
            _region: PhantomData,
        }
    }

    /// Check the page's shape (span start, block size, counts) in debug
    /// and `debug_checks` builds: a page, not a free span.
    #[inline(always)]
    fn debug_validate(self, where_: &str) {
        crate::page::debug_validate_page(self, where_);
    }

    /// The slot linked from this one: null, or a slot of the same owner
    /// (a queue links one thread's slots), live for `'a` too.
    #[inline(always)]
    #[allow(clippy::unused_self, reason = "the slot gives the link its `'a`")]
    fn link(self, p: *mut Page) -> Option<PageRef<'a>> {
        NonNull::new(p).map(|p| PageRef {
            p,
            _region: PhantomData,
        })
    }

    /// Read an owner-only field, named by [`field!`].
    #[inline(always)]
    fn get<T: Copy>(self, (off, _): (usize, fn(&Page) -> &T)) -> T {
        // SAFETY: `off` is the offset of a field of type `T` (`field!`), in
        // a live slot whose owner-only fields are this thread's and not
        // borrowed (type invariant). A raw read: no reference is formed.
        unsafe { self.as_ptr().wrapping_byte_add(off).cast::<T>().read() }
    }

    /// Write an owner-only field, named by [`field!`].
    #[inline(always)]
    fn set<T>(self, (off, _): (usize, fn(&Page) -> &T), v: T) {
        // SAFETY: as `get`; a raw write of a plain field.
        unsafe { self.as_ptr().wrapping_byte_add(off).cast::<T>().write(v) }
    }

    /// A shared reference to an atomic field, named by [`field!`], which
    /// other threads may use meanwhile.
    #[inline(always)]
    fn shared<T>(self, (off, _): (usize, fn(&Page) -> &T)) -> &'a T {
        // SAFETY: as `get`, the slot live for `'a`; only atomic fields are
        // passed (`flags`, `xthread_free`, `xheap`), which are only ever
        // shared.
        unsafe { &*self.as_ptr().wrapping_byte_add(off).cast::<T>() }
    }

    /// The slot.
    #[inline(always)]
    pub fn as_ptr(self) -> *mut Page {
        self.p.as_ptr()
    }

    /// The slot, as its non-null address.
    #[inline(always)]
    pub(in crate::raw) fn non_null(self) -> NonNull<Page> {
        self.p
    }

    /// The next slot of its queue.
    #[inline(always)]
    pub fn next(self) -> Option<PageRef<'a>> {
        self.link(self.next_ptr())
    }

    /// The next slot of its queue, as an address.
    #[inline(always)]
    pub fn next_ptr(self) -> *mut Page {
        self.get(field!(next))
    }

    /// The previous slot of its queue, as an address.
    #[inline(always)]
    pub fn prev_ptr(self) -> *mut Page {
        self.get(field!(prev))
    }

    #[inline(always)]
    fn set_next(self, n: *mut Page) {
        self.set(field!(next), n);
    }

    #[inline(always)]
    fn set_prev(self, n: *mut Page) {
        self.set(field!(prev), n);
    }

    /// The page's bin (`BIN_HUGE`, `BIN_FULL` included).
    #[inline(always)]
    pub fn bin(self) -> usize {
        self.get(field!(bin)) as usize
    }

    /// The block size (0 on a free span).
    #[inline(always)]
    pub fn block_size(self) -> usize {
        self.get(field!(block_size))
    }

    /// Set the block size: 0 marks a free span, as `mi_span_queue_push`
    /// does, and a page's is its blocks'.
    #[inline(always)]
    pub fn set_block_size(self, bsize: usize) {
        self.set(field!(block_size), bsize);
    }

    /// The span length, in slices.
    #[inline(always)]
    pub fn slice_count(self) -> usize {
        self.get(field!(slice_count)) as usize
    }

    /// Blocks in use.
    #[inline(always)]
    pub fn used(self) -> u32 {
        self.get(field!(used))
    }

    /// Blocks carved so far.
    #[inline(always)]
    pub fn capacity(self) -> u32 {
        self.get(field!(capacity))
    }

    /// Blocks the page holds.
    #[inline(always)]
    pub fn reserved(self) -> u32 {
        self.get(field!(reserved))
    }

    /// Whether the free list is empty.
    #[inline(always)]
    pub fn free_is_empty(self) -> bool {
        self.get(field!(free)).is_null()
    }

    /// The retire countdown (`retire_expire`).
    #[inline(always)]
    pub fn retire_expire(self) -> u8 {
        self.get(field!(retire_expire))
    }

    /// See [`retire_expire`](Self::retire_expire).
    #[inline(always)]
    pub fn set_retire_expire(self, n: u8) {
        self.set(field!(retire_expire), n);
    }

    /// The page flags (`IN_FULL`, `HAS_ALIGNED`), which other threads read.
    #[inline(always)]
    pub fn flags(self) -> &'a AtomicU8 {
        self.shared(field!(flags))
    }

    /// Whether the page is in its heap's full queue (`IN_FULL`).
    #[inline(always)]
    pub fn in_full(self) -> bool {
        self.flags().load(Ordering::Relaxed) & pflags::IN_FULL != 0
    }

    /// The queue the page is in: the full queue when [`in_full`](Self::in_full),
    /// else its bin's.
    #[inline(always)]
    pub fn queue_bin(self) -> usize {
        if self.in_full() {
            crate::types::BIN_FULL
        } else {
            self.bin()
        }
    }

    /// The cross-thread free word (`xthread_free`).
    #[inline(always)]
    pub fn xthread_free(self) -> &'a ThreadFreeWord {
        self.shared(field!(xthread_free))
    }

    /// The owning heap's link (`xheap`), which other threads read.
    #[inline(always)]
    pub fn xheap(self) -> &'a HeapLink {
        self.shared(field!(xheap))
    }

    /// See [`DirectView::malloc_zero`].
    #[inline(always)]
    pub fn malloc_zero(self, size: usize, zero: bool) -> *mut u8 {
        DirectView::<'a>::of_entry(DirectPage::of(Some(self))).malloc_zero(size, zero)
    }

    /// The page's lists, for one operation (see the type).
    #[inline(always)]
    pub fn lists(self) -> PageLists<'a> {
        // SAFETY: a live page of the thread whose owner-only fields are
        // borrowed by nothing else (type invariant); its lists hold the list
        // invariant, which every live page holds and only `PageLists`
        // changes.
        unsafe { PageLists::of(self.as_ptr()) }
    }

    /// The segment of the slot, live for `'a` with it.
    #[inline(always)]
    pub fn segment(self) -> SegmentRef<'a> {
        SegmentRef::of_slot(self)
    }

    /// The first slot of the span after this one, `None` at the end of
    /// the segment's slots (`mi_segment_span_free_coalesce`'s `next`).
    #[inline(always)]
    pub fn span_next(self) -> Option<PageRef<'a>> {
        let seg = self.segment();
        let next =
            crate::segment::slice_index(seg.as_ptr(), self.as_ptr()).get() + self.slice_count();
        (next < seg.slice_entries()).then(|| seg.slot(crate::segment::SlotIdx::new(next)))
    }

    /// Set the span length, in slices.
    #[inline(always)]
    pub fn set_slice_count(self, n: u16) {
        self.set(field!(slice_count), n);
    }

    /// The block area (`page_start`).
    #[inline(always)]
    pub fn area(self) -> *mut u8 {
        self.get(field!(area))
    }

    /// See [`area`](Self::area).
    #[inline(always)]
    pub fn set_area(self, a: *mut u8) {
        self.set(field!(area), a);
    }

    /// The owning heap's tag.
    #[inline(always)]
    pub fn heap_tag(self) -> i32 {
        self.get(field!(heap_tag))
    }

    /// The memory of the free blocks is known zero.
    #[inline(always)]
    pub fn free_is_zero(self) -> bool {
        self.get(field!(free_is_zero))
    }

    /// See [`free_is_zero`](Self::free_is_zero).
    #[inline(always)]
    pub fn set_free_is_zero(self, z: bool) {
        self.set(field!(free_is_zero), z);
    }

    /// Set `used`. Only for a page no block of which is live afterwards
    /// (`_mi_heap_page_destroy`), or one being initialised.
    #[inline(always)]
    pub fn set_used(self, n: u32) {
        self.set(field!(used), n);
    }

    /// Unlink the slot from no queue: null `next` and `prev`, for a slot
    /// whose queue is discarded whole (`mi_heap_destroy`), or a free span
    /// of an abandoned segment.
    #[inline(always)]
    pub fn clear_links(self) {
        self.set_next(ptr::null_mut());
        self.set_prev(ptr::null_mut());
    }

    /// `mi_page_init` up to the free list: block size `bsize`, `reserved`
    /// blocks from `area`, bin `bin`, no block carved, the heap tag `tag`
    /// and the page keys `keys`. `free_is_zero` says whether the memory is
    /// zero. The page is in no queue and holds no block.
    #[allow(clippy::too_many_arguments, reason = "one field each")]
    #[inline(always)]
    pub fn init(
        self,
        bsize: usize,
        area: *mut u8,
        reserved: u32,
        bin: u8,
        free_is_zero: bool,
        tag: i32,
        keys: [usize; crate::types::KEYS],
    ) {
        self.set(field!(block_size), bsize);
        self.set(field!(area), area);
        self.set(field!(reserved), reserved);
        self.set(field!(capacity), 0);
        self.set(field!(used), 0);
        self.set(field!(retire_expire), 0);
        self.set(field!(free), ptr::null_mut());
        self.set(field!(local_free), ptr::null_mut());
        self.set(field!(bin), bin);
        self.flags().store(0, Ordering::Relaxed);
        self.set(field!(free_is_zero), free_is_zero);
        self.set(field!(heap_tag), tag);
        self.set(field!(keys), keys);
    }

    /// `mi_page_set_heap` and the wait that follows it: `xheap` names
    /// `heap`'s [`DelayedList`](crate::page::DelayedList) (none for
    /// `None`), then the state becomes `delay`
    /// ([`ThreadFreeWord::use_delayed_free`], which keeps
    /// `NeverDelayedFree` unless `override_never`).
    ///
    /// One operation, so that the list a remote freer may still read is
    /// waited out before the caller goes on: the store is followed by a
    /// read-modify-write of `xthread_free` that changes nothing, so a thread
    /// that claims `DelayedFreeing` after it reads the new heap, and one that
    /// claimed it before is seen by the wait, which lets it finish. Without
    /// the read-modify-write a page already in `UseDelayedFree` changes heap
    /// with no write to `xthread_free` at all (`_mi_page_queue_append`
    /// upstream), and a concurrent free may still read the old heap and push
    /// on its list after that list was emptied for the last time
    /// (`tests/loom_xthread.rs`, `delayed_free_vs_heap_delete_rehome`). On
    /// return no `DelayedFreeing` that read the old list is in progress, so
    /// that list may be freed once no page names it.
    pub fn rehome(
        self,
        heap: Option<&crate::heap::Heap>,
        delay: crate::page::Delayed,
        override_never: bool,
    ) {
        match heap {
            Some(h) => self.xheap().set_heap(h),
            None => self.xheap().clear(),
        }
        self.xthread_free().touch();
        self.xthread_free().use_delayed_free(delay, override_never);
    }

    /// `mi_segment_page_clear`'s scrub: a stale slot cannot pass for a live
    /// page. Block size 1 (taken: no span queue may hold it), no block, no
    /// heap.
    #[inline(always)]
    pub fn scrub(self) {
        self.xthread_free().clear();
        self.xheap().clear();
        self.set(field!(block_size), 1);
        self.set(field!(free), ptr::null_mut());
        self.set(field!(local_free), ptr::null_mut());
        self.set(field!(used), 0);
        self.set(field!(capacity), 0);
        self.set(field!(reserved), 0);
        self.flags().store(0, Ordering::Relaxed);
        self.set(field!(free_is_zero), false);
        self.set(field!(retire_expire), 0);
    }
}

/// The page of a live block, as any thread may read it for `'a`: the
/// fields that are fixed while a block of the page lives (its block size,
/// its area, its segment's memory id) and its atomic flags. `Copy`,
/// neither `Send` nor `Sync`.
///
/// Not a [`PageRef`]: it has no owner-only field, no queue link and no
/// list, so a reader on another thread than the owner's cannot reach them.
#[derive(Clone, Copy)]
pub(in crate::raw) struct FixedPage<'a> {
    p: NonNull<Page>,
    _live: PhantomData<(&'a Page, *mut ())>,
}

impl<'a> FixedPage<'a> {
    /// The page at `p`, the page of a block that is live for `'a`.
    #[inline(always)]
    pub(in crate::raw) fn of_live_block(p: NonNull<Page>) -> FixedPage<'a> {
        FixedPage {
            p,
            _live: PhantomData,
        }
    }

    /// The same slot, for the field primitives: only fixed and atomic
    /// fields are read through it here.
    #[inline(always)]
    fn slot(self) -> PageRef<'a> {
        PageRef::in_region(self.p)
    }

    /// The page flags (`IN_FULL`, `HAS_ALIGNED`): atomic.
    #[inline(always)]
    pub(in crate::raw) fn flags(self) -> &'a AtomicU8 {
        self.slot().shared(field!(flags))
    }

    /// The block size: fixed while a block of the page lives.
    #[inline(always)]
    pub(in crate::raw) fn block_size(self) -> usize {
        self.slot().get(field!(block_size))
    }

    /// The block area (`page_start`): fixed while a block of the page
    /// lives.
    #[inline(always)]
    pub(in crate::raw) fn area(self) -> *mut u8 {
        self.slot().get(field!(area))
    }

    /// Whether the page's memory is pinned (`memid.is_pinned`): fixed for
    /// the life of its segment.
    #[inline(always)]
    pub(in crate::raw) fn is_pinned(self) -> bool {
        self.slot().segment().memid().is_pinned
    }
}

/// The calling thread's right to release, abandon and hand over its pages
/// and segments, for one owner-token entry: [`raw::thread`](super::thread)
/// mints one per entry, and the token is the thread's only one, so a
/// thread has one at a time. Neither `Copy`, `Send` nor `Sync`; zero-sized
/// and passed by value, so it costs no register.
///
/// The views the slow paths make of the thread's pages and segments
/// ([`PageRef`], [`SegmentRef`](super::segment::SegmentRef)) borrow it
/// through a [`Region`]; every release operation takes it by value
/// ([`reborrow`](Self::reborrow)), so no such view lives across one. A
/// release operation names its page by an [`Unlinked`] or its segment by a
/// right of its own, which are not views.
pub struct Release<'r> {
    _r: PhantomData<(&'r mut (), *mut ())>,
}

impl<'r> Release<'r> {
    /// The right of a token entry. Only `raw::thread`, once per entry.
    #[inline(always)]
    pub(in crate::raw) fn mint() -> Release<'r> {
        Release { _r: PhantomData }
    }

    /// A right for a test that owns its segments alone (no heap).
    #[cfg(test)]
    pub(crate) fn for_test() -> Release<'r> {
        Release { _r: PhantomData }
    }

    /// The right again, for one release operation or one region.
    #[inline(always)]
    #[allow(
        clippy::needless_pass_by_ref_mut,
        clippy::unused_self,
        reason = "the `&mut` is the exclusion"
    )]
    pub fn reborrow(&mut self) -> Release<'_> {
        Release { _r: PhantomData }
    }

    /// A region in which nothing is released, for as long as it is borrowed.
    #[inline(always)]
    #[allow(clippy::unused_self, reason = "the borrow of the right is the region")]
    pub fn region(&self) -> Region<'_> {
        Region { _r: PhantomData }
    }

    /// The region of the rest of `'r`: no release happens in it.
    #[inline(always)]
    #[allow(clippy::unused_self, reason = "the borrow of the right is the region")]
    pub fn into_region(self) -> Region<'r> {
        Region { _r: PhantomData }
    }

    /// Search for a page in a region of the right. The page `f` finds is
    /// kept, in the region of the rest of `'r`, and the right is given up
    /// as by [`into_region`](Self::into_region); with none, the right comes
    /// back. `f` takes any region, so no view of its region outlives it
    /// but the page it returns.
    #[inline(always)]
    #[allow(clippy::unused_self, reason = "the right is the region")]
    pub fn find(
        self,
        f: impl for<'a> FnOnce(Region<'a>) -> Option<PageRef<'a>>,
    ) -> Result<PageRef<'r>, Release<'r>> {
        match f(Region { _r: PhantomData }) {
            Some(page) => Ok(page),
            None => Err(Release { _r: PhantomData }),
        }
    }
}

/// A span of the thread's execution in which none of its pages or
/// segments is released, abandoned or handed over: a shared borrow of the
/// thread's [`Release`]. `Copy`, zero-sized, neither `Send` nor `Sync`.
#[derive(Clone, Copy)]
pub struct Region<'a> {
    _r: PhantomData<(&'a (), *mut ())>,
}

/// A page of a heap of the calling thread that no queue holds, and the
/// right to queue it ([`PageQueue::push_front`], [`PageQueue::push_back`])
/// or to retire it (`segment::segment_page_free`, `segment::segment_page_abandon`,
/// `segment::page_clear`). Not `Copy`, neither `Send` nor `Sync`.
///
/// Made only where the page provably has no other such right: taken out
/// of the queue that holds it ([`PageQueue::remove`],
/// [`PageQueue::pop_front`]), or claimed from no heap
/// ([`claim`](Self::claim), [`take_abandoned`](Self::take_abandoned)). Its
/// views borrow it. While it lives the page counts in its segment's
/// `used_pages` and not in its `abandoned`, so no other operation releases
/// or abandons the segment.
///
/// **Uniqueness is a fact of the page's state, checked where the right is
/// made, in every build; no type carries it.** A type cannot: the right is
/// made from a view ([`PageRef`], `Copy`), and what says that no queue
/// holds the page is the page's own links, flags and heap name, which the
/// queues, the direct table and other threads' frees read by address. A
/// borrow that stood for it would have to own every one of those names.
/// Instead each way to make the right leaves a state the others refuse:
///
/// - [`PageQueue::remove`] and [`PageQueue::pop_front`] null the page's
///   links; a second removal finds no page that links to it and aborts,
///   and the page still names its heap, so no claim accepts it;
/// - [`claim`](Self::claim) and [`claim_fresh`](Self::claim_fresh) accept
///   only a page that names no heap, and name one;
/// - [`take_abandoned`](Self::take_abandoned) accepts only a page marked
///   `IN_FULL` that names no heap, and clears the mark: no block of the
///   page is carved afresh, so [`claim`](Self::claim) refuses it too.
///
/// A heap adds that the page it takes out is its own (`Heap::take`). The
/// right is not `Clone`; dropped, it leaks its page and frees nothing.
#[must_use = "the page is in no queue: queue it or retire it"]
pub struct Unlinked {
    p: NonNull<Page>,
    _thread: PhantomData<*mut ()>,
}

impl Unlinked {
    /// The page, for as long as the right is borrowed.
    #[inline(always)]
    pub fn get(&self) -> PageRef<'_> {
        PageRef::in_region(self.p)
    }

    /// The page, as an address.
    #[inline(always)]
    pub fn as_ptr(&self) -> *mut Page {
        self.p.as_ptr()
    }

    /// The right to `page`, which no heap holds: a fresh page (no block
    /// carved) or an abandoned one (`IN_FULL`), with no heap (`xheap`
    /// null); `None` for any other slot. The page names `heap` from now on
    /// ([`PageRef::rehome`], taking delayed frees again), and its `IN_FULL`
    /// is cleared: no other claim accepts it.
    #[inline]
    pub fn claim(page: PageRef<'_>, heap: &crate::heap::Heap) -> Option<Unlinked> {
        if page.block_size() == 0
            || !page.xheap().load(Ordering::Relaxed).is_null()
            || !(page.in_full() || page.capacity() == 0)
        {
            return None;
        }
        page.rehome(Some(heap), crate::page::Delayed::UseDelayedFree, true);
        page.flags().fetch_and(!pflags::IN_FULL, Ordering::Relaxed);
        Some(Unlinked {
            p: page.p,
            _thread: PhantomData,
        })
    }

    /// [`claim`](Self::claim) for a fresh page only (no block carved, no
    /// heap); `None` for any other slot. No block of it exists for another
    /// thread to free, and its `xthread_free` is zero since its slot was
    /// last scrubbed or mapped, which is `UseDelayedFree` with no block:
    /// naming `heap` is the whole rehome.
    #[inline]
    pub fn claim_fresh(page: PageRef<'_>, heap: &crate::heap::Heap) -> Option<Unlinked> {
        if page.block_size() == 0
            || !page.xheap().load(Ordering::Relaxed).is_null()
            || page.capacity() != 0
        {
            return None;
        }
        debug_assert_eq!(page.xthread_free().load(Ordering::Relaxed).0, 0);
        page.xheap().set_heap(heap);
        Some(Unlinked {
            p: page.p,
            _thread: PhantomData,
        })
    }

    /// The right to `page`, an abandoned page (`IN_FULL`, no heap), to
    /// clear it; `None` for any other slot. Its `IN_FULL` is cleared: no
    /// other claim accepts it.
    #[inline]
    pub fn take_abandoned(page: PageRef<'_>) -> Option<Unlinked> {
        if page.block_size() == 0
            || !page.xheap().load(Ordering::Relaxed).is_null()
            || !page.in_full()
        {
            return None;
        }
        page.flags().fetch_and(!pflags::IN_FULL, Ordering::Relaxed);
        Some(Unlinked {
            p: page.p,
            _thread: PhantomData,
        })
    }
}

/// An entry of a heap's direct table (`pages_free_direct`): the empty page,
/// or a page of a heap of the calling thread, the front of one of its
/// queues when the entry was made. `Copy`, neither `Send` nor `Sync`.
///
/// A name, not a view: it is compared and stored, and nothing is read
/// through it, so a copy that outlives its page is inert. The page is
/// reached from the table, as a [`DirectView`].
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct DirectPage {
    p: *mut Page,
}

/// A heap's direct table (`pages_free_direct`): for each small word size,
/// the front page of the queue that serves it, or the empty page.
///
/// A table entry is replaced before its page leaves the queue front
/// (`Heap::queue_first_update`, the one writer), so each entry is the empty
/// page or a live page of the heap for as long as nothing is released: a
/// [`DirectView`] is read from the table in a [`Region`]
/// ([`view`](Self::view)), or read and used in one step by the fast paths
/// (`TlsHeap::pop_direct`), and no entry read earlier becomes one.
///
/// ```compile_fail,E0599
/// use rs_alloc::testing::thread::ThreadHeap;
/// let th = ThreadHeap::current().unwrap();
/// unsafe { th.enter_unsealed(|mut o, h| {
///     let (heap, rel) = o.heap_rel(h);
///     let entry = heap.direct()[2]; // a name: nothing to pop from
///     heap.collect(rel, true);
///     entry.malloc_zero(16, false)
/// }) };
/// ```
///
/// ```compile_fail,E0505
/// use rs_alloc::testing::thread::ThreadHeap;
/// let th = ThreadHeap::current().unwrap();
/// unsafe { th.enter_unsealed(|mut o, h| {
///     let (heap, rel) = o.heap_rel(h);
///     let view = heap.direct().view(rel.region(), 2);
///     heap.collect(rel, true); // may free the page
///     view.malloc_zero(16, false)
/// }) };
/// ```
#[repr(transparent)]
pub struct DirectTable(pub(in crate::raw) [DirectPage; crate::page_queue::PAGES_DIRECT]);

impl DirectTable {
    /// A table of empty pages.
    pub const EMPTY: DirectTable =
        DirectTable([DirectPage::EMPTY; crate::page_queue::PAGES_DIRECT]);

    /// Entry `wsize`, in `region`: nothing is released while the view
    /// lives.
    #[inline(always)]
    pub fn view<'a>(&self, _region: Region<'a>, wsize: usize) -> DirectView<'a> {
        DirectView::of_entry(self.0[wsize])
    }
}

impl core::ops::Deref for DirectTable {
    type Target = [DirectPage; crate::page_queue::PAGES_DIRECT];
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for DirectTable {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// An entry of a [`DirectTable`] as it is read: the empty page, or a live
/// page of a heap of the calling thread, for `'a`. Not `Copy`, neither
/// `Send` nor `Sync`.
pub struct DirectView<'a> {
    p: *mut Page,
    _region: PhantomData<Region<'a>>,
}

impl<'a> DirectView<'a> {
    /// The view of `entry`, which the caller just read from its table and
    /// uses before anything is released, or in a region.
    #[inline(always)]
    pub(in crate::raw) fn of_entry(entry: DirectPage) -> DirectView<'a> {
        DirectView {
            p: entry.p,
            _region: PhantomData,
        }
    }
}

impl DirectPage {
    /// The empty page, whose free list is null: a pop from it fails before
    /// it writes.
    pub const EMPTY: DirectPage = DirectPage {
        p: crate::page::empty_page_ptr(),
    };

    /// `page`, or the empty page for `None`.
    #[inline(always)]
    pub fn of(page: Option<PageRef<'_>>) -> DirectPage {
        match page {
            Some(page) => DirectPage { p: page.as_ptr() },
            None => DirectPage::EMPTY,
        }
    }

    /// The front of `q`, or the empty page when it is empty.
    #[inline(always)]
    pub fn of_queue(q: &PageQueue) -> DirectPage {
        if q.first.is_null() {
            DirectPage::EMPTY
        } else {
            DirectPage { p: q.first }
        }
    }

    /// The page, as an address.
    #[inline(always)]
    pub fn as_ptr(self) -> *mut Page {
        self.p
    }
}

impl DirectView<'_> {
    /// The head of the page's free list (`page->free`): null on the empty
    /// page and on a page with no free block.
    #[inline(always)]
    pub fn free_head(&self) -> *mut crate::page::Block {
        // SAFETY: the empty page or a live page of the thread (type
        // invariant). A raw read of a field only the owner writes: no
        // reference is formed, and the empty page is never written.
        unsafe { (*self.p).free }
    }

    /// `_mi_page_malloc_zero`: a block off the free list, null on a page
    /// without one, always on the empty page (the generic path is the
    /// caller's).
    ///
    /// The block is taken off the free list ([`PageLists::pop`]), then
    /// zeroed when `zero`, else filled with `MI_DEBUG_UNINIT` in a debug
    /// build or its link cleared under `MI_SECURE`, and its padding is
    /// written: the canary (the block's address encoded with the page's
    /// keys), the distance `delta` from the end of the requested size to the
    /// padding, and under [`MI_PADDING_CHECK`] up to `MI_MAX_ALIGN_SIZE` fill
    /// bytes after the requested size.
    ///
    /// `size` is the requested size plus [`PADDING_SIZE`]; it sets only the
    /// padding's delta, 0 for a size above the block's, so every byte
    /// written is in the block. A block returned unzeroed is known zero past
    /// its first word when the page's `free_is_zero` is set and the build is
    /// not [`MI_DEBUG_FILL`].
    #[inline(always)]
    pub fn malloc_zero(self, size: usize, zero: bool) -> *mut u8 {
        let page = self.p;
        // SAFETY: a raw read of `free` first, which the empty page allows:
        // its list is empty, so past it `page` is a live page of the thread
        // (type invariant), whose lists hold the invariant of
        // `PageLists::of`. The popped block is ours to write; the padding is
        // its last `PADDING_SIZE` bytes, and block sizes are word-aligned.
        unsafe {
            if (*page).free.is_null() {
                return ptr::null_mut();
            }
            let Some(block) = PageLists::of(page).pop() else {
                return ptr::null_mut();
            };
            let block = block.into_raw().cast::<u8>();
            // `mi_page_usable_block_size`.
            let bsize = (*page).block_size - PADDING_SIZE;
            // `mi_page_is_huge`: the content of a huge page may be decommitted,
            // and is not filled. The kind of a live segment does not change.
            let huge = (MI_DEBUG_FILL || MI_PADDING_CHECK)
                && (*crate::segment::ptr_segment(page.cast())).kind
                    == crate::segment::SegmentKind::Huge;
            if zero {
                if (*page).free_is_zero {
                    block.cast::<usize>().write(0);
                } else {
                    ptr::write_bytes(block, 0, bsize);
                }
            } else if MI_DEBUG_FILL {
                if !huge {
                    ptr::write_bytes(block, DEBUG_UNINIT, bsize);
                }
            } else if MI_SECURE != 0 {
                // Do not leak the link.
                block.cast::<usize>().write(0);
            }
            if MI_PADDING {
                let delta = bsize.saturating_sub(size - PADDING_SIZE);
                let padding = block.add(bsize).cast::<u32>();
                padding.write(ptr_encode_canary(
                    page.addr(),
                    block.addr(),
                    key_pair((*page).keys),
                ));
                padding.add(1).write(delta as u32);
                if MI_PADDING_CHECK && !huge {
                    ptr::write_bytes(
                        block.add(bsize - delta),
                        DEBUG_PADDING,
                        delta.min(MAX_ALIGN_SIZE),
                    );
                }
            }
            block
        }
    }
}

/// A doubly-linked queue of pages serving one bin (`mi_page_queue_t`).
///
/// Its pages are live pages the owning thread owns, linked through `next`
/// and `prev` from `first` to `last`, with null at both ends; empty when
/// both are null. The links are private: only the operations below change
/// them, and a page leaves the queue before it is released.
pub struct PageQueue {
    first: *mut Page,
    last: *mut Page,
    /// Block size of every page in this queue.
    pub block_size: usize,
}

impl PageQueue {
    /// An empty queue of pages of `block_size`.
    pub const fn new(block_size: usize) -> PageQueue {
        PageQueue {
            first: ptr::null_mut(),
            last: ptr::null_mut(),
            block_size,
        }
    }

    /// The front page, the one the fast path allocates from; null when
    /// empty.
    #[inline(always)]
    pub fn first(&self) -> *mut Page {
        self.first
    }

    /// The back page; null when empty.
    #[inline(always)]
    pub fn last(&self) -> *mut Page {
        self.last
    }

    /// The front page, in `region`.
    #[inline(always)]
    pub fn front<'a>(&self, _region: Region<'a>) -> Option<PageRef<'a>> {
        // A queued page is a live page of the thread (queue invariant), and
        // nothing is released in the region.
        NonNull::new(self.first).map(PageRef::in_region)
    }

    /// Push the page of `u` at the front.
    #[inline]
    #[allow(clippy::needless_pass_by_value, reason = "the right is consumed")]
    pub fn push_front(&mut self, u: Unlinked) {
        let page = u.get();
        page.debug_validate("PageQueue::push_front");
        page.set_prev(ptr::null_mut());
        page.set_next(self.first);
        match page.link(self.first) {
            None => self.last = page.as_ptr(),
            Some(first) => first.set_prev(page.as_ptr()),
        }
        self.first = page.as_ptr();
    }

    /// Append the page of `u` at the back (`mi_page_queue_enqueue_from`'s
    /// enqueue at the end).
    #[inline]
    #[allow(clippy::needless_pass_by_value, reason = "the right is consumed")]
    pub fn push_back(&mut self, u: Unlinked) {
        let page = u.get();
        page.debug_validate("PageQueue::push_back");
        page.set_next(ptr::null_mut());
        page.set_prev(self.last);
        match page.link(self.last) {
            None => self.first = page.as_ptr(),
            Some(last) => last.set_next(page.as_ptr()),
        }
        self.last = page.as_ptr();
    }

    /// Unlink `page`, a page of this queue, and return the right to it.
    /// The front page is the queue's by its `first`. For any other the
    /// links must say so, and the process aborts when they do not: a
    /// previous page that does not link to it, a next page that does not
    /// link back, or the end of the chain where this queue's is not.
    #[inline]
    pub fn remove(&mut self, page: PageRef<'_>) -> Unlinked {
        let next = page.next_ptr();
        if self.first == page.as_ptr() {
            // The front has no previous page, and is the back too when it
            // has no next (queue invariant).
            self.first = next;
            match page.link(next) {
                None => self.last = ptr::null_mut(),
                Some(n) => n.set_prev(ptr::null_mut()),
            }
        } else {
            let prev = page.prev_ptr();
            match page.link(prev) {
                Some(p) if p.next_ptr() == page.as_ptr() => p.set_next(next),
                _ => Self::not_held(),
            }
            match page.link(next) {
                None if self.last == page.as_ptr() => self.last = prev,
                Some(n) if n.prev_ptr() == page.as_ptr() => n.set_prev(prev),
                _ => Self::not_held(),
            }
        }
        page.set_next(ptr::null_mut());
        page.set_prev(ptr::null_mut());
        Unlinked {
            p: page.p,
            _thread: PhantomData,
        }
    }

    /// [`remove`](Self::remove) of a page the queue does not hold.
    #[cold]
    #[inline(never)]
    fn not_held() -> ! {
        crate::abort()
    }

    /// Unlink the front page and return the right to it.
    #[inline]
    pub fn pop_front(&mut self) -> Option<Unlinked> {
        let p = NonNull::new(self.first)?;
        let page = PageRef::in_region(p);
        self.first = page.next_ptr();
        match page.next() {
            None => self.last = ptr::null_mut(),
            Some(n) => n.set_prev(ptr::null_mut()),
        }
        page.set_next(ptr::null_mut());
        Some(Unlinked {
            p,
            _thread: PhantomData,
        })
    }

    /// Move every page of `from` to the back of this queue, leaving `from`
    /// empty (`_mi_page_queue_append`'s list splice).
    #[inline]
    pub fn append(&mut self, from: &mut PageQueue) {
        let (first, last) = (from.first, from.last);
        let Some(p) = NonNull::new(first) else {
            return;
        };
        from.first = ptr::null_mut();
        from.last = ptr::null_mut();
        // Both ends are live pages of the thread (queue invariant).
        let head = PageRef::in_region(p);
        match head.link(self.last) {
            None => self.first = first,
            Some(tail) => {
                tail.set_next(first);
                head.set_prev(tail.as_ptr());
            }
        }
        self.last = last;
    }

    /// Point `first` at `page` without linking it, for a test of the
    /// direct table, which compares and stores the pointer only.
    #[cfg(test)]
    pub fn set_first_unlinked(&mut self, page: *mut Page) {
        self.first = page;
    }
}

/// The free spans of one length bin (`mi_span_queue_t`), linked through
/// their first slots' `next` and `prev`, with null at both ends; empty when
/// both ends are null. A queued span is free: its first slot's block size
/// is 0. Its slots are those of live segments the owning thread owns or
/// holds; the links are private, and a span leaves its queue before its
/// segment is released or given away.
pub struct SpanQueue {
    first: *mut Page,
    last: *mut Page,
}

impl SpanQueue {
    /// An empty queue.
    pub const fn new() -> SpanQueue {
        SpanQueue {
            first: ptr::null_mut(),
            last: ptr::null_mut(),
        }
    }

    /// The first span's first slot; null when empty.
    #[inline(always)]
    pub fn first(&self) -> *mut Page {
        self.first
    }

    /// `mi_span_queue_push`: queue `slice`, the first slot of a free span in
    /// no queue, at the front, and mark it free.
    #[inline]
    pub fn push(&mut self, slice: PageRef<'_>) {
        slice.set_prev(ptr::null_mut());
        slice.set_next(self.first);
        match slice.link(self.first) {
            None => self.last = slice.as_ptr(),
            Some(first) => first.set_prev(slice.as_ptr()),
        }
        self.first = slice.as_ptr();
        slice.set_block_size(0); // free
    }

    /// `mi_span_queue_delete`: unlink `slice`, queued here or in no queue
    /// (its links are null, and it is left as it is), and mark it taken.
    #[inline]
    pub fn remove(&mut self, slice: PageRef<'_>) {
        let (prev, next) = (slice.prev_ptr(), slice.next_ptr());
        if let Some(prev) = slice.link(prev) {
            prev.set_next(next);
        }
        if slice.as_ptr() == self.first {
            self.first = next;
        }
        if let Some(next) = slice.link(next) {
            next.set_prev(prev);
        }
        if slice.as_ptr() == self.last {
            self.last = prev;
        }
        slice.set_prev(ptr::null_mut());
        slice.set_next(ptr::null_mut());
        slice.set_block_size(1); // no more free
    }
}

#[cfg(test)]
mod membership_tests {
    use super::{PageQueue, PageRef, Unlinked};
    use std::process::Command;

    /// The rights to a page exclude each other by the page's state: one
    /// that a queue holds names its heap, and no claim accepts it.
    // The block is left to the thread's end.
    #[cfg_attr(miri, ignore)]
    #[test]
    fn a_queued_page_is_not_claimed() {
        assert!(!crate::alloc::malloc(64).is_null());
        let th = crate::raw::thread::ThreadHeap::current().unwrap();
        th.enter(|mut o, h| {
            let (heap, rel) = o.heap_rel(h);
            let pg = heap.find_queued(rel.region(), |_| true).unwrap();
            assert!(Unlinked::claim(pg, heap).is_none());
            assert!(Unlinked::claim_fresh(pg, heap).is_none());
            assert!(Unlinked::take_abandoned(pg).is_none());
        });
    }

    const MARKER: &str = "RS_ALLOC_QUEUE_MEMBERSHIP_CHILD";

    /// `PageQueue::remove` proves membership: a page its queue does not
    /// hold (here a page of the heap's own queue, removed from an empty
    /// one) aborts instead of unlinking whatever its links name. The abort
    /// kills the process, so the test re-runs itself as a child.
    // Miri cannot spawn the child.
    #[cfg_attr(miri, ignore)]
    #[test]
    fn removing_a_page_its_queue_does_not_hold_aborts() {
        const NAME: &str =
            "raw::page::membership_tests::removing_a_page_its_queue_does_not_hold_aborts";
        if std::env::var_os(MARKER).is_some() {
            let b = crate::alloc::malloc(64);
            assert!(!b.is_null());
            // SAFETY: `b` is a live block of this thread; nothing is
            // released while `pg` lives.
            let pg = unsafe {
                let seg = crate::segment::ptr_segment(b);
                PageRef::new(crate::raw::segment::segment_page_of(seg, b)).unwrap()
            };
            let mut q = PageQueue::new(64);
            let _ = q.remove(pg);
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
            "remove returned for a foreign page"
        );
    }
}
