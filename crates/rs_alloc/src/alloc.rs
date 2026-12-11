//! Public allocation entry points (mirrors `alloc.c`/`free.c` routing).
//!
//! NO LOCK. Each thread allocates from its own TLS heap; `free` routes by
//! ownership — the segment's `thread_id` decides between the owner's local
//! path and the loom-modeled remote protocol. `usable_size`/`realloc`/`expand`
//! work on any thread's blocks (they only read page metadata that is stable
//! while the block is live).

use core::ptr;
use core::sync::atomic::Ordering;

use crate::alloc_aligned::{
    heap_malloc_aligned_at, malloc_aligned_at, recalloc_aligned_at, rezalloc_aligned_at,
};
use crate::free::{debug_invalid_pointer, free, page_usable_size, usable_size};
use crate::heap::Heap;
use crate::init;
use crate::page::{BlockBytes, pflags};
use crate::prim::ENOMEM;
pub use crate::raw::live::LiveBlock;
use crate::raw::page::Release;
use crate::raw::thread::{ThreadHeap, TlsHeap};
use crate::segment::{ptr_segment, segment_page_of};
use crate::types::{
    BLOCK_ALIGNMENT_MAX, BLOCK_TAG_GUARDED, INTPTR_SIZE, MAX_ALIGN_SIZE, MAX_ALLOC_SIZE, MI_DEBUG,
    MI_GUARDED, MI_PADDING, PADDING_SIZE, SMALL_SIZE_MAX, small_request, wsize_from_size,
};

/// Bump a per-heap realloc counter, tolerating a heapless thread (a thread
/// whose heap creation failed under memory exhaustion has no counters).
///
/// DEBUG ONLY, and that is the point: like `Heap::stat_alloc`/`stat_free` — and
/// like upstream's `MI_STAT` — the realloc counters exist for diagnostics, not
/// for the shipped allocator. Keeping them live would cost the RELEASE realloc path a
/// full heap resolution (a TLS load, a null check, a `heap.get()`) on
/// every call, purely to increment a number nobody reads in production — the
/// realloc decision itself needs only `usable_size(p)`, never the owning heap.
/// In release this compiles to nothing, the resolution with it.
#[inline]
fn stat_realloc(in_place: bool) {
    #[cfg(debug_assertions)]
    {
        // A reallocation is an entry: counters only, under the token.
        let _ = with_heap(|h| {
            if in_place {
                h.stats.realloc_in_place += 1;
            } else {
                h.stats.realloc_moved += 1;
            }
        });
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = in_place;
    }
}

/// Allocate `size` bytes (8-byte aligned; 16-multiple bins are 16-aligned).
/// `malloc(0)` returns a valid unique pointer.
#[inline]
pub fn malloc(size: usize) -> *mut u8 {
    box_malloc_zero(TlsHeap::current(), size, false)
}

/// `_mi_heap_malloc_zero`: `mi_heap_malloc_small_zero` (`_mi_page_malloc_zero`
/// on the direct page) for a small size; a page without a free block, and
/// any other size, go to [`malloc_generic`] (`_mi_malloc_generic`).
///
/// The fast path reads through the read-only [`TlsHeap`] view. The TLS
/// slot is never null: an uninitialised thread holds the shared empty-heap
/// sentinel (`_mi_heap_empty`), whose direct table of empty pages sends the
/// first allocation to [`malloc_generic`] as a page without a free block
/// does; that empty-list test is the only one, and no `&mut` is ever formed
/// on a heap that might be the sentinel.
#[inline(always)]
fn box_malloc_zero(tls: TlsHeap, size: usize, zero: bool) -> *mut u8 {
    if size <= SMALL_SIZE_MAX {
        let size = small_request(size);
        if MI_GUARDED && use_guarded(tls, size) {
            return malloc_guarded(tls, size, zero);
        }
        let padsize = size + PADDING_SIZE;
        // The sentinel's entries are the empty page, whose pop fails before
        // its first store.
        let b = tls.pop_direct(wsize_from_size(padsize), padsize, size, zero);
        if !b.is_null() {
            return b;
        }
    } else if MI_GUARDED && use_guarded(tls, size) {
        return malloc_guarded(tls, size, zero);
    }
    malloc_generic(tls, size, zero)
}

