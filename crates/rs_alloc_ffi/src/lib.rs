//! The C ABI of mimalloc v3.7.2 (`mimalloc.h`, `mimalloc-stats.h`) on the
//! v3 core, under upstream's exact names, plus `rs_alloc_version`. The
//! header `include/rs_mimalloc.h` declares it and lists what it omits.
//!
//! The core can build `no_std`; this shell always links std, as a `no_std`
//! cdylib needs a `#[panic_handler]` of its own, which collides with std in
//! every test build. A panic across the C boundary aborts (release profile).
//!
//! Handles are checked, not trusted: a `mi_heap_t*` or `mi_theap_t*` whose
//! cookie does not match is reported (`EFAULT`) and the call does nothing
//! (or returns null / false). An out-parameter that is null or misaligned is
//! not written.

#![deny(missing_docs)]

use core::ffi::{c_char, c_int, c_long, c_void};
use core::ptr::{self, NonNull};

use rs_alloc::capi::alloc::{self, LiveBlock};
use rs_alloc::capi::arena::{self, ArenaId};
use rs_alloc::capi::free;
use rs_alloc::capi::heap::{self, HeapHandle};
use rs_alloc::capi::options::{self, OutputFun, OutputTo};
use rs_alloc::capi::prim::{self, EINVAL, ENOMEM, EOVERFLOW};
use rs_alloc::capi::process;
use rs_alloc::capi::stats::{self, MiStats};
use rs_alloc::capi::subproc::{self, SubprocId};
use rs_alloc::capi::theap;
use rs_alloc::capi::visit::{self, HeapArea};

/// `mi_heap_t`: a heap, shared by the threads that allocate from it.
pub type MiHeap = heap::MiHeap;
/// `mi_theap_t`: a thread's handle on a heap.
pub type MiTheap = theap::MiTheap;
/// `mi_heap_area_t`.
pub type MiHeapArea = HeapArea;
/// `mi_stats_t` (version 6).
pub type MiStatsT = MiStats;

/// `mi_arena_id_t`: an opaque pointer.
pub type MiArenaId = *mut c_void;

/// `mi_subproc_id_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MiSubprocId {
    /// `_mi_subproc_id`: the subprocess's address, never dereferenced.
    id: *mut c_void,
}

impl MiSubprocId {
    fn new(id: SubprocId) -> Self {
        Self { id: id.to_ptr() }
    }

    fn id(self) -> SubprocId {
        SubprocId::from_ptr(self.id)
    }
}

/// `mi_block_visit_fun`.
pub type MiBlockVisitFun = unsafe extern "C" fn(
    heap: *const MiHeap,
    area: *const MiHeapArea,
    block: *mut c_void,
    block_size: usize,
    arg: *mut c_void,
) -> bool;

/// `mi_heap_visit_fun`.
pub type MiHeapVisitFun = unsafe extern "C" fn(heap: *mut MiHeap, arg: *mut c_void) -> bool;

/// `wchar_t`.
#[cfg(windows)]
pub type WChar = u16;
/// `wchar_t`.
#[cfg(not(windows))]
pub type WChar = u32;

// ===========================================================================
// Argument checks
// ===========================================================================

/// A null or misaligned out-parameter is not caller storage: a write through
/// it is UB, so the call refuses it instead. Shape only: what a well-formed
/// pointer points at is the C caller's, as for `free`.
#[inline]
fn out_mut<T>(p: *mut T) -> *mut T {
    if p.is_null() || p.addr() & (core::mem::align_of::<T>() - 1) != 0 {
        ptr::null_mut()
    } else {
        p
    }
}

/// A null or misaligned C string is not readable input.
#[inline]
fn cstr_in<T>(p: *const T) -> *const T {
    out_mut(p.cast_mut()).cast_const()
}

/// Write `v` through `p` unless [`out_mut`] refuses it.
///
/// # Safety
/// `p` is null, misaligned, or valid for a write of `T`.
#[inline]
unsafe fn out_write<T>(p: *mut T, v: T) {
    let p = out_mut(p);
    if !p.is_null() {
        // SAFETY: a well-formed out-pointer is writable (contract).
        unsafe { p.write(v) };
    }
}

/// The heap `p` names, checked by its cookie (`EFAULT` reported if not).
///
/// # Safety
/// `p` is null or valid for reads of a heap, which is not deleted while the
/// reference is used.
#[inline]
unsafe fn heap_ref(p: *const MiHeap) -> Option<&'static MiHeap> {
    // SAFETY: the caller's contract is `heap_from_ptr`'s.
    unsafe { heap::heap_from_ptr(p) }
}

/// The theap `p` names, checked by its cookie (`EFAULT` reported if not).
///
/// # Safety
/// `p` is null or valid for reads of a theap, used on its thread and not
/// freed while the reference is used.
#[inline]
unsafe fn theap_ref(p: *const MiTheap) -> Option<&'static MiTheap> {
    // SAFETY: the caller's contract is `theap_from_ptr`'s.
    unsafe { theap::theap_from_ptr(p) }
}

/// As [`theap_ref`], but null is `None` unreported: the entries upstream
/// guards with `theap==NULL`.
///
/// # Safety
/// As [`theap_ref`].
#[inline]
unsafe fn theap_ref_or_null(p: *const MiTheap) -> Option<&'static MiTheap> {
    if p.is_null() {
        return None;
    }
    // SAFETY: forwarded.
    unsafe { theap_ref(p) }
}

/// The block `p` held for a reallocation by `f`; null for a pointer no page
/// of this allocator holds (reported).
///
/// # Safety
/// `p` as for [`LiveBlock::from_raw`].
#[inline]
unsafe fn realloc_with(
    p: *mut c_void,
    f: impl FnOnce(Option<LiveBlock>) -> *mut u8,
) -> *mut c_void {
    // SAFETY: the caller's contract.
    match unsafe { LiveBlock::from_raw_checked(p.cast()) } {
        Ok(b) => f(b).cast(),
        Err(_) => ptr::null_mut(),
    }
}

/// [`realloc_with`] in the heap `heap`; null for a heap handle that does not
/// check.
///
/// # Safety
/// As [`heap_ref`] and [`realloc_with`].
#[inline]
unsafe fn heap_realloc_with(
    heap: *mut MiHeap,
    p: *mut c_void,
    f: impl FnOnce(&'static MiHeap, Option<LiveBlock>) -> *mut u8,
) -> *mut c_void {
    // SAFETY: the caller's contracts.
    unsafe {
        let Some(h) = heap_ref(heap) else {
            return ptr::null_mut();
        };
        realloc_with(p, |b| f(h, b))
    }
}

/// [`realloc_with`] in the theap `theap`; null for a theap handle that does
/// not check.
///
/// # Safety
/// As [`theap_ref`] and [`realloc_with`].
#[inline]
unsafe fn theap_realloc_with(
    theap: *mut MiTheap,
    p: *mut c_void,
    f: impl FnOnce(&'static MiTheap, Option<LiveBlock>) -> *mut u8,
) -> *mut c_void {
    // SAFETY: the caller's contracts.
    unsafe {
        let Some(t) = theap_ref(theap) else {
            return ptr::null_mut();
        };
        realloc_with(p, |b| f(t, b))
    }
}

/// `f` of the heap `heap`; null for a heap handle that does not check.
///
/// # Safety
/// As [`heap_ref`].
#[inline(never)]
unsafe fn heap_alloc(heap: *mut MiHeap, f: impl FnOnce(&'static MiHeap) -> *mut u8) -> *mut c_void {
    // SAFETY: the caller's contract.
    unsafe { heap_ref(heap) }.map_or(ptr::null_mut(), |h| f(h).cast())
}

/// `f` of the theap `theap`; null for a theap handle that does not check.
///
/// # Safety
/// As [`theap_ref`].
#[inline]
unsafe fn theap_alloc(
    theap: *mut MiTheap,
    f: impl FnOnce(&'static MiTheap) -> *mut u8,
) -> *mut c_void {
    // SAFETY: the caller's contract.
    unsafe { theap_ref(theap) }.map_or(ptr::null_mut(), |t| f(t).cast())
}

/// The output `out` with `arg`, for the duration of one call.
///
/// # Safety
/// `out` null or a function that may be called with `arg` and a
/// NUL-terminated message during the call.
#[inline]
#[allow(clippy::single_option_map)] // one `unsafe` here, not at every caller
unsafe fn output(out: Option<OutputFun>, arg: *mut c_void) -> Option<OutputTo> {
    // SAFETY: the pair is callable for this call (contract).
    out.map(|f| unsafe { OutputTo::new(f, arg) })
}

// ===========================================================================
// Version
// ===========================================================================

/// `int mi_version(void)`: 30702, v3.7.2 compatibility.
#[unsafe(no_mangle)]
pub extern "C" fn mi_version() -> c_int {
    rs_alloc::version()
}

/// rs_alloc's own version handle: the same value under our name.
#[unsafe(no_mangle)]
pub extern "C" fn rs_alloc_version() -> c_int {
    rs_alloc::version()
}

// ===========================================================================
// Standard and extended allocation
// ===========================================================================

/// `void* mi_malloc(size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc(size: usize) -> *mut c_void {
    alloc::malloc(size).cast()
}

/// `void* mi_zalloc(size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc(size: usize) -> *mut c_void {
    alloc::zalloc(size).cast()
}

/// `void* mi_calloc(size_t count, size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_calloc(count: usize, size: usize) -> *mut c_void {
    alloc::calloc(count, size).cast()
}

/// `void* mi_mallocn(size_t count, size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_mallocn(count: usize, size: usize) -> *mut c_void {
    alloc::mallocn(count, size).cast()
}

/// `void* mi_malloc_small(size_t size)`, for `size <= MI_SMALL_SIZE_MAX`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_small(size: usize) -> *mut c_void {
    alloc::malloc_small(size).cast()
}

/// `void* mi_zalloc_small(size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc_small(size: usize) -> *mut c_void {
    alloc::zalloc_small(size).cast()
}

/// `void* mi_wmalloc_small(size_t wsize)`: `wsize` words.
#[unsafe(no_mangle)]
pub extern "C" fn mi_wmalloc_small(wsize: usize) -> *mut c_void {
    alloc::wmalloc_small(wsize).cast()
}

/// `void* mi_wzalloc_small(size_t wsize)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_wzalloc_small(wsize: usize) -> *mut c_void {
    alloc::wzalloc_small(wsize).cast()
}

/// `size_t mi_good_size(size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_good_size(size: usize) -> usize {
    alloc::good_size(size)
}

/// `void* mi_realloc(void* p, size_t newsize)`.
///
/// # Safety
/// `p` is null or a live pointer from this allocator; it is invalidated
/// when the block moves.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { alloc::realloc(p.cast(), newsize).cast() }
}

/// `void* mi_reallocn(void* p, size_t count, size_t size)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocn(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::reallocn(b, count, size)) }
}

/// `void* mi_reallocf(void* p, size_t newsize)`: frees `p` on failure.
///
/// # Safety
/// As [`mi_realloc`]; `p` is consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocf(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::reallocf(b, newsize)) }
}

/// `void* mi_expand(void* p, size_t newsize)`: in place only.
///
/// # Safety
/// As [`mi_realloc`]; the block never moves.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::expand(b, newsize)) }
}

/// `void* mi_rezalloc_sized(void* p, size_t oldsize, size_t newsize)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_sized(
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::rezalloc_sized(b, oldsize, newsize)) }
}

/// `void* mi_recalloc_sized(void* p, size_t oldcount, size_t newcount,
/// size_t size)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc_sized(
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::recalloc_sized(b, oldcount, newcount, size)) }
}

