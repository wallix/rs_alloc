# rs_alloc threat model

**Scope**: the published crates `rs_alloc` (core) and `rs_alloc-api`
(safe surface), as consumed via `#[global_allocator]`, the `mi_*` C ABI, or
`LD_PRELOAD` interposition.
**Revisit**: after any change to the cross-thread protocol, the TLS design,
the `secure` feature, or a dependency, and at least every 12 months.

## Assets

1. **Heap metadata integrity** — segment headers, page slots, free lists,
   the cross-thread `xthread_free` words. Corrupting these converts a caller
   bug into arbitrary memory corruption in the host process.
2. **Host-process memory safety** — the allocator must never hand the same
   block to two owners, resurrect freed memory, or write outside its own
   structures, whatever the caller does short of UB.
3. **Availability** — the allocator aborts deliberately on detected
   corruption (double free); it must not be *forceable* into an abort or hang
   by inputs a correct program can produce (e.g. OOM must return null, not
   abort — tracked as R-003).
4. **Confidentiality of recycled memory** — freed blocks must not leak
   another allocation's contents through the zero-guarantee paths
   (`calloc`/`zalloc`'s `free_is_zero` machinery).

## Trust boundaries

- **Caller → allocator**: every argument is untrusted. Sizes and alignments
  are validated (overflow-checked multiplication, power-of-two checks, huge
  sizes routed to dedicated segments). **Pointers are trusted structurally**:
  `free(p)` masks `p` to a segment and reads metadata from it — see T1.
- **Thread → thread**: cross-thread frees ride a lock-free four-state
  protocol (modelled in loom); thread teardown abandons
  segments for adoption. The ownership identity is the address of a
  thread-local.
- **Process → OS**: the prim layer (mmap/VirtualAlloc, TLS destructors,
  decommit). The OS is trusted.
- **Supply chain**: two runtime dependencies (`libc`, bindings-only
  `windows-sys`); policy enforced by `deny.toml` (no C build scripts, no
  unknown sources).

## Adversaries

- **A1 — a buggy or hostile caller** in the same process: forged, interior,
  double-freed, or foreign (other-allocator) pointers; extreme sizes;
  allocation storms; thread create/destroy churn.
- **A2 — an exploit author** using the allocator's structures as primitives
  after gaining a separate write primitive in the host: free-list poisoning,
  metadata grooming, cross-thread races.
- **A3 — a supply-chain attacker**: dependency substitution, CI compromise,
  release tampering.

## STRIDE pass

| Threat | Instance here | Mitigation / status |
|---|---|---|
| **S**poofing | A recycled thread id impersonating a dead owner | Dying threads abandon segments (id → 0) before the TLS block can be recycled; the heap pointer is a const-initialised thread-local, so a recycled block cannot inherit a live heap pointer |
| **T**ampering | T1: `free()` on a forged/foreign pointer — `segment_page_of` trusts `slice_offset` read from the pointer's own 32 MiB window (upstream mimalloc parity) | `secure` checks decoded page links and offers guard pages (off by default). A forged pointer can still reach unvalidated metadata on free (R-001). All builds have gaps in double-free detection. See the [coverage table](../README.md#double-free-coverage) and [T1 double-free checks](#t1-double-free-checks). |
| | T2: free-list poisoning via a caller write primitive — the classic heap-exploitation move, where an overwritten link makes the next allocation return an attacker-chosen address and every write through it an arbitrary write | `secure`: per-page keyed link encoding in upstream's form (`mi_ptr_encode`: `rotl(p ^ k1, k0) + k0`), and upstream's `mi_block_next` check: a link that decodes outside the blocks of its own page is reported as `EFAULT` "corrupted free list entry", on which the default error handler aborts. Adversarially tested (`tests/corruption.rs` poisons a real free list and asserts SIGABRT, not SIGSEGV); the encoding round trip is fuzzed (`fuzz_targets/corruption.rs`). **The default release build performs neither the encoding nor the check** — upstream parity, and the reason enabling `secure` is a security decision rather than a performance one |
| | T3: a linear overflow of a heap block into its neighbour | `secure`: upstream's `MI_PADDING`. Every block ends in 8 bytes holding a canary (the block's address encoded with the page's keys) and the distance back to the end of the requested size; up to 16 bytes between the two are filled with 0xDE. `free` checks all three and reports a mismatch as `EFAULT` "buffer overflow in heap block", which aborts. Detection is at the free of the overflowed block, not at the write, and an overflow that skips the padding or rewrites the canary (a read primitive gives it) is not seen. Guarded objects carry no padding: their guard page faults at the write. **The default release build has no padding** |
| **R**epudiation | (not applicable — no authentication or audit domain of its own) | N/A |
| **I**nformation disclosure | Recycled blocks leaking prior contents through the zero guarantee | `free_is_zero` is conservatively cleared on purge/reuse; the zalloc invariant is checked on 1M-op traces |
| **D**enial of service | Forced abort or hang from reachable inputs | Double-free abort is a deliberate policy (corruption beats availability). Known gap: heap-creation OOM aborts instead of null-returning (`init.rs:499`, R-003). The init CAS winner aborts rather than hangs on TLS-slot failure |
| **E**levation of privilege | The allocator runs at the host's privilege; the escalation risk is memory corruption → see Tampering | Loom-modeled cross-thread protocol; Miri whole-target in CI; 640-thread churn probe; differential oracle |

### T1 double-free checks

On a binned page, the default local free path checks for `used` underflow.
With another block still live, a repeated local free can pass that check
and leave the same address available for repeated allocation.

A remote push rejects a repeat of the head of either the page's
`xthread_free` list or the heap's delayed list. The owner bounds its walk of
the page list by `used`, so a cycle from interleaved remote frees aborts
on the first collection. Span retirement also aborts if that list is
nonempty, or if a block of the page is on its way to the heap's delayed
list or still on it, which is where the first remote free into a page goes.

The `secure` owner checks cover the delayed-list case in the table. A remote second free can still go undetected after a local free
or after collection of the first remote free.

## What the `secure` feature adds (opt-in)

**Page free lists.** Each page encodes its links with its own keys
(`page::ptr_encode`, upstream's `mi_ptr_encode`; the end of a list is
stored as the encoded page address, never as 0). A decoded nonnull link
must lie in the blocks of the same page (`raw::block`, the decode of `PageLists`). On a local
free, upstream's `mi_check_is_double_free` check scans `free`, `local_free`
and the cross-thread list only if a prefilter passes. Upstream's reads the
block's first word, which a Rust caller's data may leave uninitialised;
here it is the padding's canary, which every free inverts last and every
allocation writes afresh: a block freed once fails it. A double free found
is reported (`EAGAIN`) and then aborts; upstream reports it and drops the
free.

**Block padding.** Upstream's `MI_PADDING` and `MI_PADDING_CHECK` (see T3):
a block's size class is that of the requested size plus 8,
`mi_usable_size` is the size asked for, `mi_expand` returns NULL, and a
free checks the canary, the delta and the fill bytes. A popped block does
not keep its link.

A debug build, and a release build with the `debug_checks` feature, is at
upstream's `MI_DEBUG=2`: the same encoding, padding and checks, plus the
0xD0 fill of a fresh block and the 0xDF fill of a freed one.

**Heap delayed list.** The list spans pages, so its links are encoded with
the heap's own keys, as upstream encodes `thread_delayed_free` with
`heap->keys`. A decoded link must be aligned and inside a segment
(`DelayedList::next_of`, `raw/remote.rs`); an overwritten link decodes to noise and aborts.

**Available but INERT until asked for:** guarded objects and their guard pages.
The `guarded_max` option defaults to 0, so `init::create_heap` skips both
`guarded_set_*` calls and the heap keeps `guarded_rate: 0`. **Enabling
`secure` alone does not give you guard pages** — set the `guarded_max` option
above 0, or call `mi_heap_guarded_set_sample_rate`. Anyone hardening a
hostile-input service on the strength of "secure = guard pages" should read
that sentence twice.

**Cost** (callgrind Ir, same binary in both arms, only the preloaded `.so`
differing):

- **About 15 extra instructions per allocation** on free-list paths. This adds
  8–25% per-op purely because the base varies (batch_lifo 60.17 → 75.14 is
  25%; big 171.00 → 185.00 is 8%). `usable` (30.00) and `huge` (666.00) are
  **+0.00** — neither walks a free list, which is what confirms the cost is
  link traffic and nothing else. `realloc` is +46 ≈ 3×15, matching its three
  free-list operations.
- **+0.6% to +1.8% whole-program** on lua / perl / sqlite.

These measurements leave out the free-path checks, which take the local free
fast path from 22 to 29 instructions in the x86-64 release build. Draining
the delayed list adds a segment-map lookup and an address check per block.

## Side-channel analysis

The question is constant-time behaviour **and no secret branches**. No
secret-equality comparison exists (no MAC verify), but the free-list link
check branches on a key-derived value, so the answer is not "inapplicable"
but "analysed, with one characterised residual".

### What is secret here

Three values, none of them user data: the per-page free-list keys
(`keys = [random_next(), random_next()]`, regenerated for every
page), the per-heap ChaCha20 state (the backing heap OS-seeded at creation, other heaps split from it), and — only
when guarded sampling is switched on — the sampling countdown. Their sole
value is to an attacker already executing inside the process. There are no
user secrets to protect; the question is whether these values leak in a way
that defeats the mitigation they exist to power.

### Channel 1 — the link check is a secret-dependent branch

The link check (`raw::block`, `mi_block_next`) branches on whether `dec = rotr(enc - k0, k0) ^ k1` lies in the
page, and `dec` is key-derived. That is a secret branch, and denying it would be false.

It carries no timing signal, though, and for a specific reason: **its outcome
is invariant across every legitimate input.** A valid link always passes both
conditions, so on any non-corrupt workload the branch never varies and there is
nothing to distinguish. It speaks only by aborting, which is its purpose.

### Channel 2 — the abort oracle (real, self-destroying)

An attacker with a write primitive can submit a chosen `enc` and learn one bit
from whether the process dies: did that value decode block-aligned and inside
the segment? That is a genuine oracle.

It does not accumulate. Each query costs the whole process, and on restart the
heap CSPRNG reseeds from OS entropy, so the keys it was probing no longer
exist. Even within one process the keys are per-page, so a fresh page voids
whatever was learned. An oracle that destroys its own secret on every use is
not a practical attack, and that — not "no secret branches" — is the honest
reason this is acceptable.

### Channel 3 — the encoding does not resist a READ primitive

This is the real residual (**R-005**), and it is inherited from mimalloc's
scheme rather than introduced here.

Encoding is upstream's `enc = rotl(next ^ k1, k0) + k0`. An attacker who
can *read* freed blocks' link words and who knows or can infer `next`
obtains one equation per pair in the two unknowns: the rotation count is
six bits of `k0` and can be enumerated, after which each pair gives `k1`
directly, and a second pair confirms the guess. The padding canary is the
same function of the block's own address, so reading a live block's
padding gives such a pair as well.

With the keys the attacker can forge a link to any block of the same page
(the link check confines a link to its page), and can rewrite the canary of
a block it overflows: **intra-page redirection, i.e. type confusion between
two live objects of the same size class**, and an undetected overflow.

The posture to state plainly: free-list encoding is designed against a *blind*
overwrite. It is not designed against read-plus-write, and it does not survive
one.

### Channel 4 — RNG modulo timing (negligible)

The first guarded-sampling countdown is `random_next() % rate + 1`: a hardware divide whose dividend is
secret and whose latency can vary with operand values on some cores. It is
reachable only when guarded sampling is enabled (inert by default), and the
value it computes decides *which* allocation gets a guard page — something the
attacker can already observe directly from the guard page itself. The channel
therefore reveals nothing that is not already in plain sight.

### Channel 5 — returned pointers leak nothing

The encoding exists only inside freed memory. Every pointer handed to a caller
is a real block address at a deterministic page offset, so no key-derived value
ever crosses the API boundary.

### The CSPRNG itself

ChaCha20 is an ARX construction — add, rotate, XOR. No S-boxes, no table
lookups, no data-dependent branches or memory accesses, so it is structurally
constant-time; there is no cache-timing surface of the AES-table variety to
have. Its core is pinned against the RFC 8439 §2.1.1 test vectors.

### Conclusion

No constant-time *comparison* obligation exists (no MAC verify, no secret
equality anywhere). One secret-dependent branch exists; it is invariant on
legitimate inputs and self-limiting as an oracle. The residual worth tracking
is R-005: an attacker holding both read and write primitives can forge
intra-page links, which encoding was never built to prevent.

## Residual risks

- R-001: foreign-pointer trust in `free` (upstream parity; `secure`
  mitigates).
- R-002: bespoke ChaCha20 for hardening randomness (checked against the RFC
  8439 vectors).
- R-003: OOM abort in heap creation.
- R-004: fuzzing runs as a short pull-request smoke gate; there is no
  continuous soak.
- R-005: the free-list encoding does not survive a read primitive, so an
  attacker holding read and write can forge intra-page links (not mitigated;
  see the side-channel analysis above).
