//! The free of the v3 core (upstream `src/alloc/free.c`).
//!
//! A free looks the page up (aligned metadata entry, or the page map),
//! compares the page's `xthread_id` with the caller's id, and pushes the
//! block on `local_free` when they match (with no flag set). A free from
//! another thread, or into an abandoned page, pushes the block on the
//! page's `xthread_free` list (`mi_free_block_mt`); when that push takes an
//! abandoned page over, the freeing thread frees it, reclaims it, maps it
//! again or gives it up (`mi_free_try_collect_mt`).

use core::marker::PhantomData;
use core::ptr::{self, NonNull};

use super::alloc::zero_block;
use super::arena_abandon::{
    Step, page_free_abandoned, page_heap, page_unabandon, try_reabandon_to_mapped,
};
use super::arena_page::PageMemory;
use super::page::{
    Block, LARGE_MAX_OBJ_SIZE, PAGE_FLAG_BITS, PAGE_FLAG_MASK, Page, SMALL_SIZE_MAX, ZERO_ON_FREE,
    ZERO_ON_FREE_MAX,
};
use super::page_map::{FREE_IS_CHECKED, ptr_page, safe_ptr_page};
use super::pages::{page_retire, page_unfull, theap_page_reclaim};
use super::theap::{Theap, heap_theap_peek, thread_id};
use crate::prim::EINVAL;

/// The page of a pointer handed out by this allocator (`mi_ptr_page`,
/// checked under `secure`); `None` for null, or for a pointer the checked
/// lookup does not know (reported).
///
/// # Safety
/// `p` is null, or a live allocation of this allocator (checked under
/// `secure`).
#[inline(always)]
pub(super) unsafe fn page_of(p: *mut u8, msg: &str) -> Option<&'static Page> {
    if p.is_null() {
        return None;
    }
    let page = if FREE_IS_CHECKED {
        let page = safe_ptr_page(p);
        if page.is_none() {
            crate::options::error_message(EINVAL, msg);
        }
        page?
    } else {
        // SAFETY: by the contract, `p` points into a live page of this
        // allocator, registered and with its aligned entries linked; it
        // derives from the page's memory, which holds the metadata.
        unsafe { ptr_page(p) }?
    };
    // SAFETY: a live page's metadata (the lookup only finds registered or
    // linked pages): initialised by `page_alloc_fresh`, and kept until the
    // page is freed, which needs all its blocks free, so not before `p` is.
    Some(unsafe { page.as_ref() })
}

/// `mi_free_block_local`: give a block of a page this thread owns back.
/// True if the caller needs to retire the page.
#[inline(always)]
fn free_block_local(
    page: &'static Page,
    block: NonNull<Block>,
    was_guarded: bool,
    check_full: bool,
) -> bool {
    // A guarded block's padding is in its guard page.
    // SAFETY: `block` is the start of a live block of `page` (the free's
    // contract), which the caller gives up.
    if !was_guarded && !unsafe { page.check_padding_on_free(block.as_ptr().cast()) } {
        return false;
    }
    // The cheap check for an immediate double free (others are found by
    // the padding, on allocation, or when the page is freed).
    if super::page::SECURE && page.is_local_free_head(block) {
        double_free_immediate();
        return false;
    }
    if !was_guarded {
        block_free_clear(page, block);
    }
    // SAFETY: as above.
    let unused = unsafe { page.push_local_free(block) };
    if unused {
        // A page freed empty again while retired stays retired.
        return page.retire_expire() == 0;
    }
    if check_full && page.is_in_full() {
        page_unfull(owner_theap(page), page);
    }
    false
}

/// `mi_block_free_clear`: under `secure`, zero a block being freed up to
/// `MI_ZERO_ON_FREE_MAX` bytes (its padding, past them, marks it freed).
#[inline(always)]
fn block_free_clear(page: &Page, block: NonNull<Block>) {
    if ZERO_ON_FREE {
        let n = page.usable_block_size().min(ZERO_ON_FREE_MAX);
        // SAFETY: a live block of `page` that the caller gives up (the
        // free's contract), committed; its usable bytes are its own.
        unsafe { zero_block(block.as_ptr().cast(), n) };
    }
}

/// `mi_free_double_immediate`.
#[cold]
#[inline(never)]
fn double_free_immediate() {
    crate::options::error_message(crate::prim::EAGAIN, "double free detected\n");
}

/// The theap of a page the calling thread owns.
#[inline]
fn owner_theap(page: &Page) -> &'static Theap {
    // SAFETY: only called on a free whose thread id matched the page's: the
    // page is in a queue of its `theap`, a live theap of this thread (a
    // theap unlinks or abandons each of its pages before it is freed, and
    // only its thread does that).
    unsafe { &*page.theap() }
}

