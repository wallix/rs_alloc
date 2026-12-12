//! Unit tests of the visitors: what a visit shows of a theap, a heap and
//! its abandoned pages, a visitor that frees or allocates, the refusals
//! within a visit, another thread's pages, and the heaps of a subprocess.

#![cfg(test)]

use std::collections::HashSet;
use std::sync::mpsc;
use std::thread;

use super::*;
use crate::alloc::{free, malloc};
use crate::heap::HeapHandle;
use crate::theap::{theap_main, thread_done};

/// Scale a count down under Miri.
const fn scaled(n: usize, miri: usize) -> usize {
    if cfg!(miri) { miri } else { n }
}

/// A block's address as a `Send` value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Blk(*mut u8);
// SAFETY: test blocks are handed between threads on purpose; the
// allocator's free is correct from any thread.
unsafe impl Send for Blk {}

fn free_blk(b: Blk) {
    // SAFETY: each test block is freed once.
    unsafe { free(b.0) };
}

/// The sizes the tests allocate: small, medium, a singleton in an arena,
/// and (by its alignment) a singleton page from the OS.
const SIZES: [usize; 4] = [24, 3000, 200_000, 100];
/// The alignment that sends a block to a page of its own from the OS.
const OS_ALIGN: usize = 1 << 20;

/// Allocate `n` blocks of each of [`SIZES`] from `h`.
fn fill_heap(h: &HeapHandle, n: usize) -> Vec<Blk> {
    let mut v = Vec::new();
    for _ in 0..n {
        for (i, &size) in SIZES.iter().enumerate() {
            let p = if i == 3 {
                h.malloc_aligned(size, OS_ALIGN)
            } else {
                h.malloc(size)
            };
            assert!(!p.is_null());
            v.push(Blk(p));
        }
    }
    v
}

/// The blocks a visit shows, and the areas' sums of `used`, checking that
/// each block is shown once, inside its area.
fn collect(
    visit: impl FnOnce(&mut dyn FnMut(&HeapArea, *mut u8, usize) -> bool) -> bool,
) -> (HashSet<Blk>, usize) {
    let mut blocks = HashSet::new();
    let mut used = 0;
    let mut area_end = (0, 0);
    let ok = visit(&mut |area, block, size| {
        if block.is_null() {
            used += area.used;
            assert!(area.block_size <= area.full_block_size);
            assert!(area.committed <= area.reserved);
            assert!(area.reserved1.is_null());
            let start = area.blocks.addr();
            area_end = (start, start + area.committed);
            assert_eq!(size, area.block_size);
        } else {
            assert!(block.addr() >= area_end.0 && block.addr() < area_end.1);
            assert_eq!(size, area.block_size);
            assert!(blocks.insert(Blk(block)), "a block shown twice");
        }
        true
    });
    assert!(ok);
    (blocks, used)
}

/// A heap's visit shows exactly its blocks in use, arena and OS pages,
/// and the areas count them; without blocks it shows the areas only.
#[test]
fn a_heap_visit_shows_its_blocks() {
    thread::spawn(|| {
        let h = HeapHandle::new().expect("heap");
        let v = fill_heap(&h, scaled(20, 3));
        let (seen, used) = collect(|f| h.visit_blocks(true, f));
        let want: HashSet<Blk> = v.iter().copied().collect();
        assert_eq!(seen, want);
        assert_eq!(used, v.len());
        let (none, used2) = collect(|f| h.visit_blocks(false, f));
        assert!(none.is_empty());
        assert_eq!(used2, v.len());
        // Freed blocks are not shown.
        let (gone, kept) = v.split_at(v.len() / 2);
        gone.iter().copied().for_each(free_blk);
        let (seen, used) = collect(|f| h.visit_blocks(true, f));
        assert_eq!(seen, kept.iter().copied().collect());
        assert_eq!(used, kept.len());
        kept.iter().copied().for_each(free_blk);
        h.delete();
    })
    .join()
    .unwrap();
}

