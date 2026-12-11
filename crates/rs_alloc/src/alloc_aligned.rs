//! Aligned allocation (`alloc-aligned.c`): the `mi_*_aligned` and
//! `mi_*_aligned_at` entries of the default heap and of an explicit heap,
//! the aligned `realloc` family, and the heap's aligned paths (natural
//! alignment, the over-allocating generic path, the guarded aligned path).

use core::ptr;
use core::sync::atomic::Ordering;

use crate::alloc::{
    Target, align_up, alloc_entry, heap_realloc, no_heap, overflowed, realloc_fits, realloc_live,
    resize, use_guarded, zalloc,
};
use crate::heap::Heap;
use crate::page::pflags;
use crate::page_queue;
use crate::prim::{EINVAL, ENOMEM, EOVERFLOW};
use crate::raw::live::{Freeing, LiveBlock};
use crate::raw::page::{PageRef, Release};
use crate::raw::thread::{ThreadHeap, TlsHeap};
use crate::segment::{self, ptr_segment};
use crate::types::{
    BLOCK_ALIGNMENT_MAX, MAX_ALIGN_SIZE, MAX_ALLOC_SIZE, MEDIUM_OBJ_SIZE_MAX, MI_GUARDED,
    PADDING_SIZE, SEGMENT_SLICE_SIZE, SMALL_SIZE_MAX, wsize_from_size,
};

/// A sampled aligned allocation: [`Heap::malloc_guarded_aligned`], with
/// `errno` restored on failure when `KEEP_ERRNO`.
#[cold]
#[inline(never)]
fn malloc_guarded_aligned<const KEEP_ERRNO: bool>(
    tls: TlsHeap,
    size: usize,
    align: usize,
    zero: bool,
) -> *mut u8 {
    let saved = if KEEP_ERRNO { crate::prim::errno() } else { 0 };
    let Some(th) = tls.ensure() else {
        return no_heap();
    };
    let p = alloc_entry(th, |h, rel| {
        h.malloc_guarded_aligned(rel, size, align, zero)
    });
    if KEEP_ERRNO && p.is_null() {
        crate::prim::set_errno(saved);
    }
    p
}

/// `mi_malloc_aligned(size, alignment)`.
pub fn malloc_aligned(size: usize, align: usize) -> *mut u8 {
    malloc_aligned_at(size, align, 0)
}

/// `mi_malloc_aligned_at(size, alignment, offset)`: returns `p` with
/// `(p + offset) % alignment == 0`.
pub fn malloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut u8 {
    aligned_at_impl::<false, false>(size, align, offset)
}

/// [`malloc_aligned`] for `posix_memalign`, which returns errors directly.
/// The fast peek leaves `errno` alone. The slow path restores it on failure.
#[inline]
pub fn malloc_aligned_keep_errno(size: usize, align: usize) -> *mut u8 {
    aligned_at_impl::<true, false>(size, align, 0)
}

/// `mi_heap_malloc_zero_aligned_at` on the default heap, zeroing the block
/// when `ZERO`. `KEEP_ERRNO` restores `errno` on slow-path failure.
#[inline(always)]
fn aligned_at_impl<const KEEP_ERRNO: bool, const ZERO: bool>(
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    let tls = TlsHeap::current();
    // `mi_heap_malloc_zero_aligned_at`: a small block that happens to have
    // the right alignment. `align != 0 && align & mask == 0` is the
    // power-of-two test; `align - 1` is a mask only for a power of two.
    let mask = align.wrapping_sub(1);
    if MI_GUARDED
        && offset == 0
        && align < BLOCK_ALIGNMENT_MAX
        && align != 0
        && align & mask == 0
        && use_guarded(tls, size)
    {
        return malloc_guarded_aligned::<KEEP_ERRNO>(tls, size, align, ZERO);
    }
    if size <= SMALL_SIZE_MAX && align <= size && align != 0 && align & mask == 0 {
        let padsize = size + PADDING_SIZE;
        // `tls` may be the shared sentinel, whose `direct` entries are the
        // immortal empty page; its `free` is null, so the peek fails and
        // routes to the cold path, which is what keeps the "is this thread
        // initialised?" test off the hot path.
        let blk =
            tls.pop_direct_aligned(wsize_from_size(padsize), padsize, size, ZERO, offset, mask);
        if !blk.is_null() {
            return blk;
        }
    }
    if KEEP_ERRNO {
        malloc_aligned_slow_keep_errno::<ZERO>(size, align, offset, tls)
    } else {
        malloc_aligned_slow::<ZERO>(size, align, offset, tls)
    }
}

