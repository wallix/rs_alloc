//! Aligned allocation of the v3 core (upstream `src/alloc/alloc-aligned.c`).

use core::ptr;

use super::alloc::{
    count_size_overflow, count_size_saturate, heap_theap_or_fail, realloc_is_in_place,
    realloc_shrink_in_place, theap_is_heap_of, theap_malloc_zero, theap_malloc_zero_page,
    theap_realloc_zero, zero_block,
};
use super::free::{LiveBlock, free, usable_size};
#[cfg(feature = "guarded")]
use super::page::Block;
use super::page::{
    MAX_ALIGN_SIZE, MAX_ALLOC_SIZE, PADDING_SIZE, PAGE_MAX_OVERALLOC_ALIGN,
    PAGE_MAX_START_BLOCK_ALIGN2, SMALL_SIZE_MAX, block_size_of, natural_alignment_of_size,
};
use super::theap::{Heap, Theap, theap_default};
use crate::prim::{EINVAL, ENOMEM, EOVERFLOW};

/// `mi_malloc_is_naturally_aligned`.
fn is_naturally_aligned(size: usize, alignment: usize) -> bool {
    if alignment > size {
        return false;
    }
    alignment <= natural_alignment_of_size(block_size_of(size))
}

/// `mi_theap_malloc_zero_aligned_at_overalloc`.
fn malloc_zero_aligned_overalloc(
    theap: &'static Theap,
    size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> *mut u8 {
    let (p, page) = if alignment > PAGE_MAX_OVERALLOC_ALIGN {
        if offset != 0 {
            crate::options::error_message(
                EOVERFLOW,
                "aligned allocation with a large alignment cannot be used with an alignment offset\n",
            );
            crate::prim::set_errno(EINVAL);
            return ptr::null_mut();
        }
        let oversize = if size <= SMALL_SIZE_MAX {
            SMALL_SIZE_MAX + 1
        } else {
            size
        };
        match theap_malloc_zero_page(theap, oversize, zero, alignment) {
            Some(r) => r,
            None => return ptr::null_mut(),
        }
    } else {
        let oversize = size.max(MAX_ALIGN_SIZE) + alignment - 1;
        match theap_malloc_zero_page(theap, oversize, zero, 0) {
            Some(r) => r,
            None => return ptr::null_mut(),
        }
    };
    let mask = alignment - 1;
    let poffset = p.addr().wrapping_add(offset) & mask;
    let adjust = if poffset == 0 { 0 } else { alignment - poffset };
    if adjust != 0 {
        page.set_has_interior_pointers(true);
        // A guarded object is at an offset in its block: tag the aligned
        // allocation (`mi_usable_size` tells the two apart), and shrink the
        // padding of the block (a guarded block keeps its own).
        #[cfg(feature = "guarded")]
        let base = {
            if adjust >= core::mem::size_of::<Block>() {
                // SAFETY: the first word of the allocation just made, this
                // thread's.
                unsafe { &*p.cast::<Block>() }.set_word(super::sample::BLOCK_TAG_ALIGNED);
            }
            page.ptr_unalign(p)
        };
        #[cfg(not(feature = "guarded"))]
        let base = p;
        // SAFETY: `base` is the block just allocated, this thread's.
        unsafe { page.padding_shrink(base, adjust + size) };
    }
    p.wrapping_add(adjust)
}

/// `mi_theap_malloc_zero_aligned_at_generic`.
fn malloc_zero_aligned_generic(
    theap: &'static Theap,
    size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> *mut u8 {
    if size > MAX_ALLOC_SIZE - PADDING_SIZE {
        crate::options::error_message(EINVAL, "aligned allocation request is too large\n");
        crate::prim::set_errno(ENOMEM);
        return ptr::null_mut();
    }
    // Only where no sample is due: a sample is placed at an offset.
    if offset == 0 && !theap.should_sample(size) && is_naturally_aligned(size, alignment) {
        let p = theap_malloc_zero(theap, size, zero);
        if p.addr() & (alignment - 1) == 0 {
            return p;
        }
        // Not reached but for a sample: the countdown is counted in
        // batches, so a sample can follow a check that saw none due.
        // SAFETY: `p` was just allocated and is not used elsewhere.
        unsafe { free(p) };
    }
    malloc_zero_aligned_overalloc(theap, size, alignment, offset, zero)
}

/// `mi_alignment_is_valid`: a power of two (non-zero).
#[inline(always)]
fn alignment_is_valid(alignment: usize) -> bool {
    alignment.is_power_of_two()
}

/// `mi_error_bad_alignment`: `EINVAL`, null.
#[cold]
#[inline(never)]
fn error_bad_alignment() -> *mut u8 {
    crate::options::error_message(
        EINVAL,
        "aligned allocation requires the alignment to be a power-of-two\n",
    );
    crate::prim::set_errno(EINVAL);
    ptr::null_mut()
}

/// `mi_theap_malloc_zero_aligned_at`.
#[inline]
pub fn theap_malloc_zero_aligned_at(
    theap: &'static Theap,
    mut size: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> *mut u8 {
    if !alignment_is_valid(alignment) {
        return error_bad_alignment();
    }
    if offset == 0
        && (alignment <= core::mem::size_of::<usize>()
            || (alignment <= MAX_ALIGN_SIZE && size >= alignment))
    {
        return theap_malloc_zero(theap, size, zero);
    }
    // With padding the size asked for stays, for the overflow check.
    if PADDING_SIZE == 0
        && offset == 0
        && size < alignment
        && alignment <= PAGE_MAX_START_BLOCK_ALIGN2
    {
        size = alignment;
    }
    if size <= SMALL_SIZE_MAX && alignment <= size && !theap.should_sample(size) {
        let page = theap.free_small_page(size + PADDING_SIZE);
        let free = page.free_head();
        if !free.is_null() && (free.addr().wrapping_add(offset) & (alignment - 1)) == 0 {
            return theap_malloc_zero(theap, size, zero);
        }
    }
    malloc_zero_aligned_generic(theap, size, alignment, offset, zero)
}

/// `mi_malloc_aligned`.
#[inline]
pub fn malloc_aligned(size: usize, alignment: usize) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap_default(), size, alignment, 0, false)
}

/// `mi_zalloc_aligned`.
#[inline]
pub fn zalloc_aligned(size: usize, alignment: usize) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap_default(), size, alignment, 0, true)
}

