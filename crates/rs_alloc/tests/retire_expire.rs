//! A kept empty page ages out (`_mi_page_retire`,
//! `_mi_theap_collect_retired`): it stays in its queue for `MI_RETIRE_CYCLES`
//! (32) retire ticks, one every 1000 trips of the generic path, then is
//! freed.
//!
//! Its own binary: it raises `generic_collect` so only the expiry, not the
//! periodic collect, can free the page.

use rs_alloc::api::free;
use rs_alloc::capi::options::option_set;
use rs_alloc::tooling::mimalloc::Heap;

/// `mi_option_generic_collect`.
const GENERIC_COLLECT: usize = 34;
/// Trips of the generic path between two retire ticks.
const TICK: usize = 1000;
/// `MI_RETIRE_CYCLES`, for a small page.
const RETIRE_CYCLES: usize = 32;
/// A medium size, above `MI_MAX_EXTEND_SIZE` (8 KiB).
const BIG: usize = 9000;

#[test]
#[cfg_attr(miri, ignore)] // tens of thousands of generic-path trips
fn a_kept_empty_page_is_retired_after_its_cycles() {
    option_set(GENERIC_COLLECT, 1_000_000);
    let h = Heap::new().expect("a heap");
    let pages = || h.stats_get().pages.current;
    // A page with a live block, of a size whose free list grows one block
    // at a time (past `MI_MAX_EXTEND_SIZE`; a few under `secure`): each
    // allocation of its other block takes the generic path to collect the
    // block freed last, and the page never empties.
    let live = h.malloc(BIG);
    assert!(!live.is_null());
    // The sole page of its bin empties: kept, not freed.
    let p = h.malloc(64);
    assert!(!p.is_null());
    // SAFETY: live, freed once.
    unsafe { free(p) };
    assert_eq!(pages(), 2, "the emptied page was not kept");
    let mut trips = 0;
    while pages() == 2 && trips < 8 * RETIRE_CYCLES * TICK {
        for _ in 0..100 {
            let q = h.malloc(BIG);
            assert!(!q.is_null());
            // SAFETY: live, freed once.
            unsafe { free(q) };
        }
        trips += 100;
    }
    assert_eq!(
        pages(),
        1,
        "a kept empty page must be freed once its count runs out"
    );
    // A trip takes the generic path at most once.
    assert!(
        trips >= (RETIRE_CYCLES - 1) * TICK,
        "freed after {trips} generic trips, before its {RETIRE_CYCLES} cycles"
    );
    // SAFETY: live, freed once.
    unsafe { free(live) };
    h.delete();
}
