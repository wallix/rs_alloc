//! Free (`free.c`): `mi_free` and its local, generic and cross-thread
//! paths, the usable size of a block, the guard lift of a guarded block,
//! and the padding and double-free checks a free makes.

use core::ptr;
use core::sync::atomic::Ordering;

use crate::alloc::with_heap;
use crate::heap::Heap;
use crate::init;
use crate::page::{Block, BlockBytes, PaddingView, RemoteFree, pflags};
use crate::prim::{EAGAIN, EFAULT};
use crate::raw::live::{Freeing, LiveBlock, LiveRef, LocalBlock, LocalFree};
use crate::raw::page::Release;
use crate::segment::{self, SegmentKind};
use crate::stats::MI_STAT;
use crate::types::{
    BIN_FULL, BLOCK_TAG_GUARDED, DEBUG_FREED, DEBUG_PADDING, INTPTR_SIZE, MI_CHECK_DOUBLE_FREE,
    MI_DEBUG, MI_DEBUG_FILL, MI_GUARDED, MI_PADDING, PADDING_SIZE,
};

/// `Heap::free_block_local` on the heap that owns the block's page, for
/// [`free_generic_local`], taken under the thread's token
/// ([`LocalFree::with_heap`]): an error
/// reported while it lives (a padding check, a page release) reaches the
/// error hook once it is gone. A page with no heap goes to [`free_orphan`].
#[inline(always)]
fn free_local_owned(f: LocalFree) {
    f.with_heap(|h, owned, rel, f| {
        if owned {
            h.free_block_local(rel, f);
        } else {
            free_orphan(h, rel, f);
        }
    });
}

/// A local free into a page with no heap: one that was abandoned while the
/// thread kept its segment (`segment::segment_page_abandon` marks it so a free comes
/// here). The page goes to a heap of the thread first, `h` or one of its
/// tag.
#[cold]
#[inline(never)]
fn free_orphan(h: &mut Heap, rel: Release<'_>, f: Freeing) {
    h.reclaim_abandoned_page(rel, f);
}

/// `mi_checked_ptr_segment`'s `MI_DEBUG` check: a pointer that is not
/// word-aligned is not a block, and is reported as `EINVAL`. `flags` are
/// those of the page `p` resolves to.
///
/// Upstream refuses every such pointer, the ones `mi_malloc_aligned_at`
/// returns for an odd offset included; here a page that holds an aligned
/// block is exempt. With `guarded_precise` no pointer is refused, as
/// upstream.
#[inline(always)]
pub(crate) fn debug_invalid_pointer(p: *const u8, flags: u8) -> bool {
    MI_DEBUG > 0
        && p.addr() & (INTPTR_SIZE - 1) != 0
        && flags & pflags::HAS_ALIGNED == 0
        && !crate::options::option_is_enabled(32) // guarded_precise
        && {
            crate::options::error_message(crate::prim::EINVAL, "invalid (unaligned) pointer\n");
            true
        }
}

/// `mi_block_ptr_is_guarded`: the pointer of `b` is at least a word into
/// its block, whose first word is [`BLOCK_TAG_GUARDED`]. A block handing out
/// such a pointer has its first word written: the tag, or
/// `BLOCK_TAG_ALIGNED` for an over-allocated aligned block.
#[inline(always)]
fn block_ptr_is_guarded(b: LiveRef<'_>) -> bool {
    MI_GUARDED && {
        let (block, p) = (b.start(), b.as_ptr());
        // SAFETY: `block` is the start of the held block `p` points into;
        // its first word is read only when it was written.
        p.addr() - block.addr() >= size_of::<usize>()
            && unsafe { block.cast::<usize>().read() } == BLOCK_TAG_GUARDED
    }
}

/// `mi_block_check_unguard` and `mi_block_unguard`: when `b` is a guarded
/// object, lift the protection of its block's last OS page. False when the
/// OS refuses: the block then must not be freed, as its next tenant would
/// fault (upstream frees it).
#[inline(always)]
fn block_check_unguard(b: LiveRef<'_>) -> bool {
    if !block_ptr_is_guarded(b) || b.is_pinned() {
        return true;
    }
    let ps = crate::os::os_page_size();
    let guard = b.start().wrapping_add(b.block_size() - ps);
    // SAFETY: the block's last OS page, in its segment's reservation, which
    // `block_ptr_set_guarded` protected (the memory is not pinned); the
    // block is the caller's, who frees it.
    let r = unsafe { crate::prim::Range::from_raw_parts(guard, ps) };
    if r.is_some_and(|r| crate::os::os_protect(&r, false).is_ok()) {
        return true;
    }
    crate::stats::commit_failed();
    false
}