/// `mi_free`: free `p`, a block of this allocator, or null.
///
/// # Safety
/// `p` is null, or a pointer this allocator returned (from `malloc`,
/// `zalloc`, the aligned allocations or `realloc`) and not freed since.
#[inline]
pub unsafe fn free(p: *mut u8) {
    // SAFETY: the caller's contract.
    let Some(page) = (unsafe { page_of(p, "mi_free: invalid pointer\n") }) else {
        return;
    };
    free_nonnull(p, page);
}

/// `mi_free_nonnull`: free `p`, a live allocation of `page` that the
/// caller gives up (the safe signature: every caller resolved `page` from
/// `p` under a contract that makes `p` live).
#[inline(always)]
fn free_nonnull(p: *mut u8, page: &'static Page) {
    let xtid = thread_id() ^ page.xthread_id();
    if xtid == 0 {
        // Owned, not full, no interior pointers: `p` is the block.
        let Some(block) = NonNull::new(p.cast::<Block>()) else {
            return;
        };
        if !free_block_local(page, block, false, false) {
            return;
        }
    }
    free_generic(p, NonNull::from(page), xtid);
}

/// Keep the storage for a potential page release off the local fast path.
/// A zero `xtid` means the block is already pushed and the page is empty.
#[inline(never)]
fn free_generic(p: *mut u8, page: NonNull<Page>, xtid: usize) {
    // SAFETY: free_nonnull hands over a live page, owned locally or kept
    // live by the block being freed. End the borrow before the release.
    let page = unsafe { page.as_ref() };
    let mem = if xtid <= PAGE_FLAG_MASK {
        if xtid == 0 || free_generic_local(page, p) {
            page_retire(owner_theap(page), page)
        } else {
            None
        }
    } else if xtid & PAGE_FLAG_MASK == 0 {
        NonNull::new(p.cast::<Block>()).and_then(|block| free_block_mt(page, block, false))
    } else {
        free_generic_mt(page, p)
    };
    if let Some(mem) = mem {
        mem.release();
    }
}

/// `mi_free_generic_local`: a free into a page of this thread with flags
/// (full, or with interior pointers): align down to the block.
/// Out of line under `guarded`, as upstream (it unguards); inlined into
/// `free` otherwise, where it is a few instructions.
#[cfg_attr(feature = "guarded", cold, inline(never))]
#[cfg_attr(not(feature = "guarded"), inline(always))]
fn free_generic_local(page: &'static Page, p: *mut u8) -> bool {
    if FREE_IS_CHECKED && !page.contains(p) {
        crate::options::error_message(EINVAL, "mi_free: invalid pointer\n");
        return false;
    }
    let Some((block, was_guarded)) = page_ptr_block_check(page, p) else {
        return false;
    };
    free_block_local(page, block, was_guarded, true)
}

/// `mi_free_generic_mt`: a free into another thread's (or an abandoned)
/// page with flags: align down to the block.
#[cold]
#[inline(never)]
fn free_generic_mt(page: &'static Page, p: *mut u8) -> Option<PageMemory> {
    if FREE_IS_CHECKED && !page.contains(p) {
        crate::options::error_message(EINVAL, "mi_free: invalid pointer\n");
        return None;
    }
    let (block, was_guarded) = page_ptr_block_check(page, p)?;
    free_block_mt(page, block, was_guarded)
}

/// `mi_page_ptr_block_check`: the block holding `p`, a pointer into a page
/// with flags, and whether it was a guarded object, whose guard page is
/// then lifted. `None` for null, or when the guard cannot be lifted (the
/// block stays out of use).
#[inline(always)]
fn page_ptr_block_check(page: &Page, p: *mut u8) -> Option<(NonNull<Block>, bool)> {
    if !page.has_interior_pointers() {
        return Some((NonNull::new(p.cast::<Block>())?, false));
    }
    let block = page.ptr_unalign(p);
    // SAFETY: by `free`'s contract, `p` is a live allocation of `page`, in
    // its block `block`.
    #[cfg(feature = "guarded")]
    if unsafe { super::sample::block_ptr_is_guarded(block, p) } {
        if !super::sample::page_block_unguard(page, block) {
            crate::options::error_message(
                crate::prim::EFAULT,
                "unable to lift the guard page of a guarded object\n",
            );
            return None;
        }
        return Some((NonNull::new(block.cast::<Block>())?, true));
    }
    Some((NonNull::new(block.cast::<Block>())?, false))
}

