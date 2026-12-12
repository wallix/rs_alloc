//! Unix prim backend (mirrors upstream `src/prim/unix/prim.c`).
//!
//! Salient unix facts encoded here:
//! - `munmap` can free part of a mapping, so alignment is over-allocate + trim
//!   (no race-retry dance needed).
//! - `MADV_DONTNEED` (Linux) leaves the range accessible and zero-on-next-touch
//!   → decommit needs no recommit, except under `secure` or `debug_checks`,
//!   where the range is also made no-access so that a use after the purge
//!   faults.
//! - Reserve-only memory is `PROT_NONE`, and every mapping is `MAP_NORESERVE`
//!   on a Linux that overcommits.

use core::ffi::c_void;
#[cfg(target_os = "linux")]
use core::marker::PhantomData;
use core::ptr;
#[cfg(target_os = "linux")]
use core::ptr::NonNull;

use crate::stats::ProcessInfo;

use super::{Alloc, MemConfig, PrimError, Range, Reservation, Span, TlsDtor, align_up};

// Each libc names its thread-local errno accessor differently. On other
// Unix targets, get_errno returns None, errno falls back to EPERM, and
// set_errno skips the write.
#[cfg(any(target_os = "illumos", target_os = "solaris"))]
use libc::___errno as errno_slot;
#[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
use libc::__errno as errno_slot;
#[cfg(any(target_os = "linux", target_os = "dragonfly"))]
use libc::__errno_location as errno_slot;
#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
use libc::__error as errno_slot;
#[cfg(not(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "android",
    target_os = "netbsd",
    target_os = "openbsd",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "illumos",
    target_os = "solaris",
)))]
unsafe fn errno_slot() -> *mut libc::c_int {
    ptr::null_mut()
}

fn errno() -> PrimError {
    get_errno().map_or(1, |e| e as PrimError) // 1: EPERM stand-in
}

/// The calling thread's `errno`, where an accessor is bound.
pub(super) fn get_errno() -> Option<i32> {
    // SAFETY: `errno_slot` takes no arguments and returns the calling
    // thread's valid errno slot, or null where none is bound.
    unsafe {
        let slot = errno_slot();
        if slot.is_null() { None } else { Some(*slot) }
    }
}

/// Set the calling thread's `errno`, for a C caller of a failed allocation.
pub(super) fn set_errno(code: i32) {
    // SAFETY: as in `get_errno`.
    unsafe {
        let slot = errno_slot();
        if !slot.is_null() {
            *slot = code;
        }
    }
}

fn os_page_size() -> usize {
    // SAFETY: sysconf with a valid name has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page > 0 { page as usize } else { 4096 }
}

/// `unix_detect_overcommit`: whether the OS commits lazily. Linux says so
/// in `/proc/sys/vm/overcommit_memory` (0 heuristic, 1 always, 2 never);
/// anywhere else, and when that cannot be read, it is assumed to.
fn unix_detect_overcommit() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut buf = [0u8; 32];
        // SAFETY: a NUL-terminated path; `buf` is writable for its length;
        // the descriptor is closed once, and only if it was opened.
        let nread = unsafe {
            let fd = libc::open(c"/proc/sys/vm/overcommit_memory".as_ptr(), libc::O_RDONLY);
            if fd < 0 {
                return true;
            }
            let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
            libc::close(fd);
            n
        };
        if nread >= 1 {
            return matches!(buf.first(), Some(b'0' | b'1'));
        }
    }
    true
}

pub(super) fn prim_mem_init() -> MemConfig {
    let page_size = os_page_size();
    MemConfig {
        page_size,
        alloc_granularity: page_size,
        os_large_page_size: 2 * 1024 * 1024, // advisory; no explicit THP/hugetlb mapping
        os_has_overcommit: unix_detect_overcommit(),
        has_partial_free: true,
    }
}

