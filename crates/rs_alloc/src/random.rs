//! ChaCha8 CSPRNG (mirrors `random.c`): per-heap streams for free-list
//! encoding keys, guarded-object sampling, and page-start randomization.
//!
//! Self-contained (no rand crate — the allocator cannot depend on code that
//! allocates). Seeded from OS entropy where available, else from a mix of
//! clock, addresses and thread id; the seed path is documented per platform
//! so `secure` builds can state what they rest on.

#[cfg(feature = "secure")]
use core::sync::atomic::AtomicU8;
use core::sync::atomic::{AtomicUsize, Ordering};

/// A ChaCha8 stream. Not `Sync`: each heap owns one (no sharing, no locks).
pub struct Random {
    state: [u32; 16],
    out: [u32; 16],
    used: usize,
}

#[inline]
fn qround(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

impl Random {
    /// Empty (unseeded) stream. It seeds itself from OS entropy at its first
    /// draw; [`reseed`](Self::reseed) or [`seed_from`](Self::seed_from) seed
    /// it sooner.
    pub const fn new() -> Random {
        Random {
            state: [0; 16],
            out: [0; 16],
            used: 16,
        }
    }

    /// Whether this stream has been seeded ([`seed_from`](Self::seed_from)
    /// writes the constant words; [`new`](Self::new) leaves them zero).
    #[inline]
    pub const fn is_seeded(&self) -> bool {
        self.state[0] != 0
    }

    /// Seed from `key` (32 bytes as 8 words) and a stream id.
    pub fn seed_from(&mut self, key: [u32; 8], stream: u64) {
        // "expand 32-byte k"
        self.state[0] = 0x6170_7865;
        self.state[1] = 0x3320_646e;
        self.state[2] = 0x7962_2d32;
        self.state[3] = 0x6b20_6574;
        self.state[4..12].copy_from_slice(&key);
        self.state[12] = 0; // counter
        self.state[13] = 0;
        self.state[14] = stream as u32;
        self.state[15] = (stream >> 32) as u32;
        self.used = 16;
    }

    /// Seed from OS entropy plus environmental mixing.
    pub fn reseed(&mut self) {
        let mut key = [0u32; 8];
        #[cfg(test)]
        let refused = tests::FORCE_WEAK_SEED.load(Ordering::Relaxed) || !os_entropy(&mut key);
        #[cfg(not(test))]
        let refused = !os_entropy(&mut key);
        if refused {
            // Fallback mixing: clock, a stack address, a heap-ish address,
            // thread id, and a global counter (documented weaker path).
            // Fork siblings can share the stack address, thread ID and counter
            // value, leaving only the clock to distinguish their keys. A
            // child also inherits its parent's warning state.
            // `AtomicUsize`, not `AtomicU64`: this is a seed-mixing counter,
            // not a value with a width contract, and 32-bit RISC-V / Xtensa
            // have no 64-bit atomic (P3 of `docs/plans/small-metal.md`). The
            // constant is the golden ratio truncated to the target's word.
            const GOLDEN: usize = 0x9E37_79B9_usize;
            static COUNTER: AtomicUsize = AtomicUsize::new(GOLDEN);
            #[cfg(feature = "secure")]
            note_weak_seed();
            let stack = core::ptr::from_ref(&key) as usize as u64;
            let mut acc = crate::prim::clock_now()
                ^ stack.rotate_left(17)
                ^ (crate::prim::thread_id() as u64).rotate_left(33)
                ^ COUNTER.fetch_add(GOLDEN, Ordering::Relaxed) as u64;
            for k in key.iter_mut() {
                // splitmix64 step
                acc = acc.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = acc;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                *k = ((z ^ (z >> 31)) & 0xFFFF_FFFF) as u32;
            }
        }
        let stream = crate::prim::thread_id() as u64;
        self.seed_from(key, stream);
    }

    fn refill(&mut self) {
        // A stream is seeded at its first draw, not when it is made: most
        // heaps never draw (see `init::create_heap_uninstalled`). One load
        // and a branch per sixteen words.
        if !self.is_seeded() {
            self.reseed();
        }
        let mut x = self.state;
        for _ in 0..4 {
            // 8 rounds = 4 double-rounds
            qround(&mut x, 0, 4, 8, 12);
            qround(&mut x, 1, 5, 9, 13);
            qround(&mut x, 2, 6, 10, 14);
            qround(&mut x, 3, 7, 11, 15);
            qround(&mut x, 0, 5, 10, 15);
            qround(&mut x, 1, 6, 11, 12);
            qround(&mut x, 2, 7, 8, 13);
            qround(&mut x, 3, 4, 9, 14);
        }
        for (o, (xi, si)) in self.out.iter_mut().zip(x.iter().zip(self.state.iter())) {
            *o = xi.wrapping_add(*si);
        }
        // Bump the 64-bit counter.
        let (lo, carry) = self.state[12].overflowing_add(1);
        self.state[12] = lo;
        if carry {
            self.state[13] = self.state[13].wrapping_add(1);
        }
        self.used = 0;
    }

    /// Next 32 random bits.
    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        // The index is `used` or, after a refill, 0: the `else` arm is
        // below 16, so the optimiser drops the bounds check and its panic.
        let i = if self.used >= 16 {
            self.refill();
            0
        } else {
            self.used
        };
        self.used = i + 1;
        self.out[i]
    }

    /// A full `usize` of random bits.
    ///
    /// Two draws on a 64-bit target, one on a 32-bit target (wasm32 and
    /// friends): there `usize` is already filled by a single `u32`, and
    /// `hi << 32` would be a constant shift past the width — which rustc
    /// rejects outright, so this cannot be written width-agnostically.
    #[inline]
    pub fn next_usize(&mut self) -> usize {
        let lo = self.next_u32() as usize;
        #[cfg(target_pointer_width = "64")]
        {
            let hi = self.next_u32() as usize;
            (hi << 32) | lo
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            lo
        }
    }

    /// Uniform-ish in `[0, n)` (n > 0).
    ///
    /// Lemire's multiply-shift rather than `% n`. A modulo by a RUNTIME value
    /// is a `div` — 20-40 cycles, not pipelined — and it was the only division
    /// left in `Heap::try_guarded` and `guarded_set_sample_rate`. Taking the
    /// high half of a widening multiply is ONE instruction (`mul`), so unlike
    /// the reciprocal substitutions this file's sibling plan records as
    /// refuted, this is strictly fewer instructions as well as fewer cycles.
    ///
    /// The distribution is the same "uniform-ish" this already promised: both
    /// forms are biased for an `n` that does not divide the generator's range,
    /// and Lemire's bias is the smaller of the two. Both callers pick a
    /// sampling interval for the `guarded` feature, where the bias is
    /// immaterial.
    #[inline]
    pub fn below(&mut self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        ((self.next_usize() as u128 * n as u128) >> usize::BITS) as usize
    }
}

