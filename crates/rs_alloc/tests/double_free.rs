//! Double-free detection must ABORT, not corrupt.
//!
//! Without the check in `page_push_local`, freeing a block twice wraps the
//! page's `used` counter to `u32::MAX`: the page never retires and the same
//! block sits on the free list twice, so a later pair of allocations hand the
//! SAME memory to two owners. That is silent heap corruption, and it is the
//! precise failure this allocator exists to prevent.
//!
//! Testing an abort needs a child process — the abort kills whoever runs it —
//! so the test re-executes its own binary with a marker variable set.

use std::process::Command;

const MARKER: &str = "RS_ALLOC_DOUBLE_FREE_CHILD";

/// The child: free the same block twice and expect never to return.
fn child_double_free() -> ! {
    let p = rs_alloc::alloc::malloc(64);
    assert!(!p.is_null(), "child: malloc failed");
    // SAFETY: p is live and ours.
    unsafe { rs_alloc::alloc::free(p) };
    // SAFETY: DELIBERATELY WRONG — this is the bug under test. The allocator
    // must abort here rather than return.
    unsafe { rs_alloc::alloc::free(p) };
    // If we get here the detection did not fire. Exit with a code the parent
    // can distinguish from an abort.
    eprintln!("child: second free RETURNED — double free was not detected");
    std::process::exit(97);
}

// Miri cannot run this: it needs `current_exe()` (a `readlink`, blocked by
// Miri's isolation) and a child process, which Miri cannot spawn at all. The
// detection it covers is plain integer arithmetic — nothing Miri would have
// checked — so skipping costs no coverage.
#[cfg_attr(miri, ignore)]
#[test]
fn double_free_aborts_instead_of_corrupting() {
    if std::env::var(MARKER).is_ok() {
        child_double_free();
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, "1")
        // Run only this test in the child, and don't let the harness capture
        // its own abort.
        .args(["--exact", "double_free_aborts_instead_of_corrupting"])
        .output()
        .expect("spawn child");

    assert!(
        !out.status.success(),
        "child exited successfully — a double free was accepted silently"
    );
    assert_ne!(
        out.status.code(),
        Some(97),
        "the second free RETURNED: detection did not fire"
    );
}

const ABANDON_MARKER: &str = "RS_ALLOC_ABANDON_DOUBLE_FREE_CHILD";

