//! Allocation and reallocation of the v3 core (upstream `src/alloc/alloc.c`).
//!
//! The fast path is upstream's: the theap from the thread-local slot, the
//! direct page of the size, pop its `free` list. Aligned allocation is in
//! `alloc_aligned.rs`, the free in `free.rs`.

use core::ptr::{self, NonNull};

use super::geometry::SIZE_SIZE;
use super::page::{
    Block, LARGE_MAX_OBJ_SIZE, MAX_ALLOC_SIZE, PADDING, PADDING_SIZE, Page, SMALL_SIZE_MAX,
    block_size_of,
};
use super::pages::malloc_generic;
use super::theap::{Heap, Theap, heap_theap, theap_default};
use crate::prim::ENOMEM;

pub(crate) use super::alloc_aligned::theap_malloc_zero_aligned_at;
#[cfg(test)]
pub use super::alloc_aligned::{malloc_aligned, malloc_aligned_at};
#[cfg(test)]
pub use super::free::usable_size;
pub use super::free::{LiveBlock, free};

/// `MI_REALLOC_SHRINK_FACTOR`.
const REALLOC_SHRINK_FACTOR: usize = 8;

/// Zero `n` bytes of a block from `p` (`mi_memzero_block`).
///
/// # Safety
/// `[p, p + n)` lies in one block that the caller was just handed, or is
/// giving up.
#[inline]
pub(super) unsafe fn zero_block(p: *mut u8, n: usize) {
    // SAFETY: by the contract, committed memory the caller alone holds.
    unsafe { ptr::write_bytes(p, 0, n) };
}

/// The rest of `mi_page_malloc_zero` once a block is popped: zero it, or
/// clear its link (`MI_SECURE`), and set its padding up. `size` is the size
/// asked for plus [`PADDING_SIZE`].
#[inline(always)]
pub(crate) fn finish_block(page: &Page, block: NonNull<Block>, size: usize, zero: bool) -> *mut u8 {
    let p = block.as_ptr().cast::<u8>();
    if zero {
        let n = if page.free_is_zero() {
            core::mem::size_of::<Block>()
        } else {
            page.usable_block_size()
        };
        // SAFETY: the block was just popped off the page's free list: its
        // usable bytes are committed and the caller's alone.
        unsafe { zero_block(p, n) };
    } else if super::page::SECURE {
        // Do not leak the encoded link.
        // SAFETY: as above, the first word of the block.
        unsafe { zero_block(p, core::mem::size_of::<Block>()) };
    }
    if PADDING {
        // SAFETY: as above; the page's bin holds `size` bytes.
        unsafe { page.setup_padding(p, size) };
    }
    p
}

/// The size of a small request with its padding (`mi_theap_nonnull_xmalloc_small_zero`):
/// with [`PADDING`], 0 bytes are asked as a word.
#[inline(always)]
pub(crate) const fn small_padded(size: usize) -> usize {
    if PADDING && size == 0 {
        SIZE_SIZE + PADDING_SIZE
    } else {
        size + PADDING_SIZE
    }
}

/// `mi_theap_malloc_zero_ex`: `size` bytes from `theap`, null when out of
/// memory.
#[inline(always)]
pub fn theap_malloc_zero(theap: &'static Theap, size: usize, zero: bool) -> *mut u8 {
    // The fast path apart from `theap_malloc_zero_page`: through its
    // `Option<(_, &Page)>`, the pop would test the page for null.
    if size <= SMALL_SIZE_MAX {
        let size = small_padded(size);
        if let Some(p) = theap_malloc_small_zero(theap, size, zero) {
            return p;
        }
        return malloc_generic_block(theap, size, zero);
    }
    malloc_generic_block(theap, size.saturating_add(PADDING_SIZE), zero)
}

/// A direct pop for a small request with its padding included.
#[inline(always)]
pub(super) fn theap_malloc_small_zero(theap: &Theap, size: usize, zero: bool) -> Option<*mut u8> {
    let page = theap.free_small_page(size);
    Some(finish_block(page, page.pop_free()?, size, zero))
}

