use super::*;
use crate::alloc::{free, malloc, malloc_aligned, realloc, usable_size, zalloc};
use crate::page_map::ptr_page;
use crate::theap::{heap_theap, theap_default, thread_init};

/// Serializes the tests, so that no other test's guard page reuses an
/// address one checks is unprotected; under Miri, arenas of the smallest
/// size (the mock maps them for real).
fn setup() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(miri)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let kib = (crate::arena::ARENA_MIN_SIZE / 1024) as i64;
            crate::options::option_set(23, kib); // arena_reserve
        });
    }
    guard
}

/// This thread's theap, sampling every allocation of the generic path
/// (each test runs on a thread of its own, so with a theap of its own).
fn guard_all() -> &'static Theap {
    let theap = thread_init().expect("theap");
    theap_guarded_set_size_bound(theap, 0, usize::MAX);
    // Through 0, so that no countdown is left of an earlier rate.
    theap_guarded_set_sample_rate(theap, 0, 0);
    theap_guarded_set_sample_rate(theap, 1, 1);
    theap
}

/// The page of a live allocation.
fn page_of(p: *mut u8) -> &'static Page {
    // SAFETY: `p` is a live allocation of the v3 core.
    unsafe { ptr_page(p).expect("page").as_ref() }
}

/// `p` is a guarded object: its block is tagged and it ends at an OS page
/// boundary.
fn is_guarded(p: *mut u8) -> bool {
    let page = page_of(p);
    // SAFETY: a live allocation, in its block.
    page.has_interior_pointers() && unsafe { block_ptr_is_guarded(page.ptr_unalign(p), p) }
}

/// Whether the OS page at `addr` is inaccessible (`/proc/self/maps`);
/// `None` off Linux and under Miri (the protection is then not checked).
fn protected(addr: usize) -> Option<bool> {
    if !cfg!(all(target_os = "linux", not(miri))) || !GUARDED {
        return None;
    }
    let maps = std::fs::read_to_string("/proc/self/maps").expect("/proc/self/maps");
    for line in maps.lines() {
        let mut f = line.split_whitespace();
        let (Some(range), Some(perms)) = (f.next(), f.next()) else {
            continue;
        };
        let Some((lo, hi)) = range.split_once('-') else {
            continue;
        };
        let lo = usize::from_str_radix(lo, 16).expect("maps");
        let hi = usize::from_str_radix(hi, 16).expect("maps");
        if (lo..hi).contains(&addr) {
            return Some(perms.starts_with("---"));
        }
    }
    panic!("{addr:#x} is not mapped");
}

fn assert_protected(addr: usize, want: bool) {
    if let Some(got) = protected(addr) {
        assert_eq!(got, want, "{addr:#x}");
    }
}

/// A sampled object ends right in front of a protected OS page, at the
/// `MAX_ALIGN_SIZE` multiple its padded size rounds up to; its free lifts
/// the protection.
#[test]
fn a_sampled_block_ends_at_a_guard_page() {
    let _serial = setup();
    let theap = guard_all();
    let ps = crate::os::os_page_size();
    for size in [1, 100, 2000, 5000, 70_000] {
        let guarded = theap.stats().malloc_guarded_count.get().total;
        let p = malloc(size);
        assert!(!p.is_null(), "{size}");
        assert!(is_guarded(p), "{size}");
        assert_eq!(
            theap.stats().malloc_guarded_count.get().total,
            guarded + 1,
            "{size}"
        );
        assert_eq!(p.addr() % MAX_ALIGN_SIZE, 0, "{size}");
        // SAFETY: just allocated.
        let usable = unsafe { usable_size(p) };
        assert_eq!(
            usable,
            align_up(size + PADDING_SIZE, MAX_ALIGN_SIZE),
            "{size}"
        );
        let end = p.addr() + usable;
        assert_eq!(end % ps, 0, "{size}");
        assert_protected(end, true);
        assert_protected(end - 1, false);
        // SAFETY: the usable bytes of the allocation.
        unsafe { ptr::write_bytes(p, 0xa5, usable) };
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
        assert_protected(end, false);
    }
}

