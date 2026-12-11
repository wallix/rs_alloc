# rs_alloc

`rs_alloc` is a port of [mimalloc](https://github.com/microsoft/mimalloc)
2.4.5 to Rust, by WALLIX, inspired by
[rusty_alloc](https://github.com/Remade-With-Rust/rusty_alloc). It is meant
to be used from Rust through `rs_alloc-api`, with as little `unsafe` as the
job allows and C-level performance; the mimalloc C ABI (`mi_*`, `malloc`
override) is a secondary surface. It tracks upstream mimalloc's structure
and semantics and is checked against it by a differential oracle. MIT licensed; see
[LICENSE](LICENSE) and [NOTICE](NOTICE).

## Rust

Use `rs_alloc-api` in applications. The following path assumes a sibling
checkout named `rs_alloc`. The crate requires Rust 1.88 or later.

```toml
[dependencies]
rs_alloc-api = { path = "../rs_alloc/crates/rs_alloc_api" }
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

The thread-local heap pointer costs least when the allocator is linked into
the executable. The linker then turns its TLS accesses into local-exec ones.

```sh
cc -Iinclude example.c target/release/librs_alloc_ffi.a -lpthread -ldl -lm -o example
```

To replace `malloc` and `free` in a dynamically linked Linux program, preload
the separate `rs_alloc-override` library. On x86-64 glibc, use the build that
`task build:preload` packages. It uses the pinned nightly with
`-Z tls-model=initial-exec`, so `malloc` and `free` read the heap slot as
upstream mimalloc does. The stable build calls `__tls_get_addr` twice per
`malloc`/`free` pair, which costs about 38 extra instructions.

```sh
task build:preload
LD_PRELOAD="$PWD/target/preload-ie/dist/librs_alloc_override.so" ./your-program
```

Load the initial-exec library at startup, through `LD_PRELOAD` or as a
dependency of the executable. It sets `DF_STATIC_TLS`, so a later `dlopen`
works only while glibc's surplus static TLS lasts. For `dlopen`, and on other
targets, use the general-dynamic build (`cargo build --release -p
rs_alloc-override`, `target/release/librs_alloc_override.so`).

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
| `debug_checks` | Upstream's `MI_DEBUG=2` in a release build (a debug build has it): the padding, encoding and double-free checks of `secure`, the 0xD0/0xDF debug fill, page invariants, and the rejection on free of pointers outside the allocator's segments. |
| `secure` | Upstream's `MI_SECURE=4`: encodes free-list links with per-page keys and refuses one that leaves its page; ends every block in an 8-byte padding whose canary a free checks, so `mi_usable_size` is the size asked for and `mi_expand` fails. |
| `profile` | Keeps the unwind guard on `Allocator` trait calls in profiling builds. |

On Unix and Windows, set `RS_ALLOC_GUARDED_MAX` to a positive size and
`RS_ALLOC_GUARDED_SAMPLE_RATE` to a positive rate to sample allocations with
a trailing guard page. Sampling defaults to off.

## Hardening

- Thread and heap teardown run once. Dropping a Rust heap after thread
  teardown does not access a freed heap box. Heap deletion drains pending
  cross-thread frees before releasing the old heap.
- The abandoned-block visitor releases its lock before calling user code.
  `mi_heap_check_owned` rejects slices that lack an owner entry.
- Zeroing an `aligned_at` allocation stays within the block. Guarded
  allocations honor alignment and report the usable size up to the guard.
  `rezalloc` clears the tail on an in-place shrink so a later grow cannot
  expose stale bytes.
- A guarded sampling seed does not determine free-list keys. Linux tries
  `getrandom(2)` first for seeding. Fork handlers on Linux and macOS prevent
  a child from inheriting allocator locks held by other threads.
- On Unix, allocation size overflows set `errno` to `ENOMEM`. The Linux
  override returns null when nothrow `operator new` fails. On glibc it also
  exports the `__libc_*` allocation aliases.

## Double-free coverage

Double-free checks depend on the build and on which thread frees the
block. “Owner” means the thread that owns the page. These cases assume the
allocator has not handed the block to a new caller between frees.

| Second free | Default | `secure` |
| --- | --- | --- |
| Owner frees the page's only live block twice, or repeats a large or huge free | Abort | Abort |
| Owner frees a block twice while neighbors remain live | Can miss | Abort |
| Remote thread repeats the head of the cross-thread free list | Abort | Abort |
| Other remote frees intervene before collection | Abort if the chain exceeds the page's live count | Same as default |
| Remote thread frees after a local free or after the owner collected the first remote free | Can miss | Can miss |
| Owner frees while the first remote free is on the page's cross-thread list | Abort at span retirement if the chain is still pending | Abort |
| Owner frees while the first remote free is on the heap's delayed list | Abort at span retirement if it is still pending | Abort, at the latest when the owner frees its delayed blocks |

If the block has been unmapped, a second free can fault before any check
runs. Pass only null or a live pointer from this allocator to
`free`. See the [threat model](docs/threat-model.md) and
[unsafe code inventory](crates/rs_alloc/UNSAFE.md).

## Bare metal and WebAssembly

For bare metal, disable default features on both `rs_alloc-api` and
`rs_alloc`. Set `panic = "abort"` in the firmware profile. Use
`RUSTFLAGS="--cfg rs_alloc_single_threaded"` to assert a single allocation context.
Keep allocator calls out of interrupt handlers. Give the allocator a static
region before the first allocation. The geometry is mimalloc's and has no
knob: a segment is 4 MiB on a 32-bit target (32 MiB on a 64-bit one), and a
region is a whole number of them.

```rust
use rs_alloc::fixed::{Region, good_region_size};

static HEAP: Region<{ good_region_size(8 * 1024 * 1024) }> = Region::new();

fn init_heap() {
    HEAP.give().expect("register heap region");
}
```

On `wasm32-unknown-unknown`, the single-threaded backend uses `memory.grow`
and recycles freed space within linear memory. Linear memory cannot shrink.
Neither the wasm nor the fixed-region backend supports guard pages. Run the
`rs_alloc-wasm` self-test with Node.js.

```sh
task wasm:selftest
```

## Tests and benchmarks

Every check is a task of [`Taskfile.yml`](Taskfile.yml), run with
[task-rs](https://github.com/wallix/task-rs): `task --list`. CI runs the same
tasks, in the pinned image of `.devcontainer/Dockerfile`, which holds `task`,
the toolchains and every tool the checks call.

```sh
task gates   # the pre-merge gates
task ci      # everything a pull request must pass
task test    # the tests alone
```

The workspace tests use the debug profile: some tests use allocation counters
that only debug builds maintain.

The `rs_alloc-bench` harness runs allocation workloads and replays traces.
Run the same workload with `rs` and `sys` to compare against the system
allocator.

```sh
task bench:harness -- malloc-small rs 1000000 42
task bench:harness -- malloc-small sys 1000000 42
```

For per-operation instruction counts on Linux, `bench:opscan` checks out the
`oracle/mimalloc` submodule, builds the C mimalloc reference with CMake and the
override shim, and runs the comparison under Valgrind's Callgrind.
`bench:icount` does the same for whole programs.

```sh
task bench:opscan
task bench:icount
```
