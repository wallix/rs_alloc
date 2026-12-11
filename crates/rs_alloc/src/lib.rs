//! rs_alloc core — a Rust port of mimalloc 2.4.5.
//!
//! The module map mirrors upstream's C files 1:1, so every comparison with the
//! oracle has a shared map.
//!
//! Per-thread heaps, lock-free cross-thread frees (the loom-modeled
//! xthread/delayed protocol), thread-exit abandonment and segment reclaim. No
//! global lock anywhere on the alloc/free paths.

#![cfg_attr(not(feature = "std"), no_std)]
#![deny(missing_docs)]
// The modules are `pub(crate)`, and an item in one says `pub` when a facade
// below re-exports it or `pub(crate)` when none may.
#![allow(clippy::redundant_pub_crate)]

// ---------------------------------------------------------------------------
// The three things the crate uses `std` for, with their `no_std` fallbacks.
//
// These live here, above the `mod` lines, because `macro_rules!` is TEXTUALLY
// scoped — a macro defined after a module is invisible inside it.
// ---------------------------------------------------------------------------

/// End the process immediately, without unwinding.
///
/// A double free, a corrupted free list and a failed TLS slot all reach this:
/// the allocator's contract is that it aborts rather than continues, and
/// unwinding out of `free` into a C caller is not an option (which is why the
/// release profile is `panic = "abort"`).
///
/// Without `std` there is no `process::abort`, so this panics and relies on the
/// deliverable's panic strategy. **A `no_std` consumer MUST build with
/// `panic = "abort"`**, or an abort becomes an unwind and the guarantee is
/// gone.
#[cold]
#[inline(never)]
pub(crate) fn abort() -> ! {
    #[cfg(feature = "std")]
    {
        std::process::abort()
    }
    #[cfg(not(feature = "std"))]
    {
        panic!("rs_alloc: abort (build a no_std consumer with panic = \"abort\")")
    }
}

/// Whether this build is the shape `tools/no-unwind-scan.sh` proves free of
/// panics on every path an `Allocator` method reaches: x86-64 Linux, no debug
/// assertions, `opt-level` 2 or 3 (`build.rs`), the default features and none
/// of the `loom`, `kani` or `rs_alloc_single_threaded` cfgs. The scan counts
/// the panic call sites in the machine code under fat LTO and under Cargo's
/// default release profile, and holds both to zero in CI. At `opt-level` `s`,
/// `z` and 1 a few table indexes keep their bounds checks, so it is `false`.
///
/// One shape it cannot tell apart: a release profile that turns
/// `overflow-checks` on. Neither `cfg` nor a build script can see that
/// setting. The debug test suite runs with overflow checks, so no tested path
/// overflows; one that did would be reading corrupted state.
///
/// `rs_alloc_api` reads it: where it is `true` its `Allocator` methods run
/// bare, and elsewhere under a guard that turns an unwind into an abort. A
/// downstream crate cannot see this crate's features through `cfg`, so the
/// answer has to come from here. Not a stable interface.
#[doc(hidden)]
pub const NO_UNWIND_PROVEN: bool = cfg!(all(
    target_arch = "x86_64",
    target_os = "linux",
    target_env = "gnu",
    not(debug_assertions),
    rs_alloc_opt_scanned,
    feature = "std",
    not(any(
        feature = "debug_checks",
        feature = "profile",
        feature = "secure",
        loom,
        kani,
        rs_alloc_single_threaded,
    ))
));

