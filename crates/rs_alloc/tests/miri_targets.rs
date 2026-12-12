//! Small cases aimed at the invariants the core's `unsafe` carries (a
//! page's free lists against the remote frees of its thread-free list,
//! interior pointers resolved through the page map, the pages a heap moves
//! or a thread abandons), sized for Miri under Stacked and Tree Borrows.
//! Native runs are smoke tests.

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::Arc;

use rs_alloc::tooling::geometry::ARENA_SLICE_SIZE;
use rs_alloc::tooling::mimalloc::{self as mi, LiveBlock};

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

/// The owner pops, pushes and collects a page's lists (`free`,
/// `local_free`, `used`) while another thread CASes blocks of the same page
/// onto `xthread_free` and reads its keys.
#[test]
fn page_lists_owner_and_remote_cas_interleave() {
    const SIZE: usize = 48;
    let n = rounds(24, 2000);
    let blocks: Vec<*mut u8> = (0..n).map(|_| mi::malloc(SIZE)).collect();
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
                mi::free(b.0);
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
        let p = mi::malloc(SIZE);
        assert!(!p.is_null());
        // SAFETY: a fresh block of SIZE bytes.
        unsafe { p.write_bytes(0xa5, SIZE) };
        live.push(p);
        if i % 3 == 2 {
            // SAFETY: live, freed once.
            unsafe { mi::free(live.swap_remove(0)) };
        }
        i += 1;
        std::thread::yield_now();
    }
    t.join().unwrap();
    mi::collect(false);
    for (_, p) in mine {
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
    }
    for p in live {
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
    }
    mi::collect(true);
}

/// A page of a heap that is not the main one: the owner's local frees and
/// the remote frees (onto the page's thread-free list) both reach it, its
/// heap collects them, and its delete moves the page to the main heap.
#[test]
fn a_heaps_page_takes_local_and_remote_frees() {
    let heap = mi::Heap::new().expect("heap");
    let a = heap.malloc(40);
    let b = heap.malloc(40);
    let c = heap.malloc(40);
    assert!(!a.is_null() && !b.is_null() && !c.is_null());
    // SAFETY: each block is freed once.
    unsafe {
        // Local free into a page of `heap` while the default theap is
        // another.
        mi::free(a);
        let sent = [Sent(b), Sent(c)];
        std::thread::spawn(move || {
            for s in sent {
                mi::free(s.0);
            }
        })
        .join()
        .unwrap();
    }
    heap.collect(true);
    let d = heap.malloc(40);
    assert!(!d.is_null());
    // SAFETY: live, freed once after the delete moved its page.
    unsafe {
        d.write(0x3c);
        heap.delete();
        mi::free(d);
    }
}

/// Blocks aligned above a slice (`MI_PAGE_MAX_OVERALLOC_ALIGN`) are huge
/// pages placed so that the block starts at the alignment: the page map
/// resolves the block, an interior pointer and a remote free to that page.
#[test]
fn a_huge_alignment_resolves_to_its_page() {
    for align in [2 * ARENA_SLICE_SIZE, 8 * ARENA_SLICE_SIZE] {
        let p = mi::malloc_aligned(1000, align);
        assert!(!p.is_null());
        assert_eq!(p.addr() % align, 0);
        assert!(mi::any_heap_contains(p) && mi::any_heap_contains(p.wrapping_add(999)));
        // SAFETY: a live block of at least 1000 bytes; freed once below.
        unsafe {
            assert!(mi::usable_size(p) >= 1000);
            assert!(mi::usable_size(p.add(999)) >= 1);
            p.write_bytes(0x11, 1000);
            *p.add(999) = 0x22;
        }
        // Freed from another thread: the remote path resolves the page too.
        let s = Sent(p);
        std::thread::spawn(move || {
            let s = s;
            // SAFETY: live, freed once.
            unsafe { mi::free(s.0) };
        })
        .join()
        .unwrap();
        let q = mi::malloc_aligned(64, align);
        assert!(!q.is_null());
        // SAFETY: live, moved once, the result freed once.
        unsafe {
            let r = mi::realloc_aligned(LiveBlock::from_raw(q), 3000, align);
            assert!(!r.is_null());
            assert_eq!(r.addr() % align, 0);
            mi::free(r);
        }
    }
    mi::collect(true);
}

/// Several threads push blocks of one page of one heap: the thread-free
/// chain's successor is rebuilt from the old head's address with the pushed
/// block's provenance, which holds because both are blocks of one page.
#[test]
fn thread_free_chain_from_many_threads() {
    const SIZE: usize = 24;
    let n = rounds(16, 400);
    let blocks: Vec<AtomicPtr<u8>> = (0..n).map(|_| AtomicPtr::new(mi::malloc(SIZE))).collect();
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
                    unsafe { mi::free(b.load(Ordering::Relaxed)) };
                }
            })
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
    // The owner collects the chain and reuses the blocks.
    mi::collect(false);
    let again: Vec<_> = (0..n).map(|_| mi::malloc(SIZE)).collect();
    for p in again {
        assert!(!p.is_null());
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
    }
}

/// A heap's theap released (`mi_thread_heap_release`): its pages are
/// abandoned while the thread lives on. A free from this thread into one
/// goes to the abandoned page (or reclaims it), and the heap is deleted.
#[test]
fn local_free_into_a_page_abandoned_on_this_thread() {
    let heap = mi::Heap::new().expect("heap");
    let blocks: Vec<*mut u8> = (0..4).map(|_| heap.malloc(72)).collect();
    assert!(blocks.iter().all(|p| !p.is_null()));
    // The thread keeps its main theap.
    // SAFETY: allocated and freed here.
    unsafe { mi::free(mi::malloc(72)) };
    heap.release();
    for p in blocks {
        // SAFETY: live, freed once, after the release.
        unsafe {
            p.write(0x3c);
            mi::free(p);
        }
    }
    heap.delete();
    let p = mi::malloc(72);
    assert!(!p.is_null());
    // SAFETY: live, freed once.
    unsafe { mi::free(p) };
    mi::collect(true);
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
        let p = mi::malloc(size).cast::<Padded>();
        assert!(!p.is_null());
        // SAFETY: a live block of at least 16 bytes, word-aligned; freed
        // once.
        unsafe {
            p.write(Padded { tag: 1, value: 2 });
            mi::free(p.cast());
        }
    }
    let q = mi::malloc_aligned(64, 64).cast::<core::mem::MaybeUninit<u64>>();
    assert!(!q.is_null());
    // SAFETY: live, 64 bytes; freed once.
    unsafe {
        q.write(core::mem::MaybeUninit::uninit());
        mi::free(q.cast());
    }
}

/// Threads read the usable size of one live block at once, at its start
/// and at an interior (aligned-at) pointer: reads, not holds.
#[test]
fn usable_size_read_from_many_threads() {
    let n = rounds(40, 4000);
    let a = mi::malloc(40);
    let b = mi::malloc_aligned_at(100, 64, 8);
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
                        sum += unsafe { mi::usable_size(s.0) };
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
        mi::free(a);
        mi::free(b);
    }
}
