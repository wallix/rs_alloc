//! The output hook and a block visitor that allocate on the thread that
//! runs them. Neither may run while a borrow of the heap they re-enter is
//! live: the output hook is called when the owner token's entry ends, the
//! visitor between borrows of the heap it walks. Under Miri this checks
//! that no `&mut Heap` of the outer entry is used again after the inner one
//! made its own; natively, an entry under a live token is a debug
//! assertion.
//!
//! Own test binary: the hook and the options are process-global.

use core::ffi::{CStr, c_char, c_void};
use core::sync::atomic::{AtomicUsize, Ordering};

use rs_alloc::testing::heap::Heap;
use rs_alloc::testing::types::MAX_ALLOC_SIZE;
use rs_alloc::testing::{alloc, free, init, options};

static CALLS: AtomicUsize = AtomicUsize::new(0);
static SAW_ERROR: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn allocating_output(msg: *const c_char, _arg: *mut c_void) {
    CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the hook is given a NUL-terminated line.
    let msg = unsafe { CStr::from_ptr(msg) }.to_bytes();
    if msg.windows(5).any(|w| w == b"error") {
        SAW_ERROR.fetch_add(1, Ordering::Relaxed);
    }
    let p = alloc::malloc(48);
    assert!(!p.is_null());
    // SAFETY: a live block of this thread, freed once.
    unsafe {
        p.write(1);
        free::free(p);
    }
}

#[test]
fn output_hook_that_allocates_under_a_token() {
    const SHOW_ERRORS: usize = 0;
    let shown = options::option_get(SHOW_ERRORS);
    options::option_set(SHOW_ERRORS, 1);
    // SAFETY: the hook is a plain function with no context.
    unsafe { options::register_output(Some(allocating_output), core::ptr::null_mut()) };
    let warm = alloc::malloc(32);
    // `find_page` reports EOVERFLOW under the token, and prints it.
    assert!(alloc::malloc(MAX_ALLOC_SIZE + 1).is_null());
    let other = init::create_heap(0, false, 0);
    assert!(!other.is_null());
    // SAFETY: this thread's live heap until `heap_delete`; live blocks,
    // freed once; no hook is registered afterwards.
    unsafe {
        let p = alloc::heap_malloc(alloc::heap_of(other), 64);
        assert!(!p.is_null());
        assert!(alloc::heap_malloc(alloc::heap_of(other), MAX_ALLOC_SIZE + 1).is_null());
        let q = alloc::heap_malloc(alloc::heap_of(other), 64);
        assert!(!q.is_null());
        free::free(q);
        free::free(p);
        init::heap_delete(other);
        options::register_output(None, core::ptr::null_mut());
        free::free(warm);
    }
    options::option_set(SHOW_ERRORS, shown);
    assert!(CALLS.load(Ordering::Relaxed) >= 2);
    assert!(
        SAW_ERROR.load(Ordering::Relaxed) >= 2,
        "an error line was lost"
    );
}

#[test]
fn visitor_that_allocates_in_the_heap_it_walks() {
    let h = init::create_heap(0, false, 0);
    assert!(!h.is_null());
    // SAFETY: this thread's live heap until `heap_delete`; its blocks are
    // live until freed, once each.
    unsafe {
        let blocks: Vec<*mut u8> = (0..8)
            .map(|i| alloc::heap_malloc(alloc::heap_of(h), 16 + 16 * i))
            .collect();
        assert!(blocks.iter().all(|p| !p.is_null()));
        let mut extra = Vec::new();
        let heap = core::ptr::NonNull::new((*h).heap_ptr()).unwrap();
        let ok = Heap::visit_blocks(heap, true, &mut |_area, block, _size| {
            if !block.is_null() && extra.len() < 4 {
                let p = alloc::heap_malloc(alloc::heap_of(h), 24);
                assert!(!p.is_null());
                extra.push(p);
            }
            true
        });
        assert!(ok);
        for p in blocks.into_iter().chain(extra) {
            free::free(p);
        }
        init::heap_delete(h);
    }
}
