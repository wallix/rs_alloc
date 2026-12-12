//! Ports of mimalloc test/test-api.c cases against the v3.7.2
//! `mi_*` ABI, one `#[test]` per upstream case (same name, `-` as `_`).
//!
//! The verbatim C file runs in `rs_alloc-upstream-tests`; these add what it
//! cannot check: its `assert`s vanish under NDEBUG, and several of its
//! predicates also accept NULL (`(uintptr_t)NULL % align == 0`). Here every
//! allocation that upstream serves must be non-null.
#![cfg(all(target_os = "linux", target_pointer_width = "64", not(miri)))]

use core::ffi::c_void;

use rs_alloc::capi::prim::{EINVAL, ENOMEM, errno, set_errno};
use rs_alloc_ffi::{
    mi_calloc, mi_free, mi_heap_contains, mi_heap_delete, mi_heap_destroy, mi_heap_malloc,
    mi_heap_malloc_aligned, mi_heap_new, mi_malloc, mi_malloc_aligned, mi_malloc_aligned_at,
    mi_memalign, mi_posix_memalign, mi_realloc, mi_reallocarray, mi_realpath, mi_rezalloc_aligned,
    mi_ufree, mi_umalloc, mi_urealloc, mi_usable_size, mi_zalloc_aligned,
};

/// Upstream `MI_BLOCK_ALIGNMENT_MAX` on 64-bit.
const BLOCK_ALIGNMENT_MAX: usize = 16 << 20;
/// Upstream v3's `MI_PAGE_MAX_OVERALLOC_ALIGN` (`MI_ARENA_SLICE_SIZE`).
const PAGE_MAX_OVERALLOC_ALIGN: usize = 64 << 10;
/// Upstream `MI_SMALL_SIZE_MAX` on 64-bit.
const SMALL_SIZE_MAX: usize = 128 * 8;
const MAX_ALIGN_SIZE: usize = 16;
const MIB: usize = 1 << 20;

fn aligned(p: *const c_void, align: usize) -> bool {
    !p.is_null() && p.addr().is_multiple_of(align)
}

/// Zero-check `n` bytes at `p`.
///
/// # Safety
/// `p` readable for `n` bytes.
unsafe fn is_zero(p: *const c_void, n: usize) -> bool {
    // SAFETY: caller contract.
    unsafe { core::slice::from_raw_parts(p.cast::<u8>(), n) }
        .iter()
        .all(|&b| b == 0)
}

#[test]
fn malloc_zero() {
    let p = mi_malloc(0);
    assert!(!p.is_null());
    // SAFETY: our block.
    unsafe { mi_free(p) };
}

#[test]
fn malloc_nomem1() {
    set_errno(0);
    assert!(mi_malloc(isize::MAX as usize + 1).is_null());
    assert_eq!(errno(), ENOMEM);
}

#[test]
fn calloc_overflow() {
    set_errno(0);
    assert!(mi_calloc(mi_calloc as *const () as usize, usize::MAX / 1000).is_null());
    assert_eq!(errno(), ENOMEM);
}

#[test]
fn malloc_large() {
    let p = mi_malloc(67_108_872);
    assert!(!p.is_null());
    // SAFETY: our block, 64 MiB + 8 bytes.
    unsafe {
        p.cast::<u8>().write(1);
        p.cast::<u8>().add(67_108_871).write(1);
        mi_free(p);
    }
}

#[test]
fn calloc0() {
    let p = mi_calloc(0, 1000);
    assert!(!p.is_null());
    // SAFETY: our block.
    unsafe {
        assert!(mi_usable_size(p) <= 16);
        mi_free(p);
    }
}

