//! Who reclaims an abandoned segment, and when (`segment.c`,
//! `arena-abandon.c`): an allocation within `max_segment_reclaim`, a free
//! under `abandoned_reclaim_on_free` (`collect_reclaim.rs`: the main
//! thread's forced collect); a subprocess that still has abandoned segments
//! is not deleted; a visit needs `visit_abandoned`.
//!
//! Every test works in a subprocess of its own, so no other thread of the
//! process reclaims its segments. Native only: under miri's mock backend a
//! thread's exit hook never runs, so nothing is abandoned.

#![cfg(not(miri))]

use rs_alloc::testing::{alloc, free, heap, init, options, segment};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The `EFAULT` the error hook receives: 14 on every target the tests run on.
const EFAULT: i32 = 14;

const MAX_SEGMENT_RECLAIM: usize = 21;
const ABANDONED_RECLAIM_ON_FREE: usize = 26;

/// The tests change options the others read.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A thread of subprocess `sp` leaves two live blocks in a segment it
/// abandons as it exits.
fn abandon_two_blocks(sp: usize) -> (usize, usize) {
    std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let (p, q) = (alloc::malloc(100), alloc::malloc(100));
        assert!(!p.is_null() && !q.is_null());
        (p as usize, q as usize)
    })
    .join()
    .unwrap()
}

/// `thread_id` of the segment of the live block `p`.
fn owner_of(p: usize) -> usize {
    let seg = segment::ptr_segment(p as *mut u8);
    // SAFETY: `p` is a live block, so its segment is mapped.
    unsafe { (*seg).thread_id.load(Ordering::Acquire) }
}

/// Run `f` on a thread of subprocess `sp` that has a heap.
fn on_thread_of<R: Send + 'static>(sp: usize, f: impl FnOnce() -> R + Send + 'static) -> R {
    std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        // The heap is made here: a free on a thread without one reclaims
        // nothing.
        let _ = init::heap_get_default();
        f()
    })
    .join()
    .unwrap()
}

fn free(p: usize) {
    // SAFETY: each block is freed once, by its test.
    unsafe { free::free(p as *mut u8) };
}

#[test]
fn an_allocation_reclaims_within_max_segment_reclaim() {
    let _s = serial();
    let sp = init::subproc_new();
    let (p, q) = abandon_two_blocks(sp);
    assert_eq!(owner_of(p), 0, "setup: the segment was not abandoned");
    // At 0 percent nothing is reclaimed.
    options::option_set(MAX_SEGMENT_RECLAIM, 0);
    let still = on_thread_of(sp, move || {
        let r = alloc::malloc(64);
        let owner = owner_of(p);
        free(r as usize);
        owner
    });
    options::option_set(MAX_SEGMENT_RECLAIM, 10);
    assert_eq!(still, 0, "reclaimed with max_segment_reclaim at 0");
    let taken = on_thread_of(sp, move || {
        let r = alloc::malloc(64);
        let taken = owner_of(p) == init::thread_id();
        free(p);
        free(q);
        free(r as usize);
        taken
    });
    assert!(taken, "an allocation did not reclaim the abandoned segment");
}

#[test]
fn a_free_reclaims_under_abandoned_reclaim_on_free() {
    let _s = serial();
    let sp = init::subproc_new();
    // No reclaim on allocation: only the free may take the segment.
    options::option_set(MAX_SEGMENT_RECLAIM, 0);
    let (p, q) = abandon_two_blocks(sp);
    let off = on_thread_of(sp, move || {
        free(p);
        owner_of(q)
    });
    assert_eq!(off, 0, "a free reclaimed without abandoned_reclaim_on_free");
    options::option_set(ABANDONED_RECLAIM_ON_FREE, 1);
    let (p, q2) = abandon_two_blocks(sp);
    let on = on_thread_of(sp, move || {
        free(p);
        let taken = owner_of(q2) == init::thread_id();
        free(q2);
        taken
    });
    options::option_set(ABANDONED_RECLAIM_ON_FREE, 0);
    options::option_set(MAX_SEGMENT_RECLAIM, 10);
    assert!(on, "a free did not reclaim under abandoned_reclaim_on_free");
    free(q);
}

/// The error the hook saw last, 0 for none.
static ERR_SEEN: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);

unsafe extern "C" fn record_error(err: i32, _arg: *mut core::ffi::c_void) {
    ERR_SEEN.store(err, Ordering::Relaxed);
}

/// A thread of subprocess `sp` leaves two live blocks of a heap of tag
/// `tag` in a segment it abandons as it exits.
fn abandon_two_tagged_blocks(sp: usize, tag: i32) -> (usize, usize) {
    std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let hb = init::create_heap(tag, false, 0);
        // SAFETY: a live heap of this thread.
        let (p, q) = unsafe {
            (
                alloc::heap_malloc(alloc::heap_of(hb), 100),
                alloc::heap_malloc(alloc::heap_of(hb), 100),
            )
        };
        assert!(!p.is_null() && !q.is_null());
        (p as usize, q as usize)
    })
    .join()
    .unwrap()
}

