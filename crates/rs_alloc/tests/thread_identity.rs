//! `thread_id()` is the allocator's OWNERSHIP identity: a page's thread id
//! (`_mi_prim_thread_id`) decides whether a `free` takes the local (unsynchronised, owner-only) path
//! or the remote one. Two invariants therefore have to hold on every target,
//! and they are memory-safety invariants, not optimisations:
//!
//!   1. **Stable** — one live thread observes one value for its whole life.
//!      A drifting id makes a thread stop recognising its own pages.
//!   2. **Unique** — no two LIVE threads share a value. A collision lets one
//!      thread free into another's page through the owner path, racing
//!      non-atomic page state.
//!
//! These assertions are counts and equalities — deterministic, no timing, no
//! noise floor — so they are a real gate on any target, including CI.

use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};

use rs_alloc::tooling::theap::{PAGE_FLAG_MASK, THREAD_ID_ABANDONED_MAPPED, thread_id};

/// Enough iterations to get descheduled and migrate cores at least once.
const READS: usize = 2_000_000;

// 2M interpreted iterations take tens of minutes under Miri, so the tests
// are ignored there.
#[test]
#[cfg_attr(miri, ignore)]
fn thread_id_is_stable_within_a_thread() {
    let first = thread_id();
    let mut distinct = BTreeSet::new();
    for _ in 0..READS {
        distinct.insert(thread_id());
    }
    assert_eq!(
        distinct.len(),
        1,
        "thread_id() drifted within one thread: saw {distinct:?} (first read {first:#x})"
    );
}

#[test]
#[cfg_attr(miri, ignore)]
#[allow(
    clippy::needless_collect,
    reason = "the collect is load-bearing: it spawns EVERY thread before any join. Removing it makes the iterator spawn-and-join one thread at a time, silently serialising the concurrency the test exists to create."
)]
fn thread_id_is_unique_across_live_threads() {
    const THREADS: usize = 16;
    // A barrier keeps every thread ALIVE simultaneously — ids may legitimately
    // be recycled after a thread dies, so overlapping lifetimes is what makes
    // this a real uniqueness test.
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let id = thread_id();
                b.wait(); // all THREADS are live past this point
                let mut distinct = BTreeSet::new();
                for _ in 0..(READS / 8) {
                    distinct.insert(thread_id());
                }
                b.wait(); // still all live
                assert_eq!(distinct.len(), 1, "thread_id() drifted mid-thread");
                assert_eq!(id, thread_id(), "thread_id() changed across the run");
                id
            })
        })
        .collect();

    let ids: Vec<usize> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let unique: BTreeSet<usize> = ids.iter().copied().collect();
    assert_eq!(
        unique.len(),
        THREADS,
        "thread_id() COLLIDED across live threads: {THREADS} threads produced only {} distinct \
         ids ({ids:#x?}). Distinct live threads sharing an owner id is a heap-corruption bug — \
         the local free path assumes exclusive ownership.",
        unique.len()
    );
    for id in unique {
        assert!(
            id > THREAD_ID_ABANDONED_MAPPED,
            "{id:#x} is an abandoned sentinel, never a live id"
        );
        assert_eq!(id & PAGE_FLAG_MASK, 0, "{id:#x} overlaps the page flags");
    }
}
