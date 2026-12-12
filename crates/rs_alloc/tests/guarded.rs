//! Guarded objects (`--features guarded`, upstream's `MI_GUARDED`): a
//! sampled object ends right in front of a protected OS page, inside a
//! block of whole OS pages of an ordinary page. A write past it faults; a
//! free lifts the guard, and the block serves the next request in full.
//! `guarded_sample_rate` counts requested bytes, as upstream v3. Each
//! scenario that can fault runs in a child process (the fault kills
//! whoever runs it) and the parent asserts how the child ended.
#![cfg(all(feature = "guarded", unix, not(miri)))]

use std::os::unix::process::ExitStatusExt;
use std::process::Command;

use rs_alloc::tooling::mimalloc as mi;
use rs_alloc::tooling::page_map::safe_ptr_page;

const MARKER: &str = "RS_ALLOC_V3_GUARDED_CHILD";
const SURVIVED: &str = "child survived";
const SIGBUS: i32 = libc::SIGBUS;
const SIGSEGV: i32 = libc::SIGSEGV;

/// Run this test binary again with `scenario` in [`MARKER`]; the output and
/// the signal that ended the child, if any.
fn run_child(scenario: &str, test: &str) -> (String, Option<i32>) {
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, scenario)
        .args([test, "--exact", "--test-threads=1", "--nocapture"])
        .output()
        .expect("spawn child");
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (output, out.status.signal())
}

/// The scenario this process runs as a child, if it is one.
fn child() -> Option<String> {
    std::env::var(MARKER).ok()
}

/// Every allocation that reaches the generic path is guarded.
fn guard_all() {
    mi::guarded_set_size_bound(0, usize::MAX);
    // Through 0, so that no countdown is left of an earlier rate.
    mi::guarded_set_sample_rate(0, 0);
    mi::guarded_set_sample_rate(1, 1);
}

/// Write the usable bytes of `p` and `extra` bytes past them, then
/// report survival.
fn write_past(p: *mut u8, extra: usize) -> ! {
    assert!(!p.is_null());
    // SAFETY: a live allocation.
    let usable = unsafe { mi::usable_size(p) };
    for i in 0..usable + extra {
        // SAFETY: the usable bytes, then the overflow under test.
        unsafe { std::ptr::write_volatile(p.add(i), 0x41) };
    }
    println!("{SURVIVED}");
    std::process::exit(0);
}

fn assert_faults(scenario: &str, test: &str) {
    let (output, signal) = run_child(scenario, test);
    assert!(
        !output.contains(SURVIVED),
        "[{scenario}] not detected\n{output}"
    );
    assert!(
        signal == Some(SIGSEGV) || signal == Some(SIGBUS),
        "[{scenario}] not a fault: {signal:?}\n{output}"
    );
}

#[test]
fn an_overflow_of_a_guarded_object_faults() {
    match child().as_deref() {
        Some("overflow") => {
            guard_all();
            write_past(mi::malloc(3000), 1)
        }
        Some(_) => return,
        None => {}
    }
    assert_faults("overflow", "an_overflow_of_a_guarded_object_faults");
}

#[test]
fn an_overflow_of_an_aligned_guarded_object_faults() {
    match child().as_deref() {
        Some("aligned") => {
            guard_all();
            write_past(mi::malloc_aligned(3000, 256), 1)
        }
        Some(_) => return,
        None => {}
    }
    assert_faults("aligned", "an_overflow_of_an_aligned_guarded_object_faults");
}

/// The usable bytes of a guarded object are all writable, and the block
/// of a freed one is writable in full by its next tenant.
#[test]
fn the_usable_bytes_of_a_guarded_object_are_writable() {
    match child().as_deref() {
        Some("usable") => {
            guard_all();
            let p = mi::malloc(3000);
            // SAFETY: a live allocation, freed once.
            unsafe { mi::free(p) };
            mi::guarded_set_sample_rate(0, 0);
            // The size class of the guarded block (two OS pages).
            let q = mi::malloc(8000);
            // SAFETY: a live allocation.
            let n = unsafe { mi::usable_size(q) };
            for i in 0..n {
                // SAFETY: the usable bytes of `q`.
                unsafe { std::ptr::write_volatile(q.add(i), 0x41) };
            }
            guard_all();
            write_past(mi::malloc(3000), 0)
        }
        Some(_) => return,
        None => {}
    }
    let (output, signal) = run_child(
        "usable",
        "the_usable_bytes_of_a_guarded_object_are_writable",
    );
    assert!(output.contains(SURVIVED), "{signal:?}\n{output}");
}

/// The OS page size.
fn os_page_size() -> usize {
    rs_alloc::capi::os::os_page_size()
}