/// A fresh anonymous private mapping, wherever the OS puts it.
fn unix_mmap(size: usize, commit: bool) -> Result<*mut u8, PrimError> {
    let prot = if commit {
        libc::PROT_READ | libc::PROT_WRITE
    } else {
        libc::PROT_NONE
    };
    #[allow(unused_mut)]
    let mut flags = libc::MAP_PRIVATE | libc::MAP_ANON;
    #[cfg(target_os = "linux")]
    if crate::os::os_has_overcommit() {
        flags |= libc::MAP_NORESERVE;
    }
    // SAFETY: a new anonymous private mapping with no address hint replaces
    // nothing; failure yields MAP_FAILED, translated to errno.
    let p = unsafe { libc::mmap(ptr::null_mut(), size, prot, flags, -1, 0) };
    if p == libc::MAP_FAILED {
        Err(errno())
    } else {
        Ok(p.cast())
    }
}

pub(super) fn prim_alloc(
    size: usize,
    try_alignment: usize,
    commit: bool,
    _allow_large: bool, // no explicit huge-page mappings; THP applies transparently
) -> Result<Alloc, PrimError> {
    if try_alignment <= os_page_size() {
        let p = unix_mmap(size, commit)?;
        return Ok(Alloc {
            ptr: p,
            is_large: false,
            is_zero: true,
        });
    }

    // Over-allocate and trim the unaligned head/tail (partial free is allowed).
    // Unrepresentable `size + alignment` is Err, not a debug add overflow.
    let Some(over) = size.checked_add(try_alignment) else {
        return Err(12);
    };
    let raw = unix_mmap(over, commit)?;
    let base = raw as usize;
    let aligned = align_up(base, try_alignment);
    let pre = aligned - base;
    let post = over - size - pre;
    if pre > 0 {
        // SAFETY: [raw, raw+pre) is the head of the mapping we just made.
        unsafe { libc::munmap(raw.cast(), pre) };
    }
    if post > 0 {
        // SAFETY: the tail range lies wholly inside the same fresh mapping.
        unsafe { libc::munmap((aligned + size) as *mut c_void, post) };
    }
    Ok(Alloc {
        ptr: aligned as *mut u8,
        is_large: false,
        is_zero: true,
    })
}

