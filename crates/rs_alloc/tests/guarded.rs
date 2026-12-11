//! Guarded objects (`MI_GUARDED`): a sampled block ends in a protected
//! OS page and the object is placed against it, inside an ordinary page of
//! its size class. Each test returns early where `MI_GUARDED` is off.
#![cfg(not(miri))] // guard pages need real OS protection

use rs_alloc::testing::alloc::{heap_malloc, heap_zalloc};
use rs_alloc::testing::free::{free, usable_size};
use rs_alloc::testing::init;
use rs_alloc::testing::os::os_page_size;
use rs_alloc::testing::types::{MAX_ALIGN_SIZE, MI_GUARDED, PADDING_SIZE};

/// A heap of this thread that guards every allocation in `[1, max]`.
fn guarding_heap(max: usize) -> *mut init::HeapBox {
    let h = init::create_heap(0, true, 0);
    // SAFETY: a fresh heap of this thread.
    unsafe {
        (*(*h).heap_ptr()).guarded_set_size_bound(1, max);
        (*(*h).heap_ptr()).guarded_set_sample_rate(1, 0);
    }
    h
}

/// Run `body` in a child process (this test, `--exact name`), where a
/// write to a page left protected kills the child instead of the suite.
fn in_child(name: &str, body: impl FnOnce()) {
    const MARKER: &str = "RS_ALLOC_GUARDED_CHILD";
    if std::env::var(MARKER).as_deref() == Ok(name) {
        body();
        std::process::exit(0);
    }
    let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .env(MARKER, name)
        .args(["--exact", name, "--nocapture"])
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

/// The request whose block a guarded object of `size` bytes takes
/// (`_mi_heap_malloc_guarded`'s `req_size`, less the padding the allocation
/// adds back).
fn guarded_request(size: usize) -> usize {
    let ps = os_page_size();
    let obj = size.next_multiple_of(MAX_ALIGN_SIZE);
    let bsize = (obj + size_of::<usize>()).next_multiple_of(MAX_ALIGN_SIZE);
    (bsize + ps).next_multiple_of(ps) - PADDING_SIZE
}

/// Unsampled requests of `req` bytes, each written whole, until every
/// address of `guards` (the former guard pages of freed guarded blocks) is
/// in one of them. They are written to the end: a guard left protected
/// faults here.
///
/// # Safety
/// `h` is a live heap of this thread.
unsafe fn reuse_covers(h: *mut init::HeapBox, req: usize, mut guards: Vec<usize>) {
    // SAFETY: per contract; each block is live until it is freed, once.
    unsafe {
        (*(*h).heap_ptr()).guarded_set_sample_rate(0, 0);
        let mut held = Vec::new();
        for _ in 0..4096 {
            if guards.is_empty() {
                break;
            }
            let q = heap_malloc(rs_alloc::testing::alloc::heap_of(h), req);
            assert!(!q.is_null());
            let us = usable_size(q);
            q.write_bytes(0xA5, us);
            held.push(q);
            guards.retain(|&g| !(q.addr()..q.addr() + us).contains(&g));
        }
        assert!(
            guards.is_empty(),
            "{} freed guarded blocks were not served again",
            guards.len()
        );
        for q in held {
            free(q);
        }
        (*(*h).heap_ptr()).guarded_set_sample_rate(1, 0);
    }
}

/// A guarded object ends at its guard page; freed, its block is an ordinary
/// block again, writable to its end, and the page serves the next request.
#[test]
fn freed_guarded_blocks_are_writable_again() {
    if !MI_GUARDED {
        return;
    }
    in_child("freed_guarded_blocks_are_writable_again", || {
        let h = guarding_heap(1 << 20);
        let ps = os_page_size();
        // SAFETY: heap ours; every pointer is a live block of it, freed once.
        unsafe {
            for size in [1usize, 100, 4000, 3 * ps, 200_000] {
                let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), size);
                assert!(!p.is_null(), "guarded malloc({size})");
                let us = usable_size(p);
                assert_eq!(
                    us,
                    size.next_multiple_of(MAX_ALIGN_SIZE),
                    "usable of {size}"
                );
                assert_eq!((p.addr() + us) % ps, 0, "{size}: not against its guard");
                p.write_bytes(0x5A, us);
                free(p);
                reuse_covers(h, guarded_request(size), vec![p.addr() + us]);
            }
            init::heap_destroy(h);
        }
    });
}

