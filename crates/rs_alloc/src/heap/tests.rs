//! Remote frees, abandonment, reclaim, thread exit and heaps.

#![cfg(test)]

use std::collections::HashSet;
use std::sync::mpsc;
use std::thread;

use core::ptr::NonNull;

use super::*;
use crate::alloc::{free, malloc, usable_size};
use crate::page::Page;
use crate::theap::{
    heap_from_ptr, heap_main, heap_ptr_is_valid, theap_default, theap_main, theap_set_default,
    thread_done,
};

/// Under Miri, arenas of the smallest size (the mock maps them for real).
fn setup() {
    #[cfg(miri)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let kib = (crate::arena::ARENA_MIN_SIZE / 1024) as i64;
            crate::options::option_set(23, kib); // arena_reserve
        });
    }
}

/// The page of a live test block.
fn page_of_ptr(p: *mut u8) -> &'static Page {
    let page = crate::page_map::safe_ptr_page(p).expect("a page");
    // SAFETY: `p` is a live block, so its page is live for the test's use.
    unsafe { page.as_ref() }
}

/// The page of a live test block, as an address.
fn page_area_of(p: *mut u8) -> usize {
    core::ptr::from_ref(page_of_ptr(p)).addr()
}

/// Scale a count down under Miri.
const fn scaled(n: usize, miri: usize) -> usize {
    if cfg!(miri) { miri } else { n }
}

/// A block's address as a `Send` value.
#[derive(Clone, Copy)]
struct Blk(*mut u8);
// SAFETY: test blocks are handed between threads on purpose; the
// allocator's free is correct from any thread.
unsafe impl Send for Blk {}

fn blk(p: *mut u8) -> Blk {
    assert!(!p.is_null());
    Blk(p)
}

fn fill(p: *mut u8, n: usize, v: u8) {
    // SAFETY: the callers pass live blocks of at least `n` bytes.
    unsafe { core::ptr::write_bytes(p, v, n) };
}

fn check(p: *mut u8, n: usize, v: u8) {
    // SAFETY: as `fill`.
    assert!((0..n).all(|i| unsafe { p.add(i).read() } == v));
}

fn free_blk(b: Blk) {
    // SAFETY: each test block is freed once, by whichever thread got it.
    unsafe { free(b.0) };
}

/// Blocks freed by another thread come back to the owner, whose pages
/// stay valid and serve new allocations.
#[test]
fn remote_frees_return_to_the_owner() {
    // A size class no other test here uses (the pages of the class
    // must all be this test's).
    const SIZE: usize = 1800;
    setup();
    let n = scaled(4000, 200);
    let v: Vec<Blk> = (0..n).map(|_| blk(malloc(SIZE))).collect();
    for b in &v {
        fill(b.0, SIZE, 0x11);
    }
    thread::spawn(move || v.into_iter().for_each(free_blk))
        .join()
        .unwrap();
    // The owner collects the thread-free lists when it searches.
    #[allow(clippy::needless_collect, reason = "all allocated before any is freed")]
    let w: Vec<Blk> = (0..n).map(|_| blk(malloc(SIZE))).collect();
    w.into_iter().for_each(free_blk);
    crate::mimalloc::collect(true);
    assert_eq!(theap_default().queue_for_size(SIZE).count(), 0);
}

/// A thread's exit abandons its pages; the blocks stay valid and another
/// thread frees them, which frees the pages.
#[test]
fn blocks_outlive_their_thread() {
    setup();
    let n = scaled(3000, 150);
    let v = thread::spawn(move || {
        let v: Vec<Blk> = (0..n)
            .map(|i| {
                let size = 16 + (i % 7) * 40;
                let b = blk(malloc(size));
                fill(b.0, size, (i % 251) as u8);
                b
            })
            .collect();
        v
    })
    .join()
    .unwrap();
    for (i, b) in v.iter().enumerate() {
        check(b.0, 16 + (i % 7) * 40, (i % 251) as u8);
    }
    v.into_iter().for_each(free_blk);
}

