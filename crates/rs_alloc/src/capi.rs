//! What the C side calls: `rs_alloc_ffi` (the `mi_*` ABI of mimalloc
//! v3.7.2), `rs_alloc_override` (the `malloc` interposition) and
//! `rs_alloc_wasm`. The v3 core's entry points, by family. Not a stable
//! interface.

#![forbid(unsafe_code)]

/// Allocation and reallocation (`alloc.c`, `alloc-aligned.c`), and the held
/// block the reallocations take.
pub mod alloc {
    pub use crate::alloc::*;
    pub use crate::alloc_aligned::*;
    pub use crate::free::InvalidPointer;
    pub use crate::page::wsize_from_size;
}

/// Free and the size queries (`free.c`).
pub mod free {
    pub use crate::free::{
        allocated_size, cfree, free, free_aligned, free_sized, free_sized_aligned, free_small,
        free_small_nonnull, thread_id_of, ufree, usable_size,
    };
}

/// Heaps (`heap.c`): `mi_heap_t*` is a [`MiHeap`], checked by its cookie
/// ([`heap_from_ptr`]).
pub mod heap {
    pub use crate::heap::unsafe_heap_page_is_under_utilized;
    pub use crate::mimalloc::{
        Heap as HeapHandle, MiHeap, any_heap_contains, heap_collect, heap_contains, heap_from_ptr,
        heap_get_theap, heap_main, heap_new_in_arena, heap_of, heap_set_numa_affinity,
        thread_heap_release,
    };
    pub use crate::theap::heap_malloc_zero_cached;
}

/// Theaps (`theap.c`): `mi_theap_t*` is a [`MiTheap`], checked by its
/// cookie ([`theap_from_ptr`]).
pub mod theap {
    pub use crate::mimalloc::{
        MiTheap, theap_collect, theap_delete, theap_from_ptr, theap_get_default, theap_get_heap,
        theap_quiescent_abandon, theap_set_default,
    };
    #[cfg(feature = "guarded")]
    pub use crate::sample::{theap_guarded_set_sample_rate, theap_guarded_set_size_bound};
}

/// Heap and block visitors.
pub mod visit {
    pub use crate::mimalloc::subproc_visit_heaps;
    pub use crate::visit::{
        BlockVisitor, HeapArea, heap_visit_abandoned_blocks, heap_visit_blocks_all,
        theap_visit_blocks,
    };
}

/// Arenas of the calling thread's subprocess.
pub mod arena {
    pub use crate::mimalloc::{
        ARENA_ID_NONE, ArenaId, arena_area, arena_contains, arena_max_object_size,
        arena_min_alignment, arena_min_size, arenas_purge, debug_show_arenas, manage_os_memory,
        manage_os_memory_ex, reserve_huge_os_pages, reserve_huge_os_pages_at,
        reserve_huge_os_pages_at_ex, reserve_huge_os_pages_interleave, reserve_os_memory,
        reserve_os_memory_ex,
    };
}

/// Subprocesses (`subproc.c`).
pub mod subproc {
    pub use crate::mimalloc::{
        SubprocId, subproc_add_current_thread, subproc_current, subproc_destroy, subproc_new,
    };
}

/// The process and thread lifecycle (`process.c`).
pub mod process {
    pub use crate::mimalloc::{
        collect, process_done, process_init, set_destroy_on_exit, thread_done, thread_init,
        thread_set_in_threadpool,
    };
}

/// Statistics (`stats.c`).
pub mod stats {
    pub use crate::mimalloc::{
        MiStats, ProcessInfo, heap_stats_get, heap_stats_get_json, heap_stats_merge_to_subproc,
        heap_stats_print_out, process_info, process_info_print, process_info_print_out,
        stats_as_json, stats_get, stats_get_bin_size, stats_get_json, stats_merge, stats_print_out,
        stats_reset, subproc_heap_stats_print_out, subproc_stats_get, subproc_stats_get_exclusive,
        subproc_stats_get_json, subproc_stats_print_out, theap_stats_get,
        theap_stats_merge_to_heap, thread_stats_print_out,
    };
}

/// Options, messages and the user's hooks.
pub mod options {
    pub use crate::mimalloc::{options_print, options_print_out};
    pub use crate::options::{
        DESTROY_ON_EXIT, DeferredFreeFun, ErrorFun, OutputFun, OutputTo, error_message, option_get,
        option_get_clamp, option_get_size, option_is_enabled, option_set, option_set_default,
        register_deferred_free, register_error, register_output, warning_message,
    };
}

/// OS page geometry.
pub mod os {
    pub use crate::os::{os_page_size, page_align_up};
}

/// errno and its codes.
pub mod prim {
    pub use crate::prim::{EINVAL, ENOMEM, EOVERFLOW, errno, set_errno};
}
