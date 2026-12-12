//! Frees from other threads racing with
//! `Heap::delete` must land in the heap's pages before they move to the
//! main heap, or in the moved pages after, and lose nothing.
//!
//! The owning thread fills a heap; a second thread that shared the heap
//! fills its own theap of it and releases it (its pages abandoned in the
//! heap, so that `delete` is allowed). A freer thread then frees every
//! block of both, remote frees into owned and abandoned pages, while the
//! owner deletes the heap; the owner frees its ballast afterwards, into
//! pages now the main heap's. Once all is freed, a forced collect must
//! leave the main heap with no more arena pages than before, and the huge
//! blocks' OS pages unmapped.
//!
//! One test in its own binary: other threads' allocations would change the
//! main heap's page count.

use std::sync::{Arc, Barrier};

use rs_alloc::tooling::arena::subproc_main;
use rs_alloc::tooling::mimalloc as mi;
use rs_alloc::tooling::page_map::safe_ptr_page;

/// Pages of the main heap in the arenas.
fn main_pages() -> usize {
    let sp = subproc_main();
    (0..sp.arenas_get_count())
        .filter_map(|i| sp.arena_from_index(i))
        .map(|a| a.pages().popcount())
        .sum()
}

/// Small blocks kept live in the heap being deleted.
const BALLAST: usize = 2000;

fn alloc(heap: &mi::Heap, size: usize) -> usize {
    let p = heap.malloc(size);
    assert!(!p.is_null());
    // SAFETY: `size` bytes we own.
    unsafe { p.write(1) };
    p as usize
}

fn race(size: usize, per_iter: usize, iters: usize) {
    for it in 0..iters {
        mi::collect(true);
        let before = main_pages();
        let heap = mi::Heap::new().expect("heap");
        let mut blocks: Vec<usize> = (0..per_iter).map(|_| alloc(&heap, size)).collect();
        // Another thread's theap of the heap, released: its pages are
        // abandoned in the heap.
        let shared: Vec<usize> = std::thread::scope(|s| {
            s.spawn(|| {
                let v = (0..per_iter / 2).map(|_| alloc(&heap, size)).collect();
                heap.release();
                v
            })
            .join()
            .unwrap()
        });
        blocks.extend(shared);
        // Collection and page moves walk these live pages, widening the
        // window for a remote free to race the move.
        let ballast: Vec<usize> = (0..BALLAST)
            .map(|i| alloc(&heap, 16 + (i % 400) * 40))
            .collect();
        let huge: Vec<usize> = blocks
            .iter()
            .copied()
            .filter(|_| size > rs_alloc::tooling::page::LARGE_MAX_OBJ_SIZE)
            .collect();
        let barrier = Arc::new(Barrier::new(2));
        let b2 = barrier.clone();
        let freer = std::thread::spawn(move || {
            b2.wait();
            for p in blocks {
                // SAFETY: allocated above, freed once (cross-thread).
                unsafe { mi::free(p as *mut u8) };
            }
        });
        barrier.wait();
        for _ in 0..(it % 50) * 20 {
            std::hint::spin_loop();
        }
        heap.delete();
        freer.join().unwrap();
        for p in ballast {
            // SAFETY: allocated above, freed once (its page is the main
            // heap's now).
            unsafe { mi::free(p as *mut u8) };
        }
        mi::collect(true);
        mi::collect(true);
        assert_eq!(
            main_pages(),
            before,
            "iteration {it}: frees racing heap delete left pages behind"
        );
        for p in huge {
            assert!(
                safe_ptr_page(p as *const u8).is_none(),
                "iteration {it}: a huge page outlived its last free"
            );
        }
    }
}

#[cfg_attr(miri, ignore)] // hundreds of 200 KiB and 33 MiB blocks
#[test]
fn heap_delete_loses_no_racing_remote_free() {
    // Small blocks fill their pages, which move to the full queue.
    race(64, 4096, 300);
    race(200 << 10, 64, 300);
    race(33 << 20, 8, 40);
}