/// `thread_done` leaves the thread able to allocate again, with a fresh
/// theap; blocks of before are freed through their abandoned pages.
#[test]
fn thread_done_then_start_over() {
    setup();
    thread::spawn(|| {
        let a = blk(malloc(100));
        // A page of a heap no other thread uses stays abandoned (one of
        // the main heap may be reclaimed by another test's thread).
        let heap = HeapHandle::new().expect("a heap");
        let h = blk(heap.malloc(100));
        thread_done();
        assert!(!theap_default().is_initialized());
        assert!(page_of_ptr(h.0).is_abandoned());
        let b = blk(malloc(100));
        assert!(theap_default().is_initialized());
        free_blk(a);
        free_blk(h);
        free_blk(b);
        heap.delete();
    })
    .join()
    .unwrap();
}

/// A partly used page abandoned by an exiting thread is found and reused
/// by an allocation of another thread.
#[test]
fn abandoned_pages_are_reclaimed_on_alloc() {
    setup();
    let size = 3000; // a bin of its own in these tests
    let n = scaled(400, 40);
    let (keep, pages) = thread::spawn(move || {
        let v: Vec<Blk> = (0..n).map(|_| blk(malloc(size))).collect();
        let pages: HashSet<usize> = v.iter().map(|b| page_area_of(b.0)).collect();
        let mut keep = Vec::new();
        for (i, b) in v.into_iter().enumerate() {
            if i % 2 == 0 {
                free_blk(b);
            } else {
                keep.push(b);
            }
        }
        (keep, pages)
    })
    .join()
    .unwrap();
    let reused = thread::spawn(move || {
        let w: Vec<Blk> = (0..n / 2).map(|_| blk(malloc(size))).collect();
        let hit = w.iter().any(|b| pages.contains(&page_area_of(b.0)));
        w.into_iter().for_each(free_blk);
        hit
    })
    .join()
    .unwrap();
    assert!(reused, "no abandoned page was reclaimed");
    keep.into_iter().for_each(free_blk);
}

/// Many threads free into the blocks of one page at once.
#[test]
fn many_threads_free_into_one_page() {
    setup();
    let threads = scaled(8, 3);
    let per = scaled(64, 6);
    let v: Vec<Blk> = (0..threads * per).map(|_| blk(malloc(16))).collect();
    let mut handles = Vec::new();
    for chunk in v.chunks(per) {
        let chunk = chunk.to_vec();
        handles.push(thread::spawn(move || chunk.into_iter().for_each(free_blk)));
    }
    for h in handles {
        h.join().unwrap();
    }
    crate::mimalloc::collect(true);
}

/// Producers hand blocks to a consumer that frees them, while the
/// producers keep allocating.
#[test]
fn producer_consumer() {
    setup();
    let producers = scaled(4, 2);
    let rounds = scaled(5000, 60);
    let (tx, rx) = mpsc::channel::<Blk>();
    let consumer = thread::spawn(move || {
        let mut n = 0;
        for b in rx {
            check(b.0, 8, 0x77);
            free_blk(b);
            n += 1;
        }
        n
    });
    let mut hs = Vec::new();
    for t in 0..producers {
        let tx = tx.clone();
        hs.push(thread::spawn(move || {
            for i in 0..rounds {
                let size = 8 + ((i * 31 + t) % 600);
                let b = blk(malloc(size));
                fill(b.0, 8, 0x77);
                tx.send(b).unwrap();
            }
        }));
    }
    drop(tx);
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(consumer.join().unwrap(), producers * rounds);
}

/// Threads come and go, each freeing what the previous one left.
#[test]
fn thread_churn() {
    setup();
    let gens = scaled(40, 4);
    let per = scaled(500, 30);
    let mut carry: Vec<Blk> = Vec::new();
    for g in 0..gens {
        carry = thread::spawn(move || {
            for b in carry {
                check(b.0, 4, (g % 200) as u8);
                free_blk(b);
            }
            (0..per)
                .map(|i| {
                    let b = blk(malloc(4 + (i % 300)));
                    fill(b.0, 4, ((g + 1) % 200) as u8);
                    b
                })
                .collect()
        })
        .join()
        .unwrap();
    }
    carry.into_iter().for_each(free_blk);
}

