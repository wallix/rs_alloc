//! Upstream mimalloc (the pinned `oracle/mimalloc` submodule) linked into the
//! same binary as rs_alloc, with every upstream symbol renamed `up_*` by
//! `build.rs`. [`RS`] and [`UP`] are the same `mi_*` surface of the two
//! allocators, so a test can run one operation on both and compare.

#![cfg(target_os = "linux")]

use core::ffi::{c_char, c_int, c_long, c_void};

// Link rs_alloc-ffi's `mi_*` exports, which `RS` points at.
use rs_alloc_ffi as _;

pub use rs_alloc::tooling::options::OutputFun;

/// A heap handle of either allocator.
pub type Heap = *mut c_void;

macro_rules! api {
    ($($name:ident($($arg:ident: $ty:ty),*) $(-> $ret:ty)?;)*) => {
        /// The `mi_*` functions of one allocator.
        #[allow(missing_docs)]
        pub struct Api {
            /// Which allocator this is, for messages.
            pub label: &'static str,
            $(pub $name: unsafe extern "C" fn($($ty),*) $(-> $ret)?,)*
        }

        mod rs_sym {
            use super::*;
            unsafe extern "C" {
                $(pub fn $name($($arg: $ty),*) $(-> $ret)?;)*
            }
        }

        mod up_sym {
            use super::*;
            unsafe extern "C" {
                $(
                    #[link_name = concat!("up_", stringify!($name))]
                    pub fn $name($($arg: $ty),*) $(-> $ret)?;
                )*
            }
        }

        /// rs_alloc, through rs_alloc-ffi's exports.
        pub static RS: Api = Api { label: "rs_alloc", $($name: rs_sym::$name,)* };
        /// Upstream mimalloc, renamed `up_mi_*`.
        pub static UP: Api = Api { label: "mimalloc", $($name: up_sym::$name,)* };
    };
}

api! {
    mi_malloc(size: usize) -> *mut c_void;
    mi_calloc(count: usize, size: usize) -> *mut c_void;
    mi_zalloc(size: usize) -> *mut c_void;
    mi_mallocn(count: usize, size: usize) -> *mut c_void;
    mi_malloc_small(size: usize) -> *mut c_void;
    mi_zalloc_small(size: usize) -> *mut c_void;
    mi_malloc_aligned(size: usize, align: usize) -> *mut c_void;
    mi_malloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut c_void;
    mi_zalloc_aligned(size: usize, align: usize) -> *mut c_void;
    mi_calloc_aligned(count: usize, size: usize, align: usize) -> *mut c_void;
    mi_posix_memalign(out: *mut *mut c_void, align: usize, size: usize) -> c_int;
    mi_aligned_alloc(align: usize, size: usize) -> *mut c_void;
    mi_memalign(align: usize, size: usize) -> *mut c_void;
    mi_realloc(p: *mut c_void, size: usize) -> *mut c_void;
    mi_reallocf(p: *mut c_void, size: usize) -> *mut c_void;
    mi_reallocn(p: *mut c_void, count: usize, size: usize) -> *mut c_void;
    mi_reallocarray(p: *mut c_void, count: usize, size: usize) -> *mut c_void;
    mi_rezalloc(p: *mut c_void, size: usize) -> *mut c_void;
    mi_recalloc(p: *mut c_void, count: usize, size: usize) -> *mut c_void;
    mi_realloc_aligned(p: *mut c_void, size: usize, align: usize) -> *mut c_void;
    mi_rezalloc_aligned(p: *mut c_void, size: usize, align: usize) -> *mut c_void;
    mi_expand(p: *mut c_void, size: usize) -> *mut c_void;
    mi_free(p: *mut c_void);
    mi_free_size(p: *mut c_void, size: usize);
    mi_free_aligned(p: *mut c_void, align: usize);
    mi_usable_size(p: *const c_void) -> usize;
    mi_good_size(size: usize) -> usize;
    mi_umalloc(size: usize, bsize: *mut usize) -> *mut c_void;
    mi_urealloc(p: *mut c_void, size: usize, pre: *mut usize, post: *mut usize) -> *mut c_void;
    mi_ufree(p: *mut c_void, bsize: *mut usize);
    mi_strdup(s: *const c_char) -> *mut c_char;
    mi_strndup(s: *const c_char, n: usize) -> *mut c_char;
    mi_realpath(name: *const c_char, out: *mut c_char) -> *mut c_char;
    mi_new_nothrow(size: usize) -> *mut c_void;
    mi_check_owned(p: *const c_void) -> bool;
    mi_is_in_heap_region(p: *const c_void) -> bool;
    mi_heap_new() -> Heap;
    mi_heap_delete(heap: Heap);
    mi_heap_destroy(heap: Heap);
    mi_heap_get_default() -> Heap;
    mi_heap_malloc(heap: Heap, size: usize) -> *mut c_void;
    mi_heap_zalloc_aligned(heap: Heap, size: usize, align: usize) -> *mut c_void;
    mi_heap_realloc(heap: Heap, p: *mut c_void, size: usize) -> *mut c_void;
    mi_heap_contains_block(heap: Heap, p: *const c_void) -> bool;
    mi_heap_check_owned(heap: Heap, p: *const c_void) -> bool;
    mi_option_get(option: c_int) -> c_long;
    mi_collect(force: bool);
    mi_process_info(
        elapsed: *mut usize,
        user: *mut usize,
        system: *mut usize,
        rss: *mut usize,
        peak_rss: *mut usize,
        commit: *mut usize,
        peak_commit: *mut usize,
        faults: *mut usize
    );
    mi_stats_get_json(size: usize, buf: *mut c_char) -> *mut c_char;
    mi_stats_reset();
    mi_stats_merge();
    mi_stats_get(stats: *mut rs_alloc::tooling::stats::MiStats) -> bool;
    mi_stats_print_out(out: Option<OutputFun>, arg: *mut c_void);
    mi_thread_stats_print_out(out: Option<OutputFun>, arg: *mut c_void);
    mi_version() -> c_int;
}