/// Free a block from this allocator, from ANY thread. Null is a no-op
/// (`mi_free`).
///
/// # Safety
/// `p` must be null or a pointer obtained from this allocator, not freed
/// before, with no live references into the block.
pub unsafe fn free(p: *mut u8) {
    // SAFETY: forwarded contract.
    unsafe { free_inline(p) }
}

/// The body of [`free`], for an export that IS `free` (the LD_PRELOAD
/// override) and `GlobalAlloc::dealloc`.
///
/// # Safety
/// As [`free`].
#[inline(always)]
pub unsafe fn free_inline(p: *mut u8) {
    // SAFETY: the contract of `free` is `LiveBlock::from_raw`'s.
    if let Some(b) = unsafe { LiveBlock::from_raw(p) } {
        free_block(b);
    }
}

/// [`free`] of a held block: `mi_free` from `_mi_segment_page_of` on. Local
/// frees into a plain page take [`LocalFree::free`]; every other local
/// free [`free_generic_local`], and a free from another thread
/// [`free_generic_mt`].
#[inline(always)]
fn free_block(b: LiveBlock) {
    match b.into_local() {
        Ok(b) => {
            let p = b.get().as_ptr();
            let (flags, plain) = b.classify();
            if debug_invalid_pointer(p, flags) {
                return;
            }
            match plain {
                // `mi_free_block_local` for a plain page.
                Ok(f) => f.free(),
                Err(b) => free_generic_local(b),
            }
        }
        Err(b) => {
            if debug_invalid_pointer(b.as_ptr(), b.flags()) {
                return;
            }
            free_generic_mt(b);
        }
    }
}

/// `mi_free_generic_local`: a local free into a flagged page (full or
/// aligned).
#[cold]
#[inline(never)]
fn free_generic_local(b: LocalBlock) {
    if !block_check_unguard(b.get()) {
        return;
    }
    free_local_owned(b.into_free());
}

/// `mi_free_generic_mt`: hand the block (unaligned) to its owner through the
/// page's thread-free list or the owner heap's delayed list.
#[cold]
#[inline(never)]
fn free_generic_mt(b: LiveBlock) {
    let pg = b.page();
    // `abandoned_reclaim_on_free`: reclaim an abandoned segment into this
    // thread's heap (not one that has ended: that would start a new heap),
    // then free the block locally.
    if crate::abandon::reclaim_on_free() {
        let seg = b.segment();
        // SAFETY: the segment of a held block is live; a box other than the
        // sentinel is the calling thread's live heap.
        // The `&mut Heap` under the token, as `free_local_owned`. The owner
        // first, as `mi_free_block_mt`: the thread's heap is read only for an
        // abandoned segment.
        let reclaimed = unsafe {
            (*seg).thread_id.load(Ordering::Relaxed) == 0 && {
                let hb = init::prim_get_default_heap();
                hb != init::empty_heap_box_ptr()
                    && crate::options::under_token(|| {
                        (*(*hb).heap.get()).segment_attempt_reclaim(crate::arena::header(seg))
                    })
            }
        };
        if reclaimed {
            b.free();
            return;
        }
    }
    if !block_check_unguard(b.get()) {
        return;
    }
    // `mi_free_block_mt`'s `mi_stat_free`: the freeing thread's statistics,
    // before the block is handed over. A free is an entry: under the token.
    if crate::stats::MI_STAT > 0 {
        let bsize = b.block_size();
        let _ = with_heap(|h| h.tstats().stat_free(bsize - PADDING_SIZE));
    }
    let block = b.start();
    // SAFETY: `block` is the start of the held block `b`, in the live page
    // `pg`, which the calling thread frees: it stops holding it once
    // `RemoteFree` takes it.
    unsafe {
        crate::free::block_free(&mut BlockBytes::of(pg, block), false);
        // A huge page stays until its owner frees it: reset its memory
        // meanwhile. The kind of a live segment does not change.
        if (*b.segment()).kind == SegmentKind::Huge {
            segment::segment_huge_page_reset(&b);
        }
        RemoteFree::new(pg, ptr::NonNull::new_unchecked(block.cast::<Block>())).publish();
    }
}

/// Usable size of a live block (≥ requested); 0 for null. Any thread, and
/// any number of threads at once: the block is read, not held.
///
/// # Safety
/// `p` must be null or a live pointer from this allocator, which no thread
/// frees or resizes during the call.
#[inline]
pub unsafe fn usable_size(p: *const u8) -> usize {
    // SAFETY: forwarded contract.
    match unsafe { LiveRef::from_raw(p.cast_mut()) } {
        Some(b) => page_usable_size(b),
        None => 0,
    }
}

