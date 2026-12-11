//! An error found where the thread holds no token but a view of a page's or
//! a heap's fields: the malloc fast path's pop of a corrupted link, a
//! free's padding check, a free into a flagged page under the owning
//! `&mut Heap`. A registered error hook that allocates in the same size
//! class re-enters that page or heap; it runs when the view is gone
//! (`options::error_deferred`, `options::under_token`). Under Miri, Stacked
//! and Tree Borrows check that no outer view is used after the hook's.
//!
//! Own test binary: the hook is process-global. One test, so the scenarios
//! run in order on one thread.

use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};

use rs_alloc::testing::types::{MI_ENCODE_FREELIST, MI_PADDING};
use rs_alloc::testing::{alloc, alloc_aligned, free, heap, init, options};

static CALLS: AtomicUsize = AtomicUsize::new(0);
/// The size the hook allocates: the class of the scenario that reported.
static HOOK_SIZE: AtomicUsize = AtomicUsize::new(32);
/// The alignment it allocates at, 0 for none.
static HOOK_ALIGN: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn allocating_hook(_err: i32, _arg: *mut c_void) {
    CALLS.fetch_add(1, Ordering::Relaxed);
    let size = HOOK_SIZE.load(Ordering::Relaxed);
    let align = HOOK_ALIGN.load(Ordering::Relaxed);
    let p = if align == 0 {
        alloc::malloc(size)
    } else {
        alloc_aligned::malloc_aligned(size, align)
    };
    assert!(!p.is_null());
    let q = alloc::malloc(32);
    assert!(!q.is_null());
    // SAFETY: live blocks of this thread, freed once.
    unsafe {
        p.write(1);
        free::free(q);
        free::free(p);
    }
}

/// An entry that takes the thread's token, and so calls the hook with the
/// errors kept for it.
fn token_entry() {
    // SAFETY: the thread's live default heap.
    let th = unsafe { alloc::heap_of(init::heap_get_default()) };
    heap::heap_collect(th, false);
}

/// Write over the padding right after the usable bytes of `p`: the first
/// fill bytes or the canary, which the block's free checks.
///
/// # Safety
/// `p` is a live block of this allocator, built with padding.
unsafe fn overflow(p: *mut u8) {
    // SAFETY: the padding (at least a word) follows the usable bytes inside
    // the block, which is the allocator's mapped memory.
    unsafe {
        let n = free::usable_size(p);
        core::ptr::write_bytes(p.add(n), 0x41, 8);
    }
}

/// The malloc fast path pops `y`, whose link decodes outside its page.
fn corrupted_link_on_the_fast_path() {
    // A small size with its padding, which the fast path serves (at most
    // 128 words: 512 bytes on 32-bit).
    const SZ: usize = 256;
    HOOK_SIZE.store(SZ, Ordering::Relaxed);
    HOOK_ALIGN.store(0, Ordering::Relaxed);
    let (x, y, z) = (alloc::malloc(SZ), alloc::malloc(SZ), alloc::malloc(SZ));
    assert!(!x.is_null() && !y.is_null() && !z.is_null());
    // SAFETY: live blocks, freed once: `local_free` is x -> y -> z.
    unsafe {
        free::free(z);
        free::free(y);
        free::free(x);
        // The blunt attack of `tests/corruption.rs`: overflow filler over
        // the link, on freed but mapped memory. It decodes outside the page.
        y.cast::<usize>().write(0x4141_4141_4141_4140_u64 as usize);
    }
    // Drain `free` until the collected `local_free` serves `x` (under the
    // token, from the generic path), then pop `y` on the fast path.
    let mut held = Vec::new();
    loop {
        let p = alloc::malloc(SZ);
        assert!(!p.is_null());
        held.push(p);
        if p == x {
            break;
        }
        assert!(held.len() < 4096, "x never came back");
    }
    let before = CALLS.load(Ordering::Relaxed);
    let p = alloc::malloc(SZ);
    assert_eq!(p, y, "the fast path pops y");
    held.push(p);
    assert_eq!(CALLS.load(Ordering::Relaxed), before, "deferred");
    token_entry();
    assert_eq!(
        CALLS.load(Ordering::Relaxed),
        before + 1,
        "called at the token's end"
    );
    for p in held {
        // SAFETY: live blocks, freed once.
        unsafe { free::free(p) };
    }
}

/// A local free's padding check, on the fast path.
fn overflow_on_the_free_fast_path() {
    const SZ: usize = 40;
    HOOK_SIZE.store(SZ, Ordering::Relaxed);
    HOOK_ALIGN.store(0, Ordering::Relaxed);
    let keep = alloc::malloc(SZ);
    let p = alloc::malloc(SZ);
    assert!(!keep.is_null() && !p.is_null());
    let before = CALLS.load(Ordering::Relaxed);
    // SAFETY: a live padded block, overflowed into its padding, freed once.
    unsafe {
        overflow(p);
        free::free(p);
    }
    assert_eq!(CALLS.load(Ordering::Relaxed), before, "deferred");
    token_entry();
    assert_eq!(
        CALLS.load(Ordering::Relaxed),
        before + 1,
        "called at the token's end"
    );
    // SAFETY: live block, freed once.
    unsafe { free::free(keep) };
}

/// A free into a page with aligned blocks goes through the owning heap's
/// `&mut Heap` (`free_local_owned`), under the token.
fn overflow_under_the_owning_heap() {
    const SZ: usize = 40;
    const ALIGN: usize = 4096;
    HOOK_SIZE.store(SZ, Ordering::Relaxed);
    HOOK_ALIGN.store(ALIGN, Ordering::Relaxed);
    // `p + 1` aligned: `p` is odd, so never a block's start, and its page
    // is flagged as holding aligned blocks.
    let keep = alloc_aligned::malloc_aligned_at(SZ, ALIGN, 1);
    let p = alloc_aligned::malloc_aligned_at(SZ, ALIGN, 1);
    assert!(!keep.is_null() && !p.is_null());
    let before = CALLS.load(Ordering::Relaxed);
    // SAFETY: a live padded block, overflowed into its padding, freed once.
    unsafe {
        overflow(p);
        free::free(p);
    }
    assert_eq!(
        CALLS.load(Ordering::Relaxed),
        before + 1,
        "called as the free ends"
    );
    // SAFETY: live block, freed once.
    unsafe { free::free(keep) };
}

#[test]
fn error_hook_that_allocates_under_a_view() {
    if !MI_PADDING || !MI_ENCODE_FREELIST {
        return;
    }
    // SAFETY: the hook is a plain function with no context.
    unsafe { options::register_error(Some(allocating_hook), core::ptr::null_mut()) };
    // Warm the default heap.
    let warm = alloc::malloc(32);
    corrupted_link_on_the_fast_path();
    overflow_on_the_free_fast_path();
    overflow_under_the_owning_heap();
    // SAFETY: a live block, freed once; no hook is registered afterwards.
    unsafe {
        free::free(warm);
        options::register_error(None, core::ptr::null_mut());
    }
}
