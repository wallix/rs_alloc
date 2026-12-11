//! Thread and heap teardown in upstream's form: `_mi_thread_done` deletes the
//! thread's other heaps and abandons the backing heap, `mi_heap_delete` of a
//! backing heap abandons its pages and keeps the heap, and a thread moves to
//! a subprocess with every heap it has.
//!
//! Native only: the tests read a segment's owner after its thread let go of
//! it, which is a race the mock backend's leak check does not allow for.
#![cfg(not(miri))]

use rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX;
use rs_alloc::testing::{alloc, free, heap, init, segment};
use std::sync::atomic::Ordering;

/// `thread_id` of the segment of the live block `p`: 0 when abandoned, and
/// another thread's once a thread of another test has reclaimed it.
fn owner_of(p: *mut u8) -> usize {
    let seg = segment::ptr_segment(p);
    // SAFETY: `p` is a live block, so its segment is mapped.
    unsafe { (*seg).thread_id.load(Ordering::Acquire) }
}

#[test]
fn thread_done_deletes_the_other_heaps_and_abandons_the_backing_heap() {
    std::thread::spawn(|| {
        let h = init::create_heap(0, false, 0);
        assert!(!h.is_null());
        let p = alloc::malloc(100);
        // SAFETY: a live heap of this thread.
        let q = unsafe { alloc::heap_malloc(alloc::heap_of(h), 5000) };
        assert!(!p.is_null() && !q.is_null());
        assert_eq!(owner_of(p), init::thread_id());
        assert_eq!(owner_of(q), init::thread_id());

        // SAFETY: no handle to a heap of this thread is used afterwards.
        unsafe { init::thread_done() };
        assert_eq!(
            init::prim_get_default_heap(),
            init::empty_heap_box_ptr(),
            "the default heap was not reset"
        );
        assert_ne!(
            owner_of(p),
            init::thread_id(),
            "the backing heap's page was not abandoned"
        );
        assert_ne!(
            owner_of(q),
            init::thread_id(),
            "the other heap's page was not abandoned"
        );
        // A second call finds the empty heap and does nothing.
        // SAFETY: as above.
        unsafe { init::thread_done() };

        // The thread gets a heap again at its next allocation.
        let r = alloc::malloc(100);
        assert!(!r.is_null());
        assert_ne!(init::prim_get_default_heap(), init::empty_heap_box_ptr());
        // SAFETY: each block is live and freed once.
        unsafe {
            free::free(p);
            free::free(q);
            free::free(r);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn deleting_the_backing_heap_abandons_its_pages_and_keeps_the_heap() {
    std::thread::spawn(|| {
        let p = alloc::malloc(100);
        assert!(!p.is_null());
        let backing = init::heap_get_backing();
        assert_eq!(init::prim_get_default_heap(), backing);
        // SAFETY: the backing heap of this thread, which stays usable.
        unsafe { init::heap_delete(backing) };
        assert_ne!(owner_of(p), init::thread_id(), "the page was not abandoned");
        assert_eq!(
            init::heap_get_backing(),
            backing,
            "the backing heap was freed"
        );
        assert_eq!(init::prim_get_default_heap(), backing);
        let q = alloc::malloc(100);
        assert!(!q.is_null() && q != p);
        // SAFETY: each block is live, 100 bytes, and freed once.
        unsafe {
            core::ptr::write_bytes(q, 0xA5, 100);
            core::ptr::write_bytes(p, 0x5A, 100);
            free::free(p);
            free::free(q);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn deleting_the_default_heap_makes_the_backing_heap_the_default() {
    std::thread::spawn(|| {
        let backing = init::heap_get_backing();
        let h = init::create_heap(0, false, 0);
        // SAFETY: live heaps of this thread; `h` is not used after its delete.
        unsafe {
            assert_eq!(init::heap_set_default(h), backing);
            let p = alloc::malloc(100);
            assert!(!p.is_null());
            init::heap_delete(h);
            assert_eq!(init::prim_get_default_heap(), backing);
            // The block moved to the backing heap with its page.
            assert_eq!(owner_of(p), init::thread_id());
            free::free(p);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn a_thread_moves_to_a_subprocess_with_every_heap_it_has() {
    let sp = init::subproc_new();
    std::thread::spawn(move || {
        // A heap made while the thread is in the main subprocess, with a tag
        // of its own so that its delete abandons its pages. A huge block: its
        // segment is fresh and holds nothing else, while a small one can land
        // in a segment reclaimed from another test's thread, whose other
        // pages keep it owned after the delete.
        let h = init::create_heap(7, false, 0);
        // SAFETY: a live heap of this thread.
        let p = unsafe { alloc::heap_malloc(alloc::heap_of(h), LARGE_OBJ_SIZE_MAX + 1) };
        assert!(!p.is_null());
        init::subproc_add_current_thread(sp);
        assert_eq!(init::abandoned_count(sp), 0);
        // SAFETY: a live heap of this thread, not used again.
        unsafe { init::heap_delete(h) };
        assert_eq!(owner_of(p), 0);
        // A thread of another test that scans the arenas holds the segment
        // for a moment, to find it is another subprocess's and put it back:
        // the count dips and a collect misses the segment meanwhile.
        let settles = |want: usize, collect: bool| {
            (0..10_000).any(|_| {
                if collect {
                    heap::collect(true);
                }
                init::abandoned_count(sp) == want || {
                    std::thread::yield_now();
                    false
                }
            })
        };
        assert!(
            settles(1, false),
            "the heap abandoned its segment in the subprocess it was made in"
        );
        // SAFETY: live, freed once.
        unsafe { free::free(p) };
        // The segment is empty now; a collect frees it.
        assert!(settles(0, true), "a collect left the empty segment");
    })
    .join()
    .unwrap();
    init::subproc_delete(sp);
}

/// A heap owned by a handle (`rs_alloc_api::Heap`) outlives its thread's
/// teardown: it is reset as the backing heap of thread data of its own, so
/// it carves its pages from segments of its own, not from the thread data
/// the teardown freed, which the thread's next backing heap reuses.
#[test]
fn a_handle_owned_heap_has_segments_of_its_own_after_teardown() {
    std::thread::spawn(|| {
        let hb = init::create_heap_for_handle(0, false, 0);
        // SAFETY: `hb` is a live heap of this thread, and stays one after
        // the teardown; each block is freed once.
        unsafe {
            let p = alloc::heap_malloc(alloc::heap_of(hb), 48);
            assert!(!p.is_null());
            init::thread_done();
            // The thread's backing heap again, then the handle's.
            let r = alloc::malloc(48);
            let q = alloc::heap_malloc(alloc::heap_of(hb), 48);
            assert!(!q.is_null() && !r.is_null());
            assert_ne!(
                segment::ptr_segment(q),
                segment::ptr_segment(r),
                "the handle's heap shares the thread's segments after the teardown"
            );
            free::free(p);
            free::free(q);
            free::free(r);
            init::heap_delete(hb);
        }
    })
    .join()
    .unwrap();
}
