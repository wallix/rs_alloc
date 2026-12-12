use super::*;
use crate::arena_page::page_alloc;

/// The empty theap allocates nothing and is not initialised.
#[test]
fn the_empty_theap() {
    let e = theap_empty();
    assert!(!e.is_initialized());
    assert_eq!(e.thread_id(), 0);
    for size in [0, 1, 8, 100, SMALL_SIZE_MAX] {
        assert!(core::ptr::eq(e.free_small_page(size), page_empty()));
    }
    assert!(core::ptr::eq(
        e.free_small_page(SMALL_SIZE_MAX + 1),
        page_empty()
    ));
}

/// A thread's theap is made once, registered in the main heap, and its id
/// is the thread's.
#[test]
fn thread_init_makes_one_theap() {
    std::thread::spawn(|| {
        assert!(!theap_default().is_initialized());
        let before = heap_main().theap_count();
        let t = thread_init().expect("a theap");
        assert!(core::ptr::eq(t, theap_default()));
        assert!(core::ptr::eq(thread_init().expect("the theap"), t));
        assert!(heap_main().theap_count() > before);
        assert_eq!(t.thread_id(), thread_id());
        assert_ne!(thread_id(), 0);
        assert_eq!(thread_id() & super::super::page::PAGE_FLAG_MASK, 0);
    })
    .join()
    .expect("thread");
}

/// The direct table follows the first page of each small queue.
#[test]
fn direct_entries_follow_the_queues() {
    #[cfg(miri)]
    crate::options::option_set(23, (crate::arena::ARENA_MIN_SIZE / 1024) as i64);
    std::thread::spawn(|| {
        // A theap of a fresh heap: no other test's abandoned page of the
        // size can be reclaimed into it.
        let heap = crate::heap::HeapHandle::new().expect("a heap");
        let t = heap_theap(heap.heap()).expect("a theap");
        let size = 48;
        let pq = t.queue_for_size(size);
        let page = page_alloc(t, pq.block_size(), 1).expect("page");
        assert!(!page.is_abandoned(), "a fresh page");
        t.queue_push(pq, page);
        // Every size of the bin, and the sizes between it and the bin
        // below, reach the page.
        for s in (bin_size(bin(size) - 1) + 1)..=pq.block_size() {
            assert!(core::ptr::eq(t.free_small_page(s), page), "{s}");
        }
        assert!(!core::ptr::eq(t.free_small_page(pq.block_size() + 1), page));
        assert_eq!(t.page_count(), 1);
        t.queue_remove(pq, page);
        assert!(core::ptr::eq(t.free_small_page(size), page_empty()));
        assert_eq!(t.page_count(), 0);
        crate::arena_page::page_free_prim(page).release();
        heap.delete();
    })
    .join()
    .expect("thread");
}

#[test]
fn a_failed_try_lock_keeps_the_lock() {
    let lock = Lock::new();
    let held = lock.lock();
    assert!(lock.try_lock().is_none());
    assert!(
        lock.try_lock().is_none(),
        "the failed try released the lock"
    );
    drop(held);
    assert!(lock.try_lock().is_some());
}

