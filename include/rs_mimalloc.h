/* rs_alloc — the C interface of mimalloc v3.7.2 (mimalloc.h and
   mimalloc-stats.h), as rs_alloc_ffi (cdylib/staticlib) exports it under
   mimalloc's exact names, plus rs_alloc_version. The inline helpers and the
   convenience macros are upstream's.

   Omitted:
   - mi_manage_memory (and mi_commit_fun_t): user-committed arenas are not
     ported; mi_manage_os_memory(_ex) take committed or OS-backed memory.
   - mimalloc-profile.h (mi_*profile*, mi_pprof_*): the heap profiler is not
     ported.
   - mi_arena_unload/reload, mi_theap_unload/reload: commented out upstream.
   - mi_collect_reduce: deprecated, a no-op upstream.
   - mimalloc-new-delete.h, mimalloc-override.h and the C++ STL allocators:
     the LD_PRELOAD override (rs_alloc_override) replaces malloc and new.

   Deviations:
   - A mi_heap_t* or mi_theap_t* whose cookie does not match, null included,
     is reported (EFAULT, which aborts under `secure` or in a debug build, as
     upstream) and the call does nothing, or returns NULL or false; null is
     unreported where upstream tests for it (mi_theap_get_heap,
     mi_theap_stats_get, mi_theap_stats_merge_to_heap).
   - An out-parameter that is NULL or misaligned is not written.
   - mi_heap_set_debug_fill_preserve checks its heap only: blocks are not
     debug-filled.
   - mi_theap_guarded_set_* have no effect unless built with `guarded`.
   - mi_new and its kin collect and retry once on out of memory, then report
     and abort: there is no std::get_new_handler loop.
   - mi_wdupenv_s is EINVAL but on Windows, as upstream.
   - mi_is_redirected is false: Windows redirection is not ported. */
#pragma once
#ifndef RS_MIMALLOC_H
#define RS_MIMALLOC_H
#define MI_MALLOC_VERSION 30702

#include <stddef.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <wchar.h>

