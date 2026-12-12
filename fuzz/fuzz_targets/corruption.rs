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
//! on 64-bit targets as its 32-bit offset from the block that holds it,
//! tagged with a keyed MAC of the offset and the block's address, and on
//! 32-bit targets as the address mixed with the keys, the block's address
//! and the page (the end of the list). `ptr_decode` must invert it for every
//! link a page can hold and every pair of keys, or a genuine link decodes to
//! noise and the allocator reports its own list as corrupt.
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
use rs_alloc::tooling::alloc_aligned;
use rs_alloc::tooling::free;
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
    // A link points at a block of the same page: on 64-bit targets within a
    // signed 32-bit offset of the block that holds it (the offset -1, the
    // encoding of the end of the list, is no block's). On 32-bit targets the
    // page address stands for the end of the list, and a link never points
    // at it.
    let keys = [take8(&mut it), take8(&mut it)];
    let page = take8(&mut it);
    let page_start = take8(&mut it);
    let baddr = take8(&mut it) | 1;
    let next = if usize::BITS == 64 {
        let off = take8(&mut it) as i32 as isize;
        let off = if off == -1 { 0 } else { off };
        baddr.wrapping_add_signed(off)
    } else {
        let n = take8(&mut it);
        if n == page { 0 } else { n }
    };
    for next in [next, 0] {
        let got = ptr_decode(
            keys,
            page,
            page_start,
            baddr,
            ptr_encode(keys, page, page_start, baddr, next),
        );
        assert_eq!(
            got,
            Some(next),
            "ptr_decode(ptr_encode({next:#x})) at {baddr:#x} with keys {keys:#x?}, page {page:#x}"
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
