# Roadmap

## Principles

- `rs_alloc` follows upstream mimalloc at the `oracle/mimalloc` pin;
  [upstream-map.md](upstream-map.md) maps every function and file and lists
  the divergences kept on purpose. Correctness and the upstream form come
  before speed.
- A divergence needs a justification and a test. Upstream bugs are not
  copied: the `no_reclaim` reclaim bug at the pin has a test in
  `crates/rs_alloc_oracle/tests/upstream_defects.rs`.
- `secure` is upstream's `MI_SECURE=4`. 32-bit targets use upstream's
  geometry. The wasm and `no_std` backends (`prim::fixed`, `prim::wasm`)
  are rs_alloc's own.

## Open items

### Code

- Move the users of `heap::Stats` / `alloc::stats()` (`tests/heaps.rs`,
  `retire_expire.rs`, `alloc_core.rs`, `secure.rs`, the `segment.rs` unit
  tests, `rs_alloc_bench/tests/selfhost.rs`) to `MiStats`, then delete it.
- Review `Heap::queues_live`, the `const ZERO` parameter of the aligned
  entries, and the measurement notes in `page.rs`, `segment_map.rs`,
  `rs_alloc_api` and `rs_alloc_override`.

### Upstream alignment

- Segment header: grow it for the `secure` guard page as upstream does,
  instead of leaving the guard out; decide whether to give the header a
  page 0.
- `purge_delay < 0`: follow `mi_segment_schedule_purge`, or test the
  current behaviour.
- Port `mi_segment_force_abandon`, `mi_segments_try_abandon` and
  `mi_collect_reduce`, or keep them out with a test.
- The deferred-free hook runs at the allocation after the hundredth
  heartbeat, not inside it as upstream.
- Entropy: add the `arc4random` / `CCRandomGenerateBytes` paths of
  upstream's Apple and BSD prims.
- Windows: run `process_done` automatically at exit.
- Add tests for the untested divergences of the upstream map, or remove
  the divergences.

### Performance

- `secure` is behind `MI_SECURE=4` on `large` and `huge` (+14 %, +8 %).
- Rust `GlobalAlloc`: `maps` is 7 % behind upstream under the default
  cargo profile, where the TLS accessor is out of line. Decide whether to
  close it.
- The initial-exec preload `.so` is qualified on x86-64 glibc only, not on
  AArch64 or musl.

## Reducing unsafe

### 1. Scope and acceptance rules

Reduce production `unsafe` in `rs_alloc` and `rs_alloc_api`. Establish a raw pointer’s contract at entry and carry the proof to the operation that needs it. Section 5 covers the C boundary.

`task unsafe:census` checks two baselines across `crates/*/src`, before macro expansion or target selection.

- The line ratchet counts lines containing `unsafe` after stripping `//` comments. In-source tests contribute to the workspace total. [Line baseline](../tools/unsafe-baseline.txt)
- The production ratchet counts tokens per file and syntactic form, excluding comments and strings. Tests, the Miri mock and tooling have separate counts. Review block spans and dereferences as well, since merging blocks can hide the same raw operations. [Forms baseline](../tools/unsafe-forms-baseline.txt)

Document changed contracts and refresh the baselines with `task unsafe:census:update`. Account for both ends of a move between files or forms. [Unsafe inventory](../crates/rs_alloc/UNSAFE.md)

Require **zero added instructions on the fast paths** in default and `secure` release builds. Compare disassembly of `mi_malloc`, `mi_free`, `mi_zalloc`, `mi_calloc`, `mi_realloc`, `mi_usable_size` and affected small, heap and aligned entries. Check `__rust_alloc`, `__rust_alloc_zeroed`, `__rust_dealloc` and `__rust_realloc` in a global-allocator consumer. Measure executed instructions per operation and preserve the corruption checks and atomic orderings. [Measurement tool](../bench/opscan.sh)

### 2. Where the production sites are

Core paths are relative to [rs_alloc/src](../crates/rs_alloc/src). The forms baseline gives the counts.

