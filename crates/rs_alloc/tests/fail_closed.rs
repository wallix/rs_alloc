//! Fail-closed assertions on the public allocation surface: hostile sizes,
//! alignments, offsets, ids and pointers are refused, never wrapped, panicked
//! on or written through. Some duplicate cases of `alloc_core.rs` /
//! `double_free.rs` / `corruption.rs` on purpose: if someone deletes the
//! original, this pack still fails.

use rs_alloc::testing::alloc::{calloc, malloc, mallocn, recalloc};
use rs_alloc::testing::alloc_aligned::{calloc_aligned, malloc_aligned, malloc_aligned_at};
use rs_alloc::testing::free::free;
use rs_alloc::testing::init;
use rs_alloc::testing::page_queue;
use rs_alloc::testing::types::is_aligned_to;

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
/// reservation (`malloc(usize::MAX)`) is null, not `header + size` overflow
/// in the huge segment's size.
#[test]
fn huge_nonwrapping_size_returns_null() {
    let r = std::panic::catch_unwind(|| malloc(usize::MAX));
    assert!(r.is_ok(), "malloc(usize::MAX) panicked");
    assert!(r.unwrap().is_null());
    let c = std::panic::catch_unwind(|| calloc(usize::MAX, 1));
    assert!(c.is_ok(), "calloc(usize::MAX, 1) panicked");
    assert!(c.unwrap().is_null());
}

/// `good_size(usize::MAX)` must not panic (debug `page_align_up`
/// add) and must not wrap to 0 in release.
#[test]
fn good_size_huge_does_not_shrink() {
    let r = std::panic::catch_unwind(|| rs_alloc::testing::page_queue::good_size(usize::MAX));
    assert!(r.is_ok(), "good_size(usize::MAX) panicked in page_align_up");
    let g = r.unwrap();
    assert_eq!(g, usize::MAX, "good_size(usize::MAX) shrank");
}

/// Align 0 on a *warm* heap (free list non-empty) is still null, not a
/// debug `align - 1` overflow. A cold-heap probe short-circuits on a null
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

/// A huge aligned-at offset is not a debug overflow panic and
/// not a pointer outside the block. As upstream, the address
/// at `offset` is aligned modulo the address space.
#[test]
fn aligned_at_huge_offset_stays_in_the_block() {
    let p = malloc_aligned_at(16, 8, usize::MAX);
    assert!(!p.is_null());
    assert_eq!(p.addr().wrapping_add(usize::MAX) % 8, 0);
    // SAFETY: `p` is a live block of at least 16 bytes, freed once.
    unsafe {
        assert!(rs_alloc::testing::free::usable_size(p) >= 16);
        p.write_bytes(0x5A, 16);
        free(p);
    }
}

/// `is_aligned_to` is total — a non-power-of-two align is `false`,
/// never a `div` on a runtime divisor and never "aligned to 3".
#[test]
fn is_aligned_to_is_total() {
    assert!(
        !is_aligned_to(4, 3),
        "4 is not aligned to 3; a mask would lie"
    );
    assert!(!is_aligned_to(6, 3));
    assert!(!is_aligned_to(8, 0));
    assert!(is_aligned_to(8, 8));
    assert!(is_aligned_to(16, 8));
    assert!(!is_aligned_to(17, 8));
}

/// Arena reserve of an unsatisfiable size is Err, not
/// `chunks * SEGMENT_SIZE` overflow.
#[test]
fn arena_reserve_huge_is_err() {
    let r = std::panic::catch_unwind(|| {
        rs_alloc::testing::arena::reserve_os_memory_ex(usize::MAX, true, false, true)
    });
    assert!(r.is_ok(), "reserve_os_memory_ex(usize::MAX) panicked");
    assert!(r.unwrap().is_err(), "huge arena reserve succeeded");
}

/// Adopting a null / overflowing OS range is Err, not a fake arena
/// covering the address space.
#[test]
fn manage_os_memory_null_is_err() {
    assert!(
        // SAFETY: outside the contract on purpose, to check that a null
        // range is refused before it is read.
        unsafe {
            rs_alloc::testing::arena::manage_os_memory_ex(
                core::ptr::null_mut(),
                usize::MAX,
                true,
                false,
                false,
                -1,
                false,
            )
        }
        .is_err()
    );
    assert!(
        // SAFETY: as above, an overflowing range.
        unsafe {
            rs_alloc::testing::arena::manage_os_memory_ex(
                core::ptr::with_exposed_provenance_mut(usize::MAX - 8),
                64,
                true,
                false,
                false,
                -1,
                false,
            )
        }
        .is_err()
    );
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
        rs_alloc::testing::free::free(a);
        rs_alloc::testing::free::free(b);
    }
}