/// A deleted heap's blocks survive in the main heap; a destroyed heap's
/// pages are gone.
#[test]
fn heap_delete_keeps_blocks_destroy_frees_them() {
    setup();
    thread::spawn(|| {
        let h = HeapHandle::new().expect("heap");
        let v: Vec<Blk> = (0..scaled(500, 30))
            .map(|i| blk(h.malloc(8 + i % 100)))
            .collect();
        for b in &v {
            fill(b.0, 8, 0x42);
        }
        h.delete();
        for b in &v {
            check(b.0, 8, 0x42);
            let page = page_of_ptr(b.0);
            assert!(core::ptr::eq(page.heap(), crate::theap::heap_main()));
        }
        v.into_iter().for_each(free_blk);

        let h = HeapHandle::new().expect("heap");
        for i in 0..scaled(300, 20) {
            let p = h.zalloc(16 + i);
            // SAFETY: just allocated.
            assert!(unsafe { usable_size(p) } >= 16 + i);
        }
        // SAFETY: none of the heap's blocks is used after.
        unsafe { h.destroy() };
    })
    .join()
    .unwrap();
}

/// A heap whose blocks another thread frees while it is deleted.
#[test]
fn heap_delete_races_remote_frees() {
    setup();
    let h = HeapHandle::new().expect("heap");
    let v: Vec<Blk> = (0..scaled(2000, 40))
        .map(|i| blk(h.malloc(16 + i % 64)))
        .collect();
    let freer = thread::spawn(move || v.into_iter().for_each(free_blk));
    h.delete();
    freer.join().unwrap();
}

/// A heap is deleted while another thread still has a theap of it: the
/// heap stays, deleted, until that thread frees the theap (here at its
/// exit), which moves the theap's pages to the main heap and frees the heap.
#[test]
fn heap_delete_with_another_threads_theap() {
    setup();
    let h = std::sync::Arc::new(HeapHandle::new().expect("heap"));
    let raw = NonNull::from(h.as_heap());
    let (go, wait) = mpsc::channel::<()>();
    let (tx, rx) = mpsc::channel::<Blk>();
    let h2 = h.clone();
    let t = thread::spawn(move || {
        let b = blk(h2.malloc(64));
        fill(b.0, 64, 0x5a);
        tx.send(b).unwrap();
        drop(h2);
        wait.recv().unwrap();
    });
    let b = rx.recv().unwrap();
    while std::sync::Arc::strong_count(&h) > 1 {
        thread::yield_now();
    }
    std::sync::Arc::into_inner(h)
        .expect("the last handle")
        .delete();
    {
        // SAFETY: the other thread's theap keeps the deleted heap alive
        // until that thread is released below.
        let heap = unsafe { raw.as_ref() };
        assert!(heap.is_deleted());
        assert!(heap.has_theaps());
        // SAFETY: the deleted heap is alive.
        assert!(!unsafe { heap_ptr_is_valid(raw.as_ptr()) });
    }
    check(b.0, 64, 0x5a);
    assert!(core::ptr::eq(
        page_of_ptr(b.0).heap(),
        raw.as_ptr().cast_const()
    ));
    go.send(()).unwrap();
    t.join().unwrap();
    check(b.0, 64, 0x5a);
    assert!(core::ptr::eq(page_of_ptr(b.0).heap(), heap_main()));
    free_blk(b);
}

/// A thread whose theap's heap another thread deleted frees the theap at
/// its next theap creation, finishing the heap.
#[test]
fn a_deleted_heaps_theap_goes_at_the_next_theap_creation() {
    setup();
    let h = std::sync::Arc::new(HeapHandle::new().expect("heap"));
    let (go, wait) = mpsc::channel::<()>();
    let (tx, rx) = mpsc::channel::<Blk>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let h2 = h.clone();
    let t = thread::spawn(move || {
        tx.send(blk(h2.malloc(48))).unwrap();
        drop(h2);
        wait.recv().unwrap();
        let other = HeapHandle::new().expect("heap");
        // SAFETY: just allocated, freed once.
        unsafe { free(other.malloc(8)) };
        other.delete();
        done_tx.send(()).unwrap();
        wait.recv().unwrap();
    });
    let b = rx.recv().unwrap();
    while std::sync::Arc::strong_count(&h) > 1 {
        thread::yield_now();
    }
    std::sync::Arc::into_inner(h)
        .expect("the last handle")
        .delete();
    go.send(()).unwrap();
    done_rx.recv().unwrap();
    // The other thread is alive, its theap of the heap freed.
    assert!(core::ptr::eq(page_of_ptr(b.0).heap(), heap_main()));
    go.send(()).unwrap();
    t.join().unwrap();
    free_blk(b);
}

