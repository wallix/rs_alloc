# Migration to the mimalloc v3 model

Target: mimalloc v3.7.2 (`d152301e`, `oracle/mimalloc-v3`), from the
2.4.5 port (`cde3f7a0`). v3 is a new core, not an update: segments are
gone, arenas hand out 64 KiB slices as pages, page metadata lives apart from
the pages and is found through a page map or an aligned metadata area, and a
shared `mi_heap_t` is used from each thread through its own `mi_theap_t`.

## Decisions

- **C ABI: v3.** `include/rs_mimalloc.h` and `rs_alloc_ffi` follow v3.7.2's
  `mimalloc.h`: `mi_arena_id_t` is a pointer, `mi_subproc_id_t` a struct,
  option values from 26 on are renumbered, `mi_stats_t` is version 6, heaps
  are usable from any thread. The 2.4.5-only entries go
  (`mi_heap_new_ex`, `mi_heap_get/set_default`, `mi_heap_get_backing`,
  `mi_heap_contains_block`, `mi_heap_check_owned`, `mi_heap_guarded_set_*`,
  `mi_abandoned_visit_blocks`, `mi_subproc_delete`). The ABI switches with the
  core, in one step (phase 6).
- **Fast-path budget.** Default `mi_malloc`, `mi_free`, `mi_zalloc`,
  `mi_calloc`, `mi_realloc`, `mi_usable_size` and the `__rust_*` entries: zero
  instructions added over the current Rust core, and the target is v3 C,
  which does a small round trip in half the instructions
  ([baseline](perf/v3-baseline.md)). `secure` and the C
  `mi_heap_*` entries: no more than v3 C built with the same flags
  (`MI_SECURE=4` adds a checked free, a block-start check and a keyed link tag on 64-bit targets).
  `rs_alloc_api::Heap` stays a thread-bound handle to a theap and pays no
  per-call thread check.
