//! Does an allocate/free CYCLE churn pages?
//!
//! `bench/rss.sh` compares peak RSS against mimalloc on workloads that build
//! a large population, drop it, and build another. Purging recovers little of
//! a gap there, so if freed memory is not being HELD it is not being REUSED:
//! each round must be touching fresh pages. This prints the counters that
//! would show that (pages allocated, free lists extended, pages retired,
//! and the memory reserved from the OS) across repeated identical rounds.
//! The page counters are statistics: debug builds and the `stats` feature.
//!
//! Run with: cargo test -p rs_alloc --test rss_churn -- --nocapture

use rs_alloc::tooling::alloc::stats;
use rs_alloc::tooling::mimalloc::{free, malloc, stats_get};

// Interpreted, a malloc/free pair costs ~50 ms: Miri runs smaller rounds,
// which check the reuse path in about three minutes. Its counters are not
// the diagnostic.
const ROUND: usize = if cfg!(miri) { 1_000 } else { 20_000 };
const ROUNDS: usize = if cfg!(miri) { 3 } else { 6 };

#[test]
fn cycling_rounds_should_not_carve_fresh_pages_every_round() {
    let mut live: Vec<*mut u8> = Vec::with_capacity(ROUND);

    // Round 0 establishes the working set; later rounds should REUSE it.
    let mut prev_fresh = 0u64;
    let mut prev_reserved = 0i64;

    println!(
        "{:>5}  {:>12} {:>12} {:>12} {:>10}",
        "round", "pages_fresh", "d_fresh", "d_reserved", "retired"
    );

    for r in 0..ROUNDS {
        for i in 0..ROUND {
            // Mixed sizes across bins, same distribution every round.
            let n = 16 + ((i * 37) % 3000);
            let p = malloc(n);
            assert!(!p.is_null(), "round {r}: malloc failed");
            // SAFETY: n bytes we just allocated.
            unsafe { core::ptr::write_bytes(p, 0xA5, n) };
            live.push(p);
        }
        for p in live.drain(..) {
            // SAFETY: allocated above, freed exactly once.
            unsafe { free(p) };
        }

        let s = stats();
        let reserved = stats_get().reserved.current;
        println!(
            "{r:>5}  {:>12} {:>12} {:>12} {:>10}",
            s.pages_fresh,
            s.pages_fresh - prev_fresh,
            reserved - prev_reserved,
            s.pages_retired
        );
        prev_fresh = s.pages_fresh;
        prev_reserved = reserved;
    }

    let s = stats();
    let os = stats_get();
    println!(
        "\ntotals: reserved={} pages_fresh={} extends={} pages_retired={} purges={}",
        os.reserved.current, s.pages_fresh, s.extends, s.pages_retired, os.arena_purges.total
    );

    // The diagnostic claim: after the first round the working set exists, so
    // later rounds should carve FEW fresh pages. If d_fresh stays high every
    // round, we are re-carving instead of reusing — which costs RSS.
    println!(
        "\nIf `d_fresh` stays high after round 0, pages are being made again \
         rather than reused - that is the RSS gap."
    );
}