pub(super) fn prim_free(res: Reservation) -> Result<(), PrimError> {
    let (base, size) = res.into_raw_parts();
    // SAFETY: a reservation is one whole mapping from `alloc`, given back
    // once: `release` consumes it.
    let r = unsafe { libc::munmap(base.cast(), size) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

pub(super) fn prim_commit(span: &Span<'_>) -> Result<bool, PrimError> {
    // SAFETY: a span lies inside a live reservation of ours; read-write
    // access changes no byte of it.
    let r = unsafe {
        libc::mprotect(
            span.ptr().cast(),
            span.extent(),
            libc::PROT_READ | libc::PROT_WRITE,
        )
    };
    if r != 0 {
        return Err(errno());
    }
    // Pages previously touched then DONTNEED'd read zero; pages never touched
    // read zero; but a commit over still-resident pages keeps contents →
    // conservative false, same as upstream.
    Ok(false)
}

pub(super) fn prim_decommit(range: &Range<'_>) -> Result<bool, PrimError> {
    let (ptr_, size) = (range.span().ptr(), range.span().extent());
    // DARWIN IS NOT LINUX HERE. `MADV_DONTNEED` is only advisory for PRIVATE
    // ANONYMOUS memory on macOS/BSD: it neither frees the physical pages nor
    // zeroes them. Using it there would break decommit in both directions —
    //
    //   * the pages stay RESIDENT, so purge never actually returns memory to
    //     the OS and RSS only ever grows in a long-running process (the
    //     abandonment path purges by default);
    //   * and the range keeps its old CONTENTS, violating the documented
    //     "contents are lost" contract. `free_is_zero` is conservatively
    //     cleared on purge, so no caller relies on the zeroes, but the
    //     contract would be false.
    //
    // Re-mapping is the portable-on-Darwin decommit: MAP_FIXED over a range we
    // already own atomically drops the old physical pages and installs fresh
    // zero-fill-on-demand ones. The range stays readable/writable and needs no
    // recommit, which is exactly the Linux MADV_DONTNEED contract, so callers
    // see identical semantics on both.
    #[cfg(target_vendor = "apple")]
    {
        // SAFETY: a `Range` is a page-aligned range inside a live mapping WE
        // own, whose contents its holder gave up, so replacing it cannot clobber another
        // subsystem's memory. MAP_FIXED is what makes the replacement atomic:
        // the range is never unmapped, so a concurrent reader cannot fault.
        let p = unsafe {
            libc::mmap(
                ptr_.cast(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(errno());
        }
        // The tail on Apple, where the block below is compiled out.
        Ok(false)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        // SAFETY: a `Range` lies in a live mapping of ours and its holder gave
        // up its contents; DONTNEED drops the pages, next touch faults in
        // zeros — stays accessible.
        let r = unsafe { libc::madvise(ptr_.cast(), size, libc::MADV_DONTNEED) };
        if r != 0 {
            return Err(errno());
        }
        // Upstream's `MI_DEBUG != 0 || MI_SECURE > 2`: no access until the
        // range is committed again.
        if cfg!(any(feature = "secure", feature = "debug_checks")) {
            // SAFETY: as above.
            if unsafe { libc::mprotect(ptr_.cast(), size, libc::PROT_NONE) } != 0 {
                return Err(errno());
            }
            return Ok(true);
        }
        Ok(false)
    }
}

pub(super) fn prim_reset(range: &Range<'_>) -> Result<(), PrimError> {
    let (ptr_, size) = (range.span().ptr(), range.span().extent());
    // MADV_FREE is lazy (preferred); fall back to DONTNEED where missing.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: a `Range` of a live mapping whose contents its holder gave up.
        let r = unsafe { libc::madvise(ptr_.cast(), size, libc::MADV_FREE) };
        if r == 0 {
            return Ok(());
        }
    }
    // SAFETY: as above.
    let r = unsafe { libc::madvise(ptr_.cast(), size, libc::MADV_DONTNEED) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

pub(super) fn prim_protect(range: &Range<'_>, on: bool) -> Result<(), PrimError> {
    let (ptr_, size) = (range.span().ptr(), range.span().extent());
    let prot = if on {
        libc::PROT_NONE
    } else {
        libc::PROT_READ | libc::PROT_WRITE
    };
    // SAFETY: a `Range` of a live mapping of ours, which its holder does not
    // touch while it is protected.
    let r = unsafe { libc::mprotect(ptr_.cast(), size, prot) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

/// Whether `[ptr, ptr+size)` is mapped (`mincore` succeeds on every page).
#[cfg(not(target_vendor = "apple"))]
pub(super) fn range_is_reserved(ptr: *const u8, size: usize) -> bool {
    if ptr.is_null() || size == 0 {
        return false;
    }
    let page = os_page_size().max(1);
    let start = ptr as usize;
    let aligned = start & !(page - 1);
    let Some(span) = size.checked_add(start - aligned) else {
        return false;
    };
    let npages = span.div_ceil(page);
    for i in 0..npages {
        let p = aligned + i * page;
        let mut vec = 0u8;
        // SAFETY: `p` is page-aligned and `page` is one page, so the out
        // vector needs one byte, which `vec` is; `mincore` reads the mapping
        // table and writes only that byte.
        //
        // `.cast()`, not `&mut vec`: the out vector is `*mut c_uchar` on
        // Linux but `*mut c_char` on the BSDs, so a `&mut u8` coerces on one
        // and fails to compile on the other.
        let r = unsafe { libc::mincore(p as *mut libc::c_void, page, (&raw mut vec).cast()) };
        if r != 0 {
            return false;
        }
    }
    true
}

/// `vm_region_basic_info_64` from `<mach/vm_region.h>`, which `libc` does not
/// carry. The header declares it under `#pragma pack(4)`, so `offset` sits at
/// byte 20 rather than 24 and the whole is 36 bytes — the size the kernel is
/// told it may write, through `VM_REGION_BASIC_INFO_COUNT_64` below.
#[cfg(target_vendor = "apple")]
#[repr(C, packed(4))]
#[derive(Default)]
struct VmRegionBasicInfo64 {
    protection: libc::vm_prot_t,
    max_protection: libc::vm_prot_t,
    inheritance: u32,
    shared: i32,
    reserved: i32,
    offset: u64,
    behavior: i32,
    user_wired_count: u16,
}

#[cfg(target_vendor = "apple")]
const _: () = assert!(core::mem::size_of::<VmRegionBasicInfo64>() == 36);

/// Whether `[ptr, ptr+size)` is mapped memory that could ever be accessed.
///
/// Not `mincore`, which is the Linux answer and a wrong one here: XNU's
/// `mincore` succeeds on unmapped ranges, so an unmapped arena would be
/// accepted (`manage_os_memory_unmapped_is_err`). The
/// Mach region query is the Apple equivalent of the `VirtualQuery` walk on
/// Windows — and it adds one rule neither other platform needs: every 64-bit
/// Apple process maps `__PAGEZERO` over the low 4 GiB with a MAXIMUM
/// protection of none, so "mapped" alone accepts `0x8` as an arena base
/// (`manage_os_memory_garbage_base_is_err`). A region that can never be
/// made accessible is not memory; a caller's `PROT_NONE` reservation still
/// is, because its maximum protection is not none.
#[cfg(target_vendor = "apple")]
pub(super) fn range_is_reserved(ptr: *const u8, size: usize) -> bool {
    const VM_REGION_BASIC_INFO_64: i32 = 9;
    const VM_REGION_BASIC_INFO_COUNT_64: u32 =
        (core::mem::size_of::<VmRegionBasicInfo64>() / core::mem::size_of::<i32>()) as u32;
    // `mach_task_self()` is a C macro over this global, which libSystem
    // initialises before any Rust code runs. `libc`'s wrapper for it is
    // deprecated in favour of the `mach2` crate; one `static` is not worth a
    // dependency.
    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
        fn mach_vm_region(
            target_task: libc::mach_port_t,
            address: *mut libc::mach_vm_address_t,
            size: *mut libc::mach_vm_size_t,
            flavor: i32,
            info: *mut i32,
            info_cnt: *mut u32,
            object_name: *mut libc::mach_port_t,
        ) -> libc::c_int;
    }
    if ptr.is_null() || size == 0 {
        return false;
    }
    let mut addr = ptr as u64;
    let Some(end) = addr.checked_add(size as u64) else {
        return false;
    };
    while addr < end {
        let mut region = addr;
        let mut len: u64 = 0;
        let mut info = VmRegionBasicInfo64::default();
        let mut count = VM_REGION_BASIC_INFO_COUNT_64;
        let mut object: libc::mach_port_t = 0;
        // SAFETY: a read-only query of our own task, whose port name is a
        // plain integer the runtime wrote once at startup. Every out-pointer is
        // a live local; `info` is exactly `count` 32-bit words, which is all
        // the kernel may write for this flavor, and `object` is MACH_PORT_NULL
        // for the basic-info flavor, so there is no port right to release.
        let kr = unsafe {
            mach_vm_region(
                mach_task_self_,
                &raw mut region,
                &raw mut len,
                VM_REGION_BASIC_INFO_64,
                (&raw mut info).cast(),
                &raw mut count,
                &raw mut object,
            )
        };
        // The call returns the first region AT OR ABOVE `addr`, so a region
        // starting past it means `addr` itself is in a hole.
        if kr != libc::KERN_SUCCESS || region > addr || len == 0 {
            return false;
        }
        if info.max_protection == libc::VM_PROT_NONE {
            return false;
        }
        let Some(region_end) = region.checked_add(len) else {
            return true; // the region runs to the top of the address space
        };
        if region_end <= addr {
            return false;
        }
        addr = region_end;
    }
    true
}

pub(super) fn prim_numa_node_count() -> usize {
    1 // no sysfs/getcpu NUMA discovery
}

/// `_mi_prim_getenv`: the value of `name` into `out`, no allocation of ours.
pub(super) fn prim_getenv(name: &[u8], out: &mut [u8]) -> Option<usize> {
    // SAFETY: `name` is NUL-terminated (checked by `prim::prim_getenv`). `getenv`
    // returns null or a pointer into the process environment block, which
    // lives for the process and is read here once, byte by byte, stopping at
    // its NUL or at `out.len()`; nothing is written through it. This is not
    // safe against a concurrent `setenv`, which is the standing caveat on
    // `std::env::set_var` as well, and the same call upstream's prim makes.
    unsafe {
        let v: *const u8 = libc::getenv(name.as_ptr().cast()).cast();
        if v.is_null() {
            return None;
        }
        let mut n = 0;
        while n < out.len() {
            let b = *v.add(n);
            if b == 0 {
                return Some(n);
            }
            out[n] = b;
            n += 1;
        }
    }
    None // longer than the buffer: not an option value
}

/// `f` over the entries of `environ`, in order; see `prim::env_with`.
#[cfg(target_os = "linux")]
pub(super) fn env_with<R>(f: impl for<'e> FnOnce(EnvIter<'e>) -> R) -> R {
    unsafe extern "C" {
        static environ: *const *const u8;
    }
    // SAFETY: reading the C runtime's `environ` pointer, which it set before
    // any Rust code ran. As with `getenv` above, not safe against a
    // concurrent `setenv`.
    let p = unsafe { environ };
    f(EnvIter {
        p,
        _env: PhantomData,
    })
}

/// The entries of `environ`: a NULL-terminated array of NUL-terminated
/// `NAME=VALUE` strings that the C runtime keeps for the process. Borrowed
/// for `'e`, the scope of one [`env_with`] call: nothing is read after it,
/// and the standing caveat of every `getenv` applies, a concurrent `setenv`.
#[cfg(target_os = "linux")]
pub struct EnvIter<'e> {
    /// The next entry's slot; null for an empty environment.
    p: *const *const u8,
    _env: PhantomData<&'e [u8]>,
}

#[cfg(target_os = "linux")]
impl<'e> Iterator for EnvIter<'e> {
    type Item = EnvStr<'e>;

    fn next(&mut self) -> Option<EnvStr<'e>> {
        if self.p.is_null() {
            return None;
        }
        // SAFETY: `p` points into the NULL-terminated array and never past
        // its NULL: it moves on only from a non-null entry, so the next slot
        // is in the array too.
        let e = unsafe {
            let e = NonNull::new((*self.p).cast_mut())?;
            self.p = self.p.add(1);
            e
        };
        Some(EnvStr {
            p: e,
            _env: PhantomData,
        })
    }
}

/// A NUL-terminated string of the environment, read lazily: a comparison
/// stops at the first mismatch, so an entry that is not an option costs a
/// few bytes, not its length.
#[cfg_attr(
    not(feature = "std"),
    allow(dead_code, reason = "options read the environment only with std")
)]
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub struct EnvStr<'e> {
    p: NonNull<u8>,
    _env: PhantomData<&'e [u8]>,
}

