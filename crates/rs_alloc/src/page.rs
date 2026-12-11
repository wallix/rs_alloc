//! Pages and their three sharded free lists (mirrors upstream `page.c` data
//! side). A page is a slice-span inside a segment holding blocks of ONE size.
//!
//! The three lists (the mimalloc signature move):
//! - `free`        — the allocation fast path pops here; when it runs dry the
//!   slow path runs at a regular cadence (the heartbeat).
//! - `local_free`  — frees from the owning thread; swapped into `free` on
//!   collect. Separate so the fast list running dry MEANS a heartbeat is due.
//! - `xthread_free` — frees from OTHER threads: an atomic word packing a
//!   block-list head with the 2-bit [`Delayed`] flag (`mi_thread_free_t`).
//!   The first cross-thread free into a page goes to the owning heap's
//!   delayed list ([`DelayedList`], `heap->thread_delayed_free`) and leaves
//!   the page in `NoDelayedFree`; later ones push onto the page's own list
//!   until the owner has freed the delayed block (`free.c`,
//!   `mi_free_block_delayed_mt`). `tests/loom_xthread.rs` models it.
//!
//! Owner-only fields (everything non-atomic) are mutated exclusively by the
//! owning thread (`Segment::thread_id` gates entry in `free::free`).

use core::ptr;
use core::sync::atomic::{AtomicU8, Ordering};

use crate::heap::{GENERIC_TICK, Heap};
use crate::page_queue;
use crate::prim::{ENOMEM, EOVERFLOW};
use crate::raw::page::{PageRef, Region, Release, Unlinked};
use crate::segment;
use crate::stats::MI_STAT;
use crate::types::{
    BIN_FULL, BIN_HUGE, LARGE_OBJ_SIZE_MAX, MEDIUM_OBJ_SIZE_MAX, MEDIUM_PAGE_SLICES, MI_SECURE,
    PADDING_SIZE, SEGMENT_SLICE_SIZE, SMALL_OBJ_SIZE_MAX,
};

pub use crate::raw::block::{FreeBlock, PageLists};
pub use crate::raw::bytes::{BlockBytes, PaddingView};
pub use crate::raw::remote::{DelayedList, HeapLink, RemoteFree, ThreadFreeWord};

use crate::prim::EFAULT;
use crate::types::{KEYS, MI_ENCODE_FREELIST};

/// `Page::flags` bits (`mi_page_flags_t`). The free fast path answers "is
/// this a page I can just push onto?" with one load and one test against
/// zero (`page->flags.full_aligned == 0`).
///
/// Any bit set ⇒ leave the fast path and take the general route.
pub mod pflags {
    /// Some block was handed out ADJUSTED (aligned-at interior pointer):
    /// free/usable must recover the block start by block arithmetic.
    pub const HAS_ALIGNED: u8 = 1 << 0;
    /// Currently parked in the full queue (free must un-park it).
    pub const IN_FULL: u8 = 1 << 2;
    /// Mask of everything the free fast path must NOT see.
    pub const SLOW_FREE: u8 = HAS_ALIGNED | IN_FULL;
}

/// `mi_delayed_t`: where a free from another thread goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
#[allow(clippy::enum_variant_names, reason = "upstream's `mi_delayed_t` names")]
pub enum Delayed {
    /// `MI_USE_DELAYED_FREE`: push on the owning heap's delayed list.
    UseDelayedFree = 0,
    /// `MI_DELAYED_FREEING`: temporary, another thread is accessing the
    /// owning heap.
    DelayedFreeing = 1,
    /// `MI_NO_DELAYED_FREE`: push on the page's own list; a block of this
    /// page is already on the heap's delayed list.
    NoDelayedFree = 2,
    /// `MI_NEVER_DELAYED_FREE`: sticky, an abandoned page without an owning
    /// heap; reset only when the page is reclaimed.
    NeverDelayedFree = 3,
}

/// `mi_thread_free_t`: the `xthread_free` word, a block address with the
/// [`Delayed`] flag in its two low bits (blocks are at least 8-aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadFree(pub usize);

impl ThreadFree {
    const MASK: usize = 0b11;

    /// `mi_tf_delayed`.
    #[inline]
    pub const fn delayed(self) -> Delayed {
        match self.0 & Self::MASK {
            0 => Delayed::UseDelayedFree,
            1 => Delayed::DelayedFreeing,
            2 => Delayed::NoDelayedFree,
            _ => Delayed::NeverDelayedFree,
        }
    }

    /// `mi_tf_block`, as an address.
    #[inline]
    pub const fn block(self) -> usize {
        self.0 & !Self::MASK
    }

    /// `mi_tf_set_delayed`.
    #[inline]
    #[must_use]
    pub const fn set_delayed(self, delayed: Delayed) -> Self {
        Self(self.block() | delayed as usize)
    }

    /// `mi_tf_set_block`.
    #[inline]
    #[must_use]
    pub const fn set_block(self, block: usize) -> Self {
        Self(block | (self.0 & Self::MASK))
    }
}

/// A free block: the first word of the block memory itself links the list.
#[repr(C)]
pub struct Block {
    /// Next free block: a plain pointer, or under `MI_ENCODE_FREELIST`
    /// (`secure`, and a debug build) the pointer encoded with the page's
    /// keys, see [`ptr_encode`]. An overflow that overwrites the link cannot
    /// steer the allocator without both keys, and a link that decodes
    /// outside the page is reported and not followed ([`PageLists`]).
    pub next: *mut Block,
}

