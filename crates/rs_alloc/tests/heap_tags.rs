//! Heap tags and heap delete: one test per process, so the abandoned list
//! holds only what this test puts there.

use core::sync::atomic::Ordering;
use rs_alloc::testing::{alloc, free, heap, init, options, segment};

/// The error the hook saw last, 0 for none.
static ERR_SEEN: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);

unsafe extern "C" fn record_error(err: i32, _arg: *mut core::ffi::c_void) {
    ERR_SEEN.store(err, Ordering::Relaxed);
}

/// `mi_heap_delete` absorbs a heap into the backing heap only when
/// `mi_heaps_are_compatible` (same tag and arena); otherwise
/// `_mi_heap_collect_abandon` abandons its pages. The thread keeps the
/// segment, which the backing heap shares, and a free of a block of the
/// abandoned page on that thread gives the page to the backing heap, with no
/// error; the block's contents survive until then.
#[test]
#[cfg(not(miri))]
fn a_deleted_tagged_heaps_pages_are_abandoned_in_the_threads_segment() {
    std::thread::spawn(|| {
        let base = alloc::malloc(64);
        let h = init::create_heap(5, false, 0);
        // SAFETY: `h` is ours on this thread; each block stays live until
        // it is freed, once.
        unsafe {
            let p = alloc::heap_malloc(alloc::heap_of(h), 64);
            let q = alloc::heap_malloc(alloc::heap_of(h), 64);
            assert!(!p.is_null() && !q.is_null());
            let seg = segment::ptr_segment(p);
            assert_eq!(
                seg,
                segment::ptr_segment(base),
                "the heaps of a thread do not share its segments"
            );
            p.write_bytes(0x5A, 64);
            init::heap_delete(h);
            assert_eq!(
                (*seg).thread_id.load(Ordering::Acquire),
                init::thread_id(),
                "the thread gave up a segment its backing heap uses"
            );
            assert_eq!((*seg).abandoned, 1, "the tagged page was not abandoned");
            let backing = init::heap_get_backing();
            assert!(!heap::heap_contains_block(alloc::heap_of(backing), p));
            assert_eq!(p.add(63).read(), 0x5A);
            ERR_SEEN.store(0, Ordering::Relaxed);
            options::register_error(Some(record_error), core::ptr::null_mut());
            free::free(p);
            options::register_error(None, core::ptr::null_mut());
            assert_eq!(ERR_SEEN.load(Ordering::Relaxed), 0);
            assert_eq!((*seg).abandoned, 0);
            assert!(
                heap::heap_contains_block(alloc::heap_of(backing), q),
                "the page did not go to the backing heap"
            );
            free::free(q);
            free::free(base);
        }
    })
    .join()
    .unwrap();
}