#[cfg_attr(
    not(feature = "std"),
    allow(dead_code, reason = "options read the environment only with std")
)]
#[cfg(target_os = "linux")]
impl<'e> EnvStr<'e> {
    /// The rest after `prefix`, compared ignoring ASCII case.
    pub fn strip_prefix_ignore_ascii_case(self, prefix: &[u8]) -> Option<EnvStr<'e>> {
        for (k, &b) in prefix.iter().enumerate() {
            // SAFETY: bytes `0..k` matched non-NUL prefix bytes, so `k` is at
            // most the string's NUL; a mismatch (the NUL included) returns.
            if !unsafe { *self.p.as_ptr().add(k) }.eq_ignore_ascii_case(&b) {
                return None;
            }
        }
        Some(EnvStr {
            // Every byte up to here matched a non-NUL byte: at most the NUL.
            p: NonNull::new(self.p.as_ptr().wrapping_add(prefix.len()))?,
            _env: PhantomData,
        })
    }

    /// The bytes before the NUL.
    pub fn to_bytes(self) -> &'e [u8] {
        // SAFETY: a NUL-terminated string of the environment, borrowed for
        // `'e` (see `EnvIter`).
        unsafe { core::ffi::CStr::from_ptr(self.p.as_ptr().cast()) }.to_bytes()
    }
}

