# Upstream map

`rs_alloc` ports mimalloc 2.4.5, pinned as the `oracle/mimalloc` submodule
(`cde3f7a0`). This file maps every upstream function, type and helper to
its Rust item, the upstream files to the Rust modules, and lists what
differs from upstream on purpose.

## Naming rule

- A free function takes its upstream name without the `mi_` / `_mi_`
  prefix: `_mi_os_commit` is `os::os_commit`, `_mi_bitmap_claim` is
  `bitmap::bitmap_claim`, `_mi_prim_alloc` is `prim_alloc` in each
  backend. The module path may repeat the noun; the name stays greppable
  against upstream.
- A method drops the noun its receiver supplies: `mi_heap_malloc_zero_aligned_at`
  is `Heap::malloc_zero_aligned_at`, `mi_commit_mask_create` is
  `CommitMask::create`.
- A type is the upstream name in CamelCase without `mi_` and `_t`:
  `mi_heap_area_t` is `HeapArea`, `mi_segments_tld_t` is `SegmentsTld`.
- C's trailing underscore goes (`mi_bitmap_mask_` is `bitmap_mask`).

The rule does not apply to:

- the `mi_*` C exports of `rs_alloc_ffi` and `rs_alloc_override`, which
  are upstream's names already;
- the public surface of `rs_alloc` (`api.rs`) and `rs_alloc_api`;
- the safety layer `raw/*` and its types (`PageRef`, `SegmentRef`,
  `PageLists`, `FreeBlock`, `Claim`, ...), whose methods name what the
  view allows rather than an upstream function;
- constructors and associated constants (`new`, `from_bit`,
  `CommitMask::EMPTY` / `FULL`);
- an item whose upstream name would promise what it does not do. Each is
  a `kept` row below, with the reason.

## Layout

| Upstream | Rust (`crates/rs_alloc/src/` unless named) |
| --- | --- |
| `src/alloc.c` | `alloc.rs` |
| `src/alloc-aligned.c` | `alloc_aligned.rs` |
| `src/alloc-posix.c` | `rs_alloc_ffi` (the POSIX entries are C ABI only) |
| `src/alloc-override.c` | `rs_alloc_override` |
| `src/free.c` | `free.rs` |
| `src/heap.c` | `heap.rs`; the heap lifecycle (`mi_heap_new_ex`, `mi_heap_delete`, `mi_heap_destroy`) is in `init.rs` |
| `src/page.c` | `page.rs` |
| `src/page-queue.c` | `page_queue.rs` |
| `src/segment.c` | `segment.rs`; the reclaim of abandoned segments is `abandon.rs` |
| `src/segment-map.c` | `segment_map.rs` |
| `src/arena.c` | `arena.rs` |
| `src/arena-abandon.c` | `arena_abandon.rs` |
| `src/bitmap.c`, `src/bitmap.h` | `bitmap.rs` |
| `src/os.c` | `os.rs` |
| `src/init.c` | `init.rs` |
| `src/options.c` | `options.rs` |
| `src/stats.c` | `stats.rs` |
| `src/random.c` | `random.rs` |
| `src/libc.c` | `core` (formatting, byte comparison); `options.rs` |
| `src/prim/prim.c`, `include/mimalloc/prim.h` | `prim/mod.rs` |
| `src/prim/unix/prim.c` | `prim/unix.rs` |
| `src/prim/windows/prim.c` | `prim/windows.rs` |
| `src/prim/wasi/prim.c` | `prim/wasm.rs` (wasm32-unknown-unknown, not WASI) |
| `include/mimalloc/types.h` | `types.rs`, with the structs in their modules (`Page` in `page.rs`, `Segment` in `segment.rs`, ...) |
| `include/mimalloc/internal.h` | the module of each helper; the pointer and block helpers are in `raw/*` |
| `include/mimalloc/atomic.h` | `core::sync::atomic` |
| `include/mimalloc.h` | `rs_alloc_ffi`, `include/rs_mimalloc.h` |

Rust-only modules:

| Module | Holds |
| --- | --- |
| `raw/*` | The safety layer: every pointer into a segment, page or block goes through its views (`raw/page.rs`, `raw/segment.rs`, `raw/block.rs`, `raw/bytes.rs`, `raw/live.rs`, `raw/remote.rs`) and the thread token (`raw/thread.rs`). |
| `prim/reservation.rs` | `Reservation`, `Span`, `Range`: what a backend maps, commits and protects. |
| `prim/fixed.rs` | The backend of a target with no OS (a linker-reserved region). |
| `prim/mock.rs` | The backend under Miri. |
| `slice_pool.rs` | The free-page pool of the targets whose memory never returns to the host (wasm, fixed). |
| `hooks.rs` | The registered C hooks (`mi_register_output`, `_error`, `_deferred_free`). |
| `fork.rs` | The allocator locks across `fork()`; upstream registers no `pthread_atfork` handler. |
| `api.rs` | The public Rust API. |
| `capi.rs`, `tooling.rs`, `testing.rs` | The internal facades of the FFI, override and wasm crates; of the bench, oracle and fuzz crates; of the tests. |
| `proofs.rs` | The Kani proofs. |

`abandon.rs` stays apart from `segment.rs` although both port `segment.c`.
It is `#![forbid(unsafe_code)]`, and merging it would hand the reclaim
code the private `segment_free`, `segment_page_clear` and
`segment_abandon`, whose callers are restricted on purpose.

## Items

Status: `same` has the upstream name under the rule; `kept` keeps another
name (see the note); `split` is one upstream function in several Rust
items; `merged` is folded into the Rust item named; `ffi` exists only as a
C export; `rust-core` is the Rust core library; `not-ported` has no Rust
counterpart.

### `src/alloc.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_page_malloc_zero` | `raw/page.rs::DirectView::malloc_zero`, `raw/page.rs::PageRef::malloc_zero` | same | raw layer; pop in PageLists::pop, stats moved to Heap::stat_alloc_fast |
| `_mi_page_malloc` | `raw/page.rs::DirectView::malloc_zero` | merged | into DirectView::malloc_zero (zero=false) |
| `_mi_page_malloc_zeroed` | `raw/page.rs::DirectView::malloc_zero` | merged | into DirectView::malloc_zero (zero=true) |
| `mi_heap_malloc_small_zero` | `heap.rs::Heap::malloc_zero`, `alloc.rs::box_malloc_zero`, `raw/thread.rs::TlsHeap::pop_direct` | merged | inlined in the small arm of _mi_heap_malloc_zero ports |
| `mi_heap_malloc_small` | `ffi::mi_heap_malloc_small` | ffi | forwards to alloc::heap_malloc |
| `mi_heap_zalloc_small` | `ffi::mi_heap_zalloc_small` | ffi | forwards to alloc::heap_zalloc |
| `mi_malloc_small` | `alloc.rs::malloc_small` | same |  |
| `_mi_heap_malloc_zero_ex` | `page.rs::Heap::malloc_generic` | merged | huge_alignment arg is on Heap::malloc_generic; no page out-param |
| `_mi_heap_malloc_zero` | `heap.rs::Heap::malloc_zero`, `alloc.rs::box_malloc_zero` | split | box_malloc_zero is the read-only TlsHeap fast path |
| `mi_heap_malloc` | `alloc.rs::heap_malloc`, `heap.rs::Heap::malloc` | same |  |
| `mi_malloc` | `alloc.rs::malloc` | same |  |
| `mi_zalloc_small` | `alloc.rs::zalloc_small` | same |  |
| `mi_heap_zalloc` | `alloc.rs::heap_zalloc`, `heap.rs::Heap::zalloc` | same |  |
| `mi_zalloc` | `alloc.rs::zalloc` | same |  |
| `mi_heap_calloc` | `ffi::mi_heap_calloc` | ffi |  |
| `mi_calloc` | `alloc.rs::calloc` | same |  |
| `mi_ublock_size` | `ffi::store_bs`, `free.rs::block_size` | ffi | store_bs is the port; free::block_size re-resolves the page from p |
| `mi_umalloc_small` | `ffi::mi_umalloc_small` | ffi |  |
| `mi_uzalloc_small` | `ffi::mi_uzalloc_small` | ffi |  |
| `mi_heap_umalloc` | — | not-ported | not exported by rs_alloc_ffi |
| `mi_umalloc` | `ffi::mi_umalloc` | ffi |  |
| `mi_uzalloc` | — | not-ported | not exported by rs_alloc_ffi |
| `mi_ucalloc` | `ffi::mi_ucalloc` | ffi |  |
| `mi_heap_mallocn` | `ffi::mi_heap_mallocn` | ffi |  |
| `mi_mallocn` | `alloc.rs::mallocn` | same |  |
| `mi_expand` | `alloc.rs::expand` | same |  |
| `_mi_heap_realloc_zero` | `alloc.rs::realloc_in`, `alloc.rs::realloc_zero`, `alloc.rs::resize` | split | zero=true lives in rezalloc_aligned_at; Rust realloc_zero means newsize==0, clashing with upstream meaning |
| `mi_heap_realloc` | `alloc.rs::heap_realloc`, `alloc.rs::heap_realloc_fast` | same | heap_realloc_fast: held-block variant for rs_alloc_api |
| `mi_heap_reallocn` | `ffi::mi_heap_reallocn` | ffi |  |
| `mi_heap_reallocf` | `ffi::mi_heap_reallocf` | ffi |  |
| `mi_heap_rezalloc` | `ffi::mi_heap_rezalloc` | ffi |  |
| `mi_heap_recalloc` | `ffi::mi_heap_recalloc` | ffi |  |
| `mi_realloc` | `alloc.rs::realloc`, `alloc.rs::realloc_live` | same | realloc_live takes Option<LiveBlock> |
| `mi_reallocn` | `alloc.rs::reallocn` | same |  |
| `mi_urealloc` | `ffi::mi_urealloc` | ffi |  |
| `mi_reallocf` | `alloc.rs::reallocf` | same |  |
| `mi_rezalloc` | `alloc.rs::rezalloc` | same |  |
| `mi_recalloc` | `alloc.rs::recalloc` | same |  |
| `mi_heap_strdup` | `ffi::mi_heap_strdup` | ffi |  |
| `mi_strdup` | `ffi::mi_strdup`, `override::strdup` | ffi |  |
| `mi_heap_strndup` | `ffi::mi_heap_strndup` | ffi |  |
| `mi_strndup` | `ffi::mi_strndup`, `override::strndup` | ffi |  |
| `mi_heap_realpath` | `ffi::mi_heap_realpath`, `ffi::realpath_with` | ffi | std::fs::canonicalize, not libc realpath |
| `mi_path_max` | `ffi::REALPATH_MAX` | ffi | constant, not a pathconf query |
| `mi_realpath` | `ffi::mi_realpath`, `ffi::realpath_with` | ffi |  |
| `instead` | — | not-ported | parse artifact: comment text, not a function |
| `mi_try_new_handler` | — | not-ported | no std::new_handler; ffi::new_oom does one collect and retry |
| `__attribute__` | — | not-ported | parse artifact for weak _ZSt15get_new_handlerv; no new_handler |
| `mi_get_new_handler` | — | not-ported | no std::new_handler |
| `mi_heap_try_new` | — | not-ported | ffi::mi_heap_alloc_new aborts on first failure, no retry |
| `mi_try_new` | `ffi::new_oom` | ffi | one collect(true) and retry, then abort; no handler loop |
| `mi_heap_alloc_new` | `ffi::mi_heap_alloc_new` | ffi |  |
| `mi_new` | `ffi::mi_new`, `ffi::new_impl` | ffi | new_impl shared with override operator new |
| `mi_heap_alloc_new_n` | `ffi::mi_heap_alloc_new_n` | ffi |  |
| `mi_new_n` | `ffi::mi_new_n` | ffi |  |
| `mi_new_nothrow` | `ffi::mi_new_nothrow` | ffi | no retry on failure |
| `mi_try_new_aligned` | `ffi::new_aligned_impl` | ffi | no retry; aborts at once |
| `mi_new_aligned` | `ffi::mi_new_aligned`, `ffi::new_aligned_impl` | ffi |  |
| `mi_new_aligned_nothrow` | `ffi::mi_new_aligned_nothrow` | ffi |  |
| `mi_try_new_realloc` | `ffi::mi_new_realloc` | ffi | no retry; aborts at once |
| `mi_new_realloc` | `ffi::mi_new_realloc` | ffi |  |
| `mi_new_reallocn` | `ffi::mi_new_reallocn` | ffi |  |
| `mi_block_ptr_set_guarded` | `alloc.rs::block_ptr_set_guarded` | same |  |
| `_mi_heap_malloc_guarded` | `alloc.rs::Heap::malloc_guarded`, `alloc.rs::malloc_guarded` | split | free fn is the TlsHeap entry under the token |

