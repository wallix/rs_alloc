# Security Policy

rs_alloc is a memory allocator: memory-safety defects in it are, by
definition, security defects in every program that links it. Upstream
`rusty_alloc` fixed the 0.3.1 regression the day it was reported and
recommended yanking that release.

## Reporting a vulnerability

**Please do not open a public issue for a suspected vulnerability.**

Report privately via **GitHub Security Advisories**:
<https://github.com/wallix/rs_alloc/security/advisories/new>

What to include, if you can: the version, the target
(OS/architecture/features), a minimal reproducer or crash artifact, and
whether you believe the defect is reachable from safe Rust or from the
`mi_*`/`malloc` C surface.

## What to expect

- **Acknowledgement within 3 business days.**
- A triage verdict (accepted / needs-more-info / declined) within 7 days.
- Coordinated disclosure: we ask for up to **90 days** to ship a fix before
  public disclosure; memory-safety fixes have historically shipped much
  faster. Affected releases are yanked from crates.io where warranted, and
  the fix is credited to the reporter unless anonymity is requested.

## Supported versions

Only the **latest published release** of `rs_alloc` and `rs_alloc-api`
receives fixes. We do not backport fixes to earlier major or minor releases.
The first `rs_alloc` release will be 3.0.0, based on `rusty_alloc` 2.7.0.

If you use an affected upstream `rusty_alloc` release, upgrade before
reporting a defect.

- **0.3.2 and earlier are unsound on every target.** Version 0.4.0 fixed
  three platform-independent use-after-frees.
- Before 2.6.0, destroying a heap could free another thread's live blocks.

Report defects specific to `rusty_alloc` releases upstream.

## Scope

In scope: the published crates `rs_alloc` and `rs_alloc-api` — heap
corruption, use-after-free, double-free acceptance, data races, information
disclosure through allocator state, and denial-of-service beyond what a
malloc contract permits.

Out of scope: the development-only vendored trees (`oracle/mimalloc`,
`corpus/mimalloc-bench` — report those upstream), the `publish = false`
harness crates, and crashes that require an already-memory-unsafe host
program (e.g. freeing a pointer the allocator never returned — see the threat
model for where that boundary sits and what the `secure` feature adds).

## Hardening posture

The README's [Security changes in 3.0.0](README.md#security-changes-in-300)
section compares double-free detection across builds. See the gate-by-gate checklist in
[docs/plans/use-protection-please.md](docs/plans/use-protection-please.md)
and the threat model in [docs/threat-model.md](docs/threat-model.md).