/// Fill `buf` without blocking. See [`super::os_random`].
#[cfg(target_os = "linux")]
pub(super) fn os_random(buf: &mut [u8]) -> bool {
    let mut got = 0usize;
    while let Some(rest) = buf.get_mut(got..) {
        if rest.is_empty() {
            return true;
        }
        // SAFETY: the kernel writes at most `rest.len()` bytes at `rest`,
        // which this call borrows mutably.
        let n = unsafe {
            libc::syscall(
                libc::SYS_getrandom,
                rest.as_mut_ptr(),
                rest.len(),
                libc::GRND_NONBLOCK,
            )
        };
        if n > 0 {
            got = got.saturating_add(n as usize);
        } else if n == 0 || get_errno() != Some(libc::EINTR) {
            return false;
        }
    }
    false
}

/// `bytes` to fd 2, retried on `EINTR` and short writes; see
/// [`super::prim_out_stderr`].
#[cfg(feature = "std")]
pub(super) fn prim_out_stderr(bytes: &[u8]) {
    let mut done = 0usize;
    while let Some(rest) = bytes.get(done..) {
        if rest.is_empty() {
            return;
        }
        // SAFETY: the kernel reads at most `rest.len()` bytes at `rest`,
        // which this call borrows; fd 2 is the process's standard error.
        let n = unsafe { libc::write(2, rest.as_ptr().cast(), rest.len()) };
        if n > 0 {
            done = done.saturating_add(n as usize);
        } else if n == 0 || get_errno() != Some(libc::EINTR) {
            return;
        }
    }
}

