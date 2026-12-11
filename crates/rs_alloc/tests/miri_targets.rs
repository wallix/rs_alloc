//! Small cases aimed at the invariants the safe abstractions carry
//! (`raw::block` `PageLists`, `raw::remote`, `raw::segment`, `init`'s heap
//! box arithmetic), sized for Miri under Stacked and Tree Borrows. Native
//! runs are smoke tests.

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::Arc;

use rs_alloc::testing::types::SEGMENT_SIZE;
use rs_alloc::testing::{alloc, alloc_aligned, free, heap, init, segment};

/// A raw block, sent to another thread to be freed there.
struct Sent(*mut u8);
// SAFETY: the receiving thread frees the block once and nothing else
// touches it.
unsafe impl Send for Sent {}
// SAFETY: threads that share one only read the block's usable size.
unsafe impl Sync for Sent {}

fn rounds(miri: usize, native: usize) -> usize {
    if cfg!(miri) { miri } else { native }
}

/// The owner pops, pushes and collects a page's lists (`&mut` to its
/// `free`/`local_free`/`used`) while another thread CASes blocks of the same
/// page onto `xthread_free` and reads its keys.
#[test]
fn page_lists_owner_and_remote_cas_interleave() {
    const SIZE: usize = 48;
    let n = rounds(24, 2000);
    let blocks: Vec<*mut u8> = (0..n).map(|_| alloc::malloc(SIZE)).collect();
    assert!(blocks.iter().all(|p| !p.is_null()));
    let (remote, mine): (Vec<_>, Vec<_>) = blocks
        .into_iter()
        .enumerate()
        .partition(|(i, _)| i % 2 == 0);
    let remote: Vec<Sent> = remote.into_iter().map(|(_, p)| Sent(p)).collect();
    let done = Arc::new(AtomicBool::new(false));
    let d = Arc::clone(&done);
    let t = std::thread::spawn(move || {
        for b in remote {
            // SAFETY: a live block of the other thread, freed once.
            unsafe {
                b.0.write(0x5a);
                free::free(b.0);
            }
            std::thread::yield_now();
        }
        d.store(true, Ordering::Release);
    });
    // Churn the same size class until the remote side is done, so the
    // owner's pops and collects race its pushes.
    let mut live = Vec::new();
    let mut i = 0;
    while !done.load(Ordering::Acquire) || i < n {
        let p = alloc::malloc(SIZE);
        assert!(!p.is_null());
        // SAFETY: a fresh block of SIZE bytes.
        unsafe { p.write_bytes(0xa5, SIZE) };
        live.push(p);
        if i % 3 == 2 {
            // SAFETY: live, freed once.
            unsafe { free::free(live.swap_remove(0)) };
        }
        i += 1;
        std::thread::yield_now();
    }
    t.join().unwrap();
    heap::collect(false);
    for (_, p) in mine {
        // SAFETY: live, freed once.
        unsafe { free::free(p) };
    }
    for p in live {
        // SAFETY: live, freed once.
        unsafe { free::free(p) };
    }
    heap::collect(true);
}

/// A page of a heap that is not the default one: its `xheap` names that
/// heap's delayed list, and both the owner's local free (`box_of_xheap`,
/// then the box's heap) and a remote first free (the delayed list itself)
/// go through it.
#[test]
fn xheap_round_trips_to_its_heap_box() {
    let hb = init::create_heap(0, false, 0);
    assert!(!hb.is_null());
    // SAFETY: `hb` is this thread's live heap until `heap_delete`; each
    // block is freed once.
    unsafe {
        let a = alloc::heap_malloc(alloc::heap_of(hb), 40);
        let b = alloc::heap_malloc(alloc::heap_of(hb), 40);
        let c = alloc::heap_malloc(alloc::heap_of(hb), 40);
        assert!(!a.is_null() && !b.is_null() && !c.is_null());
        // Local free into a page of `hb` while the default heap is another.
        free::free(a);
        // Remote frees: the first one claims `DelayedFreeing` and pushes on
        // `hb`'s delayed list through `xheap`.
        let sent = [Sent(b), Sent(c)];
        std::thread::spawn(move || {
            for s in sent {
                free::free(s.0);
            }
        })
        .join()
        .unwrap();
        heap::heap_collect(alloc::heap_of(hb), true);
        let d = alloc::heap_malloc(alloc::heap_of(hb), 40);
        assert!(!d.is_null());
        free::free(d);
        init::heap_delete(hb);
    }
}

/// A block aligned to `SEGMENT_SIZE` (above `BLOCK_ALIGNMENT_MAX`, so a huge
/// segment) can start exactly at `seg + SEGMENT_SIZE`: `ptr_segment` takes
/// `p - 1`, and `segment_page_of` reads the owner table's extra last entry.
#[test]
fn block_at_segment_end_resolves_to_its_page() {
    for align in [SEGMENT_SIZE, 2 * SEGMENT_SIZE] {
        let p = alloc_aligned::malloc_aligned(1000, align);
        assert!(!p.is_null());
        assert_eq!(p.addr() % align, 0);
        let seg = segment::ptr_segment(p);
        assert_eq!(seg.addr(), p.addr() - SEGMENT_SIZE);
        assert!(heap::check_owned(p));
        // SAFETY: a live block of at least 1000 bytes; freed once below.
        unsafe {
            assert!(free::usable_size(p) >= 1000);
            p.write_bytes(0x11, 1000);
            *p.add(999) = 0x22;
        }
        // Freed from another thread: the remote path resolves the page too.
        let s = Sent(p);
        std::thread::spawn(move || {
            let s = s;
            // SAFETY: live, freed once.
            unsafe { free::free(s.0) };
        })
        .join()
        .unwrap();
        let q = alloc_aligned::malloc_aligned(64, align);
        assert!(!q.is_null());
        // SAFETY: live, freed once.
        unsafe {
            let r = alloc_aligned::realloc_aligned(alloc::LiveBlock::from_raw(q), 3000, align);
            assert!(!r.is_null());
            assert_eq!(r.addr() % align, 0);
            free::free(r);
        }
    }
    heap::collect(true);
}

