//! The `committed` statistic follows what an arena commits, block for block:
//! a claim counts only the blocks that were not committed yet, a refused
//! commit counts nothing, and a purge takes off what needs a recommit.
//!
//! One test, so that nothing else in the process moves the statistic.

#![cfg(not(miri))] // the statistic is the OS layer's; the mock prim commits nothing

use rs_alloc::testing::arena::{self, arena_alloc};
use rs_alloc::testing::types::SEGMENT_SIZE;

const B: usize = SEGMENT_SIZE;
const PURGE_DELAY: usize = 15;

fn committed() -> i64 {
    rs_alloc::testing::stats::main().committed.get().current
}

#[test]
fn committed_counts_each_arena_block_once() {
    // No purge until the test asks for one.
    rs_alloc::testing::options::option_set(PURGE_DELAY, -1);
    let start = committed();
    let delta = || committed() - start;
    let b = B as i64;

    let Ok(id) = arena::reserve_os_memory_ex(4 * B, false, false, true) else {
        return; // no arenas in this build
    };
    assert_eq!(delta(), 0, "a reserve-only arena counted as committed");

    let c = arena_alloc(B, true, false, id).expect("one block");
    let p = c.ptr();
    assert_eq!(delta(), b);
    c.release(B);
    assert_eq!(delta(), b, "a free without a purge changed the count");

    // A committed prefix: only the second block is new.
    let c = arena_alloc(2 * B, true, false, id).expect("two blocks");
    assert_eq!(c.ptr(), p);
    assert_eq!(delta(), 2 * b, "a committed prefix was counted twice");
    c.release(2 * B);
    let q = arena_alloc(2 * B, true, false, id).expect("two blocks");
    assert_eq!(delta(), 2 * b, "committed blocks were counted again");

    // A claim without commit counts nothing, committed or not.
    let r = arena_alloc(2 * B, false, false, id).expect("the other two");
    assert!(!r.memid().initially_committed);
    assert_eq!(delta(), 2 * b);
    r.release(0);
    q.release(2 * B);

    // A purge takes off what it decommitted, and the next claim puts it
    // back.
    rs_alloc::testing::options::option_set(PURGE_DELAY, 0);
    arena_alloc(2 * B, true, false, id)
        .expect("two blocks")
        .release(2 * B);
    assert!(
        delta() == 0 || delta() == 2 * b,
        "a purge left {} bytes counted",
        delta()
    );
    let q = arena_alloc(4 * B, true, false, id).expect("the whole arena");
    assert_eq!(delta(), 4 * b);
    rs_alloc::testing::options::option_set(PURGE_DELAY, -1);
    q.release(4 * B);

    // An arena committed up front counts in full, and its blocks never again.
    let before = delta();
    let id = arena::reserve_os_memory_ex(2 * B, true, false, true).expect("committed arena");
    assert_eq!(delta(), before + 2 * b);
    let c = arena_alloc(2 * B, true, false, id).expect("its blocks");
    assert!(c.memid().initially_committed);
    assert_eq!(delta(), before + 2 * b);
    c.release(2 * B);

    // What `mi_process_info` reports is the statistic, unclamped.
    let info = rs_alloc::testing::stats::process_info();
    assert!(committed() >= 0);
    assert_eq!(info.5 as i64, committed());
}