#[inline]
pub(super) fn prim_thread_id() -> usize {
    // SAFETY: no preconditions; pthread_self is async-signal-safe.
    (unsafe { libc::pthread_self() }) as usize
}

pub(super) fn prim_clock_now() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: out-param is a valid local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// `_mi_prim_process_info` (unix): the times, the major faults and the peak
/// resident set from `getrusage`; the current resident set only on Darwin.
pub(super) fn prim_process_info(info: &mut ProcessInfo) {
    // SAFETY: the out-params are valid locals. On Darwin `info` is a
    // correctly sized out-buffer for the MACH_TASK_BASIC_INFO flavor, `count`
    // states its length in natural_t units and `mach_task_self_` is this
    // process's task port; the packed struct's field is read by copy.
    unsafe {
        let mut ru: libc::rusage = core::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) == 0 {
            let ms = |tv: libc::timeval| (tv.tv_sec as usize) * 1000 + (tv.tv_usec as usize) / 1000;
            info.user_msecs = ms(ru.ru_utime);
            info.system_msecs = ms(ru.ru_stime);
            info.page_faults = ru.ru_majflt as usize;
            // `ru_maxrss` is in bytes on Darwin and in KiB elsewhere.
            info.peak_rss = if cfg!(target_vendor = "apple") {
                ru.ru_maxrss as usize
            } else {
                (ru.ru_maxrss as usize).saturating_mul(1024)
            };
        }
        // `libc::mach_task_self_` is deprecated in favour of the `mach2`
        // crate, which this dependency-free tree does not take for one port
        // constant; the symbol is a stable part of libSystem.
        #[cfg(target_vendor = "apple")]
        #[allow(deprecated)]
        {
            let mut task: libc::mach_task_basic_info = core::mem::zeroed();
            let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
            let kr = libc::task_info(
                libc::mach_task_self_,
                libc::MACH_TASK_BASIC_INFO as libc::task_flavor_t,
                (&raw mut task).cast(),
                &mut count,
            );
            if kr == libc::KERN_SUCCESS {
                info.current_rss = task.resident_size as usize;
            }
        }
    }
}

pub(super) struct TlsSlotImpl(libc::pthread_key_t);

pub(super) fn tls_new(dtor: Option<TlsDtor>) -> Option<TlsSlotImpl> {
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: out-param is a valid local; dtor has the exact pthread signature
    // and fires at thread exit for non-null values.
    let r = unsafe { libc::pthread_key_create(&mut key, dtor) };
    if r == 0 { Some(TlsSlotImpl(key)) } else { None }
}

#[inline]
pub(super) fn tls_get(slot: &TlsSlotImpl) -> *mut c_void {
    // SAFETY: key came from a successful pthread_key_create, never deleted.
    unsafe { libc::pthread_getspecific(slot.0) }
}

#[inline]
pub(super) fn tls_set(slot: &TlsSlotImpl, value: *mut c_void) {
    // SAFETY: as tls_get.
    unsafe { libc::pthread_setspecific(slot.0, value) };
}

pub(super) fn tls_raw(slot: &TlsSlotImpl) -> usize {
    slot.0 as usize
}

pub(super) fn tls_from_raw(raw: usize) -> TlsSlotImpl {
    TlsSlotImpl(raw as libc::pthread_key_t)
}
