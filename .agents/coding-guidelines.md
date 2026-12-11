# Coding Guidelines

## General Conventions

- Small, surgical diffs. Preserve existing style in untouched code.
- Extend patterns already present rather than inventing new ones.
- Validate assumptions by inspecting files before large changes.
- Do not mass-format unrelated files.
- Comments, docstrings and test descriptions describe the code as it is and the
  behaviour a test checks. They do not tell the history of the change: the
  defect it fixes, the previous behaviour, how the code got there. That
  history goes in the commit message. A rationale for why the current code is
  right stays in the code.
- Favor the standard library over external dependencies. The runtime
  dependency set is `libc`, `windows-sys` and, behind a target gate,
  `portable-atomic`; keep it that way. A new dependency, dev-only included,
  needs a reason stdlib cannot meet, a `cargo vet` entry under `supply-chain/`,
  and passes `cargo deny check` and `cargo audit`. New versions wait out the
  three-day cooldown in `.cargo/config.toml`.
- Compatibility contracts: the `mi_*` C ABI and `include/rs_mimalloc.h`, the
  `MIMALLOC_*` and `RS_ALLOC_*` options, and the public Rust API of
  `rs_alloc` and `rs_alloc-api` follow semver. Breaking one is a breaking
  release, not a refactor, and gets a note under `[Unreleased]` in the crate's
  `CHANGELOG.md`.
- Builds stay pinned: the toolchain in `rust-toolchain.toml`, GitHub Actions
  by commit SHA with the tag in a comment, tool versions in CI. Do not float a
  version that was previously pinned.

## Checks

Generated code **must** pass the checks of [`Taskfile.yml`](../Taskfile.yml),
which CI runs (`.github/workflows/quality.yml`). Run them before every commit;
`--locked` rejects a stale `Cargo.lock` instead of updating it.

| Check | Task |
|-------|------|
| Format | `task fmt:check` |
| Lint | `task lint` |
| Test | `task test:workspace` |
| Unsafe ratchet | `task unsafe:census` |
| No unwinding | `task no-unwind` |
| Gate self-test | `task gate:selftest` (or `GATE_ONLY=<name> bash tools/gate-selftest.sh`) |
| Semgrep | `task semgrep` |
| Shell | `bash -n <file>` |

`task ci` also runs Miri, loom, the fuzz smoke, the musl, Windows, wasm and
bare-metal builds; the scheduled workflows run Kani (`task kani`) and the
nightly gates (`task nightly`). The division scan
(`tools/div-scan-targets.sh`) is run by hand. A change to code those tasks
cover is checked there before it merges.

## Area-Specific Conventions

- [Rust (every crate in the workspace)](coding-guidelines/rust.md)
- [Shell (`bench/`, `tools/`, `corpus/`, `oracle/`)](coding-guidelines/shell.md)
