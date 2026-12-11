//! `mi_*`-compatible C ABI. Exported symbols use mimalloc's exact names so we
//! are a drop-in library, plus `rs_alloc_version`. Every export has
//! its differential test — no stub exports that lie to a linker.
//!
//! Note: the *core* crate can build `no_std` — `rs_alloc`'s `std` feature is
//! default-on and turning it off selects the single-heap profile. **This
//! shell always links std** and depends on
//! the core with its default features, because a `no_std` cdylib would need its
//! own `#[panic_handler]`, which then collides with std in every test build.
//! Panic across the C boundary aborts via the release profile.

#![deny(missing_docs)]

use core::ffi::{c_int, c_void};

use rs_alloc::capi::alloc;

use rs_alloc::capi::heap;

use rs_alloc::capi::free;

use rs_alloc::capi::alloc_aligned;
use rs_alloc::capi::prim::ENOMEM;

/// A null or misaligned out-parameter is not caller storage: a write through
/// it is UB, so the call refuses it instead. Shape only —
/// what a well-formed pointer points at is the C caller's, as for `free`.
#[inline]
fn out_mut<T>(p: *mut T) -> *mut T {
    if p.is_null() || p.addr() & (core::mem::align_of::<T>() - 1) != 0 {
        core::ptr::null_mut()
    } else {
        p
    }
}

/// A null / misaligned C string is not readable input.
#[inline]
fn cstr_in<T>(p: *const T) -> *const T {
    out_mut(p.cast_mut()).cast_const()
}

/// mimalloc ABI: `int mi_version(void)` — 20405 = v2.4.5 compatibility.
#[unsafe(no_mangle)]
pub extern "C" fn mi_version() -> c_int {
    rs_alloc::version()
}

/// rs_alloc's own version handle: same value, our name on the door.
#[unsafe(no_mangle)]
pub extern "C" fn rs_alloc_version() -> c_int {
    rs_alloc::version()
}

/// `void* mi_malloc(size_t size)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc(size: usize) -> *mut c_void {
    alloc::malloc(size).cast()
}

/// `void* mi_zalloc(size_t size)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc(size: usize) -> *mut c_void {
    alloc::zalloc(size).cast()
}

/// `void* mi_calloc(size_t count, size_t size)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_calloc(count: usize, size: usize) -> *mut c_void {
    alloc::calloc(count, size).cast()
}

/// `void* mi_mallocn(size_t count, size_t size)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_mallocn(count: usize, size: usize) -> *mut c_void {
    alloc::mallocn(count, size).cast()
}

/// `void* mi_malloc_small(size_t size)` — caller promises size ≤ 1 KiB.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_small(size: usize) -> *mut c_void {
    alloc::malloc_small(size).cast()
}

/// `void* mi_zalloc_small(size_t size)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc_small(size: usize) -> *mut c_void {
    alloc::zalloc_small(size).cast()
}

/// `void* mi_malloc_aligned(size_t size, size_t alignment)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    alloc_aligned::malloc_aligned(size, alignment).cast()
}

/// `void* mi_zalloc_aligned(size_t size, size_t alignment)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    alloc_aligned::zalloc_aligned(size, alignment).cast()
}

/// `void mi_free(void* p)`
///
/// # Safety
/// C contract: `p` is null or a live pointer from this allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free(p: *mut c_void) {
    // SAFETY: forwarded C contract. `free_inline`, as the override's `free`:
    // the export is the body, not a GOT-indirect jump to `free::free`.
    unsafe { free::free_inline(p.cast()) }
}

/// `void mi_free_small(void* p)` (v3-compat alias of free)
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_small(p: *mut c_void) {
    // SAFETY: forwarded C contract.
    unsafe { free::free(p.cast()) }
}

/// `size_t mi_usable_size(const void* p)`
///
/// # Safety
/// C contract: `p` is null or a live pointer from this allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_usable_size(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::usable_size(p.cast()) }
}

/// `size_t mi_good_size(size_t size)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_good_size(size: usize) -> usize {
    rs_alloc::good_size(size)
}

/// `void* mi_realloc(void* p, size_t newsize)`
///
/// # Safety
/// C contract: `p` is null or a live pointer from this allocator; invalidated
/// on move.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::realloc(p.cast(), newsize).cast() }
}

/// `void* mi_reallocn(void* p, size_t count, size_t size)`
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocn(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::reallocn(alloc::LiveBlock::from_raw(p.cast()), count, size).cast() }
}

/// `void* mi_reallocf(void* p, size_t newsize)` — frees `p` on failure.
///
/// # Safety
/// As [`mi_realloc`]; `p` is always consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocf(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::reallocf(alloc::LiveBlock::from_raw(p.cast()), newsize).cast() }
}

/// `void* mi_expand(void* p, size_t newsize)` — in-place only.
///
/// # Safety
/// As [`mi_realloc`], but never moves.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::expand(alloc::LiveBlock::from_raw(p.cast()), newsize).cast() }
}

/// `char* mi_strdup(const char* s)`
///
/// # Safety
/// C contract: `s` is null or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_strdup(s: *const core::ffi::c_char) -> *mut core::ffi::c_char {
    let s = cstr_in(s);
    if s.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: s is NUL-terminated per the C contract.
    let len = unsafe { core::ffi::CStr::from_ptr(s) }.to_bytes().len();
    let p = alloc::malloc(len + 1);
    if !p.is_null() {
        // SAFETY: p has len+1 usable bytes; source is readable for len+1.
        unsafe { core::ptr::copy_nonoverlapping(s.cast::<u8>(), p, len + 1) };
    }
    p.cast()
}

/// `char* mi_strndup(const char* s, size_t n)` — copies at most `n` bytes and
/// NUL-terminates.
///
/// # Safety
/// C contract: `s` is null or readable up to `n` bytes or its NUL, whichever
/// comes first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_strndup(
    s: *const core::ffi::c_char,
    n: usize,
) -> *mut core::ffi::c_char {
    let s = cstr_in(s);
    if s.is_null() {
        return core::ptr::null_mut();
    }
    // Find length ≤ n without reading past the first NUL.
    let mut len = 0usize;
    // SAFETY: reads stay within the C contract's readable range.
    while len < n && unsafe { *s.add(len) } != 0 {
        len += 1;
    }
    let p = alloc::malloc(len + 1);
    if !p.is_null() {
        // SAFETY: p has len+1 usable bytes; s readable for len.
        unsafe {
            core::ptr::copy_nonoverlapping(s.cast::<u8>(), p, len);
            p.add(len).write(0);
        }
    }
    p.cast()
}

/// `bool mi_is_in_heap_region(const void* p)`
#[unsafe(no_mangle)]
pub extern "C" fn mi_is_in_heap_region(p: *const c_void) -> bool {
    alloc::is_in_heap_region(p.cast())
}

/// `void mi_collect(bool force)` — drain cross-thread frees, retire empties.
#[unsafe(no_mangle)]
pub extern "C" fn mi_collect(force: bool) {
    heap::collect(force);
}

/// `void mi_thread_init(void)` — heaps are lazy; ensure this thread has one.
#[unsafe(no_mangle)]
pub extern "C" fn mi_thread_init() {
    let _ = rs_alloc::capi::init::heap_get_default();
}

/// `void mi_thread_done(void)` — end the calling thread's use of the
/// allocator early (also runs automatically at thread exit via the TLS
/// destructor). Without a heap it does nothing.
#[unsafe(no_mangle)]
pub extern "C" fn mi_thread_done() {
    // SAFETY: the C contract of `mi_thread_done`: the caller uses no
    // `mi_heap_t*` of the thread afterwards; the entry keeps no handle.
    unsafe { rs_alloc::capi::init::thread_done() };
}

/// `void mi_process_init(void)` — initialise the process and the calling
/// thread's heap. The first allocation does it on its own.
#[unsafe(no_mangle)]
pub extern "C" fn mi_process_init() {
    rs_alloc::capi::init::process_init();
}

/// `void mi_process_done(void)` — collect, and print the statistics under
/// `show_stats` or `verbose`; under `destroy_on_exit`, release every heap
/// of the calling thread and the arenas. Runs at exit on its own.
#[unsafe(no_mangle)]
pub extern "C" fn mi_process_done() {
    // SAFETY: the C caller's word, as upstream's: under `destroy_on_exit`
    // the process is ending and no block is used afterwards.
    unsafe { rs_alloc::capi::init::process_done() };
}

