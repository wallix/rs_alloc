//! OS primitive layer (mirrors upstream `src/prim/*`). One backend per
//! platform, selected at compile time; under miri a registry-backed [`mock`]
//! stands in so the layers above stay testable where FFI cannot run.
//!
//! This module is one of the few allowed `unsafe`: every block
//! carries its SAFETY invariant, and everything above talks to the safe-ish
//! surface in [`crate::os`].

#[cfg(all(windows, not(miri)))]
mod windows;
#[cfg(all(windows, not(miri)))]
use windows as sys;

#[cfg(all(unix, not(miri)))]
mod unix;
#[cfg(all(unix, not(miri)))]
use unix as sys;

// Wasm is neither `windows` nor `unix`, so it needs its own arm: one linear
// memory that only grows, no page protection, no clock, one thread.
#[cfg(all(target_arch = "wasm32", not(miri)))]
mod wasm;
#[cfg(all(target_arch = "wasm32", not(miri)))]
use wasm as sys;

#[cfg(miri)]
pub mod mock;
#[cfg(miri)]
use mock as sys;

// A target with no OS at all — a microcontroller, where memory is a region the
// linker reserved. `riscv32imac-unknown-none-elf` is none of the four above;
// without this fifth arm no `sys` would be named at all.
//
// ALWAYS COMPILED, so it is type-checked and unit-tested on the host;
// SELECTED only where no arm above matches, so no hosted build uses it.
#[cfg_attr(
    any(windows, unix, all(target_arch = "wasm32", not(miri)), miri),
    allow(dead_code)
)]
pub mod fixed;
#[cfg(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32")))]
use fixed as sys;

use core::ffi::c_void;

/// OS error code (`GetLastError` on Windows, `errno` on unix, synthetic in mock).
pub type PrimError = u32;

/// Static memory-subsystem facts, queried once at startup (`_mi_prim_mem_init`).
#[derive(Debug, Clone, Copy)]
pub struct MemConfig {
    /// OS page size (4 KiB on x86-64, 16 KiB on Apple Silicon).
    pub page_size: usize,
    /// Granularity of address reservations (64 KiB on Windows, = page elsewhere).
    pub alloc_granularity: usize,
    /// Large/huge page size, 0 if unavailable to this process.
    pub os_large_page_size: usize,
    /// OS overcommits (Linux) — commits may lazily succeed and fault later.
    pub os_has_overcommit: bool,
    /// Part of a mapping can be freed (`munmap` yes; `VirtualFree` no).
    #[allow(
        dead_code,
        reason = "upstream's OS configuration, read by the fixed backend's tests"
    )]
    pub has_partial_free: bool,
}

/// Whether [`Reservation::release`] actually returns memory to the host.
///
/// True everywhere except wasm: `munmap` and `VirtualFree(MEM_RELEASE)` both
/// release the whole mapping (only PARTIAL free differs between them — that is
/// [`MemConfig::has_partial_free`], a different property). On wasm linear
/// memory can only grow, so a release is a no-op and a mapping handed to it
/// would otherwise be unreachable forever. [`crate::os::os_free`] keys on this to
/// hand such blocks to [`crate::arena::adopt_os_block`] instead, which is the
/// allocator's ONLY recycling layer on such a platform: mimalloc 2.x has no
/// segment cache, its arenas fill that role.
///
/// A `const`, not a `MemConfig` field, so the adoption path folds away
/// entirely on every platform whose free works.
pub const FREE_RETURNS_MEMORY: bool = !cfg!(all(target_arch = "wasm32", not(miri)));

mod reservation;
#[cfg(any(test, feature = "__testing"))]
pub use reservation::Origin;
pub use reservation::{Range, Reservation, Span};

/// What a backend's `alloc` returns; [`Reservation::reserve`] wraps it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Alloc {
    /// Base of the mapping — also what the backend's `free` receives.
    pub ptr: *mut u8,
    /// Backed by large/huge pages (cannot be partially decommitted).
    pub is_large: bool,
    /// Memory is guaranteed zero (fresh OS pages).
    pub is_zero: bool,
}

/// Query static memory configuration.
pub fn prim_mem_init() -> MemConfig {
    sys::prim_mem_init()
}

/// Whether `[ptr, ptr+size)` is reserved or committed by the OS.
///
/// Used by `manage_os_memory_ex` so an unmapped lie cannot become an arena.
/// Best-effort: a racing unmap can flip the answer.
pub fn range_is_reserved(ptr: *const u8, size: usize) -> bool {
    if ptr.is_null() || size == 0 {
        return false;
    }
    sys::range_is_reserved(ptr, size)
}

/// Number of NUMA nodes (≥ 1): the real count on Windows, 1 elsewhere.
pub fn prim_numa_node_count() -> usize {
    sys::prim_numa_node_count().max(1)
}