/// A heap deleted while another thread still has a theap of it as its
/// default theap: the thread's `malloc` keeps the theap's free blocks,
/// then, on its generic path, goes back to its main theap; the blocks stay
/// valid, and the thread's exit finishes the heap.
#[test]
fn heap_delete_with_another_threads_default_theap() {
    setup();
    let h = std::sync::Arc::new(HeapHandle::new().expect("heap"));
    let (go, wait) = mpsc::channel::<()>();
    let (tx, rx) = mpsc::channel::<()>();
    let h2 = h.clone();
    let t = thread::spawn(move || {
        let t = heap_theap(h2.heap()).expect("a theap");
        assert!(core::ptr::eq(
            theap_set_default(Some(t)).expect("the previous default"),
            theap_main()
        ));
        assert!(core::ptr::eq(theap_default(), t));
        let p = blk(malloc(32));
        // SAFETY: a live block.
        let heap = unsafe { super::heap_of(p.0) }.expect("a heap");
        assert!(core::ptr::eq(heap.as_ptr(), h2.as_heap()));
        drop(h2);
        tx.send(()).unwrap();
        wait.recv().unwrap();
        // A second direct pop can still use the deleted heap. Force the
        // next allocation through generic_admin without draining a page.
        assert!(crate::theap::heap_malloc_zero_cached(heap.as_ptr(), 32, false).is_none());
        let direct = blk(malloc(32));
        assert!(core::ptr::eq(theap_default(), t));
        let generic = blk(malloc(crate::page::SMALL_MAX_OBJ_SIZE));
        let mut v = vec![p, direct, generic];
        assert!(core::ptr::eq(theap_default(), theap_main()));
        let q = blk(malloc(32));
        // SAFETY: a live block.
        let qh = unsafe { super::heap_of(q.0) }.expect("a heap");
        assert!(core::ptr::eq(qh.as_ptr(), heap_main()));
        v.push(q);
        for b in &v {
            fill(b.0, 32, 0x33);
        }
        v
    });
    rx.recv().unwrap();
    std::sync::Arc::into_inner(h)
        .expect("the last handle")
        .delete();
    go.send(()).unwrap();
    let v = t.join().unwrap();
    for b in &v {
        check(b.0, 32, 0x33);
        assert!(core::ptr::eq(page_of_ptr(b.0).heap(), heap_main()));
    }
    v.into_iter().for_each(free_blk);
}

/// `mi_thread_heap_release`: the releasing thread allocates from the heap
/// no more, released before first use or after; blocks of before stay
/// valid, freed after the heap is deleted (upstream `test-api.c`,
/// `test_thread_heap_release`).
#[test]
fn thread_heap_release_stops_allocation() {
    setup();
    let h = HeapHandle::new().expect("heap");
    h.release();
    assert!(h.malloc(16).is_null());
    let blocks: Vec<Blk> = thread::scope(|s| {
        s.spawn(|| {
            let mut v: Vec<Blk> = (0..64).map(|i| blk(h.malloc(16 + i))).collect();
            free_blk(v.remove(0));
            h.release();
            assert!(h.malloc(16).is_null());
            assert!(h.malloc(100_000).is_null());
            free_blk(v.remove(0));
            h.release();
            assert!(h.malloc(16).is_null());
            v
        })
        .join()
        .unwrap()
    });
    h.delete();
    blocks.into_iter().for_each(free_blk);
}

/// A released heap's address reused by a later heap does not carry the
/// release over.
#[test]
fn a_release_does_not_outlive_its_heap() {
    setup();
    thread::spawn(|| {
        let mut released = HashSet::new();
        for _ in 0..scaled(50, 5) {
            let h = HeapHandle::new().expect("heap");
            let fresh = !released.contains(&h.as_heap().seq());
            let p = h.malloc(24);
            assert_eq!(!p.is_null(), fresh);
            if !p.is_null() {
                // SAFETY: just allocated, freed once.
                unsafe { free(p) };
            }
            h.release();
            released.insert(h.as_heap().seq());
            h.delete();
        }
    })
    .join()
    .unwrap();
}