/// `mi_heap_malloc_use_guarded` on the fast path's read-only view: the heap
/// may be the empty heap, whose count is 1 and whose rate is 0, so that it
/// is read and never written. On a real heap it is
/// [`Heap::malloc_use_guarded`].
#[inline(always)]
pub(crate) fn use_guarded(tls: TlsHeap, size: usize) -> bool {
    // SAFETY: the calling thread's heap or the sentinel (`TlsHeap`), with no
    // reference to it live on the fast path; the sentinel is only read.
    unsafe {
        let h = (*tls.as_ptr()).heap.get();
        let count = (*h).guarded_count.wrapping_sub(1);
        if count != 0 {
            (*h).guarded_count = count;
            return false;
        }
        let rate = (*h).guarded_rate;
        if rate == 0 {
            return false;
        }
        if size >= (*h).guarded_min && size <= (*h).guarded_max {
            (*h).guarded_count = rate;
            true
        } else {
            (*h).guarded_count = 1;
            false
        }
    }
}

/// A sampled allocation of [`box_malloc_zero`]: [`Heap::malloc_guarded`]
/// under the thread's token. A heap with a sample rate is a real one.
#[cold]
#[inline(never)]
fn malloc_guarded(tls: TlsHeap, size: usize, zero: bool) -> *mut u8 {
    let Some(th) = tls.ensure() else {
        return no_heap();
    };
    alloc_entry(th, |h, rel| h.malloc_guarded(rel, size, zero))
}

/// `_mi_align_up` for a power-of-two `align`, without overflow for the
/// sizes it is called with (at most `MAX_ALLOC_SIZE` and a few pages).
#[inline(always)]
pub(crate) const fn align_up(size: usize, align: usize) -> usize {
    (size + align - 1) & !(align - 1)
}

impl Heap {
    /// `_mi_heap_malloc_guarded`: a block of whole OS pages, the last one
    /// protected, with the object of `size` bytes placed against it
    /// ([`block_ptr_set_guarded`]). The object is `size` rounded up to
    /// `MAX_ALIGN_SIZE` unless `guarded_precise`. Null when out of memory or
    /// for a size that cannot be served (`EOVERFLOW`).
    #[cold]
    #[inline(never)]
    pub(crate) fn malloc_guarded(&mut self, rel: Release<'_>, size: usize, zero: bool) -> *mut u8 {
        if size >= MAX_ALLOC_SIZE - PADDING_SIZE {
            return refused(
                crate::prim::EOVERFLOW,
                "(guarded) allocation request is too large\n",
            );
        }
        let ps = crate::os::os_page_size();
        let obj_size = if crate::options::option_is_enabled(32) {
            // guarded_precise
            size
        } else {
            align_up(size, MAX_ALIGN_SIZE)
        };
        let bsize = align_up(
            align_up(obj_size, MAX_ALIGN_SIZE) + size_of::<usize>(),
            MAX_ALIGN_SIZE,
        );
        let req_size = align_up(bsize + ps, ps);
        // As upstream, the request has no room for the padding: the block's
        // padding lands in its guard page, which a sampled block never hands
        // out.
        let block = self.malloc_generic(rel, req_size, false, 0);
        if block.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `block` is a block of this heap, just allocated, of at
        // least `req_size` bytes.
        let p = unsafe { block_ptr_set_guarded(block, obj_size, zero) };
        if p.is_null() {
            return p;
        }
        self.stats.guarded += 1;
        let stats = self.tstats();
        stats.malloc_guarded_count.increase(1);
        stats.stat_requested_guarded(req_size - PADDING_SIZE, size);
        p
    }
}