/// Modular inverse of an ODD `n` mod 2^64 (Newton–Raphson, 5 doublings).
///
/// Turns an address delta into a block index WITHOUT a division. Block sizes here are not powers of two — the bins run
/// `5,6,7,8 << k`, giving 24, 40, 80, 96, 112… — so the obvious
/// `delta / block_size` is a real hardware divide on the allocation hot path,
/// which costs more than the whole check it would serve.
///
/// The trick works because `delta` is always an exact multiple of the block
/// size for a genuine block. Write `block_size = odd << k`; then
/// `delta / block_size == (delta >> k) * inverse(odd)` in wrapping 64-bit
/// arithmetic — one shift and one multiply.
///
/// For a delta that is NOT an exact multiple — a corrupted or misaligned
/// pointer — the result is one of two things, and BOTH are safe, though the
/// first is not what a first reading suggests:
///
/// - offset below `2^k`: the shift discards it, so the result is the index of
///   the CONTAINING block. For `block_size = 24` (`k = 3`), `4*24 + 1` gives
///   index 4, not garbage. That is correct behaviour for a liveness map — a
///   pointer inside block 4 should consult block 4's bit — but it means this
///   is NOT a free alignment check.
/// - any larger non-multiple: a garbage index, which overwhelmingly fails the
///   `idx < capacity` bound that follows. The chance of a random 64-bit value
///   landing under a few thousand is about 2^-52.
// `page_queue::exact_div_by_block_size` derives its four constants from this at
// compile time.
#[inline]
pub(crate) const fn odd_mod_inverse(n: usize) -> usize {
    debug_assert!(n % 2 == 1);
    // x = n is correct to 3 bits; each Newton step doubles that: 6, 12, 24,
    // 48, 96 — so five steps cover 64 bits with room to spare.
    let mut x = n;
    let mut i = 0;
    while i < 5 {
        x = x.wrapping_mul(2usize.wrapping_sub(n.wrapping_mul(x)));
        i += 1;
    }
    x
}

/// Low bits that must be clear in a decoded link.
pub(crate) const LINK_ALIGN_MASK: usize = (crate::types::MAX_ALIGN_SIZE - 1) & 7;

/// `mi_ptr_encode`: `rotl(p ^ k1, k0) + k0`, with a null `p` encoded as
/// `null` (the page, or the heap for the delayed list), so that the encoding
/// of the list tail is not one value for every page.
#[inline(always)]
pub fn ptr_encode(null: usize, p: usize, keys: [usize; 2]) -> usize {
    let x = if p == 0 { null } else { p };
    // `rotate_left` takes its count modulo the width, as `mi_rotl` does.
    (x ^ keys[1])
        .rotate_left(keys[0] as u32)
        .wrapping_add(keys[0])
}

/// `mi_ptr_decode`: the inverse of [`ptr_encode`].
#[inline(always)]
pub fn ptr_decode(null: usize, x: usize, keys: [usize; 2]) -> usize {
    let p = x.wrapping_sub(keys[0]).rotate_right(keys[0] as u32) ^ keys[1];
    if p == null { 0 } else { p }
}

/// `mi_ptr_encode_canary`: the low 32 bits of the encoding, with the byte
/// at the lowest address zero so that a string read running into the padding
/// stops there.
#[inline(always)]
pub fn ptr_encode_canary(null: usize, p: usize, keys: [usize; 2]) -> u32 {
    let x = ptr_encode(null, p, keys) as u32;
    if cfg!(target_endian = "big") {
        x & 0x00FF_FFFF
    } else {
        x & 0xFFFF_FF00
    }
}

/// `page->keys` as a pair, zero where the build has none ([`KEYS`]). A
/// page's keys are written once, before it has a block, so any thread
/// holding a block of the page may read them.
#[inline(always)]
pub fn key_pair(k: [usize; KEYS]) -> [usize; 2] {
    [
        k.first().copied().unwrap_or(0),
        k.get(1).copied().unwrap_or(0),
    ]
}

/// `mi_block_nextx` / `mi_block_set_nextx`: a link encoded with `keys`,
/// `null` standing for the end, under `MI_ENCODE_FREELIST`; the plain
/// pointer otherwise. The successor's provenance rides in the link.
#[inline(always)]
pub(crate) fn link_encode(null: usize, next: *mut Block, keys: [usize; 2]) -> *mut Block {
    if MI_ENCODE_FREELIST {
        next.map_addr(|x| ptr_encode(null, x, keys))
    } else {
        next
    }
}

/// The inverse of [`link_encode`], unchecked.
#[inline(always)]
pub(crate) fn link_decode(null: usize, link: *mut Block, keys: [usize; 2]) -> *mut Block {
    if MI_ENCODE_FREELIST {
        link.map_addr(|x| ptr_decode(null, x, keys))
    } else {
        link
    }
}

/// The encoding of a page's links (`free`, `local_free`, the thread-free
/// chain): the page's address as null, and `page->keys`. A distinct type
/// from the delayed list's key, so that a page link is never decoded with a heap's
/// keys.
#[derive(Clone, Copy)]
pub struct PageKey {
    null: usize,
    keys: [usize; 2],
}

impl PageKey {
    /// The key of `page`, whose keys are `keys`.
    #[inline(always)]
    pub fn of(page: *const Page, keys: [usize; KEYS]) -> PageKey {
        PageKey {
            null: page.addr(),
            keys: key_pair(keys),
        }
    }

    /// `next` as the link of a block of the page.
    #[inline(always)]
    pub fn encode(self, next: *mut Block) -> *mut Block {
        link_encode(self.null, next, self.keys)
    }

    /// A link of a block of the page, decoded and unchecked.
    #[inline(always)]
    pub fn decode(self, link: *mut Block) -> *mut Block {
        link_decode(self.null, link, self.keys)
    }
}