/// A thread's main and default theaps: both empty before its first
/// allocation and after it is done, its main theap in between; the
/// default can be another of its theaps (`mi_theap_set_default`), whose
/// heap plain `malloc` then allocates from; `None` restores the main one.
#[test]
fn default_and_main_theaps() {
    std::thread::spawn(|| {
        assert!(!theap_main().is_initialized());
        assert!(!theap_default().is_initialized());
        let main = theap_get_default().expect("a theap");
        assert!(core::ptr::eq(main, theap_main()));
        assert!(core::ptr::eq(main, theap_default()));
        let heap = crate::heap::HeapHandle::new().expect("a heap");
        let t = heap_theap(heap.heap()).expect("a theap");
        assert!(!core::ptr::eq(t, main));
        let prev = theap_set_default(Some(t)).expect("the previous default");
        assert!(core::ptr::eq(prev, main));
        assert!(core::ptr::eq(theap_default(), t));
        assert!(core::ptr::eq(theap_main(), main));
        let p = crate::alloc::malloc(24);
        // SAFETY: a live block.
        let h = unsafe { crate::heap::heap_of(p) }.expect("a heap");
        assert!(core::ptr::eq(h.as_ptr(), heap.heap()));
        // SAFETY: allocated above, freed once.
        unsafe { crate::alloc::free(p) };
        let prev = theap_set_default(None).expect("the previous default");
        assert!(core::ptr::eq(prev, t));
        assert!(core::ptr::eq(theap_default(), main));
        let p = crate::alloc::malloc(24);
        // SAFETY: a live block.
        let h = unsafe { crate::heap::heap_of(p) }.expect("a heap");
        assert!(core::ptr::eq(h.as_ptr(), heap_main()));
        // SAFETY: allocated above, freed once.
        unsafe { crate::alloc::free(p) };
        theap_set_default(Some(t));
        thread_done();
        assert!(!theap_main().is_initialized());
        assert!(!theap_default().is_initialized());
        heap.delete();
    })
    .join()
    .expect("thread");
}

/// `mi_theap_set_default` takes only a theap of the calling thread.
#[test]
fn set_default_refuses_another_threads_theap() {
    let heap = std::sync::Arc::new(crate::heap::HeapHandle::new().expect("a heap"));
    let h2 = heap.clone();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    // The other thread stays until the check is done: its theap, freed at
    // its exit, cannot be reused at the same address by this check's.
    let owner = std::thread::spawn(move || {
        let t = heap_theap(h2.heap()).expect("a theap");
        addr_tx.send(core::ptr::from_ref(t).addr()).expect("send");
        done_rx.recv().expect("recv");
    });
    let other = addr_rx.recv().expect("recv");
    std::thread::spawn(move || {
        let main = theap_get_default().expect("a theap");
        let t = core::ptr::without_provenance::<Theap>(other);
        assert!(thread_theap_find(t).is_none());
        let mine = heap_theap(heap.heap()).expect("a theap");
        assert!(thread_theap_find(mine).is_some());
        theap_set_default(Some(mine));
        assert!(core::ptr::eq(theap_default(), mine));
        theap_set_default(None);
        assert!(core::ptr::eq(theap_default(), main));
        drop(heap);
    })
    .join()
    .expect("thread");
    done_tx.send(()).expect("send");
    owner.join().expect("thread");
}

/// `mi_theap_delete`: a theap of another heap is freed (the default goes
/// back to the main theap), its blocks stay valid; the main theap only has
/// its pages abandoned. A pointer that is no theap of the thread changes
/// nothing.
#[test]
fn theap_delete_frees_or_abandons() {
    std::thread::spawn(|| {
        let heap = crate::heap::HeapHandle::new().expect("a heap");
        let t = heap_theap(heap.heap()).expect("a theap");
        theap_set_default(Some(t));
        let first = crate::alloc::malloc(40);
        let p = heap_malloc_zero_cached(heap.as_heap(), 40, false).expect("cached theap");
        assert!(!p.is_null());
        let count = heap.theap_count();
        theap_delete(t);
        assert!(core::ptr::eq(theap_default(), theap_main()));
        assert!(heap_theap_peek(heap.heap()).is_none());
        assert!(core::ptr::eq(theap_tls::cached(), theap_empty()));
        assert!(heap_malloc_zero_cached(heap.as_heap(), 40, false).is_none());
        // A fresh theap on the next allocation from the heap.
        let q = heap.malloc(40);
        assert!(!q.is_null());
        assert_eq!(heap.theap_count(), count + 1);
        let main = theap_main();
        let m = crate::alloc::malloc(40);
        theap_delete(main);
        assert!(core::ptr::eq(theap_main(), main));
        assert_eq!(main.page_count(), 0);
        let junk = 0u64;
        theap_delete(core::ptr::from_ref(&junk).cast());
        // SAFETY: live blocks, freed once.
        unsafe {
            crate::alloc::free(first);
            crate::alloc::free(p);
            crate::alloc::free(q);
            crate::alloc::free(m);
        }
        heap.delete();
    })
    .join()
    .expect("thread");
}