/// A block without its page. The direct path can tail-call this on a miss.
#[cold]
#[inline(never)]
fn malloc_generic_block(theap: &'static Theap, size: usize, zero: bool) -> *mut u8 {
    malloc_generic(theap, size, zero, 0).map_or(ptr::null_mut(), |(p, _)| p)
}

/// As [`theap_malloc_zero`], with the page and a huge alignment.
#[inline(always)]
pub(super) fn theap_malloc_zero_page(
    theap: &'static Theap,
    size: usize,
    zero: bool,
    huge_alignment: usize,
) -> Option<(*mut u8, &'static Page)> {
    if size <= SMALL_SIZE_MAX && huge_alignment == 0 {
        let size = small_padded(size);
        let page = theap.free_small_page(size);
        if let Some(block) = page.pop_free() {
            return Some((finish_block(page, block, size, zero), page));
        }
        return malloc_generic(theap, size, zero, 0);
    }
    malloc_generic(
        theap,
        size.saturating_add(PADDING_SIZE),
        zero,
        huge_alignment,
    )
}

/// `mi_malloc`.
#[inline]
pub fn malloc(size: usize) -> *mut u8 {
    theap_malloc_zero(theap_default(), size, false)
}

/// `mi_zalloc`.
#[inline]
pub fn zalloc(size: usize) -> *mut u8 {
    theap_malloc_zero(theap_default(), size, true)
}

/// `mi_theap_malloc`: `size` bytes from `theap`.
#[inline]
pub fn theap_malloc(theap: &'static Theap, size: usize) -> *mut u8 {
    theap_malloc_zero(theap, size, false)
}

/// `mi_theap_zalloc`.
#[inline]
pub fn theap_zalloc(theap: &'static Theap, size: usize) -> *mut u8 {
    theap_malloc_zero(theap, size, true)
}

// ---------------------------------------------------------------------------
// Small allocation
// ---------------------------------------------------------------------------

/// `mi_theap_malloc_small`: for `size <= SMALL_SIZE_MAX` (a larger request
/// is a full allocation: upstream's is undefined).
#[inline]
pub fn theap_malloc_small(theap: &'static Theap, size: usize) -> *mut u8 {
    theap_malloc_zero(theap, size, false)
}

/// `mi_theap_zalloc_small`.
#[inline]
pub fn theap_zalloc_small(theap: &'static Theap, size: usize) -> *mut u8 {
    theap_malloc_zero(theap, size, true)
}

/// `mi_theap_wmalloc_small`: `wsize` words, `wsize <= SMALL_WSIZE_MAX`.
#[inline]
pub fn theap_wmalloc_small(theap: &'static Theap, wsize: usize) -> *mut u8 {
    theap_malloc_zero(theap, wsize.saturating_mul(SIZE_SIZE), false)
}

/// `mi_theap_wzalloc_small`.
#[inline]
pub fn theap_wzalloc_small(theap: &'static Theap, wsize: usize) -> *mut u8 {
    theap_malloc_zero(theap, wsize.saturating_mul(SIZE_SIZE), true)
}

/// `mi_malloc_small`.
#[inline]
pub fn malloc_small(size: usize) -> *mut u8 {
    theap_malloc_small(theap_default(), size)
}

/// `mi_zalloc_small`.
#[inline]
pub fn zalloc_small(size: usize) -> *mut u8 {
    theap_zalloc_small(theap_default(), size)
}

/// `mi_wmalloc_small`.
#[inline]
pub fn wmalloc_small(wsize: usize) -> *mut u8 {
    theap_wmalloc_small(theap_default(), wsize)
}

/// `mi_wzalloc_small`.
#[inline]
pub fn wzalloc_small(wsize: usize) -> *mut u8 {
    theap_wzalloc_small(theap_default(), wsize)
}

// ---------------------------------------------------------------------------
// Heap forms: through the calling thread's theap of the heap
// ---------------------------------------------------------------------------