/// `mi_block_ptr_set_guarded`: protect the last OS page of `block` and place
/// an object of `obj_size` bytes against it, at most `BLOCK_ALIGNMENT_MAX`
/// into the block. The block's first word becomes [`BLOCK_TAG_GUARDED`] and
/// its page `has_aligned`, so that a free finds the block and lifts the
/// guard (`free::block_check_unguard`).
///
/// With [`MI_PADDING`] the padding's delta is set to 0: the fill it stands
/// for may lie in the object, and a free from another thread is checked
/// when its owner takes it off the delayed list, where upstream reports the
/// object's last bytes as an overflow.
///
/// Where the memory cannot be protected (pinned), or the OS refuses, the
/// object is placed all the same, with a warning, as upstream. The object
/// is zeroed when `zero`, after its placement, since the padding fill may
/// lie in it.
///
/// # Safety
/// `block` is a block of the calling thread's heap, just allocated, of at
/// least `obj_size` + one OS page + one word.
unsafe fn block_ptr_set_guarded(block: *mut u8, obj_size: usize, zero: bool) -> *mut u8 {
    // SAFETY: per contract; every byte written is in the block, and the
    // protected page is its last OS page, which nothing else uses until the
    // block is freed.
    unsafe {
        let seg = ptr_segment(block);
        let pg = segment_page_of(seg, block);
        (*pg).flags.fetch_or(pflags::HAS_ALIGNED, Ordering::Relaxed);
        block.cast::<usize>().write(BLOCK_TAG_GUARDED);
        let block_size = (*pg).block_size;
        let ps = crate::os::os_page_size();
        if block_size < obj_size + ps + size_of::<usize>() {
            free(block);
            return ptr::null_mut();
        }
        if MI_PADDING {
            crate::free::padding_shrink(&mut BlockBytes::of(pg, block), block_size - PADDING_SIZE);
        }
        let guard = block.add(block_size - ps);
        if !(*seg).memid.is_pinned && guard.addr() & (ps - 1) == 0 {
            let r = crate::prim::Range::from_raw_parts(guard, ps);
            if r.is_none_or(|r| crate::os::os_protect(&r, true).is_err()) {
                crate::options::warning_message("failed to set a guard page behind an object\n");
            }
        } else {
            crate::options::warning_message(
                "unable to set a guard page behind an object due to pinned memory (large OS pages?)\n",
            );
        }
        let p = block.add((block_size - ps - obj_size).min(BLOCK_ALIGNMENT_MAX));
        if zero {
            ptr::write_bytes(p, 0, obj_size);
        }
        p
    }
}

/// Everything the direct page could not serve: `_mi_malloc_generic`, which
/// first initializes the thread's heap when `tls` is the sentinel
/// (`mi_heap_is_initialized`).
#[cold]
#[inline(never)]
fn malloc_generic(tls: TlsHeap, size: usize, zero: bool) -> *mut u8 {
    // The malloc contract on out of memory is a null return; the TLS slot
    // still holds the sentinel, so a later call tries again.
    let Some(th) = tls.ensure() else {
        return no_heap();
    };
    // The sum can wrap, which the generic path detects.
    let size = small_request(size).wrapping_add(PADDING_SIZE);
    alloc_entry(th, |h, rel| h.malloc_generic_inline(rel, size, zero, 0))
}

/// The token entry of an allocation: run `f` on the heap under the
/// thread's token. The deferred-free hook runs as the entry ends when the
/// generic path found it due (`options::mark_deferred`), and may end the
/// thread's heaps (`mi_thread_done`): `th` is given up here, and no caller
/// reads a heap after the call.
#[inline(always)]
pub(crate) fn alloc_entry<R>(th: ThreadHeap, f: impl FnOnce(&mut Heap, Release<'_>) -> R) -> R {
    th.enter(|mut o, h| {
        let (h, rel) = o.heap_rel(h);
        f(h, rel)
    })
}

/// Allocate `size` zeroed bytes.
#[inline]
pub fn zalloc(size: usize) -> *mut u8 {
    box_malloc_zero(TlsHeap::current(), size, true)
}

/// Report an allocation error through [`crate::options::error_message`]
/// and return null.
#[cold]
#[inline(never)]
pub fn refused(code: i32, msg: &str) -> *mut u8 {
    crate::options::error_message(code, msg);
    ptr::null_mut()
}

/// A `count * size` that overflows (`mi_count_size_overflow`): `EOVERFLOW`,
/// which the default handler reports as `ENOMEM`. The `mi_*` exports use
/// it too.
#[cold]
#[inline(never)]
pub fn overflowed() -> *mut u8 {
    refused(
        crate::prim::EOVERFLOW,
        "allocation request is too large (count * size overflows)\n",
    )
}

/// The calling thread's heap could not be created.
#[cold]
#[inline(never)]
pub(crate) fn no_heap() -> *mut u8 {
    refused(ENOMEM, "unable to allocate thread local heap metadata\n")
}

/// `calloc`: overflow-checked `count * size`, zeroed.
#[inline]
pub fn calloc(count: usize, size: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(total) => zalloc(total),
        None => overflowed(),
    }
}

