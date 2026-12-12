//! Thread and heap teardown in upstream v3's form: `mi_thread_done`
//! abandons the pages of every theap of the thread and frees the theaps
//! (the heaps stay); deleting the default theap's heap makes the main theap
//! the default again; a thread joins a subprocess before its first
//! allocation only; a Rust heap handle's theap outlives the teardown.
//!
//! Native only: the tests read a page's owner after its thread let go of
//! it, which is a race the mock backend's leak check does not allow for.
#![cfg(not(miri))]

use core::ptr::NonNull;

use rs_alloc::tooling::mimalloc as mi;
use rs_alloc::tooling::page_map::safe_ptr_page;

/// The page of the live block `p`.
fn page_of(p: *mut u8) -> usize {
    safe_ptr_page(p).expect("a block of the allocator").as_ptr() as usize
}

/// The owning thread id of the page of the live block `p`, and whether it
/// is abandoned. A thread of another test may reclaim an abandoned page of
/// the main heap at any time.
fn page_owner(p: *mut u8) -> (usize, bool) {
    let page = safe_ptr_page(p).expect("a block of the allocator");
    // SAFETY: `p` is a live block, so its page is live.
    let page = unsafe { page.as_ref() };
    (page.thread_id(), page.is_abandoned())
}

/// This thread's id as its pages record it.
fn my_thread_id() -> usize {
    let theap = mi::theap_get_default().expect("a theap");
    // SAFETY: the calling thread's default theap, live while it runs.
    unsafe { theap.as_ref() }.thread_id()
}

/// A new heap, as a `'static` reference until [`delete`] takes it back.
fn new_heap() -> &'static mi::MiHeap {
    // SAFETY: a heap just made; it lives until `delete` takes it back.
    unsafe { mi::Heap::new().expect("heap").into_raw().as_ref() }
}

/// `mi_heap_delete` of a heap of [`new_heap`].
fn delete(heap: &'static mi::MiHeap) {
    // SAFETY: a heap of `new_heap`, taken back once and not used after.
    unsafe { mi::Heap::from_raw(core::ptr::from_ref(heap).cast_mut()) }
        .expect("a live heap")
        .delete();
}

#[test]
fn thread_done_abandons_the_pages_of_every_theap() {
    std::thread::spawn(|| {
        let heap = new_heap();
        let p = mi::malloc(100);
        let q = mi::heap_malloc(heap, 5000);
        assert!(!p.is_null() && !q.is_null());
        let tid = my_thread_id();
        assert_eq!(page_owner(p), (tid, false));
        assert_eq!(page_owner(q), (tid, false));

        mi::thread_done();
        assert_ne!(
            page_owner(p),
            (tid, false),
            "the main heap's page was not abandoned"
        );
        assert!(page_owner(q).1, "the other heap's page was not abandoned");
        // A second call finds the thread done and does nothing.
        mi::thread_done();

        // The thread gets theaps again at its next allocation.
        let r = mi::malloc(100);
        let s = mi::heap_malloc(heap, 5000);
        assert!(!r.is_null() && !s.is_null());
        assert_eq!(page_owner(s), (tid, false));
        // SAFETY: each block is live and freed once.
        unsafe {
            mi::free(p);
            mi::free(q);
            mi::free(r);
            mi::free(s);
        }
        delete(heap);
    })
    .join()
    .unwrap();
}

/// The main heap has no handle: neither a deletion nor a destruction takes
/// it, and its blocks stay valid.
#[test]
fn the_main_heap_is_never_deleted() {
    let p = mi::malloc(100);
    assert!(!p.is_null());
    let main = core::ptr::from_ref(mi::heap_main()).cast_mut();
    // SAFETY: the main heap, a live heap.
    assert!(unsafe { mi::Heap::from_raw(main) }.is_none());
    // SAFETY: live, 100 bytes, freed once.
    unsafe {
        core::ptr::write_bytes(p, 0x5A, 100);
        mi::free(p);
    }
}