/// `void mi_thread_set_in_threadpool(void)` — hint accepted, no effect.
#[unsafe(no_mangle)]
pub extern "C" fn mi_thread_set_in_threadpool() {}

// ---------------------------------------------------------------------------
// Aligned family
// ---------------------------------------------------------------------------

/// `mi_malloc_aligned_at(size, alignment, offset)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_aligned_at(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    alloc_aligned::malloc_aligned_at(size, alignment, offset).cast()
}

/// `mi_zalloc_aligned_at`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc_aligned_at(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    alloc_aligned::zalloc_aligned_at(size, alignment, offset).cast()
}

/// `mi_calloc_aligned`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_calloc_aligned(count: usize, size: usize, alignment: usize) -> *mut c_void {
    alloc_aligned::calloc_aligned(count, size, alignment).cast()
}

/// `mi_calloc_aligned_at`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_calloc_aligned_at(
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    alloc_aligned::calloc_aligned_at(count, size, alignment, offset).cast()
}

/// `mi_realloc_aligned`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_realloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::realloc_aligned(alloc::LiveBlock::from_raw(p.cast()), newsize, alignment)
            .cast()
    }
}

/// `mi_realloc_aligned_at`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_realloc_aligned_at(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::realloc_aligned_at(
            alloc::LiveBlock::from_raw(p.cast()),
            newsize,
            alignment,
            offset,
        )
        .cast()
    }
}

// ---------------------------------------------------------------------------
// Zero-preserving reallocation
// ---------------------------------------------------------------------------

/// `mi_rezalloc` — grown space reads zero (zalloc-lineage blocks only).
///
/// # Safety
/// As [`mi_realloc`] + the zero-lineage contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::rezalloc(alloc::LiveBlock::from_raw(p.cast()), newsize).cast() }
}

/// `mi_recalloc`.
///
/// # Safety
/// As [`mi_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc(p: *mut c_void, newcount: usize, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::recalloc(alloc::LiveBlock::from_raw(p.cast()), newcount, size).cast() }
}

/// `mi_rezalloc_aligned`.
///
/// # Safety
/// As [`mi_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::rezalloc_aligned(alloc::LiveBlock::from_raw(p.cast()), newsize, alignment)
            .cast()
    }
}

/// `mi_rezalloc_aligned_at`.
///
/// # Safety
/// As [`mi_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned_at(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::rezalloc_aligned_at(
            alloc::LiveBlock::from_raw(p.cast()),
            newsize,
            alignment,
            offset,
        )
        .cast()
    }
}

/// `mi_recalloc_aligned`.
///
/// # Safety
/// As [`mi_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::recalloc_aligned(
            alloc::LiveBlock::from_raw(p.cast()),
            newcount,
            size,
            alignment,
        )
        .cast()
    }
}

/// `mi_recalloc_aligned_at`.
///
/// # Safety
/// As [`mi_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned_at(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::recalloc_aligned_at(
            alloc::LiveBlock::from_raw(p.cast()),
            newcount,
            size,
            alignment,
            offset,
        )
        .cast()
    }
}

// ---------------------------------------------------------------------------
// `u*` block-size-returning variants (upstream v2.4.x)
// ---------------------------------------------------------------------------

unsafe fn store_bs(out: *mut usize, p: *mut u8) {
    let out = out_mut(out);
    if !out.is_null() {
        // SAFETY: out is plausible caller storage; p null → 0.
        // A first-page lie is refused by `out_mut`, not written through.
        unsafe { out.write(free::block_size(p)) };
    }
}

/// `mi_umalloc(size, *block_size)`.
///
/// # Safety
/// `block_size` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_umalloc(size: usize, block_size: *mut usize) -> *mut c_void {
    let p = alloc::malloc(size);
    // SAFETY: forwarded C contract.
    unsafe { store_bs(block_size, p) };
    p.cast()
}

/// `mi_ucalloc(count, size, *block_size)`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_ucalloc(
    count: usize,
    size: usize,
    block_size: *mut usize,
) -> *mut c_void {
    let p = alloc::calloc(count, size);
    // SAFETY: forwarded C contract.
    unsafe { store_bs(block_size, p) };
    p.cast()
}

/// `mi_urealloc(p, newsize, *pre, *post)`.
///
/// # Safety
/// As [`mi_realloc`] + valid/null out-pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_urealloc(
    p: *mut c_void,
    newsize: usize,
    block_size_pre: *mut usize,
    block_size_post: *mut usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract throughout.
    unsafe {
        let block_size_pre = out_mut(block_size_pre);
        if !block_size_pre.is_null() {
            block_size_pre.write(free::block_size(p.cast()));
        }
        let np = alloc::realloc(p.cast(), newsize);
        store_bs(block_size_post, np);
        np.cast()
    }
}

/// `mi_ufree(p, *block_size)`.
///
/// # Safety
/// As [`mi_free`] + valid/null out-pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_ufree(p: *mut c_void, block_size: *mut usize) {
    // SAFETY: forwarded C contract; the size is read before the free.
    unsafe {
        let block_size = out_mut(block_size);
        if !block_size.is_null() {
            block_size.write(free::block_size(p.cast()));
        }
        free::free(p.cast());
    }
}

/// `mi_umalloc_aligned`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_umalloc_aligned(
    size: usize,
    alignment: usize,
    block_size: *mut usize,
) -> *mut c_void {
    let p = alloc_aligned::malloc_aligned(size, alignment);
    // SAFETY: forwarded C contract.
    unsafe { store_bs(block_size, p) };
    p.cast()
}

/// `mi_uzalloc_aligned`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_uzalloc_aligned(
    size: usize,
    alignment: usize,
    block_size: *mut usize,
) -> *mut c_void {
    let p = alloc_aligned::zalloc_aligned(size, alignment);
    // SAFETY: forwarded C contract.
    unsafe { store_bs(block_size, p) };
    p.cast()
}

/// `mi_umalloc_small`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_umalloc_small(size: usize, block_size: *mut usize) -> *mut c_void {
    let p = alloc::malloc_small(size);
    // SAFETY: forwarded C contract.
    unsafe { store_bs(block_size, p) };
    p.cast()
}

/// `mi_uzalloc_small`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_uzalloc_small(size: usize, block_size: *mut usize) -> *mut c_void {
    let p = alloc::zalloc_small(size);
    // SAFETY: forwarded C contract.
    unsafe { store_bs(block_size, p) };
    p.cast()
}

// ---------------------------------------------------------------------------
// POSIX / Windows / C compatibility
// ---------------------------------------------------------------------------

/// `mi_cfree` — checked free: no-op unless the pointer is in our heap region.
///
/// # Safety
/// `p` null, foreign, or a live pointer from this allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_cfree(p: *mut c_void) {
    if alloc::is_in_heap_region(p.cast()) {
        // SAFETY: map hit ⇒ ours per the checked-free contract.
        unsafe { free::free(p.cast()) };
    }
}

/// `mi__expand` (MSVC `_expand`): in-place only.
///
/// # Safety
/// As [`mi_expand`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi__expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::expand(alloc::LiveBlock::from_raw(p.cast()), newsize).cast() }
}

/// `mi_malloc_size`.
///
/// # Safety
/// As [`mi_usable_size`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_malloc_size(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::usable_size(p.cast()) }
}

/// `mi_malloc_usable_size`.
///
/// # Safety
/// As [`mi_usable_size`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_malloc_usable_size(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::usable_size(p.cast()) }
}

/// `mi_malloc_good_size`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_good_size(size: usize) -> usize {
    rs_alloc::good_size(size)
}

/// EINVAL, out of line. A `#[cold]` function is how a plain `return 22` is
/// told it is the unlikely arm: LLVM then lays the constant and the return
/// away from the straight-line success path instead of between its
/// instructions.
#[cold]
#[inline(never)]
fn einval() -> c_int {
    22
}

/// ENOMEM, out of line, for the same reason as [`einval`].
#[cold]
#[inline(never)]
fn enomem() -> c_int {
    12
}

/// `mi_posix_memalign(&p, alignment, size)` → 0 / EINVAL(22) / ENOMEM(12).
///
/// # Safety
/// `out` must be a valid pointer-to-pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_posix_memalign(
    out: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> c_int {
    // SAFETY: forwarded contract.
    unsafe { posix_memalign_impl(out, alignment, size) }
}