/// `_mi_heap_theap`: this thread's theap of `heap`, made on first use;
/// `None` (`ENOMEM`) when out of memory or the heap is deleted, where
/// upstream's failed theap makes every allocation fail.
#[inline]
pub(super) fn heap_theap_or_fail(heap: &'static Heap) -> Option<&'static Theap> {
    let t = heap_theap(heap);
    if t.is_none() {
        theap_failed();
    }
    t
}

/// An allocation through a theap that could not be had.
#[cold]
#[inline(never)]
fn theap_failed() {
    crate::prim::set_errno(ENOMEM);
}

/// `mi_heap_malloc`.
#[inline]
pub fn heap_malloc(heap: &'static Heap, size: usize) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| theap_malloc(t, size))
}

/// `mi_heap_zalloc`.
#[inline]
pub fn heap_zalloc(heap: &'static Heap, size: usize) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| theap_zalloc(t, size))
}

/// `mi_heap_malloc_small`.
#[inline]
pub fn heap_malloc_small(heap: &'static Heap, size: usize) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| theap_malloc_small(t, size))
}

/// `mi_heap_zalloc_small`.
#[inline]
pub fn heap_zalloc_small(heap: &'static Heap, size: usize) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| theap_zalloc_small(t, size))
}

// ---------------------------------------------------------------------------
// `calloc` and `mallocn`
// ---------------------------------------------------------------------------

/// `_mi_error_count_size_overflow`: `ENOMEM` (upstream reports only in a
/// debug build).
#[cold]
#[inline(never)]
fn error_count_size_overflow() {
    crate::prim::set_errno(ENOMEM);
}

/// `mi_count_size_overflow`: `count * size`, or `None` (`ENOMEM`) when it
/// overflows.
#[inline]
pub(super) fn count_size_overflow(count: usize, size: usize) -> Option<usize> {
    let total = count.checked_mul(size);
    if total.is_none() {
        error_count_size_overflow();
    }
    total
}

/// `mi_count_size_saturate`: `count * size`, `usize::MAX` when it
/// overflows.
#[inline]
pub(super) fn count_size_saturate(count: usize, size: usize) -> usize {
    count.saturating_mul(size)
}

/// `mi_theap_calloc`: `count * size` zeroed bytes. An overflow asks for
/// `usize::MAX` bytes, which the generic path refuses (`ENOMEM`): no call
/// out of the fast path.
#[inline]
pub fn theap_calloc(theap: &'static Theap, count: usize, size: usize) -> *mut u8 {
    theap_zalloc(theap, count.saturating_mul(size))
}

/// `mi_calloc`.
#[inline]
pub fn calloc(count: usize, size: usize) -> *mut u8 {
    theap_calloc(theap_default(), count, size)
}

/// `mi_heap_calloc`.
#[inline]
pub fn heap_calloc(heap: &'static Heap, count: usize, size: usize) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| theap_calloc(t, count, size))
}

/// `mi_mallocn`: `count * size` bytes, not zeroed; null (`ENOMEM`) on an
/// overflow.
#[inline]
pub fn mallocn(count: usize, size: usize) -> *mut u8 {
    count_size_overflow(count, size).map_or(ptr::null_mut(), malloc)
}

/// `mi_heap_mallocn`.
#[inline]
pub fn heap_mallocn(heap: &'static Heap, count: usize, size: usize) -> *mut u8 {
    count_size_overflow(count, size).map_or(ptr::null_mut(), |total| heap_malloc(heap, total))
}

// ---------------------------------------------------------------------------
// Allocation with the usable size (`mi_umalloc` and friends)
// ---------------------------------------------------------------------------

/// `mi_theap_umalloc_zero`: `size` bytes and their usable size (as
/// [`usable_size`]); `(null, 0)` when out of memory, where upstream
/// leaves the size unwritten.
#[inline]
fn theap_umalloc_zero(theap: &'static Theap, size: usize, zero: bool) -> (*mut u8, usize) {
    match theap_malloc_zero_page(theap, size, zero, 0) {
        // SAFETY: `p` was just allocated from `page`.
        Some((p, page)) => (p, unsafe { page.usable_size_of_fresh(p) }),
        None => (ptr::null_mut(), 0),
    }
}

/// `mi_umalloc`.
#[inline]
pub fn umalloc(size: usize) -> (*mut u8, usize) {
    theap_umalloc_zero(theap_default(), size, false)
}

/// `mi_uzalloc`.
#[inline]
pub fn uzalloc(size: usize) -> (*mut u8, usize) {
    theap_umalloc_zero(theap_default(), size, true)
}

/// `mi_umalloc_small`.
#[inline]
pub fn umalloc_small(size: usize) -> (*mut u8, usize) {
    theap_umalloc_zero(theap_default(), size, false)
}

/// `mi_uzalloc_small`.
#[inline]
pub fn uzalloc_small(size: usize) -> (*mut u8, usize) {
    theap_umalloc_zero(theap_default(), size, true)
}

/// `mi_ucalloc`: as [`calloc`]; `(null, 0)` (`ENOMEM`) on an overflow.
#[inline]
pub fn ucalloc(count: usize, size: usize) -> (*mut u8, usize) {
    count_size_overflow(count, size).map_or((ptr::null_mut(), 0), uzalloc)
}

/// `_mi_page_can_reset_tail`: the OS pages of a block of `page` can be
/// reset while it is live (a singleton page of memory that is not pinned,
/// where resets exist and purging is on).
fn page_can_reset_tail(page: &Page) -> bool {
    page.is_singleton()
        && !page.memid().is_pinned
        && crate::prim::HAS_RESET
        && crate::options::option_get(crate::options::PURGE_DELAY) >= 0
}

/// `_mi_page_reset_tail`: reset the whole OS pages of the unused tail
/// `[p + newsize, p + usable)` of a huge block shrunk in place. The usable
/// size is unchanged: the tail stays accessible, its contents undefined.
///
/// # Safety
/// `p` is a live block of `page` with `usable` usable bytes, held by the
/// caller, who gives up the bytes past `newsize`.
unsafe fn page_reset_tail(page: &Page, p: *mut u8, newsize: usize, usable: usize) {
    let ps = crate::os::os_page_size();
    if usable - newsize < ps || !page_can_reset_tail(page) {
        return;
    }
    // `_mi_os_reset` aligns inward to whole OS pages.
    let start = p.addr().wrapping_add(newsize).next_multiple_of(ps);
    let end = p.addr().wrapping_add(usable) & !(ps - 1);
    if end <= start {
        return;
    }
    // SAFETY: `[start, end)` lies in the usable bytes of the block (inward
    // rounding), committed memory of its page that lives while the block
    // does; the caller holds the block and gives these bytes up.
    let r = unsafe { crate::prim::Range::from_raw_parts(p.with_addr(start), end - start) };
    if let Some(r) = r {
        let stats = crate::stats::main();
        stats.reset.increase(end - start);
        stats.reset_calls.increase(1);
        // A refused reset leaves the bytes as they were.
        let _ = r.reset();
    }
}

/// `mi_realloc_is_in_place`: in place when the block fits with at most
/// 12.5% waste, or when a huge block shrinks to at least half and its
/// tail can be reset.
pub(super) fn realloc_is_in_place(page: &Page, size: usize, newsize: usize) -> bool {
    if newsize > size {
        return false;
    }
    if newsize <= SMALL_SIZE_MAX && !page.is_small() {
        return false;
    }
    if newsize >= size - size / REALLOC_SHRINK_FACTOR {
        return true;
    }
    newsize > LARGE_MAX_OBJ_SIZE && newsize >= size / 2 && page_can_reset_tail(page)
}

/// `mi_realloc_shrink_in_place`: reset the tail of a huge block kept for
/// `newsize` bytes.
#[inline]
pub(super) fn realloc_shrink_in_place(b: &LiveBlock, newsize: usize, size: usize) {
    if size > LARGE_MAX_OBJ_SIZE && newsize < size {
        // SAFETY: `b` is a held block of its page with `size` usable bytes,
        // which keeps the first `newsize`.
        unsafe { page_reset_tail(b.page(), b.as_ptr(), newsize, size) };
    }
}

/// The heap of `theap` is the heap of `page` (`mi_theap_heap_peek`: the
/// empty theap has none).
#[inline(always)]
pub(super) fn theap_is_heap_of(theap: &Theap, page: &Page) -> bool {
    theap.is_initialized() && ptr::eq(page.heap(), theap.heap())
}

/// `mi_theap_realloc_zero_ex` of a held block: `newsize` bytes from
/// `theap` holding the first `min(oldsize, newsize)` bytes of `b`
/// (`oldsize` cut at its usable size), the bytes past them zeroed for
/// `zero`; `b` is freed on a move. In place when the block fits (see
/// [`realloc_is_in_place`]) and is of the theap's heap; `newsize == 0`
/// always moves, to a block whose first byte is 0. The new block and, for
/// `usable`, its usable size (else 0); `Err` gives the block back when out
/// of memory.
#[inline(always)]
fn theap_realloc_block(
    theap: &'static Theap,
    b: LiveBlock,
    oldsize: usize,
    newsize: usize,
    zero: bool,
    usable: bool,
) -> Result<(*mut u8, usize), LiveBlock> {
    let size = b.usable_size();
    let oldsize = oldsize.min(size);
    if newsize > 0
        && realloc_is_in_place(b.page(), size, newsize)
        && theap_is_heap_of(theap, b.page())
    {
        if zero && newsize > oldsize {
            // SAFETY: `[oldsize, size)` lies in the usable bytes of the
            // held block.
            unsafe { zero_block(b.as_ptr().add(oldsize), size - oldsize) };
        }
        realloc_shrink_in_place(&b, newsize, size);
        return Ok((b.into_raw(), size));
    }
    let (newp, newusable) = theap_malloc_usable(theap, newsize, zero || usable);
    if newp.is_null() {
        return Err(b);
    }
    let copy = newsize.min(oldsize);
    if zero && newusable > copy {
        // SAFETY: `newp` was just allocated with `newusable` usable bytes.
        unsafe { zero_block(newp.add(copy), newusable - copy) };
    } else if newsize == 0 {
        // SAFETY: as above, `newp` holds at least a word.
        unsafe { newp.write(0) };
    }
    // SAFETY: `b` is held with at least `copy` usable bytes and `newp` was
    // just allocated with at least `newsize`: distinct blocks that both
    // hold `copy` bytes.
    unsafe { ptr::copy_nonoverlapping(b.as_ptr(), newp, copy) };
    b.free();
    Ok((newp, newusable))
}

/// A fresh block of `size` bytes from `theap` and, when `usable`, its
/// usable size (else 0).
#[inline(always)]
fn theap_malloc_usable(theap: &'static Theap, size: usize, usable: bool) -> (*mut u8, usize) {
    if usable {
        match theap_malloc_zero_page(theap, size, false, 0) {
            // SAFETY: `p` was just allocated from `page`.
            Some((p, page)) => (p, unsafe { page.usable_size_of_fresh(p) }),
            None => (ptr::null_mut(), 0),
        }
    } else {
        (theap_malloc_zero(theap, size, false), 0)
    }
}

/// `mi_theap_realloc_zero_ex` of no block: an allocation of `newsize`
/// bytes, zeroed for `zero`, else with a first byte 0 for `newsize == 0`,
/// and its usable size.
fn theap_realloc_none(theap: &'static Theap, newsize: usize, zero: bool) -> (*mut u8, usize) {
    let (p, usable) = theap_malloc_usable(theap, newsize, true);
    if p.is_null() {
        return (p, 0);
    }
    if zero {
        // SAFETY: `p` was just allocated with `usable` usable bytes.
        unsafe { zero_block(p, usable) };
    } else if newsize == 0 {
        // SAFETY: as above, `p` holds at least a word.
        unsafe { p.write(0) };
    }
    (p, usable)
}

/// `_mi_theap_realloc_zero` of a held block, or of none.
#[inline(always)]
pub(super) fn theap_realloc_zero(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    zero: bool,
) -> *mut u8 {
    match b {
        None => theap_realloc_none(theap, newsize, zero).0,
        Some(b) => theap_realloc_block(theap, b, oldsize, newsize, zero, false)
            .map_or(ptr::null_mut(), |(p, _)| p),
    }
}

/// `mi_theap_realloc`: `newsize` bytes from `theap` holding the first
/// bytes of `b`, which is freed on success and kept on failure (null);
/// `None` allocates.
#[inline(always)]
pub fn theap_realloc(theap: &'static Theap, b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match b {
        None => theap_malloc(theap, newsize),
        Some(b) => theap_realloc_block(theap, b, usize::MAX, newsize, false, false)
            .map_or(ptr::null_mut(), |(p, _)| p),
    }
}