/// `mi_malloc_aligned_at`.
#[inline]
pub fn malloc_aligned_at(size: usize, alignment: usize, offset: usize) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap_default(), size, alignment, offset, false)
}

/// `mi_theap_malloc_aligned`.
#[inline]
pub fn theap_malloc_aligned(theap: &'static Theap, size: usize, alignment: usize) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap, size, alignment, 0, false)
}

/// `mi_theap_malloc_aligned_at`.
#[inline]
pub fn theap_malloc_aligned_at(
    theap: &'static Theap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap, size, alignment, offset, false)
}

/// `mi_theap_zalloc_aligned`.
#[inline]
pub fn theap_zalloc_aligned(theap: &'static Theap, size: usize, alignment: usize) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap, size, alignment, 0, true)
}

/// `mi_theap_zalloc_aligned_at`.
#[inline]
pub fn theap_zalloc_aligned_at(
    theap: &'static Theap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap, size, alignment, offset, true)
}

/// `mi_theap_calloc_aligned_at`: null (`ENOMEM`) when `count * size`
/// overflows.
#[inline]
pub fn theap_calloc_aligned_at(
    theap: &'static Theap,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    count_size_overflow(count, size).map_or(ptr::null_mut(), |total| {
        theap_zalloc_aligned_at(theap, total, alignment, offset)
    })
}

/// `mi_theap_calloc_aligned`.
#[inline]
pub fn theap_calloc_aligned(
    theap: &'static Theap,
    count: usize,
    size: usize,
    alignment: usize,
) -> *mut u8 {
    theap_calloc_aligned_at(theap, count, size, alignment, 0)
}

/// `mi_zalloc_aligned_at`.
#[inline]
pub fn zalloc_aligned_at(size: usize, alignment: usize, offset: usize) -> *mut u8 {
    theap_malloc_zero_aligned_at(theap_default(), size, alignment, offset, true)
}

/// `mi_calloc_aligned`.
#[inline]
pub fn calloc_aligned(count: usize, size: usize, alignment: usize) -> *mut u8 {
    theap_calloc_aligned_at(theap_default(), count, size, alignment, 0)
}

