# Upstream map

`rs_alloc` ports mimalloc v3.7.2, pinned as the `oracle/mimalloc-v3`
submodule (`d152301e`). This file maps every upstream function, type and helper to
its Rust item, the upstream files to the Rust modules, and lists what
differs from upstream on purpose.

## Naming rule

- Drop the `mi_` or `_mi_` prefix for free functions. For example,
  `_mi_os_commit` becomes `os::os_commit`. Keep the noun even if it
  repeats the module name.
- Drop the noun supplied by a method receiver. `mi_heap_malloc` becomes
  `HeapHandle::malloc`.
- Convert types to CamelCase without `mi_` and `_t`. For example,
  `mi_theap_t` becomes `Theap`. Drop a trailing underscore on helpers.
- Keep the C spelling for exports in `rs_alloc_ffi` and
  `rs_alloc_override`. The safe API, constructors, associated constants
  and Rust ownership types use idiomatic Rust names. The tables explain
  other departures from the rule.

## Layout

Paths in the core are relative to `crates/rs_alloc/src/`. `ffi` and
`override` refer to the entry crates in `crates/`. The sole upstream
pin supplies both the test programs and the renamed `v3_mi_*` oracle.

| Upstream | Rust |
| --- | --- |
| `src/arena/bitmap.c`, `bitmap.h`, `bitmap-chunk.c`, `bitmap-chunk.h` | `bitmap.rs` |
| `include/mimalloc-stats.h` (`mi_chunkbin_t`) | `bitmap.rs::ChunkBin` |
| `src/heap/page-map.c`, `include/mimalloc/heap/page-map.h` | `page_map.rs` |
| `include/mimalloc/config.h`, `arch.h` (page map and aligned metadata geometry) | `page_map.rs` |
| `include/mimalloc/config.h` (`MI_ARENA_SLICE_SHIFT`, `MI_LARGE_PAGE_SIZE`) | `geometry.rs` |
| `src/arena/arena-alloc.c`, `src/arena/arena.c`, `src/arena/arena.h`, `mi_arena_t` and the arena part of `mi_subproc_t` | `arena.rs` |
| `src/util/memid.c`, `mi_memid_t`, `mi_memkind_t` | `memid.rs` |
| `mi_page_t`, `mi_block_t`, `include/mimalloc/alloc/page.h`, the free lists of `src/alloc/page.c`, the bins of `src/alloc/page-queue.c` | `page.rs` |
| `src/arena/arena-page-alloc.c` (fresh pages, page free) | `arena_page.rs` |
| `src/alloc/page.c` (fresh, full, retire, collect), `src/alloc/alloc-generic.c` | `pages.rs` |
| `mi_theap_t`, `mi_page_queue_t`, `mi_heap_t`, `src/heap/theap.c`, `src/alloc/page-queue.c`, the default theap of `prim-tls.h`, the thread part of `process.c` | `theap.rs` |
| `src/alloc/alloc.c` | `alloc.rs` |
| `src/alloc/alloc-aligned.c` | `alloc_aligned.rs` |
| `src/alloc/free.c` | `free.rs` |
| `src/arena/arena-heap.c`, the abandoned pages of `src/arena/arena-page.c` | `arena_abandon.rs` |
| `src/heap/heap.c` (first-class heaps) | `heap.rs` |
| `src/heap/subproc.c` (fork support) | `fork.rs` |
| `src/prim/os.c` (secure guard pages; the rest is the crate's `os.rs`) | `os.rs` |
| `src/profile/sample-guarded.c`, `include/mimalloc/profile/sample-guarded.h`, the sampling of `src/profile/sample-profile.c` and `sample-profile.h` (`guarded`) | `sample.rs` |
| `src/heap/subproc.c` (subprocesses), the rest of `mi_subproc_t` | `subproc.rs` |
| `include/mimalloc-stats.h` (`mi_stats_t`), `src/util/stats.c`, `include/mimalloc/util/stats.h`, the page statistics of `src/alloc/page.c` | `stats.rs`, `pages.rs` |
| `include/mimalloc.h` | `include/rs_mimalloc.h`, `ffi::mi_*`, `capi.rs` and `mimalloc.rs` |
| `src/alloc/alloc-posix.c`, `alloc-override.c` | `rs_alloc_ffi/src/lib.rs`, `rs_alloc_override/src/lib.rs` |
| `src/heap/process.c` | `process.rs` for `process_init`, `process_done` and `thread_set_in_threadpool`, `theap.rs` for thread lifetime |
| `src/util/options.c`, `mi_option_e` | `options.rs` and `hooks.rs` for output, error and deferred callbacks |
| `src/util/random.c`, `libc.c`, `threadlocal.c` | `random.rs`, Rust core operations, `theap.rs::theap_tls` |
| `src/prim/prim.c`, `prim-tls.c`, platform backends | `prim/`, `theap.rs` and `process.rs` |
| Rust entry points | `api.rs` and `rs_alloc_api/src/lib.rs` (`RsAlloc`, thread-bound `Heap`) |

### `src/alloc/alloc-posix.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_malloc_good_size` | `ffi::mi_malloc_good_size` | ffi | calls alloc.rs::good_size |
| `mi_cfree` | `ffi::mi_cfree` | ffi |  |
| `mi_posix_memalign` | `ffi::mi_posix_memalign`, `ffi::posix_memalign_impl` | ffi | impl shared with override::posix_memalign; uses alloc_aligned::malloc_aligned_keep_errno |
| `mi_memalign` | `ffi::mi_memalign` | ffi |  |
| `mi_valloc` | `ffi::mi_valloc`, `override::valloc` | ffi |  |
| `mi_pvalloc` | `ffi::mi_pvalloc` | ffi |  |
| `mi_aligned_alloc` | `ffi::mi_aligned_alloc`, `override::aligned_alloc` | ffi |  |
| `mi_reallocarray` | `ffi::mi_reallocarray` | ffi |  |
| `mi_reallocarr` | `ffi::mi_reallocarr` | ffi |  |
| `mi__expand` | `ffi::mi__expand` | ffi |  |
| `mi_wcsdup` | `ffi::mi_wcsdup` | ffi |  |
| `mi_mbsdup` | `ffi::mi_mbsdup` | ffi |  |
| `mi_dupenv_s` | `ffi::mi_dupenv_s` | ffi | reads std::env::var |
| `mi_wdupenv_s` | `ffi::mi_wdupenv_s` | ffi | reads std::env::var (upstream: Windows _wgetenv only) |
| `mi_aligned_offset_recalloc` | `ffi::mi_aligned_offset_recalloc` | ffi |  |
| `mi_aligned_recalloc` | `ffi::mi_aligned_recalloc` | ffi |  |

### `src/alloc/alloc-override.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_malloc_size` | `ffi::mi_malloc_size` | ffi |  |
| `mi_malloc_usable_size` | `ffi::mi_malloc_usable_size`, `override::malloc_usable_size` | ffi |  |
| `cfree` | — | not-ported | override exports no cfree (ffi::mi_cfree exists) |
| `pvalloc` | `override::pvalloc`, `override::__libc_pvalloc` | ffi |  |
| `memalign` | `override::memalign`, `override::__libc_memalign` | ffi |  |
| `_aligned_malloc` | — | not-ported | non-Windows MSVC-compat alias, not overridden |
| `reallocarray` | `override::reallocarray` | ffi |  |
| `reallocarr` | — | not-ported | NetBSD weak override not exported (ffi::mi_reallocarr exists) |

### `src/prim/os.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_os_has_overcommit` | `os.rs::os_has_overcommit` | same |  |
| `_mi_os_has_virtual_reserve` | — | not-ported | no caller: reserve/commit split is always assumed |
| `_mi_os_page_size` | `os.rs::os_page_size` | same | cached, lazily runs os_init |
| `_mi_os_large_page_size` | `os.rs::os_large_page_size` | same | dead code: no large OS pages |
| `_mi_os_canuse_large_page` | — | not-ported | no explicit large OS pages |
| `_mi_os_good_alloc_size` | `os.rs::os_good_alloc_size` | same |  |
| `_mi_os_init` | `os.rs::os_init` | same | lazy, from the first config query |
| `_mi_os_get_aligned_hint` | — | not-ported | no hinted aligned mmap; over-allocate and trim |
| `mi_os_prim_free` | `prim/reservation.rs::Reservation::release` | merged | into os.rs::os_free (stats) + Reservation::release (unmap) |
| `_mi_os_free_ex` | `os.rs::os_free`, `arena.rs::os_free` | merged | into os.rs::os_free; still_committed handled by caller (arena.rs::os_free) |
| `_mi_os_free` | `os.rs::os_free` | same | wasm: adopts block into arena instead of unmapping |
| `mi_os_prim_alloc_at` | `prim/reservation.rs::Reservation::reserve` | merged | into Reservation::reserve; no hint address |
| `mi_os_prim_alloc` | `prim/reservation.rs::Reservation::reserve` | merged | into Reservation::reserve; stats in os.rs::os_alloc_aligned |
| `mi_os_prim_alloc_aligned` | `prim/unix.rs::prim_alloc`, `prim/windows.rs::prim_alloc` | merged | over-allocate/trim lives in each backend alloc |
| `_mi_os_alloc` | `os.rs::os_alloc_aligned` | merged | into os.rs::os_alloc_aligned (alignment = page) |
| `_mi_os_alloc_aligned` | `os.rs::os_alloc_aligned` | same | returns owned Reservation; arena.rs::os_alloc_aligned is the memid wrapper |
| `mi_os_ensure_zero` | — | not-ported | no os zalloc caller; Reservation::is_zero reported instead |
| `_mi_os_zalloc` | — | not-ported | no caller (meta data comes from arena/static) |
| `_mi_os_alloc_aligned_at_offset` | `arena.rs::os_alloc_aligned` | merged | into arena.rs::os_alloc_aligned (align_offset arg) |
| `mi_os_page_align_areax` | `prim/reservation.rs::Reservation::cut` | merged | Reservation::cut rounds len up to pages; start assumed aligned |
| `mi_os_page_align_area_conservative` | — | not-ported | callers pass page-aligned ranges |
| `_mi_os_commit_ex` | `os.rs::os_commit_ex` | same |  |
| `_mi_os_commit` | `os.rs::os_commit` | same | takes a Span |
| `mi_os_decommit_ex` | `os.rs::os_decommit`, `os.rs::os_purge_ex` | merged | inlined in os.rs::os_decommit and os.rs::os_purge_ex |
| `_mi_os_decommit` | `os.rs::os_decommit` | same | takes a Range |
| `_mi_os_reset` | `os.rs::os_purge`, `os.rs::os_purge_ex` | merged | inlined reset arm of os.rs::os_purge/os_purge_ex |
| `_mi_os_reuse` | — | not-ported | no MADV_FREE_REUSE (macOS) |
| `_mi_os_purge_ex` | `os.rs::os_purge_ex` | same |  |
| `_mi_os_purge` | `os.rs::os_purge` | same | takes purge_decommits flag, not the option; no purge_delay<0 check |
| `mi_os_protectx` | `os.rs::os_protect` | merged | into os.rs::os_protect (on flag) |
| `_mi_os_protect` | `os.rs::os_protect` | same | bool on/off covers protect and unprotect |
| `_mi_os_unprotect` | `os.rs::os_protect` | merged | os.rs::os_protect(range, false) |
| `mi_os_claim_huge_pages` | — | not-ported | no huge OS pages; reserve_huge_os_pages uses normal memory |
| `_mi_os_alloc_huge_os_pages` | `arena.rs::reserve_huge_os_pages_at_ex` | merged | plain reserve_os_memory_ex; no 1GiB pages |
| `mi_os_free_huge_os_pages` | — | not-ported | no huge OS pages |
| `_mi_os_numa_node_count` | `prim/mod.rs::prim_numa_node_count` | merged | prim dispatcher clamps to >=1; no cache, no use_numa_nodes |
| `mi_os_numa_node_get` | — | not-ported | no NUMA affinity |
| `_mi_os_numa_node` | — | not-ported | no NUMA affinity |

### `src/util/options.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_version` | `lib.rs::version`, `ffi::mi_version` | same |  |
| `mi_option_has_size_in_kib` | `options.rs::env::option_has_size_in_kib` | same |  |
| `_mi_options_init` | `process.rs::process_init`, `options.rs::guarded_init` | merged | env pass is lazy (ensure_init_slow); guarded_init + print called from process_init |
| `mi_options_print` | `options.rs::options_print`, `ffi::mi_options_print` | same | no version/debug header lines |
| `_mi_option_get_fast` | `options.rs::option_get` | merged | into options.rs::option_get |
| `mi_option_get` | `options.rs::option_get`, `ffi::mi_option_get` | same | re-exported via capi::options |
| `mi_option_get_clamp` | `options.rs::option_get_clamp`, `ffi::mi_option_get_clamp` | same |  |
| `mi_option_get_size` | `options.rs::option_get_size`, `ffi::mi_option_get_size` | same |  |
| `mi_option_set` | `options.rs::option_set`, `ffi::mi_option_set` | same | refuses destroy_on_exit (set_raw does not) |
| `mi_option_set_default` | `options.rs::option_set_default`, `ffi::mi_option_set_default` | same | refuses destroy_on_exit |
| `mi_option_is_enabled` | `options.rs::option_is_enabled`, `ffi::mi_option_is_enabled` | same |  |
| `mi_option_set_enabled` | `ffi::mi_option_set_enabled` | ffi | ffi option_store helper |
| `mi_option_set_enabled_default` | `ffi::mi_option_set_enabled_default` | ffi | ffi option_store helper |
| `mi_option_enable` | `ffi::mi_option_enable` | ffi |  |
| `mi_option_disable` | `ffi::mi_option_disable` | ffi |  |
| `mi_out_stderr` | `options.rs::out_fmt` | merged | stderr fallback of out_fmt via prim::write_stderr |
| `mi_out_buf` | — | not-ported | no early-output buffer; stderr written directly |
| `mi_out_buf_flush` | — | not-ported | no early-output buffer |
| `mi_out_buf_stderr` | — | not-ported | no early-output buffer |
| `mi_out_get_default` | `options.rs::out_fmt` | merged | hook-or-stderr choice inline in out_fmt |
| `mi_register_output` | `hooks.rs::register_output`, `ffi::mi_register_output` | same |  |
| `mi_add_stderr_output` | — | not-ported | no early-output buffer to flush |
| `mi_recurse_enter_prim` | `options.rs::out_fmt` | merged | IN_OUTPUT thread-local guard |
| `mi_recurse_exit_prim` | `options.rs::out_fmt` | merged | HookExit clears IN_OUTPUT |
| `mi_recurse_enter` | `options.rs::out_fmt` | merged | IN_OUTPUT thread-local guard |
| `mi_recurse_exit` | `options.rs::out_fmt` | merged | HookExit clears IN_OUTPUT |
| `_mi_fputs` | `options.rs::fputs` | same | no prefix argument |
| `mi_vfprintf` | — | rust-core | core::fmt into stack Text |
| `_mi_fprintf` | — | rust-core | core::fmt into stack Text, then out_to |
| `mi_vfprintf_thread` | — | not-ported | no thread-id prefix on messages |
| `_mi_message` | `options.rs::out_fmt` | merged | callers write the line through out_fmt; no mimalloc: prefix |
| `_mi_trace_message` | — | not-ported | no trace messages |
| `_mi_verbose_message` | `options.rs::verbose_message` | same | takes fmt::Arguments |
| `mi_show_error_message` | `options.rs::report` | merged | show/max_errors logic in report |
| `_mi_warning_message` | `options.rs::warning_message` | same | takes a whole &str line |
| `_mi_assert_fail` | — | rust-core | debug_assert!/panic |
| `mi_error_default` | `options.rs::error_default` | same |  |
| `mi_register_error` | `hooks.rs::register_error`, `ffi::mi_register_error` | same |  |
| `_mi_error_message` | `options.rs::error_message`, `options.rs::report` | same | hook deferred past owner token (report/error_deferred) |
| `mi_option_init` | `options.rs::ensure_init_slow`, `options.rs::env::apply`, `options.rs::env::parse_value` | split | all options at once, lazily; no rename proposed |

### `src/util/random.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `rotl` | — | rust-core | u32::rotate_left |
| `qround` | `random.rs::qround` | same |  |
| `chacha_block` | `random.rs::RandomCtx::chacha_block` | same |  |
| `chacha_next32` | `random.rs::RandomCtx::chacha_next32` | same |  |
| `read32` | — | rust-core | u32::from_le_bytes |
| `chacha_init` | `random.rs::RandomCtx::chacha_init` | same |  |
| `chacha_split` | `random.rs::RandomCtx::chacha_split` | same |  |
| `mi_random_is_initialized` | `random.rs::RandomCtx::is_initialized` | same |  |
| `_mi_random_split` | `random.rs::RandomCtx::split` | same |  |
| `_mi_random_next` | `random.rs::RandomCtx::next_usize` | kept | keys an uninitialized ctx quietly |
| `_mi_os_random_weak` | `random.rs::os_random_weak` | same |  |
| `mi_random_init_ex` | `random.rs::RandomCtx::init_ex`, `random.rs::RandomCtx::key_from_os` | split | key_from_os is the body minus warning (also init_quiet) |
| `_mi_random_init` | `random.rs::RandomCtx::init` | same |  |
| `_mi_random_init_weak` | `random.rs::RandomCtx::init_weak` | same |  |
| `_mi_random_reinit_if_weak` | `random.rs::RandomCtx::reinit_if_weak` | same |  |
| `array_equals` | — | not-ported | self-test replaced by unit tests |
| `chacha_test` | — | not-ported | RFC 8439 vectors are unit tests |

### `src/util/libc.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_toupper` | — | rust-core | u8::to_ascii_uppercase |
| `_mi_strnicmp` | `options.rs::env::match_name` | rust-core | eq_ignore_ascii_case on byte slices |
| `_mi_streq` | — | rust-core | slice equality |
| `_mi_strlcpy` | — | rust-core | slice copy |
| `_mi_strlcat` | — | rust-core | slice copy |
| `_mi_strnlen` | — | rust-core | CStr / slice length |
| `_mi_strlen` | — | rust-core | CStr::to_bytes().len() |
| `_mi_getenv` | `prim/mod.rs::prim_getenv` | same |  |
| `_mi_atomic_once_enter` | `process.rs::process_init` | rust-core | AtomicBool swap; other threads do not block until init ends |
| `_mi_atomic_once_release` | — | rust-core | no lock to release (AtomicBool swap) |
| `mi_outc` | — | rust-core | core::fmt |
| `mi_outs` | — | rust-core | core::fmt |
| `mi_out_fill` | — | rust-core | core::fmt |
| `mi_out_alignright` | — | rust-core | core::fmt |
| `mi_out_num` | — | rust-core | core::fmt |
| `_mi_vsnprintf` | — | rust-core | core::fmt::Write into fixed buffers (options.rs) |
| `_mi_snprintf` | — | rust-core | core::fmt |
| `mi_byte_sum32` | — | rust-core | u32::count_ones |
| `mi_popcount_generic32` | — | rust-core | u32::count_ones |
| `_mi_popcount_generic` | — | rust-core | usize::count_ones |
| `mi_byte_sum64` | — | rust-core | u64::count_ones |
| `mi_popcount_generic64` | — | rust-core | u64::count_ones |

### `src/prim/unix/prim.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_prim_open` | — | rust-core | direct libc call (libc crate) |
| `mi_prim_read` | — | rust-core | direct libc call (libc crate) |
| `mi_prim_close` | — | rust-core | direct libc call (libc crate) |
| `mi_prim_access` | — | rust-core | direct libc call (libc crate) |
| `unix_detect_overcommit` | `prim/unix.rs::unix_detect_overcommit` | same |  |
| `unix_detect_physical_memory` | — | not-ported | no physical memory query |
| `_mi_prim_mem_init` | `prim/mod.rs::prim_mem_init`, `prim/unix.rs::prim_mem_init` | same | returns MemConfig; mod.rs is the dispatcher |
| `_mi_prim_free` | `prim/reservation.rs::Reservation::release`, `prim/unix.rs::prim_free` | same | consumes the Reservation |
| `unix_madvise` | `prim/unix.rs::prim_decommit`, `prim/unix.rs::prim_reset` | merged | direct libc::madvise |
| `unix_mmap_prim` | `prim/unix.rs::unix_mmap` | merged | into unix_mmap; no PR_SET_VMA name |
| `unix_mmap_prim_aligned` | — | not-ported | no MAP_ALIGNED/hint; alloc over-allocates and trims |
| `unix_mmap_fd` | — | not-ported | no macOS VM tag |
| `unix_mmap` | `prim/unix.rs::unix_mmap` | same | no large/huge page flags |
| `_mi_prim_alloc` | `prim/reservation.rs::Reservation::reserve`, `prim/unix.rs::prim_alloc` | same | includes os.c aligned trim |
| `unix_mprotect_hint` | — | not-ported | no max_map_count hint |
| `_mi_prim_commit` | `prim/reservation.rs::Span::commit`, `prim/unix.rs::prim_commit` | same |  |
| `_mi_prim_reuse` | — | not-ported | no MADV_FREE_REUSE (macOS) |
| `_mi_prim_decommit` | `prim/reservation.rs::Range::decommit`, `prim/unix.rs::prim_decommit` | same | Darwin remaps MAP_FIXED |
| `_mi_prim_reset` | `prim/reservation.rs::Range::reset`, `prim/unix.rs::prim_reset` | same |  |
| `_mi_prim_protect` | `prim/reservation.rs::Range::protect`, `prim/unix.rs::prim_protect` | same |  |
| `mi_prim_mbind` | — | not-ported | no NUMA |
| `_mi_prim_alloc_huge_os_pages` | — | not-ported | no huge OS pages |
| `_mi_prim_numa_node` | — | not-ported | no NUMA |
| `_mi_prim_numa_node_count` | `prim/mod.rs::prim_numa_node_count`, `prim/unix.rs::prim_numa_node_count` | same | unix backend returns 1; mod.rs also serves _mi_os_numa_node_count |
| `mi_prim_clock_now_lowres` | — | not-ported | monotonic clock only |
| `_mi_prim_clock_now` | `prim/mod.rs::prim_clock_now`, `prim/unix.rs::prim_clock_now` | same | nanoseconds, upstream milliseconds |
| `timeval_secs` | `prim/unix.rs::prim_process_info` | merged | closure in process_info |
| `_mi_prim_process_info` | `prim/mod.rs::prim_process_info`, `prim/unix.rs::prim_process_info` | same |  |
| `_mi_prim_out_stderr` | `prim/mod.rs::prim_out_stderr`, `prim/unix.rs::prim_out_stderr` | same | std only |
| `mi_get_environ` | `prim/unix.rs::env_with` | merged | environ read in env_with (Linux only) |
| `_mi_prim_getenv` | `prim/mod.rs::prim_getenv`, `prim/unix.rs::prim_getenv` | same | libc getenv, not an environ walk |
| `_mi_prim_random_buf` | `random.rs::prim_random_buf`, `prim/mod.rs::os_random`, `prim/unix.rs::os_random` | split | getrandom syscall in backend; /dev/urandom fallback in random.rs |
| `mi_pthread_done` | `theap.rs::thread_done_cb` | merged | TLS dtor passed to TlsSlot::new |
| `_mi_prim_thread_init_auto_done` | `theap.rs::done_slot`, `prim/unix.rs::tls_new` | merged | key created lazily in theap.rs::done_slot |
| `_mi_prim_thread_done_auto_done` | — | not-ported | TLS key deliberately kept at process_done |
| `_mi_prim_thread_associate_default_heap` | `theap.rs::theap_set_default` | merged | done_slot().set in heap_set_default_direct |

### `src/prim/windows/prim.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_win_loadlibrary` | — | not-ported | windows-sys static imports; no dynamic lookup |
| `mi_win_getlibrary` | — | not-ported | windows-sys static imports; no dynamic lookup |
| `mi_win_freelibrary` | — | not-ported | windows-sys static imports; no dynamic lookup |
| `win_enable_large_os_pages_once` | — | not-ported | no SeLockMemoryPrivilege request; large pages tried opportunistically |
| `win_enable_large_os_pages` | — | not-ported | no SeLockMemoryPrivilege request |
| `_mi_prim_mem_init` | `prim/windows.rs::prim_mem_init` | same |  |
| `_mi_prim_free` | `prim/windows.rs::prim_free` | same |  |
| `win_virtual_alloc_prim_once` | `prim/windows.rs::prim_alloc` | merged | into windows.rs::alloc |
| `win_is_out_of_memory_error` | — | not-ported | no commit-retry loop on OOM |
| `win_virtual_alloc_prim` | `prim/windows.rs::prim_alloc` | merged | into windows.rs::alloc (no VirtualAlloc2) |
| `win_virtual_alloc` | `prim/windows.rs::prim_alloc` | merged | large-page attempt inline in windows.rs::alloc |
| `_mi_prim_alloc` | `prim/windows.rs::prim_alloc` | same | includes os.c aligned reserve dance |
| `_mi_prim_commit` | `prim/windows.rs::prim_commit` | same |  |
| `_mi_prim_decommit` | `prim/windows.rs::prim_decommit` | same |  |
| `_mi_prim_reset` | `prim/windows.rs::prim_reset` | same |  |
| `_mi_prim_reuse` | — | not-ported | no-op upstream on Windows |
| `_mi_prim_protect` | `prim/windows.rs::prim_protect` | same |  |
| `_mi_prim_alloc_huge_os_pagesx` | — | not-ported | no huge OS pages |
| `_mi_prim_alloc_huge_os_pages` | — | not-ported | no huge OS pages |
| `_mi_prim_numa_node` | — | not-ported | no NUMA affinity |
| `_mi_prim_numa_node_count` | `prim/windows.rs::prim_numa_node_count` | same |  |
| `mi_to_msecs` | `prim/windows.rs::ticks_to_ns` | merged | ns-scaled counterpart; name tracks the unit, keep |
| `_mi_prim_clock_now` | `prim/windows.rs::prim_clock_now` | same | nanoseconds |
| `filetime_msecs` | `prim/windows.rs::prim_process_info` | merged | inline in process_info |
| `_mi_prim_process_info` | `prim/windows.rs::prim_process_info` | same |  |
| `_mi_prim_out_stderr` | `prim/mod.rs::prim_out_stderr` | merged | std::io::stderr fallback in the dispatcher |
| `_mi_prim_getenv` | `prim/windows.rs::prim_getenv` | same |  |
| `_mi_prim_random_buf` | `random.rs::prim_random_buf`, `prim/windows.rs::os_random` | split | BCryptGenRandom in backend |
| `mi_win_tls_init` | — | not-ported | default heap is a Rust thread_local, no fixed TLS slot |
| `mi_win_main` | `process.rs::auto_process_init` | merged | .CRT$XCU initializer; thread exit via FlsAlloc dtor |

### `src/prim/wasi/prim.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_prim_mem_init` | `prim/wasm.rs::prim_mem_init` | same | wasm32-unknown-unknown, not WASI |
| `_mi_prim_free` | `prim/wasm.rs::prim_free` | same | no-op |
| `mi_prim_mem_grow` | `prim/wasm.rs::prim_alloc` | merged | memory_grow inline in alloc; no sbrk |
| `_mi_prim_alloc` | `prim/wasm.rs::prim_alloc` | same |  |
| `_mi_prim_commit` | `prim/wasm.rs::prim_commit` | same |  |
| `_mi_prim_decommit` | `prim/wasm.rs::prim_decommit` | same |  |
| `_mi_prim_reset` | `prim/wasm.rs::prim_reset` | same |  |
| `_mi_prim_reuse` | — | not-ported | no-op upstream |
| `_mi_prim_protect` | `prim/wasm.rs::prim_protect` | same |  |
| `_mi_prim_alloc_huge_os_pages` | — | not-ported | no huge OS pages |
| `_mi_prim_numa_node` | — | not-ported | no NUMA |
| `_mi_prim_numa_node_count` | `prim/wasm.rs::prim_numa_node_count` | same |  |
| `mi_prim_clock_now_lowres` | — | not-ported | no host clock |
| `_mi_prim_clock_now` | `prim/wasm.rs::prim_clock_now` | same | monotonic counter, no host clock |
| `_mi_prim_process_info` | `prim/mod.rs::prim_process_info` | merged | dispatcher is a no-op off unix/windows |
| `_mi_prim_out_stderr` | `prim/mod.rs::prim_out_stderr` | merged | std::io::stderr fallback |
| `_mi_prim_getenv` | — | not-ported | no raw getenv on wasm; wasip1 uses std::env in options.rs::env::lookup |
| `_mi_prim_random_buf` | `random.rs::prim_random_buf` | same | wasm variant returns false: key always weak |
| `_mi_prim_thread_init_auto_done` | — | not-ported | single-threaded wasm; no-op upstream |
| `_mi_prim_thread_done_auto_done` | — | not-ported | single-threaded wasm; no-op upstream |
| `_mi_prim_thread_associate_default_heap` | — | not-ported | single-threaded wasm; no-op upstream |

### `src/arena/bitmap-chunk.c`, `bitmap-chunk.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_bfield_t` | `bitmap.rs::Bfield` | same |  |
| `mi_bfield_ctz`, `mi_bfield_clz` | `trailing_zeros`, `leading_ones` of `rust-core` | rust-core |  |
| `mi_bfield_popcount` | `bitmap.rs::bfield_popcount` | same |  |
| `mi_bfield_clear_least_bit` | `bitmap.rs::bfield_clear_least_bit` | same |  |
| `mi_bfield_find_least_bit` | `bitmap.rs::bfield_find_least_bit` | same | returns `Option` |
| `mi_bfield_find_highest_bit` | `bitmap.rs::bfield_find_highest_bit` | same | returns `Option` |
| `mi_bfield_foreach_bit` | `bitmap.rs::bfield_foreach_bit` | same |  |
| `mi_bfield_zero`, `mi_bfield_one`, `mi_bfield_all_set` | — | merged | literals |
| `mi_bfield_mask` | `bitmap.rs::bfield_mask` | same | zero for a whole-field shift |
| `mi_bfield_iterate`, `mi_bfield_iterate_end` | `bitmap.rs::BfieldCycle` | kept | macro pair; an iterator |
| `mi_bfield_cycle_iterate`, `mi_bfield_cycle_iterate_end` | `bitmap.rs::bfield_cycle_iterate` | same | `tseq % cycle` without a division (`cycle_start`) |
| `mi_bfield_atomic_set` | `bitmap.rs::bfield_atomic_set` | same | `SeqCst` |
| `mi_bfield_atomic_clear` | `bitmap.rs::bfield_atomic_clear` | same | returns (transitioned, all clear) |
| `mi_bfield_atomic_clear_once_set` | `bitmap.rs::bfield_atomic_clear_once_set` | same | takes a yield hook; no busy-wait statistic |
| `mi_bfield_atomic_set_mask` | `bitmap.rs::bfield_atomic_set_mask` | same | `SeqCst`; returns (transitioned, already set) |
| `mi_bfield_atomic_clear_mask` | `bitmap.rs::bfield_atomic_clear_mask` | same |  |
| `mi_bfield_atomic_setX` | `bitmap.rs::bfield_atomic_set_x` | same | `SeqCst` |
| `mi_bfield_atomic_try_clear_mask_optimistic` | `bitmap.rs::bfield_atomic_try_clear_mask_optimistic` | same | returns (cleared, previous) |
| `mi_bfield_atomic_try_clear_optimistic` | — | not-ported | no caller upstream |
| `mi_bfield_atomic_try_clear8_optimistic` | `bitmap.rs::bfield_atomic_try_clear8_optimistic` | same |  |
| `mi_bfield_atomic_try_clear_mask` | `bitmap.rs::bfield_atomic_try_clear_mask` | same |  |
| `mi_bfield_atomic_try_clearX` | `bitmap.rs::bfield_atomic_try_clear_x` | same |  |
| `mi_bfield_atomic_is_set`, `_is_clear`, `_is_xset`, `_is_set_mask`, `_is_clear_mask`, `_is_xset_mask` | `bitmap.rs::bfield_atomic_is_xset_mask` | merged |  |
| `mi_bfield_atomic_popcount_mask` | `bitmap.rs::bfield_atomic_popcount_mask` | same |  |
| `mi_bchunk_t` | `bitmap.rs::Bchunk` | same | The default field count preserves upstream layout. Kani instantiates smaller chunks for the bounded search and summary proofs. |
| `mi_bchunkmap_t` | `bitmap.rs::Bchunkmap` | same | alias of `Bchunk` |
| `mi_bchunk_set` | `bitmap.rs::Bchunk::set` | same | `already_set` is `!result` |
| `mi_bchunk_setNX` | `bitmap.rs::Bchunk::set_nx` | same |  |
| `mi_bchunk_xsetNC` | `bitmap.rs::Bchunk::xset_nc` | same |  |
| `mi_bchunk_setN` | `bitmap.rs::Bchunk::set_n` | same |  |
| `mi_bchunk_clear` | `bitmap.rs::Bchunk::clear` | same |  |
| `mi_bchunk_clearN` | `bitmap.rs::Bchunk::clear_n` | same |  |
| `mi_bchunk_popcountNC` | `bitmap.rs::Bchunk::popcount_nc` | same |  |
| `mi_bchunk_popcountN` | `bitmap.rs::Bchunk::popcount_n` | same |  |
| `mi_bchunk_is_xsetNC` | `bitmap.rs::Bchunk::is_xset_nc` | same |  |
| `mi_bchunk_is_xsetN` | `bitmap.rs::Bchunk::is_xset_n` | same |  |
| `mi_bchunk_try_clearNX` | `bitmap.rs::Bchunk::try_clear_nx` | same |  |
| `mi_bchunk_try_clearNC` | `bitmap.rs::Bchunk::try_clear_nc` | same |  |
| `mi_bchunk_try_clearN` | `bitmap.rs::Bchunk::try_clear_n` | same |  |
| `mi_bchunk_try_find_and_clear_at` | `bitmap.rs::Bchunk::try_find_and_clear_at` | same |  |
| `mi_bchunk_try_find_and_clear` | `bitmap.rs::Bchunk::try_find_and_clear` | same | scalar scan only |
| `mi_bchunk_try_find_and_clear_1`, `_8` | — | merged | closures passed to `Bbitmap::try_find_and_clear_generic` |
| `mi_bchunk_try_find_and_clear8_at` | `bitmap.rs::Bchunk::try_find_and_clear8_at` | same |  |
| `mi_bchunk_try_find_and_clear8` | `bitmap.rs::Bchunk::try_find_and_clear8` | same | scalar scan only |
| `mi_bchunk_try_find_and_clearNX` | `bitmap.rs::Bchunk::try_find_and_clear_nx` | same |  |
| `mi_bchunk_try_find_and_clearNC` | `bitmap.rs::Bchunk::try_find_and_clear_nc` | same |  |
| `mi_bchunk_clear_once_set` | `bitmap.rs::Bchunk::clear_once_set` | same | takes a yield hook |
| `mi_bchunk_all_are_clear_relaxed` | `bitmap.rs::Bchunk::all_are_clear_relaxed` | same |  |
| `mi_bchunk_all_are_set_relaxed` | `bitmap.rs::Bchunk::all_are_set_relaxed` | same |  |
| `mi_bchunk_bsr` | `bitmap.rs::Bchunk::bsr` | same |  |
| `mi_bchunk_bsr_inv` | `bitmap.rs::Bchunk::bsr_inv` | same |  |
| `mi_bchunk_popcount` | `bitmap.rs::Bchunk::popcount` | same |  |
| `mi_bchunks_unsafe_setN` | `bitmap.rs::bchunks_unsafe_set_n` | same | safe Rust; "unsafe" is upstream's "not atomic" |
| `mi_mm256_*` and the AVX2/NEON branches | — | not-ported | SIMD deferred (`docs/v3-migration.md`) |

### `src/arena/bitmap.c`, `bitmap.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_xset_t`, `MI_BIT_SET`, `MI_BIT_CLEAR` | `bool` | merged |  |
| `mi_bchunkmap_is_set_relaxed` | `bitmap.rs::bchunkmap_is_set_relaxed` | same |  |
| `mi_bchunkmap_is_set_seq_cst` | `bitmap.rs::bchunkmap_is_set_seq_cst` | same |  |
| `mi_bchunk_all_are_clear_seq_cst` | `bitmap.rs::Bchunk::all_are_clear_seq_cst` | same |  |
| `mi_bchunkmap_set` | `bitmap.rs::bchunkmap_set` | same | free function: `Bchunkmap` is an alias |
| `mi_bchunkmap_try_clear` | `bitmap.rs::bchunkmap_try_clear` | same | `SeqCst` chunkmap clear |
| `mi_bitmap_t` | `bitmap.rs::Bitmap` | same | unsized; `Bitmap<[Bchunk; N]>` to build one |
| `mi_bitmap_chunk_count`, `mi_bitmap_max_bits` | `bitmap.rs::Bitmap::chunk_count`, `max_bits` | same |  |
| `mi_bitmap_chunkmap_set`, `mi_bitmap_chunkmap_try_clear` | `bitmap.rs::Bitmap::chunkmap_set`, `chunkmap_try_clear` | same |  |
| `mi_bitmap_size` | `bitmap.rs::Bitmap::size` | same | returns (size, chunk count) |
| `mi_bitmap_init` | `bitmap.rs::Bitmap::init` | same | caps the chunk count at the chunks it has |
| `mi_bitmap_ensure_init` | `bitmap.rs::Bitmap::ensure_init` | same |  |
| `mi_bitmap_unsafe_setN` | `bitmap.rs::Bitmap::unsafe_set_n` | same |  |
| `mi_bitmap_setN`, `mi_bitmap_clearN`, `mi_bitmap_popcountN` | `bitmap.rs::Bitmap::set_n`, `clear_n`, `popcount_n` | same |  |
| `mi_bitmap_set`, `mi_bitmap_clear` | `bitmap.rs::Bitmap::set`, `clear` | same |  |
| `mi_bitmap_is_xsetN`, `_is_setN`, `_is_clearN`, `_is_set`, `_is_clear`, `_is_all_clear` | `bitmap.rs::Bitmap::is_xset_n`, `is_set_n`, `is_clear_n`, `is_set`, `is_clear`, `is_all_clear` | same |  |
| `mi_bitmap_visit_fun_t`, `mi_bitmap_find` | `bitmap.rs::Bitmap::find` | same | takes a closure |
| `mi_claim_fun_t`, `mi_bitmap_try_find_and_claim_visit`, `mi_bitmap_try_find_and_claim` | `bitmap.rs::Bitmap::try_find_and_claim` | merged | takes a closure |
| `mi_bitmap_clear_once_set` | `bitmap.rs::Bitmap::clear_once_set` | same | a yield hook in place of `subproc` |
| `mi_bitmap_bsr` | `bitmap.rs::Bitmap::bsr` | same |  |
| `mi_bitmap_popcount` | `bitmap.rs::Bitmap::popcount` | same |  |
| `mi_forall_set_fun_t`, `_mi_bitmap_forall_set` | `bitmap.rs::Bitmap::forall_set` | same | a closure in place of the arena and function pointer |
| `_mi_bitmap_forall_setc_ranges` | `bitmap.rs::Bitmap::forall_setc_ranges` | same | as `forall_set` |
| `_mi_bitmap_forall_setc_rangesn` | `bitmap.rs::Bitmap::forall_setc_rangesn` | same | as `forall_set` |
| `mi_chunkbin_t`, `MI_CBIN_*` | `bitmap.rs::ChunkBin`, `CBIN_COUNT` | same |  |
| `mi_chunkbin_inc` | `bitmap.rs::ChunkBin::inc` | same |  |
| `mi_chunkbin_dec` | — | not-ported | no caller upstream |
| `mi_chunkbin_of` | `bitmap.rs::chunkbin_of` | same | `MI_ENABLE_LARGE_PAGES` off |
| `mi_bbitmap_t` | `bitmap.rs::Bbitmap` | same | no `subproc` field |
| `mi_bbitmap_chunk_count`, `mi_bbitmap_max_bits` | `bitmap.rs::Bbitmap::chunk_count`, `max_bits` | same |  |
| `mi_bbitmap_size` | `bitmap.rs::Bbitmap::size` | same |  |
| `mi_bbitmap_init` | `bitmap.rs::Bbitmap::init` | same | no `subproc` |
| `mi_bbitmap_unsafe_setN` | `bitmap.rs::Bbitmap::unsafe_set_n` | same |  |
| `mi_bbitmap_bsr_inv` | `bitmap.rs::Bbitmap::bsr_inv` | same |  |
| `mi_bbitmap_set_chunk_bin` | `bitmap.rs::Bbitmap::set_chunk_bin` | same | no chunk-bin statistics |
| `mi_bbitmap_debug_get_bin` | `bitmap.rs::Bbitmap::debug_get_bin` | same | method, not over the bin maps |
| `mi_bbitmap_chunkmap_set_max` | `bitmap.rs::Bbitmap::chunkmap_set_max` | same |  |
| `mi_bbitmap_chunkmap_set`, `mi_bbitmap_chunkmap_try_clear` | `bitmap.rs::Bbitmap::chunkmap_set`, `chunkmap_try_clear` | same |  |
| `mi_bbitmap_setN` | `bitmap.rs::Bbitmap::set_n` | same |  |
| `mi_bbitmap_try_clearNC` | `bitmap.rs::Bbitmap::try_clear_nc` | same |  |
| `mi_bbitmap_is_xsetN`, `_is_setN`, `_is_clearN` | `bitmap.rs::Bbitmap::is_xset_n`, `is_set_n`, `is_clear_n` | same |  |
| `mi_bchunk_try_find_and_clear_fun_t`, `mi_bbitmap_try_find_and_clear_generic` | `bitmap.rs::Bbitmap::try_find_and_clear_generic` | same | takes a closure |
| `mi_bbitmap_try_find_and_clear`, `_clear8`, `_clearNX`, `_clearNC` | `bitmap.rs::Bbitmap::try_find_and_clear`, `try_find_and_clear8`, `try_find_and_clear_nx`, `try_find_and_clear_nc` | same |  |
| `mi_bbitmap_try_find_and_clearX` | — | not-ported | commented out upstream |
| `mi_bbitmap_try_clearN_` | `bitmap.rs::Bbitmap::try_clear_n_across` | kept | dropping C's trailing underscore collides; spans chunks |
| `mi_bbitmap_try_find_and_clearN_` | `bitmap.rs::Bbitmap::try_find_and_clear_n_across` | kept | as `try_clear_n_across` |
| `mi_bbitmap_try_find_and_clearN` | `bitmap.rs::Bbitmap::try_find_and_clear_n` | same |  |

### `src/heap/page-map.c`, `include/mimalloc/heap/page-map.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_page_submap_t` | `page_map.rs::Submap` | same | unsigned pointers (no PAC) |
| `mi_page_map_t` | `page_map.rs::PageMap` | same | unsized over its top level; no `reserved_size`, `memid` or `lock` |
| `mi_page_map`, `mi_page_map_initialized`, `mi_page_map_untagged` | `page_map.rs::page_map` | merged | a static, not sealed process data |
| `mi_page_map_committed`, `mi_page_map_store_committed`, `mi_page_map_count_of_size`, `mi_page_map_size_of_count`, `mi_page_map_commit_entries`, `mi_page_map_ensure_committed`, `mi_page_map_vmem` | — | not-ported | the top level is `.bss`, committed by the OS on first touch |
| `_mi_page_map_init`, `mi_page_map_init_once` | — | not-ported | a static map needs no initialisation; no `sub0` (see `checked_ptr_page`) |
| `mi_page_map_use_memtag`, `mi_page_map_submap_memid` | — | not-ported | MTE dropped; the process map never frees a sub map |
| `mi_page_map_index` | `page_map.rs::page_map_index` | same | returns (index, sub index) |
| `mi_page_map_at` | `page_map.rs::TopLevel::submap_at` | same | `Option<SubmapRef>`, a sub map pointer bound to the borrow of its map |
| `mi_submap_at` | `page_map.rs::PageMap::checked_ptr_page` | merged |  |
| `mi_page_map_set_at` | `page_map.rs::TopLevel::alloc_submap_at` | merged | the one publication |
| `mi_unchecked_ptr_page`, `mi_checked_ptr_page` | `page_map.rs::PageMap::checked_ptr_page` | merged | null sub map test in place of `sub0`; the bounds check folds away on 32-bit |
| `mi_page_map_alloc_submap`, `_mi_os_alloc_with_guards` | `page_map.rs::alloc_submap` | merged | `os_alloc_aligned`; a guard page on each side under `secure` (`_mi_os_free_with_guards`: the process map frees none) |
| `mi_page_map_alloc_submap_at` | `page_map.rs::TopLevel::alloc_submap_at` | same | compare-exchange in place of the lock |
| `mi_page_map_ensure_submap_at` | `page_map.rs::TopLevel::ensure_submap_at` | same | returns `Option` |
| `mi_page_map_set_range_prim` | `page_map.rs::TopLevel::set_range_prim` | same | clearing skips absent sub maps |
| `mi_page_map_set_range` | `page_map.rs::TopLevel::set_range` | same |  |
| `mi_page_map_get_idx` | `page_map.rs::page_map_get_idx` | same | takes the page area, returns (first slice, count) |
| `_mi_page_map_register` | `page_map.rs::page_map_register`, `PageMap::register` | same | takes (page, area, size); `Result` |
| `_mi_page_map_unregister` | `page_map.rs::page_map_unregister`, `PageMap::unregister` | same | takes (area, size) |
| `_mi_page_map_unregister_range` | `page_map.rs::page_map_unregister_range`, `PageMap::unregister_range` | same |  |
| `_mi_page_map_unsafe_destroy` | `page_map.rs::page_map_unsafe_destroy`, `PageMap::unsafe_destroy` | same | safe; unpublishes the sub maps, does not free them |
| `_mi_safe_ptr_page` | `page_map.rs::safe_ptr_page` | same | `Option<NonNull<Page>>` |
| `mi_is_in_heap_region` | `page_map.rs::is_in_heap_region` | same |  |
| `mi_page_meta_load`, `mi_ptr_page_is_null` | — | merged | no memory tags; the aligned lookup is null only in the first slice |
| `mi_page_meta_aligned_index` | `page_map.rs::page_meta_aligned_index` | same |  |
| `mi_aligned_ptr_page0` | `page_map.rs::aligned_ptr_page0` | same | `MI_PAGE_META_ALIGNED_OFFSET` is 0 |
| `mi_aligned_ptr_page` | `page_map.rs::aligned_ptr_page` | same | `unsafe fn`; debug builds check it against the page map |
| `mi_ptr_page` | `page_map.rs::ptr_page` | same | `unsafe fn` |
| `MI_MAX_VABITS`, `MI_ARENA_SLICE_SHIFT`, `MI_PAGE_MAP_SUB_SHIFT`, `MI_PAGE_MAP_SHIFT`, `MI_LARGE_PAGE_SIZE` | `page_map.rs::MAX_VABITS`, `geometry.rs::ARENA_SLICE_SHIFT`, `page_map.rs::PAGE_MAP_SUB_SHIFT`, `PAGE_MAP_SHIFT`, `geometry.rs::LARGE_PAGE_SIZE` | same | `PAGE_MAP_SUB_SHIFT` reduced on wasm and a fixed region; 8 KiB slices on a fixed region |
| `MI_PAGE_META_ALIGNED_COUNT`, `MI_PAGE_META_ALIGNMENT`, `MI_PAGE_META_IDX_MUL` | `page_map.rs::PAGE_META_ALIGNED_COUNT`, `PAGE_META_ALIGNMENT`, `PAGE_META_IDX_MUL` | same |  |
| `MI_FREE_IS_CHECKED`, `MI_FREE_USE_PAGEMAP`, `MI_PAGE_META_IS_ALIGNED` | `page_map.rs::FREE_IS_CHECKED`, `FREE_USE_PAGEMAP`, `PAGE_META_IS_ALIGNED` | same | `secure`; wasm and a fixed region; neither |
| `MI_PAGE_META_IS_SEPARATED` | `page_map.rs::PAGE_META_IS_SEPARATED`; `arena.rs::ARENA_PAGES_META` (with `!MI_PAGE_META_IS_ALIGNED`) | kept | off on wasm and a fixed region without `secure` (upstream: on) |
| `mi_option_max_vabits`, `mi_option_pagemap_commit` | — | not-ported | the map covers `MAX_VABITS`, fixed at build time |

### `src/arena/arena-alloc.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_arena_commit` | `arena.rs::Arena::commit` | same | over a `Span`; returns `Result<is_zero>` |
| `mi_memid_create_arena` | `arena.rs::memid_create_arena` | same | `None` when an index does not fit `u32` |
| `mi_arena_align_extra_slices` | `arena.rs::arena_align_extra_slices` | same |  |
| `mi_arena_try_claim` | `arena.rs::Arena::try_claim` | same | returns the held `Run` |
| `mi_arena_try_alloc_at` | `arena.rs::Arena::try_alloc_at` | same | returns a `Claim` |
| `mi_arena_try_alloc_visit` | — | merged | closure of `arenas_try_find_free` |
| `mi_arenas_try_find_free` | `arena.rs::arenas_try_find_free` | same |  |
| `_mi_arenas_try_alloc` | `arena.rs::arenas_try_alloc` | same | takes the `Subproc` |
| `_mi_arena_os_alloc_aligned` | `arena.rs::arena_os_alloc_aligned` | same |  |
| `_mi_arenas_alloc_aligned`, `_mi_arenas_alloc` | `arena.rs::arenas_alloc_aligned`, `arenas_alloc` | same | take the `Subproc`, not a heap |
| `_mi_arenas_free` | `arena.rs::Claim::release`, `arenas_free` | kept | consumes the `Claim`; `arenas_free` takes raw parts |
| `_mi_arenas_collect` | `arena.rs::arenas_collect` | same | takes the `Subproc` and `tseq`, not a `tld` |
| `mi_arena_purge_delay` | `arena.rs::arena_purge_delay` | same | -1 where purging is no OS call (`!OS_PAGES`) |
| `mi_arena_purge` | `arena.rs::Arena::purge` | same |  |
| `mi_arena_schedule_purge` | `arena.rs::Arena::schedule_purge` | same |  |
| `mi_arena_try_purge_range`, `mi_arena_try_purge_visitor` | `arena.rs::Arena::try_purge_range` | merged | the visitor is a closure of `try_purge` |
| `mi_arena_try_purge` | `arena.rs::Arena::try_purge` | same |  |
| `mi_arenas_try_purge` | `arena.rs::arenas_try_purge`, `arenas_try_purge_at` | same | `_at` takes the time, for tests |
| `mi_arenas_purge` | `arena.rs::arenas_purge` | same | takes the `Subproc` |

### `src/arena/arena.c`, `arena.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_arena_t` | `arena.rs::Arena` | same | no `pages_abandoned`, `abandoned_visit_lock`, `commit_fun` |
| `mi_subproc_t` | `arena.rs::Subproc` | kept | arena table, reserve lock, purge expiry, purge guard, statistics, `subproc_seq` (`seq`), list links, `heap_main`, `heaps_lock`, `heaps`; no `heap_count`, `memid`, `theap_meta`, `theap_detached`, `abandoned_count` (per heap) |
| `_mi_subproc_main` | `arena.rs::subproc_main` | same |  |
| `MI_ARENA_SLICE_SHIFT` and the slice constants | `geometry.rs::GEOMETRY`, `ARENA_SLICE_*`; `arena.rs::ARENA_*_SIZE` | kept | a `Geometry` per target: small arenas on wasm and a fixed region, 8 KiB slices on a fixed region |
| `mi_arena_id_t`, `_mi_arena_id_none`, `mi_arena_id_from_arena`, `_mi_arena_from_id` | `arena.rs::ArenaId`, `ARENA_ID_NONE`, `arena_id_from_arena`, `arena_from_id` | kept | the id is the address, looked up in the table (upstream's secure mode); `ArenaId::to_ptr`/`from_ptr` for the C ABI's pointer |
| `mi_arena_from_index`, `mi_arenas_get_count` | `arena.rs::Subproc::arena_from_index`, `arenas_get_count` | same |  |
| `mi_arena_start`, `mi_arena_size`, `mi_arena_info_slices`, `mi_arena_used_slices` | `arena.rs::Arena::start`, `size`, `info_slices`, `used_slices` | same |  |
| `mi_arena_info_slices_needed`, `mi_arena_info_offset` | `arena.rs::Geometry::info_slices`, `Geometry::info_offset`, `MetaLayout` | kept |  |
| `mi_arena_page_meta_at_slice` | `arena.rs::Arena::page_meta_at_slice` | same | null without `pages_meta`; a trailing partial chunk (small geometries) maps slice to slot directly |
| `mi_arena_page_meta_aligned_array_slices` | `arena.rs::page_meta_aligned_array_slices` | same | no guard slices around it: `secure` builds have no aligned arrays (`mi_arena_page_meta_aligned_slice_count` is the same) |
| `mi_arena_page_meta_ensure_committed` | `arena.rs::Arena::ensure_page_meta_committed` | same | takes a slice index |
| `mi_arena_min_alignment`, `mi_arena_min_size`, `mi_arena_max_fixed_object_size`, `mi_arena_max_object_size` | `arena.rs::arena_min_alignment`, `arena_min_size`, `arena_max_fixed_object_size`, `arena_max_object_size` | same | the v3-only options are their defaults |
| `_mi_slice_count_of_size`, `_mi_size_of_slices` | `arena.rs::slice_count_of_size`, `size_of_slices` | same |  |
| `mi_arena_is_suitable`, `mi_arena_is_suitable_ex`, `_mi_arena_memid_is_suitable` | `arena.rs::arena_is_suitable`, `arena_is_suitable_ex`, `arena_memid_is_suitable` | same | NUMA ignored |
| `mi_arena_start_idx`, `mi_forall_arenas`, `mi_forall_suitable_arenas` | `arena.rs::arena_start_idx`, `forall_suitable_arenas` | merged | a closure returning `Option`; NUMA ignored |
| `_mi_arena_reserve` | `arena.rs::arena_reserve` | same |  |
| `_mi_arena_reserve`'s `small_arena_reserve` | `arena.rs::SMALL_ARENA_RESERVE` | kept | a named constant: `prim::fixed` sizes a region by it |
| `mi_arena_strictly_contains`, `mi_arena_contains`, `mi_arena_area` | `arena.rs::Arena::strictly_contains`, `arena_contains`, `arena_area` | same |  |
| `mi_arenas_unsafe_destroy`, `_mi_arenas_unsafe_destroy_all` | `arena.rs::arenas_unsafe_destroy_all` | merged | `unsafe fn` |
| `mi_arenas_add` | `arena.rs::arenas_add` | same |  |
| `mi_manage_os_memory_ex2` | `arena.rs::manage_os_memory_ex2`, `arena_initialize`, `arena_meta_init` | kept | no sub-arenas, no `commit_fun` |
| `mi_manage_os_memory_ex`, `mi_manage_os_memory` | `arena.rs::manage_os_memory_ex`, `manage_os_memory` | same | `unsafe fn`s; refuse memory that meets an arena |
| `mi_reserve_os_memory_ex2`, `mi_reserve_os_memory_ex`, `mi_reserve_os_memory` | `arena.rs::reserve_os_memory_ex2`, `reserve_os_memory_ex`, `reserve_os_memory` | same | `Err(errno)`; `mimalloc.rs` has the forms of the calling thread's subprocess, as for every arena entry point (`reserve_huge_os_pages_*`, `arena_area`, `arena_contains`, `arenas_purge`, `debug_show_arenas`) |
| `mi_reserve_huge_os_pages_at_ex`, `mi_reserve_huge_os_pages_at`, `mi_reserve_huge_os_pages_interleave`, `mi_reserve_huge_os_pages` | `arena.rs::reserve_huge_os_pages_at_ex`, `reserve_huge_os_pages_at`, `reserve_huge_os_pages_interleave`, `reserve_huge_os_pages` | kept | take the `Subproc`; ordinary memory committed up front (huge OS pages deferred), the timeout unused |
| `mi_debug_show_arenas`, `mi_debug_show_arenas_ex`, `mi_debug_show_chunks`, `mi_debug_show_page_bfield`, `mi_arenas_print` | `arena.rs::debug_show_arenas`, `debug_show_slices`, `SliceShow` | merged | take the `Subproc`; atomics only: no page kinds or commit colours |
| `mi_manage_memory`, `mi_arena_unload`, `mi_arena_reload`, `mi_arena_visit_suitable`, `mi_arena_page_register`, `mi_arenas_contain_ex` | — | not-ported | `mi_manage_memory` deferred, unload/reload dropped (`docs/v3-migration.md`); no sub-arenas |

### `src/util/memid.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_memkind_t`, `mi_memid_t` | `memid.rs::MemKind`, `MemId` | kept | the kind carries its payload (enum); `guard_end` and no `guard_front` (no meta theaps) |
| `_mi_memid_create`, `_mi_memid_none`, `_mi_memid_create_os`, `_mi_memid_create_static` | `memid.rs::MemId::create`, `none`, `create_os`, `create_static` | same |  |
| `_mi_memid_create_malloc` | — | not-ported | no `MI_MEM_MALLOC` source yet |
| `_mi_memid_size` | `memid.rs::MemId::size` | same |  |
| `mi_memid_is_os`, `mi_memid_needs_no_free` | `memid.rs::MemId::is_os`, `needs_no_free` | same |  |

### `mi_page_t`, `include/mimalloc/alloc/page.h`, `src/alloc/page.c` (free lists)

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_page_t` | `page.rs::Page` | kept | owner fields are `Cell`s; `memid` split: its kind in the second line, its flags in the first; no `heap`, `capacity_size`, `block_recip`; `keys` only under `secure`; `xused` and `xlast_used`, `xlast_alloc` are four `u16`s (`used`, `alloc_count`, `last_used`, `last_alloc`); `memid.is_huge` and `free_is_zero` are bits of the memid flags byte |
| `mi_block_t` | `page.rs::Block` | same | a pointer slot (keeps provenance) |
| `mi_page_codec_t`, `mi_ptr_encode`, `mi_ptr_decode`, `mi_ptr_mac`, `mi_ptr_ofs_key`, `mi_ptr_tweak`, `mi_xorshift_half` | `page.rs::Codec` | merged | `MI_ENCODE_FREELIST` 2 under `secure` |
| `mi_keyed_mac`, `mi_mul_xor64` | `page.rs::keyed_mac` | merged |  |
| `mi_block_next`, `mi_block_set_next`, `mi_block_decode`, `mi_block_encode` | `page.rs::Page::block_next`, `block_set_next` | merged |  |
| `mi_page_malloc_zero` (pop), `_mi_page_malloc_corrupted` | `page.rs::Page::pop_free`; `alloc.rs::finish_block` | merged |  |
| `mi_free_block_local` (push) | `page.rs::Page::push_local_free` | kept | the push; `free.rs::free_block_local` the rest |
| `mi_check_is_double_free` | — | not-ported | upstream runs it only without `MI_PADDING`; `secure` pads, and a free refuses the head of `local_free` |
| `mi_padding_t`, `mi_page_decode_padding`, `mi_page_check_padding`, `mi_check_padding`, `mi_ptr_encode_canary`, `mi_ptr_encode_canary_freed` | `page.rs::Page::setup_padding`, `decode_padding`, `check_padding_on_free`, `encode_canary`, `CANARY_FREED`, `padding_error` | merged | `secure`; a free marks the canary freed, so a second free is `EAGAIN` and dropped |
| `_mi_padding_shrink` | `page.rs::Page::padding_shrink` | same |  |
| `mi_block_free_clear` | `free.rs::block_free_clear` | same | `MI_SECURE>=3`: up to `MI_ZERO_ON_FREE_MAX` bytes |
| `mi_page_is_zero_on_free`, `mi_page_reuse_is_delayed`, `mi_page_local_free_to_free`, `mi_page_local_free_to_free_now`, `mi_page_local_free_hold_back` | `page.rs::Page::is_zero_on_free`, `reuse_is_delayed`, `local_free_to_free`, `local_free_to_free_now`, `local_free_hold_back` | same | `MI_SECURE_REUSE_DELAY`, `MI_SECURE_HOLD_BACK` under `secure` |
| `_mi_page_check_free_lists` | `page.rs::Page::check_free_lists` | same | `secure`; on page free |
| `_mi_page_free_collect`, `mi_page_local_free_to_free_now` | `page.rs::Page::free_collect`, `local_free_collect` | same |  |
| `mi_page_thread_free_collect`, `mi_page_thread_collect_to_local`, `_mi_page_free_collect_partly` | `page.rs::Page::thread_free_collect`, `thread_collect_to_local`, `free_collect_partly` | same | a count above `used` or a link outside the page aborts (`EFAULT`) |
| `mi_thread_free_t`, `mi_tf_block`, `mi_tf_is_owned`, `mi_tf_create`, `mi_tf_set_owned` | `page.rs::TF_OWNED`, `tf_block_addr` | merged | the word is a block address or'ed with the owned bit |
| `mi_page_thread_free`, `mi_page_is_owned`, `mi_page_claim_ownership` | `page.rs::Page::thread_free`, `is_owned`, `claim_ownership` | same |  |
| the push of `mi_free_block_mt` | `page.rs::Page::push_thread_free` | kept | `true` when the push took the page over |
| the unown CAS of `_mi_abandoned_page_unown`, `mi_abandoned_page_unown_from_free` | `page.rs::Page::try_unown_empty`, `try_unown_at` | kept |  |
| `mi_page_xthread_id`, `mi_page_thread_id`, `mi_page_is_abandoned`, `mi_page_is_abandoned_mapped`, `mi_page_set_abandoned_mapped`, `mi_page_clear_abandoned_mapped`, `MI_THREADID_ABANDONED`, `MI_THREADID_ABANDONED_MAPPED`, `MI_PAGE_FLAG_MASK` | `page.rs::Page::thread_id`, `is_abandoned`, `is_abandoned_mapped`, `set_abandoned_mapped`, `clear_abandoned_mapped`, `THREAD_ID_ABANDONED`, `THREAD_ID_ABANDONED_MAPPED`, `PAGE_FLAG_MASK` | same |  |
| `mi_page_set_theap` (the thread id part) | `page.rs::Page::set_owner_thread` | kept | a CAS loop that keeps the flags |
| `mi_page_is_used_at_frac` | `page.rs::Page::is_used_at_frac` | same |  |
| `mi_page_free_quick_collect` | `page.rs::Page::free_quick_collect` | same |  |
| `mi_page_alloc_count`, `mi_page_last_used`, `mi_page_last_alloc`, `mi_page_reset_alloc_count` | `page.rs::Page::alloc_count`, `last_used`, `last_alloc`, `set_last_alloc`, `reset_alloc_count` | same | counted with `page.rs::COUNT_ALLOCS` only |
| `mi_block_t` as a tag (`mi_atomic_load_relaxed(&block->next)`) | `page.rs::Block::word`, `set_word` | kept | `guarded` |
| `_mi_page_extend_free`, `mi_page_free_list_extend`, `mi_page_free_list_extend_secure`, `MI_MIN_EXTEND` | `page.rs::Page::extend_free`, `free_list_extend`, `free_list_extend_secure`, `min_extend` | same | no commit on demand; the random source is a closure over the theap's |
| `mi_page_block_size`, `mi_page_start`, `mi_page_used`, `mi_page_all_free`, `mi_page_is_full`, `mi_page_is_mostly_used`, `mi_page_immediate_available`, `mi_page_is_expandable`, `mi_page_is_singleton`, `mi_page_is_huge`, `mi_page_is_small`, `mi_page_is_in_full`, `mi_page_set_in_full`, `mi_page_has_interior_pointers`, `mi_page_set_has_interior_pointers`, `mi_page_theap`, `mi_page_set_theap`, `mi_page_contains_address`, `mi_page_slice_start`, `mi_page_block_at` | `page.rs::Page` methods | same |  |
| `_mi_page_ptr_unalign`, `_mi_page_usable_size`, `mi_page_usable_size_of`, `mi_page_usable_aligned_size_of` | `page.rs::Page::ptr_unalign`, `usable_size_of` | merged | a guarded object's size is up to its guard page |
| `mi_bin`, `_mi_bin`, `_mi_bin_size`, `_mi_block_size_of` | `page.rs::bin`, `bin_size`, `block_size_of` | same | `bin_size` computes `_mi_theap_empty`'s table |
| `mi_natural_alignment_of_size`, `mi_block_size_has_large_cache_offset`, `mi_block_size_is_medium` | `page.rs::natural_alignment_of_size`, `block_size_has_large_cache_offset`, `block_size_is_medium` | same |  |
| `_mi_page_empty` | `page.rs::PAGE_EMPTY`, `page_empty` | same |  |
| `MI_SMALL_*`, `MI_MEDIUM_*`, `MI_LARGE_MAX_OBJ_*`, `MI_BIN_*`, `MI_PAGES_DIRECT`, `MI_PAGE_*_ALIGN2`, `MI_PAGE_*_CACHE_OFFSET_*` | `page.rs` constants | same |  |

### `src/arena/arena-page-alloc.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_arenas_page_alloc` | `arena_page.rs::page_alloc` | same | with `_mi_page_init` |
| `mi_arenas_page_regular_alloc`, `mi_arenas_page_singleton_alloc` | `arena_page.rs::regular_alloc`, `singleton_alloc` | merged | an end guard page on singletons under `secure`; always committed |
| `mi_arenas_page_alloc_fresh`, `mi_arenas_page_init_meta`, `mi_arenas_page_init_memory`, `mi_arenas_page_commit_first_block`, `mi_arenas_page_register`, `mi_page_meta_select` | `arena_page.rs::page_alloc_fresh` | merged |  |
| `mi_arenas_page_alloc_fresh_area`, `mi_arenas_page_alloc_from_slices` | `arena_page.rs::alloc_fresh_area` | merged |  |
| `mi_arenas_page_alloc_from_os`, `mi_page_meta_os_aligned_size` | `arena_page.rs::alloc_from_os`, `page_meta_os_aligned_size` | same |  |
| `mi_arenas_page_link_aligned_meta` | `arena_page.rs::link_aligned_meta` | same |  |
| `mi_page_meta_in_front_block_start`, `mi_page_block_cache_offset`, `mi_page_small_block_cache_offset`, `mi_page_cache_offset_index`, `mi_page_block_can_use_large_cache_offset` | `arena_page.rs::in_front_block_start`, `block_cache_offset`, `small_block_cache_offset`, `cache_offset_index`, `block_can_use_large_cache_offset` | same | blocks of whole OS pages OS-page aligned under `guarded` |
| `_mi_arenas_page_free_prim`, `mi_page_full_size` | `arena_page.rs::page_free_prim`, `PageMemory::release`, `page_area` | same | the end guard page is lifted by `release`; arena slices whose guard the OS keeps are not given back |
| `_mi_page_init` | `arena_page.rs::page_init` | same | keys under `secure` |
| `mi_page_guards_t`, `mi_theap_page_guards` | `arena_page.rs::PageGuards`, `page_guards` | kept | the end guard of a singleton only (none in a pinned exclusive arena): no meta theaps (front guards), no `MI_SECURE>=5` |
| `MI_PAGE_META_OS_IS_SEPARATED` | `arena_page.rs::PAGE_META_OS_IS_SEPARATED` | same |  |
| `mi_page_guard_front_block_start`, `mi_page_has_guards` | — | not-ported | no front guard pages; regular pages have no guards |
| `mi_page_guard_end_offset` | `page.rs::Page::guard_end_offset` | same |  |

### `src/prim/os.c` (secure guard pages)

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_os_secure_guard_page_size` | `os.rs::os_secure_guard_page_size` | same | 0 where pages cannot be protected (wasm, a fixed region) |
| `mi_os_secure_guard_page`, `_mi_os_guard`, `_mi_os_unguard`, `_mi_prim_guard` | `os.rs::os_secure_guard_page` | merged | over a `Range` its caller cuts from the memory it holds; reset then protect when committed, decommit when not |
| `_mi_os_secure_guard_page_set_at`, `_mi_os_secure_guard_page_reset_at` | `os.rs::os_secure_guard_page_set_at`, `os_secure_guard_page_reset_at` | same | take the `Range` (`None`: an error) |
| `_mi_os_secure_guard_page_set_before`, `_mi_os_secure_guard_pages_set_around` | `os.rs::os_secure_guard_pages_around` | kept | the two addresses; the caller cuts and sets each |
| `_mi_os_secure_guard_pages_set_within` | — | not-ported | guards static process data, which the v3 core does not seal |
| `MI_ARENA_GUARD_SLICES` | `arena.rs::ARENA_GUARD_SLICES`, `Geometry::guard_slices` | same | none on a small geometry |

### `src/alloc/page.c`, `src/alloc/alloc-generic.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_page_fresh_alloc`, `_mi_page_fresh` | `pages.rs::page_fresh_alloc`, `page_fresh` | same |  |
| `_mi_page_unfull`, `_mi_page_to_full` | `pages.rs::page_unfull`, `page_to_full` | same | returns the page's memory when abandoning freed it |
| `_mi_theap_page_reclaim`, `mi_page_queue_push_at_end` | `pages.rs::theap_page_reclaim`, `theap.rs::Theap::queue_push_at_end` | same |  |
| `_mi_theap_collect_abandon`, the abandon of `mi_theap_collect_ex` | `pages.rs::theap_abandon_owned_pages`, `page_abandon` | merged |  |
| `mi_page_free_direct`, `_mi_page_free`, `_mi_arenas_page_free_direct` | `pages.rs::page_free` | merged | no QSBR |
| `_mi_page_retire` | `pages.rs::page_retire` | same |  |
| `mi_theap_collect_special_pages`, `_mi_theap_collect_huge_pages`, `mi_page_try_retire`, `_mi_theap_collect_retired` | `pages.rs::collect_special_pages`, `collect_huge_pages`, `collect_retired` | merged |  |
| `mi_theap_collect_ex` | `pages.rs::theap_collect` | kept | the local part: retired and unused pages |
| `mi_page_queue_find_free_ex`, `mi_page_queue_find_free`, `mi_page_queue_lookup_free_first` | `pages.rs::queue_find_free_ex`, `queue_find_free` | merged | `secure`: delayed pages passed over (up to `MI_SECURE_REUSE_DELAY_PAGES`), a page with free blocks sometimes extended (`MI_SECURE_RANDOM_EXTEND`) |
| `mi_huge_page_alloc`, `mi_find_page` | `pages.rs::huge_page_alloc`, `find_page` | same |  |
| `_mi_malloc_generic`, `mi_malloc_generic_fallback`, `mi_malloc_generic_fallback_ex`, `mi_malloc_generic_admin`, `mi_theap_init` | `pages.rs::malloc_generic`, `malloc_generic_fallback`, `generic_admin` | merged | no profiling, deferred free, detached theap |
| `mi_malloc_generic_from_page`, `mi_malloc_generic_check_size` | `pages.rs::malloc_generic_from_page`, `malloc_generic_check_size` | same | no countdown adjust (`MI_SAMPLE=2`) |
| `mi_malloc_generic_sample`, `_mi_malloc_generic_no_sample` | `pages.rs::malloc_generic_sample`, `malloc_generic_no_sample` | same | `guarded` |
| `mi_theap_adjust_sample_countdown` | `pages.rs::theap_adjust_sample_countdown` | same | `guarded` |

### `mi_theap_t`, `src/heap/theap.c`, `src/alloc/page-queue.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_theap_t` | `theap.rs::Theap` | kept | queues, direct table, counters, random, cookie, the guarded sampling fields (`guarded`), statistics (`#[repr(C)]`, in that order); no tld, refcount, profiling; the main theap holds the thread's released heaps (`released`) |
| `mi_theap_should_sample` | `theap.rs::Theap::should_sample` | same | false without `guarded` |
| `mi_heap_t` | `theap.rs::Heap` | kept | cookie, subprocess, exclusive arena, `heap_seq`, NUMA node, theap registry, deferred finish (`finish`); no per-heap TLS slot, QSBR, profiler, debug fill |
| `mi_page_queue_t` | `theap.rs::PageQueue` | same | records its bin |
| `_mi_theap_empty`, `_mi_theap_default`, `_mi_theap_main`, `_mi_prim_thread_id` | `theap.rs::theap_empty`, `theap_default`, `theap_main`, `thread_id` | same | two TLS slots (default, main); the id is the address of the default slot |
| `_mi_theap_default_set`, `mi_theap_get_default`, `mi_theap_set_default` | `theap.rs::theap_get_default`, `theap_set_default`; `mimalloc.rs::theap_get_default`, `theap_set_default` | merged | the new default must be a theap of the calling thread (found in its list) of a heap not deleted |
| `mi_theap_init` (`alloc-generic.c`) | `theap.rs::theap_init_default` | kept | a default theap of a deleted heap goes back to the main theap |
| `mi_handle_cookie`, `mi_heap_cookie`, `mi_theap_cookie`, `mi_heap_handle_is_valid`, `mi_theap_handle_is_valid`, `_mi_heap_invalid`, `_mi_theap_invalid`, `process_key` | `theap.rs::handle_cookie`, `heap_cookie`, `theap_cookie`, `Heap::handle_is_valid`, `Theap::handle_is_valid`, `heap_invalid`, `theap_invalid`, `PROCESS_KEY` | same | the key is drawn on first use (with the process main heap's cookie); a theap's cookie is checked by `pages.rs::generic_admin` |
| — | `theap.rs::heap_from_ptr`, `theap_from_ptr`, `heap_ptr_is_valid`, `theap_ptr_is_valid` | kept | the cookie check of a C handle before it is borrowed |
| `_mi_thread_init`, `_mi_theap_create`, `_mi_theap_alloc`, `_mi_theap_init` | `theap.rs::thread_init`, `theap_new` | merged | the main theap first, then one per heap on demand |
| `_mi_heap_theap`, `mi_heap_theap`, `_mi_heap_theap_peek`, `_mi_heap_theap_get_or_init` | `theap.rs::heap_theap`, `heap_theap_peek`, `heap_theap_init` | merged | a walk of the thread's theaps (`tnext`). Small C heap allocations first try `theap.rs::heap_malloc_zero_cached` |
| `mi_heap_get_theap`, `mi_heap_theap` | `heap.rs::heap_get_theap`; `mimalloc.rs::heap_get_theap` | merged |  |
| `mi_theap_get_heap` | `mimalloc.rs::theap_get_heap` | same |  |
| `mi_theap_collect` | `mimalloc.rs::theap_collect`, `pages.rs::theap_collect` | merged |  |
| `mi_theap_attach_to_heap`, `mi_theap_detach_from_heap` | `theap.rs::Heap::attach`, `detach_locked` | same | attach fails once the heap is deleted |
| `_mi_theap_release`, `mi_theap_free_mem` | `theap.rs::theap_free`, `heap_release_theap`, `TheapMemory::release` | merged | the last theap of a deleted heap finishes the heap (`heap.rs::heap_finish`) |
| `mi_theap_delete` | `theap.rs::theap_delete` | same | takes a pointer: found in the thread's list before it is used |
| `mi_theap_quiescent_abandon` | `theap.rs::theap_quiescent_abandon` | same | no lock: the owner is quiescent (`theap_from_ptr`'s contract) |
| `mi_thread_heap_release`, the unavailable theap | `theap.rs::thread_heap_release`, `Released`, `heap_is_released` | kept | a released heap is recorded by address and `heap_seq` in the main theap (blocks of it), until the thread is done |
| `_mi_heap_detach_theaps`, `_mi_tld_detach_theaps`, `_mi_theap_incref`, `_mi_theap_decref` | `theap.rs::thread_reap_deleted` | kept | no thread detaches another's theap: each frees its theaps of deleted heaps at its next theap creation, every 1000 generic allocations, at release and when done |
| `_mi_thread_done`, `mi_thread_done`, `_mi_prim_thread_init_auto_done`, `_mi_prim_thread_done_auto_done` | `theap.rs::thread_done`, `thread_done_arm`, `done_slot`, `thread_done_cb` | merged | a destructor key in `prim::TlsSlot` |
| `mi_lock_t` | `theap.rs::Lock` | kept | a spin lock that yields |
| `mi_heap_t` page maps (`arena_pages`), abandoned counts, OS abandoned list | `theap.rs::Heap` | kept | the main heap's maps are the arena's own (`Arena::pages_main`) |
| `mi_heap_main` | `theap.rs::heap_main` | same |  |
| `_mi_theap_random_next` | `theap.rs::Theap::random_next` | same |  |
| `mi_theap_get_free_small_page`, `mi_page_queue`, `mi_theap_page_queue_of` | `theap.rs::Theap::free_small_page`, `queue_for_size`, `queue_of` | same |  |
| `mi_theap_queue_first_update`, `mi_page_queue_remove`, `mi_page_queue_push`, `mi_page_queue_enqueue_from_ex`, `mi_page_queue_enqueue_from`, `mi_page_queue_enqueue_from_full`, `mi_page_queue_move_to_front`, `mi_page_queue_move_to_back`, `mi_page_queue_rotate_to` | `theap.rs::Theap::queue_first_update`, `queue_remove`, `queue_push`, `queue_enqueue_from`, `queue_move_to_front`, `queue_move_to_back`, `queue_rotate_to` | merged |  |
| `mi_page_queue_is_huge`, `mi_page_queue_is_full`, `mi_page_queue_is_special`, `mi_page_queue_contains` | `theap.rs::PageQueue::is_huge`, `is_full`, `is_special`, `contains` | same |  |

### `src/alloc/alloc.c`, `alloc-aligned.c`, `free.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_malloc`, `mi_zalloc`, `_mi_theap_malloc_zero`, `mi_theap_malloc_small_zero` | `alloc.rs::malloc`, `zalloc`, `theap_malloc_zero` | merged |  |
| `mi_malloc_aligned`, `mi_zalloc_aligned`, `mi_malloc_aligned_at`, `mi_theap_malloc_zero_aligned_at`, `..._generic`, `..._overalloc`, `mi_malloc_is_naturally_aligned` | `alloc_aligned.rs::malloc_aligned`, `zalloc_aligned`, `malloc_aligned_at`, `theap_malloc_zero_aligned_at`, `malloc_zero_aligned_generic`, `malloc_zero_aligned_overalloc`, `is_naturally_aligned` | same |  |
| `mi_free`, `mi_free_nonnull`, `mi_free_block_local`, `mi_ptr_page_validate` | `free.rs::free`, `free_block_local`, `page_of` | merged |  |
| `mi_free_generic_local`, `mi_page_ptr_block_check` | `free.rs::free_generic_local`, `page_ptr_block_check` | same | out of line only under `guarded` |
| `mi_free_block_mt`, `mi_free_generic_mt` | `free.rs::free_block_mt`, `free_generic_mt` | same | no debug fill |
| `mi_free_try_collect_mt`, `mi_abandoned_page_collect_empty`, `mi_abandoned_page_try_reclaim`, `mi_abandoned_page_unown_from_free` | `free.rs::free_try_collect_mt`, `abandoned_page_collect_empty`, `abandoned_page_try_reclaim`, `abandoned_page_unown_from_free` | same | `page_max_reclaim`, `page_cross_thread_max_reclaim` fixed at their defaults |
| `MI_MAX_RECLAIM_OBJ_SIZE` | `free.rs::MAX_RECLAIM_OBJ_SIZE` | same |  |
| `mi_usable_size`, `mi_good_size` | `free.rs::usable_size`, `alloc.rs::good_size` | same |  |
| `mi_theap_malloc`, `mi_theap_zalloc`, `mi_theap_calloc`, `mi_theap_malloc_small`, `mi_theap_zalloc_small` | `alloc.rs::theap_malloc`, `theap_zalloc`, `theap_calloc`, `theap_malloc_small`, `theap_zalloc_small` | same |  |
| `mi_heap_malloc`, `mi_heap_zalloc`, `mi_heap_calloc`, `mi_heap_mallocn`, `mi_heap_malloc_small`, `mi_heap_zalloc_small`, `_mi_heap_theap` | `alloc.rs::heap_malloc`, `heap_zalloc`, `heap_calloc`, `heap_mallocn`, `heap_malloc_small`, `heap_zalloc_small`, `heap_theap_or_fail` | same | null and `ENOMEM` when the heap has no theap for the thread |
| `mi_calloc`, `mi_mallocn`, `mi_count_size_overflow`, `mi_mul_overflow` | `alloc.rs::calloc`, `mallocn`, `count_size_overflow`, `usize::saturating_mul` | same | calloc saturates the product: `usize::MAX` fails in the generic path (`ENOMEM`) |
| `mi_malloc_small`, `mi_zalloc_small`, `mi_theap_wmalloc_small`, `mi_theap_wzalloc_small`, `mi_wmalloc_small`, `mi_wzalloc_small` | `alloc.rs::malloc_small`, `zalloc_small`, `theap_wmalloc_small`, `theap_wzalloc_small`, `wmalloc_small`, `wzalloc_small` | same |  |
| `mi_umalloc`, `mi_uzalloc`, `mi_ucalloc`, `mi_umalloc_small`, `mi_uzalloc_small`, `mi_theap_umalloc_zero` | `alloc.rs::umalloc`, `uzalloc`, `ucalloc`, `umalloc_small`, `uzalloc_small`, `theap_umalloc_zero` | same | the usable size returned with the block, 0 for null |
| `mi_realloc`, `mi_theap_realloc`, `mi_theap_realloc_zero_ex`, `_mi_theap_realloc_zero` | `alloc.rs::realloc`, `realloc_live`, `theap_realloc`, `theap_realloc_block`, `theap_realloc_none`, `theap_realloc_zero` | split | only `realloc` takes a raw pointer; `realloc_live` and the others take `Option<LiveBlock>` |
| `mi_realloc_is_in_place`, `mi_realloc_shrink_in_place`, `mi_theap_heap_peek` | `alloc.rs::realloc_is_in_place`, `realloc_shrink_in_place`, `theap_is_heap_of` | same |  |
| `mi_reallocn`, `mi_reallocf`, `mi_theap_reallocf`, `mi_urealloc` | `alloc.rs::reallocn`, `reallocf`, `theap_reallocf`, `urealloc` | same | `urealloc` returns `UsableSizes` |
| `mi_rezalloc`, `mi_rezalloc_sized`, `mi_recalloc`, `mi_recalloc_sized`, `mi_theap_rezalloc`, `mi_theap_rezalloc_sized`, `mi_theap_recalloc_sized` | `alloc.rs::rezalloc`, `rezalloc_sized`, `recalloc`, `recalloc_sized`, `theap_rezalloc`, `theap_rezalloc_sized`, `theap_recalloc_sized` | same | the unsized forms zero from the usable size |
| `mi_heap_realloc`, `mi_heap_reallocn`, `mi_heap_reallocf`, `mi_heap_rezalloc`, `mi_heap_rezalloc_sized`, `mi_heap_recalloc`, `mi_heap_recalloc_sized` | `alloc.rs::heap_realloc`, `heap_reallocn`, `heap_reallocf`, `heap_rezalloc`, `heap_rezalloc_sized`, `heap_recalloc`, `heap_recalloc_sized` | same |  |
| `mi_expand` | `alloc.rs::expand` | same | null under `secure` (padding) |
| `mi_zalloc_aligned_at`, `mi_calloc_aligned`, `mi_calloc_aligned_at`, `mi_umalloc_aligned`, `mi_uzalloc_aligned` | `alloc_aligned.rs::zalloc_aligned_at`, `calloc_aligned`, `calloc_aligned_at`, `umalloc_aligned`, `uzalloc_aligned` | same |  |
| `mi_theap_malloc_aligned(_at)`, `mi_theap_zalloc_aligned(_at)`, `mi_theap_calloc_aligned(_at)`, `mi_heap_malloc_aligned(_at)`, `mi_heap_zalloc_aligned(_at)`, `mi_heap_calloc_aligned(_at)` | `alloc_aligned.rs::theap_malloc_aligned(_at)`, `theap_zalloc_aligned(_at)`, `theap_calloc_aligned(_at)`, `heap_malloc_aligned(_at)`, `heap_zalloc_aligned(_at)`, `heap_calloc_aligned(_at)` | same |  |
| `mi_error_bad_alignment`, `_mi_is_power_of_two` (alignment check) | `alloc_aligned.rs::error_bad_alignment`, `alignment_is_valid` | same |  |
| `mi_theap_realloc_zero_aligned_at`, `mi_theap_realloc_zero_aligned` | `alloc_aligned.rs::theap_realloc_zero_aligned_at` | merged |  |
| `mi_realloc_aligned(_at)`, `mi_rezalloc_aligned(_at)(_sized)`, `mi_recalloc_aligned(_at)(_sized)`, `mi_urealloc_aligned`, and their `mi_theap_` and `mi_heap_` forms | `alloc_aligned.rs::` the same names | same | take `Option<LiveBlock>` |
| `mi_free_small`, `mi_free_small_nonnull`, `mi_free_sized`, `mi_free_aligned`, `mi_free_sized_aligned` | `free.rs::free_small`, `free_small_nonnull`, `free_sized`, `free_aligned`, `free_sized_aligned` | merged | all `free`: the size and alignment are not checked |
| `mi_ufree`, `mi_cfree`, `mi_allocated_size`, `mi_thread_id_of` | `free.rs::ufree`, `cfree`, `allocated_size`, `thread_id_of` | same |  |
| `mi_free_nonnull` (page given) | `free.rs::free_nonnull`, `LiveBlock::free` | same |  |
| `mi_ptr_page_validate` (of a reallocation) | `free.rs::LiveBlock::from_raw_checked`, `InvalidPointer` | same | `LiveBlock::from_raw` reads an invalid pointer as `None` |
| `_mi_page_can_reset_tail`, `_mi_page_reset_tail` | `alloc.rs::page_can_reset_tail`, `page_reset_tail` | same | no memory tagging; `_mi_os_reset` inlined, OS statistics process-wide |
| `_mi_os_has_reset` | `prim::HAS_RESET` | kept | a constant of the backend: not on wasm nor a fixed region |

### `src/arena/arena-heap.c`, `src/arena/arena-page.c` (abandoned pages)

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_arena_pages_t`, `mi_arena_pages_alloc` | `arena.rs::ArenaPages`, `arena_pages_alloc` | same | a block of the calling thread's main theap |
| `_mi_heap_ensure_arena_pages`, `mi_heap_arena_pages` | `arena_abandon.rs::heap_ensure_arena_pages`, `theap.rs::Heap::arena_pages` | same |  |
| `_mi_arenas_page_try_find_abandoned`, `mi_arena_try_find_abandoned_visit` | `arena_abandon.rs::try_find_abandoned` | merged | regular pages have no guard pages, so no `mi_page_has_guards` match |
| `_mi_arenas_page_abandon`, `_mi_abandoned_page_unown` | `arena_abandon.rs::page_abandon`, `abandoned_page_unown` | same |  |
| `_mi_arenas_page_try_reabandon_to_mapped`, `_mi_arenas_page_unabandon` | `arena_abandon.rs::try_reabandon_to_mapped`, `page_unabandon` | same |  |
| `_mi_arenas_page_free` (abandoned page) | `arena_abandon.rs::page_free_abandoned` | merged |  |
| `mi_heap_move_page`, `_mi_heap_move_pages`, `mi_heap_os_abandoned_page_try_claim` | `arena_abandon.rs::move_page`, `heap_move_pages`, `os_abandoned_try_claim` | same | waits (yields) for frees that still hold a page |

### `src/heap/heap.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_heap_new` | `heap.rs::HeapHandle::new` | same |  |
| `mi_heap_new_in_arena`, `_mi_heap_new_for_subproc` | `heap.rs::HeapHandle::new_in_arena`, `mimalloc.rs::heap_new_in_arena` (by id) | kept | the exclusive arena is recorded (`Heap::exclusive_arena`); page allocation, page guards and the abandoned search use it alone; the heap's theaps are not in the arena |
| `mi_heap_set_numa_affinity`, `_mi_os_numa_node_count` | `heap.rs::heap_set_numa_affinity`, `numa_node_count` | same | stored (`Heap::numa_node`); the modulo by shifts |
| `mi_heap_main` | `heap.rs::heap_main` | same |  |
| `mi_heap_of`, `mi_heap_contains`, `mi_any_heap_contains`, `mi_check_owned` | `heap.rs::heap_of`, `heap_contains`, `any_heap_contains` | same | `heap_of` and `heap_contains` are `unsafe`: the page read must stay live |
| — | `heap.rs::HeapHandle::into_raw`, `from_raw` | kept | a C handle out and back; `from_raw` checks the cookie and refuses a main heap |
| `mi_heap_malloc`, `mi_heap_zalloc`, `mi_heap_malloc_aligned`, `mi_heap_collect` | `heap.rs::HeapHandle::malloc`, `zalloc`, `malloc_aligned`, `collect` | same |  |
| `mi_heap_delete`, `mi_heap_destroy`, `_mi_heap_force_destroy` | `heap.rs::HeapHandle::delete`, `destroy`, `heap_delete_ex`, `heap_finish` | kept | another thread's theap keeps its pages until that thread frees it; the last theap finishes the heap ([v3 divergences](#v3-divergences)) |
| `mi_heap_free_theaps`, `mi_heap_free` | `theap.rs::Heap::mark_deleted`, `detach_last`; `heap.rs::heap_free` | merged |  |
| `mi_thread_heap_release` | `heap.rs::HeapHandle::release` | same |  |
| `mi_heap_can_delete`, `mi_heap_check_released` | `visit.rs::refuse_in_callback`, `theap.rs::heap_is_released` | kept | teardown is refused inside visitors and deferred callbacks |
| `mi_collect` | `mimalloc.rs::collect` | same |  |
| `mi_heap_area_t`, `_mi_heap_area_init` | `visit.rs::HeapArea`, `heap_area_init` | same | `#[repr(C)]`, v3's layout (no `heap_tag`) |
| `mi_heap_visit_blocks`, `_mi_heap_visit_blocks`, `mi_heap_visit_blocks_locked`, `mi_heap_visit_arena`, `mi_heap_visit_page_at`, `mi_heap_visit_page`, `mi_heap_visit_owned_os_blocks` | `visit.rs::heap_visit_blocks`, `heap_visit_blocks_all`, `heap_visit`, `heap_visit_arena`, `visit_arena_slice`, `visit_page`; `HeapHandle::visit_blocks`, `visit_blocks_all`, `Heap::visit_blocks` | kept | the safe form skips the pages other threads own (the `unsafe` `_all` form is upstream's contract); an abandoned page is claimed while it is visited, one another thread owns is skipped; no heap lock: a thread's release, delete or `thread_done` is refused (`EINVAL`) while it visits; the heap's metadata blocks in the main heap are visited |
| `mi_heap_visit_abandoned_blocks` | `visit.rs::heap_visit_abandoned_blocks`, `HeapHandle::visit_abandoned_blocks` | kept | walks the heap's page map, so full abandoned pages and singletons are visited too (upstream walks the abandoned maps) |
| `subproc->heaps`, `heaps_lock`, the list part of `_mi_heap_init` and `mi_heap_free` | `theap.rs::Heap::link`, `unlink` | merged | the main heap is not listed |
| `mi_subproc_visit_heaps` | `visit.rs::subproc_visit_heaps`, `mimalloc.rs::subproc_visit_heaps` | kept | the list lock is not held while the visitor runs: newest first, the main heap last; heaps made meanwhile are not visited; a delete waits for the visit (`arena.rs::Subproc::heaps_lock_for_unlink`), and is refused on the visiting thread |
| internal walks of `subproc->heaps` | `theap.rs::heaps_for_each`, `heaps_try_for_each` | merged | under the list lock, the main heap first; the `try` form for the fork collect |
| `mi_theap_visit_blocks`, `mi_theap_visit_page`, `mi_page_list_visit`, `mi_page_ref_is_live` | `visit.rs::theap_visit_blocks`, `theap_visit_pages`, `Visited::live_page`; `mimalloc.rs::theap_visit_blocks` | kept | false for a theap of another thread or one not initialised; a page from the OS is found again in its theap's queues |
| `_mi_theap_area_visit_blocks`, `mi_visit_free_map_t`, `mi_visit_mark_free`, `mi_visit_free_map_build`, `mi_visit_free_map_update` | `visit.rs::area_visit_blocks`, `FreeMap`, `page.rs::Page::walk_free_list`, `free_list_head` | same |  |

### `src/heap/subproc.c` (fork support)

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_process.fork.epoch`, `.pending`, `_mi_fork_epoch` | `fork.rs::FORK_EPOCH`, `FORK_PENDING`, `fork_epoch` | same |  |
| `tld->fork_epoch` (set by `mi_tld_init`) | `theap.rs::Theap::fork_epoch` | kept | per theap (no tld), set by `theap_new` |
| `mi_fork_theap_is_dead`, `mi_fork_heap_abandon_dead` | `theap.rs::Heap::fork_abandon_dead` | merged | the theap's `heap` is kept |
| `_mi_fork_child_try_collect` | `fork.rs::fork_child_try_collect` | same | called by `thread_init`, `generic_admin` and, before `mark_deleted`, `heap_delete_ex` |
| `_mi_fork_child` | `fork.rs::fork_child`, `theap.rs::thread_fork_child` | merged | also re-keys the forking thread's theaps |
| `_mi_fork_init` | `fork.rs::fork_init` | same | registered at the first `thread_init`, not at process init |
| `_mi_fork_child_zone`, `mi_fork_child_resume_reclaim`, `_mi_fork_is_torn` | — | not-ported | macOS zone override; a Linux fork copies page protections with the memory, so no child is torn (a guard page of a block freed during a torn fork would not be lifted in the child) |
| `mi_heap_check_for_existing_theap` (fork epoch check) | — | not-ported | a dead theap left attached in a forked child keeps a deleted heap from finishing ([v3 divergences](#v3-divergences)) |

### `src/profile/sample-guarded.c`, `src/profile/sample-profile.c` (guarded sampling)

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `MI_SAMPLE_RATE_MAX`, `MI_SAMPLE_COUNTDOWN_MAX`, `MI_BLOCK_TAG_ALIGNED`, `MI_BLOCK_TAG_GUARDED`, `MI_UNSAFE_GUARDED_PRECISE` | `sample.rs::SAMPLE_RATE_MAX`, `SAMPLE_COUNTDOWN_MAX`, `BLOCK_TAG_ALIGNED`, `BLOCK_TAG_GUARDED`, `UNSAFE_GUARDED_PRECISE` | same | `MI_GUARDED` is `page.rs::GUARDED` |
| `mi_theap_sample_countdown_sub` | `sample.rs::Theap::sample_countdown_sub` | same |  |
| `_mi_theap_update_sample_rate` | `sample.rs::theap_update_sample_rate` | same | no profiler: the rate is the guarded one |
| `mi_theap_sample_countdown_restart`, `mi_sample_carry`, `mi_sample_countdown_next` | `sample.rs::theap_sample_countdown_restart`, `sample_carry`, `sample_countdown_next` | same | no profile countdown |
| `mi_theap_malloc_sampled_ex`, `_mi_theap_malloc_sampled` | `sample.rs::theap_malloc_sampled_ex`, `theap_malloc_sampled` | same | no profiled allocation |
| `mi_theap_guarded_set_sample_rate_ex`, `mi_theap_guarded_set_size_bound_ex`, `mi_theap_guarded_set_sample_rate`, `mi_theap_guarded_set_size_bound` | `sample.rs::theap_guarded_set_sample_rate_ex`, `theap_guarded_set_size_bound_ex`, `theap_guarded_set_sample_rate`, `theap_guarded_set_size_bound`; `mimalloc.rs::guarded_set_sample_rate`, `guarded_set_size_bound` | same | the `mimalloc.rs` entries act on the calling thread's theap of the main heap |
| `_mi_theap_guarded_init` | `sample.rs::theap_guarded_init` | same | called by `theap.rs::theap_new` |
| `mi_block_ptr_is_guarded` | `sample.rs::block_ptr_is_guarded` | same |  |
| `mi_block_ptr_set_guarded`, `_mi_theap_malloc_guarded` | `sample.rs::block_ptr_set_guarded`, `theap_malloc_guarded` | same | no statistics |
| `_mi_page_block_unguard`, `_mi_page_unguard_all` | `sample.rs::page_block_unguard`, `page_unguard_all` | same | `page_block_unguard` reports a refused unprotect |
| `mi_theap_malloc_guarded_aligned` | — | not-ported | `#if 0` upstream |
| `mi_block_ptr_is_sampled`, the profiler (`_mi_theap_malloc_profiled`, `mi_heap_profile`, ...) | — | not-ported | profile sampling deferred (`docs/v3-migration.md`) |
### `src/heap/subproc.c` (subprocesses)

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_subproc_id_t` | `subproc.rs::SubprocId` | same | the subprocess's address |
| `mi_subproc_main`, `mi_subproc_current` | `subproc.rs::SubprocId::main`, `current` | same |  |
| `_mi_subproc`, `_mi_subproc_is_main`, `_mi_subproc_heap_main` | `subproc.rs::subproc_current`, `Subproc::is_main`, `Subproc::heap_main` | same |  |
| `_mi_subproc_from_id` | `subproc.rs::subproc_from_id` | kept | `None` for an id of no listed subprocess |
| `mi_subproc_new`, `mi_subproc_init` | `subproc.rs::subproc_new`, `arena.rs::Subproc::with_seq` | merged | the subprocess and its main heap in one block of the main subprocess's arenas (upstream: `_mi_meta_zalloc`, the main heap by `_mi_heap_create`) |
| `_mi_process.subprocs`, `subprocs_lock`, `subprocs_created_count` | `subproc.rs::SUBPROCS`, `SUBPROCS_LOCK`, `SUBPROCS_CREATED` | same | not sealed |
| `mi_subproc_destroy`, `mi_subproc_unsafe_destroy` | `subproc.rs::subproc_destroy` | kept | `unsafe fn`; refused (false, `EINVAL`) while a thread has a theap of one of its heaps |
| `mi_subproc_add_current_thread`, `_mi_thread_init_with_heap` | `subproc.rs::subproc_add_current_thread`, `theap.rs::thread_init_with_heap` | same | true if the thread is in the subprocess already |
| `_mi_subprocs_unsafe_destroy_all`, `mi_subproc_heap_main_init_meta`, `theap_meta`, `theap_detached` | — | not-ported | no process teardown; theaps are arena claims |

### `src/util/stats.c`, `include/mimalloc-stats.h`, the page statistics of `src/alloc/page.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_stats_t` (version 6), `MI_STAT_FIELDS`, `mi_stats_t_decl` | `stats.rs::MiStats`, `MiStats::new`, `MiStats::visit_fields` | same | the C layout, asserted field by field |
| `mi_stats_init`, `mi_stats_header_init` | `stats.rs::MiStats::init`, `MiStats::header_init` | same | methods: `_mi_stats_init` takes the free name |
| `mi_stats_t` in a theap, heap or subprocess | `stats.rs::Stats` | kept | atomic fields; no `chunk_bins` |
| `mi_stat_count_t`, `mi_stat_counter_t` | `crate::stats::StatCount`, `StatCounter` (copies), `stats.rs::Count`, `Counter` (live) | kept |  |
| `MI_STAT_VERSION`, `MI_STATS` | `stats.rs::STAT_VERSION`, `STATS` | kept | `STATS`: the `stats` feature or a debug build |
| `__mi_stat_increase`, `__mi_stat_decrease`, `__mi_stat_adjust_decrease`, `__mi_stat_counter_increase` and their `_mt` forms | `stats.rs::Count::increase`, `decrease`, `adjust_decrease`, `Counter::increase` | merged | `local` selects the owner's form |
| `mi_theap_stat_*`, `mi_heap_stat_*`, `mi_subproc_stat_*`, `mi_theapx_stat_*` | `theap.rs::theapx_stats` and the `Stats` fields | merged |  |
| `mi_stat_load_take`, `mi_stat_count_add_mt`, `mi_stat_counter_add_mt`, `mi_stats_add_into`, `mi_stats_add_clear`, `_mi_stats_merge_into` | `stats.rs::load_take`, `Count::add_from`, `Counter::add_from`, `Stats::add_from`, `Stats::add_to`, `stats_merge_into` | merged |  |
| `mi_stats_copy` | `stats.rs::stats_copy`, `Stats::get` | split | the header check; the snapshot of live statistics |
| `_mi_theap_merge_stats`, `mi_theap_stats_merge_to_heap` | `theap.rs::theap_merge_stats`, `stats.rs::theap_stats_merge_to_heap` | same |  |
| `mi_heap_get_stats`, `mi_heap_stats_get` | `stats.rs::heap_get_stats`, `heap_stats_get`, `heap.rs::HeapHandle::stats_get` | merged |  |
| `mi_subproc_stats_get`, `mi_stats_get` | `stats.rs::subproc_stats_get`, `stats_get` (`mimalloc.rs`) | same | return a copy; the C ABI checks the caller's header (`stats_copy`) |
| `mi_subproc_stats_get_exclusive`, `mi_theap_get_stats`, `mi_theap_stats_get` | `stats.rs::subproc_stats_get_exclusive`, `theap_stats_get` | same | return a copy |
| `mi_heap_stats_merge_to_subproc`, `mi_stats_reset` | `stats.rs::heap_stats_merge_to_subproc`, `stats_reset` | same |  |
| `mi_stats_merge` | `stats.rs::stats_merge` | kept | declared and not defined upstream: the calling thread's theap of its main heap into the heap |
| `mi_stats_get_bin_size` | `stats.rs::stats_get_bin_size` | same |  |
| `_mi_stats_init`, `_mi_clock_now`, `_mi_clock_end` | `stats.rs::stats_init`, `clock_now`, `process_info` | merged | `process_info` starts the clock if nothing did |
| `mi_process_info`, `mi_process_info_t` | `stats.rs::process_info`, `ProcessInfo` | same | the commit is the process-wide OS counters' |
| `mi_print_number`, `mi_print_size`, `mi_print_size_narrow`, `mi_print_decimal`, `mi_print_label`, `mi_print_newline`, `mi_print_header`, `mi_print_header_bins`, `mi_print_empty`, `mi_print_check` | `stats/print.rs::print_number`, `print_size`, `print_size_narrow`, `print_decimal`, `print_label`, `print_newline`, `print_header`, `print_header_bins`, `print_stat_total_size`, `print_check` | same | `mi_print_empty` inlined |
| `mi_print_stat_decimal`, `mi_print_stat_size`, `mi_print_stat_counter`, `mi_print_stat_counter_size`, `mi_print_average`, `mi_print_stat_total_size`, `mi_print_stat_bin`, `mi_stats_print_bins` | `stats/print.rs::print_stat_decimal`, `print_stat_size`, `print_stat_counter`, `print_stat_counter_size`, `print_average`, `print_stat_total_size`, `print_stat_bin`, `print_bins` | same |  |
| `_mi_fprintf`, `_mi_fputs` (statistics output) | `stats/print.rs::Out::print`, `Direct` | same | over `crate::options::fputs` |
| `buffered_t`, `mi_buffered_out`, `mi_buffered_flush` | `stats/print.rs::Buffered`, `Buffered::put`, `Buffered::flush` | same |  |
| `_mi_stats_print` | `stats/print.rs::stats_print` | same | `requested~` always: `malloc_requested` counts usable sizes |
| `mi_process_info_print_out`, `mi_process_info_print` | `stats/print.rs::process_info_print_out`, `process_info_print` | same |  |
| `mi_heap_stats_print_out`, `mi_subproc_stats_print_out`, `mi_stats_print_out`, `mi_stats_print`, `mi_thread_stats_print_out` | `stats/print.rs::heap_stats_print_out`, `subproc_stats_print_out`, `stats_print_out`, `thread_stats_print_out` | same | `mi_stats_print` is `stats_print_out(None)` |
| `mi_subproc_heap_stats_print_out`, `mi_heap_print_visitor` | `stats/print.rs::subproc_heap_stats_print_out` | merged | prints outside the heaps lock, newest heap first; no `meta` section (no meta theap) |
| `mi_json_buf_t`, `mi_json_buf_expand`, `mi_json_buf_print` | `stats/json.rs::JsonBuf`, `JsonBuf::expand`, `JsonBuf::write_str` | same |  |
| `mi_json_buf_print_*`, `mi_stats_get_json_from` (the text) | `stats/json.rs::stats_write_json` | merged | lines are not cut at 127 bytes |
| `mi_stats_get_json_from`, `mi_stats_as_json`, `mi_stats_get_json`, `mi_heap_stats_get_json`, `mi_subproc_stats_get_json` | `stats/json.rs::stats_as_json`, `stats_get_json`, `heap_stats_get_json`, `subproc_stats_get_json` | same | a caller's buffer or a block of the core |
| `mi_options_print_out`, `mi_options_print`, `mi_option_has_size_in_kib`, `mi_option_has_size_in_bytes` | `options.rs::options_print_out`, `options_print`, `option_unit` | same | driven by the option table; units by upstream name; no `(small) aligned` free mode |
| `mi_heap_t.heap_seq`, `mi_subproc_t.heap_total_count` | `theap.rs::Heap::seq`, `arena.rs::Subproc::heap_total_count` | same | set when the heap is linked; a main heap is 0 |
| `mi_theap_page_merge_stats`, `mi_theap_page_update_stats`, `_mi_page_update_stats`, `mi_theap_of_page` | `stats.rs::page_merge_stats`, `pages.rs::page_update_stats`, `theap.rs::page_theapx` | merged | the statistics with `STATS`, the sampling countdown with `guarded`; nothing with neither; the theap is the thread's theap of the page's heap |
| `_mi_page_update_sample_countdown` | `pages.rs::page_update_sample_countdown` | same | nothing without `STATS` or `guarded` |
| `_mi_page_stats_bin` | `pages.rs::page_stats_bin` | same |  |
| `mi_heap_stats_merge_to_main`, the stats part of `mi_heap_free` | `theap.rs::Heap::unlink` | merged |  |
| the stats part of `_mi_arenas_page_free_direct` | `pages.rs::page_free_stats` | merged |  |
| the stats part of `_mi_page_extend_free` | `pages.rs::page_extend_free` | merged |  |

### v3 divergences

- The C surface follows the v3.7.2 declarations in `rs_mimalloc.h`.
  [Migration decisions](v3-migration.md#decisions) list removed symbols.
  `rs_alloc_api::Heap` pins a thread-local view of a shared heap. Its
  owner may outlive explicit thread teardown. The tests in
  `rs_alloc_api/tests` cover drop and reentrancy.
- A block visitor can reclaim both the current and next pages. Keep
  addresses for comparison and resolve the page from its queue or
  arena map after each callback (`Visited::live_page`). Claimed pages
  and quiescent foreign pages stay live for the visit. See
  `rs_alloc/tests/visitor_frees.rs` and `visit/tests.rs::a_visitor_frees_blocks`.
- A detected double free reports `EAGAIN` and drops the duplicate.
  Corruption such as a bad canary or link can still abort. See
  [the threat model](threat-model.md) for the limits of these checks.

- The reallocations other than `realloc` take a held block
  (`Option<LiveBlock>`), whose page was looked up once, instead of a raw
  pointer; under `secure` a pointer no page knows gives null from
  `realloc` (as upstream) and `None` from `LiveBlock::from_raw`, which the
  held-block forms read as no block. The `u` entries return the usable
  size (0, or `None` for `urealloc`'s, where upstream leaves it unwritten).
  The `heap_` entries return null with `ENOMEM` when the heap has no theap
  for the calling thread. `free_sized`, `free_aligned` and `free_small` are
  `free`. Tests: `rs_alloc/src/alloc/tests.rs::urealloc_reports_both_sizes`,
  `rs_alloc/src/free/tests.rs::live_block`.

- The RMWs that set chunk bits and the chunkmap clear are `SeqCst`
  (upstream: `AcqRel`, release for `setX`), so the chunkmap's
  store-buffering pairing holds in the language memory model and not only
  on hardware. `fetch_or`/`fetch_and` compile the same on x86-64, AArch64
  and RISC-V; the restoring `swap` gains an acquire. Test:
  `rs_alloc/tests/loom_bitmap.rs::a_set_racing_an_emptying_clear_keeps_the_chunkmap_bit`.
- An index or count that leaves its chunk or bitmap, where upstream
  asserts, changes nothing and reads as "not done"; `init` caps the chunk
  count at the chunks the bitmap has. Test:
  `rs_alloc/src/bitmap/tests.rs::chunk_ranges_past_the_end_change_nothing`.
- No `subproc`: no busy-wait or chunk-bin statistics.
- Scalar scans only (no AVX2 or NEON).
- The page map's top level is a static in `.bss` covering `MAX_VABITS`
  (2 MiB on x86-64, 4 MiB on other 64-bit targets), not a reservation
  sized at run time: no committed count, no `_mi_page_map_init`, no
  `max_vabits` option. A sub map is published by compare-exchange, not
  under a lock, and freed only through `&mut` to its map, which the process
  map, a shared static, never is: `page_map_unsafe_destroy` unpublishes the
  sub maps and leaves them mapped. Clearing a range never allocates a sub
  map. The operations reach a map slot by slot (`TopLevel`), so that under
  Miri an access retags one slot and one entry, not the whole top level or
  sub map. Tests: `rs_alloc/src/page_map/tests.rs::an_empty_map_maps_nothing`,
  `clearing_never_allocates_a_sub_map`, `destroy_forgets_every_sub_map`.
- No `sub0`: the page-map lookup tests the sub map pointer for null, where
  upstream's unchecked lookup dereferences a sub map kept for the null
  address. Test: `an_empty_map_maps_nothing`.
- Reduced page map geometry where memory is scarce: a sub map is one
  allocation granule, 64 KiB (one wasm page, 2^14 slices) on wasm and 4 KiB
  (2^10 slices of 8 KiB) on a 32-bit fixed region, against upstream's 2^13 slices. A fixed
  region resolves frees through the page map, as wasm does. Test:
  `geometry_of_this_target` (x86-64, i686, and both under
  `--cfg rs_alloc_v3_fixed`).
- Arenas: the caller names the `Subproc`; the purge guard is per
  subprocess (upstream: process-wide). A memid names its arena by table
  index. Allocation hands out a `Claim` that `release` consumes; raw parts
  that do not match the arena (bounds, size, pointer, slices free already)
  are refused with `EINVAL`/`EAGAIN` before any bit changes. Test:
  `rs_alloc/src/arena/tests.rs::mismatched_raw_parts_are_refused`.
- Slices are 8 KiB on a fixed region (upstream's smallest; 32 KiB would
  be 32-bit's), so that an arena of four slices fits 64 KiB of RAM. Arenas
  on wasm and a fixed region need not be whole bitmap chunks; there
  nothing is purged. An arena reserved there on demand is the info and the
  request when both fit the first chunk, and whole chunks otherwise, as a
  claim is a run inside one chunk or whole free chunks. Test:
  `rs_alloc/src/arena/tests.rs::geometries_lay_out_their_arenas`.
- 8 KiB slices, which upstream refuses: `MI_SMALL_MAX_OBJ_SIZE` (682 bytes)
  is below `2 * MI_SMALL_SIZE_MAX - 1`, so an aligned allocation of
  `alignment <= size <= MI_SMALL_SIZE_MAX` could land in a medium page,
  whose blocks are not naturally aligned. The direct table is cut to
  256 bytes (`SMALL_WSIZE_MAX` 32 words, 64 on 32-bit), which restores the
  invariant, and power-of-two blocks of 1 to 4 KiB, which get medium pages
  there, step their cache offset by their size, so they stay aligned to it.
  Bitmap chunks keep 512 bits (256 on 32-bit), where upstream would take 128
  at 8 KiB. Test:
  `rs_alloc/src/alloc/tests.rs::small_aligned_allocations_stay_in_small_pages`.
- The fixed geometry runs on a hosted target under `--cfg rs_alloc_v3_fixed`
  (`task test:v3:fixed`), over the OS backend rather than `prim::fixed`; the
  differentials against upstream do not run there, as upstream does not
  build it. The wasm self-test runs the v3 core (`task wasm:selftest`).
- Pages: small pages keep their metadata in front, others in the aligned
  array (upstream's default `MI_PAGE_META_SMALL_IS_ALIGNED`). Under
  `secure` an arena page's metadata is the slot of its first slice in the
  arena's `pages_meta`, as upstream. On wasm and a fixed region without
  `secure` every page keeps it in front (upstream's
  `MI_PAGE_META_IS_SEPARATED=0`), which spares those small arenas the
  array. Pages are always committed (`page_commit_on_demand` 0). The
  options `page_full_retain` and `page_max_candidates` use their defaults.
  `generic_collect` reads option 34. Test:
  `rs_alloc/src/arena_page/tests.rs::pages_of_each_kind`,
  `separated_page_meta_is_apart_from_the_blocks`.
- Statistics: blocks are counted per page (`malloc_count`, `free_count`,
  `allocated`, `freed`, `malloc_requested`, `malloc_bins`, the deprecated
  `malloc_normal*`/`malloc_huge*`, `pages_stat_*`) and `pages_retire` only
  with `STATS`, the `stats` feature or a debug build (upstream: `MI_STATS`
  1, its release default), so that the default round trip counts nothing;
  `malloc_requested` is the usable size (upstream's `MI_STATS` 1, no
  precise level 2). The OS counters (`reserved`, `committed`, `reset`,
  `purged`, `*_calls`) are process-wide. The main subprocess includes them through
  `subproc_stats_get`. `heaps` counts the heaps that are not a main heap.
  Not counted: `chunk_bins`, `pages_unabandon_busy_wait` (the bitmap has no
  subprocess), `heaps_delete_wait` (a delete never waits on another thread),
  `arena_rollback_count`, `profile_samples`.
  `stats_merge_on_collect` and `stats_merge_threshold` are their defaults.
  Tests: `rs_alloc/src/heap/tests.rs::counts_after_alloc_and_free`,
  `stats_merge_when_a_thread_exits`, `stats_get_sums_the_heaps`.
- Scope: no QSBR, profile sampling, `block_recip`, thread-pool
  detection. Tests: `rs_alloc_oracle/tests/core_alloc.rs`, `core_mt.rs` (not
  under `secure`, where upstream pads).
- A subprocess and its main heap are
  one arena block of the main subprocess. `subproc_destroy` is refused
  (`EINVAL`) while a thread has a theap of one of its heaps (each thread
  that joined it must be done) instead of destroying them under it, and
  needs no process teardown. A page of a subprocess goes back to its
  arenas, its theaps too. Tests:
  `rs_alloc/src/subproc/tests.rs::a_thread_in_a_new_subproc_allocates_from_its_arenas`,
  `a_subproc_in_use_is_not_destroyed`.
- Heaps: `delete` and `destroy` free the caller's theap of the heap and
  the abandoned pages' share at once, but never touch another thread's
  theap (upstream detaches and abandons them from the deleting thread,
  which races that thread's local frees of the heap's blocks). Such a
  theap keeps its pages, and the heap stays deleted (no theap attaches,
  its cookie is cleared), until its thread frees it: at its next theap
  creation, every 1000 generic allocations, on `thread_heap_release`,
  `theap_delete` or when it is done. A default theap of a deleted heap
  allocates from its free blocks until the generic path puts the main
  theap back. The last theap to go finishes the heap (`heap_finish`).
  `destroy` asks besides that no thread allocates from the heap through a
  default theap afterwards. In a forked child, a dead thread's theap left
  attached (the fork collect could not run) keeps a deleted heap
  unfinished. Tests:
  `heap/tests.rs::heap_delete_with_another_threads_theap`,
  `a_deleted_heaps_theap_goes_at_the_next_theap_creation`,
  `heap_delete_with_another_threads_default_theap`, `heap_destroy_stale_theap`.
- What ends the calling thread's use of a heap (a heap release, a theap
  delete, a heap delete or destroy, `thread_done`) is refused with
  `EINVAL` and does nothing while the thread visits blocks or runs the
  deferred-free hook: the visit, or the allocation or collect that fired
  the hook, goes on with the theap it would free. Upstream refuses only a
  delete of the visited heap (`mi_heap_can_delete`), and a hook that ends
  the thread frees the theap under its caller. Tests:
  `rs_alloc/tests/deferred_teardown.rs`,
  `rs_alloc/src/visit/tests.rs::a_visit_refuses_to_end_a_heap`.
- `thread_heap_release` records the heap (address and `heap_seq`) in a
  list of blocks of the main theap, upstream sets the heap's TLS slot to
  the unavailable theap; the record lasts until the thread is done (a
  thread that starts over may use the heap again: upstream's done thread
  allocates from the main heap only, through its detached theap, which is
  not ported). Tests: `thread_heap_release_stops_allocation`,
  `a_release_does_not_outlive_its_heap`.
- Small C heap allocations first try the last non-main theap created on
  this thread. A cache hit needs the same heap and its live cookie.
  `thread_unlink` clears the entry before release. On a miss, lookup walks
  the thread's theaps. Theaps use arena claims (`theap_new`). The heap
  descriptor and its page maps are ordinary main-heap allocations, so
  they can contribute to malloc totals, including huge allocations,
  where upstream uses metadata storage.
- Handle cookies: the process key is drawn on first use (upstream at
  process init). A theap's cookie is checked on the generic allocation
  path and by `theap_from_ptr`, a heap's by `heap_from_ptr` and the heap
  entry points that take a `&Heap`. The cache keeps the expected heap
  cookie so a hit does not recompute its MAC. Tests: `heap_handles_round_trip_and_are_checked`,
  `theap/tests.rs::theap_cookies`.
- The reclaim limits `page_max_reclaim` and
  `page_cross_thread_max_reclaim` are fixed at their defaults (-1, 32);
  `page_reclaim_on_free` is option 35
  (`options::PAGE_RECLAIM_ON_FREE`), read when a
  heap is made (the main heap reads it each time).
- `realloc` in place only within the caller's theap's heap, as upstream;
  its theap is resolved first.
- An OS memid keeps its committed size in 4 KiB units (`u32`), so that
  the page with its `heap` link fits 128 bytes.
- The thread-free collect aborts (`EFAULT`) on a count above the page's
  `used` or a link outside the page, where upstream asserts.
- Fork: the v3 core registers its child handler in `fork.rs` at the first thread init. As upstream, a dead
  theap is collected at the next thread init or 1000 generic allocations
  of the child, so a new thread of the child that has a dead thread's id
  and frees a block of its pages before allocating frees it into the
  dead theap. Test: `rs_alloc/tests/fork.rs`.
- Guard pages (`secure`, where pages can be protected): an arena's info
  lies between a guard slice and a guard page, the metadata of a page
  allocated from the OS between a guard slice and a guard page, a page
  map sub map between two guard pages, and a singleton page ends in a
  guard page after its block, as upstream's `MI_SECURE=4`. Not ported:
  the front and end guards of meta theaps (there are none) and of every
  page at `MI_SECURE>=5`, the guards around sealed static process data
  (`_mi_os_secure_guard_pages_set_within`), and the unguard of free
  slices in a torn forked child (macOS only). Where the OS refuses to lift
  a singleton's guard page, its arena slices stay claimed for the life of
  the process (upstream reports it and frees them). Slices stay 64 KiB on a kernel with 64 KiB pages
  (upstream's `secure` takes 256 KiB slices there): a singleton below
  256 KiB then has no end guard. Tests:
  `rs_alloc/src/arena/tests.rs::an_arena_info_lies_between_guard_pages`,
  `arena_page/tests.rs::a_singleton_is_followed_by_a_guard_page`,
  `an_os_page_meta_lies_between_guard_pages`,
  `page_map/tests.rs::a_sub_map_lies_between_guard_pages`,
  `rs_alloc/tests/secure.rs::mitigations::a_write_past_a_huge_block_faults`,
  `a_write_to_an_arena_guard_faults`, `a_write_around_os_page_meta_faults`.
- Not yet: sub-arenas, `commit_fun`, huge OS pages,
  NUMA matching (a heap's NUMA affinity is stored only).
- Guarded sampling (`guarded`, `MI_GUARDED` with `MI_SAMPLE=1`): a page
  counts its allocations (`alloc_count`, shared with the statistics, as
  upstream) in a `u16` beside `used`, where upstream adds both in one
  `xused` word; with neither `guarded` nor `STATS` it does not count them
  (`page.rs::COUNT_ALLOCS`). `guarded_sample_rate`
  counts requested bytes, with a default of 0.
  `guarded_precise` is not read (`MI_UNSAFE_GUARDED_PRECISE` is 0, the
  option deprecated upstream). `guarded_init` disables the incompatible
  `allow_large_os_pages` option. A guard page the OS refuses to
  unprotect keeps its block out of use (reported, `EFAULT`). Upstream frees it. Small pages keep their metadata in front (the
  core routes `mi_free_small` through the general free). A guarded allocation counts in
  `malloc_guarded_count`; `malloc_requested`, which counts usable sizes
  here, counts its whole block with the guard page. Tests:
  `rs_alloc/src/sample/tests.rs`, `rs_alloc/tests/guarded.rs`.
- No `MI_PADDING_CHECK_BYTES`: the padding is `MI_SECURE=4`'s, a canary
  and the delta, which a free checks; the bytes between the requested
  size and the canary are not filled with `MI_DEBUG_PADDING` nor checked,
  so an overflow that stops short of the canary is not reported. Upstream
  checks them at `MI_SECURE>=5` or `MI_DEBUG>=1`; the v3 core has neither
  level, and padding a debug build would change every usable size its
  tests see. No test.