### `src/alloc-aligned.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_malloc_is_naturally_aligned` | `alloc_aligned.rs::malloc_is_naturally_aligned` | same |  |
| `mi_heap_malloc_guarded_aligned` | `alloc_aligned.rs::Heap::malloc_guarded_aligned`, `alloc_aligned.rs::malloc_guarded_aligned` | split | free fn is the TlsHeap entry (token + errno restore) around the Heap method |
| `mi_heap_malloc_zero_no_guarded` | `alloc_aligned.rs::Heap::malloc_zero_no_guarded` | same |  |
| `mi_heap_malloc_zero_aligned_at_overalloc` | `alloc_aligned.rs::Heap::malloc_zero_aligned_at_overalloc` | same |  |
| `mi_heap_malloc_zero_aligned_at_generic` | `alloc_aligned.rs::Heap::malloc_zero_aligned_at_generic`, `alloc_aligned.rs::malloc_aligned_slow`, `alloc_aligned.rs::malloc_aligned_slow_keep_errno` | split | alloc.rs pair: cold token entries from the default-heap fast path |
| `mi_error_bad_alignment` | `alloc_aligned.rs::Heap::malloc_zero_aligned_at_generic` | merged | inline refused(EINVAL) in Heap::malloc_zero_aligned_at_generic and os_alloc_aligned.rs::realloc_aligned_in |
| `mi_heap_malloc_zero_aligned_at` | `alloc_aligned.rs::Heap::malloc_zero_aligned_at`, `alloc_aligned.rs::aligned_at_impl` | split | alloc.rs one runs on the TLS default heap (peek via TlsHeap::pop_direct_aligned) |
| `mi_heap_malloc_aligned_at` | `alloc_aligned.rs::heap_malloc_aligned_at`, `alloc_aligned.rs::Heap::malloc_aligned_at` | same |  |
| `mi_heap_malloc_aligned` | `ffi::mi_heap_malloc_aligned` | ffi | forwards to alloc_aligned::heap_malloc_aligned_at(.., 0) |
| `mi_heap_zalloc_aligned_at` | `alloc_aligned.rs::heap_zalloc_aligned_at`, `alloc_aligned.rs::Heap::zalloc_aligned_at` | same |  |
| `mi_heap_zalloc_aligned` | `ffi::mi_heap_zalloc_aligned` | ffi | forwards to alloc_aligned::heap_zalloc_aligned_at(.., 0) |
| `mi_heap_calloc_aligned_at` | `ffi::mi_heap_calloc_aligned_at` | ffi | overflow check in ffi, then heap_zalloc_aligned_at |
| `mi_heap_calloc_aligned` | `ffi::mi_heap_calloc_aligned` | ffi |  |
| `mi_malloc_aligned_at` | `alloc_aligned.rs::malloc_aligned_at` | same |  |
| `mi_malloc_aligned` | `alloc_aligned.rs::malloc_aligned` | same |  |
| `mi_umalloc_aligned` | `ffi::mi_umalloc_aligned` | ffi |  |
| `mi_zalloc_aligned_at` | `alloc_aligned.rs::zalloc_aligned_at` | same |  |
| `mi_zalloc_aligned` | `alloc_aligned.rs::zalloc_aligned` | same |  |
| `mi_uzalloc_aligned` | `ffi::mi_uzalloc_aligned` | ffi |  |
| `mi_calloc_aligned_at` | `alloc_aligned.rs::calloc_aligned_at` | same |  |
| `mi_calloc_aligned` | `alloc_aligned.rs::calloc_aligned` | same |  |
| `mi_heap_realloc_zero_aligned_at` | `alloc_aligned.rs::realloc_aligned_in`, `alloc_aligned.rs::rezalloc_aligned_at` | split | zero=false arm (optional heap) vs zero=true arm (default heap only) |
| `mi_heap_realloc_zero_aligned` | `alloc_aligned.rs::realloc_aligned_in` | merged | into realloc_aligned_in (offset 0) |
| `mi_heap_realloc_aligned_at` | `ffi::mi_heap_realloc_aligned_at` | ffi | ffi reimplements the move itself instead of using alloc_aligned::realloc_aligned_in |
| `mi_heap_realloc_aligned` | `alloc_aligned.rs::heap_realloc_aligned`, `ffi::mi_heap_realloc_aligned` | same | ffi export goes through its own mi_heap_realloc_aligned_at, not alloc_aligned::heap_realloc_aligned |
| `mi_heap_rezalloc_aligned_at` | `ffi::mi_heap_rezalloc_aligned_at` | ffi | ffi reimplements (no alloc.rs heap rezalloc) |
| `mi_heap_rezalloc_aligned` | `ffi::mi_heap_rezalloc_aligned` | ffi |  |
| `mi_heap_recalloc_aligned_at` | `ffi::mi_heap_recalloc_aligned_at` | ffi |  |
| `mi_heap_recalloc_aligned` | `ffi::mi_heap_recalloc_aligned` | ffi |  |
| `mi_realloc_aligned_at` | `alloc_aligned.rs::realloc_aligned_at` | same |  |
| `mi_realloc_aligned` | `alloc_aligned.rs::realloc_aligned` | same |  |
| `mi_rezalloc_aligned_at` | `alloc_aligned.rs::rezalloc_aligned_at` | same |  |
| `mi_rezalloc_aligned` | `alloc_aligned.rs::rezalloc_aligned` | same |  |
| `mi_recalloc_aligned_at` | `alloc_aligned.rs::recalloc_aligned_at` | same |  |
| `mi_recalloc_aligned` | `alloc_aligned.rs::recalloc_aligned` | same |  |

### `src/alloc-posix.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_malloc_good_size` | `ffi::mi_malloc_good_size` | ffi | calls page_queue.rs::good_size |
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

### `src/alloc-override.c`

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

### `src/free.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_free_block_local` | `free.rs::Heap::free_block_local`, `raw/thread.rs::LocalFree::free`, `raw/live.rs::Freeing::push_local` | split | raw parts keep their names; LocalFree::free is the plain-page fast path |
| `_mi_page_ptr_unalign` | `raw/live.rs::LiveRef::start`, `raw/live.rs::LiveRef::unalign`, `raw/live.rs::LocalBlock::into_free` | split | raw safety layer, names kept |
| `mi_validate_block_from_ptr` | — | not-ported | debug assertion; MI_SECURE interior-pointer unalign not applied on the plain path |
| `mi_block_check_unguard` | `free.rs::block_check_unguard` | same | refuses the free when unprotect fails (upstream frees) |
| `mi_free_generic_local` | `free.rs::free_generic_local`, `free.rs::free_local_owned` | same | free_local_owned: token entry helper |
| `mi_free_generic_mt` | `free.rs::free_generic_mt` | same |  |
| `_mi_free_generic` | `free.rs::free_block` | merged | is_local dispatch done in free_block via LiveBlock::into_local |
| `mi_checked_ptr_segment` | `free.rs::debug_invalid_pointer`, `raw/live.rs::debug_foreign_pointer_guard`, `raw/live.rs::LiveBlock::from_raw` | split | alignment check, foreign-pointer assert, segment lookup split apart; no single fn |
| `mi_free_ex` | `free.rs::free_block` | kept | no pblock_size out-param; ffi::mi_ufree reads block_size first |
| `mi_free` | `free.rs::free`, `free.rs::free_inline` | same |  |
| `mi_ufree` | `ffi::mi_ufree` | ffi |  |
| `mi_free_small` | `ffi::mi_free_small` | ffi |  |
| `_mi_free_delayed_block` | `heap.rs::Heap::delayed_free_from` | merged | closure passed to DelayedList::drain in Heap::delayed_free_from |
| `mi_free_block_delayed_mt` | `raw/remote.rs::RemoteFree::publish`, `raw/remote.rs::RemoteFree::push` | split | raw safety layer, names kept |
| `mi_free_block_mt` | `free.rs::free_generic_mt` | merged | into free_generic_mt (stat, padding via free::block_free, huge reset, publish) |
| `mi_page_usable_aligned_size_of` | `free.rs::page_usable_aligned_size_of` | same | takes LiveRef, not (page, p) |
| `mi_validate_ptr_page` | `raw/live.rs::LiveRef::from_raw` | merged | segment and page lookup in LiveRef::from_raw |
| `_mi_page_usable_size` | `free.rs::page_usable_size`, `free.rs::LiveBlock::usable_size` | same | LiveBlock method is a raw-type wrapper, kept |
| `mi_usable_size` | `free.rs::usable_size` | same |  |
| `mi_free_size` | `ffi::mi_free_size` | ffi |  |
| `mi_free_size_aligned` | `ffi::mi_free_size_aligned` | ffi |  |
| `mi_free_aligned` | `ffi::mi_free_aligned` | ffi |  |
| `mi_list_contains` | `raw/block.rs::Fields::chain_holds` | merged | raw safety layer; bounded walk reports EFAULT |
| `mi_check_is_double_freex` | `raw/block.rs::PageLists::abort_if_listed`, `raw/block.rs::PageLists::abort_if_listed_at` | merged | raw safety layer; aborts instead of returning bool |
| `mi_block_could_be_double_free` | `raw/live.rs::Freeing::push_local`, `free.rs::canary_spent` | merged | prefilter is the spent padding canary, not the link-in-page test |
| `mi_check_is_double_free` | `raw/live.rs::Freeing::push_local` | merged | under MI_CHECK_DOUBLE_FREE in Freeing::push_local |
| `mi_page_decode_padding` | `free.rs::page_decode_padding` | same |  |
| `mi_page_usable_size_of` | `free.rs::page_usable_size_of` | same |  |
| `_mi_padding_shrink` | `free.rs::padding_shrink` | same |  |
| `mi_verify_padding` | `raw/bytes.rs::BlockBytes::fill_holds`, `free.rs::block_free` | merged | fill check in raw BlockBytes::fill_holds, canary check in block_free |
| `mi_check_padding` | `free.rs::block_free`, `free.rs::buffer_overflow` | merged | block_free also does debug fill and the mt padding_shrink |
| `mi_stat_free` | `free.rs::Heap::stat_free`, `stats.rs::MiStats::stat_free`, `raw/thread.rs::LocalPage::stat_free` | same |  |
| `mi_block_unguard` | `free.rs::block_check_unguard` | merged | into block_check_unguard |

### `src/heap.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_heap_visit_pages` | `heap.rs::Heap::visit_pages` | same |  |
| `mi_heap_page_is_valid` | — | not-ported | debug assertion only |
| `mi_heap_is_valid` | — | not-ported | debug assertion only |
| `mi_heap_page_collect` | `heap.rs::Heap::collect_ex` | merged | closure page_collect inside Heap::collect_ex |
| `mi_heap_page_never_delayed_free` | `heap.rs::Heap::collect_ex` | merged | Abandon arm of Heap::collect_ex (visit_pages + use_delayed_free) |
| `mi_heap_collect_ex` | `heap.rs::Heap::collect_ex` | same | stats merge and thread-data collect live in Heap::collect |
| `_mi_heap_collect_abandon` | `heap.rs::Heap::collect_abandon` | same |  |
| `mi_heap_collect` | `ffi::mi_heap_collect`, `heap.rs::heap_collect`, `heap.rs::Heap::collect` | same | deferred-free hook fired in alloc.rs before the &mut Heap exists |
| `mi_collect` | `ffi::mi_collect`, `heap.rs::collect` | same |  |
| `mi_heap_get_default` | `ffi::mi_heap_get_default`, `init.rs::heap_get_default` | same | heap_get_default widely used; also serves mi_thread_init in ffi |
| `mi_heap_is_default` | `init.rs::heap_free` | merged | inline heap_tls::get() == hb in init.rs::heap_free |
| `mi_heap_get_backing` | `ffi::mi_heap_get_backing`, `init.rs::heap_get_backing` | same |  |
| `_mi_heap_init` | `init.rs::heap_init` | same | also does _mi_tld_init when tld is null |
| `mi_heap_new_ex` | `ffi::mi_heap_new_ex`, `init.rs::create_heap`, `init.rs::heap_new_ex` | same | create_heap is the public wrapper of heap_new_ex; heap box from thread-data storage |
| `mi_heap_new_in_arena` | `ffi::mi_heap_new_in_arena` | ffi | calls init.rs::create_heap |
| `mi_heap_new` | `ffi::mi_heap_new` | ffi | calls init.rs::create_heap |
| `_mi_heap_memid_is_suitable` | `abandon.rs::Heap::segment_try_reclaim`, `abandon.rs::Heap::segment_attempt_reclaim` | merged | inlined as arena::arena_memid_is_suitable(memid, self.arena_id) at call sites |
| `_mi_heap_random_next` | `heap.rs::Heap::random_next` | same |  |
| `mi_heap_reset_pages` | `heap.rs::Heap::reset_pages` | same |  |
| `mi_heap_free` | `init.rs::heap_free` | same | thread_ends arg resets handle-owned boxes |
| `_mi_heap_by_tag` | `raw/thread.rs::init::Tld::heap_by_tag`, `abandon.rs::Heap::reclaim_target` | same | on Tld, skips destroyable heaps |
| `_mi_heap_page_destroy` | `heap.rs::Heap::destroy_pages`, `stats.rs::MiStats::stat_page_destroy` | merged | loop body of Heap::destroy_pages |
| `_mi_heap_destroy_pages` | `heap.rs::Heap::destroy_pages` | same |  |
| `mi_heap_track_block_free` | — | not-ported | valgrind/ASan block tracking (mi_track_*) |
| `mi_heap_destroy` | `ffi::mi_heap_destroy`, `init.rs::heap_destroy` | same |  |
| `_mi_heap_unsafe_destroy_all` | `init.rs::process_done` | merged | destroy_on_exit loop over the thread's heaps in process_done |
| `mi_heap_absorb` | `heap.rs::Heap::hand_over`, `heap.rs::Heap::absorb` | split | two halves for borrow split; names kept |
| `mi_heaps_are_compatible` | `init.rs::heap_delete_pages` | merged | inline tag/arena_id compare |
| `mi_heap_delete` | `ffi::mi_heap_delete`, `init.rs::heap_delete`, `init.rs::heap_delete_ex`, `init.rs::heap_delete_pages` | same |  |
| `mi_heap_set_default` | `ffi::mi_heap_set_default`, `init.rs::heap_set_default` | same |  |
| `mi_heap_of_block` | `heap.rs::with_owned_page` | merged | page walk of the heap replaces the xheap read |
| `mi_heap_contains_block` | `ffi::mi_heap_contains_block`, `heap.rs::heap_contains_block` | same | page walk, not mi_heap_of_block |
| `mi_heap_page_check_owned` | `heap.rs::heap_check_owned` | merged | closure of heap_check_owned over heap.rs::with_owned_page |
| `mi_heap_check_owned` | `ffi::mi_heap_check_owned`, `heap.rs::heap_check_owned` | same |  |
| `mi_check_owned` | `ffi::mi_check_owned`, `heap.rs::check_owned` | same |  |
| `_mi_heap_area_init` | `heap.rs::heap_area_visit_blocks` | merged | HeapArea literal in heap_area_visit_blocks |
| `mi_get_fast_divisor` | `page_queue.rs::exact_div_by_block_size` | merged | compile-time odd inverses (page.rs::odd_mod_inverse) replace magic divisor |
| `mi_fast_divide` | `page_queue.rs::exact_div_by_block_size` | kept | exact multiples of a bin size only, a different algorithm |
| `_mi_heap_area_visit_blocks` | `heap.rs::heap_area_visit_blocks`, `raw/block.rs::PageLists::mark_free` | same | also does area init and area callback (mi_heap_area_visitor) |
| `mi_heap_visit_areas_page` | `heap.rs::Heap::visit_blocks` | merged | per-page loop body of Heap::visit_blocks |
| `mi_heap_visit_areas` | `heap.rs::Heap::visit_blocks` | merged | queue walk of Heap::visit_blocks, re-finds next page if visitor freed one |
| `mi_heap_area_visitor` | `heap.rs::heap_area_visit_blocks` | merged |  |
| `mi_heap_visit_blocks` | `ffi::mi_heap_visit_blocks`, `heap.rs::Heap::visit_blocks` | same |  |
| `mi_unsafe_heap_page_is_under_utilized` | `ffi::mi_unsafe_heap_page_is_under_utilized`, `heap.rs::Heap::page_is_under_utilized` | same | drops unsafe_ (Rust fn is safe) and heap noun |

