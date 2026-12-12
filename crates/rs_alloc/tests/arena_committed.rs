//! The `committed` statistic follows what an arena commits, slice for
//! slice: a claim counts only the slices that were not committed yet
//! (`_mi_arena_commit`'s `stat_already_committed`), a free without a purge
//! changes nothing, a purge takes off what needs a recommit, and an arena
//! committed up front counts in full once.
//!
//! One test, so that nothing else in the process moves the statistic.

#![cfg(not(miri))] // the statistic is the OS layer's; the mock prim commits nothing

use rs_alloc::api::free;
use rs_alloc::capi::arena::reserve_os_memory_ex;
use rs_alloc::capi::heap::heap_new_in_arena;
use rs_alloc::capi::options::{option_get, option_set};
use rs_alloc::capi::stats::{process_info, stats_get};
use rs_alloc::tooling::geometry::ARENA_SLICE_SIZE;

/// `mi_option_purge_delay`.
const PURGE_DELAY: usize = 15;
const MIB: usize = 1 << 20;
/// An arena of one bitmap chunk: a claim is first fit from its start.
const ARENA: usize = 32 * MIB;
/// Huge blocks, each a singleton page: `A` first, then `B` over its slices.
const A: usize = MIB;
const B: usize = 3 * MIB;
/// What a claim may commit beyond its block, at most: the page's header
/// and, under `secure`, its guard, rounded up to slices, and the page-map
/// entries of the new range. Well below `A`, which a double count adds.
const PAGE_EXTRA: usize = 256 * 1024;

fn committed() -> i64 {
    stats_get().committed.current
}

#[test]
fn committed_counts_each_arena_slice_once() {
    let delay = option_get(PURGE_DELAY);
    // No purge until the test asks for one.
    option_set(PURGE_DELAY, -1);

    let Ok(id) = reserve_os_memory_ex(ARENA, false, false, true) else {
        return; // no arenas on this target
    };
    let h = heap_new_in_arena(id).expect("a heap in the arena");
    let a = h.malloc(A);
    assert!(!a.is_null());
    let before = committed();
    // SAFETY: live, freed once.
    unsafe { free(a) };
    assert_eq!(
        committed(),
        before,
        "a free without a purge changed the count"
    );

    // B's claim starts over A's committed slices: only the rest is new.
    let b = h.malloc(B);
    assert!(!b.is_null());
    assert!(
        b.addr().abs_diff(a.addr()) < ARENA_SLICE_SIZE,
        "B ({b:?}) was not placed over A's slices ({a:?})"
    );
    let delta = (committed() - before) as usize;
    assert!(
        delta <= B + PAGE_EXTRA - A,
        "a claim counted {delta} bytes: A's committed slices were counted again"
    );
    assert!(
        delta >= B - A - PAGE_EXTRA,
        "a claim counted only {delta} bytes"
    );
    let live = committed();
    // SAFETY: live, freed once.
    unsafe { free(b) };
    assert_eq!(
        committed(),
        live,
        "a free without a purge changed the count"
    );

    // A purge takes off what it decommitted (nothing where it only
    // resets); the next claim puts it back, counted once.
    option_set(PURGE_DELAY, 0);
    let b = h.malloc(B);
    assert!(!b.is_null());
    assert_eq!(
        committed(),
        live,
        "a claim of committed slices was counted again"
    );
    // SAFETY: live, freed once.
    unsafe { free(b) };
    let purged = live - committed();
    assert!(
        purged == 0 || purged as usize >= B,
        "a purge took off {purged} bytes"
    );
    let b = h.malloc(B);
    assert!(!b.is_null());
    assert_eq!(committed(), live, "a recommit was counted twice");
    // SAFETY: live, freed once.
    unsafe { free(b) };
    option_set(PURGE_DELAY, -1);
    h.delete();

    // An arena committed up front counts in full, and its slices never
    // again.
    let before = committed();
    let id = reserve_os_memory_ex(ARENA, true, false, true).expect("a committed arena");
    assert_eq!(committed() - before, ARENA as i64);
    let h = heap_new_in_arena(id).expect("a heap in the arena");
    // The thread's theap of the heap first: it is metadata, not the arena's.
    let small = h.malloc(16);
    assert!(!small.is_null());
    let before = committed();
    let b = h.malloc(B);
    assert!(!b.is_null());
    assert_eq!(
        committed(),
        before,
        "slices of a committed arena were counted"
    );
    // SAFETY: live, freed once each.
    unsafe {
        free(b);
        free(small);
    }
    h.delete();
    option_set(PURGE_DELAY, delay);

    // What `mi_process_info` reports is the statistic.
    assert!(committed() >= 0);
    assert_eq!(process_info().current_commit as i64, committed());
}
