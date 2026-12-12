//! Fail-closed assertions on the public allocation surface: hostile sizes,
//! alignments, offsets, ids and pointers are refused, never wrapped, panicked
//! on or written through. Some duplicate cases of the unit tests on purpose:
//! if someone deletes the original, this pack still fails.

use rs_alloc::capi::alloc::LiveBlock;
use rs_alloc::capi::options;
use rs_alloc::tooling::mimalloc::{
    ArenaId, calloc, calloc_aligned, free, malloc, malloc_aligned, malloc_aligned_at, mallocn,
    recalloc, subproc_current, usable_size,
};
use rs_alloc::tooling::{os, prim};

/// What an arena takes, at least.
const ARENA_MIN: usize = rs_alloc::tooling::arena::ARENA_MIN_SIZE;

/// Count×size overflow is null, never a wrapped small allocation.
#[test]
fn calloc_overflow_returns_null() {
    assert!(calloc(usize::MAX / 2, 3).is_null());
    assert!(mallocn(usize::MAX, 2).is_null());
    assert!(recalloc(None, usize::MAX / 2, 3).is_null());
}

/// A non-power-of-two alignment is refused, not silently masked.
#[test]
fn non_power_of_two_align_returns_null() {
    assert!(malloc_aligned(64, 3).is_null());
    assert!(malloc_aligned(64, 0).is_null());
    assert!(malloc_aligned(64, 12).is_null());
}

/// A size that does not wrap `count×size` but cannot be a
/// reservation (`malloc(usize::MAX)`) is null, not a wrapped page size.
#[test]
fn huge_nonwrapping_size_returns_null() {
    let r = std::panic::catch_unwind(|| malloc(usize::MAX));
    assert!(r.is_ok(), "malloc(usize::MAX) panicked");
    assert!(r.unwrap().is_null());
    let c = std::panic::catch_unwind(|| calloc(usize::MAX, 1));
    assert!(c.is_ok(), "calloc(usize::MAX, 1) panicked");
    assert!(c.unwrap().is_null());
}

/// `good_size(usize::MAX)` must not panic and must not wrap to 0.
#[test]
fn good_size_huge_does_not_shrink() {
    let r = std::panic::catch_unwind(|| rs_alloc::tooling::mimalloc::good_size(usize::MAX));
    assert!(r.is_ok(), "good_size(usize::MAX) panicked");
    assert_eq!(r.unwrap(), usize::MAX, "good_size(usize::MAX) shrank");
}

/// Align 0 on a *warm* theap (free list non-empty) is still null, not a
/// debug `align - 1` overflow. A cold-theap probe short-circuits on a null
/// free-list head and never evaluates the mask.
#[test]
fn align_zero_on_warm_heap_returns_null() {
    let p = malloc(64);
    assert!(!p.is_null());
    // SAFETY: `p` is live and ours; freed once, to warm the free list.
    unsafe { free(p) };
    let r = std::panic::catch_unwind(|| malloc_aligned(64, 0));
    assert!(r.is_ok(), "malloc_aligned(64, 0) panicked on a warm heap");
    assert!(r.unwrap().is_null());
    let c = std::panic::catch_unwind(|| calloc_aligned(4, 16, 0));
    assert!(c.is_ok(), "calloc_aligned(..., 0) panicked on a warm heap");
    assert!(c.unwrap().is_null());
}

/// A huge aligned-at offset is not a debug overflow panic and not a pointer
/// outside the block. As upstream, the address at `offset` is aligned
/// modulo the address space.
#[test]
fn aligned_at_huge_offset_stays_in_the_block() {
    let p = malloc_aligned_at(16, 8, usize::MAX);
    assert!(!p.is_null());
    assert_eq!(p.addr().wrapping_add(usize::MAX) % 8, 0);
    // SAFETY: `p` is a live block of at least 16 bytes, freed once.
    unsafe {
        assert!(usable_size(p) >= 16);
        p.write_bytes(0x5A, 16);
        free(p);
    }
}

