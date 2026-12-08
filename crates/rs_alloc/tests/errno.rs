//! Check `errno` after count overflow, invalid alignment, and requests too
//! large to map. The successful calls below leave a cleared `errno` at zero.
#![cfg(all(target_os = "linux", not(miri)))]

use libc::{EINVAL, ENOMEM};
use rs_alloc::alloc;

/// Clear `errno`, call `f`, and return its null status and resulting `errno`.
fn errno_of(f: impl FnOnce() -> *mut u8) -> (bool, i32) {
    // SAFETY: `__errno_location` returns this thread's errno slot.
    unsafe { *libc::__errno_location() = 0 };
    let p = f();
    // SAFETY: as above.
    let e = unsafe { *libc::__errno_location() };
    (p.is_null(), e)
}

#[test]
fn count_times_size_overflow_is_enomem() {
    let big = usize::MAX / 2;
    assert_eq!(errno_of(|| alloc::calloc(big, 4)), (true, ENOMEM));
    assert_eq!(errno_of(|| alloc::mallocn(big, 4)), (true, ENOMEM));
    assert_eq!(
        errno_of(|| alloc::calloc_aligned(big, 4, 64)),
        (true, ENOMEM)
    );
    let p = alloc::malloc(16);
    // SAFETY: `p` is live; a refused reallocation leaves it live.
    let r = errno_of(|| unsafe { alloc::reallocn(p, big, 4) });
    assert_eq!(r, (true, ENOMEM));
    // SAFETY: still ours.
    unsafe { alloc::free(p) };
}

#[test]
fn bad_alignment_is_einval() {
    for align in [0, 3, 48, 100] {
        assert_eq!(
            errno_of(|| alloc::malloc_aligned_c(align, 100)),
            (true, EINVAL),
            "{align}"
        );
        assert_eq!(
            errno_of(|| alloc::malloc_aligned(100, align)),
            (true, EINVAL),
            "{align}"
        );
        // The zeroing entry reaches the heap without `malloc_aligned`'s
        // slow path.
        assert_eq!(
            errno_of(|| alloc::zalloc_aligned(100, align)),
            (true, EINVAL),
            "{align}"
        );
    }
}

#[test]
fn unsatisfiable_size_is_enomem() {
    assert_eq!(errno_of(|| alloc::malloc(usize::MAX)), (true, ENOMEM));
    assert_eq!(errno_of(|| alloc::calloc(1, usize::MAX)), (true, ENOMEM));
    let page = rs_alloc::os::page_size();
    // `valloc`.
    assert_eq!(
        errno_of(|| alloc::malloc_aligned(usize::MAX - 10, page)),
        (true, ENOMEM)
    );
    // `pvalloc`: the size rounded up to whole pages first.
    assert_eq!(
        errno_of(|| alloc::malloc_aligned(rs_alloc::os::page_align_up(usize::MAX - 10), page)),
        (true, ENOMEM)
    );
    assert_eq!(
        errno_of(|| alloc::zalloc_aligned(usize::MAX - 10, page)),
        (true, ENOMEM)
    );
    // A valid power-of-two alignment can still exceed the heap's limit.
    assert_eq!(
        errno_of(|| alloc::malloc_aligned_c(1 << 40, 100)),
        (true, ENOMEM)
    );
}

#[test]
fn success_leaves_errno_alone() {
    let mut p = core::ptr::null_mut();
    assert_eq!(
        errno_of(|| {
            p = alloc::calloc(4, 4);
            p
        }),
        (false, 0)
    );
    let mut q = core::ptr::null_mut();
    assert_eq!(
        errno_of(|| {
            q = alloc::malloc_aligned(100, 4096);
            q
        }),
        (false, 0)
    );
    // `reallocarray`.
    assert_eq!(
        errno_of(|| {
            // SAFETY: `p` is a live block from `calloc`.
            p = unsafe { alloc::reallocn(p, 100, 8) };
            p
        }),
        (false, 0)
    );
    // SAFETY: live blocks from the calls above.
    unsafe {
        alloc::free(p);
        alloc::free(q);
    }
}