/// A visitor that returns false stops the visit at once.
#[test]
fn a_visitor_stops_the_visit() {
    thread::spawn(|| {
        let h = HeapHandle::new().expect("heap");
        let v = fill_heap(&h, 4);
        let mut calls = 0;
        assert!(!h.visit_blocks(true, |_, b, _| {
            calls += 1;
            b.is_null()
        }));
        assert_eq!(calls, 2); // the first area, then its first block
        v.into_iter().for_each(free_blk);
        h.delete();
    })
    .join()
    .unwrap();
}

/// Whether the page of `p`, a live block, is the calling thread's. A theap
/// abandons a full page past the `page_full_retain` it keeps per bin, and
/// may have reclaimed a nearly full page of another thread's: a visit of
/// the theap does not show the blocks of an abandoned page.
fn owned(p: *mut u8) -> bool {
    crate::page_map::safe_ptr_page(p).is_some_and(|pg| {
        // SAFETY: the page of a live block of the test stays registered.
        unsafe { pg.as_ref() }.thread_id() == crate::theap::thread_id()
    })
}

/// The calling thread's theap shows the blocks of its pages; an empty
/// theap is not visited.
#[test]
fn a_theap_visit_shows_the_threads_blocks() {
    thread::spawn(|| {
        let mine: Vec<Blk> = (0..scaled(300, 20))
            .map(|i| Blk(malloc(8 + i % 300)))
            .collect();
        let theap = theap_main();
        let (seen, _) = collect(|f| theap_visit_blocks(theap, true, &mut |_, a, b, n| f(a, b, n)));
        assert!(mine.iter().all(|b| seen.contains(b) || !owned(b.0)));
        assert!(mine.iter().any(|b| seen.contains(b)));
        let (seen2, _) = collect(|f| crate::mimalloc::theap_visit_blocks(true, f));
        // The thread's other blocks (the test harness's) may change between
        // the visits.
        assert!(mine.iter().all(|b| seen2.contains(b) || !owned(b.0)));
        mine.into_iter().for_each(free_blk);
    })
    .join()
    .unwrap();
    // A thread that has not allocated has no theap to visit.
    thread::spawn(|| {
        assert!(!theap_visit_blocks(
            theap_main(),
            true,
            &mut |_, _, _, _| true
        ));
    })
    .join()
    .unwrap();
}

/// A visitor may free every block it is shown, the last block of a page
/// (which frees the page) and blocks it was not shown yet: none is shown
/// after it is freed, and the heap is sound after.
#[test]
fn a_visitor_frees_blocks() {
    thread::spawn(|| {
        let h = HeapHandle::new().expect("heap");
        let v = fill_heap(&h, scaled(30, 3));
        let mut pending: HashSet<Blk> = v.iter().copied().collect();
        let mut freed = HashSet::new();
        assert!(h.visit_blocks(true, |_, b, _| {
            if b.is_null() {
                return true;
            }
            let b = Blk(b);
            assert!(!freed.contains(&b), "a freed block was shown");
            assert!(pending.remove(&b));
            free_blk(b);
            freed.insert(b);
            // And one not shown yet.
            if let Some(&other) = pending.iter().next() {
                pending.remove(&other);
                free_blk(other);
                freed.insert(other);
            }
            true
        }));
        // A page the visitor frees ends the walk of its queue: what is left
        // was not shown, and is freed here.
        pending.into_iter().for_each(free_blk);
        let (seen, used) = collect(|f| h.visit_blocks(true, f));
        assert!(seen.is_empty() && used == 0);
        h.delete();
    })
    .join()
    .unwrap();
}

/// A visitor may allocate in the heap it visits; what it allocates is
/// valid, and a later visit shows it.
#[test]
fn a_visitor_allocates() {
    thread::spawn(|| {
        let h = HeapHandle::new().expect("heap");
        let mut v = fill_heap(&h, scaled(10, 2));
        let mut extra = Vec::new();
        assert!(h.visit_blocks(true, |_, b, n| {
            if !b.is_null() && extra.len() < 200 {
                let p = h.malloc(n);
                assert!(!p.is_null());
                // SAFETY: a fresh block of `n` bytes.
                unsafe { p.write_bytes(0x5a, n) };
                extra.push(Blk(p));
            }
            true
        }));
        v.extend(extra);
        let (seen, _) = collect(|f| h.visit_blocks(true, f));
        assert_eq!(seen, v.iter().copied().collect());
        v.into_iter().for_each(free_blk);
        h.delete();
    })
    .join()
    .unwrap();
}