/// `mi_realloc` of a held block (`None` allocates).
#[inline]
pub fn realloc_live(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    theap_realloc(theap_default(), b, newsize)
}

/// `mi_realloc`: `newsize` bytes holding the first bytes of `p`; `p` is
/// freed on success, kept on failure (null). Null `p` allocates; a
/// pointer the checked lookup (`secure`) does not know gives null.
///
/// # Safety
/// As [`free`].
pub unsafe fn realloc(p: *mut u8, newsize: usize) -> *mut u8 {
    // SAFETY: the caller's contract.
    match unsafe { LiveBlock::from_raw_checked(p) } {
        Ok(b) => theap_realloc(theap_default(), b, newsize),
        Err(_) => ptr::null_mut(),
    }
}

/// `mi_theap_rezalloc_sized`: as [`theap_realloc`], the bytes past the
/// first `oldsize` (cut at the usable size of `b`) zeroed up to the new
/// usable size; `None` is a zeroed allocation.
#[inline]
pub fn theap_rezalloc_sized(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
) -> *mut u8 {
    match b {
        None => theap_zalloc(theap, newsize),
        b => theap_realloc_zero(theap, b, oldsize, newsize, true),
    }
}

/// `mi_theap_recalloc_sized`: [`theap_rezalloc_sized`] of `newcount *
/// size` bytes, the first `oldcount * size` kept; null (`ENOMEM`, the
/// block kept) on an overflow.
#[inline]
pub fn theap_recalloc_sized(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
) -> *mut u8 {
    match count_size_overflow(newcount, size) {
        Some(total) => theap_rezalloc_sized(theap, b, count_size_saturate(oldcount, size), total),
        None => ptr::null_mut(),
    }
}

