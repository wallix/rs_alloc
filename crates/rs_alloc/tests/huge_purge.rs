//! With purging on, a freed HUGE block must give its pages back to the OS.
//!
//! A huge block is a singleton page of its own; its free returns the page's
//! slices to the arena, which must purge them as `purge_delay` says (0: at
//! once), or a process that loads and drops one large buffer keeps its size
//! resident for the rest of its life.
//!
//! Own test binary: it reads the process's resident memory, which any test
//! running alongside would move.

use rs_alloc::capi::alloc::malloc;
use rs_alloc::capi::free::free;
use rs_alloc::capi::options::{option_get, option_set};
use rs_alloc::tooling::types::BINNED_SIZE_MAX;

/// `mi_option_purge_delay`.
const PURGE_DELAY: usize = 15;

/// The resident set, exact (`smaps_rollup` walks the page tables); 0 where
/// it cannot be read. `mi_process_info` reports the commit on Linux.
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

#[test]
#[cfg_attr(miri, ignore)] // no resident set there
fn a_freed_huge_block_is_purged_when_purging_is_on() {
    let delay = option_get(PURGE_DELAY);
    option_set(PURGE_DELAY, 0); // purge at once
    // Past the largest binned size: a huge page of its own.
    let size = 3 * BINNED_SIZE_MAX;
    let p = malloc(size);
    assert!(!p.is_null());
    // SAFETY: a live block of `size` bytes; every page made resident.
    unsafe { core::ptr::write_bytes(p, 0x5A, size) };
    let live = rss();
    // SAFETY: freed once.
    unsafe { free(p) };
    let after = rss();
    option_set(PURGE_DELAY, delay);
    if live == 0 {
        return; // no `smaps_rollup` (not Linux, or before 4.14)
    }
    let returned = live.saturating_sub(after);
    assert!(
        returned >= size / 2,
        "freeing a {size}-byte huge block returned only {returned} bytes \
         (resident {live} -> {after}); its pages stayed in the arena"
    );
}