/// v3's case: an interior pointer stays in place (no interior pointer
/// check in release); a guarded block may move. Under `secure` the checked
/// lookup refuses it (`EFAULT`), which a debug build aborts on.
#[cfg(not(all(feature = "secure", debug_assertions)))]
#[test]
fn mi_urealloc_invalid() {
    let p = mi_malloc(64);
    let (mut pre, mut post) = (0, 0);
    // SAFETY: an interior pointer; a block that moved freed `p`.
    unsafe {
        let p3 = p.cast::<u8>().add(3).cast();
        let q = mi_urealloc(p3, 58, &mut pre, &mut post);
        let moved = !q.is_null() && q != p3;
        mi_free(if moved { q } else { p });
        assert!(cfg!(feature = "guarded") || !moved);
    }
}

/// Call `mi_posix_memalign` with a sentinel out-value.
fn posix_memalign(align: usize, size: usize) -> (i32, *mut c_void, *mut c_void) {
    let mut slot = 0u8;
    let sentinel: *mut c_void = (&raw mut slot).cast();
    let mut p = sentinel;
    // SAFETY: `p` is a valid out-pointer.
    let err = unsafe { mi_posix_memalign(&mut p, align, size) };
    (err, p, sentinel)
}

#[test]
fn posix_memalign1() {
    let (err, p, _) = posix_memalign(8, 32);
    assert_eq!(err, 0);
    assert!(aligned(p, 8));
    // SAFETY: our block.
    unsafe { mi_free(p) };
}

#[test]
fn posix_memalign_no_align() {
    let (err, p, sentinel) = posix_memalign(3, 32);
    assert_eq!((err, p), (EINVAL, sentinel));
}

#[test]
fn posix_memalign_zero() {
    let (err, p, sentinel) = posix_memalign(8, 0);
    assert_eq!(err, 0);
    assert!(!p.is_null() && p != sentinel);
    // SAFETY: our block.
    unsafe { mi_free(p) };
}

#[test]
fn posix_memalign_nopow2() {
    let (err, p, sentinel) = posix_memalign(24, 32);
    assert_eq!((err, p), (EINVAL, sentinel));
}

#[test]
fn posix_memalign_nomem() {
    let (err, p, sentinel) = posix_memalign(8, usize::MAX);
    assert_eq!((err, p), (ENOMEM, sentinel));
}

#[test]
fn malloc_aligned5() {
    let p = mi_malloc_aligned(4097, 4096);
    assert!(aligned(p, 4096));
    // SAFETY: our block.
    unsafe {
        let usable = mi_usable_size(p);
        assert!((4097..16000).contains(&usable), "usable {usable}");
        mi_free(p);
    }
}

#[test]
fn malloc_aligned7() {
    let p = mi_malloc_aligned(1024, BLOCK_ALIGNMENT_MAX);
    let ok = aligned(p, BLOCK_ALIGNMENT_MAX);
    // SAFETY: our block or null.
    unsafe { mi_free(p) };
    assert!(ok, "mi_malloc_aligned(1024, 16 MiB) = {p:?}");
}

/// v3's case: multiples of `MI_PAGE_MAX_OVERALLOC_ALIGN`.
#[test]
fn malloc_aligned8() {
    for i in 0..5 {
        let align = (1 << i) * PAGE_MAX_OVERALLOC_ALIGN;
        let p = mi_malloc_aligned(1024, align);
        let ok = aligned(p, align);
        // SAFETY: our block or null.
        unsafe { mi_free(p) };
        assert!(ok, "mi_malloc_aligned(1024, {align}) = {p:?}");
    }
}

/// test-api's `malloc-aligned9`, for alignments `1 << 0 .. 1 << max_shift`.
fn malloc_aligned9_upto(max_shift: u32) {
    let sizes = [
        8,
        512,
        MIB,
        BLOCK_ALIGNMENT_MAX,
        BLOCK_ALIGNMENT_MAX + 1,
        2 * BLOCK_ALIGNMENT_MAX,
        8 * BLOCK_ALIGNMENT_MAX,
        0,
    ];
    for shift in 0..max_shift {
        let align = 1usize << shift;
        let ps = sizes.map(|s| mi_zalloc_aligned(s, align));
        let bad = sizes
            .iter()
            .zip(&ps)
            .find(|&(&s, &p)| {
                // SAFETY: a non-null result has `s` zeroed bytes.
                !aligned(p, align) || unsafe { !is_zero(p, s.min(4096)) }
            })
            .map(|(&s, _)| s);
        for p in ps {
            // SAFETY: our blocks or null.
            unsafe { mi_free(p) };
        }
        assert_eq!(bad, None, "mi_zalloc_aligned(size, {align}) failed");
    }
}

