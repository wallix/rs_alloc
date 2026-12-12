# rs_alloc threat model

**Scope**: the published crates `rs_alloc` (core) and `rs_alloc-api`
(safe surface), as consumed via `#[global_allocator]`, the `mi_*` C ABI, or
`LD_PRELOAD` interposition.
**Revisit**: after any change to the cross-thread protocol, the TLS design,
the `secure` feature, or a dependency, and at least every 12 months.

## Assets and trust boundaries

The allocator protects the integrity of page metadata, ownership and
free lists. A live block has one owner. A successful zeroing allocation
must never disclose another allocation’s contents. Excessive sizes,
overflow and allocation failures must propagate through the API’s
failure path.

- Callers must supply a live allocation from this allocator or null to
  free and reallocation functions. They must honor layout, lifetime,
  synchronization and callback contracts. A default free can read
  metadata through the pointer before any validation.
- Thread-local queues belong to one thread. Other threads publish frees
  through the page’s atomic list. Abandonment and reclaim transfer
  ownership of pages. Only the last attached theap can finish a pending
  deletion. The heap lock orders that handoff.
- The prim layer trusts OS mappings, TLS destruction, protection and
  randomness. Fixed and wasm targets require a single allocation
  context. The caller must prevent reentrancy from interrupts.
- C callbacks run with the caller’s privileges. If a callback is
  re-registered concurrently, either function must accept either context.
  Block visitors can free allocations. The iterator must check that a
  page still belongs to the visit before borrowing it again.

## Hardening and its limits

The `secure` feature targets mimalloc v3.7.2’s `MI_SECURE=4`.

- Free-list links carry an offset and a keyed tag on 64-bit targets.
  On 32-bit targets the allocator checks that a decoded link stays within
  its page. A failed check reports `EFAULT`.
- For ordinary blocks, local and remote frees check the canary in the
  eight-byte padding and mark it freed. A bad canary reports `EFAULT`.
  A detected duplicate reports `EAGAIN` and drops the free. The local
  list also checks for an immediate duplicate at its head.
- The allocator shuffles fresh blocks and randomizes page extension.
  A free clears up to 1 KiB. Reuse is delayed and some recently freed
  blocks are held back. An empty page’s free lists must account for each
  block exactly once.
- Page metadata lives in a separate arena array or between guards in
  front of a page obtained from the OS. Guards also surround arena info
  and page-map submaps and follow singleton blocks. Fixed regions and
  wasm lack page protection.

In every build, C heap and theap handles carry a cookie keyed by a
random process key. A mismatch reports `EFAULT`. The check cannot
distinguish a stale handle from a new one at the same address.
Unmapped or misaligned pointers may fault before validation. The default
handler aborts on `EFAULT` in debug, `debug_checks` and `secure` builds.
A registered error hook replaces the default handler. Error codes here
refer to the hook argument, distinct from the platform’s `errno`.

Guarded sampling (`guarded`) is off by default.
`guarded_sample_rate` counts requested bytes in v3 and defaults to 0.
`tests/secure.rs` and `tests/guarded.rs` check that an overflow, a
poisoned link and a write to each kind of guard page end the process.

The C heap allocation cache only reuses an attached theap with a matching
address and cookie. Unlink clears the cache before returning the memory.
A heap delete invalidates the cookie. A foreign default theap can still
use its existing free blocks before the generic path switches it back to
the main theap. Destroy requires prior quiescence. Teardown from a block
visitor or deferred callback is refused with `EINVAL`.

## Residual risks

- A detected duplicate free is dropped. Detection is incomplete, especially
  without `secure`, after reuse or unmapping, and for concurrent frees.
  Corruption detected later can still abort. A checked lookup validates
  page membership, which cannot establish ownership or lifetime.
- Padding checks the canary and delta. The gap up to the canary can absorb
  a short overwrite. Guarded sampling only protects selected allocations.
  See [layout differences](upstream-map.md#v3-divergences) for guard
  coverage and the 64 KiB OS page exception.
- Link encoding and cookies are integrity checks. An attacker able to
  read process memory can learn keys. Neither timing nor allocation
  addresses are confidential. Free-list checks, reuse and sampling
  affect branches, and a failed check can be observable through an error
  callback or a process abort. Randomization offers no constant-time
  guarantee. Zeroing on free covers a bounded prefix. Applications must
  clear sensitive data before release.
- Memory exhaustion, deliberate corruption and non-returning callbacks
  can deny service. Fork recovery cannot guarantee progress if another
  thread held allocator state across a torn snapshot. Consult the
  [upstream map](upstream-map.md#v3-divergences) before using the
  allocator in a multithreaded child.