#ifdef __cplusplus
extern "C" {
#endif

int rs_alloc_version(void);

/* standard malloc interface */
void* mi_malloc(size_t size);
void* mi_calloc(size_t count, size_t size);
void* mi_realloc(void* p, size_t newsize);
void* mi_expand(void* p, size_t newsize);
void  mi_free(void* p);
char* mi_strdup(const char* s);
char* mi_strndup(const char* s, size_t n);
char* mi_realpath(const char* fname, char* resolved_name);

/* extended allocation */
#define MI_SMALL_WSIZE_MAX  128
#define MI_SMALL_SIZE_MAX   (MI_SMALL_WSIZE_MAX*sizeof(size_t))
void* mi_malloc_small(size_t size);
void* mi_zalloc_small(size_t size);
void* mi_zalloc(size_t size);
void* mi_mallocn(size_t count, size_t size);
void* mi_reallocn(void* p, size_t count, size_t size);
void* mi_reallocf(void* p, size_t newsize);
size_t mi_usable_size(const void* p);
size_t mi_allocated_size(const void* p);
size_t mi_good_size(size_t size);
void mi_free_sized(void* p, size_t size);
void mi_free_small(void* p);
void mi_free_small_nonnull(void* p);
void mi_free_sized_aligned(void* p, size_t size, size_t alignment);
void mi_free_aligned(void* p, size_t alignment);
bool mi_cfree(void* p);

/* aligned allocation */
void* mi_malloc_aligned(size_t size, size_t alignment);
void* mi_malloc_aligned_at(size_t size, size_t alignment, size_t offset);
void* mi_zalloc_aligned(size_t size, size_t alignment);
void* mi_zalloc_aligned_at(size_t size, size_t alignment, size_t offset);
void* mi_calloc_aligned(size_t count, size_t size, size_t alignment);
void* mi_calloc_aligned_at(size_t count, size_t size, size_t alignment, size_t offset);
void* mi_realloc_aligned(void* p, size_t newsize, size_t alignment);
void* mi_realloc_aligned_at(void* p, size_t newsize, size_t alignment, size_t offset);

/* typed allocation */
#define mi_malloc_tp(tp)                 ((tp*)mi_malloc_csize(sizeof(tp)))
#define mi_zalloc_tp(tp)                 ((tp*)mi_zalloc_csize(sizeof(tp)))
#define mi_calloc_tp(tp,n)               ((tp*)mi_calloc(n,sizeof(tp)))
#define mi_mallocn_tp(tp,n)              ((tp*)mi_mallocn(n,sizeof(tp)))
#define mi_reallocn_tp(tp,p,n)           ((tp*)mi_reallocn(p,n,sizeof(tp)))
#define mi_recalloc_tp(tp,p,o,n)         ((tp*)mi_recalloc(p,o,n,sizeof(tp)))
#define mi_free_tp(tp,p)                 (mi_free_csize(p,sizeof(tp)))
#define mi_heap_malloc_tp(tp,hp)         ((tp*)mi_heap_malloc(hp,sizeof(tp)))
#define mi_heap_zalloc_tp(tp,hp)         ((tp*)mi_heap_zalloc(hp,sizeof(tp)))
#define mi_heap_calloc_tp(tp,hp,n)       ((tp*)mi_heap_calloc(hp,n,sizeof(tp)))
#define mi_heap_mallocn_tp(tp,hp,n)      ((tp*)mi_heap_mallocn(hp,n,sizeof(tp)))
#define mi_heap_reallocn_tp(tp,hp,p,n)   ((tp*)mi_heap_reallocn(hp,p,n,sizeof(tp)))
#define mi_heap_recalloc_tp(tp,hp,p,o,n) ((tp*)mi_heap_recalloc(hp,p,o,n,sizeof(tp)))

/* internals */
typedef void (mi_deferred_free_fun)(bool force, unsigned long long heartbeat, void* arg);
void mi_register_deferred_free(mi_deferred_free_fun* deferred_free, void* arg);
typedef void (mi_output_fun)(const char* msg, void* arg);
void mi_register_output(mi_output_fun* out, void* arg);
typedef void (mi_error_fun)(int err, void* arg);
void mi_register_error(mi_error_fun* fun, void* arg);

void mi_collect(bool force);
int  mi_version(void);
void mi_options_print(void);
void mi_process_info_print(void);
void mi_options_print_out(mi_output_fun* out, void* arg);
void mi_process_info_print_out(mi_output_fun* out, void* arg);
void mi_process_info(size_t* elapsed_msecs, size_t* user_msecs, size_t* system_msecs,
                     size_t* current_rss, size_t* peak_rss,
                     size_t* current_commit, size_t* peak_commit, size_t* page_faults);

void mi_process_init(void);
void mi_process_done(void);
void mi_thread_init(void);
void mi_thread_done(void);
void mi_thread_set_in_threadpool(void);

/* return the usable size of the result */
void* mi_umalloc(size_t size, size_t* usable_size);
void* mi_uzalloc(size_t size, size_t* usable_size);
void* mi_ucalloc(size_t count, size_t size, size_t* usable_size);
void* mi_urealloc(void* p, size_t newsize, size_t* usable_size_pre, size_t* usable_size_post);
void  mi_ufree(void* p, size_t* usable_size);
void* mi_umalloc_aligned(size_t size, size_t alignment, size_t* usable_size);
void* mi_uzalloc_aligned(size_t size, size_t alignment, size_t* usable_size);
void* mi_urealloc_aligned(void* p, size_t newsize, size_t alignment, size_t* usable_size_pre, size_t* usable_size_post);
void* mi_umalloc_small(size_t size, size_t* usable_size);
void* mi_uzalloc_small(size_t size, size_t* usable_size);

/* heaps: shared by threads, each through its own theap */
struct mi_heap_s;
typedef struct mi_heap_s mi_heap_t;

mi_heap_t* mi_heap_new(void);
void mi_heap_delete(mi_heap_t* heap);
void mi_heap_destroy(mi_heap_t* heap);
void mi_thread_heap_release(mi_heap_t* heap);
void mi_heap_set_numa_affinity(mi_heap_t* heap, int numa_node);
void mi_heap_set_debug_fill_preserve(mi_heap_t* heap, size_t preserve);
void mi_heap_collect(mi_heap_t* heap, bool force);

mi_heap_t* mi_heap_main(void);
mi_heap_t* mi_heap_of(const void* p);
bool mi_heap_contains(const mi_heap_t* heap, const void* p);
bool mi_any_heap_contains(const void* p);

void* mi_heap_malloc(mi_heap_t* heap, size_t size);
void* mi_heap_zalloc(mi_heap_t* heap, size_t size);
void* mi_heap_calloc(mi_heap_t* heap, size_t count, size_t size);
void* mi_heap_mallocn(mi_heap_t* heap, size_t count, size_t size);
void* mi_heap_malloc_small(mi_heap_t* heap, size_t size);
void* mi_heap_zalloc_small(mi_heap_t* heap, size_t size);
void* mi_heap_realloc(mi_heap_t* heap, void* p, size_t newsize);
void* mi_heap_reallocn(mi_heap_t* heap, void* p, size_t count, size_t size);
void* mi_heap_reallocf(mi_heap_t* heap, void* p, size_t newsize);
char* mi_heap_strdup(mi_heap_t* heap, const char* s);
char* mi_heap_strndup(mi_heap_t* heap, const char* s, size_t n);
char* mi_heap_realpath(mi_heap_t* heap, const char* fname, char* resolved_name);
void* mi_heap_malloc_aligned(mi_heap_t* heap, size_t size, size_t alignment);
void* mi_heap_malloc_aligned_at(mi_heap_t* heap, size_t size, size_t alignment, size_t offset);
void* mi_heap_zalloc_aligned(mi_heap_t* heap, size_t size, size_t alignment);
void* mi_heap_zalloc_aligned_at(mi_heap_t* heap, size_t size, size_t alignment, size_t offset);
void* mi_heap_calloc_aligned(mi_heap_t* heap, size_t count, size_t size, size_t alignment);
void* mi_heap_calloc_aligned_at(mi_heap_t* heap, size_t count, size_t size, size_t alignment, size_t offset);
void* mi_heap_realloc_aligned(mi_heap_t* heap, void* p, size_t newsize, size_t alignment);
void* mi_heap_realloc_aligned_at(mi_heap_t* heap, void* p, size_t newsize, size_t alignment, size_t offset);

/* zero-initialized re-allocation: the old size or count is given; the
   deprecated unsized symbols below zero from the usable size */
void* mi_rezalloc_sized(void* p, size_t oldsize, size_t newsize);
void* mi_recalloc_sized(void* p, size_t oldcount, size_t newcount, size_t size);
void* mi_rezalloc_aligned_sized(void* p, size_t oldsize, size_t newsize, size_t alignment);
void* mi_rezalloc_aligned_at_sized(void* p, size_t oldsize, size_t newsize, size_t alignment, size_t offset);
void* mi_recalloc_aligned_sized(void* p, size_t oldcount, size_t newcount, size_t size, size_t alignment);
void* mi_recalloc_aligned_at_sized(void* p, size_t oldcount, size_t newcount, size_t size, size_t alignment, size_t offset);
void* mi_heap_rezalloc_sized(mi_heap_t* heap, void* p, size_t oldsize, size_t newsize);
void* mi_heap_recalloc_sized(mi_heap_t* heap, void* p, size_t oldcount, size_t newcount, size_t size);
void* mi_heap_rezalloc_aligned_sized(mi_heap_t* heap, void* p, size_t oldsize, size_t newsize, size_t alignment);
void* mi_heap_rezalloc_aligned_at_sized(mi_heap_t* heap, void* p, size_t oldsize, size_t newsize, size_t alignment, size_t offset);
void* mi_heap_recalloc_aligned_sized(mi_heap_t* heap, void* p, size_t oldcount, size_t newcount, size_t size, size_t alignment);
void* mi_heap_recalloc_aligned_at_sized(mi_heap_t* heap, void* p, size_t oldcount, size_t newcount, size_t size, size_t alignment, size_t offset);

#define mi_rezalloc(p,oldsize,newsize)                                               mi_rezalloc_sized(p,oldsize,newsize)
#define mi_recalloc(p,oldcount,newcount,size)                                        mi_recalloc_sized(p,oldcount,newcount,size)
#define mi_rezalloc_aligned(p,oldsize,newsize,alignment)                             mi_rezalloc_aligned_sized(p,oldsize,newsize,alignment)
#define mi_rezalloc_aligned_at(p,oldsize,newsize,alignment,offset)                   mi_rezalloc_aligned_at_sized(p,oldsize,newsize,alignment,offset)
#define mi_recalloc_aligned(p,oldcount,newcount,size,alignment)                      mi_recalloc_aligned_sized(p,oldcount,newcount,size,alignment)
#define mi_recalloc_aligned_at(p,oldcount,newcount,size,alignment,offset)            mi_recalloc_aligned_at_sized(p,oldcount,newcount,size,alignment,offset)
#define mi_heap_rezalloc(heap,p,oldsize,newsize)                                     mi_heap_rezalloc_sized(heap,p,oldsize,newsize)
#define mi_heap_recalloc(heap,p,oldcount,newcount,size)                              mi_heap_recalloc_sized(heap,p,oldcount,newcount,size)
#define mi_heap_rezalloc_aligned(heap,p,oldsize,newsize,alignment)                   mi_heap_rezalloc_aligned_sized(heap,p,oldsize,newsize,alignment)
#define mi_heap_rezalloc_aligned_at(heap,p,oldsize,newsize,alignment,offset)         mi_heap_rezalloc_aligned_at_sized(heap,p,oldsize,newsize,alignment,offset)
#define mi_heap_recalloc_aligned(heap,p,oldcount,newcount,size,alignment)            mi_heap_recalloc_aligned_sized(heap,p,oldcount,newcount,size,alignment)
#define mi_heap_recalloc_aligned_at(heap,p,oldcount,newcount,size,alignment,offset)  mi_heap_recalloc_aligned_at_sized(heap,p,oldcount,newcount,size,alignment,offset)

/* visiting areas and blocks */
typedef struct mi_heap_area_s {
  void*  blocks;          /* start of the area */
  size_t reserved;        /* bytes reserved for the area */
  size_t committed;       /* bytes available in the area */
  size_t used;            /* blocks in use */
  size_t block_size;      /* usable bytes of a block */
  size_t full_block_size; /* bytes of a block with its padding */
  void*  reserved1;       /* internal */
} mi_heap_area_t;

typedef bool (mi_block_visit_fun)(const mi_heap_t* heap, const mi_heap_area_t* area, void* block, size_t block_size, void* arg);
bool mi_heap_visit_blocks(mi_heap_t* heap, bool visit_blocks, mi_block_visit_fun* visitor, void* arg);
bool mi_heap_visit_abandoned_blocks(mi_heap_t* heap, bool visit_blocks, mi_block_visit_fun* visitor, void* arg);

/* arenas */
bool mi_is_redirected(void);
int  mi_reserve_huge_os_pages_interleave(size_t pages, size_t numa_nodes, size_t timeout_msecs);
int  mi_reserve_huge_os_pages_at(size_t pages, int numa_node, size_t timeout_msecs);
int  mi_reserve_os_memory(size_t size, bool commit, bool allow_large);
bool mi_manage_os_memory(void* start, size_t size, bool is_committed, bool is_pinned, bool is_zero, int numa_node);
void mi_debug_show_arenas(void);
void mi_arenas_print(void);
void mi_arenas_purge(void);
size_t mi_arena_min_alignment(void);
size_t mi_arena_min_size(void);
size_t mi_arena_max_object_size(void);

typedef void* mi_arena_id_t;
void* mi_arena_area(mi_arena_id_t arena_id, size_t* size);
int  mi_reserve_huge_os_pages_at_ex(size_t pages, int numa_node, size_t timeout_msecs, bool exclusive, mi_arena_id_t* arena_id);
int  mi_reserve_os_memory_ex(size_t size, bool commit, bool allow_large, bool exclusive, mi_arena_id_t* arena_id);
bool mi_manage_os_memory_ex(void* start, size_t size, bool is_committed, bool is_pinned, bool is_zero, int numa_node, bool exclusive, mi_arena_id_t* arena_id);
bool mi_arena_contains(mi_arena_id_t arena_id, const void* p);
mi_heap_t* mi_heap_new_in_arena(mi_arena_id_t arena_id);

/* subprocesses */
typedef struct { void* _mi_subproc_id; } mi_subproc_id_t;
mi_subproc_id_t mi_subproc_main(void);
mi_subproc_id_t mi_subproc_current(void);
mi_subproc_id_t mi_subproc_new(void);
void mi_subproc_destroy(mi_subproc_id_t subproc);
void mi_subproc_add_current_thread(mi_subproc_id_t subproc);

typedef bool (mi_heap_visit_fun)(mi_heap_t* heap, void* arg);
bool mi_subproc_visit_heaps(mi_subproc_id_t subproc, mi_heap_visit_fun* visitor, void* arg);

/* theaps: a thread's handle on a heap, used on that thread only */
struct mi_theap_s;
typedef struct mi_theap_s mi_theap_t;

mi_theap_t* mi_heap_get_theap(mi_heap_t* heap);
mi_heap_t*  mi_theap_get_heap(const mi_theap_t* theap);
mi_theap_t* mi_theap_get_default(void);
mi_theap_t* mi_theap_set_default(mi_theap_t* theap);
void mi_theap_collect(mi_theap_t* theap, bool force);

void* mi_theap_malloc(mi_theap_t* theap, size_t size);
void* mi_theap_zalloc(mi_theap_t* theap, size_t size);
void* mi_theap_calloc(mi_theap_t* theap, size_t count, size_t size);
void* mi_theap_malloc_small(mi_theap_t* theap, size_t size);
void* mi_theap_zalloc_small(mi_theap_t* theap, size_t size);
void* mi_theap_malloc_aligned(mi_theap_t* theap, size_t size, size_t alignment);
void* mi_theap_zalloc_aligned(mi_theap_t* theap, size_t size, size_t alignment);
void* mi_theap_realloc(mi_theap_t* theap, void* p, size_t newsize);
void* mi_theap_rezalloc_sized(mi_theap_t* theap, void* p, size_t oldsize, size_t newsize);
void* mi_theap_realloc_aligned(mi_theap_t* theap, void* p, size_t newsize, size_t alignment);
void* mi_theap_rezalloc_aligned_sized(mi_theap_t* theap, void* p, size_t oldsize, size_t newsize, size_t alignment);

#define mi_theap_rezalloc(theap,p,oldsize,newsize)                    mi_theap_rezalloc_sized(theap,p,oldsize,newsize)
#define mi_theap_rezalloc_aligned(theap,p,oldsize,newsize,alignment)  mi_theap_rezalloc_aligned_sized(theap,p,oldsize,newsize,alignment)

/* experimental */
void mi_theap_guarded_set_sample_rate(mi_theap_t* theap, size_t sample_rate, size_t seed);
void mi_theap_guarded_set_size_bound(mi_theap_t* theap, size_t min, size_t max);
bool mi_unsafe_heap_page_is_under_utilized(mi_heap_t* heap, void* p, size_t perc_threshold);
void mi_theap_delete(mi_theap_t* theap);
void mi_theap_quiescent_abandon(mi_theap_t* theap);
size_t mi_thread_id_of(const void* p);

/* deprecated */
mi_theap_t* mi_heap_theap(mi_heap_t* heap);
bool mi_check_owned(const void* p);
bool mi_is_in_heap_region(const void* p);
void mi_thread_stats_print_out(mi_output_fun* out, void* arg);
bool mi_theap_visit_blocks(const mi_theap_t* theap, bool visit_blocks, mi_block_visit_fun* visitor, void* arg);
int  mi_reserve_huge_os_pages(size_t pages, double max_secs, size_t* pages_reserved);
void mi_stats_reset(void);
void mi_stats_merge(void);
void mi_stats_print(void* out); /* `out` is ignored and should be NULL */
void mi_stats_print_out(mi_output_fun* out, void* arg);
void mi_free_size(void* p, size_t size);
void mi_free_size_aligned(void* p, size_t size, size_t alignment);
/* the unsized link names, parenthesized past the macros above */
void* (mi_rezalloc)(void* p, size_t newsize);
void* (mi_recalloc)(void* p, size_t newcount, size_t size);
void* (mi_rezalloc_aligned)(void* p, size_t newsize, size_t alignment);
void* (mi_rezalloc_aligned_at)(void* p, size_t newsize, size_t alignment, size_t offset);
void* (mi_recalloc_aligned)(void* p, size_t newcount, size_t size, size_t alignment);
void* (mi_recalloc_aligned_at)(void* p, size_t newcount, size_t size, size_t alignment, size_t offset);
void* (mi_heap_rezalloc)(mi_heap_t* heap, void* p, size_t newsize);
void* (mi_heap_recalloc)(mi_heap_t* heap, void* p, size_t newcount, size_t size);
void* (mi_heap_rezalloc_aligned)(mi_heap_t* heap, void* p, size_t newsize, size_t alignment);
void* (mi_heap_rezalloc_aligned_at)(mi_heap_t* heap, void* p, size_t newsize, size_t alignment, size_t offset);
void* (mi_heap_recalloc_aligned)(mi_heap_t* heap, void* p, size_t newcount, size_t size, size_t alignment);
void* (mi_heap_recalloc_aligned_at)(mi_heap_t* heap, void* p, size_t newcount, size_t size, size_t alignment, size_t offset);
void* (mi_theap_rezalloc)(mi_theap_t* theap, void* p, size_t newsize);
void* (mi_theap_rezalloc_aligned)(mi_theap_t* theap, void* p, size_t newsize, size_t alignment);

/* options: indices are mimalloc v3.7.2's; the deprecated ones have no
   effect */
typedef enum mi_option_e {
  mi_option_show_errors,
  mi_option_show_stats,
  mi_option_verbose,
  mi_option_deprecated_eager_commit,
  mi_option_arena_eager_commit,
  mi_option_purge_decommits,
  mi_option_allow_large_os_pages,
  mi_option_reserve_huge_os_pages,
  mi_option_reserve_huge_os_pages_at,
  mi_option_reserve_os_memory,
  mi_option_deprecated_segment_cache,
  mi_option_deprecated_page_reset,
  mi_option_deprecated_abandoned_page_purge,
  mi_option_deprecated_segment_reset,
  mi_option_deprecated_eager_commit_delay,
  mi_option_purge_delay,
  mi_option_use_numa_nodes,
  mi_option_disallow_os_alloc,
  mi_option_os_tag,
  mi_option_max_errors,
  mi_option_max_warnings,
  mi_option_deprecated_max_segment_reclaim,
  mi_option_destroy_on_exit,
  mi_option_arena_reserve,
  mi_option_arena_purge_mult,
  mi_option_deprecated_purge_extend_delay,
  mi_option_disallow_arena_alloc,
  mi_option_retry_on_oom,
  mi_option_deprecated_visit_abandoned,
  mi_option_guarded_min,
  mi_option_guarded_max,
  mi_option_deprecated_unsafe_guarded_precise,
  mi_option_guarded_sample_rate,
  mi_option_guarded_sample_seed,
  mi_option_generic_collect,
  mi_option_page_reclaim_on_free,
  mi_option_page_full_retain,
  mi_option_page_max_candidates,
  mi_option_max_vabits,
  mi_option_pagemap_commit,
  mi_option_page_commit_on_demand,
  mi_option_page_max_reclaim,
  mi_option_page_cross_thread_max_reclaim,
  mi_option_allow_thp,
  mi_option_arena_purge_min_size,
  mi_option_arena_max_object_size,
  mi_option_arena_is_numa_local,
  mi_option_stats_merge_on_collect,
  mi_option_profile_alloc_interval,
  mi_option_profile_inuse_interval,
  mi_option_profile_time_interval,
  mi_option_profile_sample_rate,
  mi_option_stats_merge_threshold,
  mi_option_arena_purge_immediate_size,
  mi_option_mte,
  _mi_option_last,
  mi_option_large_os_pages = mi_option_allow_large_os_pages,
  mi_option_eager_region_commit = mi_option_arena_eager_commit,
  mi_option_reset_decommits = mi_option_purge_decommits,
  mi_option_reset_delay = mi_option_purge_delay,
  mi_option_limit_os_alloc = mi_option_disallow_os_alloc,
  mi_option_minimal_purge_size = mi_option_arena_purge_min_size
} mi_option_t;

bool mi_option_is_enabled(mi_option_t option);
void mi_option_enable(mi_option_t option);
void mi_option_disable(mi_option_t option);
void mi_option_set_enabled(mi_option_t option, bool enable);
void mi_option_set_enabled_default(mi_option_t option, bool enable);
long mi_option_get(mi_option_t option);
long mi_option_get_clamp(mi_option_t option, long min, long max);
size_t mi_option_get_size(mi_option_t option);
void mi_option_set(mi_option_t option, long value);
void mi_option_set_default(mi_option_t option, long value);

/* posix, BSD and Microsoft compatibility */
size_t mi_malloc_size(const void* p);
size_t mi_malloc_good_size(size_t size);
size_t mi_malloc_usable_size(const void* p);
int   mi_posix_memalign(void** p, size_t alignment, size_t size);
void* mi_memalign(size_t alignment, size_t size);
void* mi_valloc(size_t size);
void* mi_pvalloc(size_t size);
void* mi_aligned_alloc(size_t alignment, size_t size);
void* mi_reallocarray(void* p, size_t count, size_t size);
int   mi_reallocarr(void* ptrp, size_t count, size_t size);
void* mi_aligned_recalloc(void* p, size_t newcount, size_t size, size_t alignment);
void* mi_aligned_offset_recalloc(void* p, size_t newcount, size_t size, size_t alignment, size_t offset);
void  mi_free_aligned_sized(void* p, size_t alignment, size_t size);
void* mi__expand(void* p, size_t newsize);
int   mi_dupenv_s(char** buf, size_t* size, const char* name);
int   mi_wdupenv_s(wchar_t** buf, size_t* size, const wchar_t* name);
wchar_t* mi_wcsdup(const wchar_t* s);
unsigned char* mi_mbsdup(const unsigned char* s);

/* C++ `new` semantics */
void* mi_new(size_t size);
void* mi_new_aligned(size_t size, size_t alignment);
void* mi_new_nothrow(size_t size);
void* mi_new_aligned_nothrow(size_t size, size_t alignment);
void* mi_new_n(size_t count, size_t size);
void* mi_new_realloc(void* p, size_t newsize);
void* mi_new_reallocn(void* p, size_t newcount, size_t size);
void* mi_heap_alloc_new(mi_heap_t* heap, size_t size);
void* mi_heap_alloc_new_n(mi_heap_t* heap, size_t count, size_t size);
void* mi_theap_alloc_new(mi_theap_t* theap, size_t size);
void* mi_theap_alloc_new_n(mi_theap_t* theap, size_t count, size_t size);
void* mi_theap_alloc_new_nothrow(mi_theap_t* theap, size_t size);

/* constant-size allocation; `wsize` counts machine words */
void* mi_wzalloc_small(size_t wsize);
void* mi_wmalloc_small(size_t wsize);
void* mi_theap_wmalloc_small(mi_theap_t* theap, size_t wsize);
void* mi_theap_wzalloc_small(mi_theap_t* theap, size_t wsize);

static inline size_t mi_wsize_from_size(size_t size) {
  return (size + sizeof(size_t) - 1) / sizeof(size_t);
}
static inline void* mi_malloc_csize(size_t size) {
  if (size <= MI_SMALL_SIZE_MAX) { return mi_wmalloc_small(mi_wsize_from_size(size)); } else { return mi_malloc(size); }
}
static inline void* mi_zalloc_csize(size_t size) {
  if (size <= MI_SMALL_SIZE_MAX) { return mi_wzalloc_small(mi_wsize_from_size(size)); } else { return mi_zalloc(size); }
}
static inline void* mi_theap_malloc_csize(mi_theap_t* theap, size_t size) {
  if (size <= MI_SMALL_SIZE_MAX) { return mi_theap_wmalloc_small(theap,mi_wsize_from_size(size)); } else { return mi_theap_malloc(theap,size); }
}
static inline void* mi_theap_zalloc_csize(mi_theap_t* theap, size_t size) {
  if (size <= MI_SMALL_SIZE_MAX) { return mi_theap_wzalloc_small(theap,mi_wsize_from_size(size)); } else { return mi_theap_zalloc(theap,size); }
}
static inline void mi_free_csize(void* p, size_t size) {
  if (size <= MI_SMALL_SIZE_MAX) { mi_free_small(p); } else { mi_free(p); }
}
static inline void mi_free_csize_nonnull(void* p, size_t size) {
  if (size <= MI_SMALL_SIZE_MAX) { mi_free_small_nonnull(p); } else { mi_free(p); }
}
static inline void mi_free_csize_aligned(void* p, size_t size, size_t aligned) {
  if (aligned <= size && size <= MI_SMALL_SIZE_MAX) { mi_free_small(p); } else { mi_free(p); }
}
static inline void mi_free_csize_aligned_nonnull(void* p, size_t size, size_t aligned) {
  if (aligned <= size && size <= MI_SMALL_SIZE_MAX) { mi_free_small_nonnull(p); } else { mi_free(p); }
}
void mi_free_small_local(void* p);
void mi_free_small_local_nonnull(void* p);

/* statistics (mimalloc-stats.h) */
#define MI_STAT_VERSION 6

#if defined(_MSC_VER)
#define mi_decl_align(a) __declspec(align(a))
#elif defined(__GNUC__)
#define mi_decl_align(a) __attribute__((aligned(a)))
#elif defined(__cplusplus) && __cplusplus >= 201103L
#define mi_decl_align(a) alignas(a)
#else
#define mi_decl_align(a) _Alignas(a)
#endif

typedef struct mi_stat_count_s { int64_t total; int64_t peak; int64_t current; } mi_stat_count_t;
typedef struct mi_stat_counter_s { int64_t total; } mi_stat_counter_t;

#define MI_STAT_FIELDS() \
  MI_STAT_COUNT(pages) \
  MI_STAT_COUNT(reserved) \
  MI_STAT_COUNT(committed) \
  MI_STAT_COUNTER(reset) \
  MI_STAT_COUNTER(purged) \
  MI_STAT_COUNT(page_committed) \
  MI_STAT_COUNT(pages_abandoned) \
  MI_STAT_COUNT(threads) \
  MI_STAT_COUNT(allocated) \
  MI_STAT_COUNTER(malloc_count) \
  MI_STAT_COUNTER(free_count) \
  MI_STAT_COUNTER(freed) \
  MI_STAT_COUNTER(malloc_requested) \
  MI_STAT_COUNTER(mmap_calls) \
  MI_STAT_COUNTER(commit_calls) \
  MI_STAT_COUNTER(reset_calls) \
  MI_STAT_COUNTER(purge_calls) \
  MI_STAT_COUNTER(arena_count) \
  MI_STAT_COUNTER(malloc_guarded_count) \
  MI_STAT_COUNTER(arena_rollback_count) \
  MI_STAT_COUNTER(arena_purges) \
  MI_STAT_COUNTER(pages_extended) \
  MI_STAT_COUNTER(pages_retire) \
  MI_STAT_COUNTER(page_searches) \
  MI_STAT_COUNTER(page_searches_count) \
  MI_STAT_COUNT(segments) \
  MI_STAT_COUNT(segments_abandoned) \
  MI_STAT_COUNT(segments_cache) \
  MI_STAT_COUNT(_segments_reserved) \
  MI_STAT_COUNT(heaps) \
  MI_STAT_COUNT(theaps) \
  MI_STAT_COUNT(pages_os_abandoned) \
  MI_STAT_COUNT(pages_os_allocated) \
  MI_STAT_COUNTER(pages_reclaim_on_alloc) \
  MI_STAT_COUNTER(pages_reclaim_on_free) \
  MI_STAT_COUNTER(pages_reabandon_full) \
  MI_STAT_COUNTER(pages_unabandon_busy_wait) \
  MI_STAT_COUNTER(pages_unown_cas_retry) \
  MI_STAT_COUNTER(heaps_delete_wait) \
  MI_STAT_COUNTER(pages_stat_updates) \
  MI_STAT_COUNTER(pages_stat_update_count) \
  MI_STAT_COUNTER(profile_samples) \
  MI_STAT_COUNT(malloc_normal) \
  MI_STAT_COUNT(malloc_huge) \
  MI_STAT_COUNTER(malloc_normal_count) \
  MI_STAT_COUNTER(malloc_huge_count)

typedef enum mi_chunkbin_e {
  MI_CBIN_SMALL,
  MI_CBIN_OTHER,
  MI_CBIN_MEDIUM,
  MI_CBIN_LARGE,
  MI_CBIN_HUGE,
  MI_CBIN_NONE,
  MI_CBIN_COUNT
} mi_chunkbin_t;

#define MI_BIN_HUGE             (73U)
#define MI_STAT_COUNT(stat)     mi_stat_count_t stat;
#define MI_STAT_COUNTER(stat)   mi_stat_counter_t stat;

typedef struct mi_stats_s {
  size_t size;
  size_t version;
  mi_decl_align(8) MI_STAT_FIELDS()
  mi_stat_count_t   _stat_reserved[4];
  mi_stat_counter_t _stat_counter_reserved[4];
  mi_stat_count_t   malloc_bins[MI_BIN_HUGE+1];
  mi_stat_count_t   page_bins[MI_BIN_HUGE+1];
  mi_stat_count_t   chunk_bins[MI_CBIN_COUNT];
} mi_stats_t;

#undef MI_STAT_COUNT
#undef MI_STAT_COUNTER

static inline void mi_stats_header_init(mi_stats_t* stats) {
  stats->size = sizeof(*stats);
  stats->version = MI_STAT_VERSION;
}
static inline void mi_stats_init(mi_stats_t* stats) {
  memset(stats,0,sizeof(*stats));
  mi_stats_header_init(stats);
}
#define mi_stats_t_decl(name)  mi_stats_t name; mi_stats_init(&name);

bool  mi_heap_stats_get(mi_heap_t* heap, mi_stats_t* stats);
char* mi_heap_stats_get_json(mi_heap_t* heap, size_t buf_size, char* buf);
void  mi_heap_stats_print_out(mi_heap_t* heap, mi_output_fun* out, void* arg);
bool  mi_subproc_stats_get(mi_subproc_id_t subproc_id, mi_stats_t* stats);
char* mi_subproc_stats_get_json(mi_subproc_id_t subproc_id, size_t buf_size, char* buf);
void  mi_subproc_stats_print_out(mi_subproc_id_t subproc_id, mi_output_fun* out, void* arg);
void  mi_subproc_heap_stats_print_out(mi_subproc_id_t subproc_id, mi_output_fun* out, void* arg);
bool  mi_stats_get(mi_stats_t* stats);
char* mi_stats_get_json(size_t buf_size, char* buf); /* mi_free the result when buf is NULL */
void  mi_heap_stats_merge_to_subproc(mi_heap_t* heap);
bool  mi_subproc_stats_get_exclusive(mi_subproc_id_t subproc_id, mi_stats_t* stats);
char* mi_stats_as_json(mi_stats_t* stats, size_t buf_size, char* buf);
size_t mi_stats_get_bin_size(size_t bin);
bool  mi_theap_stats_get(mi_theap_t* theap, mi_stats_t* stats);
void  mi_theap_stats_merge_to_heap(mi_theap_t* theap);

#ifdef __cplusplus
}
#endif
#endif /* RS_MIMALLOC_H */
