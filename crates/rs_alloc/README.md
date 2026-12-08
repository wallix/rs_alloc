# rs_alloc

`rs_alloc` implements the allocator core for the mimalloc 2.4.5 ABI. WALLIX
maintains this fork of Mata Network's Remade With Rust project,
[rusty_alloc 2.7.0 (c0bb8a4)](https://github.com/Remade-With-Rust/rusty_alloc/tree/c0bb8a4).
The fork keeps the [MIT license](../../LICENSE).

The core manages segments, size classes, per-thread heaps, cross-thread frees
and arenas. Unix and Windows use OS mappings. WebAssembly uses linear
memory. Bare-metal firmware supplies a fixed region.

`good_size` returns the usable size for a request without allocating a block.

```rust
let capacity = rs_alloc::good_size(37);
assert!(capacity >= 37);
```

Use [rs_alloc-api](../rs_alloc_api/README.md) for `#[global_allocator]` or a
thread-owned heap. Version 3.0.0 will make internal modules crate-private.
See the [repository README](../../README.md) for Cargo features, double-free
checks by build, bare-metal setup and the C interface.
