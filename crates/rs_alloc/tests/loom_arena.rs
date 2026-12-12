//! Loom model of the v3 arena's slice protocol (`src/arena.rs` over
//! `src/bitmap.rs`, compiled here over loom's atomics): a claim takes
//! slices out of `slices_free`; a release sets their purge bits, then their
//! free bits; a purge pass takes the purge bits, claims the slices back out
//! of `slices_free` (`try_clear_nc`), purges and frees them. Each slice's
//! contents are a loom cell, written by whoever holds the slice: loom fails
//! the model if a holder's access is not ordered after the previous one's,
//! that is, if a purge could touch a claimed slice or a claim a slice in
//! purge.
//!
//! Run: RUSTFLAGS="--cfg loom" cargo test -p rs_alloc --test loom_arena --release

#![cfg(loom)]

mod loom_sync {
    pub use loom::sync::atomic::{AtomicUsize, Ordering, fence};
}

#[allow(dead_code)]
#[path = "../src/bitmap.rs"]
mod bitmap;

use bitmap::{BCHUNK_BITS, Bbitmap, Bchunk, Bitmap};
use loom::cell::UnsafeCell;
use loom::sync::Arc;
use loom::thread;

/// Slices in the model.
const SLICES: usize = 4;

/// The bitmaps of an arena of [`SLICES`] free slices, and their contents.
struct Arena {
    free: Bbitmap<[Bchunk; 1]>,
    purge: Bitmap<[Bchunk; 1]>,
    contents: [UnsafeCell<usize>; SLICES],
}

impl Arena {
    /// All slices free, those of `scheduled` to purge.
    fn new(scheduled: &[usize]) -> Arc<Self> {
        let a = Self {
            free: Bbitmap::new(),
            purge: Bitmap::new(),
            contents: core::array::from_fn(|_| UnsafeCell::new(0)),
        };
        a.free().init(BCHUNK_BITS, true);
        a.purge().init(BCHUNK_BITS, true);
        a.free().unsafe_set_n(0, SLICES);
        for &i in scheduled {
            a.purge().set(i);
        }
        Arc::new(a)
    }

    fn free(&self) -> &Bbitmap {
        &self.free
    }

    fn purge(&self) -> &Bitmap {
        &self.purge
    }

    /// The holder of slices `idx .. idx + n` writes them (a commit, a
    /// purge, a tenant's stores).
    fn touch(&self, idx: usize, n: usize, v: usize) {
        for c in &self.contents[idx..idx + n] {
            // SAFETY: the caller holds the slices: no one else touches them
            // (what the model checks).
            c.with_mut(|p| unsafe { *p = v });
        }
    }

    /// `Arena::try_alloc_at` and `Claim::release` (`schedule_purge` with a
    /// delay): claim `n` slices, use them, set their purge bits, then free
    /// them.
    fn claim_and_release(&self, tseq: usize, n: usize) -> bool {
        let Some(idx) = self.free().try_find_and_clear_n(tseq, n) else {
            return false;
        };
        self.touch(idx, n, 1);
        self.purge().set_n(idx, n);
        assert!(self.free().set_n(idx, n), "a slice freed twice");
        true
    }

    /// `Arena::try_purge` with `try_purge_range`.
    fn purge_pass(&self) {
        self.purge().forall_setc_ranges(|idx, n| {
            if self.free().try_clear_nc(idx, n) {
                self.touch(idx, n, 2);
                assert!(self.free().set_n(idx, n), "a slice freed twice");
            } else {
                for i in idx..idx + n {
                    if self.free().try_clear_nc(i, 1) {
                        self.touch(i, 1, 2);
                        assert!(self.free().set_n(i, 1), "a slice freed twice");
                    }
                }
            }
            true
        });
    }
}

/// A claim of two slices and its release race a purge of slices freed
/// before: neither touches the other's slices, and all are free at the end.
#[test]
fn a_purge_never_touches_a_claimed_slice() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(2);
    model.check(|| {
        let a = Arena::new(&[0, 1, 2]);
        let claimer = {
            let a = a.clone();
            thread::spawn(move || a.claim_and_release(0, 2))
        };
        let purger = {
            let a = a.clone();
            thread::spawn(move || a.purge_pass())
        };
        // The claim may find no two free slices while the purge holds three.
        claimer.join().unwrap();
        purger.join().unwrap();
        assert!(a.free().is_set_n(0, SLICES));
    });
}

/// Two threads claim and release one slice each while a third purges: the
/// claims are disjoint from each other and from the purge.
#[test]
fn claims_and_purges_are_disjoint() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(2);
    model.check(|| {
        let a = Arena::new(&[0]);
        let claim = |t: usize| {
            let a = a.clone();
            thread::spawn(move || a.claim_and_release(t, 1))
        };
        let (c1, c2) = (claim(0), claim(1));
        let purger = {
            let a = a.clone();
            thread::spawn(move || a.purge_pass())
        };
        // Three slices for two claims while the purge holds one.
        assert!(c1.join().unwrap() && c2.join().unwrap());
        purger.join().unwrap();
        assert!(a.free().is_set_n(0, SLICES));
    });
}