/// `mi_theap_quiescent_abandon` from another thread while the owner waits:
/// the owner's pages are abandoned, its blocks valid, its theap usable.
#[test]
fn quiescent_abandon_from_another_thread() {
    use std::sync::mpsc;
    let (to_main, from_owner) = mpsc::channel::<(usize, usize)>();
    let (to_owner, from_main) = mpsc::channel::<()>();
    let owner = std::thread::spawn(move || {
        let heap = crate::heap::HeapHandle::new().expect("a heap");
        let t = heap_theap(heap.heap()).expect("a theap");
        let p = heap.malloc(56);
        // SAFETY: a live block of 56 bytes.
        unsafe { p.write_bytes(0x77, 56) };
        assert!(t.page_count() > 0);
        to_main
            .send((core::ptr::from_ref(t).expose_provenance(), p.addr()))
            .unwrap();
        from_main.recv().unwrap();
        assert_eq!(t.page_count(), 0);
        // SAFETY: still live.
        assert!((0..56).all(|i| unsafe { p.add(i).read() } == 0x77));
        let q = heap.malloc(56);
        assert!(!q.is_null());
        // SAFETY: live blocks, freed once.
        unsafe {
            crate::alloc::free(p);
            crate::alloc::free(q);
        }
        heap.delete();
    });
    let (t, _p) = from_owner.recv().unwrap();
    let t = core::ptr::with_exposed_provenance::<Theap>(t);
    // SAFETY: the owner's live theap; the owner waits outside the
    // allocator until told.
    let theap = unsafe { theap_from_ptr(t) }.expect("a valid theap");
    theap_quiescent_abandon(theap);
    to_owner.send(()).unwrap();
    owner.join().expect("owner");
}

/// Theap cookies: a live theap's matches, the empty theap is accepted as
/// is, readable memory that is no theap and null do not.
#[test]
fn theap_cookies() {
    std::thread::spawn(|| {
        let main = theap_get_default().expect("a theap");
        // SAFETY: a live theap of this thread, the empty theap.
        unsafe {
            assert!(theap_ptr_is_valid(main));
            assert!(core::ptr::eq(theap_from_ptr(main).expect("valid"), main));
            assert!(core::ptr::eq(
                theap_from_ptr(theap_empty()).expect("the empty theap"),
                theap_empty()
            ));
        }
        assert!(main.handle_is_valid());
        let mut junk = [0usize; core::mem::size_of::<Theap>() / core::mem::size_of::<usize>() + 1];
        // SAFETY: word-aligned storage for a Theap, including the atomic cookie, and null.
        unsafe {
            assert!(!theap_ptr_is_valid(junk.as_mut_ptr().cast()));
            assert!(!theap_ptr_is_valid(core::ptr::null()));
        }
    })
    .join()
    .expect("thread");
}

/// `mi_theap_get_heap`, `mi_theap_collect`, `mi_heap_get_theap` through
/// the Rust entry points.
#[test]
fn theap_queries_and_collect() {
    use crate::mimalloc;
    std::thread::spawn(|| {
        assert!(mimalloc::theap_get_heap(theap_empty()).is_none());
        let heap = crate::heap::HeapHandle::new().expect("a heap");
        let t = mimalloc::heap_get_theap(heap.heap()).expect("a theap");
        // SAFETY: a live theap of this thread, used here only.
        let theap = unsafe { t.as_ref() };
        assert!(core::ptr::eq(
            mimalloc::theap_get_heap(theap).expect("its heap").as_ptr(),
            heap.heap()
        ));
        let p = heap.malloc(5000);
        // SAFETY: allocated above, freed once.
        unsafe { crate::alloc::free(p) };
        assert!(theap.page_count() > 0);
        mimalloc::theap_collect(theap, true);
        assert_eq!(theap.page_count(), 0);
        let d = mimalloc::theap_get_default().expect("the default");
        assert!(core::ptr::eq(d.as_ptr(), theap_main()));
        heap.delete();
    })
    .join()
    .expect("thread");
}