/// Arena reserve of an unsatisfiable size is Err, not a wrapped size.
#[test]
fn arena_reserve_huge_is_err() {
    let r = std::panic::catch_unwind(|| {
        rs_alloc::capi::arena::reserve_os_memory_ex(usize::MAX, true, false, true)
    });
    assert!(r.is_ok(), "reserve_os_memory_ex(usize::MAX) panicked");
    assert!(r.unwrap().is_err(), "huge arena reserve succeeded");
}

/// `manage_os_memory_ex` of the calling thread's subprocess.
///
/// # Safety
/// As `manage_os_memory_ex`, unless the range is refused.
unsafe fn manage(start: *mut u8, size: usize) -> Result<ArenaId, ()> {
    // SAFETY: the caller's contract.
    unsafe {
        rs_alloc::capi::arena::manage_os_memory_ex(
            subproc_current(),
            start,
            size,
            true,
            false,
            false,
            -1,
            false,
        )
    }
}

/// Adopting a null / overflowing OS range is Err, not a fake arena
/// covering the address space.
#[test]
fn manage_os_memory_null_is_err() {
    // SAFETY: outside the contract on purpose, to check that a null range
    // is refused before it is read.
    assert!(unsafe { manage(core::ptr::null_mut(), usize::MAX) }.is_err());
    // SAFETY: as above, an overflowing range.
    assert!(unsafe { manage(core::ptr::with_exposed_provenance_mut(usize::MAX - 8), 64) }.is_err());
}

/// `malloc(0)` is a unique freeable pointer, not null (C contract this
/// crate documents). Complements overflow-null: zero is valid, wrap is not.
#[test]
fn malloc_zero_is_freeable_and_unique() {
    let a = malloc(0);
    let b = malloc(0);
    assert!(!a.is_null() && !b.is_null());
    assert_ne!(a, b);
    // SAFETY: both live, freed once.
    unsafe {
        free(a);
        free(b);
    }
}

/// Inverted `get_clamp` bounds are swapped, not `i64::clamp`'s assert.
#[test]
fn option_get_clamp_inverted_is_total() {
    let r = std::panic::catch_unwind(|| options::option_get_clamp(0, 10, 1));
    assert!(r.is_ok(), "get_clamp(min>max) panicked");
    let c = r.unwrap();
    assert!((1..=10).contains(&c), "inverted clamp produced {c}");
}

/// KiB-scaled `get_size` must not wrap `v * 1024`.
#[test]
fn option_get_size_huge_does_not_wrap() {
    const ARENA_RESERVE: usize = 23;
    let old = options::option_get(ARENA_RESERVE);
    options::option_set(ARENA_RESERVE, i64::MAX);
    let r = std::panic::catch_unwind(|| options::option_get_size(ARENA_RESERVE));
    options::option_set(ARENA_RESERVE, old);
    assert!(r.is_ok(), "get_size(MAX KiB) panicked");
    assert!(r.unwrap() >= 1024, "get_size wrapped to a small byte count");
}

/// `perc = usize::MAX` is a bool, not `capacity * perc` overflow.
#[test]
fn page_is_under_utilized_huge_perc_is_bool() {
    let p = malloc(64);
    assert!(!p.is_null());
    // SAFETY: `p` is a live block of this thread's page, which only this
    // thread accesses during the call.
    let r = std::panic::catch_unwind(|| unsafe {
        rs_alloc::capi::heap::unsafe_heap_page_is_under_utilized(None, p, usize::MAX)
    });
    // SAFETY: `p` is live and ours; freed once.
    unsafe { free(p) };
    assert!(r.is_ok(), "page_is_under_utilized(MAX perc) panicked");
}

/// A lying subprocess id is refused, not an assert.
#[test]
fn subproc_add_oob_is_refused() {
    let id =
        rs_alloc::capi::subproc::SubprocId::from_ptr(core::ptr::without_provenance(usize::MAX));
    let r = std::panic::catch_unwind(|| rs_alloc::capi::subproc::subproc_add_current_thread(id));
    assert!(r.is_ok(), "subproc_add_current_thread(MAX) panicked");
    assert!(!r.unwrap());
}

