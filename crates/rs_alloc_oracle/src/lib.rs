//! Upstream mimalloc v3 (the pinned `oracle/mimalloc-v3` submodule) linked
//! into the same binary as rs_alloc, with every upstream symbol renamed
//! `v3_*` by `build.rs`. [`RS`] and [`UP`] are the same `mi_*` surface of the
//! two allocators, so a test can run one operation on both and compare.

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
                    #[link_name = concat!("v3_", stringify!($name))]
                    pub fn $name($($arg: $ty),*) $(-> $ret)?;
                )*
            }
        }

        /// rs_alloc, through rs_alloc-ffi's exports.
        pub static RS: Api = Api { label: "rs_alloc", $($name: rs_sym::$name,)* };
        /// Upstream mimalloc v3, renamed `v3_mi_*`.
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
    mi_heap_malloc(heap: Heap, size: usize) -> *mut c_void;
    mi_heap_zalloc_aligned(heap: Heap, size: usize, align: usize) -> *mut c_void;
    mi_heap_realloc(heap: Heap, p: *mut c_void, size: usize) -> *mut c_void;
    mi_heap_contains(heap: Heap, p: *const c_void) -> bool;
    mi_any_heap_contains(p: *const c_void) -> bool;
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
    mi_stats_get(stats: *mut c_void) -> bool;
    mi_theap_get_default() -> *mut c_void;
    mi_theap_stats_merge_to_heap(theap: *mut c_void);
    mi_stats_print_out(out: Option<OutputFun>, arg: *mut c_void);
    mi_thread_stats_print_out(out: Option<OutputFun>, arg: *mut c_void);
    mi_version() -> c_int;
}

/// Upstream mimalloc v3's entries that the differentials of the v3 core's
/// Rust surface (`rs_alloc::tooling::mimalloc`) call directly, and its
/// internal ones (`_mi_*`, the bitmaps), renamed `v3_*`.
pub mod v3 {
    use super::{Heap, OutputFun, c_char, c_int, c_void};

    macro_rules! v3_api {
        ($($name:ident($($arg:ident: $ty:ty),*) $(-> $ret:ty)?;)*) => {
            unsafe extern "C" {
                $(
                    #[link_name = concat!("v3_", stringify!($name))]
                    #[allow(missing_docs)]
                    pub fn $name($($arg: $ty),*) $(-> $ret)?;
                )*
            }
        };
    }

    v3_api! {
        mi_version() -> c_int;
        mi_malloc(size: usize) -> *mut c_void;
        mi_zalloc(size: usize) -> *mut c_void;
        mi_malloc_aligned(size: usize, align: usize) -> *mut c_void;
        mi_malloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut c_void;
        mi_zalloc_aligned(size: usize, align: usize) -> *mut c_void;
        mi_good_size(size: usize) -> usize;
        mi_realloc(p: *mut c_void, size: usize) -> *mut c_void;
        mi_free(p: *mut c_void);
        mi_usable_size(p: *const c_void) -> usize;
        mi_is_in_heap_region(p: *const c_void) -> bool;
        mi_heap_new() -> Heap;
        mi_heap_malloc(heap: Heap, size: usize) -> *mut c_void;
        mi_heap_delete(heap: Heap);
        _mi_subproc_main() -> *mut c_void;
        mi_stats_get(stats: *mut c_void) -> bool;
    mi_theap_get_default() -> *mut c_void;
    mi_theap_stats_merge_to_heap(theap: *mut c_void);
        mi_stats_as_json(stats: *mut c_void, size: usize, buf: *mut c_char) -> *mut c_char;
        mi_stats_get_bin_size(bin: usize) -> usize;
        _mi_stats_print(
            name: *const c_char,
            id: usize,
            stats: *const c_void,
            out: Option<OutputFun>,
            arg: *mut c_void
        );
    }

    /// v3's internal bitmaps (`src/arena/bitmap.c`), for the bitmap
    /// differential. Layout-dependent: a bitmap is the bytes `mi_bitmap_size`
    /// or `mi_bbitmap_size` gives, aligned as a chunk (`MI_BCHUNK_SIZE`).
    pub mod bitmap {
        #![allow(non_snake_case)]

        use super::{c_int, c_void};

