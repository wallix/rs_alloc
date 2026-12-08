# Rust Coding Guidelines

Applies to: every Rust crate in the workspace.

See [`../coding-guidelines.md`](../coding-guidelines.md) for general
conventions and the checks every change must pass.

## Allocator code

- **The allocator never allocates, panics or unwinds.** A panic inside
  `malloc` or `free` aborts the host program, and an unwind across an
  `extern "C"` boundary is undefined behaviour. No `unwrap`, `expect`,
  `panic!`, slice indexing or unchecked `as` narrowing on allocator paths: use
  `checked_*`, `.get()`, early returns and raw-pointer access under a SAFETY
  argument. `tools/no-unwind-scan.sh` holds the count of reachable panic sites
  at zero. Tests and benchmarks may panic.
- **Caller input is untrusted.** Sizes, counts, alignments and offsets that
  reach the C ABI, the override and `GlobalAlloc` come from arbitrary
  programs, and options come from the environment. Overflow-check every
  product and sum (`checked_mul`, `checked_add`), validate alignment
  (non-zero power of two, at least a word where POSIX requires it), and fail
  the way the C function documents: return null and set `errno`.
- **Pointers passed to `free`, `realloc` and `usable_size` are untrusted.**
  Do not read metadata for a pointer the allocator cannot place, unless a
  documented contract makes it the caller's fault; check `docs/threat-model.md`
  for which builds promise what.
- **Hot paths are instruction-counted.** The `malloc` and `free` fast paths
  are measured against mimalloc. A change that touches them reports numbers
  from `bench/icount*.sh` or `bench/opscan.sh` before and after, and keeps
  checks off the fast path (`#[cold]`, out-of-line slow paths, `secure` or
  debug features). No division in the shipped object: `tools/div-scan-targets.sh`
  enforces it.
- Measure before optimizing; record the workload and the machine with the
  numbers.

## `unsafe`

- Every `unsafe` block carries a `// SAFETY:` comment naming the invariant
  that makes it sound, and every `unsafe fn` a `# Safety` section with the
  contract its callers uphold (`undocumented_unsafe_blocks` and
  `unsafe_op_in_unsafe_fn` are denied).
- Keep the SAFETY text true when the code around it changes. A stale contract
  is a bug.
- Prefer removing `unsafe` to adding it. A new site updates its file's count
  in `tools/unsafe-baseline.txt` (`LC_ALL=C.UTF-8 bash tools/unsafe-census.sh
  --update`, then review the diff) and adds a dated entry to
  `crates/rs_alloc/UNSAFE.md` saying why it exists.
- A safe `pub fn` must not be able to cause undefined behaviour, whatever its
  arguments. If it can, make it `unsafe fn` with a `# Safety` contract or
  narrow its visibility.
- `unsafe impl Send`/`Sync` names the invariant that makes sharing sound.

## Concurrency

- Justify every atomic ordering weaker than `SeqCst` in a comment: which
  store it pairs with and what it publishes.
- A change to a cross-thread protocol (remote free, delayed lists, abandon and
  adopt, heap teardown) updates the loom model in
  `crates/rs_alloc/tests/loom_xthread.rs` so the model fails without the
  change. Run ThreadSanitizer on stress tests when ordering changes.
- Never hold an allocator lock while running user code (callbacks, visitors,
  output hooks). Code that runs in a TLS destructor or a forked child may not
  take a lock another thread could hold, unless the atfork handlers cover it.

## General Rust

- Single responsibility per module; avoid cyclic dependencies.
- When you change a function's signature or return type, update every call
  site. A successful build does not prove all callers are covered: search the
  repository, including the FFI, override, wasm and bench crates and code
  behind `cfg` (`ra_small_profile`, `ra_shared_light_heap`, Windows, wasm,
  `no_std`).
- **Propagate errors:** do not discard a `Result` or an OS return code with
  `.ok()`, `.unwrap_or_default()` or `let _ =` without a comment explaining
  why the failure is safe to ignore.
- **Stay in bytes at OS boundaries:** environment variables and paths are
  bytes (`&[u8]`, `OsStr`, `CStr`); parse them without building a `String`.
- Use inline interpolation in format macros: `write!(f, "{key}")`, not
  `write!(f, "{}", key)`.

## Tests

- A regression test fails without the fix. Verify it by reverting the fix,
  and say how it failed in the commit message.
- Tests are deterministic: fixed seeds for property and fuzz tests, no
  dependence on timing for the verdict.
- A test whose failure mode is a hang runs its body under a watchdog
  (`mpsc::Receiver::recv_timeout`) or in a child process, so CI fails
  instead of waiting out the job timeout.
- A test that reproduces an abort (double free, corruption) runs the abort in
  a child process and checks its exit status.
- A fixed defect guarded by a test gets an entry in `tools/gate-selftest.sh`
  that reintroduces the defect and expects the test to fail.
- Co-locate fast unit tests with the module; integration tests go under
  `crates/*/tests/`. Mark tests too slow for miri `#[cfg_attr(miri, ignore)]`.