/// `mi_segment_reclaim`: each page goes to the reclaiming thread's heap of
/// its tag (`_mi_heap_by_tag`), here not the heap that reclaims.
#[test]
fn a_reclaimed_page_goes_to_the_heap_of_its_tag() {
    const TAG: i32 = 5;
    let _s = serial();
    let sp = init::subproc_new();
    let (p, q) = abandon_two_tagged_blocks(sp, TAG);
    let (taken, tagged) = on_thread_of(sp, move || {
        let hb = init::create_heap(TAG, false, 0);
        // SAFETY: `hb` is this thread's live heap; the block is freed once.
        unsafe {
            // The backing heap reclaims.
            let r = alloc::malloc(100);
            let taken = owner_of(q) == init::thread_id();
            let tagged = heap::heap_contains_block(alloc::heap_of(hb), q as *const u8);
            free::free(r);
            free(p);
            free(q);
            init::heap_delete(hb);
            (taken, tagged)
        }
    });
    assert!(taken, "the segment was not reclaimed");
    assert!(tagged, "the page did not go to the heap of its tag");
}

/// Without a heap of the page's tag the page goes to the asking heap, and
/// the mismatch is reported as `EFAULT` (an abort under the default handler
/// in a debug or `secure` build).
#[test]
fn a_page_without_a_heap_of_its_tag_goes_to_the_asking_heap_with_efault() {
    const TAG: i32 = 6;
    let _s = serial();
    let sp = init::subproc_new();
    let (p, q) = abandon_two_tagged_blocks(sp, TAG);
    ERR_SEEN.store(0, Ordering::Relaxed);
    let (taken, err, in_backing) = on_thread_of(sp, move || {
        // SAFETY: `record_error` ignores its context and may be called from
        // any thread.
        unsafe { options::register_error(Some(record_error), core::ptr::null_mut()) };
        let r = alloc::malloc(100);
        // SAFETY: as above.
        unsafe { options::register_error(None, core::ptr::null_mut()) };
        let taken = owner_of(q) == init::thread_id();
        // SAFETY: the backing heap is this thread's.
        let in_backing = unsafe {
            heap::heap_contains_block(alloc::heap_of(init::heap_get_backing()), q as *const u8)
        };
        free(r as usize);
        free(p);
        free(q);
        (taken, ERR_SEEN.load(Ordering::Relaxed), in_backing)
    });
    assert!(taken, "the segment was not reclaimed");
    assert_eq!(err, EFAULT, "the tag mismatch was not reported");
    assert!(in_backing, "the page did not go to the asking heap");
}

#[test]
fn a_subproc_with_abandoned_segments_is_not_deleted() {
    let _s = serial();
    let sp = init::subproc_new();
    let (p, q) = abandon_two_blocks(sp);
    init::subproc_delete(sp);
    assert_eq!(init::abandoned_count(sp), 1);
    // Still a subprocess: a thread joins it and reclaims the segment.
    let taken = on_thread_of(sp, move || {
        let r = alloc::malloc(64);
        let taken = owner_of(p) == init::thread_id();
        free(p);
        free(q);
        free(r as usize);
        taken
    });
    assert!(
        taken,
        "the subprocess was deleted with an abandoned segment"
    );
}

/// Upstream reports the missing option as `EFAULT`, which the default
/// handler aborts on under `secure` and in a debug build: a hook takes it.
#[test]
fn a_visit_needs_visit_abandoned() {
    use core::sync::atomic::{AtomicI32, Ordering};
    static SEEN: AtomicI32 = AtomicI32::new(0);
    unsafe extern "C" fn hook(err: i32, _arg: *mut core::ffi::c_void) {
        SEEN.store(err, Ordering::Relaxed);
    }
    const VISIT_ABANDONED: usize = 29;
    let _s = serial();
    let sp = init::subproc_new();
    let (p, q) = abandon_two_blocks(sp);
    let count = |sp: usize| {
        let mut n = 0usize;
        let ok = init::abandoned_visit_blocks(sp, -1, true, &mut |_, b, _| {
            n += usize::from(!b.is_null());
            true
        });
        (ok, n)
    };
    options::option_set(VISIT_ABANDONED, 0);
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe { options::register_error(Some(hook), core::ptr::null_mut()) };
    let refused = count(sp);
    // SAFETY: no function is registered.
    unsafe { options::register_error(None, core::ptr::null_mut()) };
    assert_eq!(refused, (false, 0));
    assert_eq!(SEEN.load(Ordering::Relaxed), EFAULT);
    options::option_set(VISIT_ABANDONED, 1);
    assert_eq!(count(sp), (true, 2));
    free(p);
    free(q);
}