/// A `thread_local!` that survives `no_std` — the single-heap profile.
///
/// With `std` this expands to `std::thread_local!` unchanged, so the shipped
/// build keeps the const-init, `!Drop` fast path.
///
/// Without it there is no thread-local storage and, on the targets this crate
/// serves without `std`, no second thread either: `prim::fixed::prim_thread_id`
/// returns a constant and its TLS is a fixed table whose destructors never run,
/// because there is no thread exit. So a "thread-local" becomes a plain
/// `static` — which is not a compromise but the point of the profile: one heap,
/// no TLS lookup at all, a SHORTER fast path than the threaded one.
/// **`wasm32-unknown-unknown` takes the single-`static` arm too, not just
/// `no_std`.** That target has exactly one thread unless the atomics+threads
/// proposal is on, which `prim/wasm.rs` assumes. A
/// `std::thread_local!` there still links lazy initialisation, destructor
/// registration and the "accessed during or after destruction" panic — none of
/// which can ever run — and the strings for it ship in every module.
///
/// `target_feature = "atomics"` is the precise switch: it is what
/// `-C target-feature=+atomics` sets to build wasm WITH threads, and such a
/// build keeps real TLS.
macro_rules! rs_thread_local {
    ($($(#[$m:meta])* static $N:ident: $T:ty = const $init:block;)*) => {
        #[cfg(all(feature = "std", not(all(target_arch = "wasm32", target_os = "unknown", not(target_feature = "atomics")))))]
        std::thread_local! {
            $($(#[$m])* static $N: $T = const $init;)*
        }
        $(
            #[cfg(any(not(feature = "std"), all(target_arch = "wasm32", target_os = "unknown", not(target_feature = "atomics"))))]
            $(#[$m])*
            static $N: $crate::SingleThreadCell<$T> =
                $crate::SingleThreadCell::new($init);
        )*
    };
}

// The `no_std` build asserts single-threadedness, so it must be OPTED INTO.
//
// Three things in a `no_std` build are sound only because there is exactly one
// thread: [`SingleThreadCell`]'s `unsafe impl Sync`, `prim::fixed`'s constant
// thread id and never-contended spin lock, and `options`' 64-bit atomics split
// into `AtomicU32` halves. None of them is checkable at compile time, and none
// of them fails loudly if the assumption breaks — they corrupt quietly.
//
// A doc comment is not a guard. `no_std` here therefore requires
// `--cfg rs_alloc_single_threaded`, so that using this allocator on a bare-metal
// target is a decision somebody wrote down rather than a default they
// inherited. There is no cost to it and no way around it:
//
// ```text
// RUSTFLAGS="--cfg rs_alloc_single_threaded" cargo build --no-default-features
// ```
//
// If your target has more than one thread touching the allocator, do not set
// it — enable the `std` feature instead, or the port is not done.
#[cfg(all(not(feature = "std"), not(rs_alloc_single_threaded), not(doc)))]
compile_error!(
    "rs_alloc's no_std build assumes a SINGLE THREAD (SingleThreadCell's \
     `unsafe impl Sync`, prim::fixed's constant thread id and spin lock, and \
     options' split 64-bit atomics all depend on it). Confirm that is true of \
     your target and opt in with `--cfg rs_alloc_single_threaded`, or enable the \
     `std` feature. See the crate docs on SingleThreadCell."
);

/// The single-thread half of [`rs_thread_local!`]: a `static` with a `.with()`.
#[cfg(any(
    not(feature = "std"),
    all(
        target_arch = "wasm32",
        target_os = "unknown",
        not(target_feature = "atomics")
    )
))]
pub(crate) struct SingleThreadCell<T>(T);

#[cfg(any(
    not(feature = "std"),
    all(
        target_arch = "wasm32",
        target_os = "unknown",
        not(target_feature = "atomics")
    )
))]
// SAFETY: only ever constructed by `rs_thread_local!`, and only on a target
// this crate serves single-threaded: a `no_std` build (which must opt in with
// `--cfg rs_alloc_single_threaded`), or `wasm32-unknown-unknown` without the atomics
// proposal, where `prim/wasm.rs` assumes one thread.
// The same standing assumption as `prim::fixed` (constant thread id, TLS
// destructors that never fire, a spin lock that never contends). With one
// thread there is no other referent, so shared access cannot race. A build on a
// target that grows threads must revisit this type FIRST — which is what the
// `target_feature = "atomics"` half of the condition above is there to catch.
unsafe impl<T> Sync for SingleThreadCell<T> {}

#[cfg(any(
    not(feature = "std"),
    all(
        target_arch = "wasm32",
        target_os = "unknown",
        not(target_feature = "atomics")
    )
))]
impl<T> SingleThreadCell<T> {
    pub(crate) const fn new(v: T) -> Self {
        Self(v)
    }
    /// Mirrors `LocalKey::with`.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.0)
    }
    /// Mirrors `LocalKey::try_with`, which `options::out_fmt` uses so that a
    /// hook called after the thread's locals are gone does not panic. A
    /// `static` is never gone, so this always succeeds.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "the signature is `LocalKey::try_with`'s"
    )]
    pub(crate) fn try_with<R>(
        &self,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, core::convert::Infallible> {
        Ok(f(&self.0))
    }
}

