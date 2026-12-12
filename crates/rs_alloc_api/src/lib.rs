//! Safe Rust-native surface of rs_alloc.
//!
//! [`RsAlloc`] is a real [`core::alloc::GlobalAlloc`]:
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: rs_alloc_api::RsAlloc = rs_alloc_api::RsAlloc;
//! ```
//!
//! [`Heap`] is a first-class heap. With the `allocator-api` feature (Rust
//! 1.100 and later) both it and [`RsAlloc`] implement
//! [`core::alloc::Allocator`], so `Vec::new_in(&heap)` and
//! `Box::new_in(x, RsAlloc)` work; the `allocator` module's docs go through
//! the trait's contract clause by clause. This crate stays a thin veneer over
//! the same internals as the C ABI — no separate code path, so corpus numbers
//! speak for Rust users too.

#![cfg_attr(not(test), no_std)]
#![deny(missing_docs)]

use core::alloc::{GlobalAlloc, Layout};

use rs_alloc::api::LiveBlock;

pub use rs_alloc::{MI_COMPAT_VERSION, VERSION, version};

// The one module above the crate's `rust-version`, which is why it is a
// feature. Telling clippy its real floor keeps `incompatible_msrv` checking
// the rest of the crate against 1.88, and this module against 1.100.
#[cfg(feature = "allocator-api")]
#[clippy::msrv = "1.100"]
mod allocator;

/// The global allocator handle (zero-sized).
///
/// It holds no state: every `RsAlloc` is the same allocator, so copying
/// one, or making another, gives a handle that frees what any other
/// allocated.
#[derive(Clone, Copy, Debug, Default)]
pub struct RsAlloc;

/// One machine word: every block the allocator hands out is aligned this far.
const WORD: usize = core::mem::size_of::<usize>();

/// The alignment the size classes already give every block of MORE than one
/// word: `page_queue::bin` rounds word counts up to even ones (upstream's
/// `MI_ALIGN2W`), and every page area starts on a slice boundary, so a block
/// of two words or more sits on a two-word boundary — 16 bytes on a 64-bit
/// target, `MAX_ALIGN_SIZE`. Only the one-word class is not, which is why a
/// request aligned between one and two words is raised to two words.
///
/// This is the alignment hashbrown asks for on every table (its SSE2 control
/// group is 16 bytes); without the raise, a Rust `HashMap` would go through
/// the aligned path on every allocation and through allocate-copy-free on
/// every realloc.
const NATURAL_ALIGN: usize = 2 * WORD;

/// A first-class heap: `Drop` runs `mi_heap_delete` semantics
/// (blocks migrate to the main heap and stay valid) unless built
/// with [`Heap::new_destroyable`], where `Drop` releases every block at once.
/// The destroyable form inherits C's contract for the raw methods below:
/// callers must not touch its blocks after drop. With the `allocator-api`
/// feature that is unrepresentable in safe code: a collection made with
/// `Vec::new_in(&heap)` borrows the heap and cannot outlive it.
///
/// A `Heap` is bound to the thread that made it (neither `Send` nor
/// `Sync`): it holds that thread's theap of its heap, so a call pays no
/// lookup of the thread's theaps. On musl, a `Heap` in a `thread_local!`
/// can outlive allocator teardown. Teardown abandons the heap's live
/// blocks, which remain valid, and keeps the handle's theap: the handle
/// allocates again and releases the theap on drop.
pub struct Heap {
    h: rs_alloc::api::HeapHandle,
}

impl Heap {
    /// New heap; dropped ⇒ blocks migrate to the main heap.
    ///
    /// # Panics
    /// When the OS refuses the heap's backing mapping (memory exhaustion) —
    /// a defined panic, matching std's convention for infallible
    /// constructors, rather than a null pointer carried into later use.
    pub fn new() -> Heap {
        Self::make(false)
    }

    /// New heap; dropped ⇒ every allocation is released wholesale
    /// (arena-style teardown).
    ///
    /// # Panics
    /// As [`Heap::new`], on memory exhaustion.
    pub fn new_destroyable() -> Heap {
        Self::make(true)
    }

    fn make(destroy_on_drop: bool) -> Heap {
        let h = rs_alloc::api::HeapHandle::new(destroy_on_drop);
        Heap {
            h: h.expect("rs_alloc: heap creation failed (OOM)"),
        }
    }

    /// Allocate `layout`, borrowing the heap (so the block cannot outlive it).
    ///
    /// `#[inline]`, like the `GlobalAlloc` methods below and for their reason:
    /// the fast path is a pop from the heap's direct table, and it belongs in
    /// the caller. Out of line through `heap_malloc` it costs 28 instructions
    /// and a call on every allocation, against the global handle's inline
    /// pop: a `Vec` in a heap measured 6.6 % behind one on the global
    /// allocator.
    #[inline]
    pub fn alloc(&self, layout: core::alloc::Layout) -> Option<core::ptr::NonNull<u8>> {
        // The three tiers are `GlobalAlloc::alloc`'s. They are stated in
        // words, not as `<= 8`: on a 32-bit target a one-word block is four
        // bytes and only four-aligned, so `<= 8` would hand an eight-aligned
        // layout of four bytes or fewer a block that can sit on an odd
        // word. Up to `NATURAL_ALIGN` the size classes carry the alignment
        // once the request is two words long.
        let p = if layout.align() <= WORD {
            self.h.malloc(layout.size())
        } else if layout.align() <= NATURAL_ALIGN {
            self.h.malloc(layout.size().max(NATURAL_ALIGN))
        } else {
            self.h.malloc_aligned(layout.size(), layout.align())
        };
        core::ptr::NonNull::new(p)
    }

