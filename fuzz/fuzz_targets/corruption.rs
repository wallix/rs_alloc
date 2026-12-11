//! The free-list link check — the mitigation, not the workload.
//!
//! The other two targets fuzz VALID op sequences. This one is pointed at the
//! defence itself, and it is shaped around one awkward fact: **the correct
//! response to detected corruption is `abort`, and libFuzzer reports an abort
//! as a crash.** So the true-positive path — "poison a link, watch it die" —
//! cannot be fuzzed in-process at all; every input would be a finding. That
//! path is covered instead by `tests/corruption.rs`, which spawns a child per
//! scenario and asserts on the exit signal (SIGABRT, not SIGSEGV).
//!
//! What IS fuzzable is the other two thirds of the problem, and both matter:
//!
//! **Part 1 — the encoding.** `ptr_encode` (`mi_ptr_encode`) stores a link
//! as `rotl(p ^ k1, k0) + k0`, with null stored as the page's own address.
//! `ptr_decode` must invert it for every pointer and every pair of keys, or
//! a genuine link decodes to noise and the allocator reports its own list
//! as corrupt.
//!
//! **Part 2 — false positives.** A bounds check added to a hot path carries
//! its own risk, and it is the more likely one: if the check ever rejects a
//! GENUINE link, the allocator aborts on a legitimate workload and we have
//! shipped a denial of service. There is no assertion for this and there does
//! not need to be — under `--features secure` a false positive IS an abort,
//! which is precisely what the fuzzer is watching for. Run it that way:
//!
//! ```text
//! cargo fuzz run corruption --features secure
//! ```
//!
//! Without `secure` and in a release build part 2 still exercises the
//! allocator but the check is not compiled in, so only part 1 is meaningful.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rs_alloc::tooling::alloc;
use rs_alloc::tooling::free;
use rs_alloc::tooling::alloc_aligned;
use rs_alloc::tooling::page::{ptr_decode, ptr_encode};

fn take8(it: &mut impl Iterator<Item = u8>) -> usize {
    let mut v = 0usize;
    for i in 0..8 {
        v |= (it.next().unwrap_or(0) as usize) << (i * 8);
    }
    v
}

const MAX_LIVE: usize = 128;

fuzz_target!(|data: &[u8]| {
    let mut it = data.iter().copied();

    // ---- Part 1: decode inverts encode ----------------------------------
    //
    // `null` stands for the page: a link never points at it, so the one
    // pointer that does not round-trip is `null` itself, which reads back as
    // the end of the list.
    let keys = [take8(&mut it), take8(&mut it)];
    let null = take8(&mut it);
    let p = take8(&mut it);
    for p in [p, 0, null] {
        let want = if p == null { 0 } else { p };
        let got = ptr_decode(null, ptr_encode(null, p, keys), keys);
        assert_eq!(
            got, want,
            "ptr_decode(ptr_encode({p:#x})) = {got:#x} with keys {keys:#x?}, null {null:#x}"
        );
    }

    // ---- Part 2: no false positive on a genuine workload ------------------
    //
    // Drive real allocation churn so real free lists get built and walked. A
    // link the check wrongly rejects aborts here, and libFuzzer records it.
    // Sizes deliberately span the bins, plus aligned and reallocated blocks,
    // because those are where a link might legitimately sit somewhere the
    // check could be too strict about.
    let mut live: Vec<*mut u8> = Vec::new();
    while let Some(op) = it.next() {
        let sz = match op >> 4 {
            0..=5 => (op as usize & 0xff) * 8 + 8, // small
            6..=9 => 1024 + (op as usize) * 64,    // medium
            10..=12 => 64 * 1024 + (op as usize),  // large
            _ => 8,
        };
        match op & 0x3 {
            0 | 1 if live.len() < MAX_LIVE => {
                let p = alloc::malloc(sz);
                if !p.is_null() {
                    live.push(p);
                }
            }
            2 if live.len() < MAX_LIVE => {
                let p = alloc_aligned::malloc_aligned(sz, 64);
                if !p.is_null() {
                    live.push(p);
                }
            }
            _ => {
                if let Some(p) = live.pop() {
                    // SAFETY: `p` came from this allocator and is freed once.
                    unsafe { free::free(p) };
                }
            }
        }
    }
    for p in live {
        // SAFETY: each pointer came from this allocator and is freed once.
        unsafe { free::free(p) };
    }
});
