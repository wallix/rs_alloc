//! The Rust entry points of the v3 core. Not the C ABI. Blocks are freed
//! with [`free`] from any thread.

#![forbid(unsafe_code)]

use core::ptr::NonNull;

pub use super::alloc::{
    LiveBlock, UsableSizes, calloc, expand, good_size, heap_calloc, heap_malloc, heap_malloc_small,
    heap_mallocn, heap_realloc, heap_reallocf, heap_reallocn, heap_recalloc, heap_recalloc_sized,
    heap_rezalloc, heap_rezalloc_sized, heap_zalloc, heap_zalloc_small, malloc, malloc_small,
    mallocn, realloc, realloc_live, reallocf, reallocn, recalloc, recalloc_sized, rezalloc,
    rezalloc_sized, theap_calloc, theap_malloc, theap_malloc_small, theap_realloc, theap_reallocf,
    theap_recalloc_sized, theap_rezalloc, theap_rezalloc_sized, theap_wmalloc_small,
    theap_wzalloc_small, theap_zalloc, theap_zalloc_small, ucalloc, umalloc, umalloc_small,
    urealloc, uzalloc, uzalloc_small, wmalloc_small, wzalloc_small, zalloc, zalloc_small,
};
pub use super::alloc_aligned::{
    calloc_aligned, calloc_aligned_at, heap_calloc_aligned, heap_calloc_aligned_at,
    heap_malloc_aligned, heap_malloc_aligned_at, heap_realloc_aligned, heap_realloc_aligned_at,
    heap_recalloc_aligned, heap_recalloc_aligned_at, heap_recalloc_aligned_at_sized,
    heap_recalloc_aligned_sized, heap_rezalloc_aligned, heap_rezalloc_aligned_at,
    heap_rezalloc_aligned_at_sized, heap_rezalloc_aligned_sized, heap_zalloc_aligned,
    heap_zalloc_aligned_at, malloc_aligned, malloc_aligned_at, realloc_aligned, realloc_aligned_at,
    recalloc_aligned, recalloc_aligned_at, recalloc_aligned_at_sized, recalloc_aligned_sized,
    rezalloc_aligned, rezalloc_aligned_at, rezalloc_aligned_at_sized, rezalloc_aligned_sized,
    theap_calloc_aligned, theap_calloc_aligned_at, theap_malloc_aligned, theap_malloc_aligned_at,
    theap_realloc_aligned, theap_realloc_aligned_at, theap_recalloc_aligned_at_sized,
    theap_recalloc_aligned_sized, theap_rezalloc_aligned, theap_rezalloc_aligned_at_sized,
    theap_rezalloc_aligned_sized, theap_zalloc_aligned, theap_zalloc_aligned_at, umalloc_aligned,
    urealloc_aligned, uzalloc_aligned, zalloc_aligned, zalloc_aligned_at,
};
pub use super::arena::{
    ARENA_ID_NONE, ArenaId, HUGE_OS_PAGE_SIZE, arena_max_object_size, arena_min_alignment,
    arena_min_size, manage_os_memory, manage_os_memory_ex,
};
pub use super::free::{
    InvalidPointer, allocated_size, cfree, free, free_aligned, free_sized, free_sized_aligned,
    free_small, free_small_nonnull, thread_id_of, ufree, usable_size,
};
pub use super::heap::HeapHandle as Heap;
pub use super::heap::{any_heap_contains, heap_collect, heap_contains, heap_of};
pub use super::heap::{heap_main, heap_set_numa_affinity};
pub use super::page::wsize_from_size;
pub use super::process::{
    process_done, process_init, set_destroy_on_exit, thread_init, thread_set_in_threadpool,
};
pub use super::subproc::{
    SubprocId, subproc_add_current_thread, subproc_current, subproc_destroy, subproc_new,
};
pub use super::theap::thread_heap_release;
pub use super::theap::{Heap as MiHeap, Theap as MiTheap};
pub use super::theap::{Heap as HeapRef, Theap};
pub use super::theap::{heap_from_ptr, theap_delete, theap_from_ptr, theap_quiescent_abandon};
pub use super::visit::HeapArea;
pub use crate::options::{options_print, options_print_out};
pub use crate::stats::{
    MiStats, ProcessInfo, STAT_VERSION, STATS, StatField, heap_stats_get, heap_stats_get_json,
    heap_stats_merge_to_subproc, heap_stats_print_out, process_info, process_info_print,
    process_info_print_out, stats_as_json, stats_copy, stats_get, stats_get_bin_size,
    stats_get_json, stats_init, stats_merge, stats_print, stats_print_out, stats_reset,
    stats_write_json, subproc_heap_stats_print_out, subproc_stats_get, subproc_stats_get_exclusive,
    subproc_stats_get_json, subproc_stats_print_out, theap_stats_get, theap_stats_merge_to_heap,
    thread_stats_print_out,
};

