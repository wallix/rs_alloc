//! A deferred-free hook that ends the calling thread's heaps
//! (`mi_thread_done`): the entry that fired it does not use the heap it
//! started with afterwards. The thread-data cache is filled first, so that
//! the heap box goes back to the OS, where Miri sees a later use.
//!
//! Own test binary: the hook is process-global.

use core::cell::Cell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};

use rs_alloc::testing::{alloc, free, heap, init, options};

std::thread_local! {
    /// Whether the hook ends this thread's heaps on its next call.
    static END_IN_HOOK: Cell<bool> = const { Cell::new(false) };
}
static ENDED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn ending_hook(_force: bool, _heartbeat: u64, _arg: *mut c_void) {
    if END_IN_HOOK.with(|c| c.replace(false)) {
        // SAFETY: no handle to a heap of this thread is used afterwards.
        unsafe { init::thread_done() };
        ENDED.fetch_add(1, Ordering::Relaxed);
    }
}

/// More heaps than the thread-data cache holds, deleted: the next box freed
/// is unmapped.
fn fill_thread_data_cache() {
    let heaps: Vec<_> = (0..40).map(|_| init::create_heap(0, false, 0)).collect();
    for h in heaps {
        assert!(!h.is_null());
        // SAFETY: a live heap of this thread, not used again.
        unsafe { init::heap_delete(h) };
    }
}

/// `mi_collect` fires the hook, then collects the default heap as it is
/// after the hook: none.
fn collect_after_thread_done() {
    let p = alloc::malloc(16);
    // SAFETY: live, freed once.
    unsafe { free::free(p) };
    fill_thread_data_cache();
    END_IN_HOOK.with(|c| c.set(true));
    heap::collect(false);
}

/// The generic path marks the hook due; the allocation entry fires it as
/// it returns, and reads its heap no more.
fn alloc_after_thread_done() {
    let p = alloc::malloc(8);
    // SAFETY: live, freed once.
    unsafe { free::free(p) };
    fill_thread_data_cache();
    END_IN_HOOK.with(|c| c.set(true));
    let ended = ENDED.load(Ordering::Relaxed);
    // Each allocation of this size takes the generic path: a heartbeat
    // every `GENERIC_TICK` of them.
    for _ in 0..1000 {
        let p = alloc::malloc(5000);
        assert!(!p.is_null());
        // SAFETY: live, freed once.
        unsafe { free::free(p) };
        if ENDED.load(Ordering::Relaxed) > ended {
            return;
        }
    }
    panic!("the deferred-free hook never ran");
}

/// A moving reallocation allocates once, then copies and frees: the hook
/// that its allocation fires ends the heap it named, which it reads no
/// more. The block it moved to stays valid, in an abandoned segment.
fn realloc_after_thread_done() {
    let p = alloc::malloc(8);
    // SAFETY: live, freed once.
    unsafe { free::free(p) };
    fill_thread_data_cache();
    END_IN_HOOK.with(|c| c.set(true));
    let ended = ENDED.load(Ordering::Relaxed);
    for _ in 0..1000 {
        let p = alloc::malloc(5000);
        assert!(!p.is_null());
        // SAFETY: `p` is live; the 5000 bytes are ours, and the block the
        // reallocation returns holds them.
        unsafe {
            p.write_bytes(0x5A, 5000);
            let q = alloc::realloc(p, 20_000);
            assert!(!q.is_null());
            assert_eq!(q.add(4999).read(), 0x5A);
            free::free(q);
        }
        if ENDED.load(Ordering::Relaxed) > ended {
            return;
        }
    }
    panic!("the deferred-free hook never ran");
}

#[test]
fn deferred_hook_that_ends_the_thread() {
    // SAFETY: the hook may be called from any thread, with any context.
    unsafe { options::register_deferred_free(Some(ending_hook), core::ptr::null_mut()) };
    std::thread::spawn(collect_after_thread_done)
        .join()
        .unwrap();
    std::thread::spawn(alloc_after_thread_done).join().unwrap();
    std::thread::spawn(realloc_after_thread_done)
        .join()
        .unwrap();
    assert_eq!(ENDED.load(Ordering::Relaxed), 3);
    // SAFETY: unregisters.
    unsafe { options::register_deferred_free(None, core::ptr::null_mut()) };
}