/// `mi_calloc_aligned_at`.
#[inline]
pub fn calloc_aligned_at(count: usize, size: usize, alignment: usize, offset: usize) -> *mut u8 {
    theap_calloc_aligned_at(theap_default(), count, size, alignment, offset)
}

/// `mi_umalloc_zero_aligned`: an aligned allocation and its usable size;
/// `(null, 0)` on failure, where upstream leaves the size unwritten.
fn umalloc_zero_aligned(size: usize, alignment: usize, zero: bool) -> (*mut u8, usize) {
    let p = theap_malloc_zero_aligned_at(theap_default(), size, alignment, 0, zero);
    // SAFETY: `p` is null or was just allocated.
    (p, unsafe { usable_size(p) })
}

/// `mi_umalloc_aligned`.
#[inline]
pub fn umalloc_aligned(size: usize, alignment: usize) -> (*mut u8, usize) {
    umalloc_zero_aligned(size, alignment, false)
}

/// `mi_uzalloc_aligned`.
#[inline]
pub fn uzalloc_aligned(size: usize, alignment: usize) -> (*mut u8, usize) {
    umalloc_zero_aligned(size, alignment, true)
}

/// `mi_heap_malloc_aligned`.
#[inline]
pub fn heap_malloc_aligned(heap: &'static Heap, size: usize, alignment: usize) -> *mut u8 {
    heap_malloc_aligned_at(heap, size, alignment, 0)
}

/// `mi_heap_malloc_aligned_at`.
#[inline]
pub fn heap_malloc_aligned_at(
    heap: &'static Heap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_malloc_aligned_at(t, size, alignment, offset)
    })
}

/// `mi_heap_zalloc_aligned`.
#[inline]
pub fn heap_zalloc_aligned(heap: &'static Heap, size: usize, alignment: usize) -> *mut u8 {
    heap_zalloc_aligned_at(heap, size, alignment, 0)
}

/// `mi_heap_zalloc_aligned_at`.
#[inline]
pub fn heap_zalloc_aligned_at(
    heap: &'static Heap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_zalloc_aligned_at(t, size, alignment, offset)
    })
}

/// `mi_heap_calloc_aligned`.
#[inline]
pub fn heap_calloc_aligned(
    heap: &'static Heap,
    count: usize,
    size: usize,
    alignment: usize,
) -> *mut u8 {
    heap_calloc_aligned_at(heap, count, size, alignment, 0)
}

/// `mi_heap_calloc_aligned_at`.
#[inline]
pub fn heap_calloc_aligned_at(
    heap: &'static Heap,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_calloc_aligned_at(t, count, size, alignment, offset)
    })
}

// ---------------------------------------------------------------------------
// Aligned reallocation
// ---------------------------------------------------------------------------

/// `mi_theap_realloc_zero_aligned_at`: as `alloc.rs::theap_realloc_zero`,
/// with the address at `offset` into the result aligned to `alignment`.
/// In place when the block fits, is so aligned and is of the theap's heap;
/// a move copies `min(oldsize, newsize)` bytes (no zero first byte for
/// `newsize == 0`, unlike the unaligned reallocation). Null (`EINVAL`, the
/// block kept) for an alignment that is not a power of two.
pub fn theap_realloc_zero_aligned_at(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
    zero: bool,
) -> *mut u8 {
    if !alignment_is_valid(alignment) {
        return error_bad_alignment();
    }
    let p = b.as_ref().map_or(ptr::null_mut(), LiveBlock::as_ptr);
    // `p` may be misaligned if allocated with an offset.
    if alignment <= core::mem::size_of::<usize>() && offset == 0 && p.addr() & (alignment - 1) == 0
    {
        return theap_realloc_zero(theap, b, oldsize, newsize, zero);
    }
    let Some(b) = b else {
        return theap_malloc_zero_aligned_at(theap, newsize, alignment, offset, zero);
    };
    let size = b.usable_size();
    let oldsize = oldsize.min(size);
    if realloc_is_in_place(b.page(), size, newsize)
        && p.addr().wrapping_add(offset) & (alignment - 1) == 0
        && theap_is_heap_of(theap, b.page())
    {
        if zero && newsize > oldsize {
            // SAFETY: `[oldsize, size)` lies in the usable bytes of the
            // held block.
            unsafe { zero_block(p.add(oldsize), size - oldsize) };
        }
        realloc_shrink_in_place(&b, newsize, size);
        return b.into_raw();
    }
    let newp = theap_malloc_zero_aligned_at(theap, newsize, alignment, offset, false);
    if newp.is_null() {
        return newp;
    }
    let copy = newsize.min(oldsize);
    if zero {
        // SAFETY: `newp` was just allocated.
        let usable = unsafe { usable_size(newp) };
        if usable > copy {
            // SAFETY: `newp` has `usable` usable bytes.
            unsafe { zero_block(newp.add(copy), usable - copy) };
        }
    }
    // SAFETY: `b` is held with at least `copy` usable bytes and `newp` was
    // just allocated with at least `newsize`: distinct blocks that both
    // hold `copy` bytes.
    unsafe { ptr::copy_nonoverlapping(p, newp, copy) };
    b.free();
    newp
}

