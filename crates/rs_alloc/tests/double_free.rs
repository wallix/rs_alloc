//! Double frees.
//!
//! Under `secure` (upstream's `MI_SECURE=4`) every free checks the block's
//! padding and marks it freed, so a second free of the block is seen,
//! whichever thread made either free: it is reported (`EAGAIN`, "double
//! free detected") and dropped, as upstream v3 does. A dropped free leaves
//! the block off every free list: no block is handed out twice. A second
//! free of a singleton block finds no page any more and is refused as an
//! invalid pointer.
//!
//! A build without `secure` checks no double free (upstream parity); the
//! cycle a local double free leaves on `local_free` aborts the forced
//! collect that walks the list in a debug build.
//!
//! Each scenario runs in a child process, which re-executes this binary
//! with a marker variable set: the report goes to its stderr, and a
//! failure kills only the child.

#[cfg(feature = "secure")]
use rs_alloc::tooling::mimalloc as mi;

#[cfg(feature = "secure")]
const MARKER: &str = "RS_ALLOC_DOUBLE_FREE_CHILD";
#[cfg(feature = "secure")]
const SURVIVED: &str = "child survived";

/// Free `p` from another thread.
#[cfg(feature = "secure")]
fn free_remote(p: *mut u8) {
    let addr = p.expose_provenance();
    std::thread::spawn(move || {
        // SAFETY: a block of the allocator, as the caller has it.
        unsafe { mi::free(core::ptr::with_exposed_provenance_mut(addr)) };
    })
    .join()
    .expect("remote free thread");
}

/// Two blocks of `size` bytes allocated by a thread that then ends, the
/// second kept live so that the page stays; `alloc` allocates on it.
#[cfg(feature = "secure")]
fn allocated_by_a_dead_thread(alloc: fn() -> (*mut u8, *mut u8)) -> *mut u8 {
    let (addr, _keep) = std::thread::spawn(move || {
        let (p, keep) = alloc();
        assert!(!p.is_null() && !keep.is_null());
        (p.expose_provenance(), keep.expose_provenance())
    })
    .join()
    .expect("allocating thread");
    core::ptr::with_exposed_provenance_mut(addr)
}

/// The child: make the double free of `mode`, then check that no block of
/// its size is handed out twice.
#[cfg(feature = "secure")]
fn child(mode: &str) -> ! {
    let size = if mode == "large" { 2 << 20 } else { 64 };
    let neighbour = mi::malloc(size); // keeps the page in use
    let p = match mode {
        "abandoned" => allocated_by_a_dead_thread(|| (mi::malloc(64), mi::malloc(64))),
        "first-class" => allocated_by_a_dead_thread(|| {
            // Never deleted: its theap of the thread is abandoned at exit.
            let h = mi::Heap::new().expect("a heap");
            (h.malloc(64), h.malloc(64))
        }),
        "set-default" => allocated_by_a_dead_thread(|| {
            let h = mi::Heap::new().expect("a heap");
            // SAFETY: a live heap, never deleted.
            let heap = unsafe { h.into_raw().as_ref() };
            let theap = mi::heap_get_theap(heap).expect("a theap");
            // SAFETY: the theap of this thread just returned.
            mi::theap_set_default(Some(unsafe { theap.as_ref() }));
            (mi::malloc(64), mi::malloc(64))
        }),
        _ => mi::malloc(size),
    };
    let other = mi::malloc(size);
    assert!(!neighbour.is_null() && !p.is_null() && !other.is_null());
    // SAFETY: `p` and `other` are live blocks; the second free of `p` is
    // the defect under test, which the allocator refuses.
    unsafe {
        match mode {
            "interleaved" => {
                mi::free(p);
                mi::free(other);
                mi::free(p);
            }
            "remote-then-local" => {
                free_remote(p);
                mi::free(p);
            }
            "remote" => {
                free_remote(other);
                free_remote(p);
                free_remote(p);
            }
            _ => {
                mi::free(p);
                mi::free(p);
            }
        }
    }
    let blocks: Vec<*mut u8> = (0..64).map(|_| mi::malloc(size)).collect();
    for (i, q) in blocks.iter().enumerate() {
        assert!(!q.is_null());
        assert!(
            !blocks[..i].contains(q),
            "[{mode}] a block handed out twice"
        );
    }
    println!("{SURVIVED}");
    std::process::exit(0);
}

/// A second free is reported and dropped, from the owning thread or
/// another, into a page of the thread, of a thread that ended, of a heap
/// of its own or of a default theap the thread set.
#[cfg(feature = "secure")]
#[cfg_attr(miri, ignore)] // spawns a child process
#[test]
fn a_double_free_is_reported_and_dropped() {
    const TEST: &str = "a_double_free_is_reported_and_dropped";
    if let Ok(mode) = std::env::var(MARKER) {
        child(&mode);
    }
    for (mode, report) in [
        ("local", "double free detected"),
        ("interleaved", "double free detected"),
        ("remote", "double free detected"),
        ("remote-then-local", "double free detected"),
        ("abandoned", "double free detected"),
        ("first-class", "double free detected"),
        ("set-default", "double free detected"),
        ("large", "invalid pointer"),
    ] {
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .env(MARKER, mode)
            .env("MIMALLOC_SHOW_ERRORS", "1")
            .args([TEST, "--exact", "--test-threads=1", "--nocapture"])
            .output()
            .expect("spawn child");
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && all.contains(SURVIVED),
            "[{mode}] the child failed ({}):\n{all}",
            out.status
        );
        assert!(all.contains(report), "[{mode}] not reported:\n{all}");
    }
}

#[cfg(all(unix, not(feature = "secure"), debug_assertions))]
const LOCAL_CYCLE_MARKER: &str = "RS_ALLOC_LOCAL_FREE_CYCLE_CHILD";

/// Without `secure` a local double free goes unchecked and links its block
/// to itself on `local_free`. A debug build aborts the forced collect that
/// walks the list (`EFAULT`, "corrupted local-free list"); the walk has no
/// other end, so the parent gives the child a deadline.
#[cfg(all(unix, not(feature = "secure"), debug_assertions))]
#[cfg_attr(miri, ignore)] // spawns a child process
#[test]
fn local_free_cycle_aborts_a_forced_collect() {
    use rs_alloc::tooling::mimalloc as mi;
    use std::os::unix::process::ExitStatusExt;
    const SIGABRT: i32 = 6;

    if std::env::var(LOCAL_CYCLE_MARKER).is_ok() {
        let a = mi::malloc(64);
        // Two live neighbours: the page's `used` count stays above 0.
        let (b, c) = (mi::malloc(64), mi::malloc(64));
        assert!(!a.is_null() && !b.is_null() && !c.is_null());
        // SAFETY: `a` is live and ours; its second free is the defect.
        unsafe {
            mi::free(a);
            mi::free(a);
        }
        mi::collect(true);
        eprintln!("child: the forced collect RETURNED");
        std::process::exit(97);
    }

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = std::process::Command::new(exe)
        .env(LOCAL_CYCLE_MARKER, "1")
        .args([
            "--exact",
            "local_free_cycle_aborts_a_forced_collect",
            "--nocapture",
        ])
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn child");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for child") {
            break status;
        }
        if std::time::Instant::now() > deadline {
            child.kill().expect("kill child");
            child.wait().expect("reap child");
            panic!("the forced collect did not end: the walk of `local_free` is unbounded");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(
        status.signal(),
        Some(SIGABRT),
        "expected the child to terminate with SIGABRT, got {status:?}"
    );
}