/// Call [`malloc_aligned_slow`] and restore `errno` if it returns null.
#[cold]
#[inline(never)]
fn malloc_aligned_slow_keep_errno<const ZERO: bool>(
    size: usize,
    align: usize,
    offset: usize,
    tls: TlsHeap,
) -> *mut u8 {
    let saved = crate::prim::errno();
    let p = malloc_aligned_slow::<ZERO>(size, align, offset, tls);
    if p.is_null() {
        crate::prim::set_errno(saved);
    }
    p
}

/// Everything the aligned peek could not serve
/// (`mi_heap_malloc_zero_aligned_at_generic`), zeroing when `ZERO`.
#[cold]
#[inline(never)]
fn malloc_aligned_slow<const ZERO: bool>(
    size: usize,
    align: usize,
    offset: usize,
    tls: TlsHeap,
) -> *mut u8 {
    let Some(th) = tls.ensure() else {
        return no_heap();
    };
    alloc_entry(th, |h, rel| {
        h.malloc_zero_aligned_at_generic::<ZERO>(rel, size, align, offset)
    })
}

/// `mi_zalloc_aligned`.
pub fn zalloc_aligned(size: usize, align: usize) -> *mut u8 {
    zalloc_aligned_at(size, align, 0)
}

/// `mi_zalloc_aligned_at`.
pub fn zalloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut u8 {
    aligned_at_impl::<false, true>(size, align, offset)
}

/// `mi_calloc_aligned` (overflow-checked, zeroed).
pub fn calloc_aligned(count: usize, size: usize, align: usize) -> *mut u8 {
    calloc_aligned_at(count, size, align, 0)
}

/// `mi_calloc_aligned_at`.
pub fn calloc_aligned_at(count: usize, size: usize, align: usize, offset: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(total) => zalloc_aligned_at(total, align, offset),
        None => overflowed(),
    }
}

/// `mi_realloc_aligned`: realloc that preserves the alignment constraint.
pub fn realloc_aligned(b: Option<LiveBlock>, newsize: usize, align: usize) -> *mut u8 {
    realloc_aligned_in(None, b, newsize, align, 0)
}

/// `mi_realloc_aligned_at`.
pub fn realloc_aligned_at(
    b: Option<LiveBlock>,
    newsize: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    realloc_aligned_in(None, b, newsize, align, offset)
}

/// `mi_heap_realloc_aligned`.
pub fn heap_realloc_aligned(
    th: ThreadHeap,
    b: Option<LiveBlock>,
    newsize: usize,
    align: usize,
) -> *mut u8 {
    realloc_aligned_in(Some(th), b, newsize, align, 0)
}

/// `mi_heap_realloc_zero_aligned_at` without zeroing, on the heap `th`, or
/// on the thread's default heap for `None`. Inline in each entry: the
/// call costs more than the body's tests (seven arguments, two on the
/// stack), and `GlobalAlloc::realloc` of an over-aligned block calls it.
#[inline(always)]
fn realloc_aligned_in(
    th: Option<ThreadHeap>,
    b: Option<LiveBlock>,
    newsize: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    if !align.is_power_of_two() {
        return crate::alloc::refused(
            crate::prim::EINVAL,
            "aligned allocation requires the alignment to be a power-of-two\n",
        );
    }
    if align <= size_of::<usize>() && offset == 0 {
        return match th {
            None => realloc_live(b, newsize),
            Some(th) => heap_realloc(th, b, newsize),
        };
    }
    let to = match th {
        None => Target::Aligned { align, offset },
        Some(th) => Target::HeapAligned { th, align, offset },
    };
    let Some(b) = b else {
        return to.malloc(newsize);
    };
    let p = b.as_ptr();
    resize(b, newsize, to, false, false, |usable| {
        newsize <= usable
            && newsize >= usable - usable / 2
            && crate::types::is_aligned_at(p.addr(), offset, align)
    })
}

