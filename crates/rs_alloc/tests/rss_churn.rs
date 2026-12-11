//! Does an allocate/free CYCLE churn spans?
//!
//! `bench/rss.sh` compares peak RSS against mimalloc on workloads that build
//! a large population, drop it, and build another. Purging recovers little of
//! a gap there, so if freed memory is not being HELD it is not being REUSED:
//! each round must be touching fresh pages. This prints the counters that
//! would show that — pages carved fresh versus pages retired, and segments
//! taken from the OS — across repeated identical rounds.
//!
//! Run with: cargo test -p rs_alloc --test rss_churn -- --nocapture
//!
//! `bench/rss.sh` peaks at 49.2 MiB for rs_alloc and for mimalloc (null-arm
//! spread 0.9 MiB, `docs/perf/baseline-2026-12-10.md`). `d_fresh` stays near
//! 507 pages a round: a page whose blocks are all freed goes back to its
//! segment's spans and is carved again (`_mi_page_free`), as upstream's are;
//! the segments are reused (`d_segments` 0 or 1).

use rs_alloc::testing::alloc::{malloc, stats};
use rs_alloc::testing::free::free;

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
    let mut prev_segments = 0u64;

    println!(
        "{:>5}  {:>12} {:>12} {:>12} {:>10}",
        "round", "pages_fresh", "d_fresh", "d_segments", "retired"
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
        println!(
            "{r:>5}  {:>12} {:>12} {:>12} {:>10}",
            s.pages_fresh,
            s.pages_fresh - prev_fresh,
            s.segments - prev_segments,
            s.pages_retired
        );
        prev_fresh = s.pages_fresh;
        prev_segments = s.segments;
    }

    let s = stats();
    println!(
        "\ntotals: segments={} pages_fresh={} pages_retired={} purges={} segments_freed={}",
        s.segments, s.pages_fresh, s.pages_retired, s.purges, s.segments_freed
    );

    // The diagnostic claim: after the first round the working set exists, so
    // later rounds should carve FEW fresh pages. If d_fresh stays high every
    // round, we are re-carving instead of reusing — which costs RSS.
    println!(
        "\nIf `d_fresh` stays high after round 0, spans are being re-carved \
         rather than reused - that is the RSS gap."
    );
}