/// The body of [`mi_posix_memalign`], callable from Rust so the LD_PRELOAD
/// override's own `posix_memalign` export IS this code rather than a
/// cross-crate `extern "C"` call it cannot inline through. Same arrangement as
/// `free::free_inline`, and the body is small enough to be worth it: a large
/// body inlined into an export makes it pay a frame instead.
///
/// # Safety
/// As [`mi_posix_memalign`].
#[inline]
pub unsafe fn posix_memalign_impl(out: *mut *mut c_void, alignment: usize, size: usize) -> c_int {
    // Bound FIRST, then the power-of-two test. `is_power_of_two` is
    // `count_ones() == 1`, which LLVM expands to a non-zero test AND a
    // `x & (x - 1)` test; establishing `alignment >= size_of::<*mut _>()`
    // first makes the non-zero half redundant, so the second test reduces to
    // the single `and`. Same predicate, measured cheaper.
    let out = out_mut(out);
    if out.is_null() || alignment < core::mem::size_of::<*mut c_void>() {
        // A first-page lie is refused before any malloc or write through it.
        return einval();
    }
    if alignment & (alignment - 1) != 0 {
        return einval(); // not a power of two
    }
    // posix_memalign returns the error directly and restores errno on failure.
    let p = alloc_aligned::malloc_aligned_keep_errno(size, alignment);
    if p.is_null() {
        return enomem();
    }
    // SAFETY: out valid per contract.
    unsafe { out.write(p.cast()) };
    0
}

/// `mi_memalign(alignment, size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_memalign(alignment: usize, size: usize) -> *mut c_void {
    alloc_aligned::malloc_aligned(size, alignment).cast()
}

/// `mi_valloc(size)` — page-aligned.
#[unsafe(no_mangle)]
pub extern "C" fn mi_valloc(size: usize) -> *mut c_void {
    alloc_aligned::malloc_aligned(size, rs_alloc::capi::os::os_page_size()).cast()
}

/// `mi_pvalloc(size)` — page-aligned, size rounded to whole pages.
#[unsafe(no_mangle)]
pub extern "C" fn mi_pvalloc(size: usize) -> *mut c_void {
    let ps = rs_alloc::capi::os::os_page_size();
    alloc_aligned::malloc_aligned(rs_alloc::capi::os::page_align_up(size), ps).cast()
}

/// `mi_aligned_alloc(alignment, size)` (C11 argument order).
#[unsafe(no_mangle)]
pub extern "C" fn mi_aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    alloc_aligned::malloc_aligned(size, alignment).cast()
}

/// `mi_reallocarray(p, count, size)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocarray(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::reallocn(alloc::LiveBlock::from_raw(p.cast()), count, size).cast() }
}

/// `mi_reallocarr(ptrp, count, size)` (NetBSD shape) → 0 / EINVAL / ENOMEM.
///
/// # Safety
/// `ptrp` must be a valid pointer-to-pointer; `*ptrp` as [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocarr(ptrp: *mut c_void, count: usize, size: usize) -> c_int {
    let slot: *mut *mut c_void = out_mut(ptrp.cast());
    if slot.is_null() {
        // A first-page lie is refused, not read or written through.
        return 22; // EINVAL
    }
    // SAFETY: slot valid per contract; realloc contract forwarded.
    unsafe {
        let np = alloc::reallocn(alloc::LiveBlock::from_raw((*slot).cast()), count, size);
        if np.is_null() && count.checked_mul(size).is_none_or(|t| t > 0) {
            return 12; // ENOMEM (or overflow)
        }
        slot.write(np.cast());
    }
    0
}

/// `mi_aligned_recalloc`.
///
/// # Safety
/// As [`mi_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_aligned_recalloc(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::recalloc_aligned(
            alloc::LiveBlock::from_raw(p.cast()),
            newcount,
            size,
            alignment,
        )
        .cast()
    }
}

/// `mi_aligned_offset_recalloc`.
///
/// # Safety
/// As [`mi_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_aligned_offset_recalloc(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::recalloc_aligned_at(
            alloc::LiveBlock::from_raw(p.cast()),
            newcount,
            size,
            alignment,
            offset,
        )
        .cast()
    }
}

/// `mi_free_size(p, size)` — sized free (the size is unused for the actual
/// free; a lie is ignored, not an abort).
///
/// # Safety
/// As [`mi_free`]; `size` ≤ the block's usable size.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_size(p: *mut c_void, size: usize) {
    let _ = size;
    // A lying size is ignored, not a debug_assert abort across extern "C".
    // The size is unused for the actual free.
    // SAFETY: forwarded C contract.
    unsafe { free::free(p.cast()) };
}

/// `mi_free_size_aligned`.
///
/// # Safety
/// As [`mi_free_size`]; `p` must satisfy the alignment.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_size_aligned(p: *mut c_void, size: usize, alignment: usize) {
    let _ = alignment;
    // SAFETY: forwarded C contract. Alignment is unused for the free.
    unsafe { mi_free_size(p, size) };
}

/// `mi_free_aligned`.
///
/// # Safety
/// As [`mi_free`]; `p` must satisfy the alignment.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_aligned(p: *mut c_void, alignment: usize) {
    let _ = alignment;
    // A garbage alignment is a free, not a debug_assert abort across
    // extern "C".
    // SAFETY: forwarded C contract.
    unsafe { free::free(p.cast()) };
}

// ===========================================================================
// First-class heaps, analysis, arenas + subprocs
// ===========================================================================

use rs_alloc::capi::init::HeapBox;

/// Opaque heap handle (`mi_heap_t*`).
pub type MiHeap = HeapBox;

/// `mi_heap_new`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_new() -> *mut MiHeap {
    rs_alloc::capi::init::create_heap(0, true, 0)
}

/// `mi_heap_new_ex(heap_tag, allow_destroy, arena_id)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_new_ex(
    heap_tag: c_int,
    allow_destroy: bool,
    arena_id: c_int,
) -> *mut MiHeap {
    rs_alloc::capi::init::create_heap(heap_tag, allow_destroy, arena_id)
}

/// `mi_heap_new_in_arena`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_new_in_arena(arena_id: c_int) -> *mut MiHeap {
    rs_alloc::capi::init::create_heap(0, true, arena_id)
}

/// `mi_heap_delete` — blocks migrate to the backing heap.
///
/// # Safety
/// `heap` live, owned by the calling thread, unused afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_delete(heap: *mut MiHeap) {
    if !heap.is_null() {
        // SAFETY: forwarded C contract.
        unsafe { rs_alloc::capi::init::heap_delete(heap) };
    }
}

/// `mi_heap_destroy` — drops every block of the heap at once.
///
/// # Safety
/// As [`mi_heap_delete`], plus no block of this heap may be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_destroy(heap: *mut MiHeap) {
    if !heap.is_null() {
        // SAFETY: forwarded C contract.
        unsafe { rs_alloc::capi::init::heap_destroy(heap) };
    }
}

/// `mi_heap_set_default`.
///
/// # Safety
/// `heap` live and owned by the calling thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_set_default(heap: *mut MiHeap) -> *mut MiHeap {
    // A null / misaligned handle or the immortal empty box is refused, not
    // installed: the next `malloc` on this thread would dereference it.
    let heap = out_mut(heap);
    if heap.is_null() || heap == rs_alloc::capi::init::empty_heap_box_ptr() {
        return rs_alloc::capi::init::heap_get_default();
    }
    // SAFETY: forwarded C contract.
    unsafe { rs_alloc::capi::init::heap_set_default(heap) }
}

/// `mi_heap_get_default`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_get_default() -> *mut MiHeap {
    rs_alloc::capi::init::heap_get_default()
}

/// `mi_heap_get_backing`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_get_backing() -> *mut MiHeap {
    rs_alloc::capi::init::heap_get_backing()
}

/// `mi_heap_collect`.
///
/// # Safety
/// `heap` live and owned by the calling thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_collect(heap: *mut MiHeap, force: bool) {
    // SAFETY: forwarded C contract.
    unsafe { heap::heap_collect(alloc::heap_of(heap), force) };
}

/// `mi_heap_malloc`.
///
/// # Safety
/// `heap` live and owned by the calling thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc(heap: *mut MiHeap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::heap_malloc(alloc::heap_of(heap), size).cast() }
}

/// `mi_heap_zalloc`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc(heap: *mut MiHeap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::heap_zalloc(alloc::heap_of(heap), size).cast() }
}

