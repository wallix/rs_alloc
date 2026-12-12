//! Adversarial tests: the free-list corruption mitigations must actually FIRE.
//!
//! Every other test in this crate asks whether the allocator WORKS. These ask
//! whether it RESISTS — they corrupt heap metadata the way an overflow or a
//! use-after-free write does, and require the allocator to die rather than be
//! steered. That is a different question: the tests in `secure.rs` write
//! strictly INSIDE legitimately-allocated blocks, so they verify each
//! mitigation for function but never observe one fire.
//!
//! A mitigation nobody has watched work is a claim, not a defence — and it is
//! how mitigations rot silently, because a refactor that disables one keeps
//! the whole suite green.
//!
//! # Two ways this test could lie, and what stops each
//!
//! 1. **"The child died" is not the assertion.** If the link check does NOT
//!    fire, the allocator decodes attacker bytes into a pointer, hands it out,
//!    and the process dies of SIGSEGV touching it. A test asserting only that
//!    the child died would PASS in exactly the case the mitigation failed. So
//!    the assertion is on the SIGNAL: SIGABRT means detected-and-refused,
//!    SIGSEGV means followed-the-poisoned-link. Opposite outcomes: disabling
//!    the check flips the signal.
//!
//! 2. **The attack has to actually reach the free list.** A free goes onto the
//!    page's `local_free`, which is only folded into the `free` list the
//!    allocator serves from once `free` runs dry (under `secure`, once an
//!    eighth of the page is free). Corrupting 32 blocks after 32 allocations
//!    poisons a list that is never walked, and the child sails through
//!    reporting a survival that tested nothing. Hence the page-exhausting
//!    drain, and the `reused` counter that makes a vacuous run visible instead
//!    of green.
//!
//! The link check is upstream's `mi_block_next` under `secure` (the free
//! lists are encoded only there, as `MI_SECURE=4`): a link whose MAC does
//! not match its block is reported as `EFAULT` "corrupted free list
//! entry", on which the default error handler aborts. The same check guards
//! the cross-thread list a page's owner collects. The overflow of a block
//! into its padding is `tests/secure.rs`'s.
#![cfg(all(feature = "secure", not(miri)))]

use std::process::Command;

use rs_alloc::tooling::mimalloc as mi;

const MARKER: &str = "RS_ALLOC_CORRUPT_CHILD";
const SURVIVED: &str = "CHILD-SURVIVED-CORRUPTION";

/// SIGABRT.
#[cfg(unix)]
const SIGABRT: i32 = 6;

/// Blocks per run. A 64 KiB small page holds about 800 blocks of 64 bytes
/// (72 with the padding), so this spans more than one page and guarantees
/// the drain exhausts one.
const N: usize = 2048;
const SZ: usize = 64;

/// Build a genuine free list and leave the freed blocks poisonable.
///
/// Freeing every OTHER block is deliberate: freeing all of them would leave
/// whole pages empty, and an empty page is retired and re-initialised — which
/// would quietly discard the corruption before it could ever be read back.
fn build_poisonable_free_list(ps: &mut [*mut u8; N]) {
    for p in ps.iter_mut() {
        *p = mi::malloc(SZ);
        assert!(!p.is_null(), "child: malloc failed");
    }
    for i in (0..N).step_by(2) {
        // SAFETY: each pointer came from `malloc` above and is freed once.
        unsafe { mi::free(ps[i]) };
    }
}

/// Drain the page so the allocator MUST fold `local_free` in and walk the
/// poisoned links, then report whether the poison was ever actually reached.
fn drain_and_report(ps: &[*mut u8; N]) -> ! {
    // `reused` is the honest-instrument half: it counts allocations that came
    // back at a corrupted block's address. A survival with reused == 0 means
    // the attack never reached the free list and the run proved NOTHING — a
    // distinction "did the child die?" cannot make, and the exact way a
    // security test rots into a vacuous pass.
    let mut reused = 0usize;
    for _ in 0..N {
        let q = mi::malloc(SZ);
        assert!(!q.is_null(), "child: malloc failed during drain");
        if (0..N).step_by(2).any(|i| ps[i] == q) {
            reused += 1;
        }
    }
    println!("{SURVIVED} reused={reused}");
    std::process::exit(0);
}

