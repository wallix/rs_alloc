# AGENTS.md

Guidance for AI coding assistants (Claude Code, Codex, Copilot, etc.) working
in this repository.

`rs_alloc` is a mimalloc-compatible memory allocator in Rust, forked from
[rusty_alloc](https://github.com/Remade-With-Rust/rusty_alloc) 2.7.0. The
workspace holds the allocator core (`crates/rs_alloc`), the safe Rust surface
(`rs_alloc_api`), the mimalloc C ABI (`rs_alloc_ffi`, `include/rs_mimalloc.h`),
the `malloc` override (`rs_alloc_override`), benchmarks and a wasm build.

Follow the [coding guidelines](.agents/coding-guidelines.md) and the
[commit message guidelines](.agents/commit-message-guidelines.md). They are
also the rubric for code review.

`crates/rs_alloc/UNSAFE.md` records why every `unsafe` site exists and
`docs/threat-model.md` states what the allocator defends against. Read both
before changing an `unsafe` block or a hardening check.