/// `true` exactly when this build has ONE thread for the life of the program,
/// so that `prim::prim_thread_id()` is a compile-time constant.
///
/// That is two targets: the bare-metal `prim::fixed` backend, which the crate
/// refuses to build without `--cfg rs_alloc_single_threaded`, and
/// `wasm32-unknown-unknown` without the atomics proposal, where
/// `prim/wasm.rs` returns one id. It is **not**
/// `rs_alloc_single_threaded` alone: on a hosted target that cfg only unlocks the
/// fixed backend's unit tests, the OS prim still hands out real thread ids,
/// and the suite spawns threads.
///
/// What it buys: the cross-thread machinery — abandoning a segment when a
/// thread ends, adopting one back, the delayed-free list a remote free lands
/// on — is code that CANNOT execute here; `rs_alloc_single_threaded` alone prunes
/// none of it (an ESP32-S3 image keeps `adopt_segment`, 1,154 B, and
/// `drain_delayed`, 995 B). Each consumer of this constant folds one branch
/// so that code becomes provably unreachable and the linker drops it; where a
/// hosted build would have compared thread ids, it still does.
///
/// A `const`, not a `cfg`, so every site reads as `if ONE_THREAD` and a host
/// build compiles both arms — the pruned code is type-checked and unit-tested
/// everywhere, and only linked where it can run.
pub(crate) const ONE_THREAD: bool = cfg!(any(
    all(
        rs_alloc_single_threaded,
        not(miri),
        not(windows),
        not(unix),
        not(target_arch = "wasm32")
    ),
    all(
        target_arch = "wasm32",
        target_os = "unknown",
        not(target_feature = "atomics")
    )
));

/// `true` where `prim::protect` can actually protect a page: the OS backends
/// and the miri mock.
///
/// A guarded object ends at a `PROT_NONE` page, so an overflow faults on the
/// first byte past the object. `prim::fixed` and `prim::wasm` have no MMU
/// and return `Err` from `protect`, so `types::MI_GUARDED` is off there and
/// the sampler is compiled out: a runtime gate (`guarded_rate`) cannot remove
/// it, as a linker cannot prove a field is zero.
pub(crate) const GUARD_PAGES: bool = cfg!(any(unix, windows, miri));

/// `true` where committing, purging and protecting memory are real OS calls
/// (`prim::unix`, `prim::windows`, and miri's mock, which tests the same
/// paths). On wasm and a fixed region they are no-ops, so everything that
/// exists only to drive them folds away on this constant: commit-on-claim,
/// commit on demand and both purge delays. The runtime
/// gates (`purge_delay`, a chunk's `committed` bit) cannot remove that code,
/// for the reason `GUARD_PAGES` gives. Measured on the wasm size gate: they
/// add 2,768 bytes gzipped to a 20,873-byte module.
pub(crate) const OS_PAGES: bool = cfg!(any(unix, windows, miri));

/// `true` where the prim is `prim::fixed`: one region, handed over once, with
/// no OS behind it. The arena layer folds on this constant — there is nothing
/// to reserve from, and a range managed from outside would carve its chunks
/// on absolute segment boundaries, which are not this target's strides
/// ([`REGION_STRIDES`]).
pub(crate) const FIXED_REGION: bool = cfg!(all(
    not(miri),
    not(windows),
    not(unix),
    not(target_arch = "wasm32")
));

/// `true` where segments are carved at `SEGMENT_SIZE` strides from the
/// region's base rather than from address zero: [`FIXED_REGION`].
///
/// A hosted allocator recovers a block's segment by masking the pointer, so
/// its segments are `SEGMENT_SIZE`-aligned. A region in a fixed RAM map
/// would pay that alignment as the gap the linker leaves before it: up to
/// `SEGMENT_SIZE - 1` bytes, 4 MiB on a 32-bit target. The backend holds
/// the region's base, so `ptr_segment` masks the offset from it instead,
/// every alignment the backend serves is measured from that base, and a
/// region needs only `MAX_ALIGN_SIZE` alignment. Upstream has no
/// counterpart: `mi_manage_os_memory` aligns the range it is given up to a
/// segment and loses the front.
pub(crate) const REGION_STRIDES: bool = FIXED_REGION;