/// Inverted `get_clamp` bounds are swapped, not `i64::clamp`'s assert.
#[test]
fn option_get_clamp_inverted_is_total() {
    let r = std::panic::catch_unwind(|| rs_alloc::testing::options::option_get_clamp(0, 10, 1));
    assert!(r.is_ok(), "get_clamp(min>max) panicked");
    let c = r.unwrap();
    assert!((1..=10).contains(&c), "inverted clamp produced {c}");
}

/// KiB-scaled `get_size` must not wrap `v * 1024`.
#[test]
fn option_get_size_huge_does_not_wrap() {
    let old = rs_alloc::testing::options::option_get(23);
    rs_alloc::testing::options::option_set(23, i64::MAX);
    let r = std::panic::catch_unwind(|| rs_alloc::testing::options::option_get_size(23));
    rs_alloc::testing::options::option_set(23, old);
    assert!(r.is_ok(), "get_size(MAX KiB) panicked");
    assert!(r.unwrap() >= 1024, "get_size wrapped to a small byte count");
}

/// `perc = usize::MAX` is a bool, not `capacity * perc` overflow.
#[test]
fn page_is_under_utilized_huge_perc_is_bool() {
    let p = malloc(64);
    assert!(!p.is_null());
    // SAFETY: `hb` is this thread's live heap box and `p` its live block,
    // held for the call.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let hb = rs_alloc::testing::init::heap_get_default();
        let b = rs_alloc::testing::alloc::LiveBlock::from_raw(p);
        (*(*hb).heap_ptr()).page_is_under_utilized(b.as_ref(), usize::MAX)
    }));

    // SAFETY: `p` is live and ours; freed once.
    unsafe { free(p) };
    assert!(r.is_ok(), "page_is_under_utilized(MAX perc) panicked");
}

/// A lying subprocess id is a no-op, not an assert.
#[test]
fn subproc_add_oob_is_noop() {
    let r = std::panic::catch_unwind(|| {
        rs_alloc::testing::init::subproc_add_current_thread(usize::MAX)
    });
    assert!(r.is_ok(), "subproc_add_current_thread(MAX) panicked");
}

/// An arena allocation of 0 bytes is None, not a pointer with no bits
/// claimed.
#[test]
fn arena_alloc_zero_is_none() {
    let bytes = rs_alloc::testing::types::SEGMENT_SIZE.saturating_mul(2);
    let Ok(id) = rs_alloc::testing::arena::reserve_os_memory_ex(bytes, true, false, true) else {
        return;
    };
    assert!(
        rs_alloc::testing::arena::arena_alloc(
            rs_alloc::testing::types::SEGMENT_SIZE,
            true,
            false,
            id
        )
        .is_some()
    );
    assert!(rs_alloc::testing::arena::arena_alloc(0, true, false, id).is_none());
}

/// A deferred-free hook that allocates must not recurse until the stack
/// dies.
#[test]
fn deferred_free_hook_that_mallocs_is_contained() {
    unsafe extern "C" fn hook(_force: bool, _hb: u64, _arg: *mut core::ffi::c_void) {
        let q = malloc(32);
        if !q.is_null() {
            // SAFETY: `q` was just allocated here; freed once.
            unsafe { free(q) };
        }
    }
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe {
        rs_alloc::testing::options::register_deferred_free(Some(hook), core::ptr::null_mut())
    };
    let r = std::panic::catch_unwind(|| malloc(2 * 1024 * 1024));
    // SAFETY: no function is registered.
    unsafe { rs_alloc::testing::options::register_deferred_free(None, core::ptr::null_mut()) };
    assert!(r.is_ok(), "malloc with deferred-free hook panicked");
    if let Ok(p) = r
        && !p.is_null()
    {
        // SAFETY: `p` is the block `malloc` returned above; freed once.
        unsafe { free(p) };
    }
}