/// Page metadata. Lives in the owning segment's header slice; the payload
/// ("page area") is the corresponding slice span.
///
/// `repr(C)`, in upstream's `mi_page_t` order where it matters: what the
/// `malloc` and `free` fast paths touch (`free`, `local_free`, `used`,
/// `flags`) is in the first 32 bytes, the keys of `secure` right after, the
/// cross-thread and queue fields last.
#[repr(C)]
pub struct Page {
    /// Fast-path free list (owner-only).
    pub free: *mut Block,
    /// Owner-thread frees since last collect (owner-only).
    pub local_free: *mut Block,
    /// Blocks currently allocated from this page (owner-only; lags remote
    /// frees until collect).
    pub used: u32,
    /// Blocks handed to the free list so far (lazy extension high-water mark).
    pub capacity: u32,
    /// Maximum blocks this page can hold.
    pub reserved: u32,
    /// Fast-path flag byte (see [`pflags`]): any bit set ⇒ the free fast path
    /// must take the general route.
    ///
    /// **Atomic because it is genuinely raced (ThreadSanitizer reports it
    /// otherwise).** A thread ADOPTING an abandoned
    /// segment clears `IN_FULL` on each of its pages (`page_reclaim`) while
    /// another thread can concurrently be in `free()` reading this byte to
    /// route the free. Both readings lead to the same outcome for a remote
    /// free, but a non-atomic read racing a non-atomic read-modify-write is
    /// undefined behaviour whatever today's codegen does with it, and a race
    /// "benign on x86-TSO" need not be on aarch64.
    ///
    /// `Relaxed` is the correct and sufficient ordering: this byte carries no
    /// happens-before obligation of its own — the segment's `thread_id`
    /// Acquire load already orders everything the free path needs.
    ///
    /// **It costs exactly one instruction on the free fast path, measured.**
    /// A plain field read lets LLVM fold the load into the test's memory
    /// operand (`test BYTE PTR [pg+0x4d], 0xf`); it does not fold an ATOMIC
    /// load, so the sequence is `movzx` + `test`: batch_lifo 59.17 → 60.17
    /// Ir/op against a plain read, and every other operation +1.00 exactly.
    /// It is the same trade as the double-free detection (~0.4%, kept
    /// deliberately): an allocator whose premise is memory
    /// safety does not keep a data race on its hottest path to win 1.7% of a
    /// synthetic microbenchmark. Upstream mimalloc reads these flags
    /// non-atomically and does not pay the instruction — and has the race.
    pub flags: AtomicU8,
    /// The un-extended tail AND current free list are known zero. Set from
    /// the segment's `free_is_zero` when the span is allocated
    /// (`segment::segment_span_allocate`).
    pub free_is_zero: bool,
    /// Generic-path fresh-page trips left before a kept empty page is
    /// retired (`page->retire_expire`); 0 when not kept.
    pub retire_expire: u8,
    // (No `slice_offset` back-pointer here: `Segment::page_off` holds that
    // fact; see `segment::span_mark`.)
    /// Bin index this page is queued under (`BIN_HUGE` for a large or huge
    /// page).
    pub bin: u8,
    /// `page->keys`: the keys of the free-list encoding and of the padding
    /// canary, drawn when the page is initialized.
    pub keys: [usize; KEYS],
    /// Block size in bytes (0 = free span / unused slot).
    pub block_size: usize,
    /// Start of this page's blocks (`mi_page_start`), cached so the refill
    /// path never has to recover it from the slot pointer.
    ///
    /// `span_mark` writes the start of the span's first slice,
    /// `seg + idx * SEGMENT_SLICE_SIZE`, at carve, where the slice index is
    /// already an integer. A binned page then adds its start offset
    /// ([`crate::segment::page_start_offset`]), which is less than a slice, so
    /// `slice_index` still recovers the slot with a shift. A free span, a
    /// large span and a huge page keep the slice start. Null in the empty
    /// sentinel, which is never carved from.
    pub area: *mut u8,
    /// Slices this page spans.
    pub slice_count: u16,
    /// Owning heap's tag (`mi_heap_new_ex`) — survives abandonment so
    /// `mi_abandoned_visit_blocks` can filter (upstream stores it on the page
    /// for the same reason).
    pub heap_tag: i32,
    /// Cross-thread word, a [`ThreadFree`] (see module docs).
    pub xthread_free: ThreadFreeWord,
    /// The owning heap's [`DelayedList`] (null while unowned).
    pub xheap: HeapLink,
    /// Next page in its queue (owner-only).
    pub next: *mut Page,
    /// Previous page in its queue (owner-only).
    pub prev: *mut Page,
}

// The fast paths' fields share the first 32 bytes of a slot.
const _: () = assert!(
    core::mem::offset_of!(Page, local_free) < 32
        && core::mem::offset_of!(Page, used) + 4 <= 32
        && core::mem::offset_of!(Page, flags) < 32
);

/// `debug_checks` invariant guard (our `dmi` equivalent): a page slot handed
/// to the hot paths must be a live SPAN START with self-consistent counters.
/// Catching a violated invariant here turns "mystery access violation" into
/// "this field was wrong, at this call site".
#[inline]
pub fn debug_validate_page(page: crate::raw::page::PageRef<'_>, where_: &str) {
    #[cfg(feature = "debug_checks")]
    {
        // The shared empty page is in no segment.
        if !core::ptr::eq(page.as_ptr(), empty_page_ptr()) {
            // A span start is a slot whose own slice names it as owner.
            let seg = page.segment();
            let idx = crate::segment::slice_index(seg.as_ptr(), page.as_ptr());
            assert!(
                seg.owner(idx).is_some_and(|o| o.as_ptr() == page.as_ptr()),
                "{where_}: not a span start"
            );
        }
        let bsize = page.block_size();
        assert!(bsize > 0, "{where_}: dead page (block_size 0)");
        assert!(
            bsize.is_multiple_of(8),
            "{where_}: block_size {bsize} not word-aligned"
        );
        assert!(page.slice_count() > 0, "{where_}: zero slice_count");
        let (used, capacity, reserved) = (page.used(), page.capacity(), page.reserved());
        assert!(
            capacity <= reserved,
            "{where_}: capacity {capacity} > reserved {reserved}"
        );
        assert!(
            used <= capacity,
            "{where_}: used {used} > capacity {capacity}"
        );
        let bin = page.bin();
        assert!(
            bin <= crate::types::BIN_FULL,
            "{where_}: bin {bin} out of range"
        );
    }
    #[cfg(not(feature = "debug_checks"))]
    {
        let _ = (page, where_);
    }
}

