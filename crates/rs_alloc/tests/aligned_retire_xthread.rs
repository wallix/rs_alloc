//! `page_retire` clears `has_aligned` on an empty page that stays in its bin
//! (`_mi_page_retire`), while other threads free into that bin's pages and
//! read the flag to find the start of an interior pointer. The clear is
//! sound only because a page whose blocks are all free has no block left for
//! another thread to free. This hammers that window: one owner fills a bin
//! with over-aligned (interior) blocks and plain ones, hands most of them to
//! freeing threads, frees the rest itself so the page retires and is kept,
//! and reuses it at once. Every other round the owner first waits for the
//! remote frees and collects them, so that its own last free is the one that
//! empties the page and clears the flag, with the freeing threads still
//! running; in the others the frees land in any order. A free that read a
//! stale flag would push an interior pointer onto a free list; the canaries
//! and the alignment of every block handed out again catch it. Run natively,
//! under TSAN (`task nightly:tsan`) and, smaller, under Miri.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use rs_alloc::testing::alloc::malloc;
use rs_alloc::testing::alloc_aligned::malloc_aligned_at;
use rs_alloc::testing::free::{free, usable_size};
use rs_alloc::testing::heap::collect;

const ROUNDS: usize = if cfg!(miri) { 4 } else { 3_000 };
const BATCH: usize = if cfg!(miri) { 6 } else { 48 };
const FREERS: usize = if cfg!(miri) { 2 } else { 3 };
// 100 bytes at 512 + 8 over-allocates into a ~620-byte bin; the plain
// blocks are of that bin too, so both share its pages.
const SIZE: usize = 100;
const ALIGN: usize = 512;
const OFFSET: usize = 8;
const PLAIN: usize = 620;

#[test]
fn aligned_pages_retire_under_cross_thread_frees() {
    let pending = Arc::new(AtomicUsize::new(0));
    let (txs, freers): (Vec<_>, Vec<_>) = (0..FREERS)
        .map(|_| {
            let (tx, rx) = mpsc::channel::<Vec<(usize, u8)>>();
            let pending = pending.clone();
            let h = std::thread::spawn(move || {
                for batch in rx {
                    for (addr, tag) in batch {
                        let p = addr as *mut u8;
                        // SAFETY: a live block the owner sent once; freed
                        // once here.
                        unsafe {
                            assert_eq!(p.read(), tag, "canary lost before a remote free");
                            free(p);
                        }
                        pending.fetch_sub(1, Ordering::Release);
                    }
                }
            });
            (tx, h)
        })
        .unzip();

    for round in 0..ROUNDS {
        let tag = (round as u8) | 1;
        let mut blocks = Vec::with_capacity(2 * BATCH);
        for _ in 0..BATCH {
            let a = malloc_aligned_at(SIZE, ALIGN, OFFSET);
            assert!(!a.is_null());
            assert_eq!((a as usize + OFFSET) % ALIGN, 0, "misaligned block");
            let p = malloc(PLAIN);
            assert!(!p.is_null());
            // SAFETY: fresh live blocks of at least SIZE and PLAIN bytes.
            unsafe {
                assert!(usable_size(a) >= SIZE);
                core::ptr::write_bytes(a, tag, SIZE);
                core::ptr::write_bytes(p, tag, PLAIN);
            }
            blocks.push((a as usize, tag));
            blocks.push((p as usize, tag));
        }
        // Most go to the freeing threads, interleaved by kind; the owner
        // keeps the last few and frees them itself.
        let keep = blocks.split_off(blocks.len() - 4);
        pending.fetch_add(blocks.len(), Ordering::Relaxed);
        for (k, chunk) in blocks.chunks(BATCH / 2).enumerate() {
            txs[(round + k) % FREERS].send(chunk.to_vec()).unwrap();
        }
        if round % 2 == 0 {
            // The remote frees are on the page's thread-free list: take
            // them, so that the owner's last free empties the page.
            while pending.load(Ordering::Acquire) != 0 {
                std::thread::yield_now();
            }
            collect(false);
        }
        for (addr, tag) in keep {
            let p = addr as *mut u8;
            // SAFETY: still live, freed once here.
            unsafe {
                assert_eq!(p.read(), tag);
                free(p);
            }
        }
        // Reuse the bin at once, plain and aligned: blocks must come back
        // whole, in bounds and aligned whatever the flag said when the page
        // retired.
        for _ in 0..4 {
            let p = malloc(PLAIN);
            let a = malloc_aligned_at(SIZE, ALIGN, OFFSET);
            assert!(!p.is_null() && !a.is_null());
            assert_eq!((a as usize + OFFSET) % ALIGN, 0, "misaligned block");
            // SAFETY: fresh live blocks of PLAIN and SIZE bytes, freed once.
            unsafe {
                assert!(usable_size(p) >= PLAIN);
                assert!(usable_size(a) >= SIZE);
                core::ptr::write_bytes(p, 0xEE, PLAIN);
                core::ptr::write_bytes(a, 0xEE, SIZE);
                free(a);
                free(p);
            }
        }
    }
    drop(txs);
    for h in freers {
        h.join().unwrap();
    }
    collect(true);
}
