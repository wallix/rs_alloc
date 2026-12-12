# Security Policy

rs_alloc is a memory allocator: memory-safety defects in it are, by
definition, security defects in every program that links it.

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
  public disclosure, and aim to ship memory-safety fixes much sooner. Affected releases are yanked from crates.io where warranted, and
  the fix is credited to the reporter unless anonymity is requested.

## Supported versions

Only the **latest published release** of `rs_alloc` and `rs_alloc-api`
receives fixes. We do not backport fixes to earlier major or minor releases.

Defects in upstream mimalloc go to
<https://github.com/microsoft/mimalloc>.

## Scope

In scope: the published crates `rs_alloc` and `rs_alloc-api` — heap
corruption, use-after-free, double-free acceptance, data races, information
disclosure through allocator state, and denial-of-service beyond what a
malloc contract permits.

Out of scope: the development-only vendored trees (`oracle/mimalloc-v3`,
`corpus/mimalloc-bench` — report those upstream), the `publish = false`
harness crates, and crashes that require an already-memory-unsafe host
program (e.g. freeing a pointer the allocator never returned — see the threat
model for where that boundary sits and what the `secure` feature adds).

## Hardening posture

The README's [Double-free coverage](README.md#double-free-coverage)
section compares double-free detection across builds. The threat model is
[docs/threat-model.md](docs/threat-model.md).