/// Deprecated `void* mi_rezalloc(void* p, size_t newsize)`: zeroes from the
/// usable size of `p`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::rezalloc(b, newsize)) }
}

/// Deprecated `void* mi_recalloc(void* p, size_t newcount, size_t size)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc(p: *mut c_void, newcount: usize, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::recalloc(b, newcount, size)) }
}

/// `char* mi_strdup(const char* s)`.
///
/// # Safety
/// `s` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_strdup(s: *const c_char) -> *mut c_char {
    // SAFETY: forwarded C contract.
    unsafe { strdup_with(s, alloc::malloc) }
}

/// `char* mi_strndup(const char* s, size_t n)`: at most `n` bytes,
/// NUL-terminated.
///
/// # Safety
/// `s` is null or readable up to `n` bytes or its NUL, whichever comes first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_strndup(s: *const c_char, n: usize) -> *mut c_char {
    // SAFETY: forwarded C contract.
    unsafe { strndup_with(s, n, alloc::malloc) }
}

/// `char* mi_realpath(const char* fname, char* resolved_name)`: the
/// canonical path, into `resolved_name` (`PATH_MAX` bytes) or a fresh block.
///
/// # Safety
/// `fname` a NUL-terminated path; `resolved_name` null or `PATH_MAX`
/// writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_realpath(
    fname: *const c_char,
    resolved_name: *mut c_char,
) -> *mut c_char {
    // SAFETY: forwarded C contract.
    unsafe { realpath_with(fname, resolved_name, alloc::malloc) }
}

/// Body of the `strdup` entries; `malloc` allocates the copy.
///
/// # Safety
/// As [`mi_strdup`].
unsafe fn strdup_with(s: *const c_char, malloc: impl FnOnce(usize) -> *mut u8) -> *mut c_char {
    let s = cstr_in(s);
    if s.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `s` is NUL-terminated (contract).
    let len = unsafe { core::ffi::CStr::from_ptr(s) }.to_bytes().len();
    let p = malloc(len + 1);
    if !p.is_null() {
        // SAFETY: `p` has `len + 1` usable bytes; `s` is readable for as
        // many, its NUL included.
        unsafe { ptr::copy_nonoverlapping(s.cast::<u8>(), p, len + 1) };
    }
    p.cast()
}

/// Body of the `strndup` entries.
///
/// # Safety
/// As [`mi_strndup`].
unsafe fn strndup_with(
    s: *const c_char,
    n: usize,
    malloc: impl FnOnce(usize) -> *mut u8,
) -> *mut c_char {
    let s = cstr_in(s);
    if s.is_null() {
        return ptr::null_mut();
    }
    let mut len = 0usize;
    // SAFETY: the reads stop at `n` or the first NUL (contract).
    while len < n && unsafe { *s.add(len) } != 0 {
        len += 1;
    }
    let Some(total) = len.checked_add(1) else {
        return ptr::null_mut();
    };
    let p = malloc(total);
    if !p.is_null() {
        // SAFETY: `p` has `len + 1` usable bytes; `s` is readable for `len`.
        unsafe {
            ptr::copy_nonoverlapping(s.cast::<u8>(), p, len);
            p.add(len).write(0);
        }
    }
    p.cast()
}

/// `PATH_MAX` (`MAX_PATH` on Windows): the size of a caller's `mi_realpath`
/// buffer. A longer canonical path is null, never an unbounded copy.
const REALPATH_MAX: usize = if cfg!(windows) { 260 } else { 4096 };

/// Body of the `realpath` entries; `malloc` allocates the result when
/// `resolved_name` is null.
///
/// # Safety
/// As [`mi_realpath`].
unsafe fn realpath_with(
    fname: *const c_char,
    resolved_name: *mut c_char,
    malloc: impl FnOnce(usize) -> *mut u8,
) -> *mut c_char {
    let fname = cstr_in(fname);
    let out = out_mut(resolved_name);
    if fname.is_null() || (!resolved_name.is_null() && out.is_null()) {
        return ptr::null_mut();
    }
    // SAFETY: `fname` is NUL-terminated (contract).
    let Ok(path) = (unsafe { core::ffi::CStr::from_ptr(fname) }).to_str() else {
        return ptr::null_mut();
    };
    let Ok(canon) = std::fs::canonicalize(path) else {
        return ptr::null_mut();
    };
    let bytes = canon.to_string_lossy().into_owned().into_bytes();
    if !out.is_null() && bytes.len() >= REALPATH_MAX {
        return ptr::null_mut();
    }
    let dst = if out.is_null() {
        malloc(bytes.len() + 1)
    } else {
        out.cast()
    };
    if dst.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `dst` has `len + 1` writable bytes: a fresh block of as many,
    // or `PATH_MAX` bytes of the caller's (contract), `len` below it.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        dst.add(bytes.len()).write(0);
    }
    dst.cast()
}

// ===========================================================================
// Free and size queries
// ===========================================================================

/// `void mi_free(void* p)`.
///
/// # Safety
/// `p` is null or a live pointer from this allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free(p: *mut c_void) {
    // SAFETY: forwarded C contract.
    unsafe { free::free(p.cast()) }
}

/// `size_t mi_usable_size(const void* p)`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_usable_size(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::usable_size(p.cast_mut().cast()) }
}

/// `size_t mi_allocated_size(const void* p)`: the block's full size.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_allocated_size(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::allocated_size(p.cast_mut().cast()) }
}

/// `void mi_free_sized(void* p, size_t size)`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_sized(p: *mut c_void, size: usize) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_sized(p.cast(), size) }
}

/// `void mi_free_small(void* p)`, for a block of `mi_*alloc_small`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_small(p: *mut c_void) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_small(p.cast()) }
}

/// `void mi_free_small_nonnull(void* p)`.
///
/// # Safety
/// As [`mi_free_small`]; `p` is not null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_small_nonnull(p: *mut c_void) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_small_nonnull(p.cast()) }
}

/// `void mi_free_small_local(void* p)`: [`mi_free_small`] (the owner thread
/// is not assumed).
///
/// # Safety
/// As [`mi_free_small`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_small_local(p: *mut c_void) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_small(p.cast()) }
}

/// `void mi_free_small_local_nonnull(void* p)`: [`mi_free_small_nonnull`].
///
/// # Safety
/// As [`mi_free_small_nonnull`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_small_local_nonnull(p: *mut c_void) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_small_nonnull(p.cast()) }
}

/// `void mi_free_sized_aligned(void* p, size_t size, size_t alignment)`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_sized_aligned(p: *mut c_void, size: usize, alignment: usize) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_sized_aligned(p.cast(), size, alignment) }
}

/// `void mi_free_aligned(void* p, size_t alignment)`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_aligned(p: *mut c_void, alignment: usize) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_aligned(p.cast(), alignment) }
}

/// `void mi_free_aligned_sized(void* p, size_t alignment, size_t size)`
/// (Microsoft's argument order).
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_aligned_sized(p: *mut c_void, alignment: usize, size: usize) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_sized_aligned(p.cast(), size, alignment) }
}

/// Deprecated `void mi_free_size(void* p, size_t size)`: [`mi_free_sized`].
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_size(p: *mut c_void, size: usize) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_sized(p.cast(), size) }
}

/// Deprecated `void mi_free_size_aligned(void* p, size_t size, size_t
/// alignment)`: [`mi_free_sized_aligned`].
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_free_size_aligned(p: *mut c_void, size: usize, alignment: usize) {
    // SAFETY: forwarded C contract.
    unsafe { free::free_sized_aligned(p.cast(), size, alignment) }
}

/// `bool mi_cfree(void* p)`: free `p` if a page of this allocator holds it.
///
/// # Safety
/// `p` is null, a live pointer from this allocator, or an address in no
/// page of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_cfree(p: *mut c_void) -> bool {
    // SAFETY: forwarded C contract.
    unsafe { free::cfree(p.cast()) }
}

/// `size_t mi_thread_id_of(const void* p)`: the owner thread of the page of
/// `p`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_thread_id_of(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::thread_id_of(p.cast_mut().cast()) }
}

// ===========================================================================
// Aligned allocation
// ===========================================================================

/// `void* mi_malloc_aligned(size_t size, size_t alignment)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    alloc::malloc_aligned(size, alignment).cast()
}

/// `void* mi_malloc_aligned_at(size_t size, size_t alignment, size_t
/// offset)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_aligned_at(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    alloc::malloc_aligned_at(size, alignment, offset).cast()
}

/// `void* mi_zalloc_aligned(size_t size, size_t alignment)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    alloc::zalloc_aligned(size, alignment).cast()
}

/// `void* mi_zalloc_aligned_at(size_t size, size_t alignment, size_t
/// offset)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_zalloc_aligned_at(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    alloc::zalloc_aligned_at(size, alignment, offset).cast()
}

/// `void* mi_calloc_aligned(size_t count, size_t size, size_t alignment)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_calloc_aligned(count: usize, size: usize, alignment: usize) -> *mut c_void {
    alloc::calloc_aligned(count, size, alignment).cast()
}

/// `void* mi_calloc_aligned_at(size_t count, size_t size, size_t alignment,
/// size_t offset)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_calloc_aligned_at(
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    alloc::calloc_aligned_at(count, size, alignment, offset).cast()
}

/// `void* mi_realloc_aligned(void* p, size_t newsize, size_t alignment)`.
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
    unsafe { realloc_with(p, |b| alloc::realloc_aligned(b, newsize, alignment)) }
}

/// `void* mi_realloc_aligned_at(void* p, size_t newsize, size_t alignment,
/// size_t offset)`.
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
        realloc_with(p, |b| {
            alloc::realloc_aligned_at(b, newsize, alignment, offset)
        })
    }
}

/// `void* mi_rezalloc_aligned_sized(void* p, size_t oldsize, size_t newsize,
/// size_t alignment)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned_sized(
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        realloc_with(p, |b| {
            alloc::rezalloc_aligned_sized(b, oldsize, newsize, alignment)
        })
    }
}

/// `void* mi_rezalloc_aligned_at_sized(void* p, size_t oldsize, size_t
/// newsize, size_t alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned_at_sized(
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        realloc_with(p, |b| {
            alloc::rezalloc_aligned_at_sized(b, oldsize, newsize, alignment, offset)
        })
    }
}

/// `void* mi_recalloc_aligned_sized(void* p, size_t oldcount, size_t
/// newcount, size_t size, size_t alignment)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned_sized(
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        realloc_with(p, |b| {
            alloc::recalloc_aligned_sized(b, oldcount, newcount, size, alignment)
        })
    }
}

/// `void* mi_recalloc_aligned_at_sized(void* p, size_t oldcount, size_t
/// newcount, size_t size, size_t alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned_at_sized(
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        realloc_with(p, |b| {
            alloc::recalloc_aligned_at_sized(b, oldcount, newcount, size, alignment, offset)
        })
    }
}

/// Deprecated `void* mi_rezalloc_aligned(void* p, size_t newsize, size_t
/// alignment)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::rezalloc_aligned(b, newsize, alignment)) }
}

/// Deprecated `void* mi_rezalloc_aligned_at(void* p, size_t newsize, size_t
/// alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned_at(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        realloc_with(p, |b| {
            alloc::rezalloc_aligned_at(b, newsize, alignment, offset)
        })
    }
}

/// Deprecated `void* mi_recalloc_aligned(void* p, size_t newcount, size_t
/// size, size_t alignment)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::recalloc_aligned(b, newcount, size, alignment)) }
}

/// Deprecated `void* mi_recalloc_aligned_at(void* p, size_t newcount,
/// size_t size, size_t alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_realloc`].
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
        realloc_with(p, |b| {
            alloc::recalloc_aligned_at(b, newcount, size, alignment, offset)
        })
    }
}