/// A deferred-free hook that allocates must not recurse until the stack
/// dies.
#[test]
fn deferred_free_hook_that_mallocs_is_contained() {
    unsafe extern "C" fn hook(_force: bool, _hb: u64, _arg: *mut core::ffi::c_void) {
        let q = malloc(32);
        // SAFETY: `q` was just allocated here, or is null; freed once.
        unsafe { free(q) };
    }
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe { options::register_deferred_free(Some(hook), core::ptr::null_mut()) };
    let r = std::panic::catch_unwind(|| {
        // Through the generic path, which calls the hook.
        let p = malloc(2 * 1024 * 1024);
        rs_alloc::tooling::mimalloc::collect(true);
        p
    });
    // SAFETY: no function is registered.
    unsafe { options::register_deferred_free(None, core::ptr::null_mut()) };
    assert!(r.is_ok(), "malloc with deferred-free hook panicked");
    if let Ok(p) = r {
        // SAFETY: `p` is the block `malloc` returned above, or null; freed
        // once.
        unsafe { free(p) };
    }
}

/// An error hook that calls `error` again must not overflow the stack.
#[test]
fn error_hook_reentry_is_contained() {
    unsafe extern "C" fn hook(err: i32, _arg: *mut core::ffi::c_void) {
        options::error_message(err, "again\n");
    }
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe { options::register_error(Some(hook), core::ptr::null_mut()) };
    options::error_message(12, "probe\n");
    // SAFETY: no function is registered.
    unsafe { options::register_error(None, core::ptr::null_mut()) };
}

/// An output hook that calls `out_fmt` again must not overflow the stack.
#[test]
fn output_hook_reentry_is_contained() {
    unsafe extern "C" fn hook(_msg: *const core::ffi::c_char, _arg: *mut core::ffi::c_void) {
        rs_alloc::tooling::options::out_fmt("nested");
    }
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe { options::register_output(Some(hook), core::ptr::null_mut()) };
    rs_alloc::tooling::options::out_fmt("hi");
    // SAFETY: no function is registered.
    unsafe { options::register_output(None, core::ptr::null_mut()) };
}

/// `os_alloc_aligned` with a non-power-of-two align is `Err`, not
/// `assert!`.
#[test]
fn os_alloc_aligned_bad_align_is_err() {
    for align in [0usize, 3, 12] {
        let r = std::panic::catch_unwind(|| os::os_alloc_aligned(4096, align, true, false));
        assert!(r.is_ok(), "os_alloc_aligned(align={align}) panicked");
        assert!(
            r.unwrap().is_err(),
            "os_alloc_aligned(align={align}) succeeded"
        );
    }
}

/// `os_alloc_aligned(usize::MAX, page)` is Err, not `size + alignment`
/// overflow in the prim aligned-reserve dance.
#[test]
fn os_alloc_aligned_max_is_err() {
    for align in [os::os_page_size(), ARENA_MIN] {
        let r = std::panic::catch_unwind(|| os::os_alloc_aligned(usize::MAX, align, true, false));
        assert!(r.is_ok(), "os_alloc_aligned(MAX, {align}) panicked");
        assert!(
            r.unwrap().is_err(),
            "os_alloc_aligned(MAX, {align}) succeeded"
        );
    }
}

/// `arena_area` of an id that names no arena is `None`, not an
/// out-of-bounds read.
#[test]
fn arena_area_of_a_bogus_id_is_none() {
    for id in [1usize, 0x1000, usize::MAX] {
        let id = ArenaId::from_ptr(core::ptr::without_provenance(id));
        assert!(rs_alloc::capi::arena::arena_area(id).is_none());
    }
    assert!(rs_alloc::capi::arena::arena_area(rs_alloc::capi::arena::ARENA_ID_NONE).is_none());
}