/// `mi_heap_calloc`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
) -> *mut c_void {
    match count.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { alloc::heap_zalloc(alloc::heap_of(heap), total).cast() },
        None => alloc::overflowed().cast(),
    }
}

/// `mi_heap_mallocn`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_mallocn(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
) -> *mut c_void {
    match count.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { alloc::heap_malloc(alloc::heap_of(heap), total).cast() },
        None => alloc::overflowed().cast(),
    }
}

/// `mi_heap_malloc_small`.
///
/// # Safety
/// As [`mi_heap_malloc`]; size ≤ 1 KiB.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_small(heap: *mut MiHeap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::heap_malloc(alloc::heap_of(heap), size).cast() }
}

/// `mi_heap_zalloc_small`.
///
/// # Safety
/// As [`mi_heap_malloc_small`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_small(heap: *mut MiHeap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::heap_zalloc(alloc::heap_of(heap), size).cast() }
}

/// `mi_heap_realloc`.
///
/// # Safety
/// As [`mi_heap_malloc`]; `p` as [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_realloc(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc::heap_realloc(
            alloc::heap_of(heap),
            alloc::LiveBlock::from_raw(p.cast()),
            newsize,
        )
        .cast()
    }
}

/// `mi_heap_reallocn`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_reallocn(
    heap: *mut MiHeap,
    p: *mut c_void,
    count: usize,
    size: usize,
) -> *mut c_void {
    match count.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe {
            alloc::heap_realloc(
                alloc::heap_of(heap),
                alloc::LiveBlock::from_raw(p.cast()),
                total,
            )
            .cast()
        },
        None => alloc::overflowed().cast(),
    }
}

/// `mi_heap_reallocf`.
///
/// # Safety
/// As [`mi_heap_realloc`]; `p` always consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_reallocf(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        let np = alloc::heap_realloc(
            alloc::heap_of(heap),
            alloc::LiveBlock::from_raw(p.cast()),
            newsize,
        );
        if np.is_null() && !p.is_null() {
            free::free(p.cast());
        }
        np.cast()
    }
}

/// `mi_heap_strdup`.
///
/// # Safety
/// As [`mi_heap_malloc`]; `s` as [`mi_strdup`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_strdup(
    heap: *mut MiHeap,
    s: *const core::ffi::c_char,
) -> *mut core::ffi::c_char {
    let s = cstr_in(s);
    if s.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: forwarded C contracts.
    unsafe {
        let len = core::ffi::CStr::from_ptr(s).to_bytes().len();
        let p = alloc::heap_malloc(alloc::heap_of(heap), len + 1);
        if !p.is_null() {
            core::ptr::copy_nonoverlapping(s.cast::<u8>(), p, len + 1);
        }
        p.cast()
    }
}

/// `mi_heap_strndup`.
///
/// # Safety
/// As [`mi_heap_malloc`]; `s` as [`mi_strndup`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_strndup(
    heap: *mut MiHeap,
    s: *const core::ffi::c_char,
    n: usize,
) -> *mut core::ffi::c_char {
    let s = cstr_in(s);
    if s.is_null() {
        return core::ptr::null_mut();
    }
    let mut len = 0usize;
    // SAFETY: reads within the C contract's readable range.
    while len < n && unsafe { *s.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: forwarded C contracts.
    unsafe {
        let p = alloc::heap_malloc(alloc::heap_of(heap), len + 1);
        if !p.is_null() {
            core::ptr::copy_nonoverlapping(s.cast::<u8>(), p, len);
            p.add(len).write(0);
        }
        p.cast()
    }
}

/// `mi_heap_malloc_aligned`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_aligned(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::heap_malloc_aligned_at(alloc::heap_of(heap), size, alignment, 0).cast()
    }
}

/// `mi_heap_malloc_aligned_at`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_aligned_at(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::heap_malloc_aligned_at(alloc::heap_of(heap), size, alignment, offset).cast()
    }
}

/// `mi_heap_zalloc_aligned`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_aligned(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::heap_zalloc_aligned_at(alloc::heap_of(heap), size, alignment, 0).cast()
    }
}

/// `mi_heap_zalloc_aligned_at`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_aligned_at(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        alloc_aligned::heap_zalloc_aligned_at(alloc::heap_of(heap), size, alignment, offset).cast()
    }
}

/// `mi_heap_calloc_aligned`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc_aligned(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { mi_heap_calloc_aligned_at(heap, count, size, alignment, 0) }
}

/// `mi_heap_calloc_aligned_at`.
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc_aligned_at(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    match count.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe {
            alloc_aligned::heap_zalloc_aligned_at(alloc::heap_of(heap), total, alignment, offset)
                .cast()
        },
        None => alloc::overflowed().cast(),
    }
}

/// `mi_heap_realloc_aligned` (+`_at` below): alignment-preserving realloc on
/// a heap.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_realloc_aligned(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { mi_heap_realloc_aligned_at(heap, p, newsize, alignment, 0) }
}

/// `mi_heap_realloc_aligned_at`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_realloc_aligned_at(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts (aligned move through the heap).
    unsafe {
        if p.is_null() {
            return alloc_aligned::heap_malloc_aligned_at(
                alloc::heap_of(heap),
                newsize,
                alignment,
                offset,
            )
            .cast();
        }
        let usable = free::usable_size(p.cast());
        if alloc::realloc_fits(usable, newsize, alignment, offset)
            && rs_alloc::capi::types::is_aligned_at(p as usize, offset, alignment)
        {
            return p;
        }
        let np =
            alloc_aligned::heap_malloc_aligned_at(alloc::heap_of(heap), newsize, alignment, offset);
        if np.is_null() {
            return core::ptr::null_mut();
        }
        core::ptr::copy_nonoverlapping(p.cast::<u8>(), np, usable.min(newsize));
        free::free(p.cast());
        np.cast()
    }
}

/// `mi_heap_rezalloc` family — zero-preserving, heap-relative.
///
/// # Safety
/// As [`mi_heap_realloc`] + zalloc lineage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { mi_heap_rezalloc_aligned_at(heap, p, newsize, 1, 0) }
}

/// `mi_heap_recalloc`.
///
/// # Safety
/// As [`mi_heap_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc(
    heap: *mut MiHeap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    match newcount.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { mi_heap_rezalloc(heap, p, total) },
        None => alloc::overflowed().cast(),
    }
}

/// `mi_heap_rezalloc_aligned`.
///
/// # Safety
/// As [`mi_heap_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { mi_heap_rezalloc_aligned_at(heap, p, newsize, alignment, 0) }
}

/// `mi_heap_rezalloc_aligned_at`.
///
/// # Safety
/// As [`mi_heap_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned_at(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts (zero-preserving, heap-relative).
    unsafe {
        if p.is_null() {
            return if alignment <= 1 {
                alloc::heap_zalloc(alloc::heap_of(heap), newsize).cast()
            } else {
                alloc_aligned::heap_zalloc_aligned_at(
                    alloc::heap_of(heap),
                    newsize,
                    alignment,
                    offset,
                )
                .cast()
            };
        }
        let usable = free::usable_size(p.cast());
        if alloc::realloc_fits(usable, newsize, alignment, offset)
            && rs_alloc::capi::types::is_aligned_at(p as usize, offset, alignment)
        {
            // A later grow can reuse the whole usable extent, as in alloc_aligned::rezalloc_aligned_at.
            core::ptr::write_bytes(p.cast::<u8>().add(newsize), 0, usable - newsize);
            return p;
        }
        let np = if alignment <= 1 {
            alloc::heap_malloc(alloc::heap_of(heap), newsize)
        } else {
            alloc_aligned::heap_malloc_aligned_at(alloc::heap_of(heap), newsize, alignment, offset)
        };
        if np.is_null() {
            return core::ptr::null_mut();
        }
        let keep = usable.min(newsize);
        core::ptr::copy_nonoverlapping(p.cast::<u8>(), np, keep);
        let new_usable = free::usable_size(np);
        core::ptr::write_bytes(np.add(keep), 0, new_usable - keep);
        free::free(p.cast());
        np.cast()
    }
}

/// `mi_heap_recalloc_aligned`.
///
/// # Safety
/// As [`mi_heap_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned(
    heap: *mut MiHeap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    match newcount.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { mi_heap_rezalloc_aligned(heap, p, total, alignment) },
        None => alloc::overflowed().cast(),
    }
}