// ===========================================================================
// Allocation with the usable size
// ===========================================================================

/// Write the usable size of a fresh block, which upstream leaves unwritten
/// on failure.
///
/// # Safety
/// As [`out_write`].
#[inline]
unsafe fn usable_out(r: (*mut u8, usize), usable_size: *mut usize) -> *mut c_void {
    if !r.0.is_null() {
        // SAFETY: forwarded contract.
        unsafe { out_write(usable_size, r.1) };
    }
    r.0.cast()
}

/// `void* mi_umalloc(size_t size, size_t* usable_size)`.
///
/// # Safety
/// `usable_size` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_umalloc(size: usize, usable_size: *mut usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { usable_out(alloc::umalloc(size), usable_size) }
}

/// `void* mi_uzalloc(size_t size, size_t* usable_size)`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_uzalloc(size: usize, usable_size: *mut usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { usable_out(alloc::uzalloc(size), usable_size) }
}

/// `void* mi_ucalloc(size_t count, size_t size, size_t* usable_size)`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_ucalloc(
    count: usize,
    size: usize,
    usable_size: *mut usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { usable_out(alloc::ucalloc(count, size), usable_size) }
}

/// `void* mi_umalloc_small(size_t size, size_t* usable_size)`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_umalloc_small(size: usize, usable_size: *mut usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { usable_out(alloc::umalloc_small(size), usable_size) }
}

/// `void* mi_uzalloc_small(size_t size, size_t* usable_size)`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_uzalloc_small(size: usize, usable_size: *mut usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { usable_out(alloc::uzalloc_small(size), usable_size) }
}

/// `void* mi_umalloc_aligned(size_t size, size_t alignment, size_t*
/// usable_size)`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_umalloc_aligned(
    size: usize,
    alignment: usize,
    usable_size: *mut usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { usable_out(alloc::umalloc_aligned(size, alignment), usable_size) }
}

/// `void* mi_uzalloc_aligned(size_t size, size_t alignment, size_t*
/// usable_size)`.
///
/// # Safety
/// As [`mi_umalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_uzalloc_aligned(
    size: usize,
    alignment: usize,
    usable_size: *mut usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { usable_out(alloc::uzalloc_aligned(size, alignment), usable_size) }
}

/// `void* mi_urealloc(void* p, size_t newsize, size_t* usable_size_pre,
/// size_t* usable_size_post)`.
///
/// # Safety
/// As [`mi_realloc`]; the out-pointers null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_urealloc(
    p: *mut c_void,
    newsize: usize,
    usable_size_pre: *mut usize,
    usable_size_post: *mut usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        realloc_with(p, |b| {
            let (q, sizes) = alloc::urealloc(b, newsize);
            out_write(usable_size_pre, sizes.pre);
            if let Some(post) = sizes.post {
                out_write(usable_size_post, post);
            }
            q
        })
    }
}

/// `void* mi_urealloc_aligned(void* p, size_t newsize, size_t alignment,
/// size_t* usable_size_pre, size_t* usable_size_post)`.
///
/// # Safety
/// As [`mi_urealloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_urealloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    usable_size_pre: *mut usize,
    usable_size_post: *mut usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        realloc_with(p, |b| {
            let (q, pre, post) = alloc::urealloc_aligned(b, newsize, alignment);
            out_write(usable_size_pre, pre);
            out_write(usable_size_post, post);
            q
        })
    }
}

/// `void mi_ufree(void* p, size_t* usable_size)`.
///
/// # Safety
/// As [`mi_free`]; `usable_size` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_ufree(p: *mut c_void, usable_size: *mut usize) {
    // SAFETY: forwarded C contract.
    unsafe {
        let n = free::ufree(p.cast());
        out_write(usable_size, n);
    }
}

// ===========================================================================
// POSIX, BSD and Microsoft (alloc-posix.c)
// ===========================================================================

/// `size_t mi_malloc_size(const void* p)`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_malloc_size(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::usable_size(p.cast_mut().cast()) }
}

/// `size_t mi_malloc_usable_size(const void* p)`.
///
/// # Safety
/// As [`mi_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_malloc_usable_size(p: *const c_void) -> usize {
    // SAFETY: forwarded C contract.
    unsafe { free::usable_size(p.cast_mut().cast()) }
}

/// `size_t mi_malloc_good_size(size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_malloc_good_size(size: usize) -> usize {
    alloc::good_size(size)
}

/// EINVAL, out of line: LLVM lays a `#[cold]` call away from the straight
/// success path.
#[cold]
#[inline(never)]
fn einval() -> c_int {
    EINVAL
}

/// ENOMEM, out of line, as [`einval`].
#[cold]
#[inline(never)]
fn enomem() -> c_int {
    ENOMEM
}

/// `int mi_posix_memalign(void** p, size_t alignment, size_t size)`: 0,
/// `EINVAL` or `ENOMEM`.
///
/// # Safety
/// `out` is null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_posix_memalign(
    out: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> c_int {
    // SAFETY: forwarded C contract.
    unsafe { posix_memalign_impl(out, alignment, size) }
}

/// The body of [`mi_posix_memalign`], callable from Rust so the override's
/// `posix_memalign` export is this code rather than a cross-crate call.
///
/// # Safety
/// As [`mi_posix_memalign`].
#[inline]
pub unsafe fn posix_memalign_impl(out: *mut *mut c_void, alignment: usize, size: usize) -> c_int {
    // The lower bound first makes the power-of-two test a single `and`.
    let out = out_mut(out);
    if out.is_null() || alignment < core::mem::size_of::<*mut c_void>() {
        return einval();
    }
    if alignment & (alignment - 1) != 0 {
        return einval();
    }
    let q = alloc::malloc_aligned(size, alignment);
    if q.is_null() && size != 0 {
        return enomem();
    }
    // SAFETY: a well-formed out-pointer is writable (contract).
    unsafe { out.write(q.cast()) };
    0
}

/// `void* mi_memalign(size_t alignment, size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_memalign(alignment: usize, size: usize) -> *mut c_void {
    alloc::malloc_aligned(size, alignment).cast()
}

/// `void* mi_valloc(size_t size)`: page-aligned.
#[unsafe(no_mangle)]
pub extern "C" fn mi_valloc(size: usize) -> *mut c_void {
    alloc::malloc_aligned(size, rs_alloc::capi::os::os_page_size()).cast()
}

/// `void* mi_pvalloc(size_t size)`: page-aligned, whole pages.
#[unsafe(no_mangle)]
pub extern "C" fn mi_pvalloc(size: usize) -> *mut c_void {
    pvalloc_impl(size)
}

/// The body of [`mi_pvalloc`], for the override's `pvalloc` exports.
#[inline]
pub fn pvalloc_impl(size: usize) -> *mut c_void {
    let psize = rs_alloc::capi::os::os_page_size();
    if size >= usize::MAX - psize {
        prim::set_errno(ENOMEM);
        return ptr::null_mut();
    }
    alloc::malloc_aligned(rs_alloc::capi::os::page_align_up(size), psize).cast()
}

/// `void* mi_aligned_alloc(size_t alignment, size_t size)` (C11 order).
#[unsafe(no_mangle)]
pub extern "C" fn mi_aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    alloc::malloc_aligned(size, alignment).cast()
}

/// `void* mi_reallocarray(void* p, size_t count, size_t size)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocarray(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { realloc_with(p, |b| alloc::reallocn(b, count, size)) }
}

/// `int mi_reallocarr(void* ptrp, size_t count, size_t size)` (NetBSD): 0,
/// `EINVAL`, `EOVERFLOW` or `ENOMEM`, also set in errno.
///
/// # Safety
/// `ptrp` is null or valid to read and write a pointer, which is as for
/// [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reallocarr(ptrp: *mut c_void, count: usize, size: usize) -> c_int {
    let fail = |e: c_int| {
        prim::set_errno(e);
        e
    };
    let slot: *mut *mut c_void = out_mut(ptrp.cast());
    if slot.is_null() {
        return fail(EINVAL);
    }
    let Some(total) = count.checked_mul(size) else {
        return fail(EOVERFLOW);
    };
    // SAFETY: `slot` is readable and writable, and the block it holds as for
    // `mi_realloc` (contract).
    unsafe {
        if total == 0 {
            free::free(slot.read().cast());
            slot.write(ptr::null_mut());
            return 0;
        }
        let q = mi_realloc(slot.read(), total);
        if q.is_null() {
            return fail(ENOMEM);
        }
        slot.write(q);
    }
    0
}

/// `void* mi__expand(void* p, size_t newsize)` (Microsoft): [`mi_expand`],
/// with errno `ENOMEM` on failure.
///
/// # Safety
/// As [`mi_expand`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi__expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    let q = unsafe { mi_expand(p, newsize) };
    if q.is_null() {
        prim::set_errno(ENOMEM);
    }
    q
}

/// `wchar_t* mi_wcsdup(const wchar_t* s)`.
///
/// # Safety
/// `s` is null or a NUL-terminated wide string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_wcsdup(s: *const WChar) -> *mut WChar {
    let s = cstr_in(s);
    if s.is_null() {
        return ptr::null_mut();
    }
    let mut len = 0usize;
    // SAFETY: `s` is NUL-terminated (contract).
    while unsafe { *s.add(len) } != 0 {
        len += 1;
    }
    let Some(size) = (len + 1)
        .checked_mul(core::mem::size_of::<WChar>())
        .filter(|&n| isize::try_from(n).is_ok())
    else {
        prim::set_errno(ENOMEM);
        return ptr::null_mut();
    };
    let p = alloc::malloc(size).cast::<WChar>();
    if !p.is_null() {
        // SAFETY: `p` has `len + 1` wide characters; `s` is readable for as
        // many, its NUL included.
        unsafe { ptr::copy_nonoverlapping(s, p, len + 1) };
    }
    p
}

/// `unsigned char* mi_mbsdup(const unsigned char* s)`: [`mi_strdup`].
///
/// # Safety
/// As [`mi_strdup`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_mbsdup(s: *const u8) -> *mut u8 {
    // SAFETY: forwarded C contract.
    unsafe { mi_strdup(s.cast()).cast() }
}

/// `int mi_dupenv_s(char** buf, size_t* size, const char* name)`
/// (Microsoft): a copy of the variable `name` in `*buf` (null if unset).
///
/// # Safety
/// `buf` and `size` null or valid to write; `name` null or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_dupenv_s(
    buf: *mut *mut c_char,
    size: *mut usize,
    name: *const c_char,
) -> c_int {
    // SAFETY: forwarded C contract.
    unsafe { out_write(size, 0) };
    let buf = out_mut(buf);
    let name = cstr_in(name);
    if buf.is_null() || name.is_null() {
        return EINVAL;
    }
    // SAFETY: `name` is NUL-terminated (contract).
    let name = unsafe { core::ffi::CStr::from_ptr(name) };
    let value = name.to_str().ok().and_then(std::env::var_os);
    let Some(value) = value else {
        // SAFETY: `buf` is writable (contract).
        unsafe { buf.write(ptr::null_mut()) };
        return 0;
    };
    let bytes = value.as_encoded_bytes();
    let p = alloc::malloc(bytes.len() + 1);
    // SAFETY: `buf` is writable (contract); `p`, when not null, has
    // `len + 1` usable bytes.
    unsafe {
        buf.write(p.cast());
        if p.is_null() {
            return ENOMEM;
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        p.add(bytes.len()).write(0);
        out_write(size, bytes.len() + 1);
    }
    0
}

/// `int mi_wdupenv_s(wchar_t** buf, size_t* size, const wchar_t* name)`
/// (Microsoft): `EINVAL` but on Windows, as upstream.
///
/// # Safety
/// As [`mi_dupenv_s`], with wide strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_wdupenv_s(
    buf: *mut *mut WChar,
    size: *mut usize,
    name: *const WChar,
) -> c_int {
    // SAFETY: forwarded C contract.
    unsafe { out_write(size, 0) };
    let buf = out_mut(buf);
    let name = cstr_in(name);
    if buf.is_null() || name.is_null() {
        return EINVAL;
    }
    #[cfg(not(windows))]
    {
        // SAFETY: `buf` is writable (contract).
        unsafe { buf.write(ptr::null_mut()) };
        EINVAL
    }
    #[cfg(windows)]
    // SAFETY: `name` is NUL-terminated and `buf` writable (contract); `p`,
    // when not null, has room for the copy.
    unsafe {
        let mut len = 0usize;
        while *name.add(len) != 0 {
            len += 1;
        }
        let n = String::from_utf16_lossy(core::slice::from_raw_parts(name, len));
        let Ok(v) = std::env::var(&n) else {
            buf.write(ptr::null_mut());
            return 0;
        };
        let w: Vec<u16> = v.encode_utf16().chain(core::iter::once(0)).collect();
        let p = alloc::malloc(w.len() * 2).cast::<u16>();
        buf.write(p);
        if p.is_null() {
            return ENOMEM;
        }
        ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        out_write(size, w.len());
        0
    }
}

