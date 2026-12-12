//! The statistics over a heap's, a thread's and the process's life, in
//! upstream v3's form: a theap counts what its pages allocate and free,
//! lazily, per page; its counts move into its heap at a collect, on a
//! merge and at the thread's end; `mi_stats_get` adds the heaps' to the
//! subprocess's. Everything allocated and freed balances.
//!
//! Own test binary with one test: the statistics are process-wide and the
//! assertions are exact.
#![cfg(all(feature = "std", not(miri)))]
#![allow(clippy::undocumented_unsafe_blocks)] // frees of blocks this test allocated

use rs_alloc::capi::options::{self, OutputTo};
use rs_alloc::tooling::mimalloc::{
    self as mi, MiStats, free, malloc, process_done, process_info, stats_get, stats_merge,
    stats_print_out,
};
use rs_alloc::tooling::page::{LARGE_MAX_OBJ_SIZE, MEDIUM_MAX_OBJ_SIZE, SMALL_MAX_OBJ_SIZE};
use rs_alloc::tooling::stats::MI_STAT;
use std::sync::Mutex;

/// `mi_option_show_stats`.
const SHOW_STATS: usize = 1;
/// `mi_option_purge_delay`.
const PURGE_DELAY: usize = 15;

/// The statistics after moving the calling thread's in, its pages' lazy
/// counts first.
fn merged() -> MiStats {
    mi::collect(false);
    stats_merge();
    stats_get()
}

static OUTPUT: Mutex<String> = Mutex::new(String::new());

unsafe extern "C" fn output(msg: *const core::ffi::c_char, _arg: *mut core::ffi::c_void) {
    let msg = unsafe { core::ffi::CStr::from_ptr(msg) };
    OUTPUT.lock().unwrap().push_str(msg.to_str().unwrap());
}

/// Two binned blocks (small, medium) and two huge ones.
fn sizes() -> [usize; 4] {
    [
        SMALL_MAX_OBJ_SIZE / 2,
        MEDIUM_MAX_OBJ_SIZE / 2,
        LARGE_MAX_OBJ_SIZE * 4,
        LARGE_MAX_OBJ_SIZE * 400,
    ]
}