/// The block size of the page of `p`, a live allocation.
fn block_size_of(p: *mut u8) -> usize {
    let page = safe_ptr_page(p).expect("a page");
    // SAFETY: the page of a live block.
    unsafe { page.as_ref() }.block_size()
}

/// The padding a `secure` build adds to each request.
const PADDING: usize = if cfg!(feature = "secure") { 8 } else { 0 };

/// Under `secure`, the latest blocks a page's owner freed are held back
/// from reuse: up to this many.
fn held_back() -> usize {
    if cfg!(feature = "secure") { 16 } else { 0 }
}

/// `p`, an allocation of `size` bytes, is a guarded object: its block holds
/// an OS page more than the object, and the object (with its padding),
/// rounded up to `MAX_ALIGN_SIZE`, ends at an OS page boundary.
fn is_guarded(p: *mut u8, size: usize) -> bool {
    let obj = (size + PADDING).next_multiple_of(16);
    // SAFETY: a live allocation.
    let usable = unsafe { mi::usable_size(p) };
    block_size_of(p) >= obj + os_page_size()
        && usable == obj
        && (p.addr() + usable).is_multiple_of(os_page_size())
}

/// Unsampled requests that take blocks of `bsize` bytes, each written
/// whole, until every address of `guards` (the former guard pages of freed
/// guarded blocks) is in one of them, but for those held back: a guard
/// left protected faults here.
fn reuse_covers(bsize: usize, mut guards: Vec<usize>) {
    mi::guarded_set_sample_rate(0, 0);
    // The padding of a `secure` build is added back.
    let req = bsize - 16;
    let mut held = Vec::new();
    for _ in 0..4096 {
        if guards.len() <= held_back() {
            break;
        }
        let q = mi::malloc(req);
        assert!(!q.is_null());
        assert_eq!(block_size_of(q), bsize, "request {req}");
        // SAFETY: a live allocation, written within its usable bytes.
        let us = unsafe { mi::usable_size(q) };
        // SAFETY: as above.
        unsafe { q.write_bytes(0xA5, us) };
        held.push(q);
        guards.retain(|&g| !(q.addr()..q.addr() + us).contains(&g));
    }
    assert!(
        guards.len() <= held_back(),
        "{} freed guarded blocks were not served again",
        guards.len()
    );
    for q in held {
        // SAFETY: live allocations, freed once.
        unsafe { mi::free(q) };
    }
    guard_all();
}

/// `n` guarded objects of `size` bytes, a size above the small ones: each
/// such request takes the generic path, where sampling is (a small request
/// takes it only when its page has no free block). Requests not sampled
/// are freed.
fn guarded_objects(n: usize, size: usize) -> Vec<*mut u8> {
    assert!(size > 1024, "a small size");
    let (mut guarded, mut other) = (Vec::new(), Vec::new());
    while guarded.len() < n {
        let p = mi::malloc(size);
        assert!(!p.is_null());
        if is_guarded(p, size) {
            guarded.push(p);
        } else {
            other.push(p);
        }
        assert!(other.len() < 1024, "malloc({size}) not sampled");
    }
    for p in other {
        // SAFETY: live allocations, freed once.
        unsafe { mi::free(p) };
    }
    guarded
}

