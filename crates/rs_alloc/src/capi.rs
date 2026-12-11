//! What the C side calls: `rs_alloc_ffi` (the `mi_*` ABI), `rs_alloc_override`
//! (the `malloc` interposition) and `rs_alloc_wasm`. Mirrors the internal
//! module paths. Not a stable interface.

#![forbid(unsafe_code)]

/// Allocation entry points.
pub mod alloc {
    pub use crate::alloc::{
        LiveBlock, calloc, expand, heap_malloc, heap_of, heap_realloc, heap_zalloc,
        is_in_heap_region, malloc, malloc_small, mallocn, overflowed, realloc, realloc_fits,
        realloc_live, reallocf, reallocn, recalloc, rezalloc, zalloc, zalloc_small,
    };
}

/// Free and usable size.
pub mod free {
    pub use crate::free::{block_size, free, free_inline, usable_size};
}

/// Aligned allocation.
pub mod alloc_aligned {
    pub use crate::alloc_aligned::{
        calloc_aligned, calloc_aligned_at, heap_malloc_aligned_at, heap_realloc_aligned,
        heap_zalloc_aligned_at, malloc_aligned, malloc_aligned_at, malloc_aligned_keep_errno,
        realloc_aligned, realloc_aligned_at, recalloc_aligned, recalloc_aligned_at,
        rezalloc_aligned, rezalloc_aligned_at, zalloc_aligned, zalloc_aligned_at,
    };
}

/// Arenas and OS memory handed to the allocator.
pub mod arena {
    pub use crate::arena::{
        ARENA_ID_NONE, arena_area, debug_show_arenas, manage_os_memory_ex,
        reserve_huge_os_pages_at, reserve_huge_os_pages_at_ex, reserve_huge_os_pages_interleave,
        reserve_os_memory_ex,
    };
}

/// Size-class arithmetic.
pub mod bins {
    pub use crate::types::is_aligned_at;
}

/// The heap behind a `mi_heap_t*`, and what its visitors report.
pub mod heap {
    pub use crate::heap::{
        Heap, HeapArea, check_owned, collect, heap_check_owned, heap_collect, heap_contains_block,
    };
}

/// Heaps, threads and subprocesses.
pub mod init {
    pub use crate::init::{
        HeapBox, abandoned_visit_blocks, box_heap, create_heap, empty_heap_box_ptr, heap_delete,
        heap_destroy, heap_get_backing, heap_get_default, heap_set_default, process_done,
        process_init, set_destroy_on_exit, subproc_add_current_thread, subproc_delete,
        subproc_main, subproc_new, thread_done,
    };
}

/// Options, messages and the user's hooks.
pub mod options {
    pub use crate::options::{
        DESTROY_ON_EXIT, DeferredFreeFun, ErrorFun, OutputFun, OutputTo, error_message, option_get,
        option_get_clamp, option_get_size, option_is_enabled, option_set, option_set_default,
        options_print, register_deferred_free, register_error, register_output, warning_message,
    };
}

/// OS page geometry.
pub mod os {
    pub use crate::os::{os_page_size, page_align_up};
}

/// errno and its codes.
pub mod prim {
    pub use crate::prim::{EINVAL, ENOMEM, errno, set_errno};
}

/// Statistics.
pub mod stats {
    pub use crate::stats::{
        MiStats, process_info, stats_get, stats_merge, stats_print_out, stats_reset,
        thread_stats_print_out, write_json,
    };
}

/// Alignment arithmetic.
pub mod types {
    pub use crate::types::is_aligned_at;
}
