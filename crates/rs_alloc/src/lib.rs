//! rs_alloc core — a Rust port of mimalloc v3.7.2.
//!
//! The module map mirrors upstream's C files 1:1, so every comparison with the
//! oracle has a shared map.
//!
//! Shared heaps used from each thread through a thread-local theap, slice
//! arenas, lock-free cross-thread frees (the loom-modeled owned bit of
//! `xthread_free`), per-page abandonment at thread exit and reclaim on free
//! and on allocation. No global lock on the alloc/free paths.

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

/// `true` where `prim::protect` can actually protect a page: the OS backends
/// and the miri mock.
///
/// A guarded object ends at a `PROT_NONE` page, so an overflow faults on the
/// first byte past the object. `prim::fixed` and `prim::wasm` have no MMU
/// and return `Err` from `protect`, so `page::GUARDED` is off there and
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
/// no OS behind it.
pub(crate) const FIXED_REGION: bool = cfg!(all(
    not(miri),
    not(windows),
    not(unix),
    not(target_arch = "wasm32")
));

/// `true` where memory is ONE region the linker handed over AND there is one
/// thread to serve from it: [`FIXED_REGION`] under `--cfg
/// rs_alloc_single_threaded`.
///
/// There is no environment and no tuner on a chip, so the option table is
/// the compiled-in defaults: `options::option_set` is a no-op there.
pub(crate) const ONE_REGION: bool = FIXED_REGION && cfg!(rs_alloc_single_threaded);

/// The atomics `bitmap` is built over. `tests/loom_bitmap.rs` compiles
/// that file over loom's instead.
#[cfg(loom)]
mod loom_sync {
    pub use core::sync::atomic::fence;
    pub use core::sync::atomic::{AtomicUsize, Ordering};
}

// The mimalloc v3.7.2 core, a module per upstream file
// (`docs/upstream-map.md`).
pub(crate) mod alloc;
pub(crate) mod alloc_aligned;
pub(crate) mod arena;
pub(crate) mod arena_abandon;
pub(crate) mod arena_page;
pub(crate) mod bitmap;
pub(crate) mod fork;
pub(crate) mod free;
pub(crate) mod geometry;
pub(crate) mod heap;
mod hooks;
pub(crate) mod memid;
pub(crate) mod mimalloc;
pub(crate) mod options;
pub(crate) mod os;
pub(crate) mod page;
pub(crate) mod page_map;
pub(crate) mod pages;
pub(crate) mod prim;
pub(crate) mod process;
/// Kani proof harnesses. `cfg(kani)`-only: absent from every shipped
/// build, so it costs the crate nothing.
#[cfg(kani)]
mod proofs;
pub(crate) mod random;
#[cfg(feature = "guarded")]
pub(crate) mod sample;
pub(crate) mod stats;
pub(crate) mod subproc;
pub(crate) mod theap;
pub(crate) mod visit;

// The crate's surface is `good_size`, the version constants and the
// fixed-region API below. The `#[doc(hidden)]` facades re-export what the
// workspace's other crates call; they are not a stable interface.
#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod capi;
#[doc(hidden)]
pub mod tooling;

/// The fixed-region backend's public half: what a firmware calls to hand the
/// allocator its memory before the first allocation, and the `const`
/// arithmetic that sizes the region. Selected as the backend only on a target
/// with no OS; compiled everywhere.
pub mod fixed {
    pub use crate::prim::fixed::{
        ARENA_SLICE_SIZE, FERR_GEOMETRY, FERR_MISALIGNED, FERR_REGISTERED, FERR_TOO_SMALL,
        FIXED_PAGE, LARGEST_SHARED_ALLOC, MIN_REGION, PrimError, REGION_ALIGN, Region, Shape,
        good_region_size, init_region, region_capacity, region_contains, region_for,
        region_for_allocs, region_stats, shape_of, singleton_slices, usable_bytes,
    };
}

pub use alloc::good_size;

/// Our own semantic version, from the crate manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The mimalloc version we are API- and ABI-compatible with, in mimalloc's
/// encoding (major·10⁴ + minor·10² + patch): v3.7.2. `mi_version()` reports this.
pub const MI_COMPAT_VERSION: i32 = 30702;

/// mimalloc-encoded compat version, as reported by the C ABI `mi_version()`.
#[inline]
pub const fn version() -> i32 {
    MI_COMPAT_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_v3_7_2_compat() {
        assert_eq!(version(), 30702);
    }
}