/// [`usable_size`] of a live block. For an interior (aligned-at) pointer
/// the usable extent runs from it to the block's end, which is the only
/// case that is not the block size, and is out of line so the common
/// answer is a load, a test and a load.
#[inline(always)]
pub(crate) fn page_usable_size(b: LiveRef<'_>) -> usize {
    let flags = b.flags();
    if debug_invalid_pointer(b.as_ptr(), flags) {
        return 0;
    }
    if flags & pflags::HAS_ALIGNED == 0 {
        // SAFETY: a live block, at its start: its page holds no aligned
        // block. Read only, by any thread.
        return page_usable_size_of(&unsafe { PaddingView::of(b.page(), b.as_ptr()) });
    }
    page_usable_aligned_size_of(b)
}

/// `mi_page_block_size` of the page of `p`: the size of its block, padding
/// included; 0 for null. What the `mi_u*` entries report.
///
/// # Safety
/// As [`usable_size`].
pub unsafe fn block_size(p: *const u8) -> usize {
    // SAFETY: forwarded contract.
    unsafe { LiveRef::from_raw(p.cast_mut()) }.map_or(0, LiveRef::block_size)
}

/// The interior-pointer tail of [`page_usable_size`]: what is left of the
/// block from its pointer (`mi_page_usable_aligned_size_of`). A guarded
/// object ends at its guard.
#[cold]
#[inline(never)]
fn page_usable_aligned_size_of(b: LiveRef<'_>) -> usize {
    let p = b.as_ptr();
    // The page carries `has_aligned`: the caller tested it.
    let start = b.unalign();
    let adjust = p.addr() - start.addr();
    let size = if block_ptr_is_guarded(b) {
        b.block_size() - crate::os::os_page_size()
    } else {
        // SAFETY: `start` is the start of the live block `p` points into.
        // Read only, by any thread.
        page_usable_size_of(&unsafe { PaddingView::of(b.page(), start) })
    };

    size.saturating_sub(adjust)
}

impl LiveBlock {
    /// [`free`] the block: an out-of-line call, for the paths that are not
    /// themselves a free (a moving reallocation, `mi_reallocf`).
    #[inline]
    pub fn free(self) {
        // SAFETY: a held block (type invariant), handed back once.
        unsafe { free(self.into_raw()) }
    }

    /// [`usable_size`] of the block.
    #[inline(always)]
    pub fn usable_size(&self) -> usize {
        page_usable_size(self.get())
    }
}

/// `mi_page_decode_padding`: `(ok, delta, bsize)`, `ok` when the canary is
/// the block's and the delta fits the block; `(true, 0, block size)`
/// without [`MI_PADDING`].
#[inline(always)]
fn page_decode_padding(b: &PaddingView) -> (bool, usize, usize) {
    let bsize = b.usable();
    let canary = b.canary();
    let Some([stored, delta]) = b.padding() else {
        return (true, 0, bsize);
    };
    let delta = delta as usize;
    (stored == canary && delta <= bsize, delta, bsize)
}

/// `mi_page_usable_size_of`: the size the block was requested with, read
/// from its padding (0 when the padding is corrupt); the usable block size
/// without [`MI_PADDING`]. A read: any thread with a pointer to the live
/// block may make it.
#[inline(always)]
pub fn page_usable_size_of(b: &PaddingView) -> usize {
    let (ok, delta, bsize) = page_decode_padding(b);
    if ok { bsize - delta } else { 0 }
}

/// `_mi_padding_shrink`: lower the delta so that the block has at least
/// `min_size` usable bytes. A block freed from another thread carries a list
/// link in its first word, and an aligned block starts inside its block;
/// neither is an overflow.
#[inline(always)]
pub fn padding_shrink(b: &mut BlockBytes, min_size: usize) {
    let (ok, delta, bsize) = page_decode_padding(b.view());
    if !ok || bsize - delta >= min_size || bsize < min_size {
        return;
    }
    b.set_padding(1, (bsize - min_size) as u32);
}

/// Whether the canary of the block's padding is not the block's own:
/// [`block_free`] left it so, or an overflow wrote over it. The prefilter of
/// the double-free check (`mi_check_is_double_free`), on allocator-owned
/// bytes: upstream reads the block's first word, which the caller's data
/// may leave uninitialised. False without [`MI_PADDING`].
#[inline(always)]
pub fn canary_spent(b: &BlockBytes) -> bool {
    b.padding().is_some_and(|[stored, _]| stored != b.canary())
}

/// Give back its canary to a block another thread freed
/// (`block_free(.., false)`) and its owner now frees from the delayed list,
/// which checks the padding again.
#[inline(always)]
pub fn canary_restore(b: &mut BlockBytes) {
    if MI_CHECK_DOUBLE_FREE {
        b.set_padding(0, b.canary());
    }
}