/// `mi_mallocn`: overflow-checked `count * size`, NOT zeroed.
pub fn mallocn(count: usize, size: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(total) => malloc(total),
        None => overflowed(),
    }
}

/// Small-size fast entry (`mi_malloc_small`): the caller promises ≤ 1 KiB.
/// An oversize request is a full `malloc`, not a `debug_assert!` — this is a
/// public entry, and `heap_malloc_small` forwards the same way.
pub fn malloc_small(size: usize) -> *mut u8 {
    malloc(size)
}

/// Zeroed small-size fast entry (`mi_zalloc_small`). As [`malloc_small`].
pub fn zalloc_small(size: usize) -> *mut u8 {
    zalloc(size)
}

/// `mi_rezalloc`: zero-preserving realloc — meaningful only on blocks that
/// were zero-initialized (`zalloc`/`calloc`/`rezalloc` lineage); grown space
/// reads zero.
pub fn rezalloc(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    rezalloc_aligned_at(b, newsize, 1, 0)
}

/// `mi_recalloc` (count·size overflow-checked).
pub fn recalloc(b: Option<LiveBlock>, newcount: usize, size: usize) -> *mut u8 {
    recalloc_aligned_at(b, newcount, size, 1, 0)
}

/// Whether a reallocation to `newsize` of a block of `usable` bytes stays
/// in place as far as its size goes: it fits and wastes at most half. With
/// a word alignment and no offset this is `_mi_heap_realloc_zero`'s test,
/// which moves a reallocation to nothing; else
/// `mi_heap_realloc_zero_aligned_at`'s, which rounds the half up.
#[inline]
pub fn realloc_fits(usable: usize, newsize: usize, align: usize, offset: usize) -> bool {
    if align <= size_of::<usize>() && offset == 0 {
        newsize <= usable && newsize >= usable / 2 && newsize > 0
    } else {
        newsize <= usable && newsize >= usable - usable / 2
    }
}

impl LiveBlock {
    /// Zero the bytes `[from, to)` of the block, cut at its usable size.
    #[inline]
    pub fn zero(&mut self, from: usize, to: usize) {
        let to = to.min(page_usable_size(self.get()));
        let from = from.min(to);
        // SAFETY: `[from, to)` lies in the usable extent of the held block,
        // which nothing else writes meanwhile (type invariant).
        unsafe { ptr::write_bytes(self.as_ptr().add(from), 0, to - from) };
    }
}

/// `realloc` (`_mi_heap_realloc_zero`): null → malloc; in place when the
/// block still fits and stays at least half-used; else alloc-copy-free
/// (works across threads — the free is routed). Null on failure with the
/// original untouched.
///
/// # Safety
/// `p` must be null or a live pointer from this allocator; invalidated on move.
#[inline]
pub unsafe fn realloc(p: *mut u8, newsize: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    realloc_live(unsafe { LiveBlock::from_raw(p) }, newsize)
}

/// [`realloc`] of a held block, or [`malloc`] for `None`.
#[inline]
pub fn realloc_live(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match b {
        None => malloc(newsize),
        Some(b) => realloc_in(Home::Default, b, newsize, false),
    }
}

/// The heap a plain reallocation moves a block to: two words, passed in
/// registers to the cold [`realloc_zero`]. Not `Copy`: the one allocation
/// of the move takes it ([`Target::malloc`]).
enum Home {
    /// The thread's default heap.
    Default,
    /// A heap of the thread.
    Heap(ThreadHeap),
}

impl Home {
    /// [`Target::Default`] or [`Target::Heap`].
    #[inline(always)]
    fn target(self) -> Target {
        match self {
            Home::Default => Target::Default,
            Home::Heap(th) => Target::Heap(th),
        }
    }
}

