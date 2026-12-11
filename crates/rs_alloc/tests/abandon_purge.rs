//! A dying thread's segment that still holds a live block is abandoned with
//! the purges of its free spans forced under `abandoned_page_purge`, and
//! left scheduled without it when the memory is an arena's
//! (`mi_segment_abandon`).

use rs_alloc::testing::alloc::malloc;
use rs_alloc::testing::free::free;
use rs_alloc::testing::{init, segment};

const ABANDONED_PAGE_PURGE: usize = 12;
const PURGE_DELAY: usize = 15;

/// Whether a segment abandoned by a thread that freed three large blocks in
/// it still has a purge scheduled, and whether its memory is an arena's.
fn abandoned_segment_has_a_purge_scheduled(big: usize) -> (bool, bool) {
    // A subprocess of its own: only threads in it pop its abandoned list, so
    // nothing else in this process can adopt the segment before we look.
    let sp = init::subproc_new();
    assert!(sp < 64, "no subprocess id left");
    let keep = std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let keep = malloc(100);
        assert!(!keep.is_null());
        // Three large blocks freed in a row: spans that coalesce into a free
        // span of the thread's segment.
        let blocks: Vec<*mut u8> = (0..3).map(|_| malloc(big)).collect();
        for &p in &blocks {
            assert!(!p.is_null());
            // SAFETY: a live block of `big` bytes, written and freed once.
            unsafe {
                p.write_bytes(0x5A, big);
                free(p);
            }
        }
        keep.expose_provenance()
    })
    .join()
    .expect("the worker");
    let keep = core::ptr::with_exposed_provenance_mut::<u8>(keep);
    let seg = segment::ptr_segment(keep);
    // SAFETY: `keep` is live, so its segment is mapped; it is abandoned in a
    // subprocess no running thread belongs to, so nothing mutates it.
    unsafe {
        assert_eq!(
            (*seg).thread_id.load(core::sync::atomic::Ordering::Acquire),
            0,
            "setup: the segment was not abandoned"
        );
        assert!((*seg).allow_purge, "setup: the segment does not purge");
        let scheduled = !(*seg).purge_mask.is_empty();
        let in_arena = rs_alloc::testing::arena::arena_contains(seg.cast());
        free(keep);
        (scheduled, in_arena)
    }
}

#[test]
#[cfg_attr(miri, ignore = "the miri mock's thread-exit destructors never fire")]
fn an_abandoned_segment_is_purged_under_abandoned_page_purge() {
    use rs_alloc::testing::types::{
        LARGE_OBJ_SIZE_MAX, MEDIUM_OBJ_SIZE_MAX, SEGMENT_SLICE_SIZE, SLICES_PER_SEGMENT,
    };
    if !cfg!(any(unix, windows)) {
        return;
    }
    // Large blocks (a span each), three of them and the small block's page
    // in ONE segment; a geometry whose segments cannot hold that (the small
    // profiles) has nothing to show here.
    let big = (MEDIUM_OBJ_SIZE_MAX + 1).max(2 * SEGMENT_SLICE_SIZE);
    if big > LARGE_OBJ_SIZE_MAX || 3 * big.div_ceil(SEGMENT_SLICE_SIZE) + 2 > SLICES_PER_SEGMENT {
        return;
    }
    // A delay no span outlives, so whatever is purged was purged by the
    // abandon.
    rs_alloc::testing::options::option_set(PURGE_DELAY, 600_000);
    rs_alloc::testing::options::option_set(ABANDONED_PAGE_PURGE, 0);
    // Only arena memory is found again without a free, so only there may
    // the purge wait.
    let (scheduled, in_arena) = abandoned_segment_has_a_purge_scheduled(big);
    assert_eq!(
        scheduled, in_arena,
        "an arena segment's purges are forced on abandon, or an OS segment's are not"
    );
    rs_alloc::testing::options::option_set(ABANDONED_PAGE_PURGE, 1);
    assert!(
        !abandoned_segment_has_a_purge_scheduled(big).0,
        "abandoned_page_purge left a purge scheduled"
    );
}
