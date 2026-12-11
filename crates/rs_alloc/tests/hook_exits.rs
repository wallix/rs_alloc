//! Where a hook runs, the operation around it uses no state that the hook
//! can revoke:
//!
//! - an output hook that allocates is not called under the view of a
//!   fast-path pop that reports (`options::error_deferred`);
//! - an error hook that ends the thread (`mi_thread_done`) runs once a
//!   heap deletion has freed its box (`options::hold_hooks`).
//!
//! Under Miri, Stacked and Tree Borrows. Own test binary: the hooks are
//! process-global, and the scenarios run one at a time.

use core::ffi::{c_char, c_void};
use core::sync::atomic::{AtomicUsize, Ordering};

use rs_alloc::testing::types::{MI_ENCODE_FREELIST, MI_PADDING};
use rs_alloc::testing::{alloc, free, heap, init, options};

static OUT_CALLS: AtomicUsize = AtomicUsize::new(0);
static ERR_CALLS: AtomicUsize = AtomicUsize::new(0);
static ERR_SEEN: AtomicUsize = AtomicUsize::new(0);

/// The size class of the fast-path pop that reports.
const SZ: usize = 256;

unsafe extern "C" fn allocating_output(_msg: *const c_char, _arg: *mut c_void) {
    OUT_CALLS.fetch_add(1, Ordering::Relaxed);
    let p = alloc::malloc(SZ);
    assert!(!p.is_null());
    // SAFETY: a live block of this thread, freed once.
    unsafe {
        p.write(1);
        free::free(p);
    }
}

/// Without an error hook the default handler aborts on corrupted metadata
/// in the builds that check it.
unsafe extern "C" fn counting_error(_err: i32, _arg: *mut c_void) {
    ERR_SEEN.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn ending_error(_err: i32, _arg: *mut c_void) {
    ERR_CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the hook holds no handle. Its caller is the allocator, which
    // must hold none either: the property under test.
    unsafe { init::thread_done() };
}

/// An entry that takes the thread's token, and so ends with the hooks'
/// pending calls.
fn token_entry() {
    // SAFETY: the thread's live default heap.
    let th = unsafe { alloc::heap_of(init::heap_get_default()) };
    heap::heap_collect(th, false);
}

/// The malloc fast path pops a block whose link decodes outside its page:
/// the report's line goes to the output hook, which allocates in the same
/// class, when the pop's view of the page is gone.
fn output_hook_under_a_pop() {
    // SAFETY: the hooks are plain functions with no context.
    unsafe {
        options::register_output(Some(allocating_output), core::ptr::null_mut());
        options::register_error(Some(counting_error), core::ptr::null_mut());
    }
    options::option_set(0, 1); // show_errors
    let (x, y, z) = (alloc::malloc(SZ), alloc::malloc(SZ), alloc::malloc(SZ));
    assert!(!x.is_null() && !y.is_null() && !z.is_null());
    // SAFETY: live blocks, freed once: `local_free` is x -> y -> z. The
    // link of `y` is overwritten on freed but mapped memory.
    unsafe {
        free::free(z);
        free::free(y);
        free::free(x);
        y.cast::<usize>().write(0x4141_4141_4141_4140_u64 as usize);
    }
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
    let before = OUT_CALLS.load(Ordering::Relaxed);
    let p = alloc::malloc(SZ);
    assert_eq!(p, y, "the fast path pops y");
    held.push(p);
    assert_eq!(OUT_CALLS.load(Ordering::Relaxed), before, "deferred");
    token_entry();
    assert_eq!(
        OUT_CALLS.load(Ordering::Relaxed),
        before + 1,
        "written at the token's end"
    );
    for p in held {
        // SAFETY: live blocks, freed once.
        unsafe { free::free(p) };
    }
    assert_eq!(ERR_SEEN.load(Ordering::Relaxed), 1);
    options::option_set(0, 0);
    // SAFETY: unregisters.
    unsafe {
        options::register_output(None, core::ptr::null_mut());
        options::register_error(None, core::ptr::null_mut());
    }
}

/// A heap deletion whose token entry ends with an error kept for the hook:
/// the hook ends the thread, which frees every heap box of it. The
/// deletion has freed its own by then.
fn error_hook_that_ends_the_thread_in_a_delete() {
    let warm = alloc::malloc(40);
    // More heaps than the thread-data cache holds: the boxes freed next
    // are unmapped.
    let heaps: Vec<_> = (0..40).map(|_| init::create_heap(0, false, 0)).collect();
    for h in heaps {
        assert!(!h.is_null());
        // SAFETY: a live heap of this thread, not used again.
        unsafe { init::heap_delete(h) };
    }
    let h = init::create_heap(0, false, 0);
    assert!(!h.is_null());
    let p = alloc::malloc(40);
    assert!(!p.is_null());
    // SAFETY: the hook is a plain function with no context. `p` is a live
    // padded block, overflowed into its padding and freed once: the free's
    // check reports with no token, for the next entry. `h` is a live heap
    // of this thread, not used again; `warm` was abandoned live by the
    // hook's `thread_done` and is freed once.
    unsafe {
        options::register_error(Some(ending_error), core::ptr::null_mut());
        let n = free::usable_size(p);
        core::ptr::write_bytes(p.add(n), 0x41, 8);
        free::free(p);
        assert_eq!(ERR_CALLS.load(Ordering::Relaxed), 0, "deferred");
        init::heap_delete(h);
        assert_eq!(ERR_CALLS.load(Ordering::Relaxed), 1);
        options::register_error(None, core::ptr::null_mut());
        free::free(warm);
    }
}

/// The hooks are the process's: one scenario at a time.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn alone(f: fn()) {
    if !MI_PADDING || !MI_ENCODE_FREELIST {
        return;
    }
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    std::thread::spawn(f).join().unwrap();
}

#[test]
fn an_output_hook_runs_past_the_pop_that_reports() {
    alone(output_hook_under_a_pop);
}

#[test]
fn an_error_hook_may_end_the_thread_in_a_delete() {
    alone(error_hook_that_ends_the_thread_in_a_delete);
}