/// Where a moving reallocation takes its new block. Not `Copy`:
/// [`malloc`](Self::malloc) consumes it, so the heap it names is not read
/// after the allocation, whose deferred-free hook may have ended it.
pub(crate) enum Target {
    /// The thread's default heap: [`malloc`].
    Default,
    /// A heap of the thread: [`heap_malloc`].
    Heap(ThreadHeap),
    /// [`malloc_aligned_at`].
    Aligned { align: usize, offset: usize },
    /// [`heap_malloc_aligned_at`].
    HeapAligned {
        th: ThreadHeap,
        align: usize,
        offset: usize,
    },
}

impl Target {
    /// A fresh block of at least `size` bytes, or null.
    #[inline(always)]
    pub(crate) fn malloc(self, size: usize) -> *mut u8 {
        match self {
            Target::Default => malloc(size),
            Target::Heap(th) => heap_malloc(th, size),
            Target::Aligned { align, offset } => malloc_aligned_at(size, align, offset),
            Target::HeapAligned { th, align, offset } => {
                heap_malloc_aligned_at(th, size, align, offset)
            }
        }
    }
}

/// The reallocation every `realloc` form shares. In place, returning the
/// block's own pointer, when `fits` its usable size; then with `zero` the
/// bytes from `newsize` to the end of the block are cleared. Else a block of
/// `newsize` bytes from `to`, into which the first `min(usable, newsize)`
/// bytes are copied (and, with `zero`, the rest of its usable extent
/// cleared), and the old block freed. Null when the allocation fails, with
/// the block intact, or freed when `free_on_failure` (`mi_reallocf`).
#[inline(always)]
pub(crate) fn resize(
    b: LiveBlock,
    newsize: usize,
    to: Target,
    zero: bool,
    free_on_failure: bool,
    fits: impl FnOnce(usize) -> bool,
) -> *mut u8 {
    let usable = page_usable_size(b.get());
    let p = b.as_ptr();
    if fits(usable) {
        if zero && newsize <= usable {
            // SAFETY: `[newsize, usable)` lies in the held block.
            unsafe { ptr::write_bytes(p.add(newsize), 0, usable - newsize) };
        }
        stat_realloc(true);
        return b.into_raw();
    }
    let np = to.malloc(newsize);
    if np.is_null() {
        if free_on_failure {
            b.free();
        }
        return ptr::null_mut();
    }
    let keep = usable.min(newsize);
    // SAFETY: the held block has `usable` bytes from `p`; `np` is a block
    // the allocator just made for at least `newsize`, so it holds `keep`
    // bytes, and it cannot overlap a held block. Its usable extent is its
    // own, and `keep` is at most it.
    unsafe {
        ptr::copy_nonoverlapping(p, np, keep);
        if zero {
            let new_usable = usable_size(np);
            ptr::write_bytes(np.add(keep), 0, new_usable - keep);
        }
    }
    b.free();
    stat_realloc(false);
    np
}

/// `realloc(p, 0)`: a new zero-sized block whose first byte is 0, and `p`
/// freed, as `_mi_heap_realloc_zero` (its in-place arm requires
/// `newsize > 0`; the byte is upstream's workaround for issue #725). Null
/// when the allocation fails, with the block intact, or freed when
/// `free_on_failure`.
#[cold]
#[inline(never)]
fn realloc_zero(home: Home, b: LiveBlock, free_on_failure: bool) -> *mut u8 {
    let np = home.target().malloc(0);
    if np.is_null() {
        if free_on_failure {
            b.free();
        }
        return ptr::null_mut();
    }
    // SAFETY: a fresh block has room for at least a word.
    unsafe { np.write(0) };
    b.free();
    stat_realloc(false);
    np
}

/// `_mi_heap_realloc_zero` without zeroing: the moved block comes from
/// `home`. On failure, null, with the block intact, or freed when
/// `free_on_failure`.
#[inline(always)]
fn realloc_in(home: Home, b: LiveBlock, newsize: usize, free_on_failure: bool) -> *mut u8 {
    if newsize == 0 {
        return realloc_zero(home, b, free_on_failure);
    }
    if MI_DEBUG > 0
        && b.as_ptr().addr() & (INTPTR_SIZE - 1) != 0
        && debug_invalid_pointer(b.as_ptr(), b.flags())
    {
        if free_on_failure {
            b.free();
        }
        return ptr::null_mut();
    }
    resize(
        b,
        newsize,
        home.target(),
        false,
        free_on_failure,
        |usable| newsize <= usable && newsize >= usable / 2,
    )
}

