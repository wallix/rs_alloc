//! A block handed out by the allocator and not yet freed, as the public
//! entry points receive it (`free`, `usable_size`, the `realloc` and
//! `expand` families, `mi_heap_realloc`, the `Allocator` methods).
//!
//! Its liveness is the caller's word, the one fact no type outside can
//! carry: [`LiveBlock::from_raw`] takes it once, at the boundary, and
//! resolves the block's page; every read of that page's stable fields is
//! safe afterwards. Consuming the value (a free, a move) ends the hold.

use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use crate::free::{block_free, canary_spent};
use crate::page::{BlockBytes, FreeBlock, Page, PageLists, pflags};
use crate::raw::page::{FixedPage, PageRef, Region};
use crate::segment::{Segment, ptr_segment, segment_page_of};
use crate::types::MI_CHECK_DOUBLE_FREE;

/// A live block of this allocator, held by the calling thread, and its
/// page. Not `Copy`, neither `Send` nor `Sync`.
///
/// While the value lives the block is not freed, moved or resized by
/// anyone else, so its segment and page are live and their fields that are
/// fixed while a block of the page lives (`block_size`, `area`, the keys,
/// the segment's kind, memory id and owner) can be read from any thread.
pub struct LiveBlock {
    p: NonNull<u8>,
    page: NonNull<Page>,
    /// `!Send`, `!Sync`: the hold is the calling thread's.
    _held: PhantomData<*mut u8>,
}

impl LiveBlock {
    /// The block at `p`; `None` for null.
    ///
    /// # Safety
    /// `p` is null, or a pointer this allocator returned from an
    /// allocation (the block's start, or the interior pointer of an aligned
    /// allocation) and not freed since. Until the value is consumed or
    /// dropped, the caller holds the block: no other thread frees, moves or
    /// resizes it, and nothing else writes its bytes.
    #[inline(always)]
    pub unsafe fn from_raw(p: *mut u8) -> Option<LiveBlock> {
        // SAFETY: a block the caller holds is live while it does (contract).
        let r = unsafe { LiveRef::from_raw(p) }?;
        Some(LiveBlock {
            p: r.p,
            page: r.page,
            _held: PhantomData,
        })
    }

    /// The pointer as it was handed out.
    #[inline(always)]
    pub fn as_ptr(&self) -> *mut u8 {
        self.p.as_ptr()
    }

    /// Give up the hold, for a block that stays where it is (an in-place
    /// reallocation) or that the caller frees through a raw path.
    #[inline(always)]
    pub fn into_raw(self) -> *mut u8 {
        self.p.as_ptr()
    }

    /// A borrowed view, passed in registers to an out-of-line reader.
    #[inline(always)]
    pub(crate) fn get(&self) -> LiveRef<'_> {
        LiveRef {
            p: self.p,
            page: self.page,
            _block: PhantomData,
        }
    }

    /// The block's segment.
    #[inline(always)]
    pub(crate) fn segment(&self) -> *mut Segment {
        self.get().segment()
    }

    /// The block's page.
    #[inline(always)]
    pub(crate) fn page(&self) -> *mut Page {
        self.get().page()
    }

    /// See [`LiveRef::flags`].
    #[inline(always)]
    pub(crate) fn flags(&self) -> u8 {
        self.get().flags()
    }

    /// See [`LiveRef::block_size`].
    #[inline(always)]
    pub fn block_size(&self) -> usize {
        self.get().block_size()
    }

    /// See [`LiveRef::is_local`].
    #[inline(always)]
    pub(crate) fn is_local(&self) -> bool {
        self.get().is_local()
    }

    /// See [`LiveRef::start`].
    #[inline(always)]
    pub(crate) fn start(&self) -> *mut u8 {
        self.get().start()
    }
}

impl LiveBlock {
    /// The block as a [`LocalBlock`] when the calling thread owns its
    /// segment ([`LiveRef::is_local`]); else the block back.
    #[inline(always)]
    pub(crate) fn into_local(self) -> Result<LocalBlock, LiveBlock> {
        if self.is_local() {
            Ok(LocalBlock(self))
        } else {
            Err(self)
        }
    }
}

/// A [`LiveBlock`] of a segment the calling thread owns, which it frees.
/// Not `Copy`, neither `Send` nor `Sync`.
///
/// Its page is live while the block is: the free hands out no view of it.
/// The plain free ([`LocalFree::free`]) reads and writes the page inside
/// [`crate::raw`]; every other one takes the thread's token
/// ([`LocalFree::with_heap`]) and reaches the page in a region of that
/// entry ([`Freeing::page`]).
pub(crate) struct LocalBlock(LiveBlock);

