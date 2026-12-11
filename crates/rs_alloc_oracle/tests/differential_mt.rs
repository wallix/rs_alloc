//! Multi-threaded differential run (see `differential.rs`): threads run
//! their own sequences and trade blocks through a shared table, so blocks are
//! freed, resized and checked by threads that did not allocate them.
//! Interleaving-dependent observables (in-place decisions, ownership) are
//! skipped, and the absence of an expected key is not checked.
//!
//! First-class heaps are left out, and this is its own process: upstream
//! reclaims abandoned segments into a heap created with `allow_destroy`, and
//! `mi_heap_destroy` then frees the dead thread's live blocks with it
//! (`upstream_defects.rs`), which corrupts the comparison.
#![cfg(target_os = "linux")]

mod diff;

use diff::*;

use std::sync::Mutex;

use rs_alloc_oracle::{RS, UP};

/// Multi-threaded: threads run their own sequences and trade blocks through
/// a shared table; interleaving-dependent observables are skipped.
#[test]
fn differential_multi_threaded() {
    let threads = env_usize("RS_DIFF_THREADS", 8);
    let rounds = env_usize("RS_DIFF_MT_ROUNDS", 4);
    let ops = env_usize("RS_DIFF_OPS", DEFAULT_OPS) / 2;
    let transfer: Mutex<Vec<Option<Slot>>> = Mutex::new(vec![None; 256]);
    let all = Mutex::new(Divergences::default());
    for round in 0..rounds as u64 {
        std::thread::scope(|sc| {
            for t in 0..threads as u64 {
                let (transfer, all) = (&transfer, &all);
                sc.spawn(move || {
                    let mut h = Harness::new(0x7a11_0000 + round * 1000 + t, true, Some(transfer));
                    for _ in 0..ops {
                        h.one_op();
                    }
                    let d = h.finish();
                    all.lock().unwrap().merge(d);
                });
            }
        });
    }
    for s in transfer.lock().unwrap().iter_mut().filter_map(Option::take) {
        // SAFETY: live blocks parked in the table, freed once.
        unsafe {
            (RS.mi_free)(s.rs);
            (UP.mi_free)(s.up);
        }
    }
    report(&all.into_inner().unwrap(), false);
}