impl Page {
    /// A permanently-empty page: the sentinel every `Heap::direct` slot holds
    /// instead of null.
    ///
    /// This is upstream's `_mi_page_empty` trick. With null in the table, the
    /// malloc fast path needs TWO tests — "is there a page?" then "did it
    /// yield a block?". Pointing empty slots at a page whose free list is
    /// permanently null collapses both into the second one, because popping
    /// from the sentinel returns null and falls through to the generic path
    /// exactly as an exhausted real page does.
    ///
    /// `block_size`/`slice_count` are 1-ish rather than 0 purely so the
    /// `debug_checks` validator accepts it as a well-formed page.
    pub const fn empty_sentinel() -> Page {
        Page {
            free: ptr::null_mut(),
            local_free: ptr::null_mut(),
            xthread_free: ThreadFreeWord::new(),
            xheap: HeapLink::new(),
            next: ptr::null_mut(),
            prev: ptr::null_mut(),
            used: 0,
            capacity: 0,
            reserved: 0,
            block_size: 8,
            area: ptr::null_mut(),
            slice_count: 1,
            bin: 0,
            flags: AtomicU8::new(0),
            free_is_zero: false,
            retire_expire: 0,
            heap_tag: 0,
            keys: [0; KEYS],
        }
    }
}

/// Wrapper so the sentinel can be a `static`.
#[repr(transparent)]
pub struct EmptyPage(Page);

// SAFETY: the sentinel is never written. `DirectView::malloc_zero` returns before its first
// store when `free` is null, and `free` is null permanently — nothing else ever
// receives this pointer, because a slot holding it is replaced by
// `queue_first_update` the moment the bin gains a real page.
unsafe impl Sync for EmptyPage {}

/// The one shared empty page (see [`Page::empty_sentinel`]).
/// In flash on a one-region target, for the same reason and under the same
/// contract as `init::EMPTY_HEAP_BOX`: its free list is null, so the fast
/// path never pops from it and nothing ever writes to it.
#[cfg_attr(
    all(
        rs_alloc_single_threaded,
        not(miri),
        not(windows),
        not(unix),
        not(target_arch = "wasm32")
    ),
    unsafe(link_section = ".rodata.rs_alloc_empty_page")
)]
pub static EMPTY_PAGE: EmptyPage = EmptyPage(Page::empty_sentinel());

/// Pointer to the shared empty page, for `Heap::direct` slots with no page.
#[inline]
pub const fn empty_page_ptr() -> *mut Page {
    (&raw const EMPTY_PAGE.0).cast_mut()
}

/// The report of a link that decodes outside its page (`mi_block_next`):
/// `EFAULT`, which the default handler aborts on under `secure` and in a
/// debug build.
#[cold]
#[inline(never)]
pub(crate) fn corrupted_free_list() {
    crate::options::error_deferred(EFAULT, "corrupted free list entry\n");
}

/// The report of [`PageLists::collect`] for a `local_free` list longer than
/// its page, and the abort that follows it.
#[cold]
#[inline(never)]
pub(crate) fn corrupted_local_free() -> ! {
    crate::options::error_deferred(
        EFAULT,
        "corrupted free list (possibly due to a double free)\n",
    );
    crate::abort()
}

/// A corrupted link of the delayed list was detected on decode.
///
/// Aborts without a message: formatting one can allocate, re-entering the
/// allocator that just found its own metadata corrupted.
#[cold]
#[inline(never)]
pub(crate) fn corrupt_free_list_abort() -> ! {
    crate::abort()
}

/// `MI_MAX_EXTEND_SIZE`: one extend links at most this many bytes of blocks
/// ("one OS page seems to work well").
const MAX_EXTEND_SIZE: usize = 4 * 1024;

/// `MI_MIN_EXTEND`: the fewest blocks one extend links; `8 * MI_SECURE`
/// under `secure` (MI_SECURE=4).
const MIN_EXTEND: usize = if cfg!(feature = "secure") { 8 * 4 } else { 4 };

/// Extend the free list into never-used capacity (`mi_page_extend_free`).
/// Under `secure` the new blocks are threaded in random order, drawing one
/// value from `random` (`_mi_heap_random_next`).
pub fn page_extend_free_impl(lists: &mut PageLists<'_>, random: impl FnOnce() -> usize) {
    let uncarved = lists.uncarved();
    if uncarved == 0 {
        return;
    }
    let bsize = lists.block_size();
    let max_extend = if bsize >= MAX_EXTEND_SIZE {
        MIN_EXTEND
    } else {
        // `checked_div`: `bsize` is never 0, but a division the
        // compiler cannot prove safe is a panic site (no-unwind-scan).
        MAX_EXTEND_SIZE
            .checked_div(bsize)
            .unwrap_or(MIN_EXTEND)
            .max(MIN_EXTEND)
    };
    let extend = uncarved.min(max_extend);
    if cfg!(feature = "secure") && extend >= MIN_SLICES {
        lists.reborrow().extend_shuffled(extend, random());
    } else {
        let _ = random;
        lists.reborrow().extend_in_order(extend);
    }
}

/// `MI_MIN_SLICES`: a secure extend of fewer blocks stays sequential.
const MIN_SLICES: usize = 2;

/// Out of memory after the collect and the second try
/// (`_mi_malloc_generic`).
#[cold]
#[inline(never)]
fn out_of_memory() {
    crate::options::error_message(ENOMEM, "unable to allocate memory\n");
}

impl Heap {
    /// `_mi_malloc_generic`: the administrative tasks every
    /// [`GENERIC_TICK`] calls, then a page with a free block
    /// ([`Heap::find_page`], once more after a forced collect when there is
    /// none), from which the block is taken (`_mi_page_malloc_zero`).
    ///
    /// `size` includes [`PADDING_SIZE`] and may have wrapped.
    /// `huge_alignment` is 0, or an alignment above `BLOCK_ALIGNMENT_MAX`,
    /// which a huge page of its own serves.
    #[inline(never)]
    pub(crate) fn malloc_generic(
        &mut self,
        rel: Release<'_>,
        size: usize,
        zero: bool,
        huge_alignment: usize,
    ) -> *mut u8 {
        self.malloc_generic_inline(rel, size, zero, huge_alignment)
    }