impl LocalBlock {
    /// The borrowed view.
    #[inline(always)]
    pub(crate) fn get(&self) -> LiveRef<'_> {
        self.0.get()
    }

    /// The page's flags, read once, and the block from its start when they
    /// are clear of `SLOW_FREE` (the page is not full and holds no aligned
    /// block, so the pointer is the block's start): the one test of the
    /// free fast path.
    #[inline(always)]
    pub(crate) fn classify(self) -> (u8, Result<LocalFree, LocalBlock>) {
        let flags = self.0.flags();
        if flags & pflags::SLOW_FREE != 0 {
            return (flags, Err(self));
        }
        let block = self.0.p.as_ptr();
        (flags, Ok(self.free_at(block)))
    }

    /// The block from its start (`_mi_page_ptr_unalign`), to free.
    #[inline(always)]
    pub(crate) fn into_free(self) -> LocalFree {
        let block = self.get().start();
        self.free_at(block)
    }

    /// The free of the block from `block`, its start.
    #[inline(always)]
    fn free_at(self, block: *mut u8) -> LocalFree {
        // A page of a segment the calling thread owns, live while the
        // block is.
        LocalFree(Freeing {
            page: self.0.page,
            block,
        })
    }
}

/// A block the calling thread frees into a page of a segment it owns: the
/// start of an allocated block of `page`, not freed, which nothing uses any
/// more. Not `Copy`, neither `Send` nor `Sync`.
///
/// It names its page and lends no view of it but in a [`Region`]
/// ([`page`](Self::page)): the page is live while the block is, and the
/// pages its queue links reach are live while nothing is released.
pub(crate) struct Freeing {
    page: NonNull<Page>,
    block: *mut u8,
}

impl Freeing {
    /// The block at `block` of `page`.
    ///
    /// # Safety
    /// `page` is a page of a segment the calling thread owns, and `block`
    /// the start of an allocated block of it, not freed, that the caller
    /// frees now: nothing uses it any more.
    #[inline(always)]
    pub(crate) unsafe fn new(page: PageRef<'_>, block: *mut u8) -> Freeing {
        Freeing {
            page: page.non_null(),
            block,
        }
    }

    /// The block's page, in `region`: a page of the thread, live when the
    /// region began (its block was), and nothing is released in a region.
    #[inline(always)]
    pub(crate) fn page<'a>(&self, _region: Region<'a>) -> PageRef<'a> {
        PageRef::in_region(self.page)
    }

    /// Push the block on `local_free` and decrement `used`
    /// (`mi_free_block_local`): `mi_check_is_double_free` under
    /// [`MI_CHECK_DOUBLE_FREE`], then [`block_free`].
    ///
    /// The prefilter first, on the padding rather than upstream's first word
    /// (`mi_block_could_be_double_free`), which the caller's data may leave
    /// uninitialised: a canary that is not the block's ([`canary_spent`]), as
    /// a free leaves it. An overflow passes too; that costs one walk of the
    /// three lists, then the padding check reports it. A block found on one
    /// is reported as `EAGAIN`, and then the process aborts, where upstream
    /// drops the free and goes on.
    ///
    /// [`canary_spent`]: crate::free::canary_spent
    ///
    /// Returns `used` before the decrement: 1 means the page just emptied; 0
    /// (or negative as `i32`) means the count was already 0, a double free,
    /// and the caller aborts via [`double_free_abort`] (an rs_alloc check
    /// upstream does not make). Callers test `was as i32 <= 1`: the flags of
    /// the decrement itself, so the count is one read-modify-write.
    ///
    /// [`double_free_abort`]: crate::free::double_free_abort
    #[inline(always)]
    #[must_use = "a return below 1 is a double free the caller must abort on"]
    pub(crate) fn push_local(self) -> u32 {
        let page = self.page.as_ptr();
        let block = self.block;
        // SAFETY: the start of an allocated block of `page`, a page of the
        // thread, which the caller frees (type invariant): it is not null,
        // and the page's lists are the thread's. `block_free` reads only
        // fields the list view does not write, and writes only the block,
        // which is the caller's.
        unsafe {
            let b = FreeBlock::from_raw(NonNull::new_unchecked(block.cast()));
            let mut lists = PageLists::of(page);
            let mut bytes = BlockBytes::of(page, block);
            if MI_CHECK_DOUBLE_FREE && canary_spent(&bytes) {
                lists.abort_if_listed(&b);
            }
            block_free(&mut bytes, true);
            lists.push_local(b)
        }
    }
}

