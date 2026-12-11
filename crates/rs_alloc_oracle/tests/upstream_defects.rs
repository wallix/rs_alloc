//! Defects found in the pinned upstream (`oracle/mimalloc` cde3f7a0) where
//! rs_alloc is right. Each test checks rs_alloc, and checks that upstream still
//! has the defect: when a submodule bump fixes it, the upstream half fails and
//! says so, and the case becomes an ordinary differential check.
#![cfg(target_os = "linux")]
#![allow(clippy::undocumented_unsafe_blocks)] // mi_* calls on blocks the test owns

use std::collections::HashSet;
use std::sync::mpsc;

use rs_alloc_oracle::{Api, RS, UP};

/// Outcome of [`destroy_after_reclaim`].
#[derive(Debug, PartialEq, Eq)]
struct Reclaim {
    /// Live blocks of the dead thread that the destroyable heap took over.
    adopted: usize,
    /// Live blocks of the dead thread whose content changed (only measured
    /// when none was adopted).
    corrupted: usize,
}

/// A thread allocates 64-byte blocks, keeps half, and exits, abandoning its
/// segment. Another thread, whose segment is already set up, then grows a heap
/// created by `mi_heap_new` (`allow_destroy`) past one segment, so it must
/// take a new one, destroys that heap, and allocates again.
fn destroy_after_reclaim(api: &'static Api) -> Reclaim {
    let (go_tx, go_rx) = mpsc::channel::<Vec<usize>>();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let destroyer = std::thread::spawn(move || unsafe {
        let h = (api.mi_heap_new)();
        (api.mi_free)((api.mi_malloc)(64));
        (api.mi_heap_malloc)(h, 64);
        ready_tx.send(()).unwrap();
        let theirs: HashSet<usize> = go_rx.recv().unwrap().into_iter().collect();
        // 48 MB: more than the thread's current segment holds.
        for _ in 0..6000 {
            (api.mi_heap_malloc)(h, 8000);
        }
        let adopted = theirs
            .iter()
            .filter(|&&p| (api.mi_heap_contains_block)(h, p as *const _))
            .count();
        (api.mi_heap_destroy)(h);
        // Reuse whatever the destroy released (leaked on purpose), and purge
        // what is left.
        for _ in 0..40_000 {
            (api.mi_malloc)(64).cast::<u64>().write(u64::MAX);
        }
        (api.mi_collect)(true);
        adopted
    });
    ready_rx.recv().unwrap();
    let kept: Vec<(u64, usize)> = std::thread::spawn(move || unsafe {
        (0..4000u64)
            .filter_map(|i| {
                let p = (api.mi_malloc)(64).cast::<u64>();
                p.write(i);
                if i % 2 == 0 {
                    (api.mi_free)(p.cast());
                    None
                } else {
                    Some((i, p as usize))
                }
            })
            .collect()
    })
    .join()
    .unwrap();
    go_tx.send(kept.iter().map(|k| k.1).collect()).unwrap();
    let adopted = destroyer.join().unwrap();
    // Adopted blocks were freed by the destroy: reading them is a
    // use-after-free (with MI_SECURE=4 it faults), so only count corruption
    // when none was adopted.
    let corrupted = if adopted == 0 {
        kept.iter()
            .filter(|&&(v, p)| unsafe { (p as *const u64).read() } != v)
            .count()
    } else {
        0
    };
    if adopted == 0 {
        for (_, p) in kept {
            unsafe { (api.mi_free)(p as *mut _) };
        }
    }
    Reclaim { adopted, corrupted }
}

/// A heap that may be destroyed must never adopt another thread's blocks:
/// `mi_heap_destroy` would free them under their owner.
#[test]
fn destroyable_heap_does_not_reclaim_abandoned_blocks() {
    assert_eq!(
        destroy_after_reclaim(&RS),
        Reclaim {
            adopted: 0,
            corrupted: 0
        }
    );
}

/// Upstream's `mi_segment_try_reclaim` does not check `heap->no_reclaim`, so
/// the destroyable heap reclaims the abandoned segment and `mi_heap_destroy`
/// frees the dead thread's 2000 live blocks under their owner.
#[test]
fn upstream_destroyable_heap_reclaims_abandoned_blocks() {
    let r = destroy_after_reclaim(&UP);
    assert!(
        r.adopted > 0,
        "upstream no longer has the defect ({r:?}): drop this test"
    );
}