/// A deleted heap at a cached address is not used by a thread whose theap
/// of it another thread destroyed (upstream `test-api.c`,
/// `test_heap_destroy_stale_theap`).
#[test]
fn heap_destroy_stale_theap() {
    setup();
    let destroyed = std::sync::Arc::new(HeapHandle::new().expect("heap"));
    let (step1_tx, step1_rx) = mpsc::channel::<()>();
    let (step2_tx, step2_rx) = mpsc::channel::<std::sync::Arc<HeapHandle>>();
    let d2 = destroyed.clone();
    let t = thread::spawn(move || {
        let p = d2.malloc(16);
        // SAFETY: just allocated, freed once.
        unsafe { free(p) };
        let p = d2.malloc(16);
        assert!(!p.is_null());
        drop(d2);
        step1_tx.send(()).unwrap();
        let stale = step2_rx.recv().unwrap();
        let q = stale.malloc(16);
        assert!(!q.is_null());
        // SAFETY: `q` is a live block.
        assert!(unsafe { super::heap_contains(stale.as_heap(), q) });
        // SAFETY: allocated above, freed once.
        unsafe { free(q) };
    });
    step1_rx.recv().unwrap();
    while std::sync::Arc::strong_count(&destroyed) > 1 {
        thread::yield_now();
    }
    let addr = core::ptr::from_ref(destroyed.as_heap());
    // SAFETY: the other thread's block is not used after.
    unsafe {
        std::sync::Arc::into_inner(destroyed)
            .expect("the last handle")
            .destroy()
    };
    let mut heaps = Vec::new();
    for _ in 0..scaled(1000, 10) {
        let h = HeapHandle::new().expect("heap");
        let reused = core::ptr::eq(h.as_heap(), addr);
        heaps.push(h);
        if reused {
            break;
        }
    }
    let last = std::sync::Arc::new(heaps.pop().expect("a heap"));
    step2_tx.send(last.clone()).unwrap();
    t.join().unwrap();
    std::sync::Arc::into_inner(last)
        .expect("the last handle")
        .delete();
    for h in heaps {
        // SAFETY: no block of these heaps is live.
        unsafe { h.destroy() };
    }
}

/// A C handle goes out and back; a deleted heap's handle and stray
/// pointers fail the cookie check (the reporting checks abort on
/// `EFAULT` in debug builds, as upstream's), and the main heap cannot be
/// taken as a handle.
#[test]
fn heap_handles_round_trip_and_are_checked() {
    setup();
    let h = HeapHandle::new().expect("heap");
    let raw = h.into_raw();
    // SAFETY: a live heap's handle.
    let heap = unsafe { heap_from_ptr(raw.as_ptr()) }.expect("valid");
    assert!(core::ptr::eq(heap, raw.as_ptr()));
    assert!(heap.handle_is_valid());
    // SAFETY: as above, taken back once.
    let h = unsafe { HeapHandle::from_raw(raw.as_ptr()) }.expect("valid");
    // A heap another thread keeps alive after its delete: its handle is
    // invalid, its memory still readable.
    let (go, wait) = mpsc::channel::<()>();
    let (tx, rx) = mpsc::channel::<()>();
    let h = std::sync::Arc::new(h);
    let h2 = h.clone();
    let t = thread::spawn(move || {
        // SAFETY: just allocated, freed once.
        unsafe { free(h2.malloc(8)) };
        drop(h2);
        tx.send(()).unwrap();
        wait.recv().unwrap();
    });
    rx.recv().unwrap();
    while std::sync::Arc::strong_count(&h) > 1 {
        thread::yield_now();
    }
    std::sync::Arc::into_inner(h)
        .expect("the last handle")
        .delete();
    // SAFETY: the deleted heap's memory is alive until the thread exits.
    assert!(!unsafe { heap_ptr_is_valid(raw.as_ptr()) });
    go.send(()).unwrap();
    t.join().unwrap();
    // Readable memory that is no heap, and null.
    let mut junk = [0usize; core::mem::size_of::<Heap>() / core::mem::size_of::<usize>() + 1];
    // SAFETY: word-aligned storage for a Heap, including the atomic cookie.
    assert!(!unsafe { heap_ptr_is_valid(junk.as_mut_ptr().cast()) });
    // SAFETY: null.
    assert!(!unsafe { heap_ptr_is_valid(core::ptr::null()) });
    // The main heap is a valid heap, not a handle to delete.
    let main = super::heap_main();
    // SAFETY: a live heap.
    assert!(unsafe { heap_from_ptr(main) }.is_some());
    // SAFETY: as above.
    assert!(unsafe { HeapHandle::from_raw(core::ptr::from_ref(main).cast_mut()) }.is_none());
}