/// The [`Freeing`] of a [`LocalBlock`]: a free entry's. Not `Copy`,
/// neither `Send` nor `Sync`. [`free`](Self::free) and
/// [`with_heap`](Self::with_heap) (`raw::thread`) consume it.
pub(crate) struct LocalFree(Freeing);

impl LocalFree {
    /// The block's page, for the free's own steps in [`crate::raw`]. The
    /// view has the lifetime its caller gives it: it is used before the
    /// free ends, and after its block is pushed only by the retire the
    /// free ends with.
    #[inline(always)]
    pub(in crate::raw) fn page<'a>(&self) -> LocalPage<'a> {
        LocalPage(PageRef::in_region(self.0.page))
    }

    /// The free itself.
    #[inline(always)]
    pub(in crate::raw) fn into_inner(self) -> Freeing {
        self.0
    }
}

/// The page of a [`LocalFree`]: a page of a segment the calling thread
/// owns, for the steps of one free. `Copy`, neither `Send` nor `Sync`;
/// private to [`crate::raw`].
#[derive(Clone, Copy)]
pub(in crate::raw) struct LocalPage<'a>(PageRef<'a>);

impl<'a> LocalPage<'a> {
    /// The page.
    #[inline(always)]
    pub(in crate::raw) fn get(self) -> PageRef<'a> {
        self.0
    }
}

/// What `mi_unsafe_heap_page_is_under_utilized` reads of the page of a
/// block the calling thread holds and owns: values, not a view.
pub(crate) struct LocalUse {
    /// Blocks in use.
    pub(crate) used: u32,
    /// Blocks carved so far.
    pub(crate) capacity: u32,
    /// Blocks the page holds.
    pub(crate) reserved: u32,
    /// Whether the page is the front of its queue.
    pub(crate) front: bool,
    /// The heap the page names (`xheap`).
    pub(crate) heap: *const crate::page::DelayedList,
}

/// A live block and its page, for `'a`: a [`LiveBlock`], borrowed, or a
/// block a reader that does not hold it reads ([`LiveRef::from_raw`]). Its
/// methods only read the page's fixed fields, and the block's padding
/// through a [`PaddingView`](crate::page::PaddingView), which any number of
/// threads may do at once; a write or a free takes the [`LiveBlock`].
/// `Copy`, neither `Send` nor `Sync`.
#[derive(Clone, Copy)]
pub(crate) struct LiveRef<'a> {
    p: NonNull<u8>,
    page: NonNull<Page>,
    _block: PhantomData<&'a LiveBlock>,
}