### `src/page.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_page_block_at` | `raw/block.rs::Fields::carve` | merged | address arithmetic in carve |
| `mi_page_list_count` | — | not-ported | debug assertion only |
| `mi_page_area` | `raw/page.rs::PageRef::area` | same | returns start only, no size out-param |
| `mi_page_list_is_valid` | — | not-ported | debug assertion only |
| `mi_page_is_valid_init` | — | not-ported | debug assertion only |
| `_mi_page_is_valid` | — | not-ported | debug assertion only; raw/page.rs::PageRef::debug_validate checks narrower shape |
| `_mi_page_use_delayed_free` | `raw/remote.rs::ThreadFreeWord::use_delayed_free` | same | on page's xthread_free word; noun dropped |
| `_mi_page_try_use_delayed_free` | `raw/remote.rs::ThreadFreeWord::try_use_delayed_free` | same | on page's xthread_free word; noun dropped |
| `_mi_page_thread_free_collect` | `raw/block.rs::Fields::thread_free_collect` | same |  |
| `_mi_page_free_collect` | `raw/block.rs::PageLists::collect` | same | raw layer |
| `_mi_page_reclaim` | `page.rs::Heap::page_reclaim` | same | also mi_segment_reclaim's page loop |
| `mi_page_fresh_alloc` | `page.rs::Heap::page_fresh_alloc` | same | also does huge pages (segment_huge_page_alloc) |
| `mi_page_fresh` | `page.rs::Heap::page_fresh` | same |  |
| `_mi_heap_delayed_free_all` | `page.rs::Heap::delayed_free_all` | same |  |
| `_mi_heap_delayed_free_partial` | `page.rs::Heap::delayed_free_partial`, `heap.rs::Heap::delayed_free_from`, `raw/remote.rs::DelayedList::drain` | same |  |
| `_mi_page_unfull` | `free.rs::Heap::free_block_local` | merged | in-full arm of free_block_local |
| `mi_page_to_full` | `page.rs::Heap::page_to_full` | same |  |
| `_mi_page_abandon` | `segment.rs::segment_page_abandon`, `heap.rs::Heap::collect_ex` | same | heap-side steps in collect_ex Abandon arm |
| `_mi_page_force_abandon` | — | not-ported | no mi_segment_force_abandon; target_segments_per_thread only bounds reclaim |
| `_mi_page_free` | `page.rs::Heap::page_free`, `page.rs::Heap::retire_span` | same |  |
| `_mi_page_retire` | `page.rs::Heap::page_retire`, `page.rs::Heap::page_retire_kept`, `page.rs::Heap::retire_keep`, `raw/thread.rs::LocalPage::retire` | same | keep arm split out for the token-free free path |
| `_mi_heap_collect_retired` | `page.rs::Heap::collect_retired` | same |  |
| `mi_page_free_list_extend_secure` | `raw/block.rs::PageLists::extend_shuffled` | kept | raw layer |
| `mi_page_free_list_extend` | `raw/block.rs::PageLists::extend_in_order` | kept | raw layer |
| `mi_page_extend_free` | `page.rs::Heap::page_extend_free`, `page.rs::page_extend_free_impl` | split | page.rs part does the extend, Heap part the stats |
| `mi_page_init` | `raw/page.rs::PageRef::init`, `page.rs::Heap::page_fresh_alloc` | split | keys, area and extend done in page_fresh_alloc; names kept |
| `mi_page_is_expandable` | `page.rs::Heap::page_queue_find_free_ex` | merged | open-coded capacity < reserved |
| `mi_page_queue_find_free_ex` | `page.rs::Heap::page_queue_find_free_ex` | same |  |
| `mi_find_free_page` | `page.rs::Heap::find_free_page` | same |  |
| `_mi_deferred_free` | `options.rs::deferred_free`, `options.rs::fire_deferred` | same | fired at entry boundary, no &mut Heap live |
| `mi_register_deferred_free` | `ffi::mi_register_deferred_free`, `hooks.rs::register_deferred_free` | same |  |
| `mi_large_huge_page_alloc` | `page.rs::Heap::large_huge_page_alloc` | same |  |
| `mi_find_page` | `page.rs::Heap::find_page`, `page.rs::Heap::find_page_large` | same | find_page_large is the >MEDIUM arm with overflow check |
| `_mi_malloc_generic` | `page.rs::Heap::malloc_generic`, `page.rs::Heap::malloc_generic_inline`, `page.rs::Heap::find_page_retry`, `page.rs::out_of_memory`, `alloc.rs::malloc_generic` | same |  |

### `src/page-queue.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_page_queue_is_huge` | — | not-ported | queues indexed by bin: open-coded bin == BIN_HUGE |
| `mi_page_queue_is_full` | — | not-ported | open-coded bin == BIN_FULL |
| `mi_page_queue_is_special` | `page.rs::Heap::page_retire_kept` | merged | open-coded !in_full && bin < BIN_HUGE |
| `mi_bin` | `page_queue.rs::bin` | same |  |
| `_mi_bin` | `page_queue.rs::bin` | merged | exported wrapper of mi_bin |
| `_mi_bin_size` | `page_queue.rs::bin_size` | same |  |
| `mi_good_size` | `ffi::mi_good_size`, `page_queue.rs::good_size` | same |  |
| `mi_page_queue_contains` | — | not-ported | debug assertion only |
| `mi_heap_contains_queue` | — | not-ported | debug assertion only |
| `mi_page_is_large_or_huge` | — | not-ported | debug assertion only |
| `mi_page_bin` | `raw/page.rs::PageRef::queue_bin` | kept | raw layer; PageRef::bin is _mi_page_stats_bin |
| `_mi_page_stats_bin` | `raw/page.rs::PageRef::bin` | same | raw layer; bin stored at mi_page_init, not recomputed |
| `mi_heap_page_queue_of` | `page_queue.rs::Heap::unlink` | merged | PageRef::queue_bin then Heap::take |
| `mi_page_queue_of` | `page_queue.rs::Heap::unlink` | merged | page's heap is the receiver |
| `mi_heap_queue_first_update` | `page_queue.rs::Heap::queue_first_update`, `page_queue.rs::Heap::queue_first_update_slow` | split | inline tests + out-of-line write |
| `mi_page_queue_is_empty` | — | not-ported | open-coded q.first().is_null() |
| `mi_page_queue_remove` | `raw/page.rs::PageQueue::remove`, `page_queue.rs::Heap::take`, `page_queue.rs::Heap::unlink` | same | Heap::take adds ownership check; unlink clears IN_FULL and updates direct |
| `mi_page_queue_push` | `raw/page.rs::PageQueue::push_front`, `heap.rs::Heap::mark_queue_live`, `page_queue.rs::Heap::queue_first_update` | split | raw link op; no rename (push_back sibling) |
| `mi_page_queue_is_consistent` | — | not-ported | debug assertion only |
| `mi_page_queue_move_to_front` | `page_queue.rs::Heap::page_queue_move_to_front` | same |  |
| `mi_page_queue_enqueue_from_ex` | `page.rs::Heap::page_to_full`, `free.rs::Heap::free_block_local` | merged | Heap::take + PageQueue::push_back at both call sites |
| `mi_page_queue_enqueue_from` | `page.rs::Heap::page_to_full` | merged |  |
| `mi_page_queue_enqueue_from_full` | `free.rs::Heap::free_block_local` | merged | unfull arm |
| `_mi_page_queue_append` | `raw/page.rs::PageQueue::append`, `heap.rs::Heap::absorb` | same |  |