/// `mi_theap_realloc_aligned`: a held block (`None` allocates) moved or
/// kept so that it is aligned to `alignment`.
#[inline]
pub fn theap_realloc_aligned(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
) -> *mut u8 {
    theap_realloc_zero_aligned_at(theap, b, usize::MAX, newsize, alignment, 0, false)
}

/// `mi_theap_realloc_aligned_at`.
#[inline]
pub fn theap_realloc_aligned_at(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    theap_realloc_zero_aligned_at(theap, b, usize::MAX, newsize, alignment, offset, false)
}

/// `mi_theap_rezalloc_aligned_sized`.
#[inline]
pub fn theap_rezalloc_aligned_sized(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut u8 {
    theap_realloc_zero_aligned_at(theap, b, oldsize, newsize, alignment, 0, true)
}

/// `mi_theap_rezalloc_aligned_at_sized`.
#[inline]
pub fn theap_rezalloc_aligned_at_sized(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    theap_realloc_zero_aligned_at(theap, b, oldsize, newsize, alignment, offset, true)
}

/// `mi_theap_rezalloc_aligned`: zeroing from the usable size of `b`.
#[inline]
pub fn theap_rezalloc_aligned(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
) -> *mut u8 {
    theap_rezalloc_aligned_sized(theap, b, usize::MAX, newsize, alignment)
}

/// `mi_theap_recalloc_aligned_at_sized`: null (`ENOMEM`, the block kept)
/// when `newcount * size` overflows.
#[inline]
pub fn theap_recalloc_aligned_at_sized(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    let Some(total) = count_size_overflow(newcount, size) else {
        return ptr::null_mut();
    };
    let oldsize = count_size_saturate(oldcount, size);
    theap_rezalloc_aligned_at_sized(theap, b, oldsize, total, alignment, offset)
}

/// `mi_theap_recalloc_aligned_sized`.
#[inline]
pub fn theap_recalloc_aligned_sized(
    theap: &'static Theap,
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut u8 {
    theap_recalloc_aligned_at_sized(theap, b, oldcount, newcount, size, alignment, 0)
}

/// `mi_realloc_aligned`.
#[inline]
pub fn realloc_aligned(b: Option<LiveBlock>, newsize: usize, alignment: usize) -> *mut u8 {
    theap_realloc_aligned(theap_default(), b, newsize, alignment)
}

/// `mi_realloc_aligned_at`.
#[inline]
pub fn realloc_aligned_at(
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    theap_realloc_aligned_at(theap_default(), b, newsize, alignment, offset)
}

/// `mi_urealloc_aligned`: [`realloc_aligned`] with the usable sizes of the
/// block (0 for none) and of the result (0 for null).
pub fn urealloc_aligned(
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
) -> (*mut u8, usize, usize) {
    let pre = b.as_ref().map_or(0, LiveBlock::usable_size);
    let q = realloc_aligned(b, newsize, alignment);
    // SAFETY: `q` is null or a live allocation just made (or the block
    // kept), the caller's.
    (q, pre, unsafe { usable_size(q) })
}

/// `mi_rezalloc_aligned_sized`.
#[inline]
pub fn rezalloc_aligned_sized(
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut u8 {
    theap_rezalloc_aligned_sized(theap_default(), b, oldsize, newsize, alignment)
}

/// `mi_rezalloc_aligned_at_sized`.
#[inline]
pub fn rezalloc_aligned_at_sized(
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    theap_rezalloc_aligned_at_sized(theap_default(), b, oldsize, newsize, alignment, offset)
}

/// `mi_recalloc_aligned_sized`.
#[inline]
pub fn recalloc_aligned_sized(
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut u8 {
    theap_recalloc_aligned_sized(theap_default(), b, oldcount, newcount, size, alignment)
}

/// `mi_recalloc_aligned_at_sized`.
#[inline]
pub fn recalloc_aligned_at_sized(
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    theap_recalloc_aligned_at_sized(
        theap_default(),
        b,
        oldcount,
        newcount,
        size,
        alignment,
        offset,
    )
}

/// `mi_rezalloc_aligned`: zeroing from the usable size of `b`.
#[inline]
pub fn rezalloc_aligned(b: Option<LiveBlock>, newsize: usize, alignment: usize) -> *mut u8 {
    rezalloc_aligned_sized(b, usize::MAX, newsize, alignment)
}

/// `mi_rezalloc_aligned_at`.
#[inline]
pub fn rezalloc_aligned_at(
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    rezalloc_aligned_at_sized(b, usize::MAX, newsize, alignment, offset)
}

/// `mi_recalloc_aligned`.
#[inline]
pub fn recalloc_aligned(
    b: Option<LiveBlock>,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut u8 {
    recalloc_aligned_sized(b, usize::MAX, newcount, size, alignment)
}

/// `mi_recalloc_aligned_at`.
#[inline]
pub fn recalloc_aligned_at(
    b: Option<LiveBlock>,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    recalloc_aligned_at_sized(b, usize::MAX, newcount, size, alignment, offset)
}

/// `mi_heap_realloc_aligned_at`.
#[inline]
pub fn heap_realloc_aligned_at(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_realloc_aligned_at(t, b, newsize, alignment, offset)
    })
}

/// `mi_heap_realloc_aligned`.
#[inline]
pub fn heap_realloc_aligned(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
) -> *mut u8 {
    heap_realloc_aligned_at(heap, b, newsize, alignment, 0)
}

/// `mi_heap_rezalloc_aligned_at_sized`.
#[inline]
pub fn heap_rezalloc_aligned_at_sized(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_rezalloc_aligned_at_sized(t, b, oldsize, newsize, alignment, offset)
    })
}

/// `mi_heap_rezalloc_aligned_sized`.
#[inline]
pub fn heap_rezalloc_aligned_sized(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut u8 {
    heap_rezalloc_aligned_at_sized(heap, b, oldsize, newsize, alignment, 0)
}

/// `mi_heap_recalloc_aligned_at_sized`.
#[inline]
pub fn heap_recalloc_aligned_at_sized(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_theap_or_fail(heap).map_or(ptr::null_mut(), |t| {
        theap_recalloc_aligned_at_sized(t, b, oldcount, newcount, size, alignment, offset)
    })
}

/// `mi_heap_recalloc_aligned_sized`.
#[inline]
pub fn heap_recalloc_aligned_sized(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut u8 {
    heap_recalloc_aligned_at_sized(heap, b, oldcount, newcount, size, alignment, 0)
}

/// `mi_heap_rezalloc_aligned`.
#[inline]
pub fn heap_rezalloc_aligned(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
) -> *mut u8 {
    heap_rezalloc_aligned_sized(heap, b, usize::MAX, newsize, alignment)
}

/// `mi_heap_rezalloc_aligned_at`.
#[inline]
pub fn heap_rezalloc_aligned_at(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_rezalloc_aligned_at_sized(heap, b, usize::MAX, newsize, alignment, offset)
}

/// `mi_heap_recalloc_aligned`.
#[inline]
pub fn heap_recalloc_aligned(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut u8 {
    heap_recalloc_aligned_sized(heap, b, usize::MAX, newcount, size, alignment)
}

/// `mi_heap_recalloc_aligned_at`.
#[inline]
pub fn heap_recalloc_aligned_at(
    heap: &'static Heap,
    b: Option<LiveBlock>,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut u8 {
    heap_recalloc_aligned_at_sized(heap, b, usize::MAX, newcount, size, alignment, offset)
}

#[cfg(test)]
mod tests;