/// Copy the value of the environment variable `name` — NUL-terminated ASCII —
/// into `out`, **without allocating** (`_mi_prim_getenv`). `Some(len)` with the
/// value's byte length when the variable is set and fits; `None` when it is
/// unset, empty on Windows (the API reports both as 0 and upstream's prim
/// treats both as unset), or longer than `out`.
///
/// `std::env::var` would allocate an owned key and value per lookup: 38
/// options x 2 prefixes, **hundreds of allocations through the global
/// allocator on the first allocation of every process**, inside the heap
/// being set up. Hosted platforms only: a firmware has
/// no environment, wasm has no raw `getenv`, and Miri interprets `std::env`
/// itself, so `options.rs` keeps a `std::env` fallback for those.
#[cfg(all(any(windows, unix), not(miri)))]
#[cfg_attr(
    not(feature = "std"),
    allow(dead_code, reason = "options read the environment only with std")
)]
pub fn prim_getenv(name: &[u8], out: &mut [u8]) -> Option<usize> {
    debug_assert_eq!(name.last(), Some(&0), "getenv: name must be NUL-terminated");
    if name.last() != Some(&0) || out.is_empty() {
        return None;
    }
    sys::prim_getenv(name, out)
}

/// Call `f` with the entries of the process environment, each a
/// `NAME=VALUE` [`EnvStr`], in order — one walk of `environ`, without
/// allocating, and with comparisons that stop at the first mismatch. Linux
/// only (glibc and musl export `environ`; a macOS dylib has to go through
/// `_NSGetEnviron`, and Windows has no such block of C strings).
///
/// For `options.rs`, which needs 38 options under two prefixes: as 76
/// [`prim_getenv`] calls that is 76 walks of the whole environment, 17,372
/// instructions inside libc and 27,011 inclusive on the first allocation of
/// every process — 2 % of a one-line `sort` (callgrind). One walk that looks
/// only at entries starting with either prefix does the same job.
///
/// The entries are borrowed for the call only. As with every `getenv`, a
/// concurrent `setenv` is not supported.
#[cfg(all(target_os = "linux", not(miri)))]
#[cfg_attr(
    not(feature = "std"),
    allow(dead_code, reason = "options read the environment only with std")
)]
pub fn env_with<R>(f: impl for<'e> FnOnce(EnvIter<'e>) -> R) -> R {
    sys::env_with(f)
}

#[cfg(all(target_os = "linux", not(miri)))]
pub use sys::EnvIter;
#[cfg(all(target_os = "linux", not(miri), feature = "std"))]
pub use sys::EnvStr;

/// Fill `buf` from the OS's random source; false when it refuses.
///
/// Windows: `BCryptGenRandom` with the system-preferred RNG.
///
/// Linux: `getrandom(2)` and `GRND_NONBLOCK`. Failure can mean `ENOSYS`
/// before Linux 3.17, `EPERM` under seccomp, or `EAGAIN` before the entropy
/// pool is ready. On failure, `std` builds try `/dev/urandom`. The syscall
/// needs no path or file descriptor, even in a chroot, with a full
/// descriptor table, or without `std`. Calling it directly avoids the glibc
/// 2.25 `getrandom` symbol so the preload library loads on glibc 2.17.
#[cfg(all(any(target_os = "linux", windows), not(miri)))]
pub fn os_random(buf: &mut [u8]) -> bool {
    sys::os_random(buf)
}

/// Cheap unique id of the calling thread (the heap-ownership key).
#[inline]
pub fn prim_thread_id() -> usize {
    sys::prim_thread_id()
}

/// Allocation error codes shared by the supported Unix targets.
pub const ENOMEM: i32 = 12;
/// See [`ENOMEM`].
pub const EINVAL: i32 = 22;
/// `EFAULT`, passed to the error hook for corrupted metadata: a free-list
/// link, a block's padding. The same on every supported target.
pub const EFAULT: i32 = 14;
/// `EAGAIN`, passed to the error hook for a double free.
pub const EAGAIN: i32 = if cfg!(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
)) {
    35
} else {
    11
};
/// `EOVERFLOW`, passed to the error hook for a size computation that
/// overflows; the default handler reports it as `ENOMEM`, as upstream.
pub const EOVERFLOW: i32 = if cfg!(any(target_os = "linux", target_os = "android")) {
    75
} else if cfg!(any(target_os = "solaris", target_os = "illumos")) {
    79
} else if cfg!(windows) {
    132
} else {
    84
};

/// Read the calling thread's C `errno` on Linux, Android, Apple targets,
/// FreeBSD, DragonFly, NetBSD, OpenBSD, illumos, and Solaris. Return zero
/// under Miri and on other targets, including Windows.
#[inline]
pub fn errno() -> i32 {
    #[cfg(all(unix, not(miri)))]
    {
        sys::get_errno().unwrap_or(0)
    }
    #[cfg(not(all(unix, not(miri))))]
    {
        0
    }
}

/// Set the calling thread's C `errno` on the targets where [`errno`] reads
/// it. Writes have no effect elsewhere or under Miri.
///
/// Allocation failures can precede a system call when `count * size`
/// overflows, the alignment is invalid, or the size exceeds any mapping.
#[inline]
#[cfg_attr(not(all(unix, not(miri))), allow(unused_variables))]
pub fn set_errno(code: i32) {
    #[cfg(all(unix, not(miri)))]
    sys::set_errno(code);
}