- **Secure layout.** `secure` keeps upstream's `MI_SECURE=4` layout: page
  metadata apart from the blocks (an arena's `pages_meta`; for a page
  allocated from the OS, in front of it between guards), guard pages
  around arena info and page map sub maps and after singleton blocks.
  Not ported: the guards of meta theaps and of `MI_SECURE>=5`, the sealed
  process data's, the torn-fork unguard (macOS), 256 KiB slices on 64 KiB
  OS pages; a guard page the OS will not lift keeps its arena slices
  claimed ([v3 divergences](upstream-map.md#v3-divergences)).
- **Small targets.** `prim/fixed.rs` (64-512 KiB RAM) and wasm keep working
  with a dedicated geometry under `cfg`: smaller slices and a reduced page map.
  A fixed region takes 8 KiB slices, arenas of a few slices, a page map of
  4 KiB sub maps, page-map frees and a 256-byte direct table (upstream
  refuses 8 KiB slices: `docs/upstream-map.md`, v3 divergences). A bare-metal
  target runs no tests, so `--cfg rs_alloc_v3_fixed` gives a hosted build
  that geometry over the OS backend: the unit and stress tests run on it
  (`task test:v3:fixed`, x86-64 and i686, with `secure` and with arenas cut
  to 128 KiB), and the riscv32 build is checked beside them. The wasm
  self-test runs the v3 core in node (`task wasm:selftest`); its steady-state check
  also asks for the same block each cycle, as v3 reserves an arena's linear
  memory whole. Its waste gate bounds the linear memory a block costs by
  upstream v3's arena sizing: a request of more than a bitmap chunk (16 MiB
  on wasm) takes whole chunks of an arena reserved with one more chunk for
  its info, so a 20 MiB block costs a 48 MiB arena (the 2.4.5 port's
  segments bounded it at 21 MiB). Both run in `task test:v3`.

## Scope

| Kept | Deferred | Dropped |
|---|---|---|
| page map, aligned page metadata, heap/theap split, per-page abandonment in arena bitmaps, owned bit in `xthread_free`, thread id and flags in `xthread_id`, sealed process data, handle cookies, fork epoch, stats v6, sized frees, guarded sampling | QSBR (`MI_QSBR=0`), profile sampling API, large pages, `mi_manage_memory`, SIMD bitmap scans | MTE, PAC, CHERI (inline asm, against `task no-asm`), the pprof writer, ETW, Emscripten, arena unload/reload |

## Method

The v3 core grew beside its predecessor during development. All three
facades (`api`, `capi`, `tooling`) now use the same crate-root modules.
There is one allocation and free implementation and one oracle pin.
The [upstream map](upstream-map.md) records the current module names,
platform differences and deliberate departures from upstream.

## Phases

| Phase | Work | Exit |
|---|---|---|
| 1. Baseline and second pin | Add `oracle/mimalloc-v3` at v3.7.2; build its `src/static.c` with the existing symbol-renaming pipeline, `MI_SECURE=0/4`; v3 smoke test. Record instruction counts per fast path (default, `secure`; C, preload, `GlobalAlloc`) for the Rust core and both C pins. | Both pins build and pass their smoke tests; the baseline is in `docs/perf/`. |
| 2. Slice arenas | Port `bitmap.c`/`bitmap-chunk.c` (chunk summaries, binned free-slice map) and `arena-alloc.c`: claim, commit, purge, rollback, direct-OS fallback on `Reservation`. | Bitmap operations match C at word and chunk boundaries; loom on concurrent claims; 32-bit and fixed geometry. |
| 3. Page map | `page-map.c`: aligned metadata area on native targets, two-level map on wasm and fixed. Register before exposing a block, unregister before reuse; separate a membership query from resolving a live block. | Null and foreign addresses, submap edges, huge and aligned interiors, registration OOM, address reuse. Local-free instruction count measured. |
| 4. One thread end to end | `theap.c`, `heap.c`: theap with direct table and queues behind TLS; shared heap with its theap registry. Small, aligned, huge, zeroed, realloc, usable size. | Single-thread differential against the v3 pin; `allocator_conformance`; per-path instruction counts. |
| 5. Remote free and abandonment | `free.c`, `arena-page.c`: owned bit, per-heap arena abandoned maps, reclaim on free and on generic alloc, OS-page list; heap delete and thread exit. | Loom (last remote free against abandon, reclaim, delete), Miri, multithread differential, `heap_delete_race`, fork, upstream `test-stress-heaps.c`. |
| 6a. Feature parity | `secure` (padding and canary, encoded and shuffled free lists, random extension, zero on free, reuse delay, hold-back, checked free lists, separated page metadata, guard pages), guarded sampling, stats v6, subprocesses, fork epoch, `heap_delete_race`, fixed and wasm geometry. | `task test:v3` (x86-64 and i686, every feature), `test:v3:fixed`, `wasm:selftest`, `miri:v3`, loom; fast-path budget. |
| 6b. Switch (implementation done) | v3 C ABI in `rs_mimalloc.h` and `rs_alloc_ffi`; `rs_alloc_api` and the override on the v3 core. Make v3 the core and the only oracle pin; delete the v2 core. | `task ci`, preload, Miri, loom, Kani, upstream tests, differential, fast-path budget against the phase 1 baseline. |

## Switch results

The old core and pin are gone. The C boundary now exposes v6 statistics,
subprocess and theap operations. The Rust API keeps its thread-bound
`Heap`. Callers of the C ABI must rebuild. Detected double frees report
`EAGAIN` and drop the duplicate. `guarded_sample_rate` now counts requested
bytes and defaults to zero. A heap held by another thread’s theap refuses
immediate teardown. Delete and destroy mark it deleted and leave the
original pointer with the last detach. Destroy still requires quiescence.

The heap lock orders the last statistics merge and the decision about
which thread finishes deletion. The loom model covers both orders.
Miri covers the pointer handed to the finisher and visitors releasing
the next page. The core suite is now `task miri`. Three costly Kani
harnesses use two or three fields of the same generic bitmap chunk.
The production layout still uses `BCHUNK_FIELDS`.

[Switch measurements](perf/v3-baseline.md#phase-6b-switch) record the
instruction, RSS and wasm-size baselines. Exit verification remains open
until the CI image passes the outstanding checks, including i686,
Semgrep, supply-chain, fuzz smoke, Node’s wasm self-test and Kani.