/// `mi_rezalloc_aligned`.
pub fn rezalloc_aligned(b: Option<LiveBlock>, newsize: usize, align: usize) -> *mut u8 {
    rezalloc_aligned_at(b, newsize, align, 0)
}

/// `mi_rezalloc_aligned_at` — the general zero-preserving realloc. A zalloc'd
/// block starts zeroed across its full usable extent. An in-place resize
/// clears `[newsize, usable)` so a later grow cannot expose bytes written
/// before a shrink. A move copies `min(old_usable, newsize)` bytes and
/// clears the rest of the new usable extent.
pub fn rezalloc_aligned_at(
    b: Option<LiveBlock>,
    newsize: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    let Some(b) = b else {
        return if align <= 1 {
            zalloc(newsize)
        } else {
            zalloc_aligned_at(newsize, align, offset)
        };
    };
    let p = b.as_ptr();
    let to = if align <= 1 {
        Target::Default
    } else {
        Target::Aligned { align, offset }
    };
    resize(b, newsize, to, true, false, |usable| {
        realloc_fits(usable, newsize, align, offset)
            && crate::types::is_aligned_at(p.addr(), offset, align)
    })
}

/// `mi_recalloc_aligned`.
pub fn recalloc_aligned(
    b: Option<LiveBlock>,
    newcount: usize,
    size: usize,
    align: usize,
) -> *mut u8 {
    recalloc_aligned_at(b, newcount, size, align, 0)
}

/// `mi_recalloc_aligned_at`.
pub fn recalloc_aligned_at(
    b: Option<LiveBlock>,
    newcount: usize,
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    match newcount.checked_mul(size) {
        Some(total) => rezalloc_aligned_at(b, total, align, offset),
        None => overflowed(),
    }
}

/// `mi_heap_malloc_aligned_at` (the general form; offset 0 = `_aligned`).
pub fn heap_malloc_aligned_at(th: ThreadHeap, size: usize, align: usize, offset: usize) -> *mut u8 {
    alloc_entry(th, |h, rel| h.malloc_aligned_at(rel, size, align, offset))
}

/// `mi_heap_zalloc_aligned_at`.
pub fn heap_zalloc_aligned_at(th: ThreadHeap, size: usize, align: usize, offset: usize) -> *mut u8 {
    alloc_entry(th, |h, rel| h.zalloc_aligned_at(rel, size, align, offset))
}

impl Heap {
    /// `mi_heap_malloc_guarded_aligned`: a guarded object of `size` bytes
    /// at `align`, over-allocated by `align - 1`.
    #[cold]
    #[inline(never)]
    pub(crate) fn malloc_guarded_aligned(
        &mut self,
        rel: Release<'_>,
        size: usize,
        align: usize,
        zero: bool,
    ) -> *mut u8 {
        if align >= BLOCK_ALIGNMENT_MAX || size > MAX_ALLOC_SIZE - PADDING_SIZE - align {
            return refused(
                crate::prim::EOVERFLOW,
                "(guarded) aligned allocation request is too large\n",
            );
        }
        let base = self.malloc_guarded(rel, size + align - 1, zero);
        if base.is_null() {
            return base;
        }
        base.wrapping_add(align_up(base.addr(), align) - base.addr())
    }
}

/// Whether a plain allocation of `size` is aligned to `align`
/// (`mi_malloc_is_naturally_aligned`): blocks up to `MAX_ALIGN_GUARANTEE`
/// are aligned to their size where the page area is.
fn malloc_is_naturally_aligned(size: usize, align: usize) -> bool {
    if align > size {
        return false;
    }
    if align <= MAX_ALIGN_SIZE {
        return true;
    }
    // A page area is slice-aligned, hosted; only `REGION_ALIGN`-aligned on a
    // fixed region, where segments stride from a `MAX_ALIGN_SIZE`-aligned
    // base (`crate::REGION_STRIDES`).
    let natural = if crate::REGION_STRIDES {
        crate::prim::fixed::REGION_ALIGN
    } else {
        SEGMENT_SLICE_SIZE
    };
    let bsize = page_queue::good_size(size);
    align <= natural && bsize <= MEDIUM_OBJ_SIZE_MAX && bsize & (align - 1) == 0
}

