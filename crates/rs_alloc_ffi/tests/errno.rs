//! Heap-relative overflow and aligned allocation failures set `errno`.
//! `mi_posix_memalign` returns the error code, and leaves `errno` alone for
//! the arguments it refuses itself.
#![cfg(all(target_os = "linux", not(miri)))]

use core::ffi::c_void;

use rs_alloc::capi::prim::{EINVAL, ENOMEM, errno, set_errno};
use rs_alloc_ffi::{
    mi_free, mi_heap_calloc, mi_heap_main, mi_heap_malloc_aligned, mi_heap_reallocn,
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
    let h = mi_heap_main();
    let big = usize::MAX / 2;
    // SAFETY: the main heap; refused calls allocate nothing.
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
    let h = mi_heap_main();
    for align in [0, 3, 48] {
        // SAFETY: the main heap; a refused call allocates nothing.
        let r = errno_of(|| unsafe { mi_heap_malloc_aligned(h, 100, align) });
        assert_eq!(r, (true, EINVAL), "{align}");
    }
}

/// `mi_pvalloc` refuses a size that rounds past the address space.
#[test]
fn pvalloc_of_an_unsatisfiable_size_is_enomem() {
    assert_eq!(errno_of(|| mi_pvalloc(usize::MAX - 10)), (true, ENOMEM));
}

#[test]
fn posix_memalign_returns_the_error() {
    let mut p: *mut c_void = core::ptr::null_mut();
    set_errno(1234);
    // SAFETY: `p` is valid out-storage.
    let r = unsafe { mi_posix_memalign(&raw mut p, 48, 100) };
    assert_eq!((r, errno()), (EINVAL, 1234));
    for (align, size, want) in [(64, usize::MAX - 10, ENOMEM), (64, 100, 0)] {
        // SAFETY: `p` is valid out-storage.
        let r = unsafe { mi_posix_memalign(&raw mut p, align, size) };
        assert_eq!(r, want, "{align} {size}");
    }
    // SAFETY: the successful call's block.
    unsafe { mi_free(p) };
}