/// `void* mi_aligned_recalloc(void* p, size_t newcount, size_t size, size_t
/// alignment)` (Microsoft).
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_aligned_recalloc(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { mi_recalloc_aligned(p, newcount, size, alignment) }
}

/// `void* mi_aligned_offset_recalloc(void* p, size_t newcount, size_t size,
/// size_t alignment, size_t offset)` (Microsoft).
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_aligned_offset_recalloc(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { mi_recalloc_aligned_at(p, newcount, size, alignment, offset) }
}

// ===========================================================================
// C++ `new` semantics: out of memory collects once, retries, then reports
// and aborts (upstream calls `std::get_new_handler` instead).
// ===========================================================================

/// Out of memory in a `new` that cannot be retried: report and abort.
#[cold]
#[inline(never)]
fn new_fail() -> ! {
    options::error_message(ENOMEM, "out of memory in 'new'\n");
    std::process::abort()
}

/// A `new` ran out of memory: collect, retry `alloc` once, abort if that
/// fails too.
#[cold]
#[inline(never)]
fn new_retry(alloc: impl FnOnce() -> *mut u8) -> *mut u8 {
    process::collect(true);
    let p = alloc();
    if p.is_null() {
        new_fail();
    }
    p
}

/// `void* mi_new(size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new(size: usize) -> *mut c_void {
    new_impl(size)
}

/// The body of [`mi_new`], for the override's `operator new` exports: the
/// success path is allocate, test, return, the retry out of line.
#[inline]
pub fn new_impl(size: usize) -> *mut c_void {
    let p = alloc::malloc(size);
    if p.is_null() {
        new_retry(|| alloc::malloc(size))
    } else {
        p
    }
    .cast()
}

/// `void* mi_new_nothrow(size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_nothrow(size: usize) -> *mut c_void {
    alloc::malloc(size).cast()
}

/// `void* mi_new_aligned(size_t size, size_t alignment)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_aligned(size: usize, alignment: usize) -> *mut c_void {
    new_aligned_impl(size, alignment)
}

/// The body of [`mi_new_aligned`], for the override's aligned `operator
/// new` exports.
#[inline]
pub fn new_aligned_impl(size: usize, alignment: usize) -> *mut c_void {
    let p = alloc::malloc_aligned(size, alignment);
    if p.is_null() {
        new_retry(|| alloc::malloc_aligned(size, alignment))
    } else {
        p
    }
    .cast()
}

/// `void* mi_new_aligned_nothrow(size_t size, size_t alignment)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_aligned_nothrow(size: usize, alignment: usize) -> *mut c_void {
    alloc::malloc_aligned(size, alignment).cast()
}

/// `void* mi_new_n(size_t count, size_t size)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_new_n(count: usize, size: usize) -> *mut c_void {
    match count.checked_mul(size) {
        Some(total) => new_impl(total),
        None => new_fail(),
    }
}

/// `void* mi_new_realloc(void* p, size_t newsize)`.
///
/// # Safety
/// As [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_new_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract; a failed realloc leaves `p` live.
    let q = unsafe { mi_realloc(p, newsize) };
    if q.is_null() {
        // SAFETY: as above.
        return new_retry(|| unsafe { mi_realloc(p, newsize) }.cast()).cast();
    }
    q
}

/// `void* mi_new_reallocn(void* p, size_t newcount, size_t size)`.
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
        None => new_fail(),
    }
}

/// `void* mi_heap_alloc_new(mi_heap_t* heap, size_t size)`.
///
/// # Safety
/// `heap` is null or valid for reads of a heap that is not deleted during
/// the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_alloc_new(heap: *mut MiHeap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    let Some(h) = (unsafe { heap_ref(heap) }) else {
        new_fail();
    };
    let p = alloc::heap_malloc(h, size);
    if p.is_null() {
        new_retry(|| alloc::heap_malloc(h, size))
    } else {
        p
    }
    .cast()
}

/// `void* mi_heap_alloc_new_n(mi_heap_t* heap, size_t count, size_t size)`.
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
        None => new_fail(),
    }
}

/// `void* mi_theap_alloc_new(mi_theap_t* theap, size_t size)`.
///
/// # Safety
/// `theap` is null or valid for reads of a theap of the calling thread that
/// is not freed during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_alloc_new(theap: *mut MiTheap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    let Some(t) = (unsafe { theap_ref(theap) }) else {
        new_fail();
    };
    let p = alloc::theap_malloc(t, size);
    if p.is_null() {
        new_retry(|| alloc::theap_malloc(t, size))
    } else {
        p
    }
    .cast()
}

/// `void* mi_theap_alloc_new_n(mi_theap_t* theap, size_t count, size_t
/// size)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_alloc_new_n(
    theap: *mut MiTheap,
    count: usize,
    size: usize,
) -> *mut c_void {
    match count.checked_mul(size) {
        // SAFETY: forwarded C contract.
        Some(total) => unsafe { mi_theap_alloc_new(theap, total) },
        None => new_fail(),
    }
}

/// `void* mi_theap_alloc_new_nothrow(mi_theap_t* theap, size_t size)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_alloc_new_nothrow(
    theap: *mut MiTheap,
    size: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_malloc(t, size)) }
}

// ===========================================================================
// Heaps
// ===========================================================================

/// `mi_heap_t* mi_heap_new(void)`: null when out of memory.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_new() -> *mut MiHeap {
    HeapHandle::new().map_or(ptr::null_mut(), |h| h.into_raw().as_ptr())
}

/// `mi_heap_t* mi_heap_new_qsbr(void)` (`mimalloc/qsbr.h`): null, reported
/// as `ENOSYS`, as upstream built without QSBR.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_new_qsbr() -> *mut MiHeap {
    /// `ENOSYS`: 78 on Apple and the BSDs, 40 on Windows, 38 elsewhere.
    const ENOSYS: i32 = if cfg!(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        78
    } else if cfg!(windows) {
        40
    } else {
        38
    };
    options::error_message(
        ENOSYS,
        "mi_heap_new_qsbr requires a build with QSBR support\n",
    );
    ptr::null_mut()
}

/// `mi_heap_t* mi_heap_new_in_arena(mi_arena_id_t arena_id)`: a heap that
/// allocates from that arena alone; null (`EINVAL`) for an id that names no
/// arena of the calling thread's subprocess.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_new_in_arena(arena_id: MiArenaId) -> *mut MiHeap {
    heap::heap_new_in_arena(ArenaId::from_ptr(arena_id))
        .map_or(ptr::null_mut(), |h| h.into_raw().as_ptr())
}

/// `void mi_heap_delete(mi_heap_t* heap)`: its live blocks move to the main
/// heap. A main heap is refused with a warning.
///
/// # Safety
/// `heap` is null or valid for reads of a heap; a heap it names came from
/// [`mi_heap_new`] and is not used once deleted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_delete(heap: *mut MiHeap) {
    // SAFETY: forwarded C contract.
    if let Some(h) = unsafe { HeapHandle::from_raw(heap) } {
        h.delete();
    }
}

/// `void mi_heap_destroy(mi_heap_t* heap)`: frees every block of the heap.
///
/// # Safety
/// As [`mi_heap_delete`]; no block of the heap is used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_destroy(heap: *mut MiHeap) {
    // SAFETY: forwarded C contract.
    unsafe {
        if let Some(h) = HeapHandle::from_raw(heap) {
            h.destroy();
        }
    }
}

/// `mi_heap_t* mi_heap_main(void)`: the main heap of the calling thread's
/// subprocess.
#[unsafe(no_mangle)]
pub extern "C" fn mi_heap_main() -> *mut MiHeap {
    ptr::from_ref(heap::heap_main()).cast_mut()
}

/// `mi_heap_t* mi_heap_of(const void* p)`: the heap of the page of `p`;
/// null outside the allocator's pages.
///
/// # Safety
/// `p` is null, outside the allocator's pages, or a live block's.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_of(p: *const c_void) -> *mut MiHeap {
    // SAFETY: forwarded C contract.
    unsafe { heap::heap_of(p.cast()) }.map_or(ptr::null_mut(), NonNull::as_ptr)
}

/// `bool mi_heap_contains(const mi_heap_t* heap, const void* p)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`mi_heap_of`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_contains(heap: *const MiHeap, p: *const c_void) -> bool {
    // SAFETY: forwarded C contract.
    unsafe { heap_ref(heap).is_some_and(|h| heap::heap_contains(h, p.cast())) }
}

/// `bool mi_any_heap_contains(const void* p)`: a page of this allocator
/// holds `p`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_any_heap_contains(p: *const c_void) -> bool {
    heap::any_heap_contains(p.cast())
}

/// Deprecated `bool mi_check_owned(const void* p)`: [`mi_any_heap_contains`].
#[unsafe(no_mangle)]
pub extern "C" fn mi_check_owned(p: *const c_void) -> bool {
    heap::any_heap_contains(p.cast())
}

/// Deprecated `bool mi_is_in_heap_region(const void* p)`:
/// [`mi_any_heap_contains`].
#[unsafe(no_mangle)]
pub extern "C" fn mi_is_in_heap_region(p: *const c_void) -> bool {
    heap::any_heap_contains(p.cast())
}

/// `void mi_heap_collect(mi_heap_t* heap, bool force)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_collect(heap: *mut MiHeap, force: bool) {
    // SAFETY: forwarded C contract.
    if let Some(h) = unsafe { heap_ref(heap) } {
        heap::heap_collect(h, force);
    }
}

/// `void mi_thread_heap_release(mi_heap_t* heap)`: the calling thread
/// allocates from the heap no more (its blocks can still be freed).
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_thread_heap_release(heap: *mut MiHeap) {
    // SAFETY: forwarded C contract.
    if let Some(h) = unsafe { heap_ref(heap) } {
        heap::thread_heap_release(h);
    }
}

/// `void mi_heap_set_numa_affinity(mi_heap_t* heap, int numa_node)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_set_numa_affinity(heap: *mut MiHeap, numa_node: c_int) {
    // SAFETY: forwarded C contract.
    if let Some(h) = unsafe { heap_ref(heap) } {
        heap::heap_set_numa_affinity(h, numa_node);
    }
}

/// `void mi_heap_set_debug_fill_preserve(mi_heap_t* heap, size_t
/// preserve)`: checks the handle only, as the core does not fill blocks.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_set_debug_fill_preserve(heap: *mut MiHeap, preserve: usize) {
    let _ = preserve;
    // SAFETY: forwarded C contract.
    let _ = unsafe { heap_ref(heap) };
}