/// `mi_theap_rezalloc`: [`theap_rezalloc_sized`] zeroing from the usable
/// size of `b`.
#[inline]
pub fn theap_rezalloc(theap: &'static Theap, b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    theap_rezalloc_sized(theap, b, usize::MAX, newsize)
}

/// `mi_theap_reallocf`: as [`theap_realloc`], but the block is freed on
/// failure.
#[inline]
pub fn theap_reallocf(theap: &'static Theap, b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match b {
        None => theap_malloc(theap, newsize),
        Some(b) => match theap_realloc_block(theap, b, usize::MAX, newsize, false, false) {
            Ok((p, _)) => p,
            Err(b) => {
                b.free();
                ptr::null_mut()
            }
        },
    }
}

/// `mi_reallocn`: [`realloc_live`] to `count * size` bytes; null
/// (`ENOMEM`, the block kept) on an overflow.
#[inline]
pub fn reallocn(b: Option<LiveBlock>, count: usize, size: usize) -> *mut u8 {
    match count_size_overflow(count, size) {
        Some(total) => realloc_live(b, total),
        None => ptr::null_mut(),
    }
}

/// `mi_reallocf`.
#[inline]
pub fn reallocf(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    theap_reallocf(theap_default(), b, newsize)
}

/// What `mi_urealloc` writes: the usable size of the block given (0 for
/// none), and that of the result, `None` when out of memory (left
/// unwritten upstream).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsableSizes {
    /// `*usable_size_pre`.
    pub pre: usize,
    /// `*usable_size_post`.
    pub post: Option<usize>,
}

