//! A hook that the allocator calls while a thread's token is live, and that
//! allocates and frees on that thread, re-enters the heap that reported
//! (as upstream's does). Under Miri this checks that no `&mut Heap` of the
//! outer entry is used again after the hook's entry made its own.
//!
//! Own test binary: the hook is process-global.

use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};

use rs_alloc::testing::types::MAX_ALLOC_SIZE;
use rs_alloc::testing::{alloc, free, init, options};

static CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn allocating_hook(_err: i32, _arg: *mut c_void) {
    CALLS.fetch_add(1, Ordering::Relaxed);
    let p = alloc::malloc(32);
    assert!(!p.is_null());
    let q = alloc::malloc(5000);
    assert!(!q.is_null());
    // SAFETY: live blocks of this thread, freed once.
    unsafe {
        p.write(1);
        free::free(q);
        free::free(p);
    }
}

#[test]
fn error_hook_that_allocates_under_a_token() {
    // SAFETY: the hook is a plain function with no context.
    unsafe { options::register_error(Some(allocating_hook), core::ptr::null_mut()) };
    // Warm the default heap, so the hook's allocations hit live pages.
    let warm = alloc::malloc(32);
    // Through the default heap: `find_page` reports EOVERFLOW under the
    // token.
    let before = CALLS.load(Ordering::Relaxed);
    assert!(alloc::malloc(MAX_ALLOC_SIZE + 1).is_null());
    let hb = init::heap_get_default();
    // SAFETY: the thread's live default heap.
    assert!(unsafe { alloc::heap_malloc(alloc::heap_of(hb), MAX_ALLOC_SIZE + 1) }.is_null());
    // Through a heap that is not the default one: the hook enters the
    // default heap while the reporting heap is borrowed.
    let other = init::create_heap(0, false, 0);
    assert!(!other.is_null());
    // SAFETY: this thread's live heap until `heap_delete`.
    unsafe {
        let p = alloc::heap_malloc(alloc::heap_of(other), 64);
        assert!(!p.is_null());
        assert!(alloc::heap_malloc(alloc::heap_of(other), MAX_ALLOC_SIZE + 1).is_null());
        // The heap still works after the hook ran inside its entry.
        let q = alloc::heap_malloc(alloc::heap_of(other), 64);
        assert!(!q.is_null());
        free::free(q);
        free::free(p);
        init::heap_delete(other);
    }
    assert!(CALLS.load(Ordering::Relaxed) >= before + 3);
    // The default heap still works too.
    let p = alloc::malloc(32);
    assert!(!p.is_null());
    // SAFETY: live blocks, freed once; no hook is registered afterwards.
    unsafe {
        free::free(p);
        free::free(warm);
        options::register_error(None, core::ptr::null_mut());
    }
}