impl Heap {
    /// Aligned allocation (`mi_heap_malloc_aligned_at`): returns `p` with
    /// `(p + offset) % align == 0`. A small block that happens to be
    /// aligned, a plain allocation when the bin guarantees the alignment,
    /// else an over-allocation with `p` inside the block and the page
    /// marked `has_aligned`.
    #[inline]
    pub fn malloc_aligned_at(
        &mut self,
        rel: Release<'_>,
        size: usize,
        align: usize,
        offset: usize,
    ) -> *mut u8 {
        self.malloc_zero_aligned_at::<false>(rel, size, align, offset)
    }

    /// [`Heap::malloc_aligned_at`], zeroed. As upstream's
    /// `mi_heap_malloc_zero_aligned_at`, the request to zero is passed down
    /// to where the block is taken, and the whole BLOCK is zeroed there, not
    /// the aligned pointer handed out.
    #[inline]
    pub fn zalloc_aligned_at(
        &mut self,
        rel: Release<'_>,
        size: usize,
        align: usize,
        offset: usize,
    ) -> *mut u8 {
        self.malloc_zero_aligned_at::<true>(rel, size, align, offset)
    }

    /// The aligned allocation, zeroing the block when `ZERO`
    /// (`mi_heap_malloc_zero_aligned_at`).
    #[inline(always)]
    fn malloc_zero_aligned_at<const ZERO: bool>(
        &mut self,
        rel: Release<'_>,
        size: usize,
        align: usize,
        offset: usize,
    ) -> *mut u8 {
        // `align != 0 && align & mask == 0` is the power-of-two test without
        // a popcount; `align - 1` is a mask only for a power of two.
        let mask = align.wrapping_sub(1);
        if MI_GUARDED
            && offset == 0
            && align < crate::types::BLOCK_ALIGNMENT_MAX
            && align != 0
            && align & mask == 0
            && self.malloc_use_guarded(size)
        {
            return self.malloc_guarded_aligned(rel, size, align, ZERO);
        }
        // A small block that happens to have the right alignment. The rest
        // is out of line, so this peek does not share a frame with it.
        if size <= SMALL_SIZE_MAX && align <= size && align != 0 && align & mask == 0 {
            let padsize = size + PADDING_SIZE;
            let p = self.direct.view(rel.region(), wsize_from_size(padsize));
            let b = p.free_head();
            if !b.is_null() && b.addr().wrapping_add(offset) & mask == 0 {
                let b = p.malloc_zero(padsize, ZERO);
                debug_assert!(!b.is_null());
                self.stat_alloc_fast(size);
                return b;
            }
        }
        self.malloc_zero_aligned_at_generic::<ZERO>(rel, size, align, offset)
    }

    /// Everything the aligned peek could not serve, zeroing the block when
    /// `ZERO` (`mi_heap_malloc_zero_aligned_at_generic`).
    #[cold]
    #[inline(never)]
    pub(crate) fn malloc_zero_aligned_at_generic<const ZERO: bool>(
        &mut self,
        mut rel: Release<'_>,
        size: usize,
        align: usize,
        offset: usize,
    ) -> *mut u8 {
        if !align.is_power_of_two() {
            return refused(
                EINVAL,
                "aligned allocation requires the alignment to be a power-of-two\n",
            );
        }
        if size > crate::types::MAX_ALLOC_SIZE - PADDING_SIZE {
            return refused(EINVAL, "aligned allocation request is too large\n");
        }
        // A plain allocation when the bin guarantees the alignment, so that
        // pages of that bin exist for the peek to find.
        if offset == 0 && malloc_is_naturally_aligned(size, align) {
            let p = self.malloc_zero_no_guarded(rel.reborrow(), size, ZERO);
            if p.addr() & (align - 1) == 0 {
                return p;
            }
            // SAFETY: `p`, not null (it is not aligned), was just allocated
            // from a page of this heap, in a segment the thread owns, and
            // has not escaped: the start of a live block of that page, which
            // the table names.
            let f = unsafe {
                Freeing::new(
                    PageRef::new(segment::segment_page_of(ptr_segment(p), p)).unwrap_unchecked(),
                    p,
                )
            };
            self.free_block_local(rel.reborrow(), f);
        }
        #[cfg(debug_assertions)]
        {
            self.stats.generic += 1;
        }
        self.malloc_zero_aligned_at_overalloc::<ZERO>(rel, size, align, offset)
    }

