//! Native integration tests of the prim/os layer.
//! These exercise the REAL OS backend — they are skipped under miri, where
//! `tests/prim_miri.rs` runs the same shapes against the mock.

#![cfg(not(miri))]

use core::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rs_alloc::testing::types::SEGMENT_SIZE;
use rs_alloc::testing::{os, prim};

#[test]
fn segment_aligned_alloc() {
    // The load-bearing requirement: 32 MiB-aligned segment reservations
    // (ptr → segment is a mask, so alignment IS the addressing scheme).
    let b = os::os_alloc_aligned(2 * 1024 * 1024, SEGMENT_SIZE, true, false).unwrap();
    let p = b.base();
    assert_eq!((p as usize) % SEGMENT_SIZE, 0, "segment alignment violated");
    assert!(b.size() >= 2 * 1024 * 1024);
    // Touch first and last byte — the mapping must be real, writable memory.
    // SAFETY: b covers [base, base+size), committed above.
    unsafe {
        p.write(0xAB);
        p.add(b.size() - 1).write(0xCD);
        assert_eq!(p.read(), 0xAB);
    }
    os::os_free(b).unwrap();
}

#[test]
fn fresh_commit_is_zero() {
    let b = os::os_alloc_aligned(1024 * 1024, os::os_page_size(), true, false).unwrap();
    assert!(b.is_zero(), "prim must report fresh mappings zero");
    // SAFETY: committed range of b; read-only walk.
    unsafe {
        for i in (0..b.size()).step_by(4096) {
            assert_eq!(b.base().add(i).read(), 0, "fresh page not zero at +{i}");
        }
    }
    os::os_free(b).unwrap();
}

#[test]
fn reserve_commit_decommit_cycle() {
    // Reserve without commit, commit a page, write, decommit, recommit if the
    // platform demands it, and verify the contents came back zero.
    let ps = os::os_page_size();
    let mut b = os::os_alloc_aligned(16 * ps, ps, false, false).unwrap();
    let p = b.base();
    os::os_commit(&b.span(p, ps).unwrap()).unwrap();
    // SAFETY: p..p+ps lies in our reservation and is committed.
    unsafe {
        p.write(42);
        assert_eq!(p.read(), 42);
    }
    let r = b.range(p, ps).unwrap();
    if os::os_decommit(&r).unwrap() {
        os::os_commit(r.span()).unwrap();
    }
    // Windows: fresh recommit is zero. Linux MADV_DONTNEED: zero on touch.
    // SAFETY: committed again if the platform needed it.
    assert_eq!(unsafe { p.read() }, 0, "decommitted page kept its contents");
    os::os_free(b).unwrap();
}

#[test]
fn purge_reset_keeps_accessible() {
    let ps = os::os_page_size();
    let mut b = os::os_alloc_aligned(4 * ps, ps, true, false).unwrap();
    let p = b.base();
    // SAFETY: committed range of b.
    unsafe { p.write(7) };
    // reset policy: contents undefined afterwards, but the page must not fault.
    os::os_purge(&b.range(p, ps).unwrap(), false).unwrap();
    // SAFETY: a reset page stays committed.
    unsafe {
        let _ = p.read(); // must not crash; value is undefined
        p.write(9); // must be writable again
        assert_eq!(p.read(), 9);
    }
    os::os_free(b).unwrap();
}

#[test]
fn protect_roundtrip() {
    let ps = os::os_page_size();
    let mut b = os::os_alloc_aligned(ps, ps, true, false).unwrap();
    let p = b.base();
    {
        let r = b.range(p, ps).unwrap();
        os::os_protect(&r, true).unwrap();
        os::os_protect(&r, false).unwrap();
    }
    // SAFETY: committed range of b, unprotected again.
    unsafe {
        p.write(1);
        assert_eq!(p.read(), 1);
    }
    os::os_free(b).unwrap();
}

/// A sub-range is checked against its reservation's extent, after the
/// round-up to whole pages that the OS call covers.
#[test]
fn ranges_stay_inside_their_reservation() {
    let ps = os::os_page_size();
    let mut b = os::os_alloc_aligned(4 * ps, ps, false, false).unwrap();
    let p = b.base();
    assert!(b.span(p, 4 * ps).is_some());
    assert!(b.span(p.wrapping_add(3 * ps), ps).is_some());
    // One byte past the end, one page past the end, before the base.
    assert!(b.span(p, 4 * ps + 1).is_none());
    assert!(b.span(p.wrapping_add(4 * ps), ps).is_none());
    assert!(b.span(p.wrapping_sub(ps), ps).is_none());
    // Rounded up: the last page asked for in part is covered in full.
    let s = b.span(p.wrapping_add(3 * ps), 1).unwrap();
    assert_eq!((s.len(), s.extent()), (1, ps));
    assert!(b.span(p.wrapping_add(3 * ps + 1), ps).is_none());
    // Empty and null ranges are refused.
    assert!(b.span(p, 0).is_none());
    assert!(b.range(core::ptr::null_mut(), ps).is_none());
    // SAFETY: null and empty raw parts are refused before any claim is used.
    unsafe {
        assert!(prim::Range::from_raw_parts(core::ptr::null_mut(), ps).is_none());
        assert!(prim::Range::from_raw_parts(p, 0).is_none());
        assert!(prim::Reservation::from_raw_parts(core::ptr::null_mut(), ps).is_none());
    }
    os::os_free(b).unwrap();
}