/// `mi_heap_recalloc_aligned_at`.
///
/// # Safety
/// As [`mi_heap_rezalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned_at(
    heap: *mut MiHeap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    match newcount.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { mi_heap_rezalloc_aligned_at(heap, p, total, alignment, offset) },
        None => alloc::overflowed().cast(),
    }
}

/// `mi_heap_alloc_new` / `_n` (C++ new semantics on a heap: abort on OOM —
/// documented divergence: no `std::get_new_handler` integration).
///
/// # Safety
/// As [`mi_heap_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_alloc_new(heap: *mut MiHeap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    let p = unsafe { alloc::heap_malloc(alloc::heap_of(heap), size) };
    if p.is_null() {
        rs_alloc::capi::options::error_message(ENOMEM, "out of memory in 'new'\n");
        std::process::abort();
    }
    p.cast()
}

/// `mi_heap_alloc_new_n`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_alloc_new_n(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
) -> *mut c_void {
    match count.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { mi_heap_alloc_new(heap, total) },
        None => {
            rs_alloc::capi::options::error_message(ENOMEM, "out of memory in 'new'\n");
            std::process::abort();
        }
    }
}

/// `mi_heap_contains_block`.
///
/// # Safety
/// `heap` live and owned by the calling thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_contains_block(heap: *mut MiHeap, p: *const c_void) -> bool {
    // SAFETY: forwarded C contract.
    unsafe { heap::heap_contains_block(alloc::heap_of(heap), p.cast()) }
}

/// `mi_heap_check_owned`.
///
/// # Safety
/// As [`mi_heap_contains_block`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_check_owned(heap: *mut MiHeap, p: *const c_void) -> bool {
    // SAFETY: forwarded C contract.
    unsafe { heap::heap_check_owned(alloc::heap_of(heap), p.cast()) }
}

/// `mi_check_owned`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_check_owned(p: *const c_void) -> bool {
    heap::check_owned(p.cast())
}

/// `mi_heap_area_t` (ABI-compatible with the oracle header).
#[repr(C)]
pub struct MiHeapArea {
    /// Start of the area.
    pub blocks: *mut c_void,
    /// Bytes reserved.
    pub reserved: usize,
    /// Bytes committed.
    pub committed: usize,
    /// Allocated blocks.
    pub used: usize,
    /// Block size.
    pub block_size: usize,
    /// Block size incl. padding/metadata.
    pub full_block_size: usize,
    /// Heap tag.
    pub heap_tag: c_int,
}

/// `mi_block_visit_fun`.
pub type MiBlockVisitFun = unsafe extern "C" fn(
    heap: *const MiHeap,
    area: *const MiHeapArea,
    block: *mut c_void,
    block_size: usize,
    arg: *mut c_void,
) -> bool;

fn area_to_c(a: &rs_alloc::capi::heap::HeapArea) -> MiHeapArea {
    MiHeapArea {
        blocks: a.blocks.cast(),
        reserved: a.reserved,
        committed: a.committed,
        used: a.used,
        block_size: a.block_size,
        full_block_size: a.full_block_size,
        heap_tag: a.heap_tag,
    }
}

/// Null / misaligned / the empty sentinel is not a heap.
#[inline]
fn heap_ptr(heap: *mut MiHeap) -> *mut rs_alloc::capi::heap::Heap {
    // Null, misaligned, or the immortal empty box is "no heap". A well-formed
    // handle is the caller's live heap per the C contract — the same trust
    // `free` extends to a pointer it is handed.
    let heap = out_mut(heap);
    if heap.is_null() || heap == rs_alloc::capi::init::empty_heap_box_ptr() {
        return core::ptr::null_mut();
    }
    rs_alloc::capi::init::box_heap(heap)
}

/// `mi_heap_visit_blocks`.
///
/// # Safety
/// `heap` live/owned by caller; `visitor` a valid function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_visit_blocks(
    heap: *const MiHeap,
    visit_blocks: bool,
    visitor: Option<MiBlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    let Some(vf) = visitor else { return true };
    // SAFETY: forwarded C contracts: a live heap of this thread, borrowed by
    // nothing while the visitor runs; the adapter re-wraps areas per call.
    // A null / empty heap is "walk finished", not an abort.
    unsafe {
        let Some(h) = core::ptr::NonNull::new(heap_ptr(heap.cast_mut())) else {
            return true;
        };
        rs_alloc::capi::heap::Heap::visit_blocks(h, visit_blocks, &mut |area, block, bsize| {
            let ca = area_to_c(area);
            vf(heap, &ca, block.cast(), bsize, arg)
        })
    }
}

/// `mi_abandoned_visit_blocks`.
///
/// # Safety
/// `visitor` a valid function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_abandoned_visit_blocks(
    subproc_id: *mut c_void,
    heap_tag: c_int,
    visit_blocks: bool,
    visitor: Option<MiBlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    let Some(vf) = visitor else { return true };
    rs_alloc::capi::init::abandoned_visit_blocks(
        subproc_id as usize,
        heap_tag,
        visit_blocks,
        &mut |area, block, bsize| {
            let ca = area_to_c(area);
            // SAFETY: forwarded C contract (null heap: blocks are ownerless).
            unsafe { vf(core::ptr::null(), &ca, block.cast(), bsize, arg) }
        },
    )
}

/// `mi_unsafe_heap_page_is_under_utilized`.
///
/// # Safety
/// Owner thread; `p` live pointer of this heap (the "unsafe" in the name).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_unsafe_heap_page_is_under_utilized(
    heap: *mut MiHeap,
    p: *mut c_void,
    perc_threshold: usize,
) -> bool {
    // SAFETY: forwarded C contract: an owner-thread heap and a live block
    // the caller holds for the call. Null / empty is false.
    unsafe {
        let Some(h) = heap_ptr(heap).as_mut() else {
            return false;
        };
        let b = alloc::LiveBlock::from_raw(p.cast());
        h.page_is_under_utilized(b.as_ref(), perc_threshold)
    }
}

/// `mi_reserve_os_memory` / `_ex`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_reserve_os_memory(size: usize, commit: bool, allow_large: bool) -> c_int {
    match rs_alloc::capi::arena::reserve_os_memory_ex(size, commit, allow_large, false) {
        Ok(_) => 0,
        Err(()) => 12, // ENOMEM
    }
}

/// `mi_reserve_os_memory_ex`.
///
/// # Safety
/// `arena_id` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reserve_os_memory_ex(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
    arena_id: *mut c_int,
) -> c_int {
    let (ret, id) =
        match rs_alloc::capi::arena::reserve_os_memory_ex(size, commit, allow_large, exclusive) {
            Ok(id) => (0, id),
            Err(()) => (12, rs_alloc::capi::arena::ARENA_ID_NONE),
        };
    let arena_id = out_mut(arena_id);
    if !arena_id.is_null() {
        // SAFETY: out-pointer is plausible caller storage.
        unsafe { arena_id.write(id) };
    }
    ret
}

/// `mi_manage_os_memory` / `_ex`.
///
/// # Safety
/// `start..start+size` is mapped memory its owner cedes to the allocator for
/// the rest of the process, from this call on and whether or not an arena
/// is made of it: nothing else reads, writes or unmaps it. Committed with
/// `is_committed`, zeroed with `is_zero`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_manage_os_memory(
    start: *mut c_void,
    size: usize,
    is_committed: bool,
    is_large: bool,
    is_zero: bool,
    numa_node: c_int,
) -> bool {
    // SAFETY: the range is ceded (contract).
    unsafe {
        rs_alloc::capi::arena::manage_os_memory_ex(
            start.cast(),
            size,
            is_committed,
            is_large,
            is_zero,
            numa_node,
            false,
        )
    }
    .is_ok()
}

/// `mi_manage_os_memory_ex`.
///
/// # Safety
/// As [`mi_manage_os_memory`]; `arena_id` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_manage_os_memory_ex(
    start: *mut c_void,
    size: usize,
    is_committed: bool,
    is_large: bool,
    is_zero: bool,
    numa_node: c_int,
    exclusive: bool,
    arena_id: *mut c_int,
) -> bool {
    // SAFETY: the range is ceded (contract).
    let made = unsafe {
        rs_alloc::capi::arena::manage_os_memory_ex(
            start.cast(),
            size,
            is_committed,
            is_large,
            is_zero,
            numa_node,
            exclusive,
        )
    };
    let arena_id = out_mut(arena_id);
    if !arena_id.is_null() {
        // SAFETY: out-pointer is plausible caller storage.
        unsafe { arena_id.write(made.unwrap_or(rs_alloc::capi::arena::ARENA_ID_NONE)) };
    }
    made.is_ok()
}

