# Shell Coding Guidelines

Applies to: `*.sh` under `bench/`, `tools/`, `corpus/` and `oracle/`.

See [`../coding-guidelines.md`](../coding-guidelines.md) for general
conventions and the checks every change must pass.

## Conventions

- Bash with `set -euo pipefail` at the top and paths resolved from the
  script's location, so it runs from any directory and fails loudly. A gate
  script that must keep going after a failing command to report it uses
  `set -uo pipefail` and says why.
- Check syntax with `bash -n <file>`.
- Preserve current flag semantics. New flags get a clear `--long-name` and a
  usage line; reject unknown arguments with a non-zero exit.
- Make destructive or expensive operations safe: verbose output, idempotent
  re-runs, preconditions checked up front, and temporary directories cleaned
  with `trap ... EXIT`.
- Set `LC_ALL=C.UTF-8` (or `C`) before sorting or comparing output that a
  committed baseline records, so the result does not depend on the caller's
  locale.
- Do not introduce `curl` to new external domains without rationale. Verify
  downloads against a pinned checksum.
- Never embed credentials in scripts, and do not echo secrets.
- Prefer the tools the repository already uses (`sed -nE`, `awk`, `cargo`)
  over new dependencies; keep one script focused on one job.