/// `true` where memory is ONE region the linker handed over AND there is one
/// thread to serve from it: [`FIXED_REGION`] under `--cfg rs_alloc_single_threaded`,
/// i.e. the first arm of [`ONE_THREAD`].
///
/// A hosted allocator manages many OS ranges, and four of its structures
/// exist only for that: **arenas** (reserved OS ranges carved into segment
/// chunks), the **segment map** (which of the address space's ranges are
/// ours), a **runtime option table** (read from the environment, settable at
/// run time), and a **RAM-resident heap sentinel** (a template every new
/// thread's heap is copied from). On a chip there is no OS to reserve from,
/// exactly one range whose bounds the backend already holds, no environment
/// and no tuner, and one heap for the life of the program. Each of the four
/// folds on this constant to what a single region needs — nothing, a bounds
/// check, the compiled-in defaults, a copy from flash — and the linker drops
/// the rest.
///
/// What a firmware loses by it, stated rather than hidden: `options::option_set` is
/// a no-op there, and — on [`FIXED_REGION`], which this implies —
/// `arena::reserve_*` and `manage_os_memory_ex` return `Err`. Neither has a
/// working meaning on a chip: an arena carved from the one region only adds
/// an indirection to the same bytes, and a target with no environment has
/// no run-time tuner.
pub(crate) const ONE_REGION: bool = FIXED_REGION && cfg!(rs_alloc_single_threaded);

mod abandon;
pub(crate) mod alloc;
pub(crate) mod alloc_aligned;
pub(crate) mod arena;
mod bitmap;
/// The atomics `bitmap` is built over. `tests/loom_bitmap.rs` compiles that
/// file over loom's instead.
#[cfg(loom)]
mod loom_sync {
    pub use core::sync::atomic::{AtomicUsize, Ordering};
}
/// Coordinate allocator spin locks across fork with `pthread_atfork`.
#[cfg(all(unix, not(miri)))]
mod fork;
pub(crate) mod free;
pub(crate) mod heap;
mod hooks;
pub(crate) mod init;
pub(crate) mod options;
pub(crate) mod os;
pub(crate) mod page;
pub(crate) mod page_queue;
pub(crate) mod prim;
/// Kani proof harnesses. `cfg(kani)`-only: absent from every shipped
/// build, so it costs the crate nothing.
#[cfg(kani)]
mod proofs;
pub(crate) mod random;
/// Raw memory primitives, siblings of the algorithm modules.
mod raw;
pub(crate) mod segment;
pub(crate) mod segment_map;
// Wired into the segment paths only on wasm;
// native builds compile it for its unit tests, so its items are "unused"
// there by design.
#[cfg_attr(not(all(target_arch = "wasm32", not(miri))), allow(dead_code))]
pub(crate) mod slice_pool;
pub(crate) mod stats;
pub(crate) mod types;

// The crate's surface is `good_size`, the version constants and the
// fixed-region API below. The `#[doc(hidden)]` facades re-export what the
// workspace's other crates call; they are not a stable interface.
#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod capi;
#[cfg(feature = "__testing")]
#[doc(hidden)]
pub mod testing;
#[doc(hidden)]
pub mod tooling;

/// The fixed-region backend's public half: what a firmware calls to hand the
/// allocator its memory before the first allocation, and the `const`
/// arithmetic that sizes the region. Selected as the backend only on a target
/// with no OS; compiled everywhere.
pub mod fixed {
    pub use crate::prim::fixed::{
        FERR_GEOMETRY, FERR_MISALIGNED, FERR_REGISTERED, FERR_TOO_SMALL, FIXED_PAGE,
        LARGEST_SHARED_ALLOC, MIN_REGION, PrimError, REGION_ALIGN, Region, Shape,
        dedicated_segments, good_region_size, init_region, region_capacity, region_contains,
        region_for, region_for_allocs, region_stats, shape_of, usable_bytes,
    };
}

pub use page_queue::good_size;

/// Rebuild a pointer at `addr` keeping `p`'s provenance. Used wherever an
/// address round-trips through an integer (atomic words, encoded links):
/// provenance and reachability follow POINTERS.
#[inline]
pub(crate) fn ptr_with_addr<T>(p: *mut T, addr: usize) -> *mut T {
    p.with_addr(addr)
}

/// Our own semantic version, from the crate manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The mimalloc version we are API- and ABI-compatible with, in mimalloc's
/// encoding (major·10⁴ + minor·10² + patch): v2.4.5. `mi_version()` reports this.
pub const MI_COMPAT_VERSION: i32 = 20405;

/// mimalloc-encoded compat version, as reported by the C ABI `mi_version()`.
#[inline]
pub const fn version() -> i32 {
    MI_COMPAT_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_v2_4_5_compat() {
        assert_eq!(version(), 20405);
    }
}
