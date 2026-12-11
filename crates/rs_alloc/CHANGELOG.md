# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

First release (0.1.0) of `rs_alloc`, a port of mimalloc 2.4.5 to Rust.

### Added

- The allocator core of mimalloc 2.4.5: segments of slices, size-class
  pages with sharded free lists, per-thread heaps with lock-free
  cross-thread frees and the delayed-free list, abandonment and reclaim of
  segments, arenas and sub-processes, purging with a 10 ms default delay,
  first-class and destroyable heaps, the deferred-free and output hooks,
  options read from `RS_ALLOC_` and `MIMALLOC_` environment variables, and
  statistics.
- Backends for Linux, macOS, Windows, `wasm32-unknown-unknown` (linear
  memory) and bare metal (a static `fixed::Region`), with mimalloc's
  geometry on 32- and 64-bit targets.
- Features `debug_checks` (upstream `MI_DEBUG=2`), `secure` (upstream
  `MI_SECURE=4`) and sampled guard pages; fork handlers on Linux and macOS.
- A public surface of `good_size`, `VERSION`, `MI_COMPAT_VERSION`,
  `version` and the `fixed` module; the internal modules are crate-private.