#[test]
fn malloc_aligned9() {
    malloc_aligned9_upto(28);
}

#[test]
fn malloc_aligned10() {
    // All eleven live together, freed in reverse.
    let ps: [_; 11] = core::array::from_fn(|j| {
        let align = 1usize << j;
        let p = mi_malloc_aligned(43 + align, align);
        assert!(aligned(p, align), "align {align}");
        p
    });
    for p in ps.into_iter().rev() {
        // SAFETY: our blocks.
        unsafe { mi_free(p) };
    }
}

#[test]
fn malloc_aligned11() {
    let heap = mi_heap_new();
    // SAFETY: a fresh heap.
    unsafe {
        let p = mi_heap_malloc_aligned(heap, 33_554_426, 8);
        assert!(!p.is_null());
        assert!(mi_heap_contains(heap, p));
        mi_heap_destroy(heap);
    }
}

#[test]
fn mimalloc_aligned13() {
    for size in 1..=SMALL_SIZE_MAX * 2 {
        let mut align = 1;
        while align <= size {
            let ps: [_; 10] = core::array::from_fn(|_| mi_malloc_aligned(size, align));
            let ok = ps.iter().all(|&p| aligned(p, align));
            for p in ps {
                // SAFETY: our blocks or null.
                unsafe { mi_free(p) };
            }
            assert!(ok, "mi_malloc_aligned({size}, {align})");
            align *= 2;
        }
    }
}

#[test]
fn malloc_aligned_at2() {
    let p = mi_malloc_aligned_at(50, 32, 8);
    assert!(!p.is_null() && (p.addr() + 8).is_multiple_of(32));
    // SAFETY: our block.
    unsafe { mi_free(p) };
}

#[test]
fn memalign1() {
    for _ in 0..8 {
        let p = mi_memalign(16, 8);
        assert!(aligned(p, 16));
        // SAFETY: our block.
        unsafe { mi_free(p) };
    }
}

#[test]
fn rezalloc_aligned_small1() {
    let n = SMALL_SIZE_MAX / 2;
    let p = mi_zalloc_aligned(n, MAX_ALIGN_SIZE * 2);
    assert!(aligned(p, MAX_ALIGN_SIZE * 2));
    // SAFETY: our block, then the resized one.
    unsafe {
        assert!(is_zero(p, n));
        let q = mi_rezalloc_aligned(p, 3 * n, MAX_ALIGN_SIZE * 2);
        assert!(aligned(q, MAX_ALIGN_SIZE * 2));
        assert!(is_zero(q, 3 * n));
        mi_free(q);
    }
}

/// Upstream issue #763; its `assert`s are live here.
#[test]
fn rezalloc_aligned_zeros() {
    let (align, n) = (1024, 6 * 1024);
    let p = mi_zalloc_aligned(n, align);
    assert!(aligned(p, align));
    // SAFETY: our block and its resized successors, each of the stated size.
    unsafe {
        assert!(is_zero(p, n));
        core::ptr::write_bytes(p.cast::<u8>(), 123, n / 2);
        let p = mi_rezalloc_aligned(p, n / 2, align);
        assert!(aligned(p, align));
        let prefix = |p: *mut c_void| {
            core::slice::from_raw_parts(p.cast::<u8>(), n / 2)
                .iter()
                .all(|&b| b == 123)
        };
        assert!(prefix(p));
        let p = mi_rezalloc_aligned(p, n, align);
        assert!(aligned(p, align));
        assert!(prefix(p));
        assert!(is_zero(p.cast::<u8>().add(n / 2).cast(), n / 2));
        mi_free(p);
    }
}