#[test]
fn deleting_the_default_theaps_heap_makes_the_main_theap_the_default() {
    std::thread::spawn(|| {
        let main = mi::theap_get_default().expect("a theap");
        let heap = new_heap();
        let theap = mi::heap_get_theap(heap).expect("a theap of the heap");
        // SAFETY: this thread's theap of `heap`, live until the delete.
        let prev = mi::theap_set_default(Some(unsafe { theap.as_ref() }));
        assert_eq!(prev, Some(main));
        let p = mi::malloc(100);
        assert!(!p.is_null());
        // SAFETY: `p` is a live block.
        assert!(unsafe { mi::heap_contains(heap, p) });
        delete(heap);
        assert_eq!(mi::theap_get_default(), Some(main));
        // The block moved to the main heap with its page (abandoned there,
        // as `_mi_heap_move_pages` leaves it).
        // SAFETY: `p` is a live block.
        let owner = unsafe { mi::heap_of(p) }.map(NonNull::as_ptr);
        assert_eq!(owner, Some(core::ptr::from_ref(mi::heap_main()).cast_mut()));
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
    })
    .join()
    .unwrap();
}

#[test]
fn a_thread_joins_a_subprocess_before_its_first_allocation() {
    let sp = mi::subproc_new().expect("a subprocess");
    std::thread::spawn(move || {
        assert!(mi::subproc_add_current_thread(sp));
        assert_eq!(mi::subproc_current().id(), sp);
        // A heap made here is the subprocess's.
        let heap = new_heap();
        assert!(core::ptr::eq(heap.subproc(), mi::heap_main().subproc()));
        delete(heap);
        // The block is in a page of the subprocess's main heap.
        let p = mi::malloc(5000);
        assert!(!p.is_null());
        // SAFETY: leak intentionally: the thread's exit abandons the page
        // in the subprocess.
        unsafe { core::ptr::write_bytes(p, 0x3C, 5000) };
        p as usize
    })
    .join()
    .map(|leaked| {
        // A thread that has allocated already stays where it is.
        std::thread::spawn(move || {
            // SAFETY: allocated and freed here.
            unsafe { mi::free(mi::malloc(16)) };
            assert!(!mi::subproc_add_current_thread(sp));
            assert_ne!(mi::subproc_current().id(), sp);
        })
        .join()
        .unwrap();
        // The abandoned block is found among the subprocess's heaps.
        let mut found = 0usize;
        assert!(mi::subproc_visit_heaps(sp, |heap| {
            heap.visit_blocks(true, |_, b, _| {
                found += usize::from(b.addr() == leaked);
                true
            })
        }));
        assert_eq!(found, 1, "the abandoned block is not the subprocess's");
        // SAFETY: the leaked block is still live (abandoned, not freed).
        unsafe { mi::free(leaked as *mut u8) };
    })
    .unwrap();
    // SAFETY: no thread of the subprocess is left, and nothing of it is
    // used afterwards.
    assert!(unsafe { mi::subproc_destroy(sp) });
}

/// A Rust heap handle (`rs_alloc_api::Heap`) pins its theap: the thread's
/// teardown abandons the theap's pages but keeps the theap, which allocates
/// afterwards as before, apart from the theap the thread's next `malloc`
/// makes.
#[test]
fn a_handle_theap_outlives_the_teardown() {
    std::thread::spawn(|| {
        let h = rs_alloc::api::HeapHandle::new(false).expect("heap");
        let p = h.malloc(48);
        assert!(!p.is_null() && h.contains(p));
        mi::thread_done();
        assert!(page_owner(p).1, "the handle's page was not abandoned");
        // The thread's main theap again, then the handle's.
        let r = mi::malloc(48);
        let q = h.malloc(48);
        assert!(!q.is_null() && !r.is_null());
        assert!(h.contains(q) && !h.contains(r));
        assert_ne!(
            page_of(q),
            page_of(r),
            "the handle's theap shares the thread's pages after the teardown"
        );
        // SAFETY: each block is live and freed once.
        unsafe {
            mi::free(p);
            mi::free(q);
            mi::free(r);
        }
        drop(h);
    })
    .join()
    .unwrap();
}