/// Within a visit, what ends the thread's use of a heap is refused; the
/// heap and the thread work on after.
#[test]
fn a_visit_refuses_to_end_a_heap() {
    thread::spawn(|| {
        let h = HeapHandle::new().expect("heap");
        let v = fill_heap(&h, 1);
        let other = HeapHandle::new().expect("heap").into_raw().as_ptr();
        let mut calls = 0;
        assert!(h.visit_blocks(true, |_, _, _| {
            calls += 1;
            h.release();
            thread_done();
            // SAFETY: a heap of this test, live (its delete is refused).
            unsafe { HeapHandle::from_raw(other) }
                .expect("live")
                .delete();
            true
        }));
        assert!(calls > 0);
        // The theap is still there: the blocks too.
        let (seen, _) = collect(|f| h.visit_blocks(true, f));
        assert_eq!(seen, v.iter().copied().collect());
        let p = h.malloc(32);
        assert!(!p.is_null());
        free_blk(Blk(p));
        v.into_iter().for_each(free_blk);
        // SAFETY: as above: the refused delete left the heap.
        unsafe { HeapHandle::from_raw(other) }
            .expect("the heap")
            .delete();
        h.delete();
    })
    .join()
    .unwrap();
}

/// The abandoned pages of a heap (its thread released it) are shown by an
/// abandoned visit and by a heap visit, each page claimed while shown; a
/// visitor may free their blocks, and the pages are reclaimed after.
#[test]
fn abandoned_pages_are_visited() {
    let h = std::sync::Arc::new(HeapHandle::new().expect("heap"));
    let h2 = h.clone();
    let v = thread::spawn(move || {
        let v = fill_heap(&h2, scaled(10, 2));
        h2.release();
        v
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        let want: HashSet<Blk> = v.iter().copied().collect();
        let (seen, used) = collect(|f| h.visit_abandoned_blocks(true, f));
        assert_eq!(seen, want);
        assert_eq!(used, v.len());
        let (seen, _) = collect(|f| h.visit_blocks(true, f));
        assert_eq!(seen, want);
        // Free half of them from within the visit.
        let mut i = 0;
        assert!(h.visit_abandoned_blocks(true, |_, b, _| {
            if !b.is_null() {
                i += 1;
                if i % 2 == 0 {
                    free_blk(Blk(b));
                }
            }
            true
        }));
        let (left, _) = collect(|f| h.visit_abandoned_blocks(true, f));
        assert_eq!(left.len(), v.len() - i / 2);
        assert!(left.is_subset(&want));
        // An allocation reclaims an abandoned page: no longer abandoned.
        let p = h.malloc(SIZES[0]);
        let (after, _) = collect(|f| h.visit_abandoned_blocks(true, f));
        assert!(after.len() <= left.len());
        free_blk(Blk(p));
        left.into_iter().for_each(free_blk);
        let h = std::sync::Arc::into_inner(h).expect("the last handle");
        h.delete();
    })
    .join()
    .unwrap();
}

/// Another thread's pages: skipped by the visit of the pages this thread
/// may read (but its abandoned full pages), shown by the full visit while
/// that thread waits.
#[test]
fn another_threads_pages() {
    let h = std::sync::Arc::new(HeapHandle::new().expect("heap"));
    let (tx, rx) = mpsc::channel::<Vec<Blk>>();
    let (go, hold) = mpsc::channel::<()>();
    let h2 = h.clone();
    let t = thread::spawn(move || {
        let v = fill_heap(&h2, scaled(10, 2));
        tx.send(v.clone()).unwrap();
        hold.recv().unwrap();
        v.into_iter().for_each(free_blk);
        h2.release();
    });
    let v = rx.recv().unwrap();
    // Only the abandoned (full) pages, which the visit claims.
    let (seen, _) = collect(|f| h.visit_blocks(true, f));
    let want: HashSet<Blk> = v.iter().copied().collect();
    assert!(seen.is_subset(&want) && seen.len() < want.len());
    // SAFETY: the other thread waits on the channel, and its allocations
    // were sent (so ordered) before.
    let (all, used) = collect(|f| unsafe { h.visit_blocks_all(true, f) });
    assert_eq!(all, v.iter().copied().collect());
    assert_eq!(used, v.len());
    go.send(()).unwrap();
    t.join().unwrap();
    let h = std::sync::Arc::into_inner(h).expect("the last handle");
    h.delete();
}