| Area | Remaining raw operations and contracts |
|---|---|
| `init.rs`, `raw/thread.rs`, `api.rs` | Heap-box and TLS lifetimes, sentinel access, owner borrows and teardown |
| `raw/{segment,page,block,bytes,live,remote}.rs` | Page resolution, field projection, intrusive links, user bytes and remote publication |
| `alloc.rs`, `alloc_aligned.rs`, `free.rs`, `heap.rs`, `page.rs` | Pointer intake, guarded and aligned blocks, delayed-list drains and the empty page |
| `segment.rs`, `arena.rs`, `arena_abandon.rs`, `prim/*` | Mapping ownership, segment headers, abandoned segments, OS calls and TLS keys |
| `hooks.rs`, `fork.rs`, `lib.rs` | Foreign callbacks and shared process or single-thread state |
| `rs_alloc_api/src/{lib,allocator}.rs` | `GlobalAlloc` and `Allocator` contracts, block intake and deallocation |

### 3. TLS keys and delayed lists

- **Infer the TLS key’s auto traits.** `prim/mod.rs` implements `Send` and `Sync` for `TlsSlot` by hand. Compile a `Send + Sync` assertion without the impls on each supported backend. Windows wraps `u32`, fixed, wasm and Miri wrap `usize`, and Unix depends on the target’s `libc::pthread_key_t`. Remove both `impl` sites if every key type satisfies the bound. Exercise the native destructor with `tls_dtor_runs_at_thread_exit` in `tests/prim.rs`.
- **Tie a delayed drain to its receiving heap.** `heap.rs::Heap::delayed_free_from` takes a raw list from `page.rs::delayed_free_partial` or `Heap::absorb`. Give the drain a list whose source box stays live for the entry and whose pages belong to the receiver. For absorption, establish that right after rehoming the pages. Target the unsafe signature and both caller blocks. Preserve the retry while a remote thread holds `DelayedFreeing`. Check `heap_delete_race` and `delayed_provenance` under Miri and the absorb/rehome interleavings with `task test:loom`.

### 4. Carry the resolved page through allocation and free

- **Single pop of the direct table.** In `raw/page.rs`, `DirectView::malloc_zero` tests the head, then `raw/block.rs::PageLists::pop` reads it again. The aligned paths in `raw/thread.rs` and `alloc_aligned.rs` also peek at it. Give the view one conditional pop that checks and unlinks the same head. The sentinel permits only a read. An alignment miss must leave the list and counters intact. Target the standalone unsafe read in `free_head`. Check aligned hits and misses and `direct_after_adopt` under Miri. `task kani` covers the direct-table index.
- **Return a typed block from `malloc_zero_no_guarded`.** In `alloc_aligned.rs`, `malloc_zero_aligned_at_generic` receives a raw pointer and resolves its page again to construct `Freeing` on an alignment miss. Return an optional owned block with its page, then consume it on the local free. This targets the caller’s `Freeing::new` block. Preserve null on failure, zeroing and guarded sampling without adding a lookup on success. Exercise the miss explicitly under Miri, alongside the `alloc_core` alignment tests and native `guarded` tests.
- **Consume the held block on remote free.** `free.rs::free_generic_mt` receives the `LiveBlock` returned by a failed owner check in `raw/live.rs`. Carry that result in a type that lends the live segment header for reclaim. A successful reclaim frees locally. Otherwise, after the free checks and any huge-page reset, consume the block at its true start to construct `raw/remote.rs::RemoteFree`. Target the raw-parts constructor and the reclaim block that reads `thread_id` and dereferences the heap box. Preserve the sentinel check, single-word publication CAS and rehome ordering. Check native `abandoned_reclaim`, Miri `miri_targets` and `delayed_provenance`, and the reclaim/rehome cases in `loom_xthread`.

### 5. C boundary

`rs_alloc_ffi` and `rs_alloc_override` have a separate, ratcheted production budget. Their exports, foreign pointer contracts and interposition signatures are outside the reduction target. Keep the ABI, preload and differential tests.

### 6. Invariants the types do not express

- **Fast-path entry under the TLS token.** Code holding an `Owner` must never enter a token-free malloc or local free that can access the borrowed heap. In `raw/thread.rs`, `TlsHeap::direct` and `LocalFree::free` call `options::debug_no_token`. The check runs under `debug_assertions` or `debug_checks`. The native `token_fast_path` test exercises the debug abort. A release proof must exclude those calls from token-scoped operations without another TLS read. Expect no census change.
- **A heap handle across its own thread’s exit.** The internal `ThreadHeap` in `raw/thread.rs` is `Copy` and has no lifetime. A later TLS destructor must never use a handle to a box that `init.rs` releases. Scope access to such handles to an entry closure and check escape with a compile-fail test. Preserve the separate `HeapHandle` ownership rule for public Rust heaps whose boxes survive teardown. Check destructor ordering with `task test:musl`. The gain is a lifetime proof, with no assumed census decrease.
