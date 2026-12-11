//! The statistics over a heap's, a thread's and the process's life: what a
//! thread counts, in any of its heaps, reaches the main statistics at a
//! collect and at the thread's end, and everything allocated and freed
//! balances.
//!
//! Own test binary with one test: the main statistics are process-wide and
//! the assertions are exact.
#![cfg(all(feature = "std", not(miri)))]
#![allow(clippy::undocumented_unsafe_blocks)] // frees of blocks this test allocated

use rs_alloc::testing::alloc::{heap_malloc, malloc};
use rs_alloc::testing::free::free;
use rs_alloc::testing::heap::collect;
use rs_alloc::testing::stats::{MI_STAT, MiStats};
use rs_alloc::testing::types::{LARGE_OBJ_SIZE_MAX, MEDIUM_OBJ_SIZE_MAX, SMALL_OBJ_SIZE_MAX};
use rs_alloc::testing::{init, options, stats};
use std::sync::Mutex;

/// The main statistics after merging the calling thread's.
fn merged() -> MiStats {
    stats::stats_merge();
    let mut s = MiStats::new();
    assert!(stats::stats_get(&mut s));
    s
}

static OUTPUT: Mutex<String> = Mutex::new(String::new());

unsafe extern "C" fn output(msg: *const core::ffi::c_char, _arg: *mut core::ffi::c_void) {
    let msg = unsafe { core::ffi::CStr::from_ptr(msg) };
    OUTPUT.lock().unwrap().push_str(msg.to_str().unwrap());
}

/// One block of each kind: small, medium, large (a span) and huge (a
/// segment of its own).
fn sizes() -> [usize; 4] {
    [
        SMALL_OBJ_SIZE_MAX / 2,
        MEDIUM_OBJ_SIZE_MAX / 2,
        MEDIUM_OBJ_SIZE_MAX * 4,
        LARGE_OBJ_SIZE_MAX * 2,
    ]
}

