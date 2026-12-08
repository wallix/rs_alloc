# rs_alloc

`rs_alloc` implements a mimalloc-compatible allocator in Rust. WALLIX maintains
this fork of [rusty_alloc](https://github.com/Remade-With-Rust/rusty_alloc).
Remade With Rust, an initiative of Mata Network, wrote the original allocator.
WALLIX forked version 2.7.0 at [c0bb8a4](https://github.com/Remade-With-Rust/rusty_alloc/commit/c0bb8a4a9ab0181f44657de05288fcbc92492151)
and kept the original [MIT license](LICENSE).

The next release, `rs_alloc` 3.0.0, narrows internal Rust modules to
`pub(crate)`. When porting from 2.x, replace the `rusty_alloc` crate prefix
with `rs_alloc`, `RustyAlloc` with `RsAlloc`, and `RUSTY_ALLOC_` with
`RS_ALLOC_`. C callers keep the `mi_*` names and include `rs_mimalloc.h`.

## Rust

Use `rs_alloc-api` in applications. The following path assumes a sibling
checkout named `rusty_alloc`. The crate requires Rust 1.88 or later.

```toml
[dependencies]
rs_alloc-api = { path = "../rusty_alloc/crates/rs_alloc_api" }
```

```rust
use rs_alloc_api::RsAlloc;

#[global_allocator]
static ALLOC: RsAlloc = RsAlloc;
```

For a thread-owned heap, use `rs_alloc_api::Heap`. With Rust 1.100 or later,
enable the `allocator-api` feature to use `Vec::new_in(&heap)` and
`Box::new_in(value, RsAlloc)`. See the [API crate README](crates/rs_alloc_api/README.md).

## C ABI and Linux interposition

`rs_alloc-ffi` builds shared and static libraries. The
[C header](include/rs_mimalloc.h) lists the supported subset of the mimalloc
2.4.5 ABI, including aligned allocation, heaps, arenas, options and statistics.

```c
#include "rs_mimalloc.h"

int main(void) {
    void *p = mi_malloc(64);
    if (!p) return 1;
    mi_free(p);
    return 0;
}
```

On Linux, save the example as `example.c` and run from the repository root.

```sh
cargo build --release -p rs_alloc-ffi
cc -Iinclude example.c -Ltarget/release -lrs_alloc_ffi -o example
LD_LIBRARY_PATH="$PWD/target/release" ./example
```

To replace `malloc` and `free` in a dynamically linked Linux program, preload
the separate `rs_alloc-override` library.

```sh
cargo build --release -p rs_alloc-override
LD_PRELOAD="$PWD/target/release/librs_alloc_override.so" ./your-program
```

## Architecture

The [allocator core](crates/rs_alloc/README.md) groups blocks by size in pages.
The default 64-bit layout divides 32 MiB segments into 64 KiB slices. Small
allocations pop a block from a page's free list. Large allocations get a span
of slices. Huge allocations get a dedicated segment.

Linux, macOS and Windows use native virtual memory backends.
Each thread owns a heap. Other threads queue frees atomically for the owner
to collect. When a thread exits, it abandons segments that still hold live
blocks. Another heap can adopt them.

On Unix and Windows the default purge delay is 10 ms. The allocator checks
for expired spans during later frees and collection. An idle thread can call
`mi_collect(true)` to purge pending memory before it parks. Set
`RS_ALLOC_PURGE_DELAY=0` for immediate purging or `-1` to disable it.
The allocator also accepts `MIMALLOC_` option names. The
[options table](crates/rs_alloc/src/options.rs) lists which settings affect behavior.

## Cargo features

| Core feature | Effect |
| --- | --- |
| `std` (default) | Enables thread-local heaps and environment options. |
| `debug_checks` | Checks page invariants and rejects pointers outside the allocator's segments on free. |
| `secure` | Encodes page free-list links with per-page keys and checks their alignment and segment bounds. |
| `linkcheck` | Checks link alignment and segment bounds without requiring encoding. |
| `blockmap` | Tracks live blocks in a per-page bitmap and checks transitions on allocation and free. |
| `profile` | Keeps the unwind guard on `Allocator` trait calls in profiling builds. |

On Unix and Windows, set `RS_ALLOC_GUARDED_MAX` to a positive size and
`RS_ALLOC_GUARDED_SAMPLE_RATE` to a positive rate to sample allocations with
a trailing guard page. Sampling defaults to off.

## Security changes in 3.0.0

- Thread and heap teardown run once. Dropping a Rust heap after thread
  teardown no longer accesses a freed heap box. Heap deletion drains pending
  cross-thread frees before releasing the old heap.
- The abandoned-block visitor releases its lock before calling user code.
  `mi_heap_check_owned` rejects slices that lack an owner entry.
- Zeroing an `aligned_at` allocation stays within the block. Guarded
  allocations honor alignment and report the usable size up to the guard.
  `rezalloc` clears the tail on an in-place shrink so a later grow cannot
  expose stale bytes.
- A guarded sampling seed no longer determines free-list keys. Linux tries
  `getrandom(2)` first for seeding. Fork handlers on Linux and macOS prevent
  a child from inheriting allocator locks held by other threads.
- On Unix, allocation size overflows set `errno` to `ENOMEM`. The Linux
  override returns null when nothrow `operator new` fails. On glibc it also
  exports the `__libc_*` allocation aliases.

Double-free checks in 3.0.0 depend on the build and on which thread frees the
block. “Owner” means the thread that owns the page. These cases assume the
allocator has not handed the block to a new caller between frees.

| Second free | Default | `secure` | `blockmap` |
| --- | --- | --- | --- |
| Owner frees the page's only live block twice, or repeats a large or huge free | Abort | Abort | Abort |
| Owner frees a block twice while neighbors remain live | Can miss | Abort | Abort |
| Remote thread repeats the head of the cross-thread free list | Abort | Abort | Abort |
| Other remote frees intervene before collection | Abort if the chain exceeds the page's live count | Same as default | Abort on collection |
| Remote thread frees after a local free or after the owner collected the first remote free | Can miss | Can miss | Abort on collection |
| Owner frees while the first remote free is on the page's cross-thread list | Abort at span retirement if the chain is still pending | Abort | Abort on collection |
| Owner frees while the first remote free is on the heap's delayed list (parked full page) | Can miss | Abort | Abort |
| Same, cached large span | Abort when the owner drains delayed frees | Abort | Abort |
| Same, huge block | Can miss | Abort | Can miss |

After a missed huge double free, a release build can hand out the address
again. A debug build can panic when the drain finds the segment already
unlinked. If the block has been unmapped, a second free can fault before
any check runs. Pass only null or a live pointer from this allocator to
`free`. See the [threat model](docs/threat-model.md) and
[unsafe code inventory](crates/rs_alloc/UNSAFE.md).

## Bare metal and WebAssembly

For bare metal, disable default features on both `rs_alloc-api` and
`rs_alloc`. Set `panic = "abort"` in the firmware profile. Use
`RUSTFLAGS="--cfg ra_single_threaded --cfg ra_small_profile"` for a single
allocation context and 64 KiB segments. Keep allocator calls out of interrupt
handlers. Give the allocator a static region before the first allocation.

```rust
use rs_alloc::prim::fixed::{Region, good_region_size};

static HEAP: Region<{ good_region_size(192 * 1024) }> = Region::new();

fn init_heap() {
    HEAP.give().expect("register heap region");
}
```

On `wasm32-unknown-unknown`, the single-threaded backend uses `memory.grow`
and recycles freed space within linear memory. Linear memory cannot shrink.
Neither the wasm nor the fixed-region backend supports guard pages. Run the
`rs_alloc-wasm` self-test with Node.js.

```sh
cargo build --release -p rs_alloc-wasm --target wasm32-unknown-unknown
node bench/wasm-selftest.mjs target/wasm32-unknown-unknown/release/rs_alloc_wasm.wasm
```

## Tests and benchmarks

Run the workspace tests in the debug profile. Some tests use allocation
counters that only debug builds maintain.

```sh
cargo test --workspace
cargo test --workspace --all-features
```

The `rs_alloc-bench` harness runs allocation workloads and replays traces.
Run the same workload with `ra` and `sys` to compare against the system
allocator.

```sh
cargo run --release -p rs_alloc-bench -- malloc-small ra 1000000 42
cargo run --release -p rs_alloc-bench -- malloc-small sys 1000000 42
```

For per-operation instruction counts on Linux, build the C mimalloc reference
with CMake and run the comparison under Valgrind's Callgrind.

```sh
git submodule update --init oracle/mimalloc
bash oracle/build.sh
cargo build --release -p rs_alloc-override
RA_OVERRIDE_LIB="$PWD/target/release/librs_alloc_override.so" bash bench/opscan.sh
```