/// `mi_heap_of`, `mi_heap_contains`, `mi_any_heap_contains`.
#[test]
fn heap_of_and_contains() {
    setup();
    thread::spawn(|| {
        let h = HeapHandle::new().expect("heap");
        let p = h.malloc(40);
        let q = malloc(40);
        // SAFETY: live blocks, a stack address and null.
        unsafe {
            assert!(core::ptr::eq(
                heap_of(p).expect("a heap").as_ptr(),
                h.as_heap()
            ));
            assert!(core::ptr::eq(
                heap_of(q).expect("a heap").as_ptr(),
                heap_main()
            ));
            assert!(heap_contains(h.as_heap(), p));
            assert!(!heap_contains(h.as_heap(), q));
            assert!(heap_contains(heap_main(), q));
            let local = 0u8;
            assert!(heap_of(&raw const local).is_none());
            assert!(heap_of(core::ptr::null()).is_none());
        }
        assert!(any_heap_contains(p));
        assert!(any_heap_contains(q));
        assert!(!any_heap_contains(core::ptr::null()));
        // SAFETY: allocated above, freed once.
        unsafe {
            free(p);
            free(q);
        }
        h.delete();
    })
    .join()
    .unwrap();
}

/// `mi_heap_set_numa_affinity` stores the node, modulo the node count;
/// a negative node is none. `mi_heap_new_in_arena` records the arena.
#[test]
fn heap_numa_affinity_and_exclusive_arena() {
    setup();
    let h = HeapHandle::new().expect("heap");
    assert_eq!(h.as_heap().numa_node(), -1);
    assert!(h.as_heap().exclusive_arena().is_none());
    heap_set_numa_affinity(h.as_heap(), 0);
    assert_eq!(h.as_heap().numa_node(), 0);
    let count = isize::try_from(numa_node_count()).unwrap();
    heap_set_numa_affinity(h.as_heap(), i32::try_from(count).unwrap());
    assert_eq!(h.as_heap().numa_node(), 0);
    heap_set_numa_affinity(h.as_heap(), -3);
    assert_eq!(h.as_heap().numa_node(), -1);
    h.delete();
    for (n, d) in [(0, 1), (7, 3), (9, 3), (u32::MAX as usize, 7), (5, 8)] {
        assert_eq!(rem(n, d), n % d, "{n} % {d}");
    }
    // An arena of the main subprocess.
    let p = malloc(64);
    let arena = crate::arena::subproc_main()
        .arena_from_index(0)
        .expect("an arena");
    let h = HeapHandle::new_in_arena(Some(arena)).expect("heap");
    assert!(core::ptr::eq(
        h.as_heap().exclusive_arena().expect("the arena"),
        arena
    ));
    h.delete();
    // SAFETY: allocated above, freed once.
    unsafe { free(p) };
}

/// `mi_heap_main` is the main heap of the thread's subprocess.
#[test]
fn heap_main_is_the_subprocess_main_heap() {
    thread::spawn(|| {
        assert!(core::ptr::eq(super::heap_main(), heap_main()));
        let id = crate::subproc::subproc_new().expect("a subprocess");
        let other = thread::spawn(move || {
            assert!(crate::subproc::subproc_add_current_thread(id));
            let main = super::heap_main();
            assert!(!core::ptr::eq(main, heap_main()));
            assert!(main.is_main());
            assert!(main.handle_is_valid());
            // SAFETY: just allocated, freed once.
            unsafe { free(malloc(8)) };
            thread_done();
        });
        other.join().unwrap();
        // SAFETY: nothing of the subprocess is used after.
        assert!(unsafe { crate::subproc::subproc_destroy(id) });
    })
    .join()
    .unwrap();
}