/// A reservation round-trips through its raw parts, and memory the program
/// hands over is never unmapped by a release.
#[test]
fn raw_parts_and_external_release() {
    let ps = os::os_page_size();
    let b = os::os_alloc_aligned(2 * ps, ps, true, false).unwrap();
    let (p, size) = b.into_raw_parts();
    // SAFETY: the parts of the reservation just given up.
    let ext = unsafe { prim::Reservation::external(p, size) }.unwrap();
    assert_eq!(ext.origin(), prim::Origin::External);
    ext.release().unwrap();
    // Still mapped: the external release did nothing.
    // SAFETY: the mapping is still ours and committed.
    unsafe {
        p.write(5);
        assert_eq!(p.read(), 5);
    }
    // SAFETY: the parts of the one live reservation, not released yet.
    let b = unsafe { prim::Reservation::from_raw_parts(p, size) }.unwrap();
    assert_eq!(b.origin(), prim::Origin::Os);
    os::os_free(b).unwrap();
}

#[test]
fn alignment_invariant_sweep() {
    // Bounded randomized sweep (xorshift, no deps): sizes × alignments, every
    // block aligned + writable. The cargo-fuzz targets extend this.
    let mut state = 0x243F_6A88_85A3_08D3u64; // seed: pi digits, fixed for determinism
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..50 {
        let size = 1 + (rng() as usize % (2 * 1024 * 1024));
        let align_pow = 12 + (rng() as usize % 14); // 4 KiB ..= 32 MiB
        let align = 1usize << align_pow;
        let b = os::os_alloc_aligned(size, align, true, false).unwrap();
        assert_eq!((b.base() as usize) % align, 0, "size={size} align={align}");
        assert_eq!(b.size() % os::os_page_size(), 0);
        assert!(b.size() >= size);
        // SAFETY: committed block; touch both ends.
        unsafe {
            b.base().write(1);
            b.base().add(b.size() - 1).write(2);
        }
        os::os_free(b).unwrap();
    }
}

#[test]
fn thread_ids_differ_and_clock_advances() {
    let main_id = prim::prim_thread_id();
    let other_id = std::thread::spawn(prim::prim_thread_id).join().unwrap();
    assert_ne!(main_id, 0);
    assert_ne!(main_id, other_id, "thread ids must differ across threads");

    let t0 = prim::prim_clock_now();
    std::thread::sleep(std::time::Duration::from_millis(10));
    let t1 = prim::prim_clock_now();
    assert!(t1 > t0, "monotonic clock did not advance");
    assert!(
        t1 - t0 >= 1_000_000,
        "10ms sleep advanced < 1ms — wrong clock scale?"
    );
}

static DTOR_RAN: AtomicBool = AtomicBool::new(false);
static DTOR_VALUE: AtomicUsize = AtomicUsize::new(0);

#[cfg(windows)]
unsafe extern "system" fn tls_dtor(v: *const c_void) {
    DTOR_VALUE.store(v as usize, Ordering::SeqCst);
    DTOR_RAN.store(true, Ordering::SeqCst);
}

#[cfg(not(windows))]
unsafe extern "C" fn tls_dtor(v: *mut c_void) {
    DTOR_VALUE.store(v as usize, Ordering::SeqCst);
    DTOR_RAN.store(true, Ordering::SeqCst);
}

#[test]
fn tls_dtor_runs_at_thread_exit() {
    // `mi_thread_done` hangs off this exact mechanism.
    // SAFETY: `tls_dtor` only records the value it is called with.
    let slot = unsafe { prim::TlsSlot::new(Some(tls_dtor)) }.expect("out of TLS slots");
    std::thread::spawn(move || {
        slot.set(0x1234 as *mut c_void);
        assert_eq!(slot.get() as usize, 0x1234);
    })
    .join()
    .unwrap();
    assert!(
        DTOR_RAN.load(Ordering::SeqCst),
        "TLS destructor did not fire at thread exit"
    );
    assert_eq!(
        DTOR_VALUE.load(Ordering::SeqCst),
        0x1234,
        "dtor got the wrong value"
    );
}

#[test]
fn numa_reports_at_least_one_node() {
    assert!(prim::prim_numa_node_count() >= 1);
}