/// Scenario A — the blunt attack: overwrite the link with overflow filler.
fn child_garbage_link() -> ! {
    let mut ps = [core::ptr::null_mut::<u8>(); N];
    build_poisonable_free_list(&mut ps);

    // Overwriting the link word of a freed block is the classic heap
    // exploitation primitive: if the allocator believes it, the next
    // allocation returns an attacker-chosen address and every write through
    // that pointer is an arbitrary write. The value is the canonical overflow
    // filler ('A' repeated), trimmed to 16-alignment because an attacker's
    // target always is.
    for i in (0..N).step_by(2) {
        // SAFETY: deliberately writing to freed memory — the attack being
        // simulated, and the point of the test. The memory is still mapped
        // (the page is live and holds the free list), so this reaches the
        // allocator's metadata rather than an unmapped address.
        unsafe {
            ps[i]
                .cast::<usize>()
                .write(0x4141_4141_4141_4140_u64 as usize)
        };
    }
    drain_and_report(&ps);
}

/// Scenario B — the precise attack: flip a high bit of the link already
/// there. It needs no knowledge of the per-page keys, which is the realistic
/// threat model — an attacker who can write, but cannot read, the encoding
/// keys. The high bits of an encoded link are its MAC, which the flip
/// breaks.
fn child_flipped_link_bit() -> ! {
    let mut ps = [core::ptr::null_mut::<u8>(); N];
    build_poisonable_free_list(&mut ps);

    for i in (0..N).step_by(2) {
        // SAFETY: as above — a deliberate write to freed-but-mapped memory.
        unsafe {
            let slot = ps[i].cast::<usize>();
            slot.write(slot.read() ^ (1usize << (usize::BITS - 20)));
        }
    }
    drain_and_report(&ps);
}

/// Spawn the child in the named scenario and require an abort, not a segfault.
fn assert_child_aborts(scenario: &str) {
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, scenario)
        .arg("--test-threads=1")
        // Without this libtest CAPTURES the child's stdout, and the child ends
        // in `process::exit`, which never gives libtest the chance to reprint
        // it — so the "I survived" marker vanishes and a survival reads as a
        // silent clean exit (the same reporting-channel trap as the
        // stdout/stderr one in `foreign_free.rs`).
        .arg("--nocapture")
        .output()
        .expect("spawn child");

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !combined.contains(SURVIVED),
        "[{scenario}] the child walked a POISONED free list to completion. \
         Every corrupted link was accepted and handed out as an allocation — \
         the free-list hijack primitive is live.\n{combined}"
    );
    assert!(
        !out.status.success(),
        "[{scenario}] the child exited cleanly after its free list was \
         corrupted.\n{combined}"
    );

    // The distinction that makes these tests worth having.
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            out.status.signal(),
            Some(SIGABRT),
            "[{scenario}] the child died, but NOT on the corruption check. \
             SIGSEGV here means the allocator decoded the attacker's bytes \
             into a pointer and followed it — the mitigation did not fire, and \
             'the child died' would otherwise have been read as a pass.\n\
             {combined}"
        );
    }
}

#[test]
fn garbage_link_aborts() {
    if let Ok(s) = std::env::var(MARKER) {
        if s == "garbage" {
            child_garbage_link();
        }
        return;
    }
    assert_child_aborts("garbage");
}

#[test]
fn a_flipped_link_bit_aborts() {
    if let Ok(s) = std::env::var(MARKER) {
        if s == "flipped" {
            child_flipped_link_bit();
        }
        return;
    }
    assert_child_aborts("flipped");
}

/// The owner checks each link of the cross-thread list it collects.
/// Another thread frees two blocks of a page this thread owns, leaving
/// `b -> a` on the page's thread-free list; the child then overwrites the
/// link in `b`, with overflow filler (`plain`) or by flipping a high bit
/// (`flipped`), and collects.
#[test]
fn a_corrupted_thread_free_link_aborts() {
    if let Ok(mode) = std::env::var(MARKER) {
        let Some(mode) = mode.strip_prefix("xthread-") else {
            return;
        };
        // `keep` holds the page in use.
        let (a, b, keep) = (mi::malloc(SZ), mi::malloc(SZ), mi::malloc(SZ));
        assert!(!a.is_null() && !b.is_null() && !keep.is_null());
        let (aa, ba) = (a.expose_provenance(), b.expose_provenance());
        std::thread::spawn(move || {
            // SAFETY: live blocks of the parent thread, each freed once.
            unsafe {
                mi::free(core::ptr::with_exposed_provenance_mut(aa));
                mi::free(core::ptr::with_exposed_provenance_mut(ba));
            }
        })
        .join()
        .expect("remote free thread");
        // SAFETY: deliberately writing the link word of a freed block, still
        // mapped: the corruption under test.
        unsafe {
            let slot = b.cast::<usize>();
            slot.write(if mode == "plain" {
                0x4141_4141_4141_4140_u64 as usize
            } else {
                slot.read() ^ (1usize << (usize::BITS - 20))
            });
        }
        mi::collect(true);
        println!("{SURVIVED} reused=0");
        std::process::exit(0);
    }
    assert_child_aborts("xthread-plain");
    assert_child_aborts("xthread-flipped");
}