/// `mi_theap_t* mi_heap_get_theap(mi_heap_t* heap)`: the calling thread's
/// theap of the heap, made on first use; null when out of memory or the
/// heap is released or deleted.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_get_theap(heap: *mut MiHeap) -> *mut MiTheap {
    // SAFETY: forwarded C contract.
    unsafe { heap_ref(heap) }
        .and_then(heap::heap_get_theap)
        .map_or(ptr::null_mut(), NonNull::as_ptr)
}

/// Deprecated `mi_theap_t* mi_heap_theap(mi_heap_t* heap)`:
/// [`mi_heap_get_theap`].
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_theap(heap: *mut MiHeap) -> *mut MiTheap {
    // SAFETY: forwarded C contract.
    unsafe { mi_heap_get_theap(heap) }
}

/// `bool mi_unsafe_heap_page_is_under_utilized(mi_heap_t* heap, void* p,
/// size_t perc_threshold)`.
///
/// # Safety
/// `heap` null or as for [`mi_heap_alloc_new`]; `p` null, outside the
/// allocator's pages, or in a page only the calling thread accesses.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_unsafe_heap_page_is_under_utilized(
    heap: *mut MiHeap,
    p: *mut c_void,
    perc_threshold: usize,
) -> bool {
    // SAFETY: forwarded C contract.
    unsafe {
        let h = if heap.is_null() {
            None
        } else {
            match heap_ref(heap) {
                Some(h) => Some(h),
                None => return false,
            }
        };
        heap::unsafe_heap_page_is_under_utilized(h, p.cast_const().cast(), perc_threshold)
    }
}

/// `void* mi_heap_malloc(mi_heap_t* heap, size_t size)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc(heap: *mut MiHeap, size: usize) -> *mut c_void {
    if let Some(p) = heap::heap_malloc_zero_cached(heap, size, false) {
        return p.cast();
    }
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_malloc(h, size)) }
}

/// `void* mi_heap_zalloc(mi_heap_t* heap, size_t size)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc(heap: *mut MiHeap, size: usize) -> *mut c_void {
    if let Some(p) = heap::heap_malloc_zero_cached(heap, size, true) {
        return p.cast();
    }
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_zalloc(h, size)) }
}

/// `void* mi_heap_calloc(mi_heap_t* heap, size_t count, size_t size)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
) -> *mut c_void {
    if let Some(p) = heap::heap_malloc_zero_cached(heap, count.saturating_mul(size), true) {
        return p.cast();
    }
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_calloc(h, count, size)) }
}

/// `void* mi_heap_mallocn(mi_heap_t* heap, size_t count, size_t size)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_mallocn(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_mallocn(h, count, size)) }
}

/// `void* mi_heap_malloc_small(mi_heap_t* heap, size_t size)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_small(heap: *mut MiHeap, size: usize) -> *mut c_void {
    if let Some(p) = heap::heap_malloc_zero_cached(heap, size, false) {
        return p.cast();
    }
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_malloc_small(h, size)) }
}

/// `void* mi_heap_zalloc_small(mi_heap_t* heap, size_t size)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_small(heap: *mut MiHeap, size: usize) -> *mut c_void {
    if let Some(p) = heap::heap_malloc_zero_cached(heap, size, true) {
        return p.cast();
    }
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_zalloc_small(h, size)) }
}

/// `void* mi_heap_malloc_aligned(mi_heap_t* heap, size_t size, size_t
/// alignment)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_aligned(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_malloc_aligned(h, size, alignment)) }
}

/// `void* mi_heap_malloc_aligned_at(mi_heap_t* heap, size_t size, size_t
/// alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_aligned_at(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        heap_alloc(heap, |h| {
            alloc::heap_malloc_aligned_at(h, size, alignment, offset)
        })
    }
}

/// `void* mi_heap_zalloc_aligned(mi_heap_t* heap, size_t size, size_t
/// alignment)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_aligned(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { heap_alloc(heap, |h| alloc::heap_zalloc_aligned(h, size, alignment)) }
}

/// `void* mi_heap_zalloc_aligned_at(mi_heap_t* heap, size_t size, size_t
/// alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_aligned_at(
    heap: *mut MiHeap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        heap_alloc(heap, |h| {
            alloc::heap_zalloc_aligned_at(h, size, alignment, offset)
        })
    }
}

/// `void* mi_heap_calloc_aligned(mi_heap_t* heap, size_t count, size_t
/// size, size_t alignment)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc_aligned(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        heap_alloc(heap, |h| {
            alloc::heap_calloc_aligned(h, count, size, alignment)
        })
    }
}

/// `void* mi_heap_calloc_aligned_at(mi_heap_t* heap, size_t count, size_t
/// size, size_t alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc_aligned_at(
    heap: *mut MiHeap,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe {
        heap_alloc(heap, |h| {
            alloc::heap_calloc_aligned_at(h, count, size, alignment, offset)
        })
    }
}

/// `char* mi_heap_strdup(mi_heap_t* heap, const char* s)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`mi_strdup`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_strdup(heap: *mut MiHeap, s: *const c_char) -> *mut c_char {
    // SAFETY: forwarded C contracts.
    unsafe {
        let Some(h) = heap_ref(heap) else {
            return ptr::null_mut();
        };
        strdup_with(s, |n| alloc::heap_malloc(h, n))
    }
}

/// `char* mi_heap_strndup(mi_heap_t* heap, const char* s, size_t n)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`mi_strndup`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_strndup(
    heap: *mut MiHeap,
    s: *const c_char,
    n: usize,
) -> *mut c_char {
    // SAFETY: forwarded C contracts.
    unsafe {
        let Some(h) = heap_ref(heap) else {
            return ptr::null_mut();
        };
        strndup_with(s, n, |m| alloc::heap_malloc(h, m))
    }
}

/// `char* mi_heap_realpath(mi_heap_t* heap, const char* fname, char*
/// resolved_name)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`mi_realpath`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_realpath(
    heap: *mut MiHeap,
    fname: *const c_char,
    resolved_name: *mut c_char,
) -> *mut c_char {
    // SAFETY: forwarded C contracts.
    unsafe {
        let Some(h) = heap_ref(heap) else {
            return ptr::null_mut();
        };
        realpath_with(fname, resolved_name, |n| alloc::heap_malloc(h, n))
    }
}

/// `void* mi_heap_realloc(mi_heap_t* heap, void* p, size_t newsize)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_realloc(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe { heap_realloc_with(heap, p, |h, b| alloc::heap_realloc(h, b, newsize)) }
}

/// `void* mi_heap_reallocn(mi_heap_t* heap, void* p, size_t count, size_t
/// size)`.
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
    // SAFETY: forwarded C contracts.
    unsafe { heap_realloc_with(heap, p, |h, b| alloc::heap_reallocn(h, b, count, size)) }
}

/// `void* mi_heap_reallocf(mi_heap_t* heap, void* p, size_t newsize)`.
///
/// # Safety
/// As [`mi_heap_realloc`]; `p` is consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_reallocf(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe { heap_realloc_with(heap, p, |h, b| alloc::heap_reallocf(h, b, newsize)) }
}

/// `void* mi_heap_rezalloc_sized(mi_heap_t* heap, void* p, size_t oldsize,
/// size_t newsize)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_sized(
    heap: *mut MiHeap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_rezalloc_sized(h, b, oldsize, newsize)
        })
    }
}

/// `void* mi_heap_recalloc_sized(mi_heap_t* heap, void* p, size_t oldcount,
/// size_t newcount, size_t size)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_sized(
    heap: *mut MiHeap,
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_recalloc_sized(h, b, oldcount, newcount, size)
        })
    }
}

/// Deprecated `void* mi_heap_rezalloc(mi_heap_t* heap, void* p, size_t
/// newsize)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe { heap_realloc_with(heap, p, |h, b| alloc::heap_rezalloc(h, b, newsize)) }
}

/// Deprecated `void* mi_heap_recalloc(mi_heap_t* heap, void* p, size_t
/// newcount, size_t size)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc(
    heap: *mut MiHeap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe { heap_realloc_with(heap, p, |h, b| alloc::heap_recalloc(h, b, newcount, size)) }
}

/// `void* mi_heap_realloc_aligned(mi_heap_t* heap, void* p, size_t newsize,
/// size_t alignment)`.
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
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_realloc_aligned(h, b, newsize, alignment)
        })
    }
}

/// `void* mi_heap_realloc_aligned_at(mi_heap_t* heap, void* p, size_t
/// newsize, size_t alignment, size_t offset)`.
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
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_realloc_aligned_at(h, b, newsize, alignment, offset)
        })
    }
}

/// `void* mi_heap_rezalloc_aligned_sized(mi_heap_t* heap, void* p, size_t
/// oldsize, size_t newsize, size_t alignment)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned_sized(
    heap: *mut MiHeap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_rezalloc_aligned_sized(h, b, oldsize, newsize, alignment)
        })
    }
}

/// `void* mi_heap_rezalloc_aligned_at_sized(mi_heap_t* heap, void* p,
/// size_t oldsize, size_t newsize, size_t alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned_at_sized(
    heap: *mut MiHeap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_rezalloc_aligned_at_sized(h, b, oldsize, newsize, alignment, offset)
        })
    }
}

/// `void* mi_heap_recalloc_aligned_sized(mi_heap_t* heap, void* p, size_t
/// oldcount, size_t newcount, size_t size, size_t alignment)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned_sized(
    heap: *mut MiHeap,
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_recalloc_aligned_sized(h, b, oldcount, newcount, size, alignment)
        })
    }
}

/// `void* mi_heap_recalloc_aligned_at_sized(mi_heap_t* heap, void* p,
/// size_t oldcount, size_t newcount, size_t size, size_t alignment, size_t
/// offset)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned_at_sized(
    heap: *mut MiHeap,
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_recalloc_aligned_at_sized(h, b, oldcount, newcount, size, alignment, offset)
        })
    }
}

/// Deprecated `void* mi_heap_rezalloc_aligned(mi_heap_t* heap, void* p,
/// size_t newsize, size_t alignment)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_rezalloc_aligned(h, b, newsize, alignment)
        })
    }
}

/// Deprecated `void* mi_heap_rezalloc_aligned_at(mi_heap_t* heap, void* p,
/// size_t newsize, size_t alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned_at(
    heap: *mut MiHeap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_rezalloc_aligned_at(h, b, newsize, alignment, offset)
        })
    }
}

/// Deprecated `void* mi_heap_recalloc_aligned(mi_heap_t* heap, void* p,
/// size_t newcount, size_t size, size_t alignment)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned(
    heap: *mut MiHeap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_recalloc_aligned(h, b, newcount, size, alignment)
        })
    }
}

/// Deprecated `void* mi_heap_recalloc_aligned_at(mi_heap_t* heap, void* p,
/// size_t newcount, size_t size, size_t alignment, size_t offset)`.
///
/// # Safety
/// As [`mi_heap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned_at(
    heap: *mut MiHeap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        heap_realloc_with(heap, p, |h, b| {
            alloc::heap_recalloc_aligned_at(h, b, newcount, size, alignment, offset)
        })
    }
}

// ===========================================================================
// Visitors
// ===========================================================================

