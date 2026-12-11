//! Differential harness: run the same seeded `mi_*` operation sequence on
//! rs_alloc and on upstream mimalloc in one process, and compare every
//! observable the C ABI promises: null or not, `errno`, usable and good
//! size, alignment, zeroing, content kept across `realloc`, in-place
//! `realloc`/`expand`, ownership queries, and the edge cases (null, zero,
//! overflow, bad alignment). Addresses and placement are never compared.
//!
//! Every divergence is reduced to a key `op/observable[/tag...]`: size
//! buckets are dropped, refused sizes and alignments are kept as tags.
//! `expected_divergence.txt` lists the known keys: an unlisted key fails,
//! and so does a listed key the PR-sized run no longer produces, so the
//! list only shrinks. The `secure` feature
//! compares rs_alloc `secure` against upstream built with MI_SECURE=4.
//!
//! `RS_DIFF_SEEDS` and `RS_DIFF_OPS` scale the run (nightly soak); the
//! multi-threaded run is `differential_mt.rs`.
#![cfg(target_os = "linux")]

mod diff;

use diff::*;

/// Single-threaded: `RS_DIFF_SEEDS` seeds x `RS_DIFF_OPS` ops.
#[test]
fn differential_single_threaded() {
    let seeds = env_usize("RS_DIFF_SEEDS", DEFAULT_SEEDS);
    let ops = env_usize("RS_DIFF_OPS", DEFAULT_OPS);
    let div = std::thread::spawn(move || {
        let mut all = Divergences::default();
        let mut h = Harness::new(0, false, None);
        compare_options(&mut h);
        all.merge(h.finish());
        for seed in 0..seeds as u64 {
            let mut h = Harness::new(0x5eed_0000 + seed, false, None);
            for _ in 0..ops {
                h.one_op();
            }
            all.merge(h.finish());
        }
        all
    })
    .join()
    .unwrap();
    // A larger run replays the PR-sized one as its prefix (same seeds, same
    // sequences), so it sees at least the keys that run sees.
    report(&div, seeds >= DEFAULT_SEEDS && ops >= DEFAULT_OPS);
}
