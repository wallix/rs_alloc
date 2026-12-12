# rs_alloc

`rs_alloc` is the allocator core of WALLIX's port of mimalloc v3.7.2 to Rust.
MIT licensed; see [LICENSE](../../LICENSE) and [NOTICE](../../NOTICE).

The core manages slice arenas, size classes, heaps and their per-thread
theaps, and cross-thread frees. Unix and Windows use OS mappings. WebAssembly uses linear
memory. Bare-metal firmware supplies a fixed region.

`good_size` returns the usable size for a request without allocating a block.

```rust
let capacity = rs_alloc::good_size(37);
assert!(capacity >= 37);
```

Use [rs_alloc-api](../rs_alloc_api/README.md) for `#[global_allocator]` or a
thread-owned heap; the core's internal modules are crate-private. See the [repository README](../../README.md) for Cargo features, double-free
checks by build, bare-metal setup and the C interface.
