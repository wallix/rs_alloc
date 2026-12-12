# Roadmap

## Principles

Follow the [pinned upstream](upstream-map.md). Explain and test each
intentional divergence. Preserve correctness and the upstream structure
when tuning performance.

## Open items

- Close the remaining gaps in arena support, including sub-arenas,
  explicit huge pages and NUMA placement.
- Measure general-dynamic and initial-exec TLS separately. The preload
  library is qualified on x86-64 glibc. Extend coverage to AArch64 and musl.
- Track alignment, size and layout costs in the [instruction counts](perf/v3-baseline.md).
- Separate main-heap bookkeeping allocations from user allocation totals.

## Reducing unsafe

### 1. Scope and acceptance rules

Reduce production `unsafe` in `rs_alloc` and `rs_alloc_api`. Establish a raw pointer’s contract at entry and carry the proof to the operation that needs it. Section 5 covers the C boundary.

`task unsafe:census` checks two baselines across `crates/*/src`, before macro expansion or target selection.

- The line ratchet counts lines containing `unsafe` after stripping `//` comments. In-source tests contribute to the workspace total. [Line baseline](../tools/unsafe-baseline.txt)
- The production ratchet counts tokens per file and syntactic form, excluding comments and strings. Tests, the Miri mock and tooling have separate counts. Review block spans and dereferences as well, since merging blocks can hide the same raw operations. [Forms baseline](../tools/unsafe-forms-baseline.txt)

Document changed contracts and refresh the baselines with `task unsafe:census:update`. Account for both ends of a move between files or forms. [Unsafe inventory](../crates/rs_alloc/UNSAFE.md)

Require **zero added instructions on the fast paths** in default and `secure` release builds. Compare disassembly of `mi_malloc`, `mi_free`, `mi_zalloc`, `mi_calloc`, `mi_realloc`, `mi_usable_size` and affected small, heap and aligned entries. Check `__rust_alloc`, `__rust_alloc_zeroed`, `__rust_dealloc` and `__rust_realloc` in a global-allocator consumer. Measure executed instructions per operation and preserve the corruption checks and atomic orderings. [Measurement tool](../bench/opscan.sh)

### 2. Production sites

The [inventory](../crates/rs_alloc/UNSAFE.md) covers the platform backends,
page lookup and intrusive free lists, callbacks and heap lifetimes.

### 3. TLS keys

Keep cache invalidation and detachment together. Check explicit teardown,
thread exit and pinned handles under Miri and on musl.

### 4. Carry the resolved page through allocation and free

Preserve the single lookup in `LiveBlock`. Limit references to the time
the caller holds the block. Remote publication can let another thread
free the page immediately.

### 5. C boundary

`rs_alloc_ffi` and `rs_alloc_override` have a separate, ratcheted production budget. Their exports, foreign pointer contracts and interposition signatures are outside the reduction target. Keep the ABI, preload and differential tests.

### 6. Invariants the types do not express

A page can disappear while a visitor runs. Resolve its address again
before borrowing it. A deleted heap survives until the final theap
detaches. Keep the allocation pointer through that handoff and exercise
both orders under loom and Miri.
