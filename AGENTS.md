# AGENTS.md

Guidance for AI coding assistants (Claude Code, Codex, Copilot, etc.) working
in this repository.

`rs_alloc` is a port of mimalloc v3.7.2 to Rust: an allocator used from Rust through `rs_alloc_api` with
minimal `unsafe`, at C-level performance, tracking upstream mimalloc's
structure; the mimalloc C ABI is a secondary surface. The workspace holds the allocator core (`crates/rs_alloc`), the safe Rust surface
(`rs_alloc_api`), the mimalloc C ABI (`rs_alloc_ffi`, `include/rs_mimalloc.h`),
the `malloc` override (`rs_alloc_override`), benchmarks and a wasm build.

Follow the [coding guidelines](.agents/coding-guidelines.md) and the
[commit message guidelines](.agents/commit-message-guidelines.md). They are
also the rubric for code review.

[`docs/upstream-map.md`](docs/upstream-map.md) maps every upstream mimalloc
function and file to its Rust item and module, states the naming rule, and
lists the intentional divergences. Name a new item by that rule.

`crates/rs_alloc/UNSAFE.md` records why every `unsafe` site exists and
`docs/threat-model.md` states what the allocator defends against. Read both
before changing an `unsafe` block or a hardening check.

## Build and test

`task` ([task-rs](https://github.com/wallix/task-rs)) is the entry point for
every check, and [`Taskfile.yml`](Taskfile.yml) is the one place a check is
defined: `task --list`. The GitHub workflows run the same tasks and hold no
commands of their own.

```sh
task gates                      # the pre-merge gates
task ci                         # everything a pull request must pass
task test:secure -- double_free
```

A host needs `task` and the toolchain of `rust-toolchain.toml`; some tasks
need more (a nightly with Miri, cargo-deny, semgrep, node, cmake). CI runs the
tasks in the pinned image of `.devcontainer/Dockerfile`, which holds all of
it: `task`, the toolchains (`rust-toolchain.toml`'s, the minimum Rust, a dated
nightly) and every tool the checks call.

Use virtkit (`vk`) to run the CI image; never docker. `tools/vk-task.sh`
builds a stage of the Dockerfile (`dev`, or `proofs` for Kani; cached after
the first build), boots it as a throwaway microVM with the checkout at
`/work`, runs the task and exits with its status. virtkit's guest kernel
cannot exec i386 binaries: `dev-ia32` boots `dev` on a Debian kernel
(`tools/vk-ia32.Dockerfile`) for `task test:32bit` and the tasks that run it
(`gates`, `ci`, `embedded`).

```sh
tools/vk-task.sh dev-ia32 gates
tools/vk-task.sh dev-ia32 ci
tools/vk-task.sh dev semgrep
tools/vk-task.sh proofs kani
VK_CPUS=16 VK_MEM=32G tools/vk-task.sh dev-ia32 test:32bit
```

Unwrapped (the script also shares a linked worktree's git dir read-only, and
lifts git's `safe.directory`: the guest runs as root over files the host
user owns):

```sh
vk run -q -f .devcontainer/Dockerfile --target dev --cpus host --mem 16G \
  --net --workdir "$PWD" --env HOME=/tmp \
  --env CARGO_HOME=/work/target/.cargo-home -- task lint
```

While iterating, run `cargo check -p <crate>` and the affected test alone;
run `task gates` before handing a change off.

| Task | Covers |
| --- | --- |
| `gates` | Before every merge: `fmt:check`, `lint:clippy`, `test:workspace`, `test:secure`, `test:upstream`, `test:oracle`, `test:32bit`, `unsafe:census`, `no-unwind`. |
| `ci` | The union of the pull-request jobs (`.github/workflows/quality.yml`). |
| `fmt:check`, `lint` | rustfmt; clippy with all features, with none, and with each feature alone. |
| `test` | Workspace tests, `secure` alone, the release-profile tests, upstream's tests and the differential against upstream. |
| `static` | The semgrep rules and their self-test, `unsafe:census`, `no-asm`, `gate:selftest`, `no-unwind`. |
| `supply-chain` | `deny`, `audit`, `vet`. |
| `embedded`, `cross`, `wasm` | The 32-bit geometry (`test:32bit`, on i686) and `no_std` builds; Windows check, musl, loom, minimum Rust; the wasm self-test and size ratchet. |
| `build:preload`, `preload` | The x86-64 glibc `LD_PRELOAD` `.so` with initial-exec TLS (pinned nightly); on that exact file, the TLS model of `malloc`/`free`, its native preload tests, and local-exec in a stable `#[global_allocator]` consumer. |
| `miri`, `miri:api`, `miri:stress-mt`, `miri:rss-churn` | Miri, split by duration.. |
| `fuzz:smoke`, `fuzz:run` | The pull-request fuzz gate; one target on its corpus. |
| `nightly` | TSAN stress, the differential soak, `main-override.cpp`. |
| `kani` | The Kani proofs; needs the image's `proofs` stage (`--target proofs`). |
| `bench:*` | The benchmark entry points. |
| `sbom`, `publish` | What `.github/workflows/release.yml` runs on a `vX.Y.Z` tag: the SBOMs, and the crates.io publish. |

Add a check as a task, then name it in a workflow matrix. A version pinned in
two places (`rust-toolchain.toml` and the Dockerfile, the nightly date, the
`task` release) is held together by `task versions:check`.