/// `mi_free_block_mt`: push a block on the thread-free list of a page this
/// thread does not own; if that took an abandoned page over, collect it.
/// The page's memory if that freed it. Reads only the page's fixed fields
/// unless the push made this thread the owner.
#[inline]
fn free_block_mt(
    page: &'static Page,
    block: NonNull<Block>,
    was_guarded: bool,
) -> Option<PageMemory> {
    // SAFETY: `block` is the start of a live block of `page` that the
    // caller (`free`) gives up; the padding is the block's own (a guarded
    // block's is in its guard page).
    if !was_guarded && !unsafe { page.check_padding_on_free(block.as_ptr().cast()) } {
        return None;
    }
    if !was_guarded {
        block_free_clear(page, block);
    }
    // SAFETY: as above.
    if unsafe { page.push_thread_free(block) } {
        free_try_collect_mt(page, block.as_ptr())
    } else {
        None
    }
}

/// `MI_MAX_RECLAIM_OBJ_SIZE`: pages of larger blocks are not reclaimed on
/// a free.
const MAX_RECLAIM_OBJ_SIZE: usize = LARGE_MAX_OBJ_SIZE / 4;
/// `page_max_reclaim` (a v3-only option): its default, no limit on the
/// pages a free reclaims into the theap they came from.
const PAGE_MAX_RECLAIM: isize = -1;
/// `page_cross_thread_max_reclaim` (a v3-only option): its default, the
/// queue length up to which a free reclaims another theap's page.
const PAGE_CROSS_THREAD_MAX_RECLAIM: isize = 32;

/// `mi_free_try_collect_mt`: this thread took over the abandoned `page` by
/// pushing `mt_free` on its thread-free list. Free it if it is unused,
/// else reclaim it into this thread's theap, map it again, or give it up.
#[cold]
#[inline(never)]
fn free_try_collect_mt(page: &'static Page, mt_free: *mut Block) -> Option<PageMemory> {
    let mt_free = if page.block_size() <= SMALL_SIZE_MAX {
        // Collect what follows `mt_free` without an atomic operation; the
        // `used` count may be high, but is 0 once every block is free.
        page.free_collect_partly(mt_free)
    } else {
        page.free_collect(false);
        ptr::null_mut()
    };
    if let Some(mem) = abandoned_page_collect_empty(page) {
        return Some(mem);
    }
    let reclaim_on_free = page_heap(page).reclaim_on_free();
    if page.block_size() <= MAX_RECLAIM_OBJ_SIZE
        && reclaim_on_free >= 0
        && let Step::Done(mem) = abandoned_page_try_reclaim(page, reclaim_on_free)
    {
        return mem;
    }
    if let Step::Done(mem) = try_reabandon_to_mapped(page) {
        return mem;
    }
    abandoned_page_unown_from_free(page, mt_free)
}

/// `mi_abandoned_page_collect_empty`: free an owned abandoned page with no
/// block in use.
fn abandoned_page_collect_empty(page: &'static Page) -> Option<PageMemory> {
    if !page.all_free() {
        return None;
    }
    page_unabandon(page);
    Some(page_free_abandoned(page))
}

/// `mi_abandoned_page_try_reclaim`: reclaim an owned abandoned page into
/// this thread's theap of its heap, if the thread has one: always into the
/// theap it came from (up to `page_max_reclaim` pages in the queue), into
/// another only with `reclaim_on_free == 1` and a quarter of it free (up
/// to `page_cross_thread_max_reclaim`).
fn abandoned_page_try_reclaim(page: &'static Page, reclaim_on_free: i64) -> Step {
    // Not on a thread that is done (a TLS destructor freeing late).
    let Some(theap) = heap_theap_peek(page_heap(page)) else {
        return Step::Declined;
    };
    if !theap.allow_page_reclaim() {
        return Step::Declined;
    }
    let in_threadpool = super::theap::in_threadpool();
    let max_reclaim = if ptr::eq(theap, page.theap()) {
        if in_threadpool {
            PAGE_CROSS_THREAD_MAX_RECLAIM
        } else {
            PAGE_MAX_RECLAIM
        }
    } else if reclaim_on_free == 1 && !in_threadpool && !page.is_used_at_frac(4) {
        PAGE_CROSS_THREAD_MAX_RECLAIM
    } else {
        return Step::Declined;
    };
    if max_reclaim >= 0
        && theap.queue_for_size(page.block_size()).count() > max_reclaim.unsigned_abs()
    {
        return Step::Declined;
    }
    page_unabandon(page);
    let mem = theap_page_reclaim(theap, page);
    theap.stats().pages_reclaim_on_free.increase(1, true);
    Step::Done(mem)
}

