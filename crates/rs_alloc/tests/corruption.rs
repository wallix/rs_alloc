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
//! # Three ways this test could lie, and what stops each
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
//!    allocator serves from once `free` runs dry. Corrupting 32 blocks after
//!    32 allocations poisons a list that is never walked — the page still has
//!    ~992 pristine blocks to hand out — and the child sails through reporting
//!    a survival that tested nothing. Hence the page-exhausting drain, and the
//!    `reused` counter that makes a vacuous run visible instead of green.
//!
//! 3. **An unaligned link is the easy case.** `aligned_out_of_segment_link_aborts`
//!    flips one high bit of the stored link instead of replacing it, so the
//!    scenario needs no knowledge of the keys.
//!
//! The link check is in `raw::block` (`mi_block_next`): a link that
//! decodes outside its page is reported as `EFAULT` "corrupted free list
//! entry", on which the default error handler aborts. The padding check is
//! `free::block_free` (`mi_check_padding`), reported as `EFAULT` "buffer
//! overflow in heap block". The encoding itself is pinned in-process by
//! `page::encode_tests`.

use std::process::Command;

const MARKER: &str = "RS_ALLOC_CORRUPT_CHILD";
const SURVIVED: &str = "CHILD-SURVIVED-CORRUPTION";

/// SIGABRT. Hardcoded rather than taken from `libc`, which is a dependency of
/// the crate but not of its integration tests.
#[cfg(unix)]
const SIGABRT: i32 = 6;

/// Blocks per run. A 64 KiB slice holds ~1024 blocks of 64 bytes, so this
/// spans more than one page and guarantees the drain exhausts one.
const N: usize = 2048;
const SZ: usize = 64;

/// Build a genuine free list and leave the freed blocks poisonable.
///
/// Freeing every OTHER block is deliberate: freeing all of them would leave
/// whole pages empty, and an empty page is retired and re-initialised — which
/// would quietly discard the corruption before it could ever be read back.
fn build_poisonable_free_list(ps: &mut [*mut u8; N]) {
    for p in ps.iter_mut() {
        *p = rs_alloc::testing::alloc::malloc(SZ);
        assert!(!p.is_null(), "child: malloc failed");
    }
    for i in (0..N).step_by(2) {
        // SAFETY: each pointer came from `malloc` above and is freed once.
        unsafe { rs_alloc::testing::free::free(ps[i]) };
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
        let q = rs_alloc::testing::alloc::malloc(SZ);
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
/// keys. Decode is `rotr(enc - k0, k0) ^ k1`, so the flipped bit lands at a
/// key-dependent position of the pointer, which leaves the page either way.
fn child_aligned_out_of_segment_link() -> ! {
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

/// Scenario C — a linear overflow of a live block: `n` bytes written past
/// the size asked for, caught by the padding check of the block's free.
///
/// The block is of the 48-byte bin, whose last 8 bytes are the padding:
/// with `size` 40 the overflow hits the canary, with less it first hits the
/// fill bytes between the request and the padding.
fn child_overflow(size: usize, n: usize, remote: bool) -> ! {
    let p = rs_alloc::testing::alloc::malloc(size);
    assert!(!p.is_null(), "child: malloc failed");
    // SAFETY: the deliberate overflow under test; it stays inside the
    // block's own bin slot, so it is the allocator's memory that is hit.
    unsafe { core::ptr::write_bytes(p.add(size), 0x41, n) };
    let addr = p as usize;
    // SAFETY: a live block freed once, by this thread or another one.
    let free = move || unsafe { rs_alloc::testing::free::free(addr as *mut u8) };
    if remote {
        std::thread::spawn(free).join().expect("child: free thread");
    } else {
        free();
    }
    println!("{SURVIVED} reused=0");
    std::process::exit(0);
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

/// True when this build has the mitigation compiled in: `secure` or a build
/// at `MI_DEBUG` > 0. The default release build stores links as plain
/// pointers and pads no block, as upstream's does.
fn mitigation_present() -> bool {
    if rs_alloc::testing::types::MI_ENCODE_FREELIST && rs_alloc::testing::types::MI_PADDING {
        return true;
    }
    eprintln!("skipped: this build neither encodes its free lists nor pads its blocks");
    false
}

#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn garbage_link_aborts() {
    if let Ok(s) = std::env::var(MARKER) {
        if s == "garbage" {
            child_garbage_link();
        }
        return;
    }
    if !mitigation_present() {
        return;
    }
    assert_child_aborts("garbage");
}

#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn aligned_out_of_segment_link_aborts() {
    if let Ok(s) = std::env::var(MARKER) {
        if s == "aligned" {
            child_aligned_out_of_segment_link();
        }
        return;
    }
    if !mitigation_present() {
        return;
    }
    assert_child_aborts("aligned");
}

/// One byte past the requested size is a fill byte: the canary is intact.
#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn one_byte_overflow_aborts_the_free() {
    if let Ok(s) = std::env::var(MARKER) {
        if s == "overflow1" {
            child_overflow(36, 1, false);
        }
        return;
    }
    if !mitigation_present() {
        return;
    }
    assert_child_aborts("overflow1");
}

/// A free from another thread checks the padding too (`mi_free_block_mt`).
#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn overflow_aborts_a_cross_thread_free() {
    if let Ok(s) = std::env::var(MARKER) {
        if s == "overflow-mt" {
            child_overflow(40, 8, true);
        }
        return;
    }
    if !mitigation_present() {
        return;
    }
    assert_child_aborts("overflow-mt");
}