#[test]
fn realloc_null() {
    // SAFETY: null is a valid `realloc` input.
    let p = unsafe { mi_realloc(core::ptr::null_mut(), 4) };
    assert!(!p.is_null());
    // SAFETY: our block.
    unsafe { mi_free(p) };
}

#[test]
fn realloc_null_sizezero() {
    // SAFETY: null is a valid `realloc` input.
    let p = unsafe { mi_realloc(core::ptr::null_mut(), 0) };
    assert!(!p.is_null());
    // SAFETY: our block.
    unsafe { mi_free(p) };
}

#[test]
fn realloc_sizezero() {
    let p = mi_malloc(4);
    // SAFETY: our block; `realloc` consumes it.
    unsafe {
        let q = mi_realloc(p, 0);
        assert!(!q.is_null());
        mi_free(q);
    }
}

#[test]
fn reallocarray_null_sizezero() {
    set_errno(0);
    // SAFETY: null is a valid `reallocarray` input.
    let p = unsafe { mi_reallocarray(core::ptr::null_mut(), 0, 16) };
    assert!(!p.is_null());
    assert_eq!(errno(), 0);
    // SAFETY: our block.
    unsafe { mi_free(p) };
}

/// Upstream's checks are `assert`s, erased under NDEBUG; live here.
#[test]
fn umalloc1() {
    let mut size = 1;
    while size <= 32 * MIB {
        let mut bsize = 0;
        // SAFETY: valid out-pointers; `p` is ours throughout.
        unsafe {
            let p = mi_umalloc(size, &mut bsize);
            assert!(!p.is_null());
            assert!(bsize >= size, "umalloc({size}) bsize {bsize}");
            let (mut pre, mut post) = (0, 0);
            let p = mi_urealloc(p, size + 1024, &mut pre, &mut post);
            assert!(!p.is_null());
            assert_eq!(pre, bsize, "size {size}");
            assert!(post >= size + 1024, "size {size} post {post}");
            let mut fsize = 0;
            mi_ufree(p, &mut fsize);
            assert_eq!(fsize, post, "size {size}");
        }
        size *= 2;
    }
}

#[test]
fn heap_delete() {
    let heap = mi_heap_new();
    // SAFETY: a fresh heap; `heap_delete` moves its blocks to the main heap,
    // so they stay valid.
    unsafe {
        let p1 = mi_heap_malloc(heap, 4).cast::<i32>();
        let p2 = mi_heap_malloc(heap, 4).cast::<i32>();
        assert!(!p1.is_null() && !p2.is_null());
        mi_heap_delete(heap);
        p1.write(42);
        mi_free(p1.cast());
        mi_free(p2.cast());
    }
}

#[test]
fn zero_aligned_first() {
    // A fresh thread: the test harness allocates with the system allocator,
    // so these are the thread's first rs_alloc calls.
    std::thread::spawn(|| {
        let p = mi_malloc_aligned(0, 16);
        assert!(aligned(p, 16));
        // SAFETY: our block.
        unsafe { mi_free(p) };
        let p = mi_zalloc_aligned(0, 32);
        assert!(aligned(p, 32));
        // SAFETY: our block.
        unsafe { mi_free(p) };
    })
    .join()
    .unwrap();
}

#[test]
fn realpath() {
    // SAFETY: a NUL-terminated path; null asks for an allocated result.
    unsafe {
        let s = mi_realpath(c".".as_ptr(), core::ptr::null_mut());
        assert!(!s.is_null());
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(
            core::ffi::CStr::from_ptr(s).to_bytes(),
            cwd.as_os_str().as_encoded_bytes()
        );
        mi_free(s.cast());
    }
}
