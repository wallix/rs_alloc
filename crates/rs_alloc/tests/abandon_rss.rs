//! Do ABANDONED pages accumulate under thread churn?
//!
//! A thread's exit frees its empty pages and abandons the pages that still
//! hold a live block; an allocation that needs a page of a bin claims an
//! abandoned page of that bin before it takes a fresh one
//! (`_mi_arenas_page_try_find_abandoned`). Under a churning pool whose
//! threads each leave a few small blocks behind, the abandoned pages must
//! stay about one per concurrent thread: without the reclaim each dead
//! thread would leave a page of its own, resident for the life of the
//! process.
//!
//! Own test binary: it reads the process-wide page counts. The resident
//! set is printed, not asserted (freed pages wait `purge_delay` before they
//! are purged): `cargo test -p rs_alloc --test abandon_rss -- --nocapture`.

use rs_alloc::capi::alloc::malloc;
use rs_alloc::capi::free::free;
use rs_alloc::capi::stats::stats_get;

const ROUNDS: usize = 8;
const PER_ROUND: usize = 8;
const BLOCKS: usize = 512;
/// Small blocks each thread leaves behind, all of one bin.
const LEAKED: usize = 8;

/// The resident set (`smaps_rollup`), 0 where it cannot be read.
fn rss() -> usize {
    std::fs::read_to_string("/proc/self/smaps_rollup")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Rss:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<usize>().ok())
        })
        .map_or(0, |kib| kib * 1024)
}

/// Allocate and free a working set of medium and large blocks, and leave
/// [`LEAKED`] small blocks live: their page is abandoned at the exit.
fn churn_thread() {
    let mut v = Vec::with_capacity(BLOCKS);
    for i in 0..BLOCKS {
        let n = 4096 + (i * 997) % 262_144;
        let p = malloc(n);
        assert!(!p.is_null());
        // SAFETY: n bytes we own; touch so the pages are real.
        unsafe { core::ptr::write_bytes(p, 0x5A, n) };
        v.push(p);
    }
    let leaked: Vec<usize> = (0..LEAKED).map(|_| malloc(64).addr()).collect();
    assert!(leaked.iter().all(|&p| p != 0));
    for p in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
    core::mem::forget(leaked);
}

// Miri-ignored: the threads leak on purpose, which Miri's leak checker
// rightly reports.
#[cfg_attr(miri, ignore)]
#[test]
fn abandoned_pages_do_not_accumulate_across_thread_rounds() {
    println!(
        "{:>5}  {:>15}  {:>8}  {:>10}",
        "round", "pages_abandoned", "reclaims", "rss_kib"
    );
    for w in 0..ROUNDS {
        let hs: Vec<_> = (0..PER_ROUND)
            .map(|_| std::thread::spawn(churn_thread))
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let s = stats_get();
        let abandoned = s.pages_abandoned.current;
        println!(
            "{w:>5}  {abandoned:>15}  {:>8}  {:>10}",
            s.pages_reclaim_on_alloc.total,
            rss() >> 10
        );
        // Each round's threads find the pages the last left: a fresh page
        // only when every abandoned one is claimed or full. Without the
        // reclaim it is one page per dead thread.
        assert!(
            abandoned <= 2 * PER_ROUND as i64,
            "{abandoned} abandoned pages after {} threads each left {LEAKED} small blocks",
            (w + 1) * PER_ROUND
        );
    }
}
