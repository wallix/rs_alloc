//! Heap-relative overflow and aligned allocation failures set `errno`.
//! `mi_posix_memalign` returns the error code and preserves the sentinel
//! value in the cases below.
#![cfg(all(target_os = "linux", not(miri)))]

use core::ffi::c_void;

use rs_alloc::capi::prim::{EINVAL, ENOMEM, errno, set_errno};
use rs_alloc_ffi::{
    mi_free, mi_heap_calloc, mi_heap_get_default, mi_heap_malloc_aligned, mi_heap_reallocn,
    mi_posix_memalign, mi_pvalloc,
};

/// Clear `errno`, call `f`, and return its null status and resulting `errno`.
fn errno_of(f: impl FnOnce() -> *mut c_void) -> (bool, i32) {
    set_errno(0);
    let p = f();
    (p.is_null(), errno())
}

#[test]
fn heap_overflow_is_enomem() {
    let h = mi_heap_get_default();
    let big = usize::MAX / 2;
    // SAFETY: the default heap; refused calls allocate nothing.
    unsafe {
        assert_eq!(errno_of(|| mi_heap_calloc(h, big, 4)), (true, ENOMEM));
        let p = mi_heap_calloc(h, 4, 4);
        assert!(!p.is_null());
        assert_eq!(errno_of(|| mi_heap_reallocn(h, p, big, 4)), (true, ENOMEM));
        mi_free(p);
    }
}

#[test]
fn heap_bad_alignment_is_einval() {
    let h = mi_heap_get_default();
    for align in [0, 3, 48] {
        // SAFETY: the default heap; a refused call allocates nothing.
        let r = errno_of(|| unsafe { mi_heap_malloc_aligned(h, 100, align) });
        assert_eq!(r, (true, EINVAL), "{align}");
    }
}

/// The aligned entries refuse a size above `MI_MAX_ALLOC_SIZE` up front.
#[test]
fn pvalloc_of_an_unsatisfiable_size_is_einval() {
    assert_eq!(errno_of(|| mi_pvalloc(usize::MAX - 10)), (true, EINVAL));
}

#[test]
fn posix_memalign_leaves_errno_alone() {
    let mut p: *mut c_void = core::ptr::null_mut();
    for (align, size, want) in [
        (64, usize::MAX - 10, ENOMEM),
        (48, 100, EINVAL),
        (64, 100, 0),
    ] {
        set_errno(1234);
        // SAFETY: `p` is valid out-storage.
        let r = unsafe { mi_posix_memalign(&raw mut p, align, size) };
        assert_eq!((r, errno()), (want, 1234), "{align} {size}");
    }
    // SAFETY: the successful call's block.
    unsafe { mi_free(p) };
}