/// `mi_reallocn`: overflow-checked `count * size` realloc.
pub fn reallocn(b: Option<LiveBlock>, count: usize, size: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(total) => realloc_live(b, total),
        None => overflowed(),
    }
}

/// `mi_reallocf`: like realloc but frees the block when reallocation fails.
pub fn reallocf(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match b {
        None => malloc(newsize),
        Some(b) => realloc_in(Home::Default, b, newsize, true),
    }
}

/// `mi_expand`: strictly in-place resize; null when impossible, and always
/// with [`MI_PADDING`], where the usable size is the requested one.
pub fn expand(b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match b {
        Some(b) if !MI_PADDING && newsize <= page_usable_size(b.get()) => b.into_raw(),
        _ => ptr::null_mut(),
    }
}

/// `mi_is_in_heap_region`: best-effort diagnostic backed by the segment map.
pub fn is_in_heap_region(p: *const u8) -> bool {
    crate::segment_map::contains(p)
}

/// Snapshot of the CALLING thread's heap counters (per-heap by design —
/// work-parity gates run single-threaded where these are exact).
pub fn stats() -> crate::heap::Stats {
    // A heapless thread has zero counters.
    with_heap(|h| h.stats).unwrap_or_default()
}

/// Run `f` on the calling thread's heap, creating it on first use; `None`
/// when that fails. `f` must not allocate or free.
pub(crate) fn with_heap<R>(f: impl FnOnce(&mut Heap) -> R) -> Option<R> {
    let th = ThreadHeap::current()?;
    Some(th.enter(|mut o, h| f(o.heap(h))))
}

// ---------------------------------------------------------------------------
// First-class heap operations: each takes a heap of the
// calling thread, as a [`ThreadHeap`] ([`heap_of`] makes one from a
// `mi_heap_t*`). Heaps allocate only on their owning thread; frees still
// route anywhere via the ownership machinery.
// ---------------------------------------------------------------------------

/// The heap box `hb` as a [`ThreadHeap`], asserting the owner-thread
/// contract in debug builds.
///
/// # Safety
/// `hb` must be a live heap owned by the calling thread, not the sentinel,
/// that stays live while the result is used.
#[inline]
pub unsafe fn heap_of(hb: *mut init::HeapBox) -> ThreadHeap {
    // SAFETY: hb live per contract.
    unsafe {
        debug_assert_eq!(
            (*hb).thread_id,
            init::thread_id(),
            "heap used off its owning thread"
        );
        ThreadHeap::from_raw(hb)
    }
}

/// `mi_heap_malloc`.
pub fn heap_malloc(th: ThreadHeap, size: usize) -> *mut u8 {
    alloc_entry(th, |h, rel| h.malloc(rel, size))
}

/// `mi_heap_zalloc`.
pub fn heap_zalloc(th: ThreadHeap, size: usize) -> *mut u8 {
    alloc_entry(th, |h, rel| h.zalloc(rel, size))
}

/// `mi_heap_realloc` (grown heap-relatively; the free of a moved block still
/// routes by ownership, so cross-heap pointers are handled).
pub fn heap_realloc(th: ThreadHeap, b: Option<LiveBlock>, newsize: usize) -> *mut u8 {
    match b {
        None => heap_malloc(th, newsize),
        Some(b) => realloc_in(Home::Heap(th), b, newsize, false),
    }
}

/// [`heap_malloc`] with [`malloc`]'s fast path inline, for `rs_alloc-api`'s
/// `Heap` (`Vec::new_in(&heap)`).
#[inline]
pub fn heap_malloc_fast(th: ThreadHeap, size: usize) -> *mut u8 {
    box_malloc_zero(th.tls(), size, false)
}

/// [`heap_zalloc`] with [`zalloc`]'s fast path inline: see
/// [`heap_malloc_fast`].
#[inline]
pub fn heap_zalloc_fast(th: ThreadHeap, size: usize) -> *mut u8 {
    box_malloc_zero(th.tls(), size, true)
}

/// [`heap_realloc`] for a block the caller holds, out of line.
#[inline(never)]
pub fn heap_realloc_fast(th: ThreadHeap, b: LiveBlock, newsize: usize) -> *mut u8 {
    realloc_in(Home::Heap(th), b, newsize, false)
}