/// `zero` clears the object after it is placed, and the countdown samples
/// one allocation in `rate`.
#[test]
fn zeroed_and_sampled_one_in_rate() {
    if !MI_GUARDED {
        return;
    }
    let h = guarding_heap(1 << 20);
    // SAFETY: as above.
    unsafe {
        let heap = (*h).heap_ptr();
        for _ in 0..4 {
            let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 777);
            p.write_bytes(0xFF, 777);
            free(p);
            let z = heap_zalloc(rs_alloc::testing::alloc::heap_of(h), 777);
            assert!(
                (0..usable_size(z)).all(|i| z.add(i).read() == 0),
                "dirty zalloc"
            );
            free(z);
        }
        (*heap).guarded_set_sample_rate(5, 3);
        let before = (*heap).stats().guarded;
        let ps: Vec<*mut u8> = (0..23)
            .map(|_| heap_malloc(rs_alloc::testing::alloc::heap_of(h), 64))
            .collect();
        // The first after 3 % 5 + 1 = 4 allocations, then every fifth.
        assert_eq!(
            (*heap).stats().guarded - before,
            4,
            "1 in 5 of 23 from the 4th"
        );
        for p in ps {
            free(p);
        }
        init::heap_destroy(h);
    }
}

/// A guarded object freed by another thread loses its guard there and its
/// block reaches the owner's lists; the owner reuses it.
#[test]
fn a_remote_free_lifts_the_guard() {
    if !MI_GUARDED {
        return;
    }
    in_child("a_remote_free_lifts_the_guard", || {
        let h = guarding_heap(1 << 20);
        // SAFETY: as above; the blocks cross threads only to be freed.
        unsafe {
            let ps: Vec<*mut u8> = (0..64)
                .map(|_| heap_malloc(rs_alloc::testing::alloc::heap_of(h), 100))
                .collect();
            let guards = ps.iter().map(|&p| p.addr() + usable_size(p)).collect();
            let addrs: Vec<usize> = ps.into_iter().map(|p| p.expose_provenance()).collect();
            std::thread::spawn(move || {
                for a in addrs {
                    free(core::ptr::with_exposed_provenance_mut(a));
                }
            })
            .join()
            .expect("remote free thread");
            rs_alloc::testing::heap::heap_collect(rs_alloc::testing::alloc::heap_of(h), true);
            reuse_covers(h, guarded_request(100), guards);
            init::heap_destroy(h);
        }
    });
}

/// A write one byte past a guarded object faults (in a child process).
#[cfg(unix)]
#[test]
fn a_write_past_the_object_faults() {
    const MARKER: &str = "RS_ALLOC_GUARDED_FAULT_CHILD";
    if !MI_GUARDED {
        return;
    }
    if let Ok(mode) = std::env::var(MARKER) {
        let h = guarding_heap(1 << 20);
        // SAFETY: a live block of the heap; the write past it is the test.
        unsafe {
            let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 100);
            let us = usable_size(p);
            let at = if mode == "past" { us } else { us - 1 };
            p.add(at).write_volatile(1);
        }
        std::process::exit(0);
    }
    for (mode, faults) in [("last", false), ("past", true)] {
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .env(MARKER, mode)
            .args(["--exact", "a_write_past_the_object_faults", "--nocapture"])
            .output()
            .expect("spawn child");
        assert_eq!(
            !out.status.success(),
            faults,
            "{mode}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// `mi_heap_destroy` of a heap that handed out a guarded object deletes it
/// instead: its live blocks, and their guards, stay.
#[test]
fn destroy_of_a_guarding_heap_keeps_its_blocks() {
    if !MI_GUARDED {
        return;
    }
    let h = guarding_heap(1 << 20);
    // SAFETY: the block stays live after the heap is deleted, as the C
    // contract of `mi_heap_delete` has it, and is freed once.
    unsafe {
        let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 300);
        init::heap_destroy(h);
        p.write_bytes(0x42, usable_size(p));
        free(p);
    }
}