/// An error hook that calls `error` again must not overflow the stack.
#[test]
fn error_hook_reentry_is_contained() {
    unsafe extern "C" fn hook(err: i32, _arg: *mut core::ffi::c_void) {
        rs_alloc::testing::options::error_message(err, "again\n");
    }
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe { rs_alloc::testing::options::register_error(Some(hook), core::ptr::null_mut()) };
    rs_alloc::testing::options::error_message(12, "probe\n");
    // SAFETY: no function is registered.
    unsafe { rs_alloc::testing::options::register_error(None, core::ptr::null_mut()) };
}

/// An output hook that calls `out_fmt` again must not overflow the stack.
#[test]
fn output_hook_reentry_is_contained() {
    unsafe extern "C" fn hook(_msg: *const i8, _arg: *mut core::ffi::c_void) {
        rs_alloc::testing::options::out_fmt("nested");
    }
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe { rs_alloc::testing::options::register_output(Some(hook), core::ptr::null_mut()) };
    rs_alloc::testing::options::out_fmt("hi");
    // SAFETY: no function is registered.
    unsafe { rs_alloc::testing::options::register_output(None, core::ptr::null_mut()) };
}

/// An arena free of 0 or `usize::MAX` bytes changes nothing and
/// is no bitmap OOB.
#[test]
fn arena_free_zero_and_huge_change_nothing() {
    use rs_alloc::testing::arena::Claim;
    let block = rs_alloc::testing::types::SEGMENT_SIZE;
    let Ok(id) =
        rs_alloc::testing::arena::reserve_os_memory_ex(block.saturating_mul(2), true, false, true)
    else {
        return;
    };
    let Some(c) = rs_alloc::testing::arena::arena_alloc(block, true, false, id) else {
        return;
    };
    let (p, _, memid) = c.into_raw_parts();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: neither matches the claim, and a refused claim touches
        // nothing.
        unsafe {
            assert!(Claim::from_raw_parts(p, 0, memid).is_none());
            assert!(Claim::from_raw_parts(p, usize::MAX, memid).is_none());
        }
    }));
    assert!(r.is_ok(), "arena::Claim::from_raw_parts(0 / MAX) panicked");
    // The block is still in use: the arena has one left, not two.
    assert!(
        rs_alloc::testing::arena::arena_alloc(block.saturating_mul(2), true, false, id).is_none()
    );
    // SAFETY: the block claimed above, taken back once.
    unsafe { Claim::from_raw_parts(p, block, memid) }
        .expect("the claim")
        .release(block);
    assert!(
        rs_alloc::testing::arena::arena_alloc(block.saturating_mul(2), true, false, id).is_some()
    );
}

/// A free of a block that is free already is not a successful free:
/// the block does not become available twice.
#[test]
fn arena_double_free_is_refused() {
    use rs_alloc::testing::arena::Claim;
    let block = rs_alloc::testing::types::SEGMENT_SIZE;
    let Ok(id) =
        rs_alloc::testing::arena::reserve_os_memory_ex(block.saturating_mul(2), true, false, true)
    else {
        return;
    };
    let Some(c) = rs_alloc::testing::arena::arena_alloc(block, true, false, id) else {
        return;
    };
    let (p, _, memid) = c.into_raw_parts();
    // SAFETY: the block claimed above; the second take-back is refused
    // before it touches anything.
    unsafe {
        Claim::from_raw_parts(p, block, memid)
            .expect("the claim")
            .release(block);
        assert!(Claim::from_raw_parts(p, block, memid).is_none());
    }
    assert!(
        rs_alloc::testing::arena::arena_alloc(block.saturating_mul(2), true, false, id).is_some()
    );
    assert!(rs_alloc::testing::arena::arena_alloc(block, true, false, id).is_none());
}

/// `os::os_alloc_aligned` with a non-power-of-two align is `Err`, not
/// `assert!`.
#[test]
fn os_alloc_aligned_bad_align_is_err() {
    for align in [0usize, 3, 12] {
        let r = std::panic::catch_unwind(|| {
            rs_alloc::testing::os::os_alloc_aligned(4096, align, true, false)
        });
        assert!(r.is_ok(), "os::os_alloc_aligned(align={align}) panicked");
        assert!(
            r.unwrap().is_err(),
            "os::os_alloc_aligned(align={align}) succeeded"
        );
    }
}

