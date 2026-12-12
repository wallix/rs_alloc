//! Fail-closed assertions on the C ABI: hostile counts, offsets and
//! out-parameters are refused, never overflowed or written through.

use std::panic::{AssertUnwindSafe, catch_unwind};

use rs_alloc_ffi::{
    WChar, mi_arena_area, mi_dupenv_s, mi_free, mi_heap_get_theap, mi_heap_main,
    mi_heap_realloc_aligned_at, mi_heap_rezalloc_aligned_at, mi_heap_strdup, mi_heap_strndup,
    mi_heap_visit_blocks, mi_heap_zalloc, mi_malloc, mi_mbsdup, mi_posix_memalign, mi_process_info,
    mi_reallocarr, mi_realpath, mi_reserve_huge_os_pages, mi_reserve_huge_os_pages_at,
    mi_reserve_huge_os_pages_interleave, mi_strdup, mi_strndup, mi_theap_guarded_set_sample_rate,
    mi_theap_guarded_set_size_bound, mi_umalloc, mi_unsafe_heap_page_is_under_utilized,
    mi_usable_size, mi_wcsdup, mi_wdupenv_s,
};

/// `pages * 1GiB` must not overflow.
#[test]
fn reserve_huge_os_pages_overflow_is_enomem() {
    let r = catch_unwind(|| mi_reserve_huge_os_pages_at(usize::MAX, -1, 0));
    assert!(r.is_ok(), "mi_reserve_huge_os_pages_at(MAX) panicked");
    assert_eq!(r.unwrap(), 12);
    assert_eq!(mi_reserve_huge_os_pages_interleave(usize::MAX, 0, 0), 12);
    // SAFETY: the out-pointer is a live local.
    unsafe {
        let mut reserved = 0x1111_usize;
        assert_eq!(mi_reserve_huge_os_pages(usize::MAX, 0.0, &mut reserved), 12);
        assert_eq!(reserved, 0);
    }
}

/// EINVAL on `dupenv` clears the size and leaves the buffer pointer alone,
/// as upstream.
#[test]
fn dupenv_einval_clears_the_size() {
    // SAFETY: both out-pointers are live locals; the name is null, which the
    // entry must refuse with EINVAL before reading anything.
    unsafe {
        let dangling = core::ptr::NonNull::<core::ffi::c_char>::dangling().as_ptr();
        let mut buf = dangling;
        let mut sz = 99usize;
        assert_eq!(mi_dupenv_s(&mut buf, &mut sz, core::ptr::null()), 22);
        assert_eq!(buf, dangling);
        assert_eq!(sz, 0);
        let wdangling = core::ptr::NonNull::<WChar>::dangling().as_ptr();
        let mut wbuf = wdangling;
        sz = 99;
        assert_eq!(mi_wdupenv_s(&mut wbuf, &mut sz, core::ptr::null()), 22);
        assert_eq!(wbuf, wdangling);
        assert_eq!(sz, 0);
    }
}

/// `mi_realpath` must not write past PATH_MAX.
#[test]
fn realpath_does_not_write_past_path_max() {
    const PATH_MAX: usize = if cfg!(windows) { 260 } else { 4096 };
    let mut buf = vec![0u8; PATH_MAX + 16];
    buf[PATH_MAX..].fill(0xA5);
    // SAFETY: a NUL-terminated path and a buffer of more than PATH_MAX bytes,
    // whose tail is checked afterwards.
    unsafe {
        let _ = mi_realpath(c".".as_ptr(), buf.as_mut_ptr().cast());
    }
    assert!(
        buf[PATH_MAX..].iter().all(|&b| b == 0xA5),
        "realpath wrote past PATH_MAX"
    );
}

/// Heap-relative realloc with a huge offset does not overflow:
/// the block moves to one aligned at that offset modulo
/// the address space. extern "C" cannot unwind, so this must not panic.
#[test]
fn heap_realloc_huge_offset_moves_and_keeps_content() {
    let h = mi_heap_main();
    // SAFETY: `h` is the main heap; the realloc consumes `p` and
    // returns a live block, freed once.
    unsafe {
        let p = mi_malloc(64);
        assert!(!p.is_null());
        p.cast::<u8>().write(0x43);
        let u = mi_usable_size(p);
        let np = mi_heap_realloc_aligned_at(h, p, u, 8, usize::MAX);
        assert!(!np.is_null());
        assert_eq!(np.addr().wrapping_add(usize::MAX) % 8, 0);
        assert_eq!(np.cast::<u8>().read(), 0x43);
        mi_free(np);
    }
}

/// Heap-relative rezalloc with a huge offset does not overflow,
/// as the realloc twin above.
#[test]
fn heap_rezalloc_huge_offset_moves() {
    let h = mi_heap_main();
    // SAFETY: as the realloc twin above.
    unsafe {
        let p = mi_heap_zalloc(h, 64);
        assert!(!p.is_null());
        let u = mi_usable_size(p);
        let np = mi_heap_rezalloc_aligned_at(h, p, u, 8, usize::MAX);
        assert!(!np.is_null());
        assert_eq!(np.addr().wrapping_add(usize::MAX) % 8, 0);
        mi_free(np);
    }
}

