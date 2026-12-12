//! A dying thread leaves no page behind that it owns.
//!
//! A thread's end abandons its pages that still hold blocks
//! (`mi_theap_abandon_owned_pages`); a free into an abandoned page may
//! reclaim it into the freeing thread (`page_reclaim_on_free`), and an
//! allocation may claim one (`_mi_arenas_page_try_find_abandoned`). If a
//! thread on its way out reclaimed a page after it abandoned its own, that
//! page would stay owned by a dead thread: out of every abandoned map, never
//! found again, its free blocks lost for the life of the process.
//!
//! The shape: rounds of threads that free blocks the previous round left
//! (cross-thread frees into abandoned pages, which reclaim them), allocate,
//! leave some of their blocks to the next round and leak a few. Once every
//! thread is gone, each page left must be an abandoned one.
//!
//! Own test binary: it reads the process-wide page counts, and the test
//! thread allocates nothing until it has.

use rs_alloc::capi::alloc::malloc;
use rs_alloc::capi::free::free;
use rs_alloc::capi::options::option_set;
use rs_alloc::capi::stats::stats_get;

/// `mi_option_page_reclaim_on_free`.
const PAGE_RECLAIM_ON_FREE: usize = 35;
const ROUNDS: usize = 6;
const PER_ROUND: usize = 4;
const BLOCKS: usize = 256;

/// Free what the last round left, allocate, leave half of the survivors to
/// the next round and leak a few.
fn worker(inherited: Vec<usize>) -> Vec<usize> {
    for p in inherited {
        // SAFETY: a live block the previous round handed over once.
        unsafe { free(p as *mut u8) };
    }
    let mut v = Vec::with_capacity(BLOCKS);
    for i in 0..BLOCKS {
        let n = 64 + (i * 1013) % 8192;
        let p = malloc(n);
        assert!(!p.is_null());
        // SAFETY: n bytes we own; touch so the pages are real.
        unsafe { core::ptr::write_bytes(p, 0x33, n) };
        v.push(p.addr());
    }
    let survivors = v.split_off(BLOCKS / 2);
    for p in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p as *mut u8) };
    }
    let (leaked, handed) = survivors.split_at(4);
    core::mem::forget(leaked.to_vec());
    handed.to_vec()
}

// Miri-ignored: the workers leak on purpose, which Miri's leak checker
// rightly reports.
#[cfg_attr(miri, ignore)]
#[test]
#[allow(
    clippy::needless_collect,
    reason = "the collect spawns every thread of a round before any join: they run together"
)]
fn dying_threads_leave_only_abandoned_pages() {
    // Any thread of the heap reclaims an abandoned page it frees into.
    option_set(PAGE_RECLAIM_ON_FREE, 1);
    let mut handed: Vec<Vec<usize>> = vec![Vec::new(); PER_ROUND];
    for round in 0..=ROUNDS {
        let hs: Vec<_> = handed
            .drain(..)
            .map(|mut inherited| {
                if round == ROUNDS {
                    // The last round only frees.
                    std::thread::spawn(move || {
                        for p in inherited.drain(..) {
                            // SAFETY: a live block handed over once.
                            unsafe { free(p as *mut u8) };
                        }
                        Vec::new()
                    })
                } else {
                    std::thread::spawn(move || worker(inherited))
                }
            })
            .collect();
        // Each thread's survivors go to a thread of the next round, another
        // than the one in the same position.
        handed = hs.into_iter().map(|h| h.join().unwrap()).collect();
        handed.rotate_left(1);
    }

    let s = stats_get();
    println!(
        "pages {} abandoned {} reclaimed on free {} on alloc {}",
        s.pages.current,
        s.pages_abandoned.current,
        s.pages_reclaim_on_free.total,
        s.pages_reclaim_on_alloc.total
    );
    assert!(s.pages.current > 0, "the leaked blocks hold no page");
    assert_eq!(
        s.pages.current, s.pages_abandoned.current,
        "a page outlived its thread without being abandoned"
    );

    // The allocator is still usable, and finds the abandoned pages.
    let keep: Vec<_> = (0..1024).map(|i| malloc(64 + (i * 37) % 8192)).collect();
    assert!(keep.iter().all(|p| !p.is_null()));
    for p in keep {
        // SAFETY: allocated just above, freed once.
        unsafe { free(p) };
    }
}
