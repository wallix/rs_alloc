# rs_alloc-api

`rs_alloc-api` provides the Rust allocator handles of `rs_alloc`, WALLIX's
port of mimalloc 2.4.5 to Rust. Callers need no `unsafe`. MIT licensed; see [LICENSE](../../LICENSE) and
[NOTICE](../../NOTICE).

Register `RsAlloc` once in your binary to use it for ordinary Rust allocations.

```rust
use rs_alloc_api::RsAlloc;

#[global_allocator]
static ALLOC: RsAlloc = RsAlloc;
```

`Heap::new()` creates a thread-owned heap. On drop it moves live allocations
to the thread's backing heap. Use `Heap::new_destroyable()` to free them all
on drop.

With Rust 1.100 or later, enable the `allocator-api` feature to use either
handle with collections. A collection that borrows a heap cannot outlive it.

```rust
use rs_alloc_api::Heap;

let heap = Heap::new_destroyable();
let mut values = Vec::new_in(&heap);
values.push(42);
```

The default build requires Rust 1.88 or later. `std`, `debug_checks`,
`secure` and `profile` forward to the core crate. See the [repository README](../../README.md) for
dependency setup, hardening and the single-threaded `no_std` configuration.
