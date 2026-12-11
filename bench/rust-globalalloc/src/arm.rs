//! The `#[global_allocator]` of the GlobalAlloc workloads: rs_alloc by
//! default; upstream C mimalloc (the oracle pin, linked statically) with
//! `--features upstream`, through the `mi_*_aligned` calls the `mimalloc`
//! crate makes, so the two arms run the same Rust program. `--features cabi`
//! makes the same calls into rs_alloc's C ABI: the upstream arm's program,
//! with rs_alloc under it.
#[cfg(not(any(feature = "upstream", feature = "cabi")))]
pub type Arm = rs_alloc_api::RsAlloc;
#[cfg(not(any(feature = "upstream", feature = "cabi")))]
pub const ARM: Arm = rs_alloc_api::RsAlloc;

// Links the `mi_*` exports.
#[cfg(all(feature = "cabi", not(feature = "upstream")))]
use rs_alloc_ffi as _;

#[cfg(any(feature = "upstream", feature = "cabi"))]
mod up {
    use core::alloc::{GlobalAlloc, Layout};
    use core::ffi::c_void;

    unsafe extern "C" {
        fn mi_malloc_aligned(size: usize, align: usize) -> *mut c_void;
        fn mi_zalloc_aligned(size: usize, align: usize) -> *mut c_void;
        fn mi_realloc_aligned(p: *mut c_void, size: usize, align: usize) -> *mut c_void;
        fn mi_free(p: *mut c_void);
    }

    pub struct UpMi;

    // SAFETY: forwards the GlobalAlloc contract to mimalloc's, as the
    // `mimalloc` crate does.
    unsafe impl GlobalAlloc for UpMi {
        #[inline]
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            unsafe { mi_malloc_aligned(l.size(), l.align()).cast() }
        }
        #[inline]
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            unsafe { mi_zalloc_aligned(l.size(), l.align()).cast() }
        }
        #[inline]
        unsafe fn dealloc(&self, p: *mut u8, _l: Layout) {
            unsafe { mi_free(p.cast()) }
        }
        #[inline]
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            unsafe { mi_realloc_aligned(p.cast(), n, l.align()).cast() }
        }
    }
}
#[cfg(any(feature = "upstream", feature = "cabi"))]
pub type Arm = up::UpMi;
#[cfg(any(feature = "upstream", feature = "cabi"))]
pub const ARM: Arm = up::UpMi;