/// A block abandoned by a dying thread, then freed twice from another thread.
/// NEVER-page `remote_free` used to push the same block onto `xthread_free`
/// twice and return (OH-rs_alloc-11).
#[cfg_attr(miri, ignore)]
#[test]
fn abandoned_double_free_aborts() {
    if std::env::var(ABANDON_MARKER).is_ok() {
        let addr = std::thread::spawn(|| {
            let p = rs_alloc::alloc::malloc(192);
            assert!(!p.is_null());
            p.expose_provenance()
        })
        .join()
        .expect("allocator thread");
        let p = core::ptr::with_exposed_provenance_mut::<u8>(addr);
        // SAFETY: `p` is live; the SECOND call is the bug under test, and the
        // allocator must abort there rather than return.
        unsafe {
            rs_alloc::alloc::free(p);
            rs_alloc::alloc::free(p);
        }
        eprintln!("child: second free of abandoned block RETURNED");
        std::process::exit(97);
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(ABANDON_MARKER, "1")
        .args(["--exact", "abandoned_double_free_aborts"])
        .output()
        .expect("spawn child");
    assert!(
        !out.status.success(),
        "abandoned double free was accepted silently"
    );
    assert_ne!(
        out.status.code(),
        Some(97),
        "the second free of an abandoned block RETURNED"
    );
}

const SET_DEFAULT_ABANDON_MARKER: &str = "RS_ALLOC_SET_DEFAULT_ABANDON_DF_CHILD";
const FIRST_CLASS_ABANDON_MARKER: &str = "RS_ALLOC_FIRST_CLASS_ABANDON_DF_CHILD";

/// `set_default_heap` then thread exit: the installed heap must be abandoned
/// (NEVER), so a second remote free aborts (OH-rs_alloc-13).
#[cfg_attr(miri, ignore)]
#[test]
fn set_default_heap_abandoned_double_free_aborts() {
    if std::env::var(SET_DEFAULT_ABANDON_MARKER).is_ok() {
        let addr = std::thread::spawn(|| {
            let h = rs_alloc::init::create_heap(0, false, -1);
            assert!(!h.is_null());
            // SAFETY: `h` is a live heap this thread just created and owns.
            unsafe {
                let _prev = rs_alloc::init::set_default_heap(h);
                let p = rs_alloc::alloc::malloc(80);
                assert!(!p.is_null());
                p.expose_provenance()
            }
        })
        .join()
        .expect("set_default thread");
        let p = core::ptr::with_exposed_provenance_mut::<u8>(addr);
        // SAFETY: `p` is live; the SECOND call is the bug under test, and the
        // allocator must abort there rather than return.
        unsafe {
            rs_alloc::alloc::free(p);
            rs_alloc::alloc::free(p);
        }
        eprintln!("child: second free after set_default_heap+exit RETURNED");
        std::process::exit(97);
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(SET_DEFAULT_ABANDON_MARKER, "1")
        .args(["--exact", "set_default_heap_abandoned_double_free_aborts"])
        .output()
        .expect("spawn child");
    assert!(
        !out.status.success(),
        "set_default abandoned double free was accepted silently"
    );
    assert_ne!(
        out.status.code(),
        Some(97),
        "the second free after set_default_heap+exit RETURNED"
    );
}

/// First-class heap leaked at thread exit (never `heap_delete`): second remote
/// free must abort (OH-rs_alloc-13 sibling of the default-heap path).
#[cfg_attr(miri, ignore)]
#[test]
fn first_class_heap_abandoned_double_free_aborts() {
    if std::env::var(FIRST_CLASS_ABANDON_MARKER).is_ok() {
        let addr = std::thread::spawn(|| {
            let h = rs_alloc::init::create_heap(0, false, -1);
            assert!(!h.is_null());
            // SAFETY: `h` is a live heap this thread just created and owns.
            let p = unsafe { rs_alloc::alloc::heap_malloc(h, 64) };
            assert!(!p.is_null());
            p.expose_provenance()
        })
        .join()
        .expect("first-class heap thread");
        let p = core::ptr::with_exposed_provenance_mut::<u8>(addr);
        // SAFETY: `p` is live; the SECOND call is the bug under test, and the
        // allocator must abort there rather than return.
        unsafe {
            rs_alloc::alloc::free(p);
            rs_alloc::alloc::free(p);
        }
        eprintln!("child: second free of first-class abandoned block RETURNED");
        std::process::exit(97);
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(FIRST_CLASS_ABANDON_MARKER, "1")
        .args(["--exact", "first_class_heap_abandoned_double_free_aborts"])
        .output()
        .expect("spawn child");
    assert!(
        !out.status.success(),
        "first-class abandoned double free was accepted silently"
    );
    assert_ne!(
        out.status.code(),
        Some(97),
        "the second free of a first-class abandoned block RETURNED"
    );
}

const LARGE_MARKER: &str = "RS_ALLOC_LARGE_DOUBLE_FREE_CHILD";

/// A LARGE block (a single-block span) freed twice. Its span is now kept
/// carved for same-size reuse (`Heap::large_cache`), with `used == 0`; the
/// second free must find that and abort, where it used to reach a scrubbed
/// slot and abort by a different route.
#[cfg_attr(miri, ignore)]
#[test]
fn large_double_free_aborts() {
    if std::env::var(LARGE_MARKER).is_ok() {
        let n = 2 << 20;
        let p = rs_alloc::alloc::malloc(n);
        assert!(!p.is_null(), "child: malloc failed");
        // SAFETY: p is live and ours.
        unsafe { rs_alloc::alloc::free(p) };
        // SAFETY: DELIBERATELY WRONG — the bug under test.
        unsafe { rs_alloc::alloc::free(p) };
        eprintln!("child: second free of a large block RETURNED");
        std::process::exit(97);
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(LARGE_MARKER, "1")
        // `--nocapture`: the child's own line must reach `out.stderr`, which
        // libtest's capture would otherwise swallow when the child aborts.
        .args(["--exact", "large_double_free_aborts", "--nocapture"])
        .output()
        .expect("spawn child");
    assert!(
        !out.status.success(),
        "a large double free was accepted silently"
    );
    assert_ne!(
        out.status.code(),
        Some(97),
        "the second free RETURNED: detection did not fire"
    );
    // The exit code alone is not enough: when the second free returns, a debug
    // build still dies later (the teardown flush retires the span twice and
    // trips `debug_validate_segment`), so the abort must be the second free's.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("second free of a large block RETURNED"),
        "the second free RETURNED and something later aborted instead:
{stderr}"
    );
}

/// Use the same numeric SIGABRT value as `corruption.rs`.
#[cfg(unix)]
const SIGABRT: i32 = 6;

const REMOTE_THEN_LOCAL_MARKER: &str = "RS_ALLOC_REMOTE_THEN_LOCAL_DF_CHILD";

/// Retirement must abort if a local double free brings `used` to zero
/// while the block is still on the page's cross-thread chain.
#[cfg_attr(miri, ignore)]
#[test]
fn remote_then_local_double_free_aborts() {
    if std::env::var(REMOTE_THEN_LOCAL_MARKER).is_ok() {
        use rs_alloc::segment::{page_of, segment_of};
        // A private heap keeps test harness allocations off these pages.
        let h = rs_alloc::init::create_heap(0, false, -1);
        assert!(!h.is_null());
        // SAFETY: `p` is a live block of this allocator.
        let page = |p: *mut u8| unsafe { page_of(segment_of(p), p) };
        // Fill the first page and spill into a second.
        let mut v = Vec::new();
        loop {
            // SAFETY: `h` is a live heap this thread owns.
            let p = unsafe { rs_alloc::alloc::heap_malloc(h, 64) };
            assert!(!p.is_null());
            let spilled = v.first().is_some_and(|&q| page(q) != page(p));
            v.push(p);
            if spilled {
                break;
            }
        }
        let pg2 = page(*v.last().expect("non-empty"));
        // Allocate more blocks so the second page holds at least two.
        for _ in 0..7 {
            // SAFETY: as above.
            let p = unsafe { rs_alloc::alloc::heap_malloc(h, 64) };
            assert!(!p.is_null());
            v.push(p);
        }
        let (second, first): (Vec<_>, Vec<_>) = v.into_iter().partition(|&p| page(p) == pg2);
        assert!(second.len() >= 2);
        // SAFETY: each pointer passed to `free` is a live block of `h`,
        // except on the intentional second free of `victim`.
        unsafe {
            // Return the first page to the bin so the second retires when empty.
            rs_alloc::alloc::free(first[0]);
            let victim = second[1];
            for &p in &second {
                if p != victim {
                    rs_alloc::alloc::free(p);
                }
            }
            let addr = victim.expose_provenance();
            std::thread::spawn(move || {
                rs_alloc::alloc::free(core::ptr::with_exposed_provenance_mut::<u8>(addr));
            })
            .join()
            .expect("remote free thread");
            rs_alloc::alloc::free(victim);
        }
        eprintln!("child: local free returned after a remote free");
        std::process::exit(97);
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(REMOTE_THEN_LOCAL_MARKER, "1")
        .args([
            "--exact",
            "remote_then_local_double_free_aborts",
            "--nocapture",
        ])
        .output()
        .expect("spawn child");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "child exited successfully after a remote-then-local double free:\n{stderr}"
    );
    assert_ne!(
        out.status.code(),
        Some(97),
        "local free returned after a remote free:\n{stderr}"
    );
    // A setup panic also fails the child process (exit 101).
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            out.status.signal(),
            Some(SIGABRT),
            "expected the child to terminate with SIGABRT:\n{stderr}"
        );
    }
}

/// With a neighbour live, the second free must abort even though `used`
/// does not underflow. Both `secure` and `blockmap` cover adjacent and
/// interleaved local frees. The secure scan also covers the cross-thread chain.
#[cfg(any(feature = "secure", feature = "blockmap"))]
#[cfg_attr(miri, ignore)]
#[test]
fn double_free_with_live_neighbour_aborts() {
    const LIVE_NEIGHBOUR_MARKER: &str = "RS_ALLOC_LIVE_NEIGHBOUR_DF_CHILD";
    if let Ok(mode) = std::env::var(LIVE_NEIGHBOUR_MARKER) {
        let a = rs_alloc::alloc::malloc(64);
        let c = rs_alloc::alloc::malloc(64);
        let b = rs_alloc::alloc::malloc(64); // stays live
        assert!(!a.is_null() && !b.is_null() && !c.is_null());
        // SAFETY: `a` and `c` are live and ours; the second free of `a` is the
        // bug under test.
        unsafe {
            b.write(0x42);
            if mode == "remote" {
                let addr = a.expose_provenance();
                std::thread::spawn(move || {
                    rs_alloc::alloc::free(core::ptr::with_exposed_provenance_mut::<u8>(addr));
                })
                .join()
                .expect("remote free thread");
            } else {
                rs_alloc::alloc::free(a);
            }
            if mode == "interleaved" {
                rs_alloc::alloc::free(c);
            }
            rs_alloc::alloc::free(a);
        }
        eprintln!("child: second free with a live neighbour RETURNED");
        std::process::exit(97);
    }

    // Blockmap records a remote free only when the owner collects the chain.
    let modes: &[&str] = if cfg!(feature = "secure") {
        &["adjacent", "interleaved", "remote"]
    } else {
        &["adjacent", "interleaved"]
    };
    for &mode in modes {
        let exe = std::env::current_exe().expect("current_exe");
        let out = Command::new(exe)
            .env(LIVE_NEIGHBOUR_MARKER, mode)
            .args([
                "--exact",
                "double_free_with_live_neighbour_aborts",
                "--nocapture",
            ])
            .output()
            .expect("spawn child");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "[{mode}] double free with a live neighbour was accepted:\n{stderr}"
        );
        assert_ne!(
            out.status.code(),
            Some(97),
            "[{mode}] the second free RETURNED:\n{stderr}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                out.status.signal(),
                Some(SIGABRT),
                "[{mode}] expected the child to terminate with SIGABRT:\n{stderr}"
            );
        }
    }
}