/// The heaps of a subprocess: newest first, the main heap last; a heap made
/// by the visitor is not shown, its delete within the visit is refused, and
/// another thread's delete waits for the visit to end.
#[test]
fn a_subprocess_visit_shows_its_heaps() {
    use crate::subproc::{subproc_add_current_thread, subproc_destroy, subproc_new};
    thread::spawn(|| {
        let id = subproc_new().expect("a subprocess");
        assert!(subproc_add_current_thread(id));
        let heaps: Vec<HeapHandle> = (0..3).map(|_| HeapHandle::new().expect("heap")).collect();
        let p = heaps[1].malloc(64);
        let mut seen = Vec::new();
        assert!(crate::mimalloc::subproc_visit_heaps(id, |heap| {
            seen.push(ptr::from_ref(heap).addr());
            true
        }));
        let mut want: Vec<usize> = heaps
            .iter()
            .rev()
            .map(|h| ptr::from_ref(h.heap()).addr())
            .collect();
        let main = crate::subproc::subproc_current().heap_main();
        want.push(ptr::from_ref(main).addr());
        assert_eq!(seen, want);
        // A heap's blocks, through the subprocess visit.
        let mut blocks = 0;
        crate::mimalloc::subproc_visit_heaps(id, |heap| {
            heap.visit_blocks(true, |_, b, _| {
                blocks += usize::from(!b.is_null());
                true
            })
        });
        assert!(blocks >= 1);

        // Made within the visit: not shown, and its delete refused there.
        let mut made = None;
        let mut count = 0;
        crate::mimalloc::subproc_visit_heaps(id, |_| {
            count += 1;
            if made.is_none() {
                let h = HeapHandle::new().expect("heap").into_raw().as_ptr();
                // SAFETY: the heap just made, live.
                unsafe { HeapHandle::from_raw(h) }.expect("live").delete();
                made = Some(h);
            }
            true
        });
        assert_eq!(count, want.len());

        // Another thread deletes a heap during the visit: it waits.
        let [a, b, c]: [HeapHandle; 3] = heaps.try_into().ok().expect("three heaps");
        let (go, hold) = mpsc::channel::<()>();
        let (sent, done) = mpsc::channel::<()>();
        let deleter = thread::spawn(move || {
            hold.recv().unwrap();
            c.delete();
            sent.send(()).unwrap();
        });
        let mut first = true;
        crate::mimalloc::subproc_visit_heaps(id, |heap| {
            if first {
                first = false;
                go.send(()).unwrap();
                thread::sleep(std::time::Duration::from_millis(20));
                // The delete has not finished: the heap is still listed.
                assert!(done.try_recv().is_err());
            }
            let _ = heap.theap_count();
            true
        });
        done.recv().unwrap();
        deleter.join().unwrap();

        free_blk(Blk(p));
        // SAFETY: the heap made in the visit, whose delete was refused.
        let made = unsafe { HeapHandle::from_raw(made.expect("made")) }.expect("live");
        for h in [a, b, made] {
            h.delete();
        }
        thread_done();
        // SAFETY: no thread uses the subprocess any more.
        assert!(unsafe { subproc_destroy(id) });
    })
    .join()
    .unwrap();
}

/// `mi_heap_area_t`'s layout.
#[test]
fn heap_area_is_the_c_layout() {
    use core::mem::{offset_of, size_of};
    let w = size_of::<usize>();
    assert_eq!(size_of::<HeapArea>(), 7 * w);
    assert_eq!(offset_of!(HeapArea, blocks), 0);
    assert_eq!(offset_of!(HeapArea, reserved), w);
    assert_eq!(offset_of!(HeapArea, committed), 2 * w);
    assert_eq!(offset_of!(HeapArea, used), 3 * w);
    assert_eq!(offset_of!(HeapArea, block_size), 4 * w);
    assert_eq!(offset_of!(HeapArea, full_block_size), 5 * w);
    assert_eq!(offset_of!(HeapArea, reserved1), 6 * w);
}
