# Commit Message Guidelines

These rules describe how commits in this repository are structured. They apply
to humans and AI assistants alike.

## Granularity

Decide commit boundaries before writing the message. Each commit should be:

- Small and focused on a single concern.
- Free of mixed change types: split refactor + feature, or rename + logic
  change, into separate commits.
- Independently buildable; every check in
  [the coding guidelines](coding-guidelines.md#checks) passes at every commit.

Tests for a change belong in the same commit as the change. So do the
`tools/unsafe-baseline.txt` and `crates/rs_alloc/UNSAFE.md` updates for an
`unsafe` site it adds or removes, the `tools/gate-selftest.sh` entry for a
defect it guards, and the changelog entry for a user-visible change (see
[Changelog](#changelog)).

## Format

```
<scope>: <imperative summary>

[optional body, wrapped at 72 columns]
```

A single-line summary (no trailing period) is enough for most commits. Add a
body only when the diff does not speak for itself. Prefer one short paragraph
or a few bullets, usually within five non-blank lines. This is a guideline,
not a cap: use a longer body when the change needs it (a subtle bug, a
measured performance change, a security fix, a trade-off a reviewer must
weigh, a migration). Keep it focused.

The scope prefix is optional when a change is genuinely repo-wide.

Examples:

```
rs_alloc/init, rs_alloc-ffi: prevent double teardown after mi_thread_done
rs_alloc/alloc: set errno when an allocation is refused
ci: pin the release workflow's actions by commit
tests: model has_aligned cleared by page_retire against remote frees
```

## Summary line rules

1. Imperative mood, present tense ("add", "fix", "drain", "remove").
2. 72 characters or fewer preferred, hard cap 80.
3. No trailing period; lowercase unless it starts with a proper noun or an
   identifier.
4. Avoid vague verbs: "remove dead code", not "cleanup"; "refactor X to Y",
   not "refactor".
5. Security fixes reference the advisory ID in parentheses, e.g.
   `(due to RUSTSEC-2026-0001)`.

## Scope

Pick one lowercase scope matching the component touched:

- A crate by its package name: `rs_alloc`, `rs_alloc-api`, `rs_alloc-ffi`,
  `rs_alloc-override`, `rs_alloc-bench`, `rs_alloc-wasm`, `rs_alloc-oracle`.
  Add a module subscope for precision: `rs_alloc/heap:`, `rs_alloc/raw:`,
  `rs_alloc/arena:`.
- `ci` for workflows, the Taskfile and the CI image; `fuzz` for the fuzz
  workspace; `supply-chain` for cargo-deny and cargo-vet.
- A script's basename when the change is to that script: `gate-selftest.sh:`,
  `vk-task.sh:`.
- `doc` for documentation, `tests` for test-only changes, `rust` for
  toolchain and dependency updates across the workspace.

For a change spanning two or three components, list them comma-separated
(`rs_alloc/init, rs_alloc-ffi: …`); for more, use `all:` or pick the dominant
scope.

## When to add a body

Add a body if any apply: a non-trivial behaviour change or refactor; a subtle
bug whose root cause the diff does not show (state the failure mode and how
the fix addresses it); a performance change, with its measurement; a security
fix, with its impact; a trade-off a reviewer needs to understand; a breaking
change, with what users must change.

- **Self-contained.** A reader understands the change without following
  links or opening notes that are not in the repository.
- **Faithful to the diff.** Every mechanism described is in the change.
  Numbers (test runs, instruction counts) are ones you measured on this tree.
- **High-level.** Say what changed and why. Line-level mechanics belong in
  code comments next to the code. A file-by-file walkthrough is too detailed.
- **Lead with the change, not the incident.** Give the broken state at most a
  clause of setup; a post-mortem belongs in an issue.

When in doubt, ship the shorter message.

## Changelog

A user-visible change adds an entry under `[Unreleased]` in the `CHANGELOG.md`
of each published crate it touches, in the same commit. Entries are pitched
one level higher than the commit message: what a user gains or what now
behaves differently, in their terms, with no internal module names. A breaking
change says there what users must change. Purely internal changes (refactors,
tests, CI, tooling, docs) get no entry. A release dates that section
(`.github/workflows/release.yml` describes the steps).

## Diff → verb cues

| Change pattern | Verb |
|----------------|------|
| Added file(s) / capability | `add` |
| Removed file / code | `remove` / `drop` |
| Modified logic path | `update` / `adjust` |
| Fixing a bug | `fix` |
| Performance work | `optimize` / `speed up` |
| Behaviour-preserving restructure | `refactor` |
| Dependency / toolchain version | `bump` / `upgrade` |
| Tests only | `tests:` scope |
| Docs only | `doc:` scope |

## Don't

- No "WIP" commits on shared branches.
- No redundant phrasing: "fix", not "fix bug in".
- No `Co-Authored-By` or `Signed-off-by` trailers, and no AI-assistant
  attribution.