/// A huge block freed by another thread frees its page.
#[test]
fn huge_remote_free() {
    setup();
    let size = crate::page::LARGE_MAX_OBJ_SIZE + 4096;
    let b = blk(malloc(size));
    fill(b.0, 64, 1);
    thread::spawn(move || free_blk(b)).join().unwrap();
}

/// Allocations and frees of a heap are counted once its pages are
/// collected: blocks, bytes and pages.
#[test]
fn counts_after_alloc_and_free() {
    std::thread::spawn(|| {
        const N: usize = 100;
        let heap = HeapHandle::new().expect("a heap");
        let ps: Vec<*mut u8> = (0..N).map(|_| heap.malloc(64)).collect();
        assert!(ps.iter().all(|p| !p.is_null()));
        let page = page_of_ptr(ps[0]);
        let bsize = page.usable_block_size();
        let bin = crate::page::bin(bsize);
        let page_bin = crate::pages::page_stats_bin(page);
        // One page, or a few on the small pages of a fixed region.
        let pages = ps
            .iter()
            .map(|&p| page_area_of(p))
            .collect::<HashSet<_>>()
            .len() as i64;
        heap.collect(false);
        let s = heap.stats_get();
        assert_eq!(s.pages.current, pages);
        assert_eq!(s.page_bins[page_bin].current, pages);
        assert!(s.pages_extended.total >= 1);
        if crate::stats::STATS {
            assert_eq!(s.malloc_count.total, N as i64);
            assert_eq!(s.allocated.current, (N * bsize) as i64);
            assert_eq!(s.malloc_bins[bin].current, N as i64);
            assert_eq!(s.free_count.total, 0);
        } else {
            assert_eq!(s.malloc_count.total, 0);
        }
        for p in ps {
            // SAFETY: a live block, freed once.
            unsafe { free(p) };
        }
        heap.collect(false);
        let s = heap.stats_get();
        assert_eq!(s.pages.current, 0);
        assert_eq!(s.page_bins[page_bin].current, 0);
        if crate::stats::STATS {
            assert_eq!(s.free_count.total, N as i64);
            assert_eq!(s.freed.total, (N * bsize) as i64);
            assert_eq!(s.allocated.current, 0);
            assert_eq!(s.allocated.peak, (N * bsize) as i64);
            assert_eq!(s.malloc_bins[bin].current, 0);
        }
        heap.delete();
    })
    .join()
    .expect("thread");
}

/// A thread's statistics move into the heap when it exits; its blocks,
/// still live, stay counted.
#[test]
fn stats_merge_when_a_thread_exits() {
    std::thread::spawn(|| {
        const N: usize = 40;
        let heap = HeapHandle::new().expect("a heap");
        let bsize = std::thread::scope(|s| {
            s.spawn(|| {
                let ps: Vec<*mut u8> = (0..N).map(|_| heap.malloc(200)).collect();
                assert!(ps.iter().all(|p| !p.is_null()));
                let bsize = page_of_ptr(ps[0]).usable_block_size();
                // Half freed by their thread, half left live.
                for &p in &ps[N / 2..] {
                    // SAFETY: a live block of this thread, freed once.
                    unsafe { free(p) };
                }
                bsize
            })
            .join()
            .expect("allocating thread")
        });
        // The thread is gone, its theap with it: what it counted is the
        // heap's.
        let s = heap.stats_get();
        assert!(s.pages.total >= 1);
        if crate::stats::STATS {
            assert_eq!(s.malloc_count.total, N as i64);
            assert_eq!(s.free_count.total, (N / 2) as i64);
            assert_eq!(s.allocated.current, (N / 2 * bsize) as i64);
        }
        // SAFETY: the blocks left live are never used.
        unsafe { heap.destroy() };
    })
    .join()
    .expect("thread");
}