### `src/segment.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_commit_mask_all_set` | `segment.rs::CommitMask::all_set` | same |  |
| `mi_commit_mask_any_set` | `segment.rs::CommitMask::any_set` | same |  |
| `mi_commit_mask_create_intersect` | `segment.rs::CommitMask::create_intersect` | same | returns the intersection by value |
| `mi_commit_mask_clear` | `segment.rs::CommitMask::clear` | same |  |
| `mi_commit_mask_set` | `segment.rs::CommitMask::set` | same |  |
| `mi_commit_mask_create` | `segment.rs::CommitMask::create` | same | constructor; returns the mask instead of out-param |
| `_mi_commit_mask_committed_size` | `segment.rs::CommitMask::count` | kept | returns slices, not bytes |
| `_mi_commit_mask_next_run` | `segment.rs::CommitMask::next_run` | same |  |
| `mi_slice_start` | `segment.rs::span_mark` | merged | folded into span_mark (stores the span's area); read back via PageRef::area |
| `mi_slice_bin8` | `segment.rs::slice_bin8` | same |  |
| `mi_slice_bin` | `segment.rs::SegmentsTld::span_queue_for` | merged | the clamp to SEGMENT_BIN_MAX in SegmentsTld::span_queue_for |
| `mi_slice_index` | `segment.rs::slice_index` | same | takes seg explicitly, returns SlotIdx |
| `mi_span_queue_push` | `raw/page.rs::SpanQueue::push`, `segment.rs::SegmentsTld::push` | same | SegmentsTld::push = span_queue_for + push |
| `mi_span_queue_for` | `segment.rs::SegmentsTld::span_queue_for` | same |  |
| `mi_span_queue_delete` | `raw/page.rs::SpanQueue::remove` | kept | raw layer |
| `mi_slice_is_used` | — | merged | inlined as block_size() != 0 at each use |
| `mi_span_queue_contains` | — | not-ported | MI_DEBUG>=3 assertion only |
| `mi_segment_is_valid` | `segment.rs::segment_is_valid` | same | debug_checks only; no tld queue checks |
| `mi_segment_info_size` | — | not-ported | header is the fixed HEADER_SLICES constant |
| `_mi_segment_page_start_from_slice` | `segment.rs::page_start_offset` | kept | returns the offset only, not pointer + os_page_size |
| `_mi_segment_page_start` | `page.rs::Heap::page_fresh_alloc` | merged | inline in page_fresh_alloc via bins::page_start_offset |
| `mi_segment_calculate_slices` | `segment.rs::segment_huge_page_alloc` | merged | size arithmetic inline in segment_huge_page_alloc; Normal uses constants |
| `mi_segments_track_size` | `segment.rs::SegmentsTld::segments_track_size` | same | counts only, no size; stats done by Heap::stat_segment_* |
| `mi_segment_os_free` | `segment.rs::segment_os_free`, `segment.rs::huge_free` | same | huge_free is the Huge-segment path; map segment_map_freed_at in segment_free |
| `mi_segment_commit_mask` | `segment.rs::CommitMask::create` | merged | slice == commit unit, so no rounding: CommitMask::create at callers |
| `mi_segment_commit` | `segment.rs::segment_commit` | same |  |
| `mi_segment_ensure_committed` | `segment.rs::segment_ensure_committed` | same |  |
| `mi_segment_purge` | `segment.rs::segment_purge` | same | returns purge-call count |
| `mi_segment_schedule_purge` | `segment.rs::segment_schedule_purge` | same |  |
| `mi_segment_try_purge` | `segment.rs::segment_try_purge` | same |  |
| `_mi_segment_collect` | `heap.rs::Heap::collect_ex` | merged | calls segment_try_purge directly in collect_ex |
| `mi_segment_is_abandoned` | `raw/segment.rs::SegmentRef::is_abandoned` | same |  |
| `mi_segment_span_free` | `segment.rs::segment_span_free` | same |  |
| `mi_segment_span_add_free` | — | not-ported | commented out upstream |
| `mi_segment_span_remove_from_queue` | `segment.rs::SegmentsTld::segment_span_remove_from_queue` | same | receiver is SegmentsTld; rule gives the verbose name |
| `mi_segment_span_free_coalesce` | `segment.rs::segment_span_free_coalesce` | same |  |
| `mi_segment_span_allocate` | `segment.rs::segment_span_allocate` | same |  |
| `mi_segment_slice_split` | `segment.rs::segments_page_find_and_allocate` | merged | inline split in segments_page_find_and_allocate |
| `mi_segments_page_find_and_allocate` | `segment.rs::segments_page_find_and_allocate` | same |  |
| `mi_segment_os_alloc` | `segment.rs::segment_alloc`, `segment.rs::segment_huge_page_alloc` | merged | arena/OS reservation inline in both allocators |
| `mi_segment_alloc` | `segment.rs::segment_alloc`, `segment.rs::segment_init`, `segment.rs::segment_huge_page_alloc` | same | Normal and Huge split; segment_init writes the header |
| `mi_segment_free` | `segment.rs::segment_free` | same |  |
| `mi_segment_page_clear` | `segment.rs::segment_page_clear` | same |  |
| `_mi_segment_page_free` | `segment.rs::segment_page_free`, `page.rs::Heap::retire_span` | same | Heap::retire_span is the heap-side stats wrapper |
| `mi_segment_abandon` | `segment.rs::segment_abandon`, `segment.rs::abandon_owned`, `heap.rs::Heap::segment_abandoned` | same | publish split out to Heap::segment_abandoned / arena_abandon::remark |
| `_mi_segment_page_abandon` | `segment.rs::segment_page_abandon` | same | doc wrongly cites _mi_page_abandon; also sets IN_FULL |
| `mi_slices_start_iterate` | — | merged | span walks start at HEADER_SLICES inline |
| `mi_segment_check_free` | `abandon.rs::Heap::segment_check_free` | same |  |
| `mi_segment_reclaim` | `abandon.rs::Heap::segment_reclaim`, `segment.rs::SegmentsTld::reclaim_begin` | same |  |
| `_mi_segment_attempt_reclaim` | `abandon.rs::Heap::segment_attempt_reclaim` | same |  |
| `_mi_abandoned_reclaim_all` | `abandon.rs::Heap::abandoned_reclaim_all` | same |  |
| `segment_count_is_within_target` | `abandon.rs::Heap::segment_count_is_within_target` | same | no target out-param |
| `mi_segment_get_reclaim_tries` | `abandon.rs::segment_get_reclaim_tries` | same | takes subproc id |
| `mi_segment_try_reclaim` | `abandon.rs::Heap::segment_try_reclaim` | same | returns Reclaimed enum |
| `_mi_abandoned_collect` | `abandon.rs::Heap::abandoned_collect` | same |  |
| `mi_segment_force_abandon` | — | not-ported | target_segments_per_thread force-abandon not ported |
| `mi_segments_try_abandon_to_target` | — | not-ported | force-abandon not ported |
| `mi_segments_try_abandon` | — | not-ported | force-abandon not ported |
| `mi_collect_reduce` | `ffi::mi_collect_reduce` | ffi | plain collect(false); force-abandon not ported |
| `mi_segment_reclaim_or_alloc` | `heap.rs::Heap::segments_page_alloc` | merged | folded into Heap::segments_page_alloc (mi_segments_page_alloc) |
| `mi_segments_page_alloc` | `heap.rs::Heap::segments_page_alloc` | same | Heap method; includes reclaim_or_alloc |
| `mi_segment_huge_page_alloc` | `segment.rs::segment_huge_page_alloc`, `heap.rs::Heap::huge_page_from_segment` | same | Heap wrapper adds stats |
| `_mi_segment_huge_page_free` | — | not-ported | MI_HUGE_PAGE_ABANDON off (reset variant ported) |
| `_mi_segment_huge_page_reset` | `segment.rs::segment_huge_page_reset` | same |  |
| `_mi_segment_page_alloc` | `page.rs::Heap::page_fresh_alloc` | merged | slice sizing inline in Heap::page_fresh_alloc |
| `mi_segment_visit_page` | `heap.rs::heap_area_visit_blocks` | merged | shared with heap-page visits (owner flag) |
| `_mi_segment_visit_blocks` | `heap.rs::segment_visit_blocks` | same | lives in heap.rs; segment.rs is the natural host |

### `src/segment-map.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_segment_map_index_of` | `segment_map.rs::segment_map_index_of` | same | static flat bitmap, no on-demand parts |
| `_mi_segment_map_allocated_at` | `segment_map.rs::segment_map_allocated_at`, `segment_map.rs::register_range` | split | registers arena segments too; range form for Huge |
| `_mi_segment_map_freed_at` | `segment_map.rs::segment_map_freed_at`, `segment_map.rs::unregister_range` | split | range form for Huge |
| `_mi_segment_of` | `segment_map.rs::contains` | merged | membership bit only, no cookie check or segment return |
| `mi_is_valid_pointer` | `segment_map.rs::contains` | merged | segment map covers arena segments, no separate arena check |
| `mi_is_in_heap_region` | `alloc.rs::is_in_heap_region`, `ffi::mi_is_in_heap_region` | same | backed by segment_map::contains |
| `_mi_segment_map_unsafe_destroy` | `segment_map.rs::segment_map_unsafe_destroy` | same | static map: clears bits |

### `src/arena.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_arena_id_index` | `arena.rs::arena_id_index` | same |  |
| `mi_arena_id_create` | `arena.rs::arena_id_create` | same |  |
| `_mi_arena_id_none` | `arena.rs::ARENA_ID_NONE` | merged | constant |
| `mi_arena_id_is_suitable` | `arena.rs::arena_id_is_suitable` | same |  |
| `_mi_arena_memid_is_suitable` | `arena.rs::arena_memid_is_suitable` | same |  |
| `_mi_arena_memid_is_os_allocated` | — | not-ported | no caller upstream; MemKind match instead |
| `mi_arena_get_count` | `arena.rs::arena_get_count` | same |  |
| `mi_arena_from_index` | `arena.rs::arena_from_index` | same |  |
| `mi_block_count_of_size` | `arena.rs::block_count_of_size` | same |  |
| `mi_arena_block_size` | `arena.rs::arena_block_size` | same |  |
| `mi_arena_size` | `arena.rs::Arena::size` | same |  |
| `mi_memid_create_arena` | `arena.rs::memid_create_arena` | same |  |
| `mi_arena_memid_indices` | `arena.rs::Claim::from_raw_parts`, `arena_abandon.rs::Header::arena_block` | merged | MemKind::Arena destructured at the use sites |
| `mi_arena_static_zalloc` | `arena.rs::arena_static_zalloc` | same |  |
| `_mi_arena_meta_zalloc` | `arena.rs::arena_meta_zalloc` | same |  |
| `_mi_arena_meta_free` | — | not-ported | metadata kept for process life (racing readers) |
| `mi_arena_block_start` | `arena.rs::Arena::block_start` | same |  |
| `mi_arena_try_claim` | `arena.rs::Arena::try_claim` | same |  |
| `mi_arena_try_alloc_at` | `arena.rs::Arena::try_alloc_at` | same | returns Claim |
| `mi_arena_try_alloc_at_id` | `arena.rs::arena_try_alloc_at_id` | same |  |
| `mi_arena_try_alloc` | `arena.rs::arena_try_alloc` | same |  |
| `mi_arena_reserve` | `arena.rs::arena_reserve` | same |  |
| `_mi_arena_alloc_aligned` | `arena.rs::arena_alloc_aligned` | same | returns Claim |
| `_mi_arena_alloc` | `arena.rs::arena_alloc` | same | tests only |
| `mi_arena_area` | `arena.rs::arena_area`, `ffi::mi_arena_area` | same |  |
| `mi_arena_purge_delay` | `arena.rs::arena_purge_delay` | same |  |
| `mi_arena_purge` | `arena.rs::Blocks::purge` | same | Blocks = arena + run; arena noun dropped (doubtful) |
| `mi_arena_schedule_purge` | `arena.rs::Blocks::schedule_purge` | same | as mi_arena_purge |
| `mi_arena_purge_range` | `arena.rs::Blocks::purge_range` | same | as mi_arena_purge |
| `mi_arena_try_purge` | `arena.rs::Arena::try_purge` | same |  |
| `mi_arenas_try_purge` | `arena.rs::arenas_try_purge` | same |  |
| `_mi_arena_free` | `arena.rs::Claim::release` | kept | Claim is a safety-layer type (no rename); consumes the claim |
| `mi_arenas_unsafe_destroy` | `arena.rs::arena_unsafe_destroy_all` | merged | into arena_unsafe_destroy_all (_mi_arena_unsafe_destroy_all) |
| `_mi_arenas_collect` | `arena.rs::arenas_collect` | same |  |
| `_mi_arena_unsafe_destroy_all` | `arena.rs::arena_unsafe_destroy_all` | same | descriptors kept, slots cleared |
| `_mi_arena_contains` | `arena.rs::arena_contains` | same | tests only |
| `mi_arena_add` | `arena.rs::arena_add` | same | claims index only |
| `mi_manage_os_memory_ex2` | `arena.rs::manage_os_memory_ex2` | same |  |
| `mi_manage_os_memory_ex` | `arena.rs::manage_os_memory_ex`, `ffi::mi_manage_os_memory_ex` | same |  |
| `mi_reserve_os_memory_ex` | `arena.rs::reserve_os_memory_ex`, `ffi::mi_reserve_os_memory_ex` | same |  |
| `mi_manage_os_memory` | `arena.rs::manage_os_memory`, `ffi::mi_manage_os_memory` | same |  |
| `mi_reserve_os_memory` | `arena.rs::reserve_os_memory`, `ffi::mi_reserve_os_memory` | same |  |
| `mi_debug_show_bitmap` | `arena.rs::debug_show_bitmap` | same |  |
| `mi_debug_show_arenas` | `arena.rs::debug_show_arenas`, `ffi::mi_debug_show_arenas` | same |  |
| `mi_arenas_print` | `ffi::mi_arenas_print` | ffi | calls debug_show_arenas |
| `mi_reserve_huge_os_pages_at_ex` | `arena.rs::reserve_huge_os_pages_at_ex`, `ffi::mi_reserve_huge_os_pages_at_ex` | same | no huge OS pages: regular reservation |
| `mi_reserve_huge_os_pages_at` | `arena.rs::reserve_huge_os_pages_at`, `ffi::mi_reserve_huge_os_pages_at` | same |  |
| `mi_reserve_huge_os_pages_interleave` | `arena.rs::reserve_huge_os_pages_interleave`, `ffi::mi_reserve_huge_os_pages_interleave` | same | NUMA recorded, not matched |
| `mi_reserve_huge_os_pages` | `ffi::mi_reserve_huge_os_pages` | ffi | deprecated wrapper |

### `src/arena-abandon.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_arena_segment_os_clear_abandoned` | `arena_abandon.rs::arena_segment_os_clear_abandoned` | same |  |
| `_mi_arena_segment_clear_abandoned` | `arena_abandon.rs::arena_segment_clear_abandoned` | same | returns Option<Held> |
| `mi_arena_segment_os_mark_abandoned` | `arena_abandon.rs::arena_segment_os_mark_abandoned` | same |  |
| `_mi_arena_segment_mark_abandoned` | `arena_abandon.rs::remark`, `arena_abandon.rs::arena_segment_mark_abandoned` | split | remark is the Held-consuming entry; arena_segment_mark_abandoned the body |
| `_mi_arena_field_cursor_init` | `arena_abandon.rs::FieldCursor::new` | kept | constructor |
| `_mi_arena_field_cursor_done` | `arena_abandon.rs::FieldCursor::drop` | merged | Drop impl (trait method, no rename) |
| `mi_arena_segment_clear_abandoned_at` | `arena_abandon.rs::arena_segment_clear_abandoned_at` | same |  |
| `mi_arena_segment_clear_abandoned_next_field` | `arena_abandon.rs::FieldCursor::next_field` | same | receiver not C prefix object; rule gives verbose name |
| `mi_arena_segment_clear_abandoned_next_list` | `arena_abandon.rs::FieldCursor::next_list` | same | as next_field |
| `_mi_arena_segment_clear_abandoned_next` | `arena_abandon.rs::FieldCursor::next` | same | as next_field |
| `mi_abandoned_visit_blocks` | `arena_abandon.rs::abandoned_visit_blocks`, `ffi::mi_abandoned_visit_blocks` | same |  |

### `src/bitmap.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_bitmap_mask_` | `bitmap.rs::bitmap_mask` | same | rule gives bitmap_mask_; drop C's trailing underscore |
| `_mi_bitmap_try_find_claim_field` | `bitmap.rs::bitmap_try_find_claim_field` | same | module-path stutter (bitmap::bitmap_*) |
| `_mi_bitmap_try_find_from_claim` | `bitmap.rs::bitmap_try_find_from_claim` | same |  |
| `_mi_bitmap_try_find_from_claim_pred` | — | not-ported | no caller upstream |
| `_mi_bitmap_unclaim` | `bitmap.rs::bitmap_unclaim` | same |  |
| `_mi_bitmap_claim` | `bitmap.rs::bitmap_claim` | same | returns (all zero, any zero) tuple |
| `mi_bitmap_is_claimedx` | `bitmap.rs::bitmap_is_claimed`, `bitmap.rs::bitmap_is_any_claimed` | merged | inlined into its two callers |
| `_mi_bitmap_try_claim` | `bitmap.rs::bitmap_try_claim` | same |  |
| `_mi_bitmap_is_claimed` | `bitmap.rs::bitmap_is_claimed` | same |  |
| `_mi_bitmap_is_any_claimed` | `bitmap.rs::bitmap_is_any_claimed` | same |  |
| `mi_bitmap_try_find_claim_field_across` | `bitmap.rs::bitmap_try_find_claim_field_across`, `bitmap.rs::bitmap_try_find_claim_field_across_once` | split | retry loop + one attempt |
| `_mi_bitmap_try_find_from_claim_across` | `bitmap.rs::bitmap_try_find_from_claim_across` | same |  |
| `mi_bitmap_mask_across` | `bitmap.rs::bitmap_mask_across`, `bitmap.rs::fields_across` | same | fields_across is the Rust iterator over it |
| `_mi_bitmap_unclaim_across` | `bitmap.rs::bitmap_unclaim_across` | same |  |
| `_mi_bitmap_claim_across` | `bitmap.rs::bitmap_claim_across` | same |  |
| `mi_bitmap_is_claimedx_across` | `bitmap.rs::bitmap_is_claimed_across` | merged | into bitmap_is_claimed_across, which returns (all, count) |
| `_mi_bitmap_is_claimed_across` | `bitmap.rs::bitmap_is_claimed_across` | same | returns (all, already_set) |
| `_mi_bitmap_is_any_claimed_across` | `bitmap.rs::bitmap_is_any_claimed_across` | same |  |

### `src/bitmap.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_bitmap_index_create_ex` | `bitmap.rs::BitmapIndex::create` | merged | same arithmetic; only the assert differs |
| `mi_bitmap_index_create` | `bitmap.rs::BitmapIndex::create` | same |  |
| `mi_bitmap_index_create_from_bit` | `bitmap.rs::BitmapIndex::from_bit` | same | from_bit is idiomatic; rename debatable |
| `mi_bitmap_index_field` | `bitmap.rs::BitmapIndex::field` | same |  |
| `mi_bitmap_index_bit_in_field` | `bitmap.rs::BitmapIndex::bit_in_field` | same |  |
| `mi_bitmap_index_bit` | `bitmap.rs::BitmapIndex::bit` | same |  |

### `src/os.c`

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

### `src/init.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_thread_id` | `init.rs::thread_id` | same | address of the TLS slot |
| `mi_heap_guarded_set_sample_rate` | `ffi::mi_heap_guarded_set_sample_rate`, `heap.rs::Heap::guarded_set_sample_rate` | same |  |
| `mi_heap_guarded_set_size_bound` | `ffi::mi_heap_guarded_set_size_bound`, `heap.rs::Heap::guarded_set_size_bound` | same |  |
| `_mi_heap_guarded_init` | `init.rs::heap_init` | merged | MI_GUARDED tail of heap_init |
| `mi_heap_main_init` | `init.rs::heap_main_init` | same | main heap is OS thread data, not a static |
| `_mi_heap_main_get` | `init.rs::heap_main_init` | merged | heap_main_init returns the main heap |
| `mi_subproc_main` | `ffi::mi_subproc_main`, `init.rs::subproc_main` | same | ids, not pointers |
| `mi_subproc_new` | `ffi::mi_subproc_new`, `init.rs::subproc_new` | same | fixed SUBPROCS table |
| `_mi_subproc_from_id` | `arena_abandon.rs::subproc_from_id` | same |  |
| `mi_subproc_delete` | `ffi::mi_subproc_delete`, `init.rs::subproc_delete` | same |  |
| `mi_subproc_add_current_thread` | `ffi::mi_subproc_add_current_thread`, `init.rs::subproc_add_current_thread` | same |  |
| `mi_thread_data_t` | `init.rs::ThreadData` | same |  |
| `mi_thread_data_zalloc` | `init.rs::thread_data_alloc` | kept | does not zero a cached block; the caller initializes it |
| `mi_thread_data_free` | `init.rs::thread_data_free` | same |  |
| `_mi_thread_data_collect` | `init.rs::thread_data_collect` | same |  |
| `_mi_thread_heap_init` | `init.rs::thread_heap_init`, `init.rs::backing_heap_new` | same | backing_heap_new is the tld+heap init arm |
| `_mi_tld_init` | `init.rs::heap_init`, `init.rs::backing_heap_new` | merged | null-tld arm of heap_init |
| `_mi_thread_heap_done` | `init.rs::thread_done_heap` | merged |  |
| `mi_process_setup_auto_thread_done` | `init.rs::done_slot` | merged | TLS key made lazily in done_slot, first used in process_init |
| `_mi_is_main_thread` | `init.rs::is_main_thread` | same |  |
| `_mi_current_thread_count` | `init.rs::current_thread_count` | same |  |
| `mi_thread_init` | `ffi::mi_thread_init`, `init.rs::thread_init` | same | ffi export calls heap_get_default, which calls thread_init |
| `mi_thread_done` | `ffi::mi_thread_done`, `init.rs::thread_done` | same |  |
| `_mi_thread_done` | `init.rs::thread_done_heap`, `init.rs::thread_done_cb` | kept | thread_done is mi_thread_done's port |
| `_mi_heap_set_default_direct` | `init.rs::heap_set_default_direct` | same |  |
| `mi_thread_set_in_threadpool` | `ffi::mi_thread_set_in_threadpool` | ffi | no-op |
| `_mi_preloading` | — | not-ported | no preload-phase flag; static empty heap needs none |
| `mi_is_redirected` | `ffi::mi_is_redirected` | ffi | always false: no Windows redirection |
| `_mi_auto_process_init` | `init.rs::auto_process_init` | same |  |
| `mi_detect_cpu_features` | — | not-ported | x64 FSRM/ERMS memcpy dispatch; core memcpy used |
| `mi_process_init_once` | `init.rs::process_init_once` | same |  |
| `mi_process_init` | `ffi::mi_process_init`, `init.rs::process_init` | same |  |
| `mi_process_done_once` | `init.rs::process_done` | merged | PROCESS_DONE flag in process_done |
| `mi_process_done` | `ffi::mi_process_done`, `init.rs::process_done` | same |  |
| `_mi_auto_process_done` | `init.rs::auto_process_done` | same |  |

### `src/options.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_version` | `lib.rs::version`, `ffi::mi_version` | same |  |
| `mi_option_has_size_in_kib` | `options.rs::env::option_has_size_in_kib` | same |  |
| `_mi_options_init` | `init.rs::process_init`, `options.rs::guarded_init` | merged | env pass is lazy (ensure_init_slow); guarded_init + print called from process_init |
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
| `mi_out_stderr` | `options.rs::out_fmt_at` | merged | stderr fallback of out_fmt_at via prim::write_stderr |
| `mi_out_buf` | — | not-ported | no early-output buffer; stderr written directly |
| `mi_out_buf_flush` | — | not-ported | no early-output buffer |
| `mi_out_buf_stderr` | — | not-ported | no early-output buffer |
| `mi_out_get_default` | `options.rs::out_fmt_at` | merged | hook-or-stderr choice inline in out_fmt_at |
| `mi_register_output` | `hooks.rs::register_output`, `ffi::mi_register_output` | same |  |
| `mi_add_stderr_output` | — | not-ported | no early-output buffer to flush |
| `mi_recurse_enter_prim` | `options.rs::out_fmt_at` | merged | IN_OUTPUT thread-local guard |
| `mi_recurse_exit_prim` | `options.rs::out_fmt_at` | merged | HookExit clears IN_OUTPUT |
| `mi_recurse_enter` | `options.rs::out_fmt_at` | merged | IN_OUTPUT thread-local guard |
| `mi_recurse_exit` | `options.rs::out_fmt_at` | merged | HookExit clears IN_OUTPUT |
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

### `src/stats.c`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_is_in_main` | — | not-ported | main stats are a distinct type (MainStats) |
| `mi_stat_update` | `stats.rs::StatCount::update`, `stats.rs::MainCount::update` | split | thread-local vs atomic main |
| `_mi_stat_counter_increase` | `stats.rs::StatCounter::increase`, `stats.rs::MainCounter::increase` | split |  |
| `_mi_stat_increase` | `stats.rs::StatCount::increase`, `stats.rs::MainCount::increase` | split |  |
| `_mi_stat_decrease` | `stats.rs::StatCount::decrease`, `stats.rs::MainCount::decrease` | split |  |
| `mi_stat_adjust` | `stats.rs::StatCount::adjust_decrease` | merged | only the decrease direction exists |
| `_mi_stat_adjust_decrease` | `stats.rs::StatCount::adjust_decrease` | same |  |
| `mi_stat_count_add_mt` | `stats.rs::StatCount::add`, `stats.rs::MainCount::add` | split | only MainCount::add is atomic; _mt dropped |
| `mi_stat_counter_add_mt` | `stats.rs::StatCounter::add`, `stats.rs::MainCounter::add` | split |  |
| `mi_stats_add` | `stats.rs::MiStats::add`, `stats.rs::MainStats::add` | split |  |
| `mi_printf_amount` | `stats.rs::printf_amount` | same | returns the text instead of printing |
| `mi_print_amount` | `stats.rs::print_amount` | same |  |
| `mi_print_count` | `stats.rs::print_count` | same |  |
| `mi_stat_print_ex` | `stats.rs::stat_print_ex` | same |  |
| `mi_stat_print` | `stats.rs::stat_print` | same |  |
| `mi_stat_total_print` | `stats.rs::stats_print` | merged | inlined in stats.rs::stats_print |
| `mi_stat_counter_print` | `stats.rs::stat_counter_print` | same |  |
| `mi_stat_counter_print_size` | `stats.rs::stat_counter_print_size` | same |  |
| `mi_stat_average_print` | `stats.rs::stats_print` | merged | inlined in stats.rs::stats_print |
| `mi_print_header` | `stats.rs::print_header` | same |  |
| `mi_stats_print_bins` | `stats.rs::stats_print_bins` | same |  |
| `mi_buffered_flush` | `stats.rs::Buffered::flush` | same |  |
| `mi_buffered_out` | `stats.rs::Buffered::write_str` | merged | fmt::Write::write_str impl; trait name fixed |
| `_mi_stats_print` | `stats.rs::stats_print` | same |  |
| `mi_stats_get_default` | `stats.rs::with_default` | kept | closure over the default heap stats, not a pointer |
| `mi_stats_merge_from` | `stats.rs::stats_merge_from` | same |  |
| `mi_stats_reset` | `stats.rs::stats_reset`, `ffi::mi_stats_reset` | same | re-exported via capi::stats |
| `mi_stats_merge` | `stats.rs::stats_merge`, `ffi::mi_stats_merge` | same |  |
| `_mi_stats_merge_thread` | `stats.rs::stats_merge_from` | merged | into stats.rs::stats_merge_from |
| `_mi_stats_done` | `stats.rs::stats_merge_from` | merged | into stats.rs::stats_merge_from |
| `mi_stats_print_out` | `stats.rs::stats_print_out`, `ffi::mi_stats_print_out` | same |  |
| `mi_stats_print` | `ffi::mi_stats_print` | ffi | calls stats.rs::stats_print_out(None) |
| `mi_thread_stats_print_out` | `stats.rs::thread_stats_print_out`, `ffi::mi_thread_stats_print_out` | same |  |
| `_mi_clock_now` | `segment.rs::clock_now`, `stats.rs::clock_now` | same | duplicated (i64 vs usize); dedupe into one |
| `_mi_clock_start` | — | not-ported | no timing of verbose operations |
| `_mi_clock_end` | — | not-ported | no timing of verbose operations |
| `mi_process_info` | `stats.rs::process_info`, `ffi::mi_process_info` | same | returns a tuple |
| `mi_stats_get` | `stats.rs::stats_get`, `ffi::mi_stats_get` | same |  |
| `mi_heap_buf_expand` | — | rust-core | core::fmt::Write sink |
| `mi_heap_buf_print` | — | rust-core | core::fmt::Write sink |
| `mi_heap_buf_print_count_bin` | `stats.rs::write_json` | merged | bins loop of write_json |
| `mi_heap_buf_print_count` | `stats.rs::StatCount::write_json` | merged | into StatCount::write_json |
| `mi_heap_buf_print_count_value` | `stats.rs::StatCount::write_json` | merged | into StatCount::write_json |
| `mi_heap_buf_print_value` | `stats.rs::write_json` | merged | writeln! in write_json |
| `mi_heap_buf_print_size` | `stats.rs::write_json` | merged | writeln! in write_json |
| `mi_heap_buf_print_counter_value` | `stats.rs::StatCounter::write_json` | merged | into StatCounter::write_json |
| `mi_stats_get_json` | `ffi::mi_stats_get_json`, `stats.rs::write_json` | ffi | text built by stats.rs::write_json |

### `src/random.c`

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

### `src/libc.c`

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
| `_mi_atomic_once_enter` | `init.rs::process_init` | rust-core | AtomicBool swap; other threads do not block until init ends |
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
| `mi_pthread_done` | `init.rs::thread_done_cb` | merged | TLS dtor passed to TlsSlot::new |
| `_mi_prim_thread_init_auto_done` | `init.rs::done_slot`, `prim/unix.rs::tls_new` | merged | key created lazily in init.rs::done_slot |
| `_mi_prim_thread_done_auto_done` | — | not-ported | TLS key deliberately kept at process_done |
| `_mi_prim_thread_associate_default_heap` | `init.rs::heap_set_default_direct` | merged | done_slot().set in heap_set_default_direct |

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
| `mi_win_main` | `init.rs::auto_process_init` | merged | .CRT$XCU initializer; thread exit via FlsAlloc dtor |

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

### `include/mimalloc.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_heap_area_t` | `heap.rs::HeapArea` | same | Rust adds heap_tag |
| `mi_arena_id_t` | `types.rs::ArenaId` | same | type alias i32 |

### `include/mimalloc/prim.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_prim_tls_slot` | — | not-ported | default heap is a Rust thread_local (init.rs heap_tls) |
| `mi_prim_tls_slot_set` | — | not-ported | default heap is a Rust thread_local (init.rs heap_tls) |
| `_mi_prim_thread_id` | `prim/mod.rs::prim_thread_id`, `prim/unix.rs::prim_thread_id`, `prim/windows.rs::prim_thread_id`, `prim/wasm.rs::prim_thread_id` | same | tooling only; core uses init.rs::thread_id (TLS address, = _mi_thread_id) |
| `mi_prim_get_default_heap` | `init.rs::prim_get_default_heap` | same | may return the empty sentinel, as upstream |
| `mi_prim_tls_pthread_heap_slot` | — | not-ported | no pthread-key default heap mode |

### `include/mimalloc/internal.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `_mi_is_power_of_two` | — | rust-core | usize::is_power_of_two |
| `mi_alignment_is_valid` | — | rust-core | is_power_of_two / bins::is_aligned_to at call sites |
| `_mi_is_aligned` | `types.rs::is_aligned_to` | kept | also rejects non-power-of-two align |
| `_mi_align_up` | `alloc.rs::align_up`, `prim/mod.rs::align_up` | same |  |
| `_mi_align_up_ptr` | — | rust-core | open-coded with ptr::with_addr / align_up |
| `_mi_align_down` | — | rust-core | open-coded mask |
| `_mi_align_down_ptr` | — | rust-core | open-coded mask |
| `_mi_divide_up` | — | rust-core | usize::div_ceil |
| `_mi_clamp` | — | rust-core | Ord::clamp |
| `mi_mem_is_zero` | — | not-ported | debug assertion only |
| `_mi_wsize_from_size` | `types.rs::wsize_from_size` | same |  |
| `mi_mul_overflow` | — | rust-core | usize::checked_mul |
| `mi_count_size_overflow` | `alloc.rs::overflowed` | merged | checked_mul at call sites + overflowed() report |
| `mi_heap_is_backing` | `init.rs::is_main_backing`, `init.rs::heap_free` | merged | open-coded hb == tld.heap_backing |
| `mi_heap_is_initialized` | `init.rs::heap_is_initialized`, `raw/thread.rs::TlsHeap::initialized` | same |  |
| `_mi_ptr_cookie` | — | not-ported | no segment/heap cookie; segment_map and debug_checks validate pointers |
| `_mi_heap_get_free_small_page` | `raw/thread.rs::TlsHeap::direct` | kept | raw layer |
| `_mi_ptr_segment` | `segment.rs::ptr_segment` | same | two cfg variants (mask / wasm segment_map) |
| `mi_slice_to_page` | — | not-ported | slice and page share one slot type (Page/PageRef) |
| `mi_page_to_slice` | — | not-ported | slice and page share one slot type (Page/PageRef) |
| `_mi_page_segment` | `raw/page.rs::PageRef::segment`, `raw/live.rs::LiveRef::segment` | same |  |
| `mi_slice_first` | `raw/segment.rs::slice_owner`, `raw/segment.rs::SegmentRef::owner` | merged | owner table replaces slice_offset back-pointer; may return null |
| `_mi_segment_page_of` | `raw/segment.rs::segment_page_of` | same | raw free fn, plainly the function |
| `mi_page_start` | `raw/page.rs::PageRef::area` | kept | raw layer; also mi_page_area |
| `_mi_ptr_page` | `raw/live.rs::LiveRef::page`, `raw/live.rs::LiveBlock::page` | merged | ptr_segment + raw/segment.rs::segment_page_of |
| `mi_page_block_size` | `raw/page.rs::PageRef::block_size`, `raw/live.rs::LiveRef::block_size`, `raw/bytes.rs::BlockBytes::size` | same |  |
| `mi_page_is_huge` | `raw/bytes.rs::BlockBytes::huge` | same | raw layer; elsewhere open-coded SegmentKind::Huge / BIN_HUGE |
| `mi_page_usable_block_size` | `raw/bytes.rs::BlockBytes::usable`, `raw/bytes.rs::PaddingView::usable` | kept | raw layer |
| `mi_segment_size` | `raw/segment.rs::SegmentRef::segment_slices` | merged | open-coded segment_slices() * SEGMENT_SLICE_SIZE |
| `mi_segment_end` | — | not-ported | open-coded where needed |
| `mi_page_thread_free` | `raw/block.rs::Fields::thread_free_head` | kept | raw layer |
| `mi_page_thread_free_flag` | `page.rs::ThreadFree::delayed` | merged | ThreadFree(word).delayed() |
| `mi_page_heap` | `raw/page.rs::PageRef::xheap`, `raw/thread.rs::LocalPage::owner_box` | kept | raw layer; xheap names the heap's DelayedList |
| `mi_page_set_heap` | `raw/page.rs::PageRef::rehome`, `raw/remote.rs::HeapLink::set_heap` | same | raw layer; rehome also waits out DelayedFreeing |
| `mi_tf_block` | `page.rs::ThreadFree::block` | same |  |
| `mi_tf_delayed` | `page.rs::ThreadFree::delayed` | same |  |
| `mi_tf_make` | `page.rs::ThreadFree` | merged | tuple constructor ThreadFree(block or delayed bits) |
| `mi_tf_set_delayed` | `page.rs::ThreadFree::set_delayed` | same |  |
| `mi_tf_set_block` | `page.rs::ThreadFree::set_block` | same |  |
| `mi_page_all_free` | `raw/block.rs::PageLists::all_free` | same |  |
| `mi_page_has_any_available` | `abandon.rs::Heap::segment_check_free` | merged | open-coded used < reserved |
| `mi_page_immediate_available` | `raw/page.rs::PageRef::free_is_empty` | kept | raw layer; negated form |
| `mi_page_is_mostly_used` | `page.rs::Heap::page_queue_find_free_ex` | merged | open-coded reserved - used > reserved / 8 |
| `mi_page_queue` | `heap.rs::Heap::queue_at` | merged | queue_at(bins::bin(size)) |
| `mi_page_is_in_full` | `raw/page.rs::PageRef::in_full` | same | raw layer |
| `mi_page_set_in_full` | `page.rs::Heap::page_to_full`, `page_queue.rs::Heap::unlink` | merged | flags fetch_or/fetch_and IN_FULL |
| `mi_page_has_aligned` | `alloc.rs` | merged | flags & pflags::HAS_ALIGNED at free/usable-size call sites |
| `mi_page_set_has_aligned` | `alloc.rs`, `page.rs::Heap::page_retire` | merged | flags fetch_or/fetch_and HAS_ALIGNED |
| `mi_block_ptr_is_guarded` | `free.rs::block_ptr_is_guarded` | same |  |
| `mi_heap_malloc_use_guarded` | `alloc.rs::use_guarded`, `heap.rs::Heap::malloc_use_guarded` | split | raw TlsHeap form in alloc.rs, &mut Heap form in heap.rs |
| `mi_is_in_same_segment` | — | not-ported | unused upstream |
| `mi_is_in_same_page` | `raw/block.rs::Fields::in_page` | kept | raw layer |
| `mi_rotl` | — | rust-core | usize::rotate_left |
| `mi_rotr` | — | rust-core | usize::rotate_right |
| `mi_ptr_decode` | `page.rs::ptr_decode` | same |  |
| `mi_ptr_encode` | `page.rs::ptr_encode` | same |  |
| `mi_ptr_encode_canary` | `page.rs::ptr_encode_canary` | same |  |
| `mi_block_nextx` | `page.rs::link_decode`, `page.rs::PageKey::decode` | merged | decode half only; the load is the caller's |
| `mi_block_set_nextx` | `page.rs::link_encode`, `raw/block.rs::FreeBlock::set_link` | merged | encode half; store in FreeBlock::set_link |
| `mi_block_next` | `raw/block.rs::Fields::next_of`, `raw/remote.rs::DelayedList::next_of`, `page.rs::corrupted_free_list` | kept | raw layer; checked decode |
| `mi_block_set_next` | `raw/block.rs::FreeBlock::set_link` | kept | raw layer |
| `mi_commit_mask_create_empty` | `segment.rs::CommitMask::EMPTY` | kept | associated constant |
| `mi_commit_mask_create_full` | `segment.rs::CommitMask::FULL` | kept | associated constant |
| `mi_commit_mask_is_empty` | `segment.rs::CommitMask::is_empty` | same |  |
| `mi_commit_mask_is_full` | `segment.rs::CommitMask::is_full` | same |  |
| `_mi_memid_create` | `types.rs::MemId::create` | same |  |
| `_mi_memid_none` | `types.rs::MemId::none` | same |  |
| `_mi_memid_create_os` | `types.rs::MemId::create` | merged | MemId::create(MemKind::Os{base,size}) at arena.rs call sites |
| `_mi_random_shuffle` | `random.rs::random_shuffle` | same | module path already says random |
| `mi_clz` | — | rust-core | usize::leading_zeros |
| `mi_ctz` | — | rust-core | usize::trailing_zeros |
| `mi_ctz_generic32` | — | rust-core | usize::trailing_zeros |
| `mi_clz_generic32` | — | rust-core | usize::leading_zeros |
| `mi_bsr` | — | rust-core | usize::ilog2 / leading_zeros |
| `mi_popcount` | — | rust-core | usize::count_ones |
| `_mi_memcpy` | — | rust-core | ptr::copy_nonoverlapping |
| `_mi_memzero` | — | rust-core | ptr::write_bytes |
| `_mi_memcpy_aligned` | — | rust-core | ptr::copy_nonoverlapping |
| `_mi_memzero_aligned` | — | rust-core | ptr::write_bytes |

### `include/mimalloc/types.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_encoded_t` | — | rust-core | plain usize |
| `mi_threadid_t` | — | rust-core | plain usize (init.rs::thread_id) |
| `mi_block_t` | `page.rs::Block`, `raw/block.rs::FreeBlock` | same | struct; FreeBlock is the owning raw handle |
| `mi_delayed_t` | `page.rs::Delayed` | same | enum |
| `mi_page_flags_t` | `page.rs::pflags` | same | u8 bit constants in mod pflags |
| `mi_thread_free_t` | `page.rs::ThreadFree`, `raw/remote.rs::ThreadFreeWord` | same | value type + atomic word |
| `mi_page_t` | `page.rs::Page`, `raw/page.rs::PageRef` | same | struct; PageRef is the raw view |
| `mi_page_kind_t` | — | not-ported | span size from block size; only SegmentKind kept |
| `mi_segment_kind_t` | `segment.rs::SegmentKind` | same | enum |
| `mi_commit_mask_t` | `segment.rs::CommitMask` | same |  |
| `mi_slice_t` | `page.rs::Page` | same | typedef alias of mi_page_t, same in Rust |
| `mi_memkind_t` | `types.rs::MemKind` | same | enum with the memid info as variant fields |
| `mi_memkind_is_os` | — | rust-core | matches!(kind, MemKind::Os{..}) |
| `mi_memid_os_info_t` | `types.rs::MemKind` | merged | fields of MemKind::Os |
| `mi_memid_arena_info_t` | `types.rs::MemKind` | merged | fields of MemKind::Arena |
| `mi_memid_t` | `types.rs::MemId` | same |  |
| `mi_segment_t` | `segment.rs::Segment`, `raw/segment.rs::SegmentRef` | same | struct; SegmentRef is the raw view |
| `mi_page_queue_t` | `raw/page.rs::PageQueue` | same |  |
| `mi_random_ctx_t` | `random.rs::RandomCtx` | same | ChaCha20 |
| `mi_padding_t` | `raw/bytes.rs::PaddingView`, `raw/bytes.rs::BlockBytes` | kept | no struct; raw view over canary/delta words |
| `mi_heap_t` | `heap.rs::Heap`, `init.rs::HeapBox` | split | owner-only state in Heap; delayed list, tld, tag, next in HeapBox |
| `mi_subproc_t` | `arena_abandon.rs::Subproc` | same | fixed SUBPROCS table, id-addressed |
| `mi_span_queue_t` | `raw/page.rs::SpanQueue` | same |  |
| `mi_segments_tld_t` | `segment.rs::SegmentsTld` | same |  |
| `mi_tld_t` | `init.rs::Tld` | same |  |

### `include/mimalloc/atomic.h`

| Upstream | Rust | Status | Note |
| --- | --- | --- | --- |
| `mi_atomic_addi64_relaxed` | — | rust-core | core::sync::atomic |
| `mi_atomic_void_addi64_relaxed` | — | rust-core | core::sync::atomic |
| `mi_atomic_maxi64_relaxed` | — | rust-core | AtomicI64::fetch_max |
| `mi_atomic_fetch_add_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_fetch_sub_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_fetch_and_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_fetch_or_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_compare_exchange_strong_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_compare_exchange_weak_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_exchange_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_load_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_store_explicit` | — | rust-core | core::sync::atomic |
| `mi_atomic_loadi64_explicit` | `options.rs::split64::AtomicI64::load` | rust-core | core atomics; split64 emulates 64-bit atomics on 32-bit |
| `mi_atomic_storei64_explicit` | `options.rs::split64::AtomicI64::store` | rust-core | core atomics; split64 emulates 64-bit atomics on 32-bit |
| `mi_atomic_addi64_acq_rel` | — | rust-core | core::sync::atomic |
| `mi_atomic_casi64_strong_acq_rel` | — | rust-core | core::sync::atomic |
| `mi_atomic_addi` | — | rust-core | core::sync::atomic |
| `mi_atomic_subi` | — | rust-core | core::sync::atomic |
| `mi_atomic_yield` | — | rust-core | core::hint::spin_loop |
| `mi_sleep0` | — | rust-core | std::thread::yield_now (fork.rs) |
| `mi_atomic_yield_sleep` | — | not-ported | no spin-then-sleep backoff |
| `mi_lock_try_acquire` | `arena_abandon.rs::Lock::try_acquire` | same | spin lock, not SRWLOCK/pthread mutex |
| `mi_lock_acquire` | `arena_abandon.rs::Lock::acquire` | same |  |
| `mi_lock_release` | `arena_abandon.rs::Lock::release` | same |  |
| `mi_lock_init` | `arena_abandon.rs::Lock::new` | merged | const constructor |
| `mi_lock_done` | — | not-ported | spin lock needs no teardown |

### Rust only

Items with no upstream counterpart: the safety layer, the token, the backends and the hardening.

| Rust | Note |
| --- | --- |
| `abandon.rs::Heap::on_heap` | run a closure on this or another heap of the thread |
| `abandon.rs::Heap::reclaim_abandoned_page` | local free into a page abandoned with its heap |
| `abandon.rs::Heap::reclaim_target` | _mi_heap_by_tag for reclaim, with destroyable-heap fallback |
| `abandon.rs::Heap::segment_remark` | purge then re-publish an unreclaimed held segment |
| `abandon.rs::reclaim_on_free` | option accessor abandoned_reclaim_on_free |
| `alloc.rs::Home::target` | default or thread heap target of a moving realloc |
| `alloc.rs::LiveBlock::zero` | zero a range of a held block, cut at usable size |
| `alloc.rs::Target::malloc` | allocation for a moving realloc by target kind |
| `alloc.rs::alloc_entry` | token entry wrapper for an allocation on a ThreadHeap |
| `alloc.rs::heap_malloc_fast` | heap_malloc with inline fast path for rs_alloc_api |
| `alloc.rs::heap_of` | mi_heap_t* to ThreadHeap with owner-thread debug check |
| `alloc.rs::heap_zalloc_fast` | heap_zalloc with inline fast path for rs_alloc_api |
| `alloc.rs::no_heap` | ENOMEM when the thread heap cannot be created |
| `alloc.rs::realloc_fits` | shared in-place test, also used by the ffi heap realloc exports |
| `alloc.rs::realloc_live` | realloc on Option<LiveBlock> |
| `alloc.rs::refused` | report an error and return null |
| `alloc.rs::stat_realloc` | debug-only realloc in-place/moved counters |
| `alloc.rs::stats` | per-thread heap counter snapshot for tests and gates |
| `alloc.rs::with_heap` | run a closure on the thread heap under the token |
| `alloc_aligned.rs::malloc_aligned_keep_errno` | posix_memalign variant preserving errno |
| `api.rs::HeapHandle::collect` | public API (not renamable): mi_heap_collect |
| `api.rs::HeapHandle::contains` | public API (not renamable): mi_heap_contains_block |
| `api.rs::HeapHandle::drop` | trait method: mi_heap_destroy or mi_heap_delete |
| `api.rs::HeapHandle::malloc` | public API (not renamable): mi_heap_malloc |
| `api.rs::HeapHandle::malloc_aligned` | public API (not renamable): mi_heap_malloc_aligned |
| `api.rs::HeapHandle::new` | public API (not renamable): mi_heap_new |
| `api.rs::HeapHandle::realloc` | public API (not renamable): mi_heap_realloc |
| `api.rs::HeapHandle::realloc_aligned` | public API (not renamable): mi_heap_realloc_aligned |
| `api.rs::HeapHandle::zalloc` | public API (not renamable): mi_heap_zalloc |
| `api.rs::HeapHandle::zalloc_aligned` | public API (not renamable): mi_heap_zalloc_aligned |
| `arena.rs::Arena::try_claim_at` | claim a run at a given index (adoption) |
| `arena.rs::AtomicMsecs::new`, `arena.rs::AtomicMsecs::load`, `arena.rs::AtomicMsecs::store`, `arena.rs::AtomicMsecs::compare_exchange` | AtomicI64 shim for targets without 64-bit atomics |
| `arena.rs::Blocks::sub`, `arena.rs::Blocks::range` | bounded sub-runs/ranges of an arena run |
| `arena.rs::Claim::arena`, `arena.rs::Claim::os`, `arena.rs::Claim::ptr`, `arena.rs::Claim::size`, `arena.rs::Claim::memid`, `arena.rs::Claim::range`, `arena.rs::Claim::into_raw_parts`, `arena.rs::Claim::from_raw_parts` | ownership token for arena/OS memory |
| `arena.rs::Run::blocks`, `arena.rs::Run::unclaim` | claimed run handle |
| `arena.rs::State::of` | memid flags of a Claim |
| `arena.rs::adopt_os_block` | wasm: freed OS blocks become arena blocks |
| `arena.rs::arena_meta` | allocate an arena's bitmaps |
| `arena.rs::fork_lock`, `arena.rs::fork_unlock` | hold purge guard across fork |
| `arena.rs::overlaps_arena` | refuse managed memory overlapping an arena |
| `arena.rs::run_bytes` | checked run address arithmetic, Kani-proved |
| `arena_abandon.rs::Header::of`, `arena_abandon.rs::Header::thread_id`, `arena_abandon.rs::Header::subproc_id`, `arena_abandon.rs::Header::memid`, `arena_abandon.rs::Header::subproc`, `arena_abandon.rs::Header::arena_block`, `arena_abandon.rs::header` | typed view of a segment header for abandon/reclaim |
| `arena_abandon.rs::Held::from_owned`, `arena_abandon.rs::Held::seg`, `arena_abandon.rs::Held::header`, `arena_abandon.rs::Held::memid`, `arena_abandon.rs::Held::used_pages`, `arena_abandon.rs::Held::visit`, `arena_abandon.rs::Held::take` | right to a cleared abandoned segment |
| `arena_abandon.rs::Hold::seg`, `arena_abandon.rs::Taken::seg` | hold trait over Held/Taken |
| `arena_abandon.rs::Remark::drop` | re-mark a held segment on drop |
| `arena_abandon.rs::SegAbandon::new` | abandon fields of a segment header |
| `arena_abandon.rs::Subproc::os_list_is_empty` | locked emptiness check of abandoned OS list |
| `arena_abandon.rs::abandoned_fork_lock`, `arena_abandon.rs::abandoned_fork_unlock`, `arena_abandon.rs::abandoned_fork_child_reset` | abandon locks across fork |
| `bitmap.rs::count_rollback` | arena_rollback_count stat |
| `fork.rs::child` | atfork child handler: reset locks and RNGs |
| `fork.rs::parent` | atfork parent handler |
| `fork.rs::prepare` | atfork prepare: take allocator locks |
| `fork.rs::register_once` | pthread_atfork registration (no upstream atfork in 2.4.5) |
| `fork.rs::release` | release locks in reverse order |
| `free.rs::Heap::stat_free` | debug work-parity counter |
| `free.rs::LiveBlock::free` | out-of-line free of a held block |
| `free.rs::canary_restore` | restore canary after a cross-thread free |
| `free.rs::canary_spent` | padding canary state check for delayed frees |
| `free.rs::double_free_abort` | abort on detected double free |
| `free.rs::free_orphan` | local free into a heapless (abandoned-in-place) page: reclaim it first |
| `heap.rs::Heap::delayed_ptr` | field accessor |
| `heap.rs::Heap::direct` | direct table accessor for inspection |
| `heap.rs::Heap::find_queued` | first queued page matching a predicate (owned-block lookup) |
| `heap.rs::Heap::front` | queue front within a release region |
| `heap.rs::Heap::guarded_count` | field accessor |
| `heap.rs::Heap::mark_queue_live` | queues_live bitmap for the collect sweep |
| `heap.rs::Heap::new` | const-init heap (static bootstrap, upstream _mi_heap_empty static) |
| `heap.rs::Heap::pages` | field accessor |
| `heap.rs::Heap::queue_at` | abort-checked queue index (no panic) |
| `heap.rs::Heap::rng_mut` | field accessor |
| `heap.rs::Heap::segs` | heap->tld->segments accessor |
| `heap.rs::Heap::stat_alloc` | debug work-parity counter |
| `heap.rs::Heap::stat_alloc_fast` | debug work-parity counter |
| `heap.rs::Heap::stat_extended` | debug work-parity counter |
| `heap.rs::Heap::stat_searched` | debug work-parity counter |
| `heap.rs::Heap::stat_segment_alloc` | debug work-parity counter |
| `heap.rs::Heap::stat_segment_free` | debug work-parity counter |
| `heap.rs::Heap::stats` | field accessor |
| `heap.rs::Heap::take_purges` | fold segment purge counts into heap stats |
| `heap.rs::Heap::thread_data` | heap->tld accessor, aborts on a non-boxed heap |
| `heap.rs::Heap::tstats` | heap->tld->stats accessor |
| `heap.rs::Stats::new` | const-init per-heap work counters |
| `heap.rs::bins_max` | bin bound helper |
| `heap.rs::live_group` | bitset word of queues_live for the collect sweep |
| `alloc_aligned.rs::refused` | alignment/placement error report returning null |
| `hooks.rs::Deferred::call` | registered deferred-free hook snapshot |
| `hooks.rs::Deferred::registered` | registered deferred-free hook snapshot |
| `hooks.rs::Error::call` | registered error hook snapshot |
| `hooks.rs::Error::registered` | registered error hook snapshot |
| `hooks.rs::HookPair::is_set` | atomic (fn, arg) hook slot |
| `hooks.rs::HookPair::load` | atomic (fn, arg) hook slot |
| `hooks.rs::HookPair::new` | atomic (fn, arg) hook slot |
| `hooks.rs::HookPair::set` | atomic (fn, arg) hook slot |
| `hooks.rs::Output::call` | registered output hook snapshot |
| `hooks.rs::Output::registered` | registered output hook snapshot |
| `hooks.rs::OutputTo::call` | typed output callback value |
| `hooks.rs::OutputTo::new` | typed output callback value |
| `hooks.rs::call_output_raw` | NUL-terminate message on stack for C callback |
| `hooks.rs::deferred_registered` | cheap is-hook-set test |
| `init.rs::HeapBox::delayed_list` | cross-thread delayed list of the box |
| `init.rs::HeapBox::heap_ptr` | owner-only heap pointer of the box |
| `init.rs::abandoned_count` | test hook: abandoned segments of a subprocess |
| `init.rs::box_heap` | heap address inside a HeapBox by arithmetic |
| `init.rs::box_of_xheap` | container-of from a page's xheap to its HeapBox |
| `init.rs::create_heap_for_handle` | heap owned by a Rust HeapHandle, survives thread exit |
| `init.rs::empty_heap_box_ptr` | shared empty sentinel (upstream _mi_heap_empty static) |
| `init.rs::fork_child_reset_rngs` | re-key RNGs in a fork child |
| `init.rs::heap_template` | empty heap copy (size-optimised on one-region/wasm) |
| `init.rs::heap_tls::addr` | TLS slot address (thread id) |
| `init.rs::heap_tls::get` | default-heap TLS slot read |
| `init.rs::heap_tls::set` | default-heap TLS slot write |
| `init.rs::merge_stats` | fold per-heap work counters into the backing heap |
| `init.rs::prim_get_default_heap` | unchecked TLS read for the malloc fast path |
| `init.rs::set_destroy_on_exit` | unsafe setter for destroy_on_exit option |
| `init.rs::thread_data_size` | page-rounded ThreadData size |
| `options.rs::PendingOut::new` | buffer for hook output deferred past the owner token |
| `options.rs::call_error_hook` | re-entry-guarded error hook call |
| `options.rs::debug_no_token` | debug check: fast path not under a token |
| `options.rs::defer_output` | stores a message for the hook at token exit |
| `options.rs::deferred_registered` | cheap test for a registered deferred-free hook |
| `options.rs::destroy_on_exit_refused` | warning for safe set of destroy_on_exit |
| `options.rs::dispatch_output` | flushes deferred output to the hook |
| `options.rs::dispatch_pending` | flushes deferred errors to the error hook |
| `options.rs::ensure_init` | lazy one-shot env parse check on every option read |
| `options.rs::env::build_key` | builds PREFIX_NAME NUL key without allocating |
| `options.rs::env::copy_value` | copies an environ value into the stack buffer |
| `options.rs::env::keyed_pass` | one getenv per key where no environ walk exists |
| `options.rs::env::lookup` | raw getenv, or std::env under Miri/wasip1 |
| `options.rs::env::match_name` | case-insensitive NAME= match on an environ entry |
| `options.rs::env::pass` | env pass driver: RS_ALLOC_ then MIMALLOC_ prefix |
| `options.rs::env::scan_pass` | one environ walk instead of 76 getenv calls (Linux) |
| `options.rs::env::warn_legacy` | warns on deprecated MI_OPTION_LEGACY names |
| `options.rs::env::warn_option` | builds a warning line on the stack |
| `options.rs::error_deferred` | error report from a view-holding path; hook deferred |
| `options.rs::fill` | env pass fills a slot unless a concurrent set won |
| `options.rs::hold_hooks` | defers hooks until a multi-entry operation ends |
| `options.rs::hook_entry` | aborts if a hook would run under the owner token |
| `options.rs::hooks_wait` | whether hooks must be deferred (token or hold) |
| `options.rs::mark_deferred` | marks deferred-free hook due at token exit |
| `options.rs::out_fmt` | message to output hook or stderr (_mi_fputs with default out) |
| `options.rs::out_fmt_at` | out_fmt with optional deferral past a page view |
| `options.rs::pend` | records deferred errors/output |
| `options.rs::set_default_raw` | option_set_default without the destroy_on_exit refusal |
| `options.rs::set_raw` | set without the destroy_on_exit refusal (unsafe path) |
| `options.rs::split64::AtomicI64::new/compare_exchange` | 64-bit atomic emulation on 32-bit targets |
| `options.rs::split64::AtomicU64::new/load/store/fetch_add` | 64-bit atomic emulation on 32-bit targets |
| `options.rs::split64::split`, `options.rs::split64::join` | 64-bit option words on 32-bit targets without 64-bit atomics |
| `options.rs::token_exit_slow` | dispatches pending hooks after the token is dropped |
| `options.rs::token_held` | owner-token state query |
| `options.rs::token_nested` | abort on nested token entry |
| `options.rs::under_token` | owner-token entry; runs deferred hooks on exit |
| `options.rs::under_token_cold` | out-of-line under_token for cold arms |
| `os.rs::alloc_granularity` | cached MemConfig accessor (mi_os_mem_config field) |
| `os.rs::page_align_up` | size rounding to OS pages (upstream inlines _mi_align_up) |
| `os.rs::range_is_reserved` | validates manage_os_memory ranges are mapped |
| `os.rs::seed_page_size` | Kani: seeds the page-size cache without OS queries |
| `os.rs::slice_fits_os_page` | refuses an OS page that does not divide the segment slice |
| `page.rs::Page::empty_sentinel` | const empty page (upstream _mi_page_empty static) |
| `page.rs::PageKey::decode` | link decode with a page key |
| `page.rs::PageKey::encode` | link encode with a page key |
| `page.rs::PageKey::of` | free-list key of a page |
| `page.rs::corrupt_free_list_abort` | silent abort on corrupt delayed-list link |
| `page.rs::corrupted_local_free` | report+abort for an over-long local_free list |
| `page.rs::debug_validate_page` | debug_checks guard on pages reaching hot paths |
| `page.rs::empty_page_ptr` | pointer to the empty page sentinel |
| `page.rs::key_pair` | page keys as a pair, zero without encoding |
| `page.rs::odd_mod_inverse` | const modular inverse for exact block division |
| `page_queue.rs::Heap::take` | ownership-checked removal from a heap queue |
| `page_queue.rs::foreign_page` | abort when a heap unlinks a page not its own |
| `prim/fixed.rs::Guard::acquire`, `prim/fixed.rs::reentered` | region lock with re-entry diagnosis |
| `prim/fixed.rs::Region::new/give/usable/len/is_empty` | static region handle |
| `prim/fixed.rs::init_region/install_region/take_first_heap_box/is_first_heap_box` | region install and first heap box |
| `prim/fixed.rs::prim_alloc/free/commit/decommit/reset/protect/mem_init/numa_node_count/thread_id/clock_now` | bare-metal static-region backend of _mi_prim_*; rename with siblings (prim_*) |
| `prim/fixed.rs::range_is_reserved`, `prim/fixed.rs::tls_new/tls_get/tls_set/tls_raw/tls_from_raw` | bare-metal backend helpers |
| `prim/fixed.rs::region_contains/stride_origin/stride_base/region_stats/region_capacity/remove_at/insert_at/place` | region free-extent bookkeeping |
| `prim/fixed.rs::usable_bytes/good_region_size/region_for/shape_of/dedicated_segments/region_for_allocs` | region sizing for firmware |
| `prim/mock.rs (whole module)` | test-only Miri backend |
| `prim/mod.rs::TlsSlot::new/get/set/into_raw/from_raw` | portable TLS key with destructor (thread-exit hook) |
| `prim/mod.rs::align_up`, `prim/mod.rs::align_up_checked` | alignment helpers for backends |
| `prim/mod.rs::env_with` | backend dispatch: environ walk (Linux) |
| `prim/mod.rs::errno`, `prim/mod.rs::set_errno` | C errno access for the C ABI |
| `prim/mod.rs::process_exiting` | Windows: ExitProcess in progress |
| `prim/mod.rs::range_is_reserved` | backend dispatch: is a range mapped |
| `prim/reservation.rs::Reservation/Span/Range (all methods)` | ownership-typed OS mapping (safety layer); reserve/release/commit/decommit/reset/protect mapped above |
| `prim/unix.rs::EnvIter::next`, `prim/unix.rs::EnvStr::strip_prefix_ignore_ascii_case/to_bytes` | lazy environ iteration |
| `prim/unix.rs::errno_slot`, `prim/unix.rs::errno`, `prim/unix.rs::get_errno`, `prim/unix.rs::set_errno` | per-libc errno location |
| `prim/unix.rs::os_page_size` | sysconf page size, part of prim_mem_init |
| `prim/unix.rs::range_is_reserved`, `prim/unix.rs::mach_vm_region` | mincore / mach_vm_region mapping probe |
| `prim/unix.rs::tls_new/tls_get/tls_set/tls_raw/tls_from_raw` | pthread key backend of TlsSlot |
| `prim/wasm.rs::memory_end` | current linear memory size |
| `prim/wasm.rs::prim_thread_id` | constant 1 (single thread) |
| `prim/wasm.rs::range_is_reserved` | bounds check against linear memory |
| `prim/wasm.rs::tls_new/tls_get/tls_set/tls_raw/tls_from_raw` | static-table TLS backend |
| `prim/windows.rs::last_error` | GetLastError wrapper |
| `prim/windows.rs::process_exiting` | RtlDllShutdownInProgress query |
| `prim/windows.rs::range_is_reserved` | VirtualQuery mapping probe |
| `prim/windows.rs::tls_new/tls_get/tls_set/tls_raw/tls_from_raw` | FLS backend of TlsSlot |
| `random.rs::RandomCtx::init_in_fork_child` | re-keys the context in a fork child |
| `random.rs::RandomCtx::init_quiet` | init without the warning, for lock/borrow-holding callers |
| `random.rs::RandomCtx::is_weak` | whether the key came from the weak source |
| `random.rs::RandomCtx::new` | const zero context |
| `raw/live.rs::debug_foreign_pointer_guard` | debug assert that a freed pointer lies in a known segment |
| `segment.rs::CommitMask::runs` | mi_commit_mask_foreach macro as an iterator |
| `segment.rs::CommitMask::same` | equality without memcmp call (no libc) |
| `segment.rs::EntryIdx::of`, `segment.rs::EntryIdx::get` | bounded owner-table index for ptr->page |
| `segment.rs::Fresh::release_if_unused` | release a fresh segment no page was taken from |
| `segment.rs::SegmentsTld::reclaim_begin` | reclaim bookkeeping split out of mi_segment_reclaim |
| `segment.rs::SlotIdx::new`, `segment.rs::SlotIdx::get` | bounded slot index by construction |
| `segment.rs::abandon_owned` | segment_abandon + subproc record + Held for publishing |
| `segment.rs::masked_base`, `segment.rs::masked_entry`, `segment.rs::strided_entry` | ptr->segment/entry arithmetic, parameterised for Kani proofs |
| `segment.rs::page_clear` | Hold-guarded segment_page_clear for reclaim/check_free |
| `segment.rs::page_off_for` | byte offset of a slot; owner-table geometry |
| `segment.rs::scrub_recycled` | zero owner table/slots of recycled non-zero memory |
| `segment.rs::segment_guards` | MI_SECURE guard pages set/lifted in one place |
| `segment.rs::segment_remove_free_spans` | loop shared by segment_abandon and segment_free |
| `segment.rs::slot_at` | slot address; inverse of slice_index |
| `segment.rs::span_coalesce` | Hold-guarded coalesce of a free span at reclaim |
| `segment.rs::span_marked`, `segment.rs::span_mark` | owner-table markers (pointer table replaces slice_offset) |
| `segment.rs::taken_free_if_empty` | free a reclaimed segment left empty |
| `segment_map.rs::base_table::slots`, `segment_map.rs::base_table::set`, `segment_map.rs::base_table::clear`, `segment_map.rs::base_table::get`, `segment_map.rs::base_of` | wasm segment-base table: unaligned segments |
| `segment_map.rs::walk_windows` | overflow-safe window walk for range (un)segment_map_allocated_at |
| `slice_pool.rs::bit`, `slice_pool.rs::free_range`, `slice_pool.rs::alloc_run` | wasm first-fit slice pool for unaligned OS blocks |
| `stats.rs::MainCount::new/get/reset` | atomic process-wide count (typed _mi_stats_main field) |
| `stats.rs::MainCounter::new/increase/add/get/reset` | atomic process-wide counter |
| `stats.rs::MainStats::new/get/reset` | atomic _mi_stats_main snapshot and reset |
| `stats.rs::MiStats::new` | mi_stats_t with size/version set |
| `stats.rs::MiStats::stat_malloc/stat_requested/stat_free/stat_malloc_huge/stat_page_alloc/stat_page_free/stat_page_destroy/stat_requested_guarded` | named bundles of upstream inline stat updates |
| `stats.rs::MiStats::write_json_fields` | JSON field list generated from the stats table |
| `stats.rs::Text::new/as_str/write_str` | stack string for formatting without allocation |
| `stats.rs::commit_failed`, `stats.rs::commit_failures` | counts commit failures (not in mi_stats_t) |
| `stats.rs::main` | accessor for the _mi_stats_main static |
| `stats.rs::narrow`, `stats.rs::wide` | main-stat word width conversion on 32-bit |
| `stats.rs::os_rss` | Linux current RSS from smaps_rollup |
| `stats.rs::process_start` | mi_process_start clock start |
| `stats.rs::stat_increase`, `stats.rs::stat_counter_increase` | upstream macros mi_stat_increase/mi_stat_counter_increase gated by MI_STAT |
| `types.rs::MemId::is_arena` | memkind == MI_MEM_ARENA test |
| `types.rs::is_aligned_at` | (addr + offset) alignment test without overflow panic |
| `types.rs::small_request` | padded/guarded size of a small request |

## Intentional divergences

Each item differs from upstream mimalloc at the `oracle/mimalloc` pin on
purpose. Test paths are relative to `crates/`. A differential line means an
entry of `rs_alloc_oracle/expected_divergence.txt`, checked by
`rs_alloc_oracle/tests/differential.rs::differential_single_threaded`.

### Hardening

- A double free found by the free-list scan (`mi_check_is_double_free`)
  aborts; upstream reports it and drops the free. A corrupt count or list
  is never followed. Test:
  `rs_alloc/tests/double_free.rs::double_free_aborts_instead_of_corrupting`.
- Checks upstream does not make, each one an abort: `used` going below
  zero, a block that is already the head of a thread-free list, and a
  page released with blocks on its thread-free list or a `DelayedFreeing`
  in flight (`mi_segment_page_clear`). Tests:
  `rs_alloc/tests/double_free.rs::large_double_free_aborts`,
  `::abandoned_double_free_aborts`, `::remote_then_local_double_free_aborts`.
- A decoded delayed-list link must stay inside its segment
  (`_mi_heap_delayed_free_partial`). Upstream follows it. Test:
  `rs_alloc/tests/secure.rs::corrupted_delayed_link_aborts`.
- A forced collect stops walking `local_free` after `capacity` links and
  aborts with `EFAULT` (`_mi_page_free_collect`). Upstream walks forever on
  a cycle that an undetected double free left. Test:
  `rs_alloc/tests/double_free.rs::local_free_cycle_aborts_a_forced_collect`.
- `secure`: when the header slice has no free OS page left (64 KiB pages),
  the segment has no header guard page. Upstream grows the header
  (`mi_segment_calculate_slices`). Test:
  `rs_alloc/tests/secure.rs::segment_guard_pages_fault`.
- A guard page the OS refuses to unprotect keeps its memory out of use: a
  guarded block stays off the free lists (`mi_block_unguard`), and a
  segment's arena blocks stay claimed. Upstream frees the memory, and the
  next user of it faults. No test.
- The `MI_DEBUG` unaligned-pointer check of `mi_checked_ptr_segment`
  allows any pointer into a page that holds an aligned block. Upstream
  refuses every pointer that is not word-aligned, including the ones
  `mi_malloc_aligned_at` returns for an odd offset. Test:
  `rs_alloc/tests/secure.rs::delayed_list_bound_accepts_interior_and_guarded_frees`.
- A guarded block's padding delta is 0 (`_mi_heap_malloc_guarded`), so the
  owner's padding check on a cross-thread free does not report the
  object's last bytes as an overflow. Test:
  `rs_alloc/tests/guarded.rs::a_remote_free_lifts_the_guard`.
- An in-place `mi_rezalloc*` clears `[newsize, usable)`, so a later grow
  cannot expose bytes written before a shrink (`_mi_heap_realloc_zero`).
  Upstream leaves the stale tail. Tests:
  `rs_alloc/tests/alloc_core.rs::rezalloc_in_place_shrink_then_grow_reads_zero`,
  `rs_alloc_ffi/tests/rezalloc.rs::heap_rezalloc_in_place_shrink_then_grow_reads_zero`.
- `_mi_arena_free` refuses a range that is not fully in use before it
  touches the range. Upstream purges first and reports the error after.
  Tests: `rs_alloc/src/arena.rs::tests::a_mismatched_free_is_refused`,
  `rs_alloc/tests/fail_closed.rs::arena_double_free_is_refused`.
- `mi_manage_os_memory_ex` refuses memory the allocator already manages
  (an arena or a segment) or that the OS does not have mapped, because the
  next allocation would write a segment header into it. Tests:
  `rs_alloc/tests/fail_closed.rs::manage_os_memory_live_window_is_err`,
  `::manage_os_memory_arena_window_is_err`, `::manage_os_memory_unmapped_is_err`.

### Platforms and builds

- `prim::fixed` is a bare-metal backend that serves one static region.
  A `no_std` build needs `--cfg rs_alloc_single_threaded`: with no TLS and no
  thread id it is sound only with one context. Upstream has no bare-metal
  port. Test:
  `rs_alloc/src/prim/fixed.rs::tests::serves_and_recycles_a_static_region`.
- A fixed region has no arenas and no guard pages. Its segments are
  placed at fixed strides from the region's base. The region must hold at
  least one segment (4 MiB on 32-bit), so it cannot serve chips with only
  64–512 KiB of RAM. Tests:
  `rs_alloc/src/prim/fixed.rs::tests::good_region_size_strands_nothing`,
  `rs_alloc/tests/region.rs::a_region_given_once_serves_exactly_what_its_size_says`.
- On a fixed region and on wasm, segments are not `SEGMENT_SIZE`-aligned,
  so an alignment above `MI_BLOCK_ALIGNMENT_MAX` fails with `ENOMEM`. No test.
- On a one-region target the option table is folded to its defaults, so
  `mi_option_set` does nothing. This saves the table's RAM. No test.
- wasm: an OS block that cannot be returned becomes arena blocks, and an
  adjacent block extends the same arena (`adopt_os_block`). The slice pool
  tracks free 64 KiB pages. Upstream has neither. Tests:
  `rs_alloc/src/arena.rs::adopt_tests::adjacent_adoption_extends_in_place`,
  `rs_alloc/src/slice_pool.rs::tests::round_trips_and_coalesces`.
- Where pages are committed and purged, a slice must be a whole number of
  OS pages, so a 32-bit Linux with 64 KiB pages fails at start. Test:
  `rs_alloc/src/os.rs::slice_page_tests::a_page_larger_than_the_slice_is_refused`.
- No huge OS pages and no NUMA: `mi_reserve_huge_os_pages_*` reserves
  ordinary memory, and an arena's node is recorded but never used to
  choose an arena. No test.
- `overcommit` comes from `/proc/sys/vm/overcommit_memory` on Linux and
  is assumed on every other Unix; FreeBSD's `vm.overcommit` is not read
  (`unix_detect_overcommit`). No test.
- `_mi_auto_process_init` runs from a loader section only in a `std`
  build. Elsewhere the main thread is the first one that needs a heap.
  Windows has no automatic `mi_process_done`. No test.
- Options are read from `RS_ALLOC_<NAME>` first and then from
  `MIMALLOC_<NAME>`. Test:
  `rs_alloc/tests/options_env.rs::environment_variables_reach_the_options_table`.

### Threads, teardown and fork

- `fork.rs` registers `pthread_atfork` handlers that hold each
  subprocess's `abandoned_os_lock` and the arena purge guard across a
  fork. In the child they release the visit locks and give each heap a
  new random key. Upstream registers no handlers, so its child can inherit
  a held lock and the parent's key stream. Tests:
  `rs_alloc/src/fork.rs::tests::a_child_forked_while_an_abandoned_os_lock_is_held_takes_it`,
  `rs_alloc/tests/fork.rs::a_child_forked_mid_allocation_never_hangs`,
  `::a_child_forked_during_an_abandoned_visit_collects`,
  `::a_child_draws_a_different_random_stream`.
- A `handle_owned` heap (`rs_alloc_api::Heap`) is not freed when its
  thread exits. It becomes the backing heap of its own thread data, and
  its delete or destroy frees it. Upstream's `mi_heap_t*` dangles there.
  Tests:
  `rs_alloc/tests/teardown.rs::a_handle_owned_heap_has_segments_of_its_own_after_teardown`,
  `rs_alloc_api/tests/thread_teardown_tls.rs::thread_local_heap_dropped_by_tls_destructors`.
- The deferred-free hook and the error and output hooks run when the
  current allocator call returns, not inside it (`_mi_deferred_free` in
  `_mi_malloc_generic`, `_mi_error_message`). A hook that allocates would
  otherwise re-enter a heap that is mutably borrowed. Tests:
  `rs_alloc/tests/fail_closed.rs::deferred_free_hook_that_mallocs_is_contained`,
  `rs_alloc/tests/token_reentrancy.rs::error_hook_that_allocates_under_a_token`,
  `rs_alloc/tests/view_reentrancy.rs::error_hook_that_allocates_under_a_view`,
  `rs_alloc/tests/token_output_hook.rs::output_hook_that_allocates_under_a_token`.
- A local free into a page that a heap delete abandoned, while the thread
  still owns the segment, gives the page to the thread's heap of that tag
  or to the freeing heap. Upstream frees into the page's NULL heap.
  Test:
  `rs_alloc/tests/miri_targets.rs::local_free_into_a_page_abandoned_on_this_thread`.
- `mi_process_done` keeps the TLS key, so the allocator stays usable and
  threads that end later still run their exit hook. Upstream deletes the
  key (`_mi_prim_thread_done_auto_done`). Test:
  `rs_alloc/tests/destroy_on_exit.rs::process_done_releases_heaps_and_arenas_under_destroy_on_exit`.
- In a single-context build, `mi_heap_delete` absorbs an incompatible
  heap as well, and deleting the backing heap does nothing, because no
  other thread exists to reclaim. No test.

### Segments and arenas

- A negative `purge_delay` schedules nothing, even on a segment created
  while purging was on (`mi_segment_schedule_purge`). No test.
- Allocations aligned above 16 MiB:
  - The unused front of the block's page is not reset. No test.
  - `mi_is_in_heap_region` is true for an interior pointer, where
    upstream's segment map says false. Differential line:
    `is_in_heap_region/value/interior`.
- `mi_heap_contains_block` resolves an interior pointer of a huge or
  over-aligned block to its own segment. Upstream resolves the wrong
  segment and returns false. Tests: differential line
  `heap_contains_block/value/interior`;
  `rs_alloc/tests/alloc_core.rs::owned_page_uses_only_the_probe_address`.
- `mi_segment_force_abandon`, `mi_segments_try_abandon` and
  `mi_collect_reduce` are not ported. `mi_collect_reduce` is a plain
  collect, and `target_segments_per_thread` limits reclaim only. No test.
- `_mi_arena_unsafe_destroy_all` returns each arena's memory and clears
  its slot, but keeps the arena's descriptor and bitmaps, because another
  thread may still hold them. Arena metadata past the 4 KiB static area is
  never freed. No test.
- Subprocesses live in a fixed table of 64, and a deleted subprocess's id
  is reused. `mi_subproc_delete` refuses while the subprocess has
  abandoned segments in arenas. Upstream frees it, and those segments then
  point to freed memory. Test:
  `rs_alloc/tests/abandoned_reclaim.rs::a_subproc_with_abandoned_segments_is_not_deleted`.

### Statistics and errors

- `errno`, where the differential pins it:
  - `calloc`, `mallocn` and `reallocn` set `ENOMEM` on an overflowing
    size or count. Upstream leaves `errno` unchanged.
  - `mi_calloc_aligned` with alignment 0 sets `EINVAL`.
  - `mi_posix_memalign` returns the error code and never sets `errno`.
    Upstream also sets `EINVAL`.

  Tests: differential lines `calloc/errno/toobig`, `mallocn/errno/toobig`,
  `reallocn/errno/overflow`, `posix_memalign/errno/toobig`;
  `rs_alloc/tests/errno.rs::count_times_size_overflow_is_enomem`;
  `rs_alloc_ffi/tests/errno.rs::posix_memalign_leaves_errno_alone`.
- A size above `PTRDIFF_MAX` sets `ENOMEM`. Upstream can leave the
  `EINVAL` of an advisory `madvise` that the kernel refused during the
  forced collect before the failure. Test:
  `rs_alloc/tests/errno.rs::unsatisfiable_size_is_enomem`.
- `mi_ufree` reports `mi_usable_size`. Upstream reports the block size.
  Differential line: `ufree/size_is_usable`.
- `mi_realloc_aligned` with alignment ≤ 8 on a block that is not so
  aligned moves the block to an aligned one. Upstream reallocates in place
  and keeps the misaligned pointer. Covered by a soak-only differential
  line, which nothing checks: no test.
- `pages`, `page_bins` and `page_committed` are increased and decreased
  at the same `MI_STAT` level. Upstream decreases them unconditionally, so
  they go negative at level 0. Test:
  `rs_alloc/tests/stats.rs::statistics_follow_the_heap_thread_and_process`.
- `mi_stats_get` returns the real `size` and `version` after
  `mi_stats_reset`; upstream returns them zeroed. Test:
  `rs_alloc_oracle/tests/stats.rs::stats_get_takes_upstream_layout`.
- When the OS refuses a commit, the arena subtracts the blocks it had
  already counted as committed (`mi_arena_try_alloc_at`). Upstream keeps
  counting them. Test:
  `rs_alloc/src/arena.rs::tests::a_refused_commit_is_not_initially_committed`.
- For a guarded object, `malloc_requested` counts the object and later
  subtracts exactly what it counted. Upstream subtracts the request plus
  its padding. No test.
- `mi_stats_print(out)` ignores `out`, as the header says. No test.
- Error messages are fixed strings, without upstream's sizes and
  addresses. No test.

### Upstream defects not copied

- A heap with `no_reclaim` (`mi_heap_new`, `allow_destroy`) reclaims
  nothing. Upstream's `mi_segment_try_reclaim` ignores the flag, so
  `mi_heap_destroy` frees another thread's live blocks. Tests:
  `rs_alloc_oracle/tests/upstream_defects.rs::destroyable_heap_does_not_reclaim_abandoned_blocks`,
  `::upstream_destroyable_heap_reclaims_abandoned_blocks`,
  `rs_alloc/tests/destroy_no_adopt.rs::a_destroyable_heap_does_not_adopt_when_it_needs_a_span`.
- Moving a page to another heap (`_mi_page_queue_append`) always ends
  with a read-modify-write of `xthread_free`, so a concurrent free cannot
  push onto the old heap's delayed list after that list is freed. Test:
  `rs_alloc/tests/loom_xthread.rs::delayed_free_vs_heap_delete_rehome`.
- `mi_heap_destroy` under `MI_GUARDED` deletes the heap instead of
  destroying it only when the heap handed out a guarded object. Upstream
  deletes every heap. Test:
  `rs_alloc/tests/guarded.rs::destroy_of_a_guarding_heap_keeps_its_blocks`.

### Divergences without a test

- A guard page the OS refuses to unprotect keeps its block or arena
  blocks out of use.
- Alignments above `MI_BLOCK_ALIGNMENT_MAX` fail on a fixed region and on
  wasm.
- A one-region target ignores `mi_option_set`.
- No huge OS pages and no NUMA.
- `overcommit` on non-Linux Unix.
- Process init without `std`; no automatic `mi_process_done` on Windows.
- `mi_heap_delete` in a single-context build.
- A negative `purge_delay` schedules nothing.
- The unused front of a page aligned above 16 MiB is not reset.
- `mi_segment_force_abandon`, `mi_segments_try_abandon` and
  `mi_collect_reduce` are not ported.
- Arena descriptors survive `_mi_arena_unsafe_destroy_all`, and metadata
  past the 4 KiB static area is never freed.
- `mi_realloc_aligned` with alignment ≤ 8 moves the block (soak-only
  differential line).
- `malloc_requested` for guarded objects.
- `mi_stats_print(out)` ignores `out`.
- Error messages are fixed strings.

---