/// A null visitor, a null page and the guarded settings of a theap are
/// accepted, not an abort. extern "C" cannot unwind.
#[test]
fn heap_visit_blocks_null_is_total() {
    unsafe extern "C" fn visit_ok(
        _h: *const rs_alloc_ffi::MiHeap,
        _a: *const rs_alloc_ffi::MiHeapArea,
        _b: *mut core::ffi::c_void,
        _n: usize,
        _arg: *mut core::ffi::c_void,
    ) -> bool {
        true
    }
    // SAFETY: the main heap and this thread's theap of it; the visitor is a
    // valid function that touches nothing; a null heap is "any heap" and a
    // null pointer in no page.
    unsafe {
        let h = mi_heap_main();
        assert!(!mi_heap_visit_blocks(h, true, None, core::ptr::null_mut()));
        assert!(mi_heap_visit_blocks(
            h,
            true,
            Some(visit_ok),
            core::ptr::null_mut()
        ));
        assert!(!mi_unsafe_heap_page_is_under_utilized(
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            50
        ));
        let t = mi_heap_get_theap(h);
        assert!(!t.is_null());
        mi_theap_guarded_set_sample_rate(t, 0, 0);
        mi_theap_guarded_set_size_bound(t, 0, 64);
    }
}

/// A null or misaligned out-parameter is refused, not written.
/// extern "C" cannot unwind, so none of these may
/// panic either.
#[test]
fn ffi_out_param_null_or_misaligned_is_refused() {
    // `*mut *mut c_void` / `*mut usize` are 8-aligned on every target we
    // ship; an odd address is misaligned for all of them.
    let odd = 0x1001usize;
    // SAFETY: every out-pointer handed in is null or misaligned, which each
    // entry must refuse before writing; `p` is a block `mi_umalloc` returned,
    // freed once.
    unsafe {
        let r = catch_unwind(|| mi_posix_memalign(core::ptr::null_mut(), 16, 32));
        assert!(r.is_ok() && r.unwrap() == 22);
        let r = catch_unwind(|| mi_posix_memalign(odd as *mut _, 16, 32));
        assert!(r.is_ok() && r.unwrap() == 22);
        let r = catch_unwind(|| mi_reallocarr(core::ptr::null_mut(), 1, 8));
        assert!(r.is_ok() && r.unwrap() == 22);
        let r = catch_unwind(|| mi_reallocarr(odd as *mut _, 1, 8));
        assert!(r.is_ok() && r.unwrap() == 22);
        let r = catch_unwind(|| mi_umalloc(16, odd as *mut _));
        assert!(r.is_ok());
        let p = r.unwrap();
        assert!(!p.is_null());
        mi_free(p);
        let r = catch_unwind(|| mi_arena_area(core::ptr::null_mut(), odd as *mut _));
        assert!(r.is_ok());
        let r = catch_unwind(|| {
            mi_process_info(
                odd as *mut _,
                core::ptr::null_mut(),
                odd as *mut _,
                core::ptr::null_mut(),
                odd as *mut _,
                core::ptr::null_mut(),
                odd as *mut _,
                core::ptr::null_mut(),
            )
        });
        assert!(r.is_ok());
        let r = catch_unwind(|| mi_reserve_huge_os_pages(usize::MAX, 0.0, odd as *mut _));
        assert!(r.is_ok() && r.unwrap() == 12);
    }
}
/// A null C-string / path input is null / EINVAL, not a read through
/// null. extern "C" cannot unwind.
#[test]
fn ffi_cstr_null_is_refused() {
    let h = mi_heap_main();
    // SAFETY: every string / path handed in is null or misaligned, which each
    // entry must refuse before reading; `h` is this thread's live heap; the
    // dupenv out-pointers are live locals.
    unsafe {
        let r = catch_unwind(|| mi_strdup(core::ptr::null()));
        assert!(r.is_ok() && r.unwrap().is_null());
        let r = catch_unwind(|| mi_strndup(core::ptr::null(), 16));
        assert!(r.is_ok() && r.unwrap().is_null());
        let r = catch_unwind(|| mi_wcsdup(core::ptr::null()));
        assert!(r.is_ok() && r.unwrap().is_null());
        let r = catch_unwind(|| mi_mbsdup(core::ptr::null()));
        assert!(r.is_ok() && r.unwrap().is_null());
        let r = catch_unwind(AssertUnwindSafe(|| mi_heap_strdup(h, core::ptr::null())));
        assert!(r.is_ok() && r.unwrap().is_null());
        let r = catch_unwind(AssertUnwindSafe(|| {
            mi_heap_strndup(h, core::ptr::null(), 16)
        }));
        assert!(r.is_ok() && r.unwrap().is_null());
        let r = catch_unwind(|| mi_realpath(core::ptr::null(), core::ptr::null_mut()));
        assert!(r.is_ok() && r.unwrap().is_null());
        let mut buf = core::ptr::null_mut();
        let mut size = 0usize;
        let r = catch_unwind(AssertUnwindSafe(|| {
            mi_dupenv_s(&mut buf, &mut size, core::ptr::null())
        }));
        assert!(r.is_ok() && r.unwrap() == 22);
        let mut wbuf = core::ptr::null_mut();
        let r = catch_unwind(AssertUnwindSafe(|| {
            mi_wdupenv_s(&mut wbuf, &mut size, core::ptr::null())
        }));
        assert!(r.is_ok() && r.unwrap() == 22);
        // A misaligned wide string is not readable input either.
        let r = catch_unwind(|| mi_wcsdup(0x1001usize as *const _));
        assert!(r.is_ok() && r.unwrap().is_null());
    }
}