/// `mi_urealloc`: [`realloc_live`] with the usable sizes before and after.
pub fn urealloc(b: Option<LiveBlock>, newsize: usize) -> (*mut u8, UsableSizes) {
    let theap = theap_default();
    match b {
        None => {
            let (p, post) = theap_realloc_none(theap, newsize, false);
            let post = (!p.is_null()).then_some(post);
            (p, UsableSizes { pre: 0, post })
        }
        Some(b) => {
            let pre = b.usable_size();
            match theap_realloc_block(theap, b, usize::MAX, newsize, false, true) {
                Ok((p, post)) => (
                    p,
                    UsableSizes {
                        pre,
                        post: Some(post),
                    },
                ),
                Err(_) => (ptr::null_mut(), UsableSizes { pre, post: None }),
            }
        }
    }
}

/// `mi_rezalloc_sized`.
#[inline]
pub fn rezalloc_sized(b: Option<LiveBlock>, oldsize: usize, newsize: usize) -> *mut u8 {
    theap_rezalloc_sized(theap_default(), b, oldsize, newsize)
}

/// `mi_recalloc_sized`.
#[inline]
pub fn recalloc_sized(
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
) -> *mut u8 {
    theap_recalloc_sized(theap_default(), b, oldcount, newcount, size)
}