impl<'a> LiveRef<'a> {
    /// The live block at `p`, read for `'a`; `None` for null.
    ///
    /// # Safety
    /// `p` is null, or a pointer this allocator returned from an
    /// allocation (the block's start, or the interior pointer of an aligned
    /// allocation) that no thread frees, moves or resizes during `'a`.
    #[inline(always)]
    pub(crate) unsafe fn from_raw(p: *mut u8) -> Option<LiveRef<'a>> {
        let nn = NonNull::new(p)?;
        debug_foreign_pointer_guard(p);
        let seg = ptr_segment(p);
        // SAFETY: `p` is a live block of this allocator (contract), so `seg`
        // is its live segment, and a page of a live block is not null.
        let page = unsafe { NonNull::new_unchecked(segment_page_of(seg, p)) };
        Some(LiveRef {
            p: nn,
            page,
            _block: PhantomData,
        })
    }

    /// The pointer as it was handed out.
    #[inline(always)]
    pub(crate) fn as_ptr(self) -> *mut u8 {
        self.p.as_ptr()
    }

    /// The block's segment.
    #[inline(always)]
    pub(crate) fn segment(self) -> *mut Segment {
        ptr_segment(self.as_ptr())
    }

    /// The block's page.
    #[inline(always)]
    pub(crate) fn page(self) -> *mut Page {
        self.page.as_ptr()
    }

    /// The block's page, read for `'a`: its fixed fields only, from any
    /// thread (the page of a live block is live, and its block size, area
    /// and keys do not change while a block of it lives).
    #[inline(always)]
    fn view(self) -> FixedPage<'a> {
        FixedPage::of_live_block(self.page)
    }

    /// The page's flags (`Relaxed`), `pflags`.
    #[inline(always)]
    pub(crate) fn flags(self) -> u8 {
        self.view().flags().load(Ordering::Relaxed)
    }

    /// `mi_page_block_size`: the block size of the page, padding included.
    #[inline(always)]
    pub(crate) fn block_size(self) -> usize {
        self.view().block_size()
    }

    /// Whether the calling thread owns the block's segment (always, in a
    /// single-context build, which skips the load). `Acquire`, not
    /// upstream's relaxed load: it pairs with an abandoning thread's
    /// release, so the page state read after it cannot predate an adoption.
    #[inline(always)]
    pub(crate) fn is_local(self) -> bool {
        crate::ONE_THREAD || {
            // SAFETY: the segment of a held block is live (type invariant);
            // `thread_id` is atomic.
            let owner = unsafe { (*self.segment()).thread_id.load(Ordering::Acquire) };
            owner == crate::init::thread_id()
        }
    }

    /// The use of the block's page when the calling thread owns its
    /// segment ([`is_local`](Self::is_local)); `None` otherwise.
    #[inline(always)]
    pub(crate) fn local_use(self) -> Option<LocalUse> {
        self.is_local().then(|| {
            // A page of a segment the calling thread owns, live while the
            // block is held (`'a`): its owner-only fields are the thread's.
            let pg: PageRef<'a> = PageRef::in_region(self.page);
            LocalUse {
                used: pg.used(),
                capacity: pg.capacity(),
                reserved: pg.reserved(),
                front: pg.prev_ptr().is_null(),
                heap: pg.xheap().load(Ordering::Acquire),
            }
        })
    }

    /// Whether the block's memory is pinned (`memid.is_pinned`: large OS
    /// pages, or memory that cannot be decommitted or protected).
    #[inline(always)]
    pub(crate) fn is_pinned(self) -> bool {
        self.view().is_pinned()
    }

    /// `_mi_page_ptr_unalign`: the start of the block, which is the pointer
    /// itself unless the page carries `has_aligned`.
    #[inline(always)]
    pub(crate) fn start(self) -> *mut u8 {
        if self.flags() & pflags::HAS_ALIGNED == 0 {
            return self.as_ptr();
        }
        self.unalign()
    }

    /// The start of the block whatever the page's flags: the pointer less
    /// its offset in its block, a mask for a power-of-two block size
    /// (`_mi_page_ptr_unalign`'s `block_size_shift` arm).
    #[inline(always)]
    pub(crate) fn unalign(self) -> *mut u8 {
        let p = self.as_ptr();
        let area = self.view().area();
        let diff = p.addr() - area.addr();
        let bsize = self.block_size();
        let mask = bsize.wrapping_sub(1);
        // `checked_rem`: a live page's block size is never 0, and a
        // division the compiler cannot prove safe is a panic site.
        let adjust = if bsize & mask == 0 {
            diff & mask
        } else {
            diff.checked_rem(bsize).unwrap_or(0)
        };
        p.wrapping_sub(adjust)
    }
}

/// Catch a FOREIGN pointer handed to `free` and the other entries that take
/// a block — one this allocator never returned — before it is used to
/// derive metadata (residual risk R-001 of the threat model).
///
/// The entry masks the pointer to a 32 MiB segment base and reads the owner
/// table out of it. For a pointer we own that is correct by construction;
/// for a pointer belonging to *another* allocator it reads whatever happens
/// to sit at that address and follows it. That is the mechanism behind
/// mixed-allocator crashes (a jemalloc-linked redis under `LD_PRELOAD`), and
/// upstream mimalloc's `mi_free` has the identical shape.
///
/// The global segment map already answers "is this address in a window we
/// own?" in one load and one bit test (it serves
/// `mi_is_in_heap_region`). It is wired here **under `debug_assertions` and
/// `debug_checks` only**, because:
///
///   * it is a DIAGNOSTIC, not a safety oracle — a racing segment release can
///     flip the answer, so a hard release-mode abort could fire on a
///     legitimate free; and
///   * on the release fast path it would cost a dependent load of a 1 MiB
///     sparse table per free, which is exactly the kind of cost this crate
///     measures before adopting.
///
/// What it buys: every test, every Miri run, every fuzz iteration and every
/// debug-built consumer turns "mysterious corruption later" into "this
/// pointer was not ours, at this call". That is where the bug is findable.
///
/// The check is `assert!`, not `debug_assert!`. A `debug_assert!` inside this
/// cfg compiles OUT of `--release --features debug_checks`, which would make
/// the feature vacuous in exactly the build a consumer enables it for.
#[inline(always)]
fn debug_foreign_pointer_guard(p: *mut u8) {
    #[cfg(any(debug_assertions, feature = "debug_checks"))]
    {
        assert!(
            crate::segment_map::contains(p),
            "rs_alloc: free() or realloc() called on a pointer this allocator never \
             returned ({p:p} is not in any registered segment window). A foreign pointer \
             here reads metadata from memory we do not own — see UNSAFE.md and R-001."
        );
    }
    #[cfg(not(any(debug_assertions, feature = "debug_checks")))]
    {
        let _ = p;
    }
}
