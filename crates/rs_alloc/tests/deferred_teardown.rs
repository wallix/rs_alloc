//! A deferred-free hook that ends the calling thread's use of the
//! allocator (`mi_thread_done`, safe here): the entry that fired it goes on
//! with the theap it started with, so the thread's end is refused
//! (`EINVAL`) and the theap stays.
//!
//! Own test binary: the hook is process-global. Each scenario runs on a
//! thread of its own; the hook ends only a thread that asked for it.

use core::cell::Cell;
use core::ffi::c_void;

use rs_alloc::capi::alloc::{malloc, realloc};
use rs_alloc::capi::free::free;
use rs_alloc::capi::options::register_deferred_free;
use rs_alloc::capi::process::{collect, thread_done};
use rs_alloc::capi::theap::theap_get_default;

std::thread_local! {
    /// Whether the hook ends this thread's use of the allocator on its
    /// next call.
    static END_IN_HOOK: Cell<bool> = const { Cell::new(false) };
    /// Whether the hook ended this thread's use of the allocator.
    static ENDED: Cell<bool> = const { Cell::new(false) };
}

/// Allocations to try before giving up on the hook: the generic path fires
/// it once every 1000 of its trips.
const TRIES: usize = 100_000;

/// Calls `thread_done`, which must be refused: the thread's default theap
/// is the same after it.
unsafe extern "C" fn ending_hook(_force: bool, _heartbeat: u64, _arg: *mut c_void) {
    if END_IN_HOOK.with(|c| c.replace(false)) {
        let before = theap_get_default();
        thread_done();
        assert_eq!(
            theap_get_default(),
            before,
            "thread_done ran within the hook"
        );
        ENDED.with(|c| c.set(true));
    }
}

/// `mi_collect` fires the hook, then collects the theap it started with.
fn collect_after_thread_done() {
    let p = malloc(16);
    // SAFETY: live, freed once.
    unsafe { free(p) };
    END_IN_HOOK.with(|c| c.set(true));
    collect(false);
    assert!(ENDED.with(Cell::get), "the deferred-free hook never ran");
}

/// The generic path's periodic collect fires the hook; the allocation
/// then goes on with the theap it started with.
fn alloc_after_thread_done() {
    let p = malloc(8);
    // SAFETY: live, freed once.
    unsafe { free(p) };
    END_IN_HOOK.with(|c| c.set(true));
    for _ in 0..TRIES {
        let p = malloc(5000);
        assert!(!p.is_null());
        // SAFETY: live, freed once.
        unsafe { free(p) };
        if ENDED.with(Cell::get) {
            return;
        }
    }
    panic!("the deferred-free hook never ran");
}

/// A moving reallocation allocates once, then copies and frees: the hook
/// that its allocation fires does not end the theap it goes on with.
fn realloc_after_thread_done() {
    let p = malloc(8);
    // SAFETY: live, freed once.
    unsafe { free(p) };
    END_IN_HOOK.with(|c| c.set(true));
    for _ in 0..TRIES {
        let p = malloc(5000);
        assert!(!p.is_null());
        // SAFETY: `p` is live; the 5000 bytes are ours, and the block the
        // reallocation returns holds them.
        unsafe {
            p.write_bytes(0x5A, 5000);
            let q = realloc(p, 20_000);
            assert!(!q.is_null());
            assert_eq!(q.add(4999).read(), 0x5A);
            free(q);
        }
        if ENDED.with(Cell::get) {
            return;
        }
    }
    panic!("the deferred-free hook never ran");
}

/// Run `scenario` on a thread of its own, with the hook registered.
fn run(scenario: fn()) {
    // SAFETY: the hook may be called from any thread, with any context.
    unsafe { register_deferred_free(Some(ending_hook), core::ptr::null_mut()) };
    std::thread::spawn(scenario).join().unwrap();
}

#[test]
fn a_collect_whose_hook_ends_the_thread() {
    run(collect_after_thread_done);
}

#[test]
fn an_allocation_whose_hook_ends_the_thread() {
    run(alloc_after_thread_done);
}

#[test]
fn a_reallocation_whose_hook_ends_the_thread() {
    run(realloc_after_thread_done);
}