    /// [`Heap::malloc_generic`] in the frame of its caller: for the
    /// allocation entry, which is out of line itself, as upstream's one
    /// `_mi_malloc_generic` is.
    #[inline(always)]
    pub(crate) fn malloc_generic_inline(
        &mut self,
        mut rel: Release<'_>,
        size: usize,
        zero: bool,
        huge_alignment: usize,
    ) -> *mut u8 {
        #[cfg(debug_assertions)]
        {
            self.stats.generic += 1;
        }
        // The deferred-free hook, the delayed frees from other threads, and
        // an unforced collect every `generic_collect` calls. The hook is
        // only marked due here: `&mut self` is live, and a hook that
        // allocates would re-enter this heap under it. It runs as the
        // token entry ends, once no `&mut Heap` exists
        // (`options::mark_deferred`).
        self.generic_count += 1;
        if self.generic_count >= GENERIC_TICK {
            self.generic_collect_count += self.generic_count;
            self.generic_count = 0;
            if crate::options::deferred_registered() {
                crate::options::mark_deferred();
            }
            self.delayed_free_partial(rel.reborrow());
            let every =
                crate::options::option_get_clamp(crate::options::GENERIC_COLLECT, 1, 1_000_000)
                    as usize;
            if self.generic_collect_count >= every {
                self.generic_collect_count = 0;
                // `mi_heap_collect(heap, false)`.
                self.collect(rel.reborrow(), false);
            }
        }
        let page = match self.find_page(rel.reborrow(), size, huge_alignment) {
            Some(page) => page,
            None => match self.find_page_retry(rel, size, huge_alignment) {
                Some(page) => page,
                None => {
                    out_of_memory();
                    return ptr::null_mut();
                }
            },
        };
        // `find_page` returned a queued page of this heap with a free block,
        // of at least `size` bytes.
        let p = page.malloc_zero(size, zero);
        self.stat_alloc(page.block_size());
        if MI_STAT > 1 {
            self.tstats().stat_requested(size - PADDING_SIZE);
        }
        // A page whose last block this was moves to the full queue.
        if page.reserved() == page.used() {
            self.page_to_full(page);
        }
        p
    }

