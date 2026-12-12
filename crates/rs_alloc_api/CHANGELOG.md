# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

First release (0.1.0) of `rs_alloc-api`, the Rust API of `rs_alloc`, a port
of mimalloc v3.7.2 to Rust.

### Added

- `RsAlloc`, a `GlobalAlloc` and, with the `allocator-api` feature on Rust
  1.100 or later, an `Allocator`.
- `Heap`, a thread-owned first-class heap whose live blocks move to the
  main heap on drop, and `Heap::new_destroyable`, which frees them all.
  Callers need no `unsafe`.
- Features `std`, `debug_checks`, `secure` and `profile`, forwarded to the
  core.

### Changed

- `RsAlloc` and `Heap` now use the v3.7.2 core. A Rust `Heap` remains
  thread-bound and keeps its theap pinned until drop.
