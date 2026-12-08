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
`unsafe` site it adds or removes, and the `tools/gate-selftest.sh` entry for a
defect it guards.

## Format

```
<type>(<scope>): <imperative summary>

[optional body, wrapped at 72 columns]
```

release-plz derives version bumps and changelog entries from the type, so the
type is required. Types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`,
`ci`, `build`, `chore`. A breaking change adds `!` after the scope
(`feat(api)!: ...`) and explains the migration in the body.

A single-line summary is enough for most commits. Add a body only when the
diff does not speak for itself. Prefer one short paragraph or a few bullets.
Use a longer body when the change needs it: a subtle bug, a measured
performance change, a security fix, a trade-off a reviewer must weigh.

Examples:

```
fix(init,ffi): prevent double teardown after mi_thread_done
fix(alloc): set errno when an allocation is refused
ci: pin release-plz's actions by commit
```

## Summary line rules

1. Imperative mood, present tense ("add", "fix", "drain", "remove").
2. 72 characters or fewer preferred, hard cap 80.
3. No trailing period; lowercase unless it starts with a proper noun or an
   identifier.
4. Avoid vague verbs: "remove dead code", not "cleanup"; "refactor X to Y",
   not "refactor".
5. Security fixes reference the advisory ID in parentheses when there is one,
   e.g. `(RUSTSEC-2026-0001)`.

## Scope

One lowercase scope naming the component touched:

- A module of the core: `alloc`, `heap`, `page`, `segment`, `arena`, `init`,
  `options`, `os`, `prim`, `random`, `bins`.
- A crate: `api`, `ffi`, `override`, `bench`, `wasm`.
- `ci`, `supply-chain`, `readme`, `deny`, or a script's basename
  (`gate-selftest.sh`).

For two or three components, separate them with commas (`fix(init,ffi):`);
for more, pick the dominant one or omit the scope.

## When to add a body

Add a body if any apply: a non-trivial behaviour change; a subtle bug whose
root cause the diff does not show (state the failure mode and how the fix
addresses it); a performance change, with its measurement; a security fix,
with its impact; a trade-off a reviewer needs to understand.

- **Self-contained.** A reader understands the change without following
  links or opening audit notes that are not in the repository.
- **Faithful to the diff.** Every mechanism described is in the change.
  Numbers (test runs, instruction counts) are ones you measured on this tree.
- **High-level.** Say what changed and why. Line-level mechanics belong in
  code comments next to the code. A file-by-file walkthrough is too detailed.
- **Lead with the change, not the incident.** Give the broken state at most a
  clause of setup; a post-mortem belongs in an issue.

When in doubt, ship the shorter message.

## Changelog

release-plz writes the changelog entries from commit types when it prepares a
release. A breaking change also gets a hand-written note under `[Unreleased]`
in the crate's `CHANGELOG.md`, in the same commit, saying what users must
change.

## Don't

- No "WIP" commits on shared branches.
- No redundant phrasing: "fix", not "fix bug in".
- No `Co-Authored-By` or `Signed-off-by` trailers, and no AI-assistant
  attribution.