/// Several threads push blocks of one page of one heap: the thread-free
/// chain's successor is rebuilt from the old head's address with the pushed
/// block's provenance, which holds because both are blocks of one page.
#[test]
fn thread_free_chain_from_many_threads() {
    const SIZE: usize = 24;
    let n = rounds(16, 400);
    let blocks: Vec<AtomicPtr<u8>> = (0..n)
        .map(|_| AtomicPtr::new(alloc::malloc(SIZE)))
        .collect();
    assert!(blocks.iter().all(|p| !p.load(Ordering::Relaxed).is_null()));
    let blocks = Arc::new(blocks);
    let next = Arc::new(AtomicUsize::new(0));
    let ts: Vec<_> = (0..3)
        .map(|_| {
            let blocks = Arc::clone(&blocks);
            let next = Arc::clone(&next);
            std::thread::spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(b) = blocks.get(i) else { break };
                    // SAFETY: each index is taken once; live, freed once.
                    unsafe { free::free(b.load(Ordering::Relaxed)) };
                }
            })
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
    // The owner collects the chain and reuses the blocks.
    heap::collect(false);
    let again: Vec<_> = (0..n).map(|_| alloc::malloc(SIZE)).collect();
    for p in again {
        assert!(!p.is_null());
        // SAFETY: live, freed once.
        unsafe { free::free(p) };
    }
}

/// A heap of a tag no other heap of the thread has, deleted: its pages are
/// abandoned while the thread keeps their segment. A local free into one
/// reclaims the page for the freeing thread's heap and frees there
/// (`Heap::reclaim_abandoned_page`, whose result is the heap the block goes
/// to, this one included).
#[test]
fn local_free_into_a_page_abandoned_on_this_thread() {
    let h = init::create_heap(9, false, 0);
    assert!(!h.is_null());
    // SAFETY: `h` is this thread's live heap until `heap_delete`; each block
    // is freed once, after the delete, on this thread.
    unsafe {
        let blocks: Vec<*mut u8> = (0..4)
            .map(|_| alloc::heap_malloc(alloc::heap_of(h), 72))
            .collect();
        assert!(blocks.iter().all(|p| !p.is_null()));
        // Not the default heap: the thread has one before the delete.
        free::free(alloc::malloc(72));
        init::heap_delete(h);
        for p in blocks {
            p.write(0x3c);
            free::free(p);
        }
    }
    let p = alloc::malloc(72);
    assert!(!p.is_null());
    // SAFETY: live, freed once.
    unsafe { free::free(p) };
    heap::collect(true);
}

/// A payload with padding: a typed write leaves its padding bytes
/// uninitialised, here in the block's first word.
#[repr(C)]
struct Padded {
    tag: u8,
    value: u64,
}

/// Frees of blocks whose first word holds uninitialised bytes: a typed
/// write with padding, a never-written block, an aligned one. A free reads
/// only what the allocator wrote (Stacked and Tree Borrows report a read
/// of uninitialised memory otherwise).
#[test]
fn free_of_partly_uninitialised_payloads() {
    for size in [16, 24, 100, 5000] {
        let p = alloc::malloc(size).cast::<Padded>();
        assert!(!p.is_null());
        // SAFETY: a live block of at least 16 bytes, word-aligned; freed
        // once.
        unsafe {
            p.write(Padded { tag: 1, value: 2 });
            free::free(p.cast());
        }
    }
    let q = alloc_aligned::malloc_aligned(64, 64).cast::<core::mem::MaybeUninit<u64>>();
    assert!(!q.is_null());
    // SAFETY: live, 64 bytes; freed once.
    unsafe {
        q.write(core::mem::MaybeUninit::uninit());
        free::free(q.cast());
    }
}

/// Threads read the usable size of one live block at once, at its start
/// and at an interior (aligned-at) pointer: reads, not holds.
#[test]
fn usable_size_read_from_many_threads() {
    let n = rounds(40, 4000);
    let a = alloc::malloc(40);
    let b = alloc_aligned::malloc_aligned_at(100, 64, 8);
    assert!(!a.is_null() && !b.is_null());
    let blocks = Arc::new([Sent(a), Sent(b)]);
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let blocks = Arc::clone(&blocks);
            std::thread::spawn(move || {
                let mut sum = 0;
                for _ in 0..n {
                    for s in blocks.iter() {
                        // SAFETY: live until every reader is joined.
                        sum += unsafe { free::usable_size(s.0) };
                    }
                }
                sum
            })
        })
        .collect();
    for r in readers {
        assert!(r.join().unwrap() >= n * 140);
    }
    // SAFETY: live, freed once, after the readers.
    unsafe {
        free::free(a);
        free::free(b);
    }
}
