//! With purging on, a freed HUGE block must give its pages back to the OS.
//!
//! The segment layer purges a freed span; `huge_free` must likewise not return
//! a dead block's chunks to the arena resident, whatever `purge_delay` says,
//! or a process that loads and drops one large buffer keeps its size resident
//! for the rest of its life.
//!
//! Own test binary: it reads the process's resident memory, which any test
//! running alongside would move.

use rs_alloc::testing::alloc::malloc;
use rs_alloc::testing::free::free;
use rs_alloc::testing::stats::os_rss;
use rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX;

fn rss() -> usize {
    os_rss()
}

#[test]
#[cfg_attr(miri, ignore)] // no resident set there: `os_rss` is the commit statistic
fn a_freed_huge_block_is_purged_when_purging_is_on() {
    rs_alloc::testing::options::option_set(15, 0); // purge_delay: purge at once
    // Past LARGE_OBJ_SIZE_MAX, so a dedicated huge segment from the arena.
    let size = 3 * LARGE_OBJ_SIZE_MAX;
    let p = malloc(size);
    assert!(!p.is_null());
    // SAFETY: a live block of `size` bytes; every page made resident.
    unsafe { core::ptr::write_bytes(p, 0x5A, size) };
    let live = rss();
    // SAFETY: freed once.
    unsafe { free(p) };
    let after = rss();
    rs_alloc::testing::options::option_set(15, -1); // restore the shipped default
    if live == 0 {
        return; // no RSS reporting on this platform (miri, wasm, bare metal)
    }
    let returned = live.saturating_sub(after);
    assert!(
        returned >= size / 2,
        "freeing a {size}-byte huge block returned only {returned} bytes \
         (resident {live} -> {after}); its pages stayed in the arena"
    );
}