/// `mi_collect`: give the unused pages of this thread's theap of the main
/// heap back (all of them with `force`). A thread without a theap still
/// purges the arenas.
pub fn collect(force: bool) {
    let theap = super::theap::theap_default();
    if theap.is_initialized() {
        super::pages::theap_collect(theap, force);
    } else {
        super::arena::arenas_collect(super::arena::subproc_main(), force, force, 0);
    }
}

/// `mi_heap_get_theap`: this thread's theap of `heap`, created on first
/// use; `None` when out of memory, when the heap is deleted, or when the
/// thread released it.
pub fn heap_get_theap(heap: &'static MiHeap) -> Option<NonNull<MiTheap>> {
    super::heap::heap_get_theap(heap).map(NonNull::from)
}

/// `mi_theap_get_default`: the theap this thread's `malloc` allocates
/// from (the thread initialised first); `None` when out of memory.
pub fn theap_get_default() -> Option<NonNull<MiTheap>> {
    super::theap::theap_get_default().map(NonNull::from)
}

/// `mi_theap_set_default`: make a theap of the calling thread the one its
/// `malloc` allocates from (`None`: its main theap); the previous one.
pub fn theap_set_default(theap: Option<&MiTheap>) -> Option<NonNull<MiTheap>> {
    super::theap::theap_set_default(theap).map(NonNull::from)
}

/// `mi_theap_get_heap`: the theap's heap; `None` for the empty theap.
pub fn theap_get_heap(theap: &MiTheap) -> Option<NonNull<MiHeap>> {
    theap.is_initialized().then(|| NonNull::from(theap.heap()))
}

/// `mi_theap_collect`: give the unused pages of `theap` back (all of them
/// with `force`).
pub fn theap_collect(theap: &MiTheap, force: bool) {
    if theap.is_initialized() && theap.handle_is_valid() {
        super::pages::theap_collect(theap, force);
    }
}

/// `mi_thread_done`: end the calling thread's use of the allocator, as its
/// exit does: its pages are abandoned (their live blocks stay valid) and
/// its theaps freed. A later allocation starts the thread over.
pub fn thread_done() {
    super::theap::thread_done();
}

/// `mi_theap_guarded_set_sample_rate` of the calling thread's theap of the
/// main heap (created if needed): guard about one object in every
/// `sample_rate` requested bytes (0: none), the first after `seed` bytes
/// modulo the rate (random for 0).
#[cfg(feature = "guarded")]
pub fn guarded_set_sample_rate(sample_rate: usize, seed: usize) {
    if let Some(theap) = super::pages::theap_get_or_init() {
        super::sample::theap_guarded_set_sample_rate(theap, sample_rate, seed);
    }
}

/// `mi_theap_guarded_set_size_bound` of the calling thread's theap of the
/// main heap (created if needed): only requests of `min..=max` bytes are
/// guarded.
#[cfg(feature = "guarded")]
pub fn guarded_set_size_bound(min: usize, max: usize) {
    if let Some(theap) = super::pages::theap_get_or_init() {
        super::sample::theap_guarded_set_size_bound(theap, min, max);
    }
}

// ---------------------------------------------------------------------------
// Arenas of the calling thread's subprocess (`mi_reserve_*`, `mi_arena_*`).
// `manage_os_memory` and `manage_os_memory_ex` take the subprocess
// (`subproc_current()`).
// ---------------------------------------------------------------------------

use super::arena;

/// `mi_reserve_os_memory`: reserve `size` bytes of OS memory as an arena.
/// `Err` holds the errno.
pub fn reserve_os_memory(size: usize, commit: bool, allow_large: bool) -> Result<(), i32> {
    arena::reserve_os_memory(subproc_current(), size, commit, allow_large).map(|_| ())
}

/// `mi_reserve_os_memory_ex`: as [`reserve_os_memory`], exclusive or not;
/// the arena's id.
pub fn reserve_os_memory_ex(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
) -> Result<ArenaId, i32> {
    arena::reserve_os_memory_ex(subproc_current(), size, commit, allow_large, exclusive)
}

/// `mi_reserve_huge_os_pages_at`: `pages` GiB as an arena for `numa_node`
/// (huge OS pages are deferred: ordinary memory, committed).
pub fn reserve_huge_os_pages_at(
    pages: usize,
    numa_node: i32,
    timeout_msecs: usize,
) -> Result<(), i32> {
    arena::reserve_huge_os_pages_at(subproc_current(), pages, numa_node, timeout_msecs)
}