/// With a sample rate of 0 no object is guarded.
#[test]
fn a_zero_rate_guards_nothing() {
    let _serial = setup();
    let theap = guard_all();
    theap_guarded_set_sample_rate(theap, 0, 0);
    assert_eq!(theap.sample_rate(), 0);
    let v: Vec<*mut u8> = (0..64).map(|i| malloc(1000 + 100 * i)).collect();
    for &p in &v {
        assert!(!p.is_null());
        assert!(!is_guarded(p));
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
}

/// Only sizes within the bounds are guarded; one is guarded per
/// `rate` requested bytes.
#[test]
fn the_rate_and_bounds_select_the_samples() {
    let _serial = setup();
    let theap = guard_all();
    theap_guarded_set_size_bound(theap, 3000, 4000);
    for size in [100, 2000, 5000] {
        let p = malloc(size);
        assert!(!is_guarded(p), "{size}");
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
    let p = malloc(3500);
    assert!(is_guarded(p));
    // SAFETY: allocated above, freed once.
    unsafe { free(p) };

    // Large sizes take the generic path each time: about one in
    // `rate / size` is guarded.
    theap_guarded_set_size_bound(theap, 0, usize::MAX);
    theap_guarded_set_sample_rate(theap, 64 * 1024, 1);
    let v: Vec<*mut u8> = (0..64).map(|_| malloc(4096)).collect();
    let guarded = v.iter().filter(|&&p| is_guarded(p)).count();
    assert!((2..=8).contains(&guarded), "{guarded}");
    for p in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
}

/// A zeroed guarded object reads zero; `realloc` moves its bytes to a new
/// object and frees it.
#[test]
fn zalloc_and_realloc_of_guarded_objects() {
    let _serial = setup();
    guard_all();
    let p = zalloc(3000);
    assert!(is_guarded(p));
    // SAFETY: 3000 usable bytes.
    assert!((0..3000).all(|i| unsafe { p.add(i).read() } == 0));
    for i in 0..3000 {
        // SAFETY: as above.
        unsafe { p.add(i).write(i as u8) };
    }
    // SAFETY: `p` is live; it is freed by the realloc.
    let q = unsafe { realloc(p, 6000) };
    assert!(is_guarded(q));
    // SAFETY: at least 6000 usable bytes, the first 3000 copied.
    assert!((0..3000).all(|i| unsafe { q.add(i).read() } == i as u8));
    // SAFETY: `q` is live; shrinking a non-small block below the small
    // limit moves it.
    let r = unsafe { realloc(q, 100) };
    assert_ne!(r, q);
    // SAFETY: as above.
    assert!((0..100).all(|i| unsafe { r.add(i).read() } == i as u8));
    // SAFETY: allocated above, freed once.
    unsafe { free(r) };
}

/// An aligned allocation over-allocates a guarded object and aligns in it:
/// aligned, its usable size up to the guard page, and freed with it.
#[test]
fn aligned_allocations_of_guarded_objects() {
    let _serial = setup();
    guard_all();
    let ps = crate::os::os_page_size();
    for align in [32, 256, 4096] {
        let p = malloc_aligned(2000, align);
        assert!(!p.is_null(), "{align}");
        assert_eq!(p.addr() % align, 0, "{align}");
        let page = page_of(p);
        let block = page.ptr_unalign(p);
        // SAFETY: a live allocation in `block`.
        assert!(unsafe { block_ptr_is_guarded(block, p) }, "{align}");
        // SAFETY: just allocated.
        let usable = unsafe { usable_size(p) };
        assert!(usable >= 2000, "{align}");
        let end = p.addr() + usable;
        assert_eq!(end % ps, 0, "{align}");
        assert_protected(end, true);
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
        assert_protected(end, false);
    }
}

/// A guarded object freed by another thread loses its guard page.
#[test]
fn a_remote_free_lifts_the_guard() {
    let _serial = setup();
    guard_all();
    let p = malloc(2000);
    assert!(is_guarded(p));
    // SAFETY: just allocated.
    let end = p.addr() + unsafe { usable_size(p) };
    assert_protected(end, true);
    let addr = p.expose_provenance();
    std::thread::spawn(move || {
        // SAFETY: a live allocation, freed once.
        unsafe { free(ptr::with_exposed_provenance_mut(addr)) };
    })
    .join()
    .expect("free thread");
    assert_protected(end, false);
}

/// Destroying a heap lifts the guard pages of its live guarded objects.
#[test]
fn heap_destroy_lifts_the_guards() {
    let _serial = setup();
    let h = crate::heap::HeapHandle::new().expect("heap");
    let theap = heap_theap(h.heap()).expect("theap");
    theap_guarded_set_size_bound(theap, 0, usize::MAX);
    theap_guarded_set_sample_rate(theap, 0, 0);
    theap_guarded_set_sample_rate(theap, 1, 1);
    let p = h.malloc(2000);
    assert!(is_guarded(p));
    // SAFETY: just allocated.
    let end = p.addr() + unsafe { usable_size(p) };
    assert_protected(end, true);
    // SAFETY: `p` is not used afterwards.
    unsafe { h.destroy() };
    assert_protected(end, false);
}

/// The default theap's rate is the option's (0 by default in the v3
/// core) and the empty theap never samples.
#[test]
fn options_set_the_rate_and_bounds() {
    let _serial = setup();
    let theap = thread_init().expect("theap");
    assert!(!theap_default().is_initialized() || core::ptr::eq(theap_default(), theap));
    let rate = crate::options::option_get(crate::options::GUARDED_SAMPLE_RATE);
    assert_eq!(
        theap.guarded_sample_rate.get(),
        if GUARDED { rate as usize } else { 0 }
    );
    assert!(theap.guarded_size_min.get() <= theap.guarded_size_max.get());
}