/// `mi_rezalloc`: [`rezalloc_sized`] zeroing from the usable size of `b`.
#[inline]
pub fn rezalloc(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    rezalloc_sized(b, usize::MAX, newsize)
}

/// `mi_recalloc`: [`recalloc_sized`] zeroing from the usable size of `b`.
#[inline]
pub fn recalloc(b: Option<LiveBlock>, newcount: usize, size: usize) -> *mut u8 {
    recalloc_sized(b, usize::MAX, newcount, size)
}

/// `mi_heap_realloc`.
#[inline]
pub fn heap_realloc(heap: &'static Heap, b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| theap_realloc(t, b, newsize))
}

/// `mi_heap_reallocn`.
#[inline]
pub fn heap_reallocn(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    count: usize,
    size: usize,
) -> *mut u8 {
    match count_size_overflow(count, size) {
        Some(total) => heap_realloc(heap, b, total),
        None => ptr::null_mut(),
    }
}

/// `mi_heap_reallocf`: the block is freed on failure, also when the
/// heap's theap cannot be had.
#[inline]
pub fn heap_reallocf(heap: &'static Heap, b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match heap_theap_or_fail(heap) {
        Some(t) => theap_reallocf(t, b, newsize),
        None => {
            if let Some(b) = b {
                b.free();
            }
            ptr::null_mut()
        }
    }
}

/// `mi_heap_rezalloc_sized`.
#[inline]
pub fn heap_rezalloc_sized(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_rezalloc_sized(t, b, oldsize, newsize)
    })
}

/// `mi_heap_recalloc_sized`.
#[inline]
pub fn heap_recalloc_sized(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_recalloc_sized(t, b, oldcount, newcount, size)
    })
}

/// `mi_heap_rezalloc`.
#[inline]
pub fn heap_rezalloc(heap: &'static Heap, b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    heap_rezalloc_sized(heap, b, usize::MAX, newsize)
}

/// `mi_heap_recalloc`.
#[inline]
pub fn heap_recalloc(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    newcount: usize,
    size: usize,
) -> *mut u8 {
    heap_recalloc_sized(heap, b, usize::MAX, newcount, size)
}

/// `mi_expand`: the block when it holds `newsize` bytes, else null; null
/// always with [`PADDING`], whose usable size is the size asked for.
#[inline]
pub fn expand(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match b {
        Some(b) if !PADDING && newsize <= b.usable_size() => b.into_raw(),
        _ => ptr::null_mut(),
    }
}

/// `mi_good_size`: the usable size an allocation of `size` bytes gets.
pub fn good_size(size: usize) -> usize {
    if size > MAX_ALLOC_SIZE - PADDING_SIZE {
        return size;
    }
    block_size_of(size) - PADDING_SIZE
}

#[cfg(test)]
mod tests;