/// `mi_abandoned_page_unown_from_free`: give up an owned abandoned page
/// whose thread-free list starts at `head` (null: empty). Blocks freed
/// meanwhile are collected first, which may free the page or map it again.
fn abandoned_page_unown_from_free(page: &'static Page, head: *mut Block) -> Option<PageMemory> {
    let mut head = head;
    loop {
        let Err(mut tf) = page.try_unown_at(head) else {
            return None;
        };
        while Page::tf_block_addr(tf) != 0 {
            page.free_collect(false);
            if let Some(mem) = abandoned_page_collect_empty(page) {
                return Some(mem);
            }
            if let Step::Done(mem) = try_reabandon_to_mapped(page) {
                return mem;
            }
            tf = page.xthread_free_word();
        }
        page_heap(page)
            .subproc()
            .stats
            .pages_unown_cas_retry
            .increase(1, false);
        head = ptr::null_mut();
    }
}

/// `mi_usable_size`: the bytes usable at `p` (0 for null).
///
/// # Safety
/// As [`free`].
#[inline]
pub unsafe fn usable_size(p: *mut u8) -> usize {
    // SAFETY: the caller's contract.
    match unsafe { page_of(p, "mi_usable_size: invalid pointer\n") } {
        // SAFETY: as above, `p` is a live block of `page`.
        Some(page) => unsafe { page.usable_size_of(p) },
        None => 0,
    }
}

/// `mi_allocated_size`: the size of the block holding `p` (0 for null).
///
/// # Safety
/// As [`free`].
pub unsafe fn allocated_size(p: *mut u8) -> usize {
    // SAFETY: the caller's contract.
    match unsafe { page_of(p, "mi_allocated_size: invalid pointer\n") } {
        Some(page) => page.block_size(),
        None => 0,
    }
}

/// `MI_THREAD_ID_DETACHED`: no thread id is at or below it.
const THREAD_ID_DETACHED: usize = 2 << PAGE_FLAG_BITS;

/// `mi_thread_id_of`: the id of the thread that owns the page of `p`, 0
/// for null or a block of an abandoned page. The id is this port's
/// (`theap::thread_id`), not the OS's.
///
/// # Safety
/// As [`free`].
pub unsafe fn thread_id_of(p: *mut u8) -> usize {
    // SAFETY: the caller's contract.
    match unsafe { page_of(p, "mi_thread_id_of: invalid pointer\n") } {
        Some(page) if page.thread_id() > THREAD_ID_DETACHED => page.thread_id(),
        _ => 0,
    }
}

/// `mi_ufree`: free `p` and return its usable size (0 for null).
///
/// # Safety
/// As [`free`].
pub unsafe fn ufree(p: *mut u8) -> usize {
    // SAFETY: the caller's contract.
    let Some(page) = (unsafe { page_of(p, "mi_ufree: invalid pointer\n") }) else {
        return 0;
    };
    // SAFETY: as above, `p` is a live block of `page`.
    let usable = unsafe { page.usable_size_of(p) };
    free_nonnull(p, page);
    usable
}

/// `mi_free_small`: free a block of a small allocation (`malloc_small`).
/// This port has no shorter path for them: [`free`].
///
/// # Safety
/// As [`free`].
#[inline]
pub unsafe fn free_small(p: *mut u8) {
    // SAFETY: the caller's contract.
    unsafe { free(p) }
}

/// `mi_free_small_nonnull`: [`free_small`] of a non-null `p`.
///
/// # Safety
/// As [`free`].
#[inline]
pub unsafe fn free_small_nonnull(p: *mut u8) {
    // SAFETY: the caller's contract.
    unsafe { free(p) }
}

/// `mi_free_sized`: free `p`, allocated with `size` bytes. The size is not
/// checked (as upstream's release build): [`free`].
///
/// # Safety
/// As [`free`].
#[inline]
pub unsafe fn free_sized(p: *mut u8, size: usize) {
    let _ = size;
    // SAFETY: the caller's contract.
    unsafe { free(p) }
}

/// `mi_free_sized_aligned`: free `p`, allocated with `size` bytes at
/// `alignment`: [`free`].
///
/// # Safety
/// As [`free`].
#[inline]
pub unsafe fn free_sized_aligned(p: *mut u8, size: usize, alignment: usize) {
    let _ = (size, alignment);
    // SAFETY: the caller's contract.
    unsafe { free(p) }
}