/// `os::os_alloc_aligned(usize::MAX, page)` is Err, not
/// `size + alignment` overflow in the prim aligned-reserve dance.
#[test]
fn os_alloc_aligned_max_is_err() {
    let ps = rs_alloc::testing::os::os_page_size();
    let r = std::panic::catch_unwind(|| {
        rs_alloc::testing::os::os_alloc_aligned(usize::MAX, ps, true, false)
    });
    assert!(r.is_ok(), "os::os_alloc_aligned(MAX, page) panicked");
    assert!(
        r.unwrap().is_err(),
        "os::os_alloc_aligned(MAX, page) succeeded"
    );
    let r = std::panic::catch_unwind(|| {
        rs_alloc::testing::os::os_alloc_aligned(
            usize::MAX,
            rs_alloc::testing::types::SEGMENT_SIZE,
            true,
            false,
        )
    });
    assert!(r.is_ok(), "os::os_alloc_aligned(MAX, SEGMENT) panicked");
    assert!(
        r.unwrap().is_err(),
        "os::os_alloc_aligned(MAX, SEGMENT) succeeded"
    );
}

/// `arena_area` past the table is null, not `ARENAS[id]` OOB.
#[test]
fn arena_area_past_max_is_null() {
    let (p, sz) =
        rs_alloc::testing::arena::arena_area(rs_alloc::testing::arena::MAX_ARENAS as i32 + 1);
    assert!(p.is_null());
    assert_eq!(sz, 0);
    let (p, sz) = rs_alloc::testing::arena::arena_area(i32::MAX);
    assert!(p.is_null());
    assert_eq!(sz, 0);
    let (p, sz) = rs_alloc::testing::arena::arena_area(-1);
    assert!(p.is_null());
    assert_eq!(sz, 0);
}

/// With guarded sampling on, `malloc(MAX)` is null, not
/// `payload + page` overflow. Restores rate 0 so later
/// tests in this binary are not all guarded.
#[test]
fn guarded_malloc_max_is_null() {
    let hb = init::heap_get_default();
    // SAFETY: `hb` is this thread's live heap box; the setters take the owner.
    unsafe {
        (*(*hb).heap_ptr()).guarded_set_size_bound(0, usize::MAX);
        (*(*hb).heap_ptr()).guarded_set_sample_rate(1, 1);
    }
    let r = std::panic::catch_unwind(|| malloc(usize::MAX));
    // SAFETY: as above.
    unsafe {
        (*(*hb).heap_ptr()).guarded_set_sample_rate(0, 0);
    }
    assert!(r.is_ok(), "guarded malloc(MAX) panicked");
    assert!(
        r.unwrap().is_null(),
        "guarded malloc(MAX) wrapped to a pointer"
    );
}

/// Public `bin_size` of a garbage index is 0, not `bin + 3`
/// overflow.
#[test]
fn bin_size_garbage_index_is_total() {
    let r = std::panic::catch_unwind(|| page_queue::bin_size(usize::MAX));
    assert!(r.is_ok(), "bin_size(MAX) panicked");
    assert_eq!(r.unwrap(), 0);
    assert_eq!(page_queue::bin_size(0), 0);
}

/// `dedicated_segments(MAX)` is unrepresentable (`usize::MAX`),
/// not `SLICE + size` overflow, and not 0 (which already means "shares").
#[test]
fn dedicated_segments_max_is_unrepresentable() {
    use rs_alloc::testing::prim::fixed::{dedicated_segments, shape_of};
    let r = std::panic::catch_unwind(|| dedicated_segments(usize::MAX));
    assert!(r.is_ok(), "dedicated_segments(MAX) panicked");
    let n = r.unwrap();
    assert_ne!(n, 0, "dedicated_segments(MAX) = 0 would lie as 'shares'");
    assert_eq!(n, usize::MAX);
    assert_eq!(dedicated_segments(0), 0);
    assert_eq!(
        dedicated_segments(rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX),
        0
    );
    let r = std::panic::catch_unwind(|| shape_of(usize::MAX));
    assert!(r.is_ok(), "shape_of(MAX) panicked");
    assert_eq!(r.unwrap().dedicated_segments, n);
}