/// `mi_arena_area`.
///
/// # Safety
/// `size` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_arena_area(arena_id: c_int, size: *mut usize) -> *mut c_void {
    let (p, s) = rs_alloc::capi::arena::arena_area(arena_id);
    let size = out_mut(size);
    if !size.is_null() {
        // SAFETY: out-pointer is plausible caller storage.
        unsafe { size.write(s) };
    }
    p.cast()
}

/// `mi_reserve_huge_os_pages_at`: `pages` GiB as an arena. The memory is
/// ordinary, not huge OS pages, and the NUMA node is recorded only.
#[unsafe(no_mangle)]
pub extern "C" fn mi_reserve_huge_os_pages_at(
    pages: usize,
    numa_node: c_int,
    timeout_msecs: usize,
) -> c_int {
    match rs_alloc::capi::arena::reserve_huge_os_pages_at(pages, numa_node, timeout_msecs) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// `mi_reserve_huge_os_pages_at_ex`.
///
/// # Safety
/// `arena_id` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages_at_ex(
    pages: usize,
    numa_node: c_int,
    timeout_msecs: usize,
    exclusive: bool,
    arena_id: *mut c_int,
) -> c_int {
    // Upstream leaves -1 there when it reserves nothing.
    let (ret, id) = if pages == 0 {
        (0, -1)
    } else {
        match rs_alloc::capi::arena::reserve_huge_os_pages_at_ex(
            pages,
            numa_node,
            timeout_msecs,
            exclusive,
        ) {
            Ok(id) => (0, id),
            Err(e) => (e, -1),
        }
    };
    let arena_id = out_mut(arena_id);
    if !arena_id.is_null() {
        // SAFETY: out-pointer is plausible caller storage.
        unsafe { arena_id.write(id) };
    }
    ret
}

/// `mi_reserve_huge_os_pages_interleave`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_reserve_huge_os_pages_interleave(
    pages: usize,
    numa_nodes: usize,
    timeout_msecs: usize,
) -> c_int {
    match rs_alloc::capi::arena::reserve_huge_os_pages_interleave(pages, numa_nodes, timeout_msecs)
    {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// deprecated `mi_reserve_huge_os_pages`.
///
/// # Safety
/// `pages_reserved` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages(
    pages: usize,
    max_secs: f64,
    pages_reserved: *mut usize,
) -> c_int {
    rs_alloc::capi::options::warning_message(
        "rs_alloc: warning: mi_reserve_huge_os_pages is deprecated: use mi_reserve_huge_os_pages_interleave/at instead\n",
    );
    // A float-to-integer cast saturates.
    let r = mi_reserve_huge_os_pages_interleave(pages, 0, (max_secs * 1000.0) as usize);
    let pages_reserved = out_mut(pages_reserved);
    if !pages_reserved.is_null() {
        // SAFETY: out-pointer is plausible caller storage.
        unsafe { pages_reserved.write(if r == 0 { pages } else { 0 }) };
    }
    r
}

/// `mi_debug_show_arenas`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_debug_show_arenas() {
    rs_alloc::capi::arena::debug_show_arenas();
}

/// `mi_arenas_print`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_arenas_print() {
    mi_debug_show_arenas();
}

/// deprecated `mi_collect_reduce`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_collect_reduce(_target_thread_owned: usize) {
    heap::collect(false);
}

/// `mi_subproc_main` / `new` / `delete` / `add_current_thread`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_main() -> *mut c_void {
    rs_alloc::capi::init::subproc_main() as *mut c_void
}

/// `mi_subproc_new`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_new() -> *mut c_void {
    rs_alloc::capi::init::subproc_new() as *mut c_void
}

/// `mi_subproc_delete`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_delete(subproc: *mut c_void) {
    rs_alloc::capi::init::subproc_delete(subproc as usize);
}

/// `mi_subproc_add_current_thread`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_add_current_thread(subproc: *mut c_void) {
    rs_alloc::capi::init::subproc_add_current_thread(subproc as usize);
}

// ===========================================================================
// Options, stats + hooks, misc
// ===========================================================================

/// `mi_option_is_enabled`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_is_enabled(option: c_int) -> bool {
    rs_alloc::capi::options::option_is_enabled(option.max(0) as usize)
}

/// Set `option` to `value`, or with `default` only if it is still at its
/// default: `destroy_on_exit` included, which the C side sets on its word.
fn option_store(option: c_int, value: i64, default: bool) {
    let option = option.max(0) as usize;
    if option == rs_alloc::capi::options::DESTROY_ON_EXIT {
        // SAFETY: the C caller's word, as upstream's: under the option,
        // `mi_process_done` (and, for 1, the exit hook) may release every
        // heap; the program uses no block afterwards.
        unsafe { rs_alloc::capi::init::set_destroy_on_exit(value, default) };
    } else if default {
        rs_alloc::capi::options::option_set_default(option, value);
    } else {
        rs_alloc::capi::options::option_set(option, value);
    }
}

/// `mi_option_enable`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_enable(option: c_int) {
    option_store(option, 1, false);
}

/// `mi_option_disable`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_disable(option: c_int) {
    option_store(option, 0, false);
}

/// `mi_option_set_enabled`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_set_enabled(option: c_int, enable: bool) {
    option_store(option, i64::from(enable), false);
}

/// `mi_option_set_enabled_default`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_set_enabled_default(option: c_int, enable: bool) {
    option_store(option, i64::from(enable), true);
}

/// `mi_option_get`.
///
/// The `c_long` casts here look redundant on Linux and are NOT: `c_long` is
/// `i64` on LP64 unix but `i32` on Windows, so the cast is a no-op on one
/// target and a real narrowing on the other. Clippy only sees the platform it
/// runs on, which is why this fires on Linux CI and never locally on Windows.
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_get(option: c_int) -> core::ffi::c_long {
    rs_alloc::capi::options::option_get(option.max(0) as usize) as core::ffi::c_long
}

/// `mi_option_get_clamp`.
///
/// See [`mi_option_get`] for why the `c_long` casts are platform-dependent
/// rather than redundant.
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_get_clamp(
    option: c_int,
    min: core::ffi::c_long,
    max: core::ffi::c_long,
) -> core::ffi::c_long {
    rs_alloc::capi::options::option_get_clamp(option.max(0) as usize, min as i64, max as i64)
        as core::ffi::c_long
}

/// `mi_option_get_size`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_get_size(option: c_int) -> usize {
    rs_alloc::capi::options::option_get_size(option.max(0) as usize)
}

/// `mi_option_set`.
///
/// `value as i64` widens on Windows (`c_long` = i32) and is a no-op on LP64
/// unix — see [`mi_option_get`].
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_set(option: c_int, value: core::ffi::c_long) {
    option_store(option, value as i64, false);
}

/// `mi_option_set_default`.
///
/// See [`mi_option_set`].
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_set_default(option: c_int, value: core::ffi::c_long) {
    option_store(option, value as i64, true);
}

/// `mi_options_print`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_options_print() {
    rs_alloc::capi::options::options_print();
}

/// `mi_register_output`.
///
/// # Safety
/// `out` null or a function of the documented signature that may be called
/// with `arg` and a NUL-terminated message, from any thread, until it is
/// replaced.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_register_output(
    out: Option<rs_alloc::capi::options::OutputFun>,
    arg: *mut c_void,
) {
    // SAFETY: the pair is callable (contract).
    unsafe { rs_alloc::capi::options::register_output(out, arg) };
}

/// `mi_register_error`.
///
/// # Safety
/// As [`mi_register_output`], `fun` called with `arg` and an errno code.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_register_error(
    fun: Option<rs_alloc::capi::options::ErrorFun>,
    arg: *mut c_void,
) {
    // SAFETY: the pair is callable (contract).
    unsafe { rs_alloc::capi::options::register_error(fun, arg) };
}

/// `mi_register_deferred_free`.
///
/// # Safety
/// As [`mi_register_output`], `deferred_free` called with `arg`, a `force`
/// flag and the heartbeat.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_register_deferred_free(
    deferred_free: Option<rs_alloc::capi::options::DeferredFreeFun>,
    arg: *mut c_void,
) {
    // SAFETY: the pair is callable (contract).
    unsafe { rs_alloc::capi::options::register_deferred_free(deferred_free, arg) };
}