    /// `mi_find_page`: a page of this heap with a free block of `size`
    /// bytes, padding included: a fresh page of one block above
    /// `MEDIUM_OBJ_SIZE_MAX` or with a `huge_alignment`, else a page of the
    /// size's bin. `None` when out of memory, and for a size above
    /// `MAX_ALLOC_SIZE`, which is reported as `EOVERFLOW`.
    #[inline(always)]
    fn find_page<'r>(
        &mut self,
        rel: Release<'r>,
        size: usize,
        huge_alignment: usize,
    ) -> Option<PageRef<'r>> {
        // The size asked for, also where adding the padding wrapped.
        let req_size = size.wrapping_sub(PADDING_SIZE);
        if req_size > MEDIUM_OBJ_SIZE_MAX - PADDING_SIZE || huge_alignment > 0 {
            return self.find_page_large(rel.into_region(), size, huge_alignment);
        }
        self.find_free_page(rel, size)
    }

    /// The first time out of memory: collect, and try once more
    /// (`mi_heap_collect(heap, true)`).
    #[cold]
    #[inline(never)]
    fn find_page_retry<'r>(
        &mut self,
        mut rel: Release<'r>,
        size: usize,
        huge_alignment: usize,
    ) -> Option<PageRef<'r>> {
        self.collect(rel.reborrow(), true);
        self.find_page(rel, size, huge_alignment)
    }

    /// The arm of [`Heap::find_page`] above `MEDIUM_OBJ_SIZE_MAX`.
    #[inline(never)]
    fn find_page_large<'a>(
        &mut self,
        region: Region<'a>,
        size: usize,
        huge_alignment: usize,
    ) -> Option<PageRef<'a>> {
        if size.wrapping_sub(PADDING_SIZE) > crate::types::MAX_ALLOC_SIZE {
            crate::options::error_message(EOVERFLOW, "allocation request is too large\n");
            return None;
        }
        self.large_huge_page_alloc(region, size, huge_alignment)
    }

    /// `mi_find_free_page`: the first page of the bin of `size` when it has
    /// a free block after a collect, else the search of
    /// [`Heap::page_queue_find_free_ex`]. Under `secure` that first page is
    /// extended instead of collected half the time, for the randomness.
    #[inline(always)]
    fn find_free_page<'r>(&mut self, rel: Release<'r>, size: usize) -> Option<PageRef<'r>> {
        let bin = page_queue::bin(size);
        let found = rel.find(
            #[inline(always)]
            |region| {
                let page = self.front(region, bin)?;
                if MI_SECURE >= 2
                    && page.capacity() < page.reserved()
                    && self.random_next() & 1 == 1
                {
                    self.page_extend_free(page);
                } else {
                    page.lists().collect(false);
                }
                if page.free_is_empty() {
                    return None;
                }
                page.set_retire_expire(0);
                Some(page)
            },
        );
        match found {
            Ok(page) => Some(page),
            Err(rel) => self.page_queue_find_free_ex(rel, bin, true),
        }
    }

    /// `mi_page_queue_find_free_ex`: search the queue of `bin` for a page
    /// with free space, collecting each page on the way and moving the
    /// full ones to the full queue. The search goes on for up to
    /// `MI_MAX_CANDIDATE_SEARCH` pages past the first candidate and prefers
    /// a fuller page that needs no extension. The page found is extended
    /// if it has no free block, and moved to the front of the queue. With
    /// none, the retired pages are aged and a fresh page is taken; when
    /// that fails on the `first_try` the search runs once more, since a
    /// reclaim may have queued a page with free blocks.
    #[inline(never)]
    fn page_queue_find_free_ex<'r>(
        &mut self,
        rel: Release<'r>,
        bin: usize,
        first_try: bool,
    ) -> Option<PageRef<'r>> {
        /// `MI_MAX_CANDIDATE_SEARCH`.
        const MAX_CANDIDATE_SEARCH: usize = 4;
        let found = rel.find(
            #[inline(always)]
            |region| {
                let mut count = 0;
                let mut candidate_count = 0;
                let mut page_candidate: Option<PageRef<'_>> = None;
                let mut page = self.front(region, bin);
                while let Some(p) = page {
                    let next = p.next();
                    count += 1;
                    candidate_count += 1;
                    // Collect the blocks freed by this thread and by others.
                    p.lists().collect(false);
                    let immediate_available = !p.free_is_empty();
                    let expandable = p.capacity() < p.reserved();
                    if !immediate_available && !expandable {
                        // Completely full: out of the way of later searches.
                        self.page_to_full(p);
                    } else {
                        // A candidate. A fuller page is preferred, in the hope that
                        // the less used one empties.
                        match page_candidate {
                            None => {
                                page_candidate = Some(p);
                                candidate_count = 0;
                            }
                            Some(c)
                                if p.used() >= c.used()
                                    && p.reserved() - p.used() > p.reserved() / 8
                                    && !expandable =>
                            {
                                page_candidate = Some(p);
                            }
                            Some(_) => {}
                        }
                        if immediate_available || candidate_count > MAX_CANDIDATE_SEARCH {
                            break;
                        }
                    }
                    page = next;
                }
                self.stat_searched(count);
                // The search stops only at a candidate, so the page found is
                // the candidate.
                let page = page_candidate?;
                if page.free_is_empty() {
                    self.page_extend_free(page);
                }
                self.page_queue_move_to_front(bin, page);
                page.set_retire_expire(0);
                Some(page)
            },
        );
        let mut rel = match found {
            Ok(page) => return Some(page),
            Err(rel) => rel,
        };
        // Perhaps a retired page makes room.
        self.collect_retired(rel.reborrow(), false);
        let fresh = rel.find(|region| self.page_fresh(region, bin));
        match fresh {
            Ok(page) => Some(page),
            Err(rel) if first_try => self.page_queue_find_free_ex(rel, bin, false),
            Err(_) => None,
        }
    }

    /// `mi_page_to_full`: move `page` from the queue of its bin to the full
    /// queue, with its in-full flag set so that the next free of one of its
    /// blocks brings it back (`_mi_page_unfull`), and collect it right away
    /// in case another thread freed a block just before. `page` is a page
    /// of this heap, queued under its bin unless its in-full flag is set.
    fn page_to_full(&mut self, page: PageRef<'_>) {
        if page.in_full() {
            return;
        }
        let bin = page.bin();
        let u = self.take(bin, page);
        self.queue_first_update(bin);
        page.flags().fetch_or(pflags::IN_FULL, Ordering::Relaxed);
        self.pages[BIN_FULL].push_back(u);
        page.lists().collect(false);
    }

    /// `mi_page_extend_free`: extend the free list of `page`, a page of this
    /// heap, into its never-used capacity, if it has any. Without `secure` a
    /// page that has a free block is left as it is.
    fn page_extend_free(&mut self, page: PageRef<'_>) {
        if MI_SECURE < 2 && !page.free_is_empty() {
            return;
        }
        let cap = page.capacity();
        if cap >= page.reserved() {
            return;
        }
        page_extend_free_impl(&mut page.lists(), || self.random_next());
        self.stats.extends += 1;
        self.stat_extended((page.capacity() - cap) as usize * page.block_size());
    }

    /// `mi_page_fresh`: a fresh page for the queue of `bin`.
    fn page_fresh<'a>(&mut self, region: Region<'a>, bin: usize) -> Option<PageRef<'a>> {
        let bsize = self.pages.get(bin)?.block_size;
        self.page_fresh_alloc(region, bin, bsize, false, 0)
    }

    /// `mi_page_fresh_alloc`: a fresh page for `bin`, initialized
    /// (`mi_page_init`, which extends its free list) and pushed on the front
    /// of its queue. It is carved from the thread's free spans (a new
    /// segment if none fits), or, when `huge`, is the page of a Huge segment of
    /// its own, whose one block is the whole page (`page_alignment` as
    /// [`segment::segment_huge_page_alloc`]'s). `None` when out of memory.
    fn page_fresh_alloc<'a>(
        &mut self,
        region: Region<'a>,
        bin: usize,
        bsize: usize,
        huge: bool,
        page_alignment: usize,
    ) -> Option<PageRef<'a>> {
        // `_mi_segment_page_alloc`: a small page is one slice, a medium page
        // `MEDIUM_PAGE_SLICES`, and a large page its block rounded up to a
        // slice, or to a medium page size when it is larger than one.
        let slices = if bsize <= SMALL_OBJ_SIZE_MAX {
            1
        } else if bsize <= MEDIUM_OBJ_SIZE_MAX {
            MEDIUM_PAGE_SLICES
        } else {
            let unit = if bsize > MEDIUM_PAGE_SLICES * SEGMENT_SLICE_SIZE {
                MEDIUM_PAGE_SLICES
            } else {
                1
            };
            bsize.div_ceil(unit * SEGMENT_SLICE_SIZE) * unit
        };
        let (p, fresh) = if huge {
            let p = self.huge_page_from_segment(region, bsize, page_alignment)?;
            (p, p.free_is_zero())
        } else {
            self.segments_page_alloc(region, slices, bsize)?
        };
        // `mi_segment_huge_page_alloc` made the block the whole page.
        let bsize = if huge { p.block_size() } else { bsize };
        let (area, reserved) = if bin == BIN_HUGE {
            // A large or huge page holds one block, at its start, whose
            // size is not a bin's.
            (p.area(), 1)
        } else {
            // `_mi_segment_page_start`: the blocks start at an offset into
            // the first slice that depends on the block size.
            let psize = slices * SEGMENT_SLICE_SIZE;
            let start = segment::page_start_offset(p.area().addr(), bsize, psize);
            // `checked_div`: a block size is never 0, and a division the
            // compiler cannot prove safe is a panic site.
            let reserved = (psize - start).checked_div(bsize).unwrap_or(0) as u32;
            (p.area().wrapping_add(start), reserved)
        };
        // Fresh per-page keys: an attacker who learns one page's encoding
        // cannot steer another.
        let keys = core::array::from_fn(|_| self.random_next());
        // Bump-fresh spans of an eager-committed zero mapping are zero;
        // RECLAIMED spans are recycled memory and are not.
        p.init(bsize, area, reserved, bin as u8, fresh, self.tag, keys);
        // The page names this heap from here; a fresh page has no other
        // right.
        let Some(u) = Unlinked::claim_fresh(p, self) else {
            crate::abort();
        };
        // The initial free list.
        self.page_extend_free(p);
        self.stats.pages_fresh += 1;
        self.tstats().stat_page_alloc(bsize);
        // `mi_page_queue_push`.
        self.queue_at(bin).push_front(u);
        self.mark_queue_live(bin);
        self.queue_first_update(bin);
        Some(p)
    }

    /// `mi_large_huge_page_alloc`: an object above `MEDIUM_OBJ_SIZE_MAX` gets
    /// a fresh page of one block in the `BIN_HUGE` queue: a large page, or,
    /// above `LARGE_OBJ_SIZE_MAX` or with a `page_alignment`, the page of a
    /// Huge segment. `None` when out of memory.
    fn large_huge_page_alloc<'a>(
        &mut self,
        region: Region<'a>,
        size: usize,
        page_alignment: usize,
    ) -> Option<PageRef<'a>> {
        let bsize = crate::os::os_good_alloc_size(size);
        let huge = page_alignment > 0 || bsize > LARGE_OBJ_SIZE_MAX;
        let p = self.page_fresh_alloc(region, BIN_HUGE, bsize, huge, page_alignment)?;
        self.tstats()
            .stat_malloc_huge(p.block_size() - PADDING_SIZE);
        if huge {
            self.stats.huge_allocs += 1;
        } else {
            self.stats.large_allocs += 1;
        }
        Some(p)
    }

    /// `_mi_heap_delayed_free_all`.
    pub fn delayed_free_all(&mut self, mut rel: Release<'_>) {
        while !self.delayed_free_partial(rel.reborrow()) {
            core::hint::spin_loop();
        }
    }

    /// `_mi_heap_delayed_free_partial`: free the blocks other threads put on
    /// this heap's delayed list. False when some were left because another
    /// thread had not yet reset their page's `DelayedFreeing`.
    pub(crate) fn delayed_free_partial(&mut self, rel: Release<'_>) -> bool {
        // SAFETY: `delayed` is this heap's own list (in its box, or the
        // immortal empty one), on which other threads publish only dead
        // blocks of pages whose `xheap` names it: pages of this heap; the
        // `&mut Heap` is the owner's (`Owner::heap`).
        unsafe { self.delayed_free_from(rel, self.delayed) }
    }

    /// Take in `pg`, an abandoned page (`mi_segment_reclaim`'s page loop
    /// and `_mi_page_reclaim`): it names this heap, takes delayed frees
    /// again (overriding `NeverDelayedFree`), and is queued in the queue of
    /// its bin unless it turns out to be empty, when the right to it is
    /// returned, to clear it. Aborts unless `pg` is an abandoned page
    /// ([`Unlinked::claim`]).
    pub(crate) fn page_reclaim(&mut self, pg: PageRef<'_>) -> Result<(), Unlinked> {
        let Some(u) = Unlinked::claim(pg, self) else {
            crate::abort();
        };
        pg.lists().collect(false);
        if pg.lists().all_free() {
            return Err(u);
        }
        let bin = pg.bin();
        self.queue_at(bin).push_front(u);
        self.mark_queue_live(bin);
        self.queue_first_update(bin);
        Ok(())
    }

    /// `_mi_page_retire`'s keep arm: `pg`, the empty sole page of its bin,
    /// stays queued for `RETIRE_CYCLES` fresh-page trips (a quarter of that
    /// above `SMALL_OBJ_SIZE_MAX`), and its bin joins the retired range
    /// [`collect_retired`](Self::collect_retired) walks. `pg` is a queued,
    /// empty binned page of this heap, alone in its queue.
    fn retire_keep(&mut self, pg: PageRef<'_>) {
        /// `MI_RETIRE_CYCLES`.
        const RETIRE_CYCLES: u8 = 16;
        if MI_STAT > 0 {
            crate::stats::main().pages_retire.increase(1);
        }
        pg.set_retire_expire(if pg.block_size() <= crate::types::SMALL_OBJ_SIZE_MAX {
            RETIRE_CYCLES
        } else {
            RETIRE_CYCLES / 4
        });
        let bin = pg.bin();
        self.page_retired_min = self.page_retired_min.min(bin);
        self.page_retired_max = self.page_retired_max.max(bin);
    }

    /// `_mi_heap_collect_retired`: age each kept empty page in the retired
    /// range and retire it when its count runs out, or now under `force`.
    /// A kept page that has blocks again is no longer kept.
    pub fn collect_retired(&mut self, mut rel: Release<'_>, force: bool) {
        let mut min = BIN_FULL;
        let mut max = 0;
        let hi = self.page_retired_max.min(BIN_HUGE - 1);
        for bin in self.page_retired_min..=hi {
            let Some(p) = self.front(rel.region(), bin) else {
                continue;
            };
            if p.retire_expire() == 0 {
                continue;
            }
            if !p.lists().all_free() {
                p.set_retire_expire(0);
                continue;
            }
            let expire = p.retire_expire() - 1;
            p.set_retire_expire(expire);
            if force || expire == 0 {
                p.set_retire_expire(0);
                let u = self.unlink(p);
                let _ = self.retire_span(rel.reborrow(), u); // terminal: `u` is consumed
            } else {
                min = min.min(bin);
                max = max.max(bin);
            }
        }
        self.page_retired_min = min;
        self.page_retired_max = max;
    }

    /// `_mi_page_retire`: an empty page that is the only one of its bin is
    /// kept for a while ([`Heap::retire_keep`]); any other, and every page
    /// of the huge and full queues, is taken out of its queue, and its
    /// right returned for the caller to free it ([`Heap::retire_span`])
    /// once its region is over. `pg` is a queued page of this heap with no
    /// live block.
    pub(crate) fn page_retire(&mut self, pg: PageRef<'_>) -> Option<Unlinked> {
        // `mi_page_set_has_aligned(page, false)`: a kept page holds no
        // aligned block, so its frees take the plain path again. No other
        // thread reads the flag now: a cross-thread free reads it before its
        // block is published, and the page counts that block until collected.
        if pg.flags().load(Ordering::Relaxed) & pflags::HAS_ALIGNED != 0 {
            pg.flags()
                .fetch_and(!pflags::HAS_ALIGNED, Ordering::Relaxed);
        }
        if self.page_retire_kept(pg) {
            None
        } else {
            Some(self.unlink(pg))
        }
    }

    /// The keeping half of [`Heap::page_retire`]: keeps `pg` and returns
    /// `true` when it is the only page of its bin, else changes nothing.
    /// It reports nothing, so the free path calls it with no token and
    /// takes one only for [`Heap::page_free`].
    #[inline]
    pub(crate) fn page_retire_kept(&mut self, pg: PageRef<'_>) -> bool {
        let bin = pg.bin();
        // `!mi_page_queue_is_special(pq)`; a binned block is at most
        // `MI_MAX_RETIRE_SIZE`.
        if !pg.in_full() && bin < BIN_HUGE {
            let q = self.queue_at(bin);
            if q.first() == pg.as_ptr() && q.last() == pg.as_ptr() {
                self.retire_keep(pg);
                return true;
            }
        }
        false
    }

    /// `_mi_page_free`: take the page out of its queue ([`Heap::unlink`])
    /// and return its span to the segment, which is released when that was
    /// its last page ([`Heap::retire_span`]).
    pub(crate) fn page_free(&mut self, rel: Release<'_>, pg: PageRef<'_>) {
        let u = self.unlink(pg);
        let _ = self.retire_span(rel, u); // terminal: `u` is consumed
    }

    /// `_mi_segment_page_free`: return the span of `u`, a page of this
    /// thread with no live block, to its segment (`segment::segment_page_free`).
    /// The segment is released when it empties, and abandoned when the
    /// pages left in it are all abandoned; `false` then.
    pub(crate) fn retire_span(&mut self, rel: Release<'_>, u: Unlinked) -> bool {
        let pg = u.get();
        let bsize = pg.block_size();
        self.tstats()
            .stat_page_free(bsize, pg.capacity() as usize * bsize);
        self.stats.pages_retired += 1;
        // The purges are taken in each arm (`segment_abandoned` takes its
        // own), which keeps the outcome out of a register.
        match segment::segment_page_free(rel, u, self.segs()) {
            segment::Retired::Live => {
                self.take_purges();
                true
            }
            segment::Retired::Freed => {
                self.take_purges();
                self.stats.segments_freed += 1;
                self.stat_segment_free();
                false
            }
            segment::Retired::Abandoned(held) => {
                self.segment_abandoned(held);
                false
            }
        }
    }
}