    /// Over-allocate and hand out the first position in the block that
    /// satisfies the constraint (`mi_heap_malloc_zero_aligned_at_overalloc`).
    /// The whole block is zeroed before the position is chosen, except for
    /// an alignment above `BLOCK_ALIGNMENT_MAX`: that one is served from a
    /// huge page whose block holds an aligned address, and is zeroed from
    /// there, since only the part from that address on may be committed.
    fn malloc_zero_aligned_at_overalloc<const ZERO: bool>(
        &mut self,
        rel: Release<'_>,
        size: usize,
        align: usize,
        offset: usize,
    ) -> *mut u8 {
        let very_large = align > crate::types::BLOCK_ALIGNMENT_MAX;
        let block = if very_large {
            if !segment::PAGE_ALIGNMENT {
                return refused(ENOMEM, "aligned allocation request is too large\n");
            }
            if offset != 0 {
                return refused(
                    EOVERFLOW,
                    "aligned allocation with a very large alignment cannot be used with an alignment offset\n",
                );
            }
            // Above `SMALL_SIZE_MAX`, to take the generic path.
            let oversize = size.max(SMALL_SIZE_MAX + 1);
            self.malloc_generic(rel, oversize + PADDING_SIZE, false, align)
        } else {
            // No overflow: `size <= MAX_ALLOC_SIZE`.
            let oversize = size.max(MAX_ALIGN_SIZE) + align - 1;
            self.malloc_zero_no_guarded(rel, oversize, ZERO)
        };
        if block.is_null() {
            return ptr::null_mut();
        }
        let mask = align - 1;
        let poffset = block.addr().wrapping_add(offset) & mask;
        let adjust = if poffset == 0 { 0 } else { align - poffset };
        // `adjust < align`, so `p` and `size` bytes after it are in the block.
        let p = block.wrapping_add(adjust);
        if adjust != 0 {
            // SAFETY: block is ours, just allocated on this thread; marking
            // the page before the pointer escapes (see Page::has_aligned).
            // `p` is in the block, and its usable size runs from `p` to the
            // block's end.
            unsafe {
                let seg = ptr_segment(block);
                let pg = segment::segment_page_of(seg, block);
                (*pg).flags.fetch_or(pflags::HAS_ALIGNED, Ordering::Relaxed);
                // So that `mi_block_ptr_is_guarded` tells this block from a
                // guarded one.
                if MI_GUARDED && adjust >= size_of::<usize>() {
                    block.cast::<usize>().write(crate::types::BLOCK_TAG_ALIGNED);
                }
                crate::free::padding_shrink(
                    &mut crate::page::BlockBytes::of(pg, block),
                    adjust + size,
                );
            }
        }
        if very_large && ZERO {
            // SAFETY: `p` is a live block of this thread, of that usable
            // size.
            unsafe { ptr::write_bytes(p, 0, crate::free::usable_size(p)) };
        }
        p
    }

    /// `mi_heap_malloc_zero_no_guarded`: [`Heap::malloc_zero`] with guarded
    /// sampling suspended, since a guarded object is aligned only to
    /// `MAX_ALIGN_SIZE`. As in upstream, restoring the saved rate overwrites
    /// any change made by a deferred-free hook.
    fn malloc_zero_no_guarded(&mut self, rel: Release<'_>, size: usize, zero: bool) -> *mut u8 {
        if !MI_GUARDED {
            return self.malloc_zero(rel, size, zero);
        }
        let rate = self.guarded_rate;
        self.guarded_rate = 0;
        let p = self.malloc_zero(rel, size, zero);
        self.guarded_rate = rate;
        p
    }
}

/// Report an alignment or placement error detected by the heap.
#[cold]
fn refused(code: i32, msg: &str) -> *mut u8 {
    crate::options::error_message(code, msg);
    ptr::null_mut()
}