/// `mi_stats_print`: [`mi_stats_print_out`] to the registered output. `out`
/// is ignored, as the header says: upstream passes it on as the output
/// function, which callers of upstream's earlier `FILE*` signature do not
/// give it.
#[unsafe(no_mangle)]
pub extern "C" fn mi_stats_print(_out: *mut c_void) {
    rs_alloc::capi::stats::stats_print_out(None);
}

/// `mi_stats_print_out`: merge the calling thread's statistics and print the
/// process's to `out` (null: the registered output).
///
/// # Safety
/// `out` null or a function that may be called with `arg` and a
/// NUL-terminated message for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_stats_print_out(
    out: Option<rs_alloc::capi::options::OutputFun>,
    arg: *mut c_void,
) {
    // SAFETY: the pair is callable for this call (contract).
    let out = out.map(|f| unsafe { rs_alloc::capi::options::OutputTo::new(f, arg) });
    rs_alloc::capi::stats::stats_print_out(out);
}

/// `mi_thread_stats_print_out`: print the calling thread's statistics to
/// `out` (null: the registered output).
///
/// # Safety
/// As [`mi_stats_print_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_thread_stats_print_out(
    out: Option<rs_alloc::capi::options::OutputFun>,
    arg: *mut c_void,
) {
    // SAFETY: the pair is callable for this call (contract).
    let out = out.map(|f| unsafe { rs_alloc::capi::options::OutputTo::new(f, arg) });
    rs_alloc::capi::stats::thread_stats_print_out(out);
}

/// `mi_stats_reset`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_stats_reset() {
    rs_alloc::capi::stats::stats_reset();
}

/// `mi_stats_merge`: merge the calling thread's statistics into the
/// process's.
#[unsafe(no_mangle)]
pub extern "C" fn mi_stats_merge() {
    rs_alloc::capi::stats::stats_merge();
}

/// `mi_stats_get`: copy the process statistics into `stats`. False when
/// `stats` is null or its `size` and `version` are not this `mi_stats_t`'s.
///
/// # Safety
/// `stats` is null or valid for reads of its first two words and, if they
/// state this structure's size and version, for writes of `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_stats_get(stats: *mut rs_alloc::capi::stats::MiStats) -> bool {
    let mut copy = rs_alloc::capi::stats::MiStats::new();
    // SAFETY: per the contract, `size` and `version` are readable, and the
    // whole structure is writable once they match.
    unsafe {
        if stats.is_null()
            || (&raw const (*stats).size).read() != copy.size
            || (&raw const (*stats).version).read() != copy.version
            || !rs_alloc::capi::stats::stats_get(&mut copy)
        {
            return false;
        }
        stats.write(copy);
    }
    true
}

/// `mi_process_info`.
///
/// # Safety
/// Every out-pointer null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_process_info(
    elapsed_msecs: *mut usize,
    user_msecs: *mut usize,
    system_msecs: *mut usize,
    current_rss: *mut usize,
    peak_rss: *mut usize,
    current_commit: *mut usize,
    peak_commit: *mut usize,
    page_faults: *mut usize,
) {
    let (e, u, s, rss, prss, c, pc, f) = rs_alloc::capi::stats::process_info();
    // SAFETY: each out-pointer valid-or-null per contract.
    unsafe {
        let w = |p: *mut usize, v: usize| {
            let p = out_mut(p);
            if !p.is_null() {
                p.write(v)
            }
        };
        w(elapsed_msecs, e);
        w(user_msecs, u);
        w(system_msecs, s);
        w(current_rss, rss);
        w(peak_rss, prss);
        w(current_commit, c);
        w(peak_commit, pc);
        w(page_faults, f);
    }
}

/// `mi_stats_get_json`: the process statistics as a JSON object.
///
/// With `buf` null or `buf_size` 0 the text is returned in a fresh `mi_malloc`
/// block the caller frees with `mi_free`; otherwise it is written into `buf`,
/// truncated to `buf_size - 1` bytes and NUL-terminated, and `buf` is returned.
/// The object has upstream's members: `stat_version`, `mimalloc_version`,
/// `process`, each `mi_stats_t` field, `malloc_bins` and `page_bins`.
///
/// # Safety
/// `buf` null or valid for `buf_size` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_stats_get_json(
    buf_size: usize,
    buf: *mut core::ffi::c_char,
) -> *mut core::ffi::c_char {
    let text = stats_json();
    let bytes = text.as_bytes();
    let (dst, n) = if buf_size == 0 || buf.is_null() {
        (alloc::malloc(bytes.len() + 1), bytes.len())
    } else {
        (buf.cast::<u8>(), bytes.len().min(buf_size - 1))
    };
    if !dst.is_null() {
        // SAFETY: `dst` has `n + 1` writable bytes: a fresh block of
        // `len + 1`, or `buf` with `buf_size > n` per the contract.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n);
            dst.add(n).write(0);
        }
    }
    dst.cast()
}

/// The text of [`mi_stats_get_json`].
fn stats_json() -> String {
    let mut o = String::new();
    // `fmt::Write` for `String` cannot fail.
    let _ = rs_alloc::capi::stats::write_json(&mut o);
    o
}

/// `mi_heap_guarded_set_sample_rate`: guard 1-in-N eligible objects.
///
/// # Safety
/// `heap` live and owned by the calling thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_guarded_set_sample_rate(
    heap: *mut MiHeap,
    sample_rate: usize,
    seed: usize,
) {
    // SAFETY: forwarded C contract. Null / empty is a no-op.
    unsafe {
        if let Some(h) = heap_ptr(heap).as_mut() {
            h.guarded_set_sample_rate(sample_rate, seed);
        }
    }
}

/// `mi_heap_guarded_set_size_bound`.
///
/// # Safety
/// `heap` live and owned by the calling thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_guarded_set_size_bound(heap: *mut MiHeap, min: usize, max: usize) {
    // SAFETY: forwarded C contract. Null / empty is a no-op.
    unsafe {
        if let Some(h) = heap_ptr(heap).as_mut() {
            h.guarded_set_size_bound(min, max);
        }
    }
}

/// `mi_is_redirected` (Windows redirection is not ported: always false).
#[unsafe(no_mangle)]
pub extern "C" fn mi_is_redirected() -> bool {
    false
}

/// `mi_new` family — C++ semantics: abort on final failure (documented
/// divergence: no `std::get_new_handler` loop).
#[unsafe(no_mangle)]
pub extern "C" fn mi_new(size: usize) -> *mut c_void {
    new_impl(size)
}

/// The body of [`mi_new`], callable from Rust so the LD_PRELOAD override's
/// `operator new` / `operator new[]` exports ARE this code rather than a
/// cross-crate `extern "C"` call they cannot inline through. Same arrangement
/// as `free::free_inline` and `posix_memalign_impl`.
///
/// The success path is deliberately three instructions of its own — allocate,
/// test, return — with the whole retry-collect-abort sequence out of line, so
/// inlining it into an export costs a frame nothing like the one a large body
/// would.
#[inline]
pub fn new_impl(size: usize) -> *mut c_void {
    let p = alloc::malloc(size);
    if p.is_null() { new_oom(size) } else { p }.cast()
}

/// `operator new` ran out of memory: collect once, retry, and abort if that
/// still fails (the documented divergence — no `std::get_new_handler` loop).
#[cold]
#[inline(never)]
fn new_oom(size: usize) -> *mut u8 {
    heap::collect(true);
    let p2 = alloc::malloc(size);
    if p2.is_null() {
        rs_alloc::capi::options::error_message(ENOMEM, "out of memory in 'new'\n");
        std::process::abort();
    }
    p2
}

/// `mi_new_nothrow`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_nothrow(size: usize) -> *mut c_void {
    alloc::malloc(size).cast()
}

/// `mi_new_aligned`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_aligned(size: usize, alignment: usize) -> *mut c_void {
    new_aligned_impl(size, alignment)
}

/// The body of [`mi_new_aligned`], callable from Rust so the override's
/// aligned `operator new` exports are the body rather than a cross-crate call.
/// Sibling of [`new_impl`].
#[inline]
pub fn new_aligned_impl(size: usize, alignment: usize) -> *mut c_void {
    let p = alloc_aligned::malloc_aligned(size, alignment);
    if p.is_null() {
        new_aligned_oom();
    }
    p.cast()
}