        /// `mi_claim_fun_t`.
        pub type ClaimFun = unsafe extern "C" fn(usize, *mut c_void, *mut bool) -> bool;
        /// `mi_forall_set_fun_t`.
        pub type ForallSetFun =
            unsafe extern "C" fn(usize, usize, *mut c_void, *mut c_void) -> bool;

        v3_api! {
            mi_bitmap_size(bit_count: usize, chunk_count: *mut usize) -> usize;
            mi_bitmap_init(bitmap: *mut c_void, bit_count: usize, already_zero: bool) -> usize;
            mi_bitmap_unsafe_setN(bitmap: *mut c_void, idx: usize, n: usize);
            mi_bitmap_set(bitmap: *mut c_void, idx: usize) -> bool;
            mi_bitmap_clear(bitmap: *mut c_void, idx: usize) -> bool;
            mi_bitmap_setN(bitmap: *mut c_void, idx: usize, n: usize, already_set: *mut usize) -> bool;
            mi_bitmap_clearN(bitmap: *mut c_void, idx: usize, n: usize) -> bool;
            mi_bitmap_is_xsetN(set: bool, bitmap: *mut c_void, idx: usize, n: usize) -> bool;
            mi_bitmap_is_all_clear(bitmap: *mut c_void) -> bool;
            mi_bitmap_try_find_and_claim(
                bitmap: *mut c_void,
                tseq: usize,
                pidx: *mut usize,
                claim: ClaimFun,
                arg: *mut c_void
            ) -> bool;
            mi_bitmap_clear_once_set(subproc: *mut c_void, bitmap: *mut c_void, idx: usize);
            mi_bitmap_bsr(bitmap: *mut c_void, idx: *mut usize) -> bool;
            mi_bitmap_popcount(bitmap: *mut c_void) -> usize;
            mi_bitmap_popcountN(bitmap: *mut c_void, idx: usize, n: usize) -> usize;
            _mi_bitmap_forall_set(
                bitmap: *mut c_void,
                visit: ForallSetFun,
                arena: *mut c_void,
                arg: *mut c_void
            ) -> bool;
            _mi_bitmap_forall_setc_ranges(
                bitmap: *mut c_void,
                visit: ForallSetFun,
                arena: *mut c_void,
                arg: *mut c_void
            ) -> bool;
            _mi_bitmap_forall_setc_rangesn(
                bitmap: *mut c_void,
                rngslices: usize,
                visit: ForallSetFun,
                arena: *mut c_void,
                arg: *mut c_void
            ) -> bool;
            mi_bbitmap_size(bit_count: usize, chunk_count: *mut usize) -> usize;
            mi_bbitmap_init(subproc: *mut c_void, bbitmap: *mut c_void, bit_count: usize, already_zero: bool) -> usize;
            mi_bbitmap_unsafe_setN(bbitmap: *mut c_void, idx: usize, n: usize);
            mi_bbitmap_setN(bbitmap: *mut c_void, idx: usize, n: usize) -> bool;
            mi_bbitmap_is_xsetN(set: bool, bbitmap: *mut c_void, idx: usize, n: usize) -> bool;
            mi_bbitmap_try_clearNC(bbitmap: *mut c_void, idx: usize, n: usize) -> bool;
            mi_bbitmap_try_find_and_clear(bbitmap: *mut c_void, tseq: usize, pidx: *mut usize) -> bool;
            mi_bbitmap_try_find_and_clear8(bbitmap: *mut c_void, tseq: usize, pidx: *mut usize) -> bool;
            mi_bbitmap_try_find_and_clearNX(bbitmap: *mut c_void, tseq: usize, n: usize, pidx: *mut usize) -> bool;
            mi_bbitmap_try_find_and_clearNC(bbitmap: *mut c_void, tseq: usize, n: usize, pidx: *mut usize) -> bool;
            mi_bbitmap_try_find_and_clearN_(bbitmap: *mut c_void, tseq: usize, n: usize, pidx: *mut usize) -> bool;
            mi_bbitmap_bsr_inv(bbitmap: *mut c_void, idx: *mut usize) -> bool;
            mi_bbitmap_debug_get_bin(chunkmap_bins: *const c_void, chunk_idx: usize) -> c_int;
        }
    }
}