    /// Zeroed variant of [`alloc`](Self::alloc).
    #[inline]
    pub fn alloc_zeroed(&self, layout: core::alloc::Layout) -> Option<core::ptr::NonNull<u8>> {
        let p = if layout.align() <= WORD {
            self.h.zalloc(layout.size())
        } else if layout.align() <= NATURAL_ALIGN {
            self.h.zalloc(layout.size().max(NATURAL_ALIGN))
        } else {
            self.h.zalloc_aligned(layout.size(), layout.align())
        };
        core::ptr::NonNull::new(p)
    }

    /// Free a block previously allocated from this heap.
    ///
    /// # Safety
    /// `p` came from this heap's alloc methods and is freed exactly once.
    #[inline]
    pub unsafe fn dealloc(&self, p: core::ptr::NonNull<u8>) {
        // SAFETY: forwarded contract; a block is freed by its page's owner,
        // whichever heap of this thread it came from.
        unsafe { rs_alloc::api::free(p.as_ptr()) }
    }

    /// Whether `p` points into memory this heap owns.
    ///
    /// Walks the pages this handle's theap holds and tests whether the
    /// address lies in the blocks of one. Any address may be queried,
    /// including an interior or stale address. The result does not
    /// establish that a block is live, and pages a thread teardown
    /// abandoned are not looked at.
    pub fn contains(&self, p: core::ptr::NonNull<u8>) -> bool {
        self.h.contains(p.as_ptr())
    }

    /// Drain cross-thread frees and retire empty pages.
    pub fn collect(&self) {
        self.h.collect(true);
    }
}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

/// `GlobalAlloc::alloc` and `alloc_zeroed`: the size classes carry an
/// alignment up to [`NATURAL_ALIGN`] once a request above one word is two
/// words long (see there); above it only the aligned path can make the block.
#[inline(always)]
fn alloc_tiered(layout: Layout, zero: bool) -> *mut u8 {
    let (size, align) = (layout.size(), layout.align());
    match (align <= WORD, align <= NATURAL_ALIGN, zero) {
        (true, _, false) => rs_alloc::api::malloc(size),
        (true, _, true) => rs_alloc::api::zalloc(size),
        (false, true, false) => rs_alloc::api::malloc(size.max(NATURAL_ALIGN)),
        (false, true, true) => rs_alloc::api::zalloc(size.max(NATURAL_ALIGN)),
        (false, false, false) => rs_alloc::api::malloc_aligned(size, align),
        (false, false, true) => rs_alloc::api::zalloc_aligned(size, align),
    }
}

/// `GlobalAlloc::realloc` of a block made at `align`, which it keeps. The
/// block is taken in each arm, after the alignment test, as the raw entry
/// takes it: taken first, its page lookup precedes the test.
#[inline(always)]
fn realloc_tiered(b: impl FnOnce() -> Option<LiveBlock>, align: usize, new_size: usize) -> *mut u8 {
    if align <= WORD {
        rs_alloc::api::realloc_live(b(), new_size)
    } else if align <= NATURAL_ALIGN {
        // Up to `NATURAL_ALIGN` the size classes carry the alignment: a
        // block that stays keeps its address, and a move lands in a class of
        // at least two words.
        rs_alloc::api::realloc_live(b(), new_size.max(NATURAL_ALIGN))
    } else {
        rs_alloc::api::realloc_aligned(b(), new_size, align)
    }
}

// SAFETY: GlobalAlloc contract — Layout-described allocation/free delegated to
// the rs_alloc core, which returns blocks satisfying the layout's size and
// alignment (natural bins up to `NATURAL_ALIGN`; the aligned path above it)
// and accepts any such block back in `free` regardless of which thread frees
// it (per-thread theaps, no lock — `free` routes by the page's owner and
// hands cross-thread blocks to the loom-modeled remote protocol).
unsafe impl GlobalAlloc for RsAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        alloc_tiered(layout, false)
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        // SAFETY: GlobalAlloc contract — ptr came from `alloc` and is freed
        // once.
        unsafe { rs_alloc::api::free(ptr) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        alloc_tiered(layout, true)
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: GlobalAlloc contract — `ptr` is a live block made with
        // `layout`, handed over: invalidated on a move, left alone on failure.
        realloc_tiered(
            || unsafe { LiveBlock::from_raw(ptr) },
            layout.align(),
            new_size,
        )
    }
}