/// `region_for(MAX)` is 0, not `segments * SEGMENT_SIZE`
/// overflow.
#[test]
fn region_for_max_is_zero() {
    use rs_alloc::testing::prim::fixed::{region_for, region_for_allocs};
    let r = std::panic::catch_unwind(|| region_for(usize::MAX));
    assert!(r.is_ok(), "region_for(MAX) panicked");
    assert_eq!(r.unwrap(), 0);
    assert_eq!(region_for(0), rs_alloc::testing::types::SEGMENT_SIZE);
    let r = std::panic::catch_unwind(|| region_for_allocs(usize::MAX, 1));
    assert!(r.is_ok(), "region_for_allocs(MAX, 1) panicked");
    assert_eq!(r.unwrap(), 0);
}

/// `prim::Reservation::reserve` garbage align is Err, not `align_up`
/// debug_assert. It refuses before any syscall, so nothing
/// is mapped or leaked.
#[test]
fn prim_alloc_bad_align_is_err() {
    let r = std::panic::catch_unwind(|| {
        rs_alloc::testing::prim::Reservation::reserve(64, 0, true, false)
    });
    assert!(r.is_ok(), "reserve(align=0) panicked");
    assert!(r.unwrap().is_err());
    let r = std::panic::catch_unwind(|| {
        rs_alloc::testing::prim::Reservation::reserve(64, 3, true, false)
    });
    assert!(r.is_ok(), "reserve(align=3) panicked");
    assert!(r.unwrap().is_err());
}

/// `realloc_aligned_at` with a huge offset does not overflow:
/// the block moves to one aligned at that offset modulo
/// the address space, and keeps its content.
#[test]
fn realloc_huge_offset_moves_and_keeps_content() {
    use rs_alloc::testing::alloc_aligned::realloc_aligned_at;
    use rs_alloc::testing::free::usable_size;
    let p = malloc(64);
    assert!(!p.is_null());
    // SAFETY: `p` is a live 64-byte block of ours; the realloc consumes it
    // and returns a live block, freed once at the end.
    unsafe {
        p.write(0x42);
        let u = usable_size(p);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            realloc_aligned_at(
                rs_alloc::testing::alloc::LiveBlock::from_raw(p),
                u,
                8,
                usize::MAX,
            )
        }));
        assert!(r.is_ok(), "realloc_aligned_at MAX offset panicked");
        let np = r.unwrap();
        assert!(!np.is_null());
        assert_eq!(np.addr().wrapping_add(usize::MAX) % 8, 0);
        assert_eq!(np.read(), 0x42);
        free(np);
    }
}

/// `rezalloc_aligned_at` with a huge offset does not overflow,
/// as the realloc twin above.
#[test]
fn rezalloc_huge_offset_moves_and_stays_zero() {
    use rs_alloc::testing::alloc::zalloc;
    use rs_alloc::testing::alloc_aligned::rezalloc_aligned_at;
    use rs_alloc::testing::free::usable_size;
    let p = zalloc(64);
    assert!(!p.is_null());
    // SAFETY: as the realloc twin above.
    unsafe {
        let u = usable_size(p);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rezalloc_aligned_at(
                rs_alloc::testing::alloc::LiveBlock::from_raw(p),
                u,
                8,
                usize::MAX,
            )
        }));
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
    let ps = rs_alloc::testing::os::os_page_size();
    // A null range cannot be built, so no commit of one reaches the OS (on
    // Windows it would be an untracked mapping).
    // SAFETY: null raw parts, refused before any claim is relied on.
    let r = std::panic::catch_unwind(|| unsafe {
        rs_alloc::testing::prim::Range::from_raw_parts(core::ptr::null_mut(), ps).is_none()
    });
    assert!(r.is_ok(), "Range::from_raw_parts(null) panicked");
    assert!(r.unwrap(), "a null range was built");
}

/// `malloc_small(MAX)` is null, not a debug_assert.
#[test]
fn malloc_small_max_is_null() {
    let r = std::panic::catch_unwind(|| rs_alloc::testing::alloc::malloc_small(usize::MAX));
    assert!(r.is_ok(), "malloc_small(MAX) panicked");
    assert!(r.unwrap().is_null());
    let r = std::panic::catch_unwind(|| rs_alloc::testing::alloc::zalloc_small(usize::MAX));
    assert!(r.is_ok(), "zalloc_small(MAX) panicked");
    assert!(r.unwrap().is_null());
}