#[test]
fn statistics_follow_the_heap_thread_and_process() {
    options::option_set(PURGE_DELAY, 0); // no freed slice stays committed
    unsafe { free(malloc(1)) }; // the process is initialised, and the clock runs
    let start = merged();

    // A thread allocates and frees; its statistics reach the process's when
    // it ends, with nothing left in use.
    std::thread::spawn(move || {
        let ps = sizes().map(malloc);
        assert!(ps.iter().all(|p| !p.is_null()));
        let s = merged();
        assert_eq!(s.threads.current, start.threads.current + 1);
        assert!(s.committed.current > 0);
        if MI_STAT > 0 {
            assert_eq!(
                s.malloc_huge_count.total - start.malloc_huge_count.total,
                2,
                "the huge blocks"
            );
            assert_eq!(
                s.malloc_normal_count.total - start.malloc_normal_count.total,
                2
            );
            assert!(
                s.malloc_huge.current - start.malloc_huge.current
                    >= (LARGE_MAX_OBJ_SIZE * 404) as i64
            );
            assert_eq!(s.pages.current - start.pages.current, 4);
        }
        for p in ps {
            unsafe { free(p) };
        }
        // No merge here: the thread's end does it.
    })
    .join()
    .unwrap();
    let s = stats_get();
    assert_eq!(s.threads.current, start.threads.current);
    if MI_STAT > 0 {
        assert_eq!(s.malloc_huge_count.total - start.malloc_huge_count.total, 2);
        assert_eq!(
            s.malloc_count.total - start.malloc_count.total,
            s.free_count.total - start.free_count.total,
            "allocations and frees do not balance"
        );
        assert_eq!(s.allocated.current, start.allocated.current);
        assert_eq!(s.malloc_normal.current, start.malloc_normal.current);
        assert_eq!(s.malloc_huge.current, start.malloc_huge.current);
        assert_eq!(
            s.malloc_bins.iter().map(|b| b.current).sum::<i64>(),
            start.malloc_bins.iter().map(|b| b.current).sum::<i64>()
        );
    }
    assert_eq!(s.pages_abandoned.current, start.pages_abandoned.current);

    // Blocks freed by another thread are counted once: by the page's owner,
    // when it collects them.
    let before = merged();
    let blocks: Vec<usize> = (0..2000).map(|_| malloc(64) as usize).collect();
    let huge = malloc(LARGE_MAX_OBJ_SIZE * 400) as usize;
    std::thread::spawn(move || {
        for p in blocks {
            unsafe { free(p as *mut u8) };
        }
        unsafe { free(huge as *mut u8) };
    })
    .join()
    .unwrap();
    mi::collect(true);
    let after = merged();
    if MI_STAT > 0 {
        assert_eq!(
            after.malloc_normal_count.total - before.malloc_normal_count.total,
            2000
        );
        assert_eq!(after.free_count.total - before.free_count.total, 2001);
        assert_eq!(after.malloc_normal.current, before.malloc_normal.current);
        assert_eq!(after.malloc_huge.current, before.malloc_huge.current);
        assert_eq!(after.pages.current, before.pages.current);
    }

    // A thread that ends with live blocks abandons its pages; this thread's
    // free of the last block frees the page.
    let leaked = std::thread::spawn(|| malloc(64) as usize).join().unwrap();
    assert_eq!(
        merged().pages_abandoned.current,
        before.pages_abandoned.current + 1
    );
    unsafe { free(leaked as *mut u8) };
    mi::collect(true);
    assert_eq!(
        merged().pages_abandoned.current,
        before.pages_abandoned.current
    );

    // Warm up before measuring. The main heap allocates the heap descriptor
    // and its page bookkeeping. The theap itself comes from an arena.
    let other = mi::Heap::new().expect("heap");
    unsafe { free(other.malloc(64)) };
    let before = merged();
    let live = other.malloc(LARGE_MAX_OBJ_SIZE * 400);
    assert!(!live.is_null());
    other.collect(false);
    if MI_STAT > 0 {
        assert_eq!(other.stats_get().malloc_huge_count.total, 1);
        assert_eq!(other.stats_get().malloc_normal_count.total, 1);
        assert_eq!(
            merged().malloc_huge_count.total - before.malloc_huge_count.total,
            1,
            "a heap's count is not in the process's statistics"
        );
    }
    unsafe { free(live) };
    other.delete();

    // A deleted heap's blocks live on in the main heap; a destroyed heap's
    // live blocks are counted as freed.
    let before = merged();
    let deleted = mi::Heap::new().expect("heap");
    let destroyed = mi::Heap::new().expect("heap");
    let kept = deleted.malloc(64);
    assert!(!kept.is_null());
    let _live = destroyed.malloc(64);
    let _live = destroyed.malloc(MEDIUM_MAX_OBJ_SIZE * 4);
    deleted.delete();
    unsafe { destroyed.destroy() };
    unsafe { free(kept) };
    mi::collect(true);
    let after = merged();
    if MI_STAT > 0 {
        assert_eq!(
            after.malloc_count.total - before.malloc_count.total,
            after.free_count.total - before.free_count.total,
            "the destroyed heap's blocks are not counted as freed"
        );
        assert_eq!(after.allocated.current, before.allocated.current);
        assert_eq!(after.malloc_normal.current, before.malloc_normal.current);
        assert_eq!(after.malloc_huge.current, before.malloc_huge.current);
        assert_eq!(after.pages.current, before.pages.current);
    }
    assert_eq!(after.heaps.current, before.heaps.current);

    // The elapsed time runs from the process initialisation.
    let elapsed = process_info().elapsed_msecs;
    assert!(elapsed < 600_000, "elapsed {elapsed} ms");

    // `mi_process_done` prints the statistics under `show_stats`, once.
    // SAFETY: `output` ignores its context and may be called from any thread.
    unsafe { options::register_output(Some(output), core::ptr::null_mut()) };
    options::option_set(SHOW_STATS, 1);
    // SAFETY: `destroy_on_exit` is off: nothing is released.
    unsafe { process_done() };
    let report = core::mem::take(&mut *OUTPUT.lock().unwrap());
    assert!(!report.is_empty(), "process_done printed nothing");
    // SAFETY: as above.
    unsafe { process_done() };
    assert_eq!(*OUTPUT.lock().unwrap(), "", "process_done ran twice");
    options::option_set(SHOW_STATS, 0);
    // SAFETY: no function is registered.
    unsafe { options::register_output(None, core::ptr::null_mut()) };

    // To an output of the caller's.
    // SAFETY: `output` ignores its context and may be called from any thread.
    stats_print_out(Some(unsafe {
        OutputTo::new(output, core::ptr::null_mut())
    }));
    let report = OUTPUT.lock().unwrap().clone();
    for label in ["reserved", "committed", "pages", "threads", "elapsed"] {
        assert!(report.contains(label), "no `{label}` line: {report}");
    }
}