/// The report of `mi_check_padding` ([`block_free`]).
#[cold]
#[inline(never)]
fn buffer_overflow() {
    crate::options::error_deferred(EFAULT, "buffer overflow in heap block\n");
}

/// What a free does to a block before it links it: `mi_check_padding` and,
/// in a debug build, the `MI_DEBUG_FREED` fill of at most 1 MiB (not of a
/// huge block, whose content may be decommitted).
///
/// A block whose padding does not verify (`mi_verify_padding`: the canary,
/// the delta, and under [`MI_PADDING_CHECK`](crate::types::MI_PADDING_CHECK) the fill bytes after the
/// requested size) is reported as `EFAULT`, which the default handler aborts
/// on.
///
/// `local` is `mi_free_block_local`, which fills the whole block. Else it
/// is `mi_free_block_mt`: [`padding_shrink`] first, to make room for the
/// list link, and the fill is of the usable size.
///
/// Under [`MI_CHECK_DOUBLE_FREE`] the canary is inverted last, so that a
/// second free of the block finds it spent ([`canary_spent`]) and looks for
/// the block on its page's lists. An allocation writes it afresh.
#[inline(always)]
pub fn block_free(b: &mut BlockBytes, local: bool) {
    if !MI_PADDING && !MI_DEBUG_FILL {
        return;
    }
    if MI_PADDING {
        let (ok, _, _) = page_decode_padding(b.view());
        if !ok || !b.fill_holds(DEBUG_PADDING) {
            buffer_overflow();
        }
    }
    if !local {
        padding_shrink(b, size_of::<Block>());
    }
    if MI_DEBUG_FILL && !b.huge() {
        let n = if local {
            b.size()
        } else {
            page_usable_size_of(b.view())
        };
        b.fill(0, n.min(1 << 20), DEBUG_FREED);
    }
    if MI_CHECK_DOUBLE_FREE {
        b.set_padding(0, !b.canary());
    }
}

/// A block being freed was found on one of its page's lists: reported as
/// `EAGAIN`, then the process aborts.
#[cold]
#[inline(never)]
pub(crate) fn double_free_detected() -> ! {
    crate::options::error_deferred(EAGAIN, "double free detected of block\n");
    double_free_abort()
}

/// A double free was detected on a `page_push_local` return value.
///
/// Aborts rather than returning. Continuing would publish the same block on a
/// free list twice and hand it to two owners — the exact class of bug this
/// allocator exists to make impossible. Aborting keeps the damage local and
/// the failure attributable, and an allocator must not unwind into its C
/// callers in any case (the release profile is `panic = "abort"` for that
/// reason).
#[cold]
#[inline(never)]
pub(crate) fn double_free_abort() -> ! {
    crate::abort()
}

impl Heap {
    #[inline(always)]
    pub(crate) fn stat_free(&mut self, bsize: usize) {
        #[cfg(debug_assertions)]
        {
            self.stats.frees += 1;
        }
        if MI_STAT > 0 && !self.free_stats_adjusted {
            self.tstats().stat_free(bsize - PADDING_SIZE);
        }
    }

    /// Free the block of `f` into its page, a page of this heap (the
    /// routing is `free::free`'s), and retire the page when it empties, or
    /// take it out of the full queue.
    pub(crate) fn free_block_local(&mut self, rel: Release<'_>, f: Freeing) {
        // The page in a region of the entry: it ends before the release.
        let page = f.page(rel.region());
        debug_assert!(core::ptr::eq(
            page.xheap().load(Ordering::Relaxed),
            self.delayed
        ));
        self.stat_free(page.block_size());
        let was = f.push_local();

        if (was as i32) < 1 {
            crate::free::double_free_abort();
        }
        // `mi_free_block_local`: retire the page when it is empty, else take
        // it out of the full queue.
        if was == 1 {
            if let Some(u) = self.page_retire(page) {
                let _ = self.retire_span(rel, u); // terminal: `u` is consumed
            }
        } else if page.in_full() {
            page.flags().fetch_and(!pflags::IN_FULL, Ordering::Relaxed);
            let u = self.take(BIN_FULL, page);
            let bin = page.bin();
            // `queue_first_update` is needed ONLY when the queue was empty,
            // because that is the only way a push to the BACK can move the
            // head the table tracks.
            let q = self.queue_at(bin);
            let was_empty = q.first().is_null();
            q.push_back(u);
            if was_empty {
                // A non-empty queue is already marked live.
                self.mark_queue_live(bin);
                self.queue_first_update(bin);
            }
        }
    }
}