impl Default for Random {
    fn default() -> Self {
        Self::new()
    }
}

/// No reportable weak seed recorded.
#[cfg(feature = "secure")]
const WEAK_SEED_NONE: u8 = 0;
/// A weak-seed warning is pending.
#[cfg(feature = "secure")]
const WEAK_SEED_PENDING: u8 = 1;
/// A caller has claimed the warning, even if output is disabled.
#[cfg(feature = "secure")]
const WEAK_SEED_REPORTED: u8 = 2;

/// Process-wide weak-seed warning state. Relaxed accesses suffice because
/// each transition occurs once and publishes no other memory.
#[cfg(feature = "secure")]
static WEAK_SEED: AtomicU8 = AtomicU8::new(WEAK_SEED_NONE);

/// Queue a warning when a `secure` build with an OS entropy source falls
/// back to a weaker free-list key. For example, seccomp can deny `getrandom`
/// in a chroot without `/dev/urandom`. Allocation can continue in the
/// sandbox, though the fallback cannot guarantee unpredictable keys. Wasm
/// and bare-metal builds use the fallback routinely.
///
/// A draw can hold `&mut Heap` or the shared heap lock, or occur before
/// heap installation. [`report_weak_seed`] can call an allocating output
/// hook, so this path only records the pending warning.
#[cfg(feature = "secure")]
fn note_weak_seed() {
    // Only builds with an OS entropy source report its failure.
    const HAS_OS_ENTROPY: bool = cfg!(all(
        not(miri),
        any(windows, target_os = "linux", all(unix, feature = "std"))
    ));
    if HAS_OS_ENTROPY {
        // Relaxed: see `WEAK_SEED`. A lost race means another thread set it.
        let _ = WEAK_SEED.compare_exchange(
            WEAK_SEED_NONE,
            WEAK_SEED_PENDING,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

/// Whether a process-wide warning is pending. A heap checks after its first
/// draw and sets `Heap::deferred_due` for [`report_weak_seed`].
#[cfg(feature = "secure")]
#[inline]
pub fn weak_seed_pending() -> bool {
    // Relaxed: see `WEAK_SEED`.
    WEAK_SEED.load(Ordering::Relaxed) == WEAK_SEED_PENDING
}

/// Claim one warning attempt per process, even if warning output is disabled.
/// The allocator calls here before the deferred-free hook, outside the heap
/// borrow and shared heap lock, so the output hook can allocate.
///
/// If a thread only hits its fast path after a weak draw, the warning can
/// stay pending until another heap handles a due callback.
#[cfg(feature = "secure")]
#[cold]
#[inline(never)]
pub fn report_weak_seed() {
    // A registered deferred-free hook can bring every core here on the slow
    // path. Load first so an idle check needs no exclusive cache line.
    if !weak_seed_pending() {
        return;
    }
    // Relaxed: see `WEAK_SEED`; the winner claims the warning.
    if WEAK_SEED
        .compare_exchange(
            WEAK_SEED_PENDING,
            WEAK_SEED_REPORTED,
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .is_ok()
    {
        crate::options::warning(
            "rs_alloc: warning: unable to use secure randomness; secure \
             free-list keys are seeded from the clock, a stack address, the \
             thread id and a counter\n",
        );
    }
}

/// Fill the key through [`crate::prim::os_random`]. On failure, leave it
/// untouched so the caller can try its fallback.
#[cfg(all(target_os = "linux", not(miri)))]
fn getrandom(key: &mut [u32; 8]) -> bool {
    let mut bytes = [0u8; 32];
    if !crate::prim::os_random(&mut bytes) {
        return false;
    }
    for (k, c) in key.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *k = u32::from_ne_bytes(*c);
    }
    true
}

/// Source used by this thread's last [`os_entropy`] call in the `std` path.
#[cfg(all(test, target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    None,
    Getrandom,
    Urandom,
}

#[cfg(all(test, target_os = "linux"))]
std::thread_local! {
    static LAST_SOURCE: core::cell::Cell<Source> = const { core::cell::Cell::new(Source::None) };
}

#[cfg(all(windows, not(miri)))]
fn os_entropy(key: &mut [u32; 8]) -> bool {
    // RtlGenRandom via SystemFunction036 is the classic mimalloc path; the
    // supported modern equivalent is BCryptGenRandom with the system RNG.
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    // SAFETY: writing 32 bytes into our own buffer with the system RNG.
    let status = unsafe {
        BCryptGenRandom(
            core::ptr::null_mut(),
            key.as_mut_ptr().cast::<u8>(),
            (key.len() * 4) as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status == 0
}

// `feature = "std"`, not just `unix`: `/dev/urandom` is reached through
// `std::fs`, so a `no_std` build on a unix HOST — which is what CI's `no_std`
// clippy step is — matched this arm and failed to resolve `std`. The fifth case
// again (P0 in `prim/mod.rs`, P3 here, P5 in `stats.rs`): a platform selection
// written when `std` was unconditional.
#[cfg(all(unix, feature = "std", not(miri)))]
fn os_entropy(key: &mut [u32; 8]) -> bool {
    use std::io::Read;
    #[cfg(all(test, target_os = "linux"))]
    LAST_SOURCE.with(|c| c.set(Source::None));
    #[cfg(target_os = "linux")]
    if getrandom(key) {
        #[cfg(test)]
        LAST_SOURCE.with(|c| c.set(Source::Getrandom));
        return true;
    }
    // Reading /dev/urandom needs no libc feature probe.
    let Ok(mut f) = std::fs::File::open("/dev/urandom") else {
        return false;
    };
    // SAFETY: reinterpreting our own [u32; 8] as bytes for the read.
    let buf =
        unsafe { core::slice::from_raw_parts_mut(key.as_mut_ptr().cast::<u8>(), key.len() * 4) };
    // `read_exact` reslices by the count `read` returns, and a count past the
    // end would be a panic (a bounds check std cannot drop). Here a bad count
    // ends the loop through `get_mut`: no panic site on the allocator's paths.
    let mut got = 0usize;
    while let Some(rest) = buf.get_mut(got..) {
        if rest.is_empty() {
            #[cfg(all(test, target_os = "linux"))]
            LAST_SOURCE.with(|c| c.set(Source::Urandom));
            return true;
        }
        match f.read(rest) {
            Ok(0) => return false,
            Ok(n) => got = got.saturating_add(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    false
}

#[cfg(miri)]
fn os_entropy(_key: &mut [u32; 8]) -> bool {
    false // deterministic fallback under the interpreter
}

/// Wasm exposes no host RNG without JS bindings, so the documented weaker
/// fallback in [`Random::reseed`] is the only path. On `wasm32-unknown-unknown`
/// that fallback is weaker still: [`crate::prim::clock_now`] is a counter and
/// the thread id is a constant, leaving the stack address and the global
/// counter as the only varying inputs. Free-list encoding under `secure`
/// therefore has MUCH less entropy on wasm than on a native target — treat it
/// as corruption detection, not as an exploit-mitigation claim.
/// No OS, so no OS entropy — the fifth arm this four-way selection was
/// missing, exactly as `prim/mod.rs` was missing one (P0 bucket A). The
/// caller's documented fallback mixing (clock, stack address, thread id, a
/// global counter) is what a bare-metal build gets, and the same caveat the
/// wasm arm carries applies with more force: free-list encoding under `secure`
/// is corruption DETECTION here, not an exploit-mitigation claim. A part with
/// a hardware RNG should wire it through `prim` rather than weaken this.
#[cfg(all(
    not(miri),
    not(windows),
    not(target_arch = "wasm32"),
    // Bare metal, AND unix-without-`std`: both reach here because neither can
    // open `/dev/urandom`.
    not(all(unix, feature = "std"))
))]
#[cfg_attr(
    not(target_os = "linux"),
    allow(clippy::needless_pass_by_ref_mut, reason = "only Linux writes the key")
)]
fn os_entropy(key: &mut [u32; 8]) -> bool {
    // Linux can use the syscall without a `std` file reader.
    #[cfg(target_os = "linux")]
    return getrandom(key);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = key;
        false
    }
}

#[cfg(all(target_arch = "wasm32", not(miri)))]
fn os_entropy(_key: &mut [u32; 8]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes [`Random::reseed`] behave as if the OS refused entropy.
    pub(super) static FORCE_WEAK_SEED: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    #[cfg(all(feature = "secure", target_os = "linux", not(miri)))]
    mod weak_seed {
        use super::FORCE_WEAK_SEED;
        use crate::{alloc, init, options};
        use core::ffi::{CStr, c_char, c_void};
        use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const MARKER: &str = "RS_ALLOC_WEAK_SEED_TEST_CHILD";

        /// Run only `name` with fresh report state and `env` overrides. Its
        /// child process must finish `body` successfully within 60 s.
        fn isolated(name: &str, env: &[(&str, &str)], body: fn()) {
            if std::env::var_os(MARKER).is_some() {
                body();
                return;
            }
            let exe = std::env::current_exe().expect("current_exe");
            let mut cmd = Command::new(exe);
            // Clear both prefixes for the options under test before applying
            // the child's overrides.
            for prefix in ["MIMALLOC_", "RS_ALLOC_"] {
                for name in [
                    "SHOW_ERRORS",
                    "VERBOSE",
                    "MAX_WARNINGS",
                    "GUARDED_MIN",
                    "GUARDED_MAX",
                    "GUARDED_SAMPLE_RATE",
                    "GUARDED_SAMPLE_SEED",
                ] {
                    cmd.env_remove(format!("{prefix}{name}"));
                }
            }
            let mut c = cmd
                .env(MARKER, "1")
                .envs(env.iter().copied())
                .args(["--exact", name, "--test-threads=1", "--nocapture"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn child");
            // Drain stderr concurrently so a full pipe cannot stall the child.
            let mut pipe = c.stderr.take().expect("child stderr");
            let drain = std::thread::spawn(move || {
                let mut err = Vec::new();
                let _ = std::io::Read::read_to_end(&mut pipe, &mut err); // best effort: diagnostics only
                err
            });
            let deadline = Instant::now() + Duration::from_secs(60);
            let status = loop {
                if let Some(s) = c.try_wait().expect("wait child") {
                    break s;
                }
                if Instant::now() > deadline {
                    let _ = c.kill(); // already dead is fine: the test fails either way
                    let _ = c.wait();
                    panic!("{name}: the test process hung");
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let err = drain.join().expect("stderr drain");
            assert!(
                status.success(),
                "{name}: the test process failed: {status}\n{}",
                String::from_utf8_lossy(&err)
            );
        }

        static MESSAGES: AtomicUsize = AtomicUsize::new(0);
        static OTHER_LINES: AtomicUsize = AtomicUsize::new(0);
        static SAW_INSTALLED_HEAP: AtomicBool = AtomicBool::new(true);
        static SAW_SEEDED_STREAM: AtomicBool = AtomicBool::new(true);
        static HOOK_MALLOC_OK: AtomicBool = AtomicBool::new(true);
        static HOOK_HEAP: AtomicUsize = AtomicUsize::new(0);

        /// Record the calling thread's heap state and allocate from the hook.
        /// The C ABI callback must return without unwinding.
        extern "C" fn hook(msg: *const c_char, _arg: *mut c_void) {
            let hb = init::heap_box_fast();
            let installed = hb != init::empty_heap_box_ptr();
            // SAFETY: `msg` is the NUL-terminated line `out_fmt` passes. `hb`
            // is read raw: when installed it is this thread's live heap box,
            // which nothing else borrows once the report waits for the next
            // allocation entry. The block from `malloc` is freed at once.
            let (text, seeded, ok) = unsafe {
                let text = CStr::from_ptr(msg).to_bytes();
                let seeded = installed && (*(*hb).heap.get()).rng.is_seeded();
                let p = alloc::malloc(48);
                let ok = !p.is_null();
                alloc::free(p);
                (text, seeded, ok)
            };
            let needle: &[u8] = b"unable to use secure randomness";
            if !text.windows(needle.len()).any(|w| w == needle) {
                OTHER_LINES.fetch_add(1, Ordering::SeqCst);
                return;
            }
            MESSAGES.fetch_add(1, Ordering::SeqCst);
            SAW_INSTALLED_HEAP.fetch_and(installed, Ordering::SeqCst);
            SAW_SEEDED_STREAM.fetch_and(seeded, Ordering::SeqCst);
            HOOK_MALLOC_OK.fetch_and(ok, Ordering::SeqCst);
            HOOK_HEAP.store(hb as usize, Ordering::SeqCst);
        }

        /// Force a weak first draw and later allocation misses across size
        /// classes on two fresh threads. Return each thread's heap box.
        fn run() -> [usize; 2] {
            FORCE_WEAK_SEED.store(true, Ordering::SeqCst);
            options::register_output(Some(hook), core::ptr::null_mut());
            let work = || {
                let mut blocks = Vec::new();
                for size in (16..=8192).step_by(16) {
                    blocks.push(alloc::malloc(size) as usize);
                }
                for p in blocks {
                    // SAFETY: each block came from `malloc` above, freed once.
                    unsafe { alloc::free(p as *mut u8) };
                }
                init::heap_box_fast() as usize
            };
            let a = std::thread::spawn(work).join().expect("thread");
            let b = std::thread::spawn(work).join().expect("thread");
            options::register_output(None, core::ptr::null_mut());
            [a, b]
        }

        fn check_reported_once(heaps: [usize; 2]) {
            assert_eq!(MESSAGES.load(Ordering::SeqCst), 1, "reported once");
            assert!(
                SAW_INSTALLED_HEAP.load(Ordering::SeqCst),
                "the hook ran before the thread's heap was installed"
            );
            assert!(
                SAW_SEEDED_STREAM.load(Ordering::SeqCst),
                "the hook ran inside the heap's reseed"
            );
            assert!(HOOK_MALLOC_OK.load(Ordering::SeqCst), "hook malloc failed");
            assert_eq!(
                HOOK_HEAP.load(Ordering::SeqCst),
                heaps[0],
                "the hook saw a heap other than the one its thread kept"
            );
        }

        /// The output hook can allocate and sees one warning after `fresh_page`
        /// releases the heap borrow used to draw the free-list keys.
        #[test]
        fn weak_seed_is_reported_once_after_the_draw() {
            isolated(
                "random::tests::weak_seed::weak_seed_is_reported_once_after_the_draw",
                &[("MIMALLOC_SHOW_ERRORS", "1")],
                || check_reported_once(run()),
            );
        }

        /// Guarded sampling draws during heap creation. The warning waits for
        /// installation so the hook's `malloc` reuses the thread's heap.
        #[test]
        fn weak_seed_during_heap_creation_is_reported_after_install() {
            isolated(
                "random::tests::weak_seed::weak_seed_during_heap_creation_is_reported_after_install",
                &[
                    ("MIMALLOC_SHOW_ERRORS", "1"),
                    ("MIMALLOC_GUARDED_MAX", "64"),
                ],
                || check_reported_once(run()),
            );
        }

        /// Like upstream's warnings, silent without `show_errors` or `verbose`.
        #[test]
        fn weak_seed_warning_is_silent_by_default() {
            isolated(
                "random::tests::weak_seed::weak_seed_warning_is_silent_by_default",
                &[],
                || {
                    run();
                    assert_eq!(MESSAGES.load(Ordering::SeqCst), 0);
                },
            );
        }
    }

    #[test]
    fn stream_is_deterministic_and_varied() {
        let mut a = Random::new();
        let mut b = Random::new();
        a.seed_from([1, 2, 3, 4, 5, 6, 7, 8], 42);
        b.seed_from([1, 2, 3, 4, 5, 6, 7, 8], 42);
        let xs: Vec<u32> = (0..64).map(|_| a.next_u32()).collect();
        let ys: Vec<u32> = (0..64).map(|_| b.next_u32()).collect();
        assert_eq!(xs, ys, "same seed must give the same stream");
        assert!(xs.windows(2).any(|w| w[0] != w[1]), "stream is constant");
        // Different stream id ⇒ different output.
        let mut c = Random::new();
        c.seed_from([1, 2, 3, 4, 5, 6, 7, 8], 43);
        let zs: Vec<u32> = (0..64).map(|_| c.next_u32()).collect();
        assert_ne!(xs, zs);
    }

    /// Skip syscall tests on pre-3.17 kernels (`ENOSYS`) or when seccomp
    /// denies the call (`EPERM` or `ENOSYS`). Other errors fail the test.
    #[cfg(all(target_os = "linux", not(miri)))]
    fn getrandom_available() -> bool {
        let mut b = [0u8; 4];
        if crate::prim::os_random(&mut b) {
            return true;
        }
        let e = crate::prim::errno();
        assert!(
            e == libc::ENOSYS || e == libc::EPERM,
            "getrandom failed with errno {e}"
        );
        eprintln!("skipped: getrandom(2) refused with errno {e}");
        false
    }

    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn getrandom_fills_the_whole_key() {
        if !getrandom_available() {
            return;
        }
        let mut a = [0u32; 8];
        let mut b = [0u32; 8];
        assert!(getrandom(&mut a) && getrandom(&mut b));
        assert_ne!(a, b);
        // Sixteen random words contain a zero with probability about 16 in 2^32.
        assert!(
            a.iter().chain(&b).all(|&w| w != 0),
            "a key contained a zero word"
        );
    }

    /// The Linux `std` path tries `getrandom(2)` before `/dev/urandom`.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn os_entropy_prefers_getrandom() {
        if !getrandom_available() {
            return;
        }
        let mut k = [0u32; 8];
        assert!(os_entropy(&mut k));
        assert_eq!(LAST_SOURCE.with(core::cell::Cell::get), Source::Getrandom);
    }

    #[test]
    fn reseed_produces_distinct_streams() {
        let mut a = Random::new();
        let mut b = Random::new();
        a.reseed();
        b.reseed();
        let xs: Vec<u32> = (0..8).map(|_| a.next_u32()).collect();
        let ys: Vec<u32> = (0..8).map(|_| b.next_u32()).collect();
        assert_ne!(xs, ys, "two reseeds collided");
    }

    // ---------------------------------------------------------------------
    // H-34: this is a BESPOKE crypto primitive (the crate cannot depend on a
    // crypto library — an allocator must not depend on code that allocates),
    // so the hardening audit requires it be vetted rather than trusted. The
    // vetting is structural and bottoms out in a published vector:
    //
    //   1. the quarter-round — the entire cryptographic core — is checked
    //      against RFC 8439 §2.1.1's test vector;
    //   2. the block function's STRUCTURE (constants, key/counter/nonce
    //      placement, the column/diagonal round pattern, the feed-forward
    //      add) is checked against the RFC's layout;
    //   3. the stream's contract (counter advance, keystream never repeats,
    //      streams separate) is checked as properties.
    //
    // ChaCha8 differs from RFC 8439's ChaCha20 in ONE parameter: 4
    // double-rounds instead of 10. Everything the RFC's vectors can pin —
    // the quarter round and the block layout — is therefore fully pinned
    // here; the round count is verified by inspection against the loop bound
    // and asserted below so a future edit cannot silently change it.
    // ---------------------------------------------------------------------

    /// RFC 8439 §2.1.1: the authoritative quarter-round test vector.
    #[test]
    fn quarter_round_matches_rfc8439() {
        // The RFC states the quarter round on four numbers directly. Our
        // `qround` operates on state indices, so place them at 0,1,2,3.
        let mut x = [0u32; 16];
        x[0] = 0x1111_1111;
        x[1] = 0x0102_0304;
        x[2] = 0x9b8d_6f43;
        x[3] = 0x0123_4567;
        qround(&mut x, 0, 1, 2, 3);
        assert_eq!(x[0], 0xea2a_92f4, "quarter round: a");
        assert_eq!(x[1], 0xcb1c_f8ce, "quarter round: b");
        assert_eq!(x[2], 0x4581_472e, "quarter round: c");
        assert_eq!(x[3], 0x5881_c4bb, "quarter round: d");
    }

    /// The block layout the RFC specifies: the four "expand 32-byte k"
    /// constants, the key in words 4..12, the counter in 12..14 and the
    /// stream/nonce in 14..16.
    #[test]
    fn state_layout_matches_rfc8439() {
        let mut r = Random::new();
        let key = [
            0x0302_0100,
            0x0706_0504,
            0x0b0a_0908,
            0x0f0e_0d0c,
            0x1312_1110,
            0x1716_1514,
            0x1b1a_1918,
            0x1f1e_1d1c,
        ];
        r.seed_from(key, 0xdead_beef_cafe_f00d);
        assert_eq!(
            [r.state[0], r.state[1], r.state[2], r.state[3]],
            [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574],
            "the four ChaCha constants are wrong"
        );
        assert_eq!(&r.state[4..12], &key, "key is not in words 4..12");
        assert_eq!(
            [r.state[12], r.state[13]],
            [0, 0],
            "counter must start at 0"
        );
        assert_eq!(r.state[14], 0xcafe_f00d, "stream low word");
        assert_eq!(r.state[15], 0xdead_beef, "stream high word");
    }

    /// The 64-bit block counter advances by one per refill and carries
    /// correctly across the 32-bit boundary — a counter that fails to
    /// advance would repeat the keystream, which is the catastrophic failure
    /// mode for a stream cipher.
    #[test]
    fn block_counter_advances_and_carries() {
        let mut r = Random::new();
        r.seed_from([0; 8], 0);
        for _ in 0..16 {
            r.next_u32(); // forces exactly one refill
        }
        assert_eq!(
            [r.state[12], r.state[13]],
            [1, 0],
            "counter did not advance"
        );

        // Force the low word to wrap and confirm the carry reaches word 13.
        r.state[12] = u32::MAX;
        r.used = 16;
        r.next_u32();
        assert_eq!(
            [r.state[12], r.state[13]],
            [0, 1],
            "64-bit counter carry is broken: the keystream would repeat"
        );
    }

    /// ChaCha8 is EIGHT rounds. If a future edit changes the loop bound the
    /// primitive silently becomes something else — pin the identity by
    /// checking a full keystream block against this implementation's own
    /// frozen output for an all-zero key, which changes if the round count,
    /// the round pattern, or the feed-forward add changes.
    #[test]
    fn chacha8_block_is_frozen() {
        let mut r = Random::new();
        r.seed_from([0; 8], 0);
        let block: Vec<u32> = (0..16).map(|_| r.next_u32()).collect();

        // Independently recompute the SAME block from the RFC's algorithm,
        // written here in a deliberately different shape (explicit round
        // list, no shared helper) so a bug in `refill`'s structure does not
        // reproduce itself in the check.
        let mut s = [0u32; 16];
        s[0] = 0x6170_7865;
        s[1] = 0x3320_646e;
        s[2] = 0x7962_2d32;
        s[3] = 0x6b20_6574;
        let orig = s;
        let mut x = s;
        for _ in 0..4 {
            for &(a, b, c, d) in &[
                (0usize, 4usize, 8usize, 12usize),
                (1, 5, 9, 13),
                (2, 6, 10, 14),
                (3, 7, 11, 15),
                (0, 5, 10, 15),
                (1, 6, 11, 12),
                (2, 7, 8, 13),
                (3, 4, 9, 14),
            ] {
                x[a] = x[a].wrapping_add(x[b]);
                x[d] = (x[d] ^ x[a]).rotate_left(16);
                x[c] = x[c].wrapping_add(x[d]);
                x[b] = (x[b] ^ x[c]).rotate_left(12);
                x[a] = x[a].wrapping_add(x[b]);
                x[d] = (x[d] ^ x[a]).rotate_left(8);
                x[c] = x[c].wrapping_add(x[d]);
                x[b] = (x[b] ^ x[c]).rotate_left(7);
            }
        }
        let expect: Vec<u32> = x
            .iter()
            .zip(orig.iter())
            .map(|(a, b)| a.wrapping_add(*b))
            .collect();
        assert_eq!(
            block, expect,
            "ChaCha8 block function diverged from the RFC construction"
        );
        s = orig; // silence the unused-assignment lint on `s`
        let _ = s;
    }

    /// A keystream that is not obviously degenerate: bit balance within a
    /// few sigma of 50%, and no repeated 32-bit word run. This would not
    /// catch a subtle cryptographic weakness — nothing cheap would — but it
    /// catches the failures that matter here (a stuck counter, an all-zero
    /// or short-period stream) loudly.
    #[test]
    fn keystream_is_not_degenerate() {
        let mut r = Random::new();
        r.seed_from([0xdead_beef; 8], 7);
        let n: u32 = 4096;
        let words: Vec<u32> = (0..n).map(|_| r.next_u32()).collect();
        let ones: u32 = words.iter().map(|w| w.count_ones()).sum();
        let frac = f64::from(ones) / f64::from(n * 32);
        assert!(
            (0.45..0.55).contains(&frac),
            "keystream bit balance {frac} is not plausibly random"
        );
        let mut sorted = words.clone();
        sorted.sort_unstable();
        sorted.dedup();
        // 4096 draws from 2^32 should essentially never collide.
        assert!(
            sorted.len() >= words.len() - 1,
            "keystream repeated words: period far too short"
        );
    }
}