/// `bool mi_heap_visit_blocks(mi_heap_t* heap, bool visit_blocks,
/// mi_block_visit_fun* visitor, void* arg)`: every page of the heap, those
/// of other threads included.
///
/// # Safety
/// As [`mi_heap_alloc_new`]; `visitor` null or a function that may be
/// called with `arg`. Upstream's contract: no other thread allocates in the
/// heap or frees a block of it during the visit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_visit_blocks(
    heap: *mut MiHeap,
    visit_blocks: bool,
    visitor: Option<MiBlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    let Some(vf) = visitor else { return false };
    // SAFETY: forwarded C contracts: the heap is left alone by the other
    // threads, and `vf` is callable with `arg`.
    unsafe {
        let Some(h) = heap_ref(heap) else {
            return false;
        };
        visit::heap_visit_blocks_all(h, visit_blocks, &mut |h, area, block, size| {
            vf(h, area, block.cast(), size, arg)
        })
    }
}

/// `bool mi_heap_visit_abandoned_blocks(mi_heap_t* heap, bool visit_blocks,
/// mi_block_visit_fun* visitor, void* arg)`.
///
/// # Safety
/// As [`mi_heap_visit_blocks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_visit_abandoned_blocks(
    heap: *mut MiHeap,
    visit_blocks: bool,
    visitor: Option<MiBlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    let Some(vf) = visitor else { return false };
    // SAFETY: forwarded C contracts.
    unsafe {
        let Some(h) = heap_ref(heap) else {
            return false;
        };
        visit::heap_visit_abandoned_blocks(h, visit_blocks, &mut |h, area, block, size| {
            vf(h, area, block.cast(), size, arg)
        })
    }
}

/// Deprecated `bool mi_theap_visit_blocks(const mi_theap_t* theap, bool
/// visit_blocks, mi_block_visit_fun* visitor, void* arg)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`]; `visitor` as for [`mi_heap_visit_blocks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_visit_blocks(
    theap: *const MiTheap,
    visit_blocks: bool,
    visitor: Option<MiBlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    let Some(vf) = visitor else { return false };
    // SAFETY: forwarded C contracts.
    unsafe {
        let Some(t) = theap_ref(theap) else {
            return false;
        };
        visit::theap_visit_blocks(t, visit_blocks, &mut |h, area, block, size| {
            vf(h, area, block.cast(), size, arg)
        })
    }
}

/// `bool mi_subproc_visit_heaps(mi_subproc_id_t subproc, mi_heap_visit_fun*
/// visitor, void* arg)`.
///
/// # Safety
/// `visitor` null or a function that may be called with `arg`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_subproc_visit_heaps(
    subproc: MiSubprocId,
    visitor: Option<MiHeapVisitFun>,
    arg: *mut c_void,
) -> bool {
    let Some(vf) = visitor else { return false };
    visit::subproc_visit_heaps(subproc.id(), |h| {
        // SAFETY: `vf` is callable with `arg` (contract).
        unsafe { vf(ptr::from_ref(h).cast_mut(), arg) }
    })
}

// ===========================================================================
// Theaps
// ===========================================================================

/// `mi_heap_t* mi_theap_get_heap(const mi_theap_t* theap)`: null for null
/// and for the empty theap.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_get_heap(theap: *const MiTheap) -> *mut MiHeap {
    // SAFETY: forwarded C contract.
    unsafe { theap_ref_or_null(theap) }
        .and_then(theap::theap_get_heap)
        .map_or(ptr::null_mut(), NonNull::as_ptr)
}

/// `mi_theap_t* mi_theap_get_default(void)`: the theap this thread's
/// `mi_malloc` allocates from.
#[unsafe(no_mangle)]
pub extern "C" fn mi_theap_get_default() -> *mut MiTheap {
    theap::theap_get_default().map_or(ptr::null_mut(), NonNull::as_ptr)
}

/// `mi_theap_t* mi_theap_set_default(mi_theap_t* theap)`: null restores the
/// main theap; the previous default. A handle that does not check changes
/// nothing (null).
///
/// # Safety
/// `theap` null or as for [`mi_theap_alloc_new`]; it stays live while it is
/// the default.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_set_default(theap: *mut MiTheap) -> *mut MiTheap {
    let t = if theap.is_null() {
        None
    } else {
        // SAFETY: forwarded C contract.
        match unsafe { theap_ref(theap) } {
            Some(t) => Some(t),
            None => return ptr::null_mut(),
        }
    };
    theap::theap_set_default(t).map_or(ptr::null_mut(), NonNull::as_ptr)
}

/// `void mi_theap_collect(mi_theap_t* theap, bool force)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`], or its thread quiescent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_collect(theap: *mut MiTheap, force: bool) {
    // SAFETY: forwarded C contract.
    if let Some(t) = unsafe { theap_ref(theap) } {
        theap::theap_collect(t, force);
    }
}

/// `void mi_theap_delete(mi_theap_t* theap)`: on its thread, abandon its
/// pages and free it (not its heap or blocks).
///
/// # Safety
/// As [`mi_theap_alloc_new`]; the theap is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_delete(theap: *mut MiTheap) {
    theap::theap_delete(theap);
}

/// `void mi_theap_quiescent_abandon(mi_theap_t* theap)`: abandon the
/// theap's pages, keeping the theap.
///
/// # Safety
/// `theap` as for [`mi_theap_alloc_new`], or its thread quiescent outside
/// the allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_quiescent_abandon(theap: *mut MiTheap) {
    // SAFETY: forwarded C contract.
    if let Some(t) = unsafe { theap_ref(theap) } {
        theap::theap_quiescent_abandon(t);
    }
}

/// `void mi_theap_guarded_set_sample_rate(mi_theap_t* theap, size_t
/// sample_rate, size_t seed)`: no effect without the `guarded` feature.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_guarded_set_sample_rate(
    theap: *mut MiTheap,
    sample_rate: usize,
    seed: usize,
) {
    // SAFETY: forwarded C contract.
    let Some(t) = (unsafe { theap_ref(theap) }) else {
        return;
    };
    #[cfg(feature = "guarded")]
    theap::theap_guarded_set_sample_rate(t, sample_rate, seed);
    #[cfg(not(feature = "guarded"))]
    let _ = (t, sample_rate, seed);
}

/// `void mi_theap_guarded_set_size_bound(mi_theap_t* theap, size_t min,
/// size_t max)`: no effect without the `guarded` feature.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_guarded_set_size_bound(
    theap: *mut MiTheap,
    min: usize,
    max: usize,
) {
    // SAFETY: forwarded C contract.
    let Some(t) = (unsafe { theap_ref(theap) }) else {
        return;
    };
    #[cfg(feature = "guarded")]
    theap::theap_guarded_set_size_bound(t, min, max);
    #[cfg(not(feature = "guarded"))]
    let _ = (t, min, max);
}

/// `void* mi_theap_malloc(mi_theap_t* theap, size_t size)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_malloc(theap: *mut MiTheap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_malloc(t, size)) }
}

/// `void* mi_theap_zalloc(mi_theap_t* theap, size_t size)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_zalloc(theap: *mut MiTheap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_zalloc(t, size)) }
}

/// `void* mi_theap_calloc(mi_theap_t* theap, size_t count, size_t size)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_calloc(
    theap: *mut MiTheap,
    count: usize,
    size: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_calloc(t, count, size)) }
}

/// `void* mi_theap_malloc_small(mi_theap_t* theap, size_t size)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_malloc_small(theap: *mut MiTheap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_malloc_small(t, size)) }
}

/// `void* mi_theap_zalloc_small(mi_theap_t* theap, size_t size)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_zalloc_small(theap: *mut MiTheap, size: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_zalloc_small(t, size)) }
}

/// `void* mi_theap_wmalloc_small(mi_theap_t* theap, size_t wsize)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_wmalloc_small(theap: *mut MiTheap, wsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_wmalloc_small(t, wsize)) }
}

/// `void* mi_theap_wzalloc_small(mi_theap_t* theap, size_t wsize)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_wzalloc_small(theap: *mut MiTheap, wsize: usize) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_wzalloc_small(t, wsize)) }
}

/// `void* mi_theap_malloc_aligned(mi_theap_t* theap, size_t size, size_t
/// alignment)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_malloc_aligned(
    theap: *mut MiTheap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_malloc_aligned(t, size, alignment)) }
}

/// `void* mi_theap_zalloc_aligned(mi_theap_t* theap, size_t size, size_t
/// alignment)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_zalloc_aligned(
    theap: *mut MiTheap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contract.
    unsafe { theap_alloc(theap, |t| alloc::theap_zalloc_aligned(t, size, alignment)) }
}

/// `void* mi_theap_realloc(mi_theap_t* theap, void* p, size_t newsize)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`] and [`mi_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_realloc(
    theap: *mut MiTheap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe { theap_realloc_with(theap, p, |t, b| alloc::theap_realloc(t, b, newsize)) }
}

/// `void* mi_theap_rezalloc_sized(mi_theap_t* theap, void* p, size_t
/// oldsize, size_t newsize)`.
///
/// # Safety
/// As [`mi_theap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc_sized(
    theap: *mut MiTheap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        theap_realloc_with(theap, p, |t, b| {
            alloc::theap_rezalloc_sized(t, b, oldsize, newsize)
        })
    }
}

/// `void* mi_theap_realloc_aligned(mi_theap_t* theap, void* p, size_t
/// newsize, size_t alignment)`.
///
/// # Safety
/// As [`mi_theap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_realloc_aligned(
    theap: *mut MiTheap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        theap_realloc_with(theap, p, |t, b| {
            alloc::theap_realloc_aligned(t, b, newsize, alignment)
        })
    }
}

/// `void* mi_theap_rezalloc_aligned_sized(mi_theap_t* theap, void* p,
/// size_t oldsize, size_t newsize, size_t alignment)`.
///
/// # Safety
/// As [`mi_theap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc_aligned_sized(
    theap: *mut MiTheap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        theap_realloc_with(theap, p, |t, b| {
            alloc::theap_rezalloc_aligned_sized(t, b, oldsize, newsize, alignment)
        })
    }
}

/// Deprecated `void* mi_theap_rezalloc(mi_theap_t* theap, void* p, size_t
/// newsize)`.
///
/// # Safety
/// As [`mi_theap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc(
    theap: *mut MiTheap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe { theap_realloc_with(theap, p, |t, b| alloc::theap_rezalloc(t, b, newsize)) }
}

/// Deprecated `void* mi_theap_rezalloc_aligned(mi_theap_t* theap, void* p,
/// size_t newsize, size_t alignment)`.
///
/// # Safety
/// As [`mi_theap_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc_aligned(
    theap: *mut MiTheap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    // SAFETY: forwarded C contracts.
    unsafe {
        theap_realloc_with(theap, p, |t, b| {
            alloc::theap_rezalloc_aligned(t, b, newsize, alignment)
        })
    }
}

// ===========================================================================
// Arenas
// ===========================================================================

/// The errno of an arena call, 0 on success.
fn errno_of<T>(r: &Result<T, i32>) -> c_int {
    match r {
        Ok(_) => 0,
        Err(e) => *e,
    }
}

/// `int mi_reserve_os_memory(size_t size, bool commit, bool allow_large)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_reserve_os_memory(size: usize, commit: bool, allow_large: bool) -> c_int {
    errno_of(&arena::reserve_os_memory(size, commit, allow_large))
}

/// `int mi_reserve_os_memory_ex(size_t size, bool commit, bool allow_large,
/// bool exclusive, mi_arena_id_t* arena_id)`.
///
/// # Safety
/// `arena_id` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reserve_os_memory_ex(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
    arena_id: *mut MiArenaId,
) -> c_int {
    let r = arena::reserve_os_memory_ex(size, commit, allow_large, exclusive);
    let id = r.unwrap_or(arena::ARENA_ID_NONE);
    // SAFETY: forwarded C contract.
    unsafe { out_write(arena_id, id.to_ptr()) };
    errno_of(&r)
}