/// `stats_get` sums the subprocess and its heaps.
#[test]
fn stats_get_sums_the_heaps() {
    std::thread::spawn(|| {
        let heap = HeapHandle::new().expect("a heap");
        let p = heap.malloc(1000);
        heap.collect(false);
        let h = heap.stats_get();
        assert_eq!(h.pages.current, 1);
        // Other tests' threads count meanwhile: only what this one holds
        // is certain.
        let all = crate::stats::stats_get();
        assert!(all.heaps.current >= 1);
        assert!(all.theaps.current >= 2);
        assert!(all.threads.current >= 1);
        // SAFETY: the live block, freed once.
        unsafe { free(p) };
        heap.delete();
    })
    .join()
    .expect("thread");
}

/// A heap of an exclusive arena takes its pages from that arena only:
/// small, medium and singleton pages, and the abandoned pages it reclaims
/// (found in the exclusive arena, which no other request may use); a
/// request the arena cannot hold fails rather than go elsewhere. Run in a
/// subprocess of its own, whose arenas go with it.
#[test]
#[cfg_attr(miri, ignore)]
fn a_heap_of_an_exclusive_arena_stays_in_it() {
    use crate::arena::{
        ARENA_MIN_SIZE, arena_area, arena_contains, arena_from_id, reserve_os_memory_ex,
    };
    use crate::subproc::{
        subproc_add_current_thread, subproc_current, subproc_destroy, subproc_new,
    };
    setup();
    thread::spawn(|| {
        let id = subproc_new().expect("a subprocess");
        assert!(subproc_add_current_thread(id));
        let sp = subproc_current();
        // Room for every size below, a 1 MiB block included: the fixed
        // geometry's smallest arena is a few slices.
        let size = ARENA_MIN_SIZE.max(4 << 20);
        let arena_id = reserve_os_memory_ex(sp, size, false, false, true).expect("an arena");
        let (_, arena_size) = arena_area(sp, arena_id).expect("the area");
        let arena = arena_from_id(sp, arena_id).expect("the arena");
        let plain = HeapHandle::new().expect("a heap");
        let h = HeapHandle::new_in_arena(Some(arena)).expect("a heap");
        let mut v = Vec::new();
        for size in [16, 3000, 100_000, 1 << 20] {
            let p = h.malloc(size);
            assert!(
                arena_contains(sp, arena_id, p),
                "size {size} outside the arena"
            );
            v.push(blk(p));
        }
        // An aligned block, and a block of the plain heap and of the main
        // heap: the latter two never in the exclusive arena.
        let a = h.malloc_aligned(256, 4096);
        assert!(arena_contains(sp, arena_id, a) && a.addr().is_multiple_of(4096));
        v.push(blk(a));
        let q = plain.malloc(16);
        let m = malloc(16);
        assert!(!arena_contains(sp, arena_id, q) && !arena_contains(sp, arena_id, m));
        // Larger than the arena: refused, not taken from the OS.
        assert!(h.malloc(arena_size).is_null());

        // An abandoned page is reclaimed from the exclusive arena.
        // Another thread of the subprocess leaves one behind.
        let keep = thread::scope(|s| {
            s.spawn(|| {
                assert!(subproc_add_current_thread(id));
                let keep = blk(h.malloc(48));
                h.release();
                keep
            })
            .join()
            .unwrap()
        });
        let keep = keep.0;
        let page = page_area_of(keep);
        let again = h.malloc(48);
        assert_eq!(
            page_area_of(again),
            page,
            "the abandoned page was not reclaimed"
        );
        v.extend([blk(keep), blk(again)]);

        // Fill the arena: every block stays in it, until none fits.
        let mut n = 0;
        loop {
            let p = h.malloc(64 * 1024);
            if p.is_null() {
                break;
            }
            assert!(arena_contains(sp, arena_id, p));
            v.push(blk(p));
            n += 1;
            assert!(
                n < arena_size / (64 * 1024),
                "more blocks than the arena holds"
            );
        }
        v.into_iter().for_each(free_blk);
        // SAFETY: test blocks, each freed once.
        unsafe {
            free(q);
            free(m);
        }
        h.delete();
        plain.delete();
        thread_done();
        // SAFETY: no thread uses the subprocess any more, nor anything of it.
        assert!(unsafe { subproc_destroy(id) });
    })
    .join()
    .unwrap();
}