#[test]
fn statistics_follow_the_heap_thread_and_process() {
    options::option_set(15, 0); // purge_delay: no large span stays cached
    let _ = malloc(1); // the process is initialised, and the clock runs
    stats::stats_reset();
    assert_eq!(merged().malloc_huge_count.total, 0);

    // A thread allocates and frees; its statistics reach the main ones when
    // it ends, with nothing left in use.
    std::thread::spawn(|| {
        let ps = sizes().map(malloc);
        let s = merged();
        assert_eq!(s.malloc_huge_count.total, 2, "large and huge");
        assert!(s.malloc_huge.current >= (MEDIUM_OBJ_SIZE_MAX * 4 + LARGE_OBJ_SIZE_MAX * 2) as i64);
        assert_eq!(s.threads.current, 1);
        assert!(s.segments.current >= 2);
        assert!(s.committed.current > 0);
        if MI_STAT > 0 {
            assert_eq!(s.malloc_normal_count.total, 2);
            assert!(s.malloc_normal.current >= (SMALL_OBJ_SIZE_MAX / 2) as i64);
            assert_eq!(s.pages.current, 4);
            assert!(s.pages_extended.total >= 4);
            assert!(s.page_committed.current > 0);
        } else {
            assert_eq!(s.malloc_normal_count.total, 0);
            assert_eq!(s.pages.total, 0);
        }
        if MI_STAT > 1 {
            assert_eq!(
                s.malloc_requested.total,
                (SMALL_OBJ_SIZE_MAX / 2 + MEDIUM_OBJ_SIZE_MAX / 2) as i64
            );
            assert_eq!(s.malloc_bins.iter().map(|b| b.current).sum::<i64>(), 2);
        }
        for p in ps {
            unsafe { free(p) };
        }
        // No merge here: the thread's end does it.
    })
    .join()
    .unwrap();
    let mut s = MiStats::new();
    assert!(stats::stats_get(&mut s));
    assert_eq!(s.threads.current, 0);
    assert_eq!(s.malloc_huge_count.total, 2);
    assert_eq!(s.segments.current, 0, "{:?}", s.segments);
    assert_eq!(s.segments_abandoned.current, 0);
    assert_eq!(s.pages_abandoned.current, 0);
    if MI_STAT > 0 {
        assert_eq!(s.malloc_normal.current, 0);
        assert_eq!(s.malloc_huge.current, 0);
        assert_eq!(s.pages.current, 0, "{:?}", s.pages);
        assert_eq!(s.page_bins.iter().map(|b| b.current).sum::<i64>(), 0);
        assert_eq!(s.malloc_bins.iter().map(|b| b.current).sum::<i64>(), 0);
    }

    // Blocks freed by another thread are counted once: by the thread that
    // frees, not again when the owner takes them off its delayed list.
    let before = merged();
    let blocks: Vec<usize> = (0..2000).map(|_| malloc(64) as usize).collect();
    let huge = malloc(LARGE_OBJ_SIZE_MAX * 2) as usize;
    std::thread::spawn(move || {
        for p in blocks {
            unsafe { free(p as *mut u8) };
        }
        unsafe { free(huge as *mut u8) };
    })
    .join()
    .unwrap();
    collect(true);
    let after = merged();
    if MI_STAT > 0 {
        assert_eq!(
            after.malloc_normal_count.total - before.malloc_normal_count.total,
            2000
        );
        assert_eq!(after.malloc_normal.current, before.malloc_normal.current);
        assert_eq!(after.malloc_huge.current, before.malloc_huge.current);
        assert_eq!(after.pages.current, before.pages.current);
    }

    // A thread that ends with live blocks abandons its pages; this thread's
    // forced collect (the main thread's would) or its frees take them back.
    let leaked = std::thread::spawn(|| malloc(64) as usize).join().unwrap();
    let s = merged();
    assert_eq!(s.segments_abandoned.current, 1);
    assert_eq!(s.pages_abandoned.current, 1);
    unsafe { free(leaked as *mut u8) };
    // A collect frees the abandoned segment, empty now
    // (`_mi_abandoned_collect`).
    collect(true);
    let s = merged();
    assert_eq!(s.segments_abandoned.current, 0);
    assert_eq!(s.pages_abandoned.current, 0);

    // The statistics are a thread's (`tld->stats`): what a heap that is not
    // the default heap counts is merged with them, while the heap lives.
    let before = merged();
    let other = init::create_heap(0, true, 0);
    let live = unsafe {
        heap_malloc(
            rs_alloc::testing::alloc::heap_of(other),
            LARGE_OBJ_SIZE_MAX * 2,
        )
    };
    assert_eq!(
        merged().malloc_huge_count.total - before.malloc_huge_count.total,
        1,
        "a heap's count did not reach its thread's statistics"
    );
    unsafe {
        free(live);
        init::heap_delete(other);
    }

    // A deleted heap's pages go to the backing heap; a destroyed heap's live
    // blocks are counted as freed.
    let before = merged();
    let deleted = init::create_heap(0, true, 0);
    let destroyed = init::create_heap(0, true, 0);
    unsafe {
        free(heap_malloc(rs_alloc::testing::alloc::heap_of(deleted), 64));
        let _live = heap_malloc(rs_alloc::testing::alloc::heap_of(destroyed), 64);
        let _live = heap_malloc(
            rs_alloc::testing::alloc::heap_of(destroyed),
            MEDIUM_OBJ_SIZE_MAX * 4,
        );
        init::heap_delete(deleted);
        init::heap_destroy(destroyed);
    }
    // The deleted heap's empty page went to the backing heap.
    collect(false);
    let after = merged();
    assert_eq!(
        after.malloc_huge_count.total - before.malloc_huge_count.total,
        1
    );
    if MI_STAT > 0 {
        assert_eq!(
            after.malloc_normal_count.total - before.malloc_normal_count.total,
            2
        );
        assert_eq!(after.malloc_normal.current, before.malloc_normal.current);
        assert_eq!(after.malloc_huge.current, before.malloc_huge.current);
        assert_eq!(after.pages.current, before.pages.current);
    }
    assert_eq!(after.segments.current, before.segments.current);

    // The elapsed time runs from the process initialisation.
    let (elapsed, ..) = stats::process_info();
    assert!(elapsed < 600_000, "elapsed {elapsed} ms");

    // `mi_stats_reset` zeroes the main statistics.
    stats::stats_reset();
    let s = merged();
    assert_eq!(s.mmap_calls.total, 0);
    assert_eq!(s.malloc_huge_count.total, 0);

    // `mi_process_done` prints the statistics under `show_stats`, once.
    // SAFETY: `output` ignores its context and may be called from any thread.
    unsafe { options::register_output(Some(output), core::ptr::null_mut()) };
    // SAFETY: `destroy_on_exit` is off: nothing is released.
    unsafe { init::process_done() };
    assert_eq!(*OUTPUT.lock().unwrap(), "", "printed without show_stats");
    options::option_set(1, 1);
    // SAFETY: as above.
    unsafe { init::process_done() };
    assert_eq!(*OUTPUT.lock().unwrap(), "", "process_done ran twice");
    stats::stats_print_out(None);
    let report = OUTPUT.lock().unwrap().clone();
    assert!(report.starts_with("heap stats:"), "{report}");
    for label in [
        "reserved:",
        "committed:",
        "segments:",
        "threads:",
        "elapsed:",
    ] {
        assert!(report.contains(label), "no `{label}` line: {report}");
    }
    // SAFETY: no function is registered.
    unsafe { options::register_output(None, core::ptr::null_mut()) };
    options::option_set(1, 0);
}