#[cfg(test)]
mod encode_tests {
    use super::*;

    /// `mi_ptr_decode` inverts `mi_ptr_encode` for every key pair, and the
    /// end of a list is stored as `null`, never as 0.
    #[test]
    fn decode_inverts_encode() {
        let null = 0x7f00_1234_0000_u64 as usize;
        let mut x = 0x9e37_79b9_7f4a_7c15_u64 as usize;
        for _ in 0..1000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let keys = [x, x.rotate_left(29) ^ 0x5555];
            let p = x.rotate_left(11) & !7;
            if p != null {
                assert_eq!(ptr_decode(null, ptr_encode(null, p, keys), keys), p);
            }
            assert_eq!(ptr_decode(null, ptr_encode(null, 0, keys), keys), 0);
            assert_eq!(ptr_encode(null, 0, keys), ptr_encode(null, null, keys));
        }
    }

    /// The form is upstream's `rotl(p ^ k1, k0) + k0`.
    #[test]
    fn encode_is_upstreams_form() {
        let keys = [
            0x1234_5678_9abc_def1_u64 as usize,
            0x0fed_cba9_8765_4321_u64 as usize,
        ];
        let p = 0x7f12_3456_7890_u64 as usize;
        let want = (p ^ keys[1])
            .rotate_left((keys[0] % usize::BITS as usize) as u32)
            .wrapping_add(keys[0]);
        assert_eq!(ptr_encode(0, p, keys), want);
    }
}

#[cfg(test)]
mod odd_inverse_tests {
    use super::*;
    use crate::page_queue::bin_size;

    /// `(delta >> k) * inv(odd)` must equal `delta / block_size` for every bin
    /// size and every block position in a 64 KiB page.
    #[test]
    fn index_matches_real_division_for_every_bin() {
        for bin in 1..=40usize {
            let bs = bin_size(bin);
            if bs == 0 {
                continue;
            }
            let k = bs.trailing_zeros();
            let odd = bs >> k;
            let inv = odd_mod_inverse(odd);
            let blocks = (64 * 1024 / bs).min(4096);
            for idx in 0..blocks {
                let delta = idx * bs;
                let got = (delta >> k).wrapping_mul(inv);
                assert_eq!(
                    got, idx,
                    "bin {bin} (block_size {bs}): delta {delta} gave index {got}, want {idx}"
                );
            }
        }
    }
}