/// `manage_os_memory_ex(0x8, 2*SEGMENT)` is Err.
#[test]
fn manage_os_memory_garbage_base_is_err() {
    // SAFETY: outside the contract on purpose: an unmapped range is refused
    // before it is read.
    let r = unsafe {
        rs_alloc::testing::arena::manage_os_memory_ex(
            8usize as *mut u8,
            rs_alloc::testing::types::SEGMENT_SIZE.saturating_mul(2),
            true,
            false,
            false,
            -1,
            false,
        )
    };
    assert!(r.is_err());
}

/// An arena's unused blocks are not caller memory: the range is the
/// allocator's although it holds no segment. Under Miri the mock reserves
/// low addresses, and `0x8 + 2*SEGMENT` falls in the default arena.
#[test]
fn manage_os_memory_arena_window_is_err() {
    let seg = rs_alloc::testing::types::SEGMENT_SIZE;
    let id = rs_alloc::testing::arena::reserve_os_memory_ex(2 * seg, true, false, true)
        .expect("reserve an exclusive arena");
    let (start, size) = rs_alloc::testing::arena::arena_area(id);
    assert!(size >= seg);
    // SAFETY: outside the contract on purpose: a range inside an arena is
    // refused before it is read.
    let r = unsafe {
        rs_alloc::testing::arena::manage_os_memory_ex(start, seg, true, false, false, -1, false)
    };
    assert!(r.is_err());
    // Nor a range that only starts before the arena.
    // SAFETY: as above.
    let r = unsafe {
        rs_alloc::testing::arena::manage_os_memory_ex(
            start.wrapping_sub(seg),
            2 * seg,
            true,
            false,
            false,
            -1,
            false,
        )
    };
    assert!(r.is_err());
}

/// An unmapped start is not an arena.
///
/// On i686 the start is 1 GiB, between the brk heap and the top-down mmap
/// area. A high address such as 0xF000_0000 can lie inside the allocator's
/// own 128 MiB arena, where an "unmapped" range would be mapped.
#[test]
fn manage_os_memory_unmapped_is_err() {
    let unmapped = if cfg!(target_pointer_width = "64") {
        1usize << 40
    } else {
        0x4000_0000
    };
    let len = rs_alloc::testing::types::SEGMENT_SIZE.saturating_mul(2) + 8;
    assert!(
        !rs_alloc::testing::prim::range_is_reserved(unmapped as *const u8, len),
        "test premise: {unmapped:#x} is mapped"
    );
    // SAFETY: outside the contract on purpose: an unmapped range is refused
    // before it is read.
    let r = unsafe {
        rs_alloc::testing::arena::manage_os_memory_ex(
            unmapped as *mut u8,
            rs_alloc::testing::types::SEGMENT_SIZE.saturating_mul(2),
            true,
            false,
            false,
            -1,
            false,
        )
    };
    assert!(r.is_err());
    // SAFETY: as above.
    let r = unsafe {
        rs_alloc::testing::arena::manage_os_memory_ex(
            (unmapped + 8) as *mut u8,
            rs_alloc::testing::types::SEGMENT_SIZE.saturating_mul(2),
            true,
            false,
            false,
            -1,
            false,
        )
    };
    assert!(r.is_err());
}

/// A live segment window is not caller memory.
#[test]
fn manage_os_memory_live_window_is_err() {
    let p = malloc(16);
    assert!(!p.is_null());
    let seg = rs_alloc::testing::segment::ptr_segment(p);
    // SAFETY: outside the contract on purpose: a range holding a live
    // segment is refused before it is read.
    let r = unsafe {
        rs_alloc::testing::arena::manage_os_memory_ex(
            seg.cast(),
            rs_alloc::testing::types::SEGMENT_SIZE,
            true,
            false,
            false,
            -1,
            false,
        )
    };
    assert!(r.is_err());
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
    let b = rs_alloc::testing::os::os_alloc_aligned(
        rs_alloc::testing::types::SEGMENT_SIZE.saturating_mul(2),
        rs_alloc::testing::types::SEGMENT_SIZE,
        true,
        false,
    )
    .expect("os block");
    let (p, size) = b.into_raw_parts();
    // SAFETY: this test's reservation, handed over for the rest of the
    // process.
    let id = unsafe {
        rs_alloc::testing::arena::manage_os_memory_ex(p, size, true, false, false, -1, false)
    }
    .expect("manage real block");
    let (base, sz) = rs_alloc::testing::arena::arena_area(id);
    assert_eq!(base, p);
    assert!(sz >= rs_alloc::testing::types::SEGMENT_SIZE);
}