/// With guarded sampling on, `malloc(MAX)` is null, not
/// `payload + page` overflow. Restores rate 0 so later tests of this
/// thread are not all guarded.
#[cfg(feature = "guarded")]
#[test]
fn guarded_malloc_max_is_null() {
    use rs_alloc::tooling::mimalloc::{guarded_set_sample_rate, guarded_set_size_bound};
    guarded_set_size_bound(0, usize::MAX);
    guarded_set_sample_rate(1, 1);
    let r = std::panic::catch_unwind(|| malloc(usize::MAX));
    guarded_set_sample_rate(0, 0);
    assert!(r.is_ok(), "guarded malloc(MAX) panicked");
    assert!(
        r.unwrap().is_null(),
        "guarded malloc(MAX) wrapped to a pointer"
    );
}

/// Public `bin_size` of a garbage index is total, not `bin + 3`
/// overflow.
#[test]
fn bin_size_garbage_index_is_total() {
    use rs_alloc::tooling::page::{BIN_HUGE, bin_size};
    let r = std::panic::catch_unwind(|| bin_size(usize::MAX));
    assert!(r.is_ok(), "bin_size(MAX) panicked");
    assert!(r.unwrap() > bin_size(BIN_HUGE), "bin_size(MAX) is a bin's");
}

/// `prim::Reservation::reserve` garbage align is Err, not `align_up`
/// debug_assert. It refuses before any syscall, so nothing is mapped or
/// leaked.
#[test]
fn prim_alloc_bad_align_is_err() {
    for align in [0, 3] {
        let r = std::panic::catch_unwind(|| prim::Reservation::reserve(64, align, true, false));
        assert!(r.is_ok(), "reserve(align={align}) panicked");
        assert!(r.unwrap().is_err());
    }
}

/// `realloc_aligned_at` with a huge offset does not overflow: the block
/// moves to one aligned at that offset modulo the address space, and keeps
/// its content.
#[test]
fn realloc_huge_offset_moves_and_keeps_content() {
    use rs_alloc::tooling::mimalloc::realloc_aligned_at;
    let p = malloc(64);
    assert!(!p.is_null());
    // SAFETY: `p` is a live 64-byte block of ours; the realloc consumes it
    // and returns a live block, freed once at the end.
    unsafe {
        p.write(0x42);
        let u = usable_size(p);
        let r = std::panic::catch_unwind(|| {
            realloc_aligned_at(LiveBlock::from_raw(p), u, 8, usize::MAX)
        });
        assert!(r.is_ok(), "realloc_aligned_at MAX offset panicked");
        let np = r.unwrap();
        assert!(!np.is_null());
        assert_eq!(np.addr().wrapping_add(usize::MAX) % 8, 0);
        assert_eq!(np.read(), 0x42);
        free(np);
    }
}

/// `rezalloc_aligned_at` with a huge offset does not overflow, as the
/// realloc twin above.
#[test]
fn rezalloc_huge_offset_moves_and_stays_zero() {
    use rs_alloc::tooling::mimalloc::{rezalloc_aligned_at, zalloc};
    let p = zalloc(64);
    assert!(!p.is_null());
    // SAFETY: as the realloc twin above.
    unsafe {
        let u = usable_size(p);
        let r = std::panic::catch_unwind(|| {
            rezalloc_aligned_at(LiveBlock::from_raw(p), u, 8, usize::MAX)
        });
        assert!(r.is_ok(), "rezalloc_aligned_at MAX offset panicked");
        let np = r.unwrap();
        assert!(!np.is_null());
        assert_eq!(np.addr().wrapping_add(usize::MAX) % 8, 0);
        assert!(core::slice::from_raw_parts(np, u).iter().all(|&b| b == 0));
        free(np);
    }
}

/// `prim::commit(null)` is Err, not a fresh OS mapping.
#[test]
fn prim_commit_null_is_err() {
    let ps = os::os_page_size();
    // A null range cannot be built, so no commit of one reaches the OS (on
    // Windows it would be an untracked mapping).
    // SAFETY: null raw parts, refused before any claim is relied on.
    let r = std::panic::catch_unwind(|| unsafe {
        prim::Range::from_raw_parts(core::ptr::null_mut(), ps).is_none()
    });
    assert!(r.is_ok(), "Range::from_raw_parts(null) panicked");
    assert!(r.unwrap(), "a null range was built");
}