/// `bool mi_manage_os_memory(void* start, size_t size, bool is_committed,
/// bool is_pinned, bool is_zero, int numa_node)`.
///
/// # Safety
/// `start..start+size` is mapped memory its owner cedes to the allocator for
/// the rest of the process: nothing else reads, writes or unmaps it.
/// Committed with `is_committed`, zeroed with `is_zero`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_manage_os_memory(
    start: *mut c_void,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: c_int,
) -> bool {
    // SAFETY: the range is ceded (contract).
    unsafe {
        arena::manage_os_memory(
            subproc::subproc_current(),
            start.cast(),
            size,
            is_committed,
            is_pinned,
            is_zero,
            numa_node,
        )
    }
    .is_ok()
}

/// `bool mi_manage_os_memory_ex(void* start, size_t size, bool
/// is_committed, bool is_pinned, bool is_zero, int numa_node, bool
/// exclusive, mi_arena_id_t* arena_id)`.
///
/// # Safety
/// As [`mi_manage_os_memory`]; `arena_id` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_manage_os_memory_ex(
    start: *mut c_void,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: c_int,
    exclusive: bool,
    arena_id: *mut MiArenaId,
) -> bool {
    // SAFETY: the range is ceded and `arena_id` writable (contract).
    unsafe {
        let r = arena::manage_os_memory_ex(
            subproc::subproc_current(),
            start.cast(),
            size,
            is_committed,
            is_pinned,
            is_zero,
            numa_node,
            exclusive,
        );
        out_write(arena_id, r.unwrap_or(arena::ARENA_ID_NONE).to_ptr());
        r.is_ok()
    }
}

/// `int mi_reserve_huge_os_pages_at(size_t pages, int numa_node, size_t
/// timeout_msecs)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_reserve_huge_os_pages_at(
    pages: usize,
    numa_node: c_int,
    timeout_msecs: usize,
) -> c_int {
    errno_of(&arena::reserve_huge_os_pages_at(
        pages,
        numa_node,
        timeout_msecs,
    ))
}

/// `int mi_reserve_huge_os_pages_at_ex(size_t pages, int numa_node, size_t
/// timeout_msecs, bool exclusive, mi_arena_id_t* arena_id)`.
///
/// # Safety
/// `arena_id` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages_at_ex(
    pages: usize,
    numa_node: c_int,
    timeout_msecs: usize,
    exclusive: bool,
    arena_id: *mut MiArenaId,
) -> c_int {
    let r = arena::reserve_huge_os_pages_at_ex(pages, numa_node, timeout_msecs, exclusive);
    // SAFETY: forwarded C contract.
    unsafe { out_write(arena_id, r.unwrap_or(arena::ARENA_ID_NONE).to_ptr()) };
    errno_of(&r)
}

/// `int mi_reserve_huge_os_pages_interleave(size_t pages, size_t
/// numa_nodes, size_t timeout_msecs)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_reserve_huge_os_pages_interleave(
    pages: usize,
    numa_nodes: usize,
    timeout_msecs: usize,
) -> c_int {
    errno_of(&arena::reserve_huge_os_pages_interleave(
        pages,
        numa_nodes,
        timeout_msecs,
    ))
}

/// Deprecated `int mi_reserve_huge_os_pages(size_t pages, double max_secs,
/// size_t* pages_reserved)`.
///
/// # Safety
/// `pages_reserved` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages(
    pages: usize,
    max_secs: f64,
    pages_reserved: *mut usize,
) -> c_int {
    let r = arena::reserve_huge_os_pages(pages, max_secs);
    // SAFETY: forwarded C contract.
    unsafe { out_write(pages_reserved, *r.as_ref().unwrap_or(&0)) };
    errno_of(&r)
}

/// `void* mi_arena_area(mi_arena_id_t arena_id, size_t* size)`: the start
/// of the arena (null for an id that names none).
///
/// # Safety
/// `size` null or valid to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_arena_area(arena_id: MiArenaId, size: *mut usize) -> *mut c_void {
    let (start, n) = arena::arena_area(ArenaId::from_ptr(arena_id)).unwrap_or((ptr::null_mut(), 0));
    // SAFETY: forwarded C contract.
    unsafe { out_write(size, n) };
    start.cast()
}

/// `bool mi_arena_contains(mi_arena_id_t arena_id, const void* p)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_arena_contains(arena_id: MiArenaId, p: *const c_void) -> bool {
    arena::arena_contains(ArenaId::from_ptr(arena_id), p.cast())
}

/// `void mi_arenas_purge(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_arenas_purge() {
    arena::arenas_purge();
}

/// `void mi_debug_show_arenas(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_debug_show_arenas() {
    arena::debug_show_arenas();
}

/// `void mi_arenas_print(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_arenas_print() {
    arena::debug_show_arenas();
}

/// `size_t mi_arena_min_alignment(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_arena_min_alignment() -> usize {
    arena::arena_min_alignment()
}

/// `size_t mi_arena_min_size(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_arena_min_size() -> usize {
    arena::arena_min_size()
}

/// `size_t mi_arena_max_object_size(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_arena_max_object_size() -> usize {
    arena::arena_max_object_size()
}

/// `bool mi_is_redirected(void)`: Windows redirection is not ported.
#[unsafe(no_mangle)]
pub extern "C" fn mi_is_redirected() -> bool {
    false
}

// ===========================================================================
// Subprocesses
// ===========================================================================

/// `mi_subproc_id_t mi_subproc_main(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_main() -> MiSubprocId {
    MiSubprocId::new(SubprocId::main())
}

/// `mi_subproc_id_t mi_subproc_current(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_current() -> MiSubprocId {
    MiSubprocId::new(SubprocId::current())
}

/// `mi_subproc_id_t mi_subproc_new(void)`: a null id when out of memory.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_new() -> MiSubprocId {
    MiSubprocId {
        id: subproc::subproc_new().map_or(ptr::null_mut(), SubprocId::to_ptr),
    }
}

/// `void mi_subproc_destroy(mi_subproc_id_t subproc)`.
///
/// # Safety
/// No thread joins the subprocess, or makes or uses a heap of it,
/// meanwhile; nothing allocated in it is used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_subproc_destroy(subproc: MiSubprocId) {
    // SAFETY: forwarded C contract.
    let _ = unsafe { subproc::subproc_destroy(subproc.id()) };
}

/// `void mi_subproc_add_current_thread(mi_subproc_id_t subproc)`: before
/// the thread's first allocation.
#[unsafe(no_mangle)]
pub extern "C" fn mi_subproc_add_current_thread(subproc: MiSubprocId) {
    let _ = subproc::subproc_add_current_thread(subproc.id());
}

// ===========================================================================
// Process and threads
// ===========================================================================

/// `void mi_process_init(void)`: the first allocation does it on its own.
#[unsafe(no_mangle)]
pub extern "C" fn mi_process_init() {
    process::process_init();
}

/// `void mi_process_done(void)`: runs at exit on its own.
#[unsafe(no_mangle)]
pub extern "C" fn mi_process_done() {
    // SAFETY: the C caller's word, as upstream's: under `destroy_on_exit`
    // the process is ending and no block is used afterwards.
    unsafe { process::process_done() };
}

/// `void mi_thread_init(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_thread_init() {
    process::thread_init();
}

/// `void mi_thread_done(void)`: as the thread's exit does.
#[unsafe(no_mangle)]
pub extern "C" fn mi_thread_done() {
    process::thread_done();
}

/// `void mi_thread_set_in_threadpool(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_thread_set_in_threadpool() {
    process::thread_set_in_threadpool();
}

/// `void mi_collect(bool force)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_collect(force: bool) {
    process::collect(force);
}

// ===========================================================================
// Options and hooks
// ===========================================================================

/// The option index of a C `mi_option_t`; a negative value is no option.
fn option_index(option: c_int) -> usize {
    usize::try_from(option).unwrap_or(usize::MAX)
}

/// `bool mi_option_is_enabled(mi_option_t option)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_is_enabled(option: c_int) -> bool {
    options::option_is_enabled(option_index(option))
}

/// Set `option` to `value`, or with `default` only while it holds its
/// default: `destroy_on_exit` included, which the C side sets on its word.
fn option_store(option: c_int, value: i64, default: bool) {
    let option = option_index(option);
    if option == options::DESTROY_ON_EXIT {
        // SAFETY: the C caller's word, as upstream's: under the option,
        // `mi_process_done` (and, for 1, the exit hook) may release every
        // heap; the program uses no block afterwards.
        unsafe { process::set_destroy_on_exit(value, default) };
    } else if default {
        options::option_set_default(option, value);
    } else {
        options::option_set(option, value);
    }
}

/// `void mi_option_enable(mi_option_t option)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_enable(option: c_int) {
    option_store(option, 1, false);
}

/// `void mi_option_disable(mi_option_t option)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_disable(option: c_int) {
    option_store(option, 0, false);
}

/// `void mi_option_set_enabled(mi_option_t option, bool enable)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_set_enabled(option: c_int, enable: bool) {
    option_store(option, i64::from(enable), false);
}

/// `void mi_option_set_enabled_default(mi_option_t option, bool enable)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_set_enabled_default(option: c_int, enable: bool) {
    option_store(option, i64::from(enable), true);
}

/// `long mi_option_get(mi_option_t option)`.
///
/// `c_long` is `i64` on LP64 unix and `i32` on Windows: the casts are no-ops
/// on one and narrowing on the other.
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_get(option: c_int) -> c_long {
    options::option_get(option_index(option)) as c_long
}

/// `long mi_option_get_clamp(mi_option_t option, long min, long max)`.
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_get_clamp(option: c_int, min: c_long, max: c_long) -> c_long {
    options::option_get_clamp(option_index(option), min as i64, max as i64) as c_long
}

/// `size_t mi_option_get_size(mi_option_t option)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_option_get_size(option: c_int) -> usize {
    options::option_get_size(option_index(option))
}

/// `void mi_option_set(mi_option_t option, long value)`.
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_set(option: c_int, value: c_long) {
    option_store(option, value as i64, false);
}

/// `void mi_option_set_default(mi_option_t option, long value)`.
#[unsafe(no_mangle)]
#[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
pub extern "C" fn mi_option_set_default(option: c_int, value: c_long) {
    option_store(option, value as i64, true);
}

/// `void mi_options_print(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_options_print() {
    options::options_print();
}

/// `void mi_options_print_out(mi_output_fun* out, void* arg)`.
///
/// # Safety
/// `out` null or a function that may be called with `arg` and a
/// NUL-terminated message during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_options_print_out(out: Option<OutputFun>, arg: *mut c_void) {
    // SAFETY: forwarded C contract.
    options::options_print_out(unsafe { output(out, arg) });
}

/// `void mi_register_output(mi_output_fun* out, void* arg)`.
///
/// # Safety
/// `out` null or a function that may be called with `arg` and a
/// NUL-terminated message, from any thread, until it is replaced.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_register_output(out: Option<OutputFun>, arg: *mut c_void) {
    // SAFETY: the pair is callable (contract).
    unsafe { options::register_output(out, arg) };
}

/// `void mi_register_error(mi_error_fun* fun, void* arg)`.
///
/// # Safety
/// As [`mi_register_output`], `fun` called with `arg` and an errno code.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_register_error(fun: Option<options::ErrorFun>, arg: *mut c_void) {
    // SAFETY: the pair is callable (contract).
    unsafe { options::register_error(fun, arg) };
}

/// `void mi_register_deferred_free(mi_deferred_free_fun* deferred_free,
/// void* arg)`.
///
/// # Safety
/// As [`mi_register_output`], `deferred_free` called with a `force` flag,
/// the heartbeat and `arg`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_register_deferred_free(
    deferred_free: Option<options::DeferredFreeFun>,
    arg: *mut c_void,
) {
    // SAFETY: the pair is callable (contract).
    unsafe { options::register_deferred_free(deferred_free, arg) };
}