/// `mi_free_aligned`: free `p`, allocated at `alignment`: [`free`].
///
/// # Safety
/// As [`free`].
#[inline]
pub unsafe fn free_aligned(p: *mut u8, alignment: usize) {
    let _ = alignment;
    // SAFETY: the caller's contract.
    unsafe { free(p) }
}

/// `mi_cfree`: free `p` if a page of this allocator holds it, and say so;
/// a pointer outside every page (or null) is left alone.
///
/// # Safety
/// `p` is null, a pointer this allocator returned and did not free since,
/// or an address in no page of this allocator. An address inside one of
/// its pages that is not such a pointer is not caught.
pub unsafe fn cfree(p: *mut u8) -> bool {
    let Some(page) = safe_ptr_page(p) else {
        return false;
    };
    // SAFETY: a page holds `p`, so by the contract `p` is a live
    // allocation of it, and the page lives at least as long as `p`.
    free_nonnull(p, unsafe { page.as_ref() });
    true
}

// ---------------------------------------------------------------------------
// Held blocks
// ---------------------------------------------------------------------------

/// A live block of this allocator that the calling thread holds, with its
/// page. Not `Copy`, neither `Send` nor `Sync`.
///
/// While the value lives nobody else frees, moves or resizes the block, so
/// its page lives, and the reallocations take it without looking the page
/// up again.
pub struct LiveBlock {
    p: NonNull<u8>,
    page: &'static Page,
    /// `!Send`, `!Sync`: the hold is the calling thread's.
    _held: PhantomData<*mut u8>,
}

impl LiveBlock {
    /// The block at `p`; `None` for null, and for a pointer the checked
    /// lookup (`secure`) does not know, which is reported.
    ///
    /// # Safety
    /// `p` is null, or a pointer this allocator returned and did not free
    /// since. Until the value is consumed or dropped, the caller holds the
    /// block: no other thread frees, moves or resizes it, and nothing else
    /// writes its bytes.
    #[inline(always)]
    pub unsafe fn from_raw(p: *mut u8) -> Option<LiveBlock> {
        // SAFETY: the caller's contract.
        unsafe { Self::from_raw_checked(p) }.ok().flatten()
    }

    /// As [`from_raw`](Self::from_raw), with a pointer the checked lookup
    /// (`secure`) does not know kept apart (`mi_ptr_page_validate`): the
    /// `mi_*` reallocations return null for it.
    ///
    /// # Errors
    /// [`InvalidPointer`] for such a pointer (reported).
    ///
    /// # Safety
    /// As [`from_raw`](Self::from_raw).
    #[inline(always)]
    pub unsafe fn from_raw_checked(p: *mut u8) -> Result<Option<LiveBlock>, InvalidPointer> {
        let Some(nn) = NonNull::new(p) else {
            return Ok(None);
        };
        // SAFETY: the caller's contract.
        match unsafe { page_of(p, "invalid pointer\n") } {
            Some(page) => Ok(Some(LiveBlock {
                p: nn,
                page,
                _held: PhantomData,
            })),
            None => Err(InvalidPointer),
        }
    }

    /// The pointer as it was handed out.
    #[inline(always)]
    pub fn as_ptr(&self) -> *mut u8 {
        self.p.as_ptr()
    }

    /// Give the hold up, for a block that stays where it is.
    #[inline(always)]
    pub fn into_raw(self) -> *mut u8 {
        self.p.as_ptr()
    }

    /// The block's page.
    #[inline(always)]
    pub(crate) fn page(&self) -> &'static Page {
        self.page
    }

    /// [`free`] the block.
    #[inline]
    pub fn free(self) {
        free_nonnull(self.p.as_ptr(), self.page);
    }

    /// [`usable_size`] of the block.
    #[inline(always)]
    pub fn usable_size(&self) -> usize {
        // SAFETY: a held block is live (type invariant).
        unsafe { self.page.usable_size_of(self.p.as_ptr()) }
    }

    /// [`allocated_size`] of the block.
    #[inline]
    pub fn allocated_size(&self) -> usize {
        self.page.block_size()
    }

    /// Zero the bytes `[from, to)` of the block, cut at its usable size.
    #[inline]
    pub fn zero(&mut self, from: usize, to: usize) {
        let to = to.min(self.usable_size());
        let from = from.min(to);
        // SAFETY: `[from, to)` lies in the usable bytes of the held block,
        // which nothing else writes meanwhile (type invariant).
        unsafe { zero_block(self.p.as_ptr().add(from), to - from) };
    }
}

/// A pointer the checked lookup (`secure`) does not know: no page of this
/// allocator holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidPointer;

#[cfg(test)]
mod tests;