/// Monotonic clock in nanoseconds (purge delays, stats).
pub fn prim_clock_now() -> u64 {
    sys::prim_clock_now()
}

/// `_mi_prim_process_info`: what the OS reports about the process, written
/// over `info`'s defaults (times, resident set, page faults). Nothing where
/// it reports nothing.
#[cfg_attr(
    not(all(any(unix, windows), not(miri))),
    allow(unused_variables, clippy::needless_pass_by_ref_mut)
)]
pub fn prim_process_info(info: &mut crate::stats::ProcessInfo) {
    #[cfg(all(any(unix, windows), not(miri)))]
    sys::prim_process_info(info);
}

/// `bytes` to standard error, best effort.
///
/// On unix straight to fd 2, not through `std::io::stderr()`: its reentrant
/// lock and `write_all` carry panics (a lock-count `expect`, a `RefCell`
/// borrow, a reslice by the returned count) that an `Allocator` method may
/// not reach (`tools/no-unwind-scan.sh`). Stderr is unbuffered either way, so
/// the bytes are the same; only the lock is gone, and these are whole lines
/// written in one call.
#[cfg(feature = "std")]
pub fn prim_out_stderr(bytes: &[u8]) {
    #[cfg(all(unix, not(miri)))]
    sys::prim_out_stderr(bytes);
    #[cfg(not(all(unix, not(miri))))]
    {
        use std::io::Write;
        let _ = std::io::stderr().write_all(bytes);
    }
}

/// Whether the process is exiting: `ExitProcess` has started, and every other
/// thread has already been terminated wherever it stood.
#[cfg(all(windows, not(miri)))]
pub fn process_exiting() -> bool {
    sys::process_exiting()
}

/// Platform-native TLS destructor signature. On x86-64/aarch64 the `"system"`
/// and `"C"` ABIs coincide; the alias exists so each backend hands its OS the
/// exact type it expects.
#[cfg(all(windows, not(miri)))]
pub type TlsDtor = unsafe extern "system" fn(*const c_void);
/// Platform-native TLS destructor signature (pthread form).
#[cfg(any(not(windows), miri))]
pub type TlsDtor = unsafe extern "C" fn(*mut c_void);

/// A dynamically-created TLS slot whose destructor runs at thread exit with
/// the slot's value, if non-null (`FlsAlloc` / `pthread_key_create`). This is
/// the hook `mi_thread_done` hangs off.
pub struct TlsSlot(sys::TlsSlotImpl);

impl TlsSlot {
    /// Create a slot. `None` if the OS is out of TLS indices.
    ///
    /// # Safety
    /// `dtor`, if any, is sound to call at the exit of any thread with every
    /// non-null value [`set`](Self::set) stores in the slot on that thread:
    /// `set` is safe, so the caller keeps the slot (and its
    /// [`into_raw`](Self::into_raw) value) from code that could store
    /// anything else.
    ///
    /// ```compile_fail,E0133
    /// use rs_alloc::tooling::prim::TlsSlot;
    /// unsafe extern "C" fn dtor(p: *mut core::ffi::c_void) {
    ///     unsafe { p.cast::<u8>().write(0) }
    /// }
    /// let slot = TlsSlot::new(Some(dtor)).unwrap();
    /// slot.set(8 as *mut _);
    /// ```
    pub unsafe fn new(dtor: Option<TlsDtor>) -> Option<TlsSlot> {
        sys::tls_new(dtor).map(TlsSlot)
    }

    /// Read the calling thread's value (null if never set).
    #[inline]
    pub fn get(&self) -> *mut c_void {
        sys::tls_get(&self.0)
    }

    /// Set the calling thread's value.
    #[inline]
    pub fn set(&self, value: *mut c_void) {
        sys::tls_set(&self.0, value)
    }

    /// The slot's raw OS handle (for storing in an atomic; slots live for the
    /// process, so the handle never dangles).
    pub fn into_raw(self) -> usize {
        sys::tls_raw(&self.0)
    }

    /// Rebuild a slot from [`into_raw`](Self::into_raw)'s value.
    ///
    /// # Safety
    /// `raw` must come from `into_raw` of a slot created in this process.
    pub unsafe fn from_raw(raw: usize) -> TlsSlot {
        TlsSlot(sys::tls_from_raw(raw))
    }
}

// SAFETY: a TLS slot handle is an index into per-thread storage; sharing the
// handle across threads is the entire point (each thread sees its own value).
unsafe impl Send for TlsSlot {}
// SAFETY: as above — get/set only touch calling-thread state.
unsafe impl Sync for TlsSlot {}

/// Round `n` up to a multiple of power-of-two `align`.
#[inline]
pub(crate) const fn align_up(n: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (n + align - 1) & !(align - 1)
}

/// Checked sibling of [`align_up`]. `None` when `n + align - 1` overflows.
/// Only the Windows backend's large-page path rounds a
/// caller size up by an OS-reported unit; the others add before they align.
#[cfg(all(windows, not(miri)))]
#[inline]
pub(crate) fn align_up_checked(n: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    n.checked_add(align - 1).map(|s| s & !(align - 1))
}
