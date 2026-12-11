//! A segment abandoned with live LARGE blocks, whose blocks are then freed
//! from another thread, must be fully reusable once adopted.
//!
//! A data set loaded on one thread, which then exits, and dropped on another
//! must not stay resident and unreusable, whatever `purge_delay` says. Adoption has
//! to retire EVERY dead large span of the segment: a large span is never
//! queued, so no later collect reaches one it left behind.
//!
//! Own test binary: it reasons about which segments exist process-wide, and a
//! parallel test abandoning or adopting segments would muddy that.

use rs_alloc::testing::alloc::{malloc, stats};
use rs_alloc::testing::free::free;
use rs_alloc::testing::segment::USABLE_SLICES;
use rs_alloc::testing::types::SEGMENT_SLICE_SIZE;
use std::thread;

/// A large (single-block) span: two slices is past `MEDIUM_OBJ_SIZE_MAX`.
const SIZE: usize = 2 * SEGMENT_SLICE_SIZE;
/// Enough to FILL one segment (255 on 64-bit, 63 on 32-bit). Filling it is
/// what makes the test bite: with room left at the bump frontier, a reload fits even when the
/// adoption retired only one dead span, and a partial retire would pass.
const N: usize = USABLE_SLICES / 2;

fn alloc_all() -> Vec<usize> {
    (0..N)
        .map(|_| {
            let p = malloc(SIZE);
            assert!(!p.is_null());
            // SAFETY: a live block of SIZE bytes; touch it like loaded data.
            unsafe { core::ptr::write_bytes(p, 0x5A, SIZE) };
            p as usize
        })
        .collect()
}

// Not under Miri: the test needs a thread's EXIT to abandon its segments, and
// Miri runs against the mock prim, whose thread-exit (TLS destructor) hooks
// never fire (`prim/mock.rs`: "TLS destructors do not fire"). There the
// loader's segments are never abandoned, nothing adopts them, and the premise
// never occurs: the assertion would fail there with no undefined behaviour.
#[cfg_attr(miri, ignore)]
#[test]
fn an_adopted_segment_gives_back_every_dead_large_span() {
    // The loader allocates, then exits: its segment is abandoned with every
    // block still live.
    let blocks = thread::spawn(alloc_all).join().unwrap();
    // Another thread drops the data set: frees into the abandoned segment.
    for p in blocks {
        // SAFETY: live blocks from `alloc_all`, each freed once.
        unsafe { free(p as *mut u8) };
    }
    // A third thread loads the next one. It adopts the orphan, which now
    // holds nothing live: every dead span is retired, the empty segment goes
    // back to its arena, and the load takes no more segments than that freed.
    let fresh = thread::spawn(|| {
        let (before, freed_before) = (stats().segments, stats().segments_freed);
        let blocks = alloc_all();
        let freed = stats().segments_freed - freed_before;
        let fresh = (stats().segments - before).saturating_sub(freed);
        for p in blocks {
            // SAFETY: as above.
            unsafe { free(p as *mut u8) };
        }
        fresh
    })
    .join()
    .unwrap();
    assert_eq!(
        fresh, 0,
        "the adopted segment's dead large spans were not all retired, so the \
         next load took {fresh} fresh segment(s) while their memory sat unused"
    );
}