/// `malloc_small(MAX)` is null, not a debug_assert.
#[test]
fn malloc_small_max_is_null() {
    use rs_alloc::tooling::mimalloc::{malloc_small, zalloc_small};
    let r = std::panic::catch_unwind(|| malloc_small(usize::MAX));
    assert!(r.is_ok(), "malloc_small(MAX) panicked");
    assert!(r.unwrap().is_null());
    let r = std::panic::catch_unwind(|| zalloc_small(usize::MAX));
    assert!(r.is_ok(), "zalloc_small(MAX) panicked");
    assert!(r.unwrap().is_null());
}

/// `manage_os_memory_ex(0x8, ..)` is Err.
#[test]
fn manage_os_memory_garbage_base_is_err() {
    // SAFETY: outside the contract on purpose: an unmapped range is refused
    // before it is read.
    assert!(unsafe { manage(8usize as *mut u8, 2 * ARENA_MIN) }.is_err());
}

/// An arena's unused slices are not caller memory: the range is the
/// allocator's although it holds no page. Under Miri the mock reserves
/// low addresses, and `0x8 + 2 * ARENA_MIN` falls in the default arena.
#[test]
fn manage_os_memory_arena_window_is_err() {
    let id = rs_alloc::capi::arena::reserve_os_memory_ex(4 * ARENA_MIN, true, false, true)
        .expect("reserve an exclusive arena");
    let (start, size) = rs_alloc::capi::arena::arena_area(id).expect("the arena");
    assert!(size >= 2 * ARENA_MIN);
    // SAFETY: outside the contract on purpose: a range inside an arena, and
    // large enough to be one, is refused before it is read.
    assert!(unsafe { manage(start, 2 * ARENA_MIN) }.is_err());
    // Nor a range that only starts before the arena.
    // SAFETY: as above.
    assert!(unsafe { manage(start.wrapping_sub(size), 2 * size) }.is_err());
}

/// An unmapped start is not an arena.
///
/// On i686 the start is 1 GiB, between the brk heap and the top-down mmap
/// area.
#[test]
fn manage_os_memory_unmapped_is_err() {
    let unmapped = if cfg!(target_pointer_width = "64") {
        1usize << 40
    } else {
        0x4000_0000
    };
    let len = 2 * ARENA_MIN;
    assert!(
        !prim::range_is_reserved(unmapped as *const u8, len + 8),
        "test premise: {unmapped:#x} is mapped"
    );
    // SAFETY: outside the contract on purpose: an unmapped range is refused
    // before it is read.
    assert!(unsafe { manage(unmapped as *mut u8, len) }.is_err());
    // SAFETY: as above.
    assert!(unsafe { manage((unmapped + 8) as *mut u8, len) }.is_err());
}

/// The memory of a live page is not caller memory.
#[test]
fn manage_os_memory_live_page_is_err() {
    let p = malloc(16);
    assert!(!p.is_null());
    let page = rs_alloc::tooling::page_map::safe_ptr_page(p).expect("a page");
    // SAFETY: the page of the live block `p`.
    let start = unsafe { page.as_ref() }.page_start();
    // SAFETY: outside the contract on purpose: a range holding a live page
    // is refused before it is read.
    assert!(unsafe { manage(start, ARENA_MIN) }.is_err());
    // SAFETY: `p` is a live 16-byte block of ours, untouched by the refused
    // adoption; freed once.
    unsafe {
        p.write(0x62);
        assert_eq!(p.read(), 0x62);
        free(p);
    }
}

/// A real OS reservation is still adoptable.
#[test]
fn manage_os_memory_real_block_still_works() {
    let align = rs_alloc::tooling::arena::ARENA_ALIGNMENT;
    let b = os::os_alloc_aligned(2 * ARENA_MIN, align, true, false).expect("os block");
    let (p, size) = b.into_raw_parts();
    // SAFETY: this test's reservation, handed over for the rest of the
    // process.
    let id = unsafe { manage(p, size) }.expect("manage real block");
    let (base, sz) = rs_alloc::capi::arena::arena_area(id).expect("the arena");
    assert!(base.addr() >= p.addr() && base.addr() + sz <= p.addr() + size);
    assert!(sz >= ARENA_MIN);
}