/// Run `body` in a child process (this test, `--exact name`), where a
/// write to a page left protected kills the child instead of the suite.
fn in_child(name: &str, body: impl FnOnce()) {
    if child().as_deref() == Some(name) {
        body();
        std::process::exit(0);
    }
    if child().is_some() {
        return;
    }
    let out = Command::new(std::env::current_exe().expect("current_exe"))
        .env(MARKER, name)
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .output()
        .expect("spawn child");
    assert!(
        out.status.success(),
        "{name}: child failed ({}):\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A guarded object ends at its guard page; freed, its block is an ordinary
/// block again, writable to its end, and the page serves the next request.
#[test]
fn freed_guarded_blocks_are_writable_again() {
    in_child("freed_guarded_blocks_are_writable_again", || {
        guard_all();
        let ps = os_page_size();
        // A small size: its first request takes the generic path.
        for size in [1usize, 100] {
            let p = mi::malloc(size);
            assert!(is_guarded(p, size), "malloc({size}) not guarded");
            let bsize = block_size_of(p);
            // SAFETY: a live allocation, written within its usable bytes,
            // then freed once.
            let guard = unsafe {
                let us = mi::usable_size(p);
                p.write_bytes(0x5A, us);
                mi::free(p);
                p.addr() + us
            };
            reuse_covers(bsize, vec![guard]);
        }
        for size in [2000, 4000, 3 * ps] {
            let ps = guarded_objects(64, size);
            let bsize = block_size_of(ps[0]);
            let guards = ps
                .into_iter()
                .map(|p| {
                    // SAFETY: a live allocation, written within its usable
                    // bytes, then freed once.
                    unsafe {
                        let us = mi::usable_size(p);
                        p.write_bytes(0x5A, us);
                        mi::free(p);
                        p.addr() + us
                    }
                })
                .collect();
            reuse_covers(bsize, guards);
        }
    });
}

/// A guarded object freed by another thread loses its guard there and its
/// block reaches the owner's lists; the owner reuses it.
#[test]
fn a_remote_free_lifts_the_guard() {
    in_child("a_remote_free_lifts_the_guard", || {
        guard_all();
        let ps = guarded_objects(64, 2000);
        let bsize = block_size_of(ps[0]);
        // SAFETY: live allocations.
        let guards = ps
            .iter()
            .map(|&p| p.addr() + unsafe { mi::usable_size(p) })
            .collect();
        let addrs: Vec<usize> = ps.into_iter().map(|p| p.expose_provenance()).collect();
        std::thread::spawn(move || {
            for a in addrs {
                // SAFETY: live allocations of the parent thread, freed once.
                unsafe { mi::free(core::ptr::with_exposed_provenance_mut(a)) };
            }
        })
        .join()
        .expect("remote free thread");
        mi::collect(true);
        reuse_covers(bsize, guards);
    });
}

/// A guarded object starts at a `MAX_ALIGN_SIZE` boundary and its usable
/// extent ends at the guard: it cannot be expanded past it, and a moving
/// realloc copies it. A zeroed allocation clears it on a recycled block.
/// An aligned request without an offset is sampled too
/// (`mi_theap_malloc_guarded_aligned`); one with an offset is not.
#[test]
fn a_guarded_object_is_aligned_bounded_and_zeroed() {
    let padding = cfg!(feature = "secure");
    // Each test runs on a thread of its own: its main theap is its own.
    guard_all();
    for size in [1usize, 13, 24, 100, 5000] {
        let p = mi::malloc(size);
        assert!(!p.is_null());
        assert!(is_guarded(p, size), "malloc({size}) not guarded");
        assert_eq!(p.addr() % 16, 0, "guarded malloc({size}) = {p:?}");
        // SAFETY: `p` is a live allocation; the realloc consumes it and
        // the block it returns is freed once.
        unsafe {
            let us = mi::usable_size(p);
            let b = || mi::LiveBlock::from_raw(p);
            if !padding {
                assert_eq!(mi::expand(b(), us), p);
            }
            assert!(mi::expand(b(), us + 1).is_null(), "expand past the guard");
            p.write_bytes(0xEE, us);
            let q = mi::realloc(p, 70_000);
            assert!(!q.is_null());
            for i in 0..size {
                assert_eq!(q.add(i).read(), 0xEE, "realloc lost byte {i} of {size}");
            }
            mi::free(q);
        }
    }
    for _ in 0..8 {
        let p = mi::malloc(5000);
        // SAFETY: a live allocation, freed once.
        unsafe {
            p.write_bytes(0xEE, 5000);
            mi::free(p);
        }
        let z = mi::zalloc(5000);
        assert!(is_guarded(z, 5000));
        // SAFETY: a live allocation of `usable_size` bytes, freed once.
        unsafe {
            let us = mi::usable_size(z);
            assert!(
                (0..us).all(|i| z.add(i).read() == 0),
                "dirty guarded zalloc"
            );
            mi::free(z);
        }
        let z = mi::zalloc_aligned_at(3000, 64, 8);
        assert!(!z.is_null());
        assert!(!is_guarded(z, 3000), "aligned-at with an offset guarded");
        assert_eq!((z.addr() + 8) % 64, 0, "zalloc_aligned_at = {z:?}");
        // SAFETY: as above.
        unsafe {
            assert!(
                (0..3000).all(|i| z.add(i).read() == 0),
                "dirty zalloc_aligned_at"
            );
            z.write_bytes(0xEE, 3000);
            mi::free(z);
        }
    }
    for (size, align) in [(100usize, 64usize), (1000, 32), (3000, 256), (2000, 4096)] {
        let p = mi::malloc_aligned(size, align);
        assert!(!p.is_null());
        // SAFETY: a live allocation.
        let end = p.addr() + unsafe { mi::usable_size(p) };
        assert!(
            end.is_multiple_of(os_page_size()) && block_size_of(p) >= os_page_size() + size,
            "aligned({size}, {align}) not guarded"
        );
        assert_eq!(p.addr() % align, 0, "aligned({size}, {align}) = {p:?}");
        // SAFETY: a live allocation, freed once.
        unsafe {
            assert!(mi::usable_size(p) >= size);
            p.write_bytes(0xEE, size);
            mi::free(p);
        }
    }
    mi::guarded_set_sample_rate(0, 0);
}