/// `mi_reserve_huge_os_pages_at_ex`: as [`reserve_huge_os_pages_at`],
/// exclusive or not; the arena's id ([`ARENA_ID_NONE`] for no page).
pub fn reserve_huge_os_pages_at_ex(
    pages: usize,
    numa_node: i32,
    timeout_msecs: usize,
    exclusive: bool,
) -> Result<ArenaId, i32> {
    arena::reserve_huge_os_pages_at_ex(
        subproc_current(),
        pages,
        numa_node,
        timeout_msecs,
        exclusive,
    )
}

/// `mi_reserve_huge_os_pages_interleave`: `pages` GiB spread over
/// `numa_nodes` nodes (0: the OS's).
pub fn reserve_huge_os_pages_interleave(
    pages: usize,
    numa_nodes: usize,
    timeout_msecs: usize,
) -> Result<(), i32> {
    arena::reserve_huge_os_pages_interleave(subproc_current(), pages, numa_nodes, timeout_msecs)
}

/// `mi_reserve_huge_os_pages` (deprecated): the pages reserved.
pub fn reserve_huge_os_pages(pages: usize, max_secs: f64) -> Result<usize, i32> {
    arena::reserve_huge_os_pages(subproc_current(), pages, max_secs)
}

/// `mi_heap_new_in_arena`: a new heap that allocates from the arena
/// `arena_id` of the calling thread's subprocess alone. `None` (`EINVAL`)
/// for an id that names no arena there.
pub fn heap_new_in_arena(arena_id: ArenaId) -> Option<Heap> {
    let Some(arena) = arena::arena_from_id(subproc_current(), arena_id) else {
        crate::options::error_message(
            crate::prim::EINVAL,
            "no arena of this subprocess has that id\n",
        );
        return None;
    };
    Heap::new_in_arena(Some(arena))
}

/// `mi_arena_area`: the start and size of the arena `arena_id`.
pub fn arena_area(arena_id: ArenaId) -> Option<(*mut u8, usize)> {
    arena::arena_area(subproc_current(), arena_id)
}

/// `mi_arena_contains`: whether `p` lies in the arena `arena_id`.
pub fn arena_contains(arena_id: ArenaId, p: *const u8) -> bool {
    arena::arena_contains(subproc_current(), arena_id, p)
}

/// `mi_arenas_purge`: purge what the arenas can give back, now.
pub fn arenas_purge() {
    arena::arenas_purge(subproc_current());
}

/// `mi_debug_show_arenas` and `mi_arenas_print`: print the arenas and a
/// map of their slices.
pub fn debug_show_arenas() {
    arena::debug_show_arenas(subproc_current());
}

// ---------------------------------------------------------------------------
// Visitors (`visit.rs`; a heap's are `Heap::visit_blocks` and
// `Heap::visit_abandoned_blocks`)
// ---------------------------------------------------------------------------

/// `mi_theap_visit_blocks` of the calling thread's theap of the main heap:
/// `visitor` gets each area with a null block, then with `visit_blocks`
/// each block in use and its usable size; false stops. False when it did,
/// or when the thread has not allocated.
pub fn theap_visit_blocks(
    visit_blocks: bool,
    mut visitor: impl FnMut(&HeapArea, *mut u8, usize) -> bool,
) -> bool {
    super::visit::theap_visit_blocks(
        super::theap::theap_main(),
        visit_blocks,
        &mut |_, a, b, n| visitor(a, b, n),
    )
}

/// `mi_heap_visit_blocks` of the main heap of the calling thread's
/// subprocess: its pages this thread owns and its abandoned pages
/// (`visit::heap_visit_blocks`).
pub fn heap_main_visit_blocks(
    visit_blocks: bool,
    mut visitor: impl FnMut(&HeapArea, *mut u8, usize) -> bool,
) -> bool {
    super::visit::heap_visit_blocks(
        subproc_current().heap_main(),
        visit_blocks,
        &mut |_, a, b, n| visitor(a, b, n),
    )
}

/// `mi_subproc_visit_heaps`: call `visitor` on each heap of the subprocess
/// `id`, newest first and its main heap last, until it returns false. False
/// then, or when `id` names no subprocess.
pub fn subproc_visit_heaps(id: SubprocId, mut visitor: impl FnMut(&HeapRef) -> bool) -> bool {
    match super::subproc::subproc_from_id(id) {
        Some(subproc) => super::visit::subproc_visit_heaps(subproc, &mut visitor),
        None => false,
    }
}