/// Aligned `operator new` ran out of memory: report and abort.
#[cold]
#[inline(never)]
fn new_aligned_oom() -> ! {
    rs_alloc::capi::options::error_message(ENOMEM, "out of memory in 'new'\n");
    std::process::abort()
}

/// `mi_new_aligned_nothrow`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_aligned_nothrow(size: usize, alignment: usize) -> *mut c_void {
    alloc_aligned::malloc_aligned(size, alignment).cast()
}

/// `mi_new_n`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_n(count: usize, size: usize) -> *mut c_void {
    match count.checked_mul(size) {
        Some(total) => mi_new(total),
        None => {
            rs_alloc::capi::options::error_message(ENOMEM, "out of memory in 'new'\n");
            std::process::abort();
        }
    }
}

/// `mi_new_realloc`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_new_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    let np = unsafe { alloc::realloc(p.cast(), newsize) };
    if np.is_null() {
        rs_alloc::capi::options::error_message(ENOMEM, "out of memory in 'new'\n");
        std::process::abort();
    }
    np.cast()
}

/// `mi_new_reallocn`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_new_reallocn(
    p: *mut c_void,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    match newcount.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { mi_new_realloc(p, total) },
        None => {
            rs_alloc::capi::options::error_message(ENOMEM, "out of memory in 'new'\n");
            std::process::abort();
        }
    }
}

/// Caller-provided `mi_realpath` storage is PATH_MAX bytes (MAX_PATH on
/// Windows). A longer canonical path, or a smash past a short slot, is null —
/// never an unbounded copy.
const REALPATH_MAX: usize = if cfg!(windows) { 260 } else { 4096 };

/// `mi_realpath`: resolve to an absolute canonical path into allocated (or
/// caller-provided) storage.
///
/// # Safety
/// `fname` a valid NUL-terminated path; `resolved_name` null or a buffer of
/// PATH_MAX bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_realpath(
    fname: *const core::ffi::c_char,
    resolved_name: *mut core::ffi::c_char,
) -> *mut core::ffi::c_char {
    // SAFETY: forwarded C contract.
    unsafe { realpath_with(fname, resolved_name, alloc::malloc) }
}

/// `mi_heap_realpath`: [`mi_realpath`] with the result allocated in `heap`.
///
/// # Safety
/// As [`mi_heap_malloc`] and [`mi_realpath`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_realpath(
    heap: *mut MiHeap,
    fname: *const core::ffi::c_char,
    resolved_name: *mut core::ffi::c_char,
) -> *mut core::ffi::c_char {
    // SAFETY: forwarded C contracts; `heap_malloc` is only called with `heap`.
    unsafe {
        realpath_with(fname, resolved_name, |n| {
            alloc::heap_malloc(alloc::heap_of(heap), n)
        })
    }
}

/// Shared body of [`mi_realpath`] and [`mi_heap_realpath`]; `malloc` allocates
/// the result when `resolved_name` is null.
///
/// # Safety
/// As [`mi_realpath`].
unsafe fn realpath_with(
    fname: *const core::ffi::c_char,
    resolved_name: *mut core::ffi::c_char,
    malloc: impl FnOnce(usize) -> *mut u8,
) -> *mut core::ffi::c_char {
    let fname = cstr_in(fname);
    let raw_out = resolved_name;
    let resolved_name = out_mut(resolved_name);
    if fname.is_null() || (!raw_out.is_null() && resolved_name.is_null()) {
        // A lying fname / out is refused, not dereferenced.
        return core::ptr::null_mut();
    }
    // SAFETY: fname NUL-terminated per contract.
    let Ok(path) = (unsafe { core::ffi::CStr::from_ptr(fname) }).to_str() else {
        return core::ptr::null_mut();
    };
    let Ok(canon) = std::fs::canonicalize(path) else {
        return core::ptr::null_mut();
    };
    let bytes = canon.to_string_lossy().into_owned().into_bytes();
    if !resolved_name.is_null() && bytes.len() >= REALPATH_MAX {
        return core::ptr::null_mut();
    }
    let out = if resolved_name.is_null() {
        malloc(bytes.len() + 1)
    } else {
        resolved_name.cast()
    };
    if out.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: out has ≥ len+1 writable bytes (allocated here, or PATH_MAX per
    // the C contract).
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        out.add(bytes.len()).write(0);
    }
    out.cast()
}

/// `mi_dupenv_s` (MSVC shape): duplicate an env var into allocated storage.
///
/// # Safety
/// `buf`/`size` valid to write; `name` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_dupenv_s(
    buf: *mut *mut core::ffi::c_char,
    size: *mut usize,
    name: *const core::ffi::c_char,
) -> c_int {
    let buf = out_mut(buf);
    let size = out_mut(size);
    let name = cstr_in(name);
    if buf.is_null() || name.is_null() {
        // Fail-closed outs on EINVAL.
        // A first-page name is refused before `CStr::from_ptr`.
        if !buf.is_null() {
            // SAFETY: `buf` passed `out_mut` (non-null, aligned); the CRT
            // contract makes it writable.
            unsafe { buf.write(core::ptr::null_mut()) };
        }
        if !size.is_null() {
            // SAFETY: as `buf`.
            unsafe { size.write(0) };
        }
        return 22;
    }
    // SAFETY: name NUL-terminated per contract; out-pointers valid.
    unsafe {
        buf.write(core::ptr::null_mut());
        if !size.is_null() {
            size.write(0);
        }
        let Ok(n) = core::ffi::CStr::from_ptr(name).to_str() else {
            return 22;
        };
        match std::env::var(n) {
            Ok(v) => {
                let b = v.into_bytes();
                let p = alloc::malloc(b.len() + 1);
                if p.is_null() {
                    return 12;
                }
                core::ptr::copy_nonoverlapping(b.as_ptr(), p, b.len());
                p.add(b.len()).write(0);
                buf.write(p.cast());
                if !size.is_null() {
                    size.write(b.len() + 1);
                }
                0
            }
            Err(_) => 0, // absent: *buf null, success (MSVC semantics)
        }
    }
}

/// `mi_wcsdup`.
///
/// # Safety
/// `s` null or NUL-terminated wide string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_wcsdup(s: *const u16) -> *mut u16 {
    let s = cstr_in(s);
    if s.is_null() {
        return core::ptr::null_mut();
    }
    let mut len = 0usize;
    // SAFETY: NUL-terminated per contract.
    while unsafe { *s.add(len) } != 0 {
        len += 1;
    }
    let p = alloc::malloc((len + 1) * 2).cast::<u16>();
    if !p.is_null() {
        // SAFETY: p has (len+1)*2 usable bytes.
        unsafe { core::ptr::copy_nonoverlapping(s, p, len + 1) };
    }
    p
}

/// `mi_mbsdup`.
///
/// # Safety
/// As [`mi_strdup`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_mbsdup(s: *const u8) -> *mut u8 {
    // SAFETY: forwarded contract (multibyte == byte string for dup purposes).
    unsafe { mi_strdup(s.cast()).cast() }
}

/// `mi_wdupenv_s` — wide variant.
///
/// # Safety
/// As [`mi_dupenv_s`] with wide strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_wdupenv_s(
    buf: *mut *mut u16,
    size: *mut usize,
    name: *const u16,
) -> c_int {
    let buf = out_mut(buf);
    let size = out_mut(size);
    let name = cstr_in(name);
    if buf.is_null() || name.is_null() {
        if !buf.is_null() {
            // SAFETY: `buf` passed `out_mut` (non-null, aligned); the CRT
            // contract makes it writable.
            unsafe { buf.write(core::ptr::null_mut()) };
        }
        if !size.is_null() {
            // SAFETY: as `buf`.
            unsafe { size.write(0) };
        }
        return 22;
    }
    // SAFETY: contracts as documented.
    unsafe {
        buf.write(core::ptr::null_mut());
        if !size.is_null() {
            size.write(0);
        }
        let mut len = 0usize;
        while *name.add(len) != 0 {
            len += 1;
        }
        let n = String::from_utf16_lossy(core::slice::from_raw_parts(name, len));
        match std::env::var(&n) {
            Ok(v) => {
                let w: Vec<u16> = v.encode_utf16().chain(core::iter::once(0)).collect();
                let p = alloc::malloc(w.len() * 2).cast::<u16>();
                if p.is_null() {
                    return 12;
                }
                core::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                buf.write(p);
                if !size.is_null() {
                    size.write(w.len());
                }
                0
            }
            Err(_) => 0,
        }
    }
}