// ===========================================================================
// Statistics
// ===========================================================================

/// Copy `from` into the caller's `stats`. False when `stats` is null or
/// misaligned, when its `size` and `version` are not this `mi_stats_t`'s,
/// or for no statistics.
///
/// # Safety
/// `stats` null, or valid for reads of its first two words and, when they
/// state this structure's size and version, for writes of `size` bytes.
unsafe fn stats_out(stats: *mut MiStats, from: Option<&MiStats>) -> bool {
    // SAFETY: forwarded C contract.
    let Some(stats) = (unsafe { stats_in(stats) }) else {
        return false;
    };
    let Some(from) = from else {
        return false;
    };
    // SAFETY: the header matched, so the structure is writable (contract).
    unsafe { stats.write(*from) };
    true
}

/// `stats` when its header states this `mi_stats_t`'s size and version.
///
/// # Safety
/// As [`stats_out`].
unsafe fn stats_in(stats: *mut MiStats) -> Option<*mut MiStats> {
    let stats = out_mut(stats);
    if stats.is_null() {
        return None;
    }
    let mut want = MiStats::new();
    want.header_init();
    // SAFETY: the first two words are readable (contract).
    let (size, version) = unsafe {
        (
            (&raw const (*stats).size).read(),
            (&raw const (*stats).version).read(),
        )
    };
    (size == want.size && version == want.version).then_some(stats)
}

/// `bool mi_stats_get(mi_stats_t* stats)`: the statistics of the calling
/// thread's subprocess and its heaps.
///
/// # Safety
/// As [`stats_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_stats_get(stats: *mut MiStats) -> bool {
    // SAFETY: forwarded C contract.
    unsafe { stats_out(stats, Some(&stats::stats_get())) }
}

/// `bool mi_heap_stats_get(mi_heap_t* heap, mi_stats_t* stats)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`stats_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_get(heap: *mut MiHeap, stats: *mut MiStats) -> bool {
    // SAFETY: forwarded C contracts.
    unsafe {
        let from = heap_ref(heap).map(stats::heap_stats_get);
        stats_out(stats, from.as_ref())
    }
}

/// `bool mi_theap_stats_get(mi_theap_t* theap, mi_stats_t* stats)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`] and [`stats_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_stats_get(theap: *mut MiTheap, stats: *mut MiStats) -> bool {
    // SAFETY: forwarded C contracts.
    unsafe {
        let from = theap_ref_or_null(theap).and_then(stats::theap_stats_get);
        stats_out(stats, from.as_ref())
    }
}

/// `bool mi_subproc_stats_get(mi_subproc_id_t subproc_id, mi_stats_t*
/// stats)`.
///
/// # Safety
/// As [`stats_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_get(
    subproc_id: MiSubprocId,
    stats: *mut MiStats,
) -> bool {
    // SAFETY: forwarded C contract.
    unsafe { stats_out(stats, stats::subproc_stats_get(subproc_id.id()).as_ref()) }
}

/// `bool mi_subproc_stats_get_exclusive(mi_subproc_id_t subproc_id,
/// mi_stats_t* stats)`: without its heaps.
///
/// # Safety
/// As [`stats_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_get_exclusive(
    subproc_id: MiSubprocId,
    stats: *mut MiStats,
) -> bool {
    // SAFETY: forwarded C contract.
    unsafe {
        stats_out(
            stats,
            stats::subproc_stats_get_exclusive(subproc_id.id()).as_ref(),
        )
    }
}

/// `void mi_heap_stats_merge_to_subproc(mi_heap_t* heap)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_merge_to_subproc(heap: *mut MiHeap) {
    // SAFETY: forwarded C contract.
    if let Some(h) = unsafe { heap_ref(heap) } {
        stats::heap_stats_merge_to_subproc(h);
    }
}

/// `void mi_theap_stats_merge_to_heap(mi_theap_t* theap)`.
///
/// # Safety
/// As [`mi_theap_alloc_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_theap_stats_merge_to_heap(theap: *mut MiTheap) {
    // SAFETY: forwarded C contract.
    if let Some(t) = unsafe { theap_ref_or_null(theap) } {
        stats::theap_stats_merge_to_heap(t);
    }
}

/// `size_t mi_stats_get_bin_size(size_t bin)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_stats_get_bin_size(bin: usize) -> usize {
    stats::stats_get_bin_size(bin)
}

/// The caller's JSON buffer: none (a fresh block) for null or size 0.
///
/// # Safety
/// `buf` null or valid for `buf_size` writable bytes.
unsafe fn json_buf<'a>(buf_size: usize, buf: *mut c_char) -> Option<&'a mut [u8]> {
    if buf.is_null() || buf_size == 0 {
        return None;
    }
    let len = buf_size.min(isize::MAX as usize);
    // SAFETY: `buf` has `buf_size` writable bytes (contract), which the
    // call has to itself.
    Some(unsafe { core::slice::from_raw_parts_mut(buf.cast::<u8>(), len) })
}

/// The text's start, null for none.
fn json_out(p: Option<NonNull<u8>>) -> *mut c_char {
    p.map_or(ptr::null_mut(), |p| p.as_ptr().cast())
}

/// `char* mi_stats_get_json(size_t buf_size, char* buf)`: the statistics as
/// JSON, in `buf` or, for a null `buf` or size 0, a fresh block the caller
/// frees with `mi_free`. Null when it does not fit.
///
/// # Safety
/// `buf` null or valid for `buf_size` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_stats_get_json(buf_size: usize, buf: *mut c_char) -> *mut c_char {
    // SAFETY: forwarded C contract.
    json_out(stats::stats_get_json(unsafe { json_buf(buf_size, buf) }))
}

/// `char* mi_heap_stats_get_json(mi_heap_t* heap, size_t buf_size, char*
/// buf)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`mi_stats_get_json`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_get_json(
    heap: *mut MiHeap,
    buf_size: usize,
    buf: *mut c_char,
) -> *mut c_char {
    // SAFETY: forwarded C contracts.
    unsafe {
        let Some(h) = heap_ref(heap) else {
            return ptr::null_mut();
        };
        json_out(stats::heap_stats_get_json(h, json_buf(buf_size, buf)))
    }
}

/// `char* mi_subproc_stats_get_json(mi_subproc_id_t subproc_id, size_t
/// buf_size, char* buf)`.
///
/// # Safety
/// As [`mi_stats_get_json`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_get_json(
    subproc_id: MiSubprocId,
    buf_size: usize,
    buf: *mut c_char,
) -> *mut c_char {
    // SAFETY: forwarded C contract.
    let buf = unsafe { json_buf(buf_size, buf) };
    json_out(stats::subproc_stats_get_json(subproc_id.id(), buf))
}

/// `char* mi_stats_as_json(mi_stats_t* stats, size_t buf_size, char* buf)`.
///
/// # Safety
/// `stats` as for [`stats_out`], readable for `size` bytes once its header
/// matches; `buf` as for [`mi_stats_get_json`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_stats_as_json(
    stats: *mut MiStats,
    buf_size: usize,
    buf: *mut c_char,
) -> *mut c_char {
    // SAFETY: forwarded C contracts: a matching header makes the whole
    // structure readable.
    unsafe {
        let Some(stats) = stats_in(stats) else {
            return ptr::null_mut();
        };
        json_out(stats::stats_as_json(&*stats, json_buf(buf_size, buf)))
    }
}

/// `void mi_stats_print_out(mi_output_fun* out, void* arg)`.
///
/// # Safety
/// As [`mi_options_print_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_stats_print_out(out: Option<OutputFun>, arg: *mut c_void) {
    // SAFETY: forwarded C contract.
    stats::stats_print_out(unsafe { output(out, arg) });
}

/// Deprecated `void mi_stats_print(void* out)`: `out` is ignored, as the
/// header says (callers of the earlier `FILE*` signature pass one).
#[unsafe(no_mangle)]
pub extern "C" fn mi_stats_print(out: *mut c_void) {
    let _ = out;
    stats::stats_print_out(None);
}

/// Deprecated `void mi_thread_stats_print_out(mi_output_fun* out, void*
/// arg)`.
///
/// # Safety
/// As [`mi_options_print_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_thread_stats_print_out(out: Option<OutputFun>, arg: *mut c_void) {
    // SAFETY: forwarded C contract.
    stats::thread_stats_print_out(unsafe { output(out, arg) });
}

/// `void mi_heap_stats_print_out(mi_heap_t* heap, mi_output_fun* out, void*
/// arg)`.
///
/// # Safety
/// As [`mi_heap_alloc_new`] and [`mi_options_print_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_print_out(
    heap: *mut MiHeap,
    out: Option<OutputFun>,
    arg: *mut c_void,
) {
    // SAFETY: forwarded C contracts.
    unsafe {
        if let Some(h) = heap_ref(heap) {
            stats::heap_stats_print_out(h, output(out, arg));
        }
    }
}

/// `void mi_subproc_stats_print_out(mi_subproc_id_t subproc_id,
/// mi_output_fun* out, void* arg)`.
///
/// # Safety
/// As [`mi_options_print_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_print_out(
    subproc_id: MiSubprocId,
    out: Option<OutputFun>,
    arg: *mut c_void,
) {
    // SAFETY: forwarded C contract.
    stats::subproc_stats_print_out(subproc_id.id(), unsafe { output(out, arg) });
}

/// `void mi_subproc_heap_stats_print_out(mi_subproc_id_t subproc_id,
/// mi_output_fun* out, void* arg)`: the subprocess and each heap apart.
///
/// # Safety
/// As [`mi_options_print_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_subproc_heap_stats_print_out(
    subproc_id: MiSubprocId,
    out: Option<OutputFun>,
    arg: *mut c_void,
) {
    // SAFETY: forwarded C contract.
    stats::subproc_heap_stats_print_out(subproc_id.id(), unsafe { output(out, arg) });
}

/// `void mi_stats_reset(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_stats_reset() {
    stats::stats_reset();
}

/// Deprecated `void mi_stats_merge(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_stats_merge() {
    stats::stats_merge();
}

/// `void mi_process_info(size_t* elapsed_msecs, size_t* user_msecs, size_t*
/// system_msecs, size_t* current_rss, size_t* peak_rss, size_t*
/// current_commit, size_t* peak_commit, size_t* page_faults)`.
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
    let i = stats::process_info();
    // SAFETY: forwarded C contract.
    unsafe {
        out_write(elapsed_msecs, i.elapsed_msecs);
        out_write(user_msecs, i.user_msecs);
        out_write(system_msecs, i.system_msecs);
        out_write(current_rss, i.current_rss);
        out_write(peak_rss, i.peak_rss);
        out_write(current_commit, i.current_commit);
        out_write(peak_commit, i.peak_commit);
        out_write(page_faults, i.page_faults);
    }
}

/// `void mi_process_info_print(void)`.
#[unsafe(no_mangle)]
pub extern "C" fn mi_process_info_print() {
    stats::process_info_print();
}

/// `void mi_process_info_print_out(mi_output_fun* out, void* arg)`.
///
/// # Safety
/// As [`mi_options_print_out`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mi_process_info_print_out(out: Option<OutputFun>, arg: *mut c_void) {
    // SAFETY: forwarded C contract.
    stats::process_info_print_out(unsafe { output(out, arg) });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_v3_7_2() {
        assert_eq!(mi_version(), 30702);
        assert_eq!(rs_alloc_version(), 30702);
    }

    #[test]
    fn subproc_id_is_one_pointer() {
        assert_eq!(
            core::mem::size_of::<MiSubprocId>(),
            core::mem::size_of::<*mut c_void>()
        );
    }
}
