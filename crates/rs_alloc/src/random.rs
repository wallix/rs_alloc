//! ChaCha20 CSPRNG (`random.c`): per-theap contexts for free-list encoding
//! keys, guarded-object sampling and free-list randomization.
//!
//! Self-contained (no rand crate: the allocator cannot depend on code that
//! allocates). The OS random source keys each theap's context.

// The OS source is the backend's (`prim::os_random`); only the tests read
// through raw pointers.
#![cfg_attr(not(test), forbid(unsafe_code))]

/// `MI_CHACHA_ROUNDS`.
const CHACHA_ROUNDS: usize = 20;

/// Whether this build has an OS random source at all. Where it has none
/// (wasm, bare metal, Miri) [`RandomCtx::init`] seeds weakly without the
/// warning, as upstream's `__wasi__` build does.
const HAS_OS_RANDOM: bool = cfg!(all(
    not(miri),
    any(windows, target_os = "linux", all(unix, feature = "std"))
));

/// `mi_random_ctx_t`: ChaCha20 with a 64-bit counter and a 64-bit nonce.
/// `input` holds the constants in words 0..4, the key in 4..12, the counter
/// in 12..14 and the nonce in 14..16. Not `Sync`: each theap owns one.
pub struct RandomCtx {
    input: [u32; 16],
    output: [u32; 16],
    output_available: u32,
    weak: bool,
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

impl RandomCtx {
    /// Zeroed, uninitialized context, for [`init`](Self::init),
    /// [`init_weak`](Self::init_weak) or [`split`](Self::split) to
    /// initialize where it will live. The block function maps the zero state
    /// to zero output, which [`next_usize`](Self::next_usize) never returns:
    /// a draw from a context still in this state keys it first
    /// ([`init_quiet`](Self::init_quiet)).
    pub const fn new() -> RandomCtx {
        RandomCtx {
            input: [0; 16],
            output: [0; 16],
            output_available: 0,
            weak: false,
        }
    }

    /// `mi_random_is_initialized`.
    #[inline]
    pub const fn is_initialized(&self) -> bool {
        self.input[0] != 0
    }

    /// Whether the key came from [`os_random_weak`] instead of the OS.
    #[inline]
    #[cfg_attr(not(test), allow(dead_code, reason = "the unit tests call it"))]
    pub const fn is_weak(&self) -> bool {
        self.weak
    }

    /// `chacha_block`.
    fn chacha_block(&mut self) {
        // scramble into `x`
        let mut x = self.input;
        for _ in 0..CHACHA_ROUNDS / 2 {
            qround(&mut x, 0, 4, 8, 12);
            qround(&mut x, 1, 5, 9, 13);
            qround(&mut x, 2, 6, 10, 14);
            qround(&mut x, 3, 7, 11, 15);
            qround(&mut x, 0, 5, 10, 15);
            qround(&mut x, 1, 6, 11, 12);
            qround(&mut x, 2, 7, 8, 13);
            qround(&mut x, 3, 4, 9, 14);
        }

        // add scrambled data to the initial state
        for (o, (xi, ii)) in self.output.iter_mut().zip(x.iter().zip(&self.input)) {
            *o = xi.wrapping_add(*ii);
        }
        self.output_available = 16;

        // increment the counter for the next round
        self.input[12] = self.input[12].wrapping_add(1);
        if self.input[12] == 0 {
            self.input[13] = self.input[13].wrapping_add(1);
            if self.input[13] == 0 {
                // and keep increasing into the nonce
                self.input[14] = self.input[14].wrapping_add(1);
            }
        }
    }

    /// `chacha_next32`.
    #[inline]
    fn chacha_next32(&mut self) -> u32 {
        if self.output_available == 0 {
            self.chacha_block();
        }
        // `output_available` is in 1..=16 here. The mask states that bound
        // to the optimiser, which then drops the bounds check and its panic.
        let i = 16usize.wrapping_sub(self.output_available as usize) & 15;
        let x = self.output[i];
        self.output[i] = 0; // reset once the data is handed out
        self.output_available = self.output_available.wrapping_sub(1);
        x
    }

    /// `chacha_init`. The key words are read little-endian, as RFC 8439
    /// does.
    pub(crate) fn chacha_init(&mut self, key: &[u8; 32], nonce: u64) {
        self.output_available = 0;
        self.output = [0; 16];
        // "expand 32-byte k"
        self.input[0] = 0x6170_7865;
        self.input[1] = 0x3320_646e;
        self.input[2] = 0x7962_2d32;
        self.input[3] = 0x6b20_6574;
        for (w, c) in self.input[4..12].iter_mut().zip(key.as_chunks::<4>().0) {
            *w = u32::from_le_bytes(*c);
        }
        self.input[12] = 0;
        self.input[13] = 0;
        self.input[14] = nonce as u32;
        self.input[15] = (nonce >> 32) as u32;
    }

    /// `chacha_split`.
    fn chacha_split(&self, nonce: u64, ctx_new: &mut RandomCtx) {
        *ctx_new = RandomCtx::new();
        ctx_new.weak = self.weak;
        ctx_new.input = self.input;
        ctx_new.input[12] = 0;
        ctx_new.input[13] = 0;
        ctx_new.input[14] = nonce as u32;
        ctx_new.input[15] = (nonce >> 32) as u32;
        // do not reuse nonces!
        debug_assert!(
            self.input[14] != ctx_new.input[14] || self.input[15] != ctx_new.input[15],
            "chacha_split: nonce reused"
        );
        ctx_new.chacha_block();
    }

    /// `_mi_random_split`: initialize `ctx_new` as an independent stream
    /// under this context's key. The nonce is the new context's address
    /// xor-ed with a draw from this one.
    pub fn split(&mut self, ctx_new: &mut RandomCtx) {
        let nonce_rnd = self.next_usize();
        let nonce = core::ptr::from_mut(ctx_new).addr() ^ nonce_rnd;
        self.chacha_split(nonce as u64, ctx_new);
    }

    /// `_mi_random_next`: a full `usize` of random bits, never zero.
    #[inline]
    pub fn next_usize(&mut self) -> usize {
        if !self.is_initialized() {
            self.init_quiet();
        }
        loop {
            #[cfg(target_pointer_width = "64")]
            let r = {
                let hi = self.chacha_next32() as usize;
                (hi << 32) | self.chacha_next32() as usize
            };
            #[cfg(not(target_pointer_width = "64"))]
            let r = self.chacha_next32() as usize;
            if r != 0 {
                return r;
            }
        }
    }

    /// `mi_random_init_ex`. The nonce is this context's address, so the
    /// context must already be where it will live.
    fn init_ex(&mut self, use_weak: bool) {
        if self.key_from_os(use_weak) && !use_weak {
            crate::options::warning_message("unable to use secure randomness\n");
        }
    }

    /// The part of `mi_random_init_ex` around its warning: key this context
    /// from the OS, or from [`os_random_weak`] when `use_weak` is set or the
    /// OS refuses. Returns whether the weak source was used.
    fn key_from_os(&mut self, use_weak: bool) -> bool {
        let mut key = [0u8; 32];
        #[cfg(test)]
        let refused = tests::FORCE_WEAK_SEED.load(core::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        let refused = false;
        let weak = use_weak || refused || !prim_random_buf(&mut key);
        if weak {
            // if we fail to get random data from the OS, we fall back to a
            // weak random source based on the current time
            let mut x = os_random_weak(0);
            for c in key.as_chunks_mut::<4>().0 {
                x = random_shuffle(x);
                *c = (x as u32).to_le_bytes();
                x = x.wrapping_add(1);
            }
        }
        self.weak = weak;
        let nonce = core::ptr::from_mut(self).addr();
        self.chacha_init(&key, nonce as u64);
        weak
    }

    /// `_mi_random_init`: key from the OS random source. When the OS refuses,
    /// warn and fall back to [`os_random_weak`].
    pub fn init(&mut self) {
        self.init_ex(!HAS_OS_RANDOM);
    }

    /// `_mi_random_init_weak`: key from [`os_random_weak`] without asking
    /// the OS.
    #[cfg_attr(not(test), allow(dead_code, reason = "the unit tests call it"))]
    pub fn init_weak(&mut self) {
        self.init_ex(true);
    }

    /// `_mi_random_reinit_if_weak`.
    #[cfg_attr(
        not(all(any(unix, windows), feature = "std")),
        allow(dead_code, reason = "the process-init hook re-keys a weak context")
    )]
    pub fn reinit_if_weak(&mut self) {
        if self.weak {
            self.init();
        }
    }

    /// [`init`](Self::init) without the warning, for callers that cannot
    /// run the output hook: it may allocate, and they hold a heap borrow or
    /// allocator locks. A refusal leaves a weak key and `weak` set.
    #[cold]
    #[inline(never)]
    pub(crate) fn init_quiet(&mut self) {
        let _ = self.key_from_os(!HAS_OS_RANDOM); // the outcome is in `self.weak`
    }

    /// Re-key this context in a forked child, where it would otherwise
    /// continue its parent's stream. Quiet: the fork handler runs with
    /// allocator locks held.
    #[cfg(all(unix, not(miri)))]
    pub(crate) fn init_in_fork_child(&mut self) {
        self.init_quiet();
    }
}

impl Default for RandomCtx {
    fn default() -> Self {
        Self::new()
    }
}

/// `_mi_os_random_weak`: a nonzero value from the clock and the address of
/// this function (which ASLR randomizes).
pub fn os_random_weak(extra_seed: usize) -> usize {
    let mut x = (os_random_weak as fn(usize) -> usize as usize) ^ extra_seed;
    x ^= crate::prim::prim_clock_now() as usize;
    // and do a few randomization steps
    let max = ((x ^ (x >> 17)) & 0x0F) + 1;
    let mut i = 0;
    while i < max || x == 0 {
        x = random_shuffle(x);
        i += 1;
        x = x.wrapping_add(1);
    }
    x
}

/// `_mi_random_shuffle`: a cheap bijective mix (splitmix64 / Wellons'
/// 32-bit finalizer); 0 maps from 17 so the stream never sticks at zero.
pub const fn random_shuffle(x: usize) -> usize {
    let mut x = if x == 0 { 17 } else { x };
    #[cfg(target_pointer_width = "64")]
    {
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        x ^= x >> 16;
        x = x.wrapping_mul(0x7feb_352d);
        x ^= x >> 15;
        x = x.wrapping_mul(0x846c_a68b);
        x ^= x >> 16;
    }
    x
}

/// Source used by this thread's last [`prim_random_buf`] call in the `std`
/// path.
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

/// `_mi_prim_random_buf`: fill the key from the OS. On failure the caller
/// falls back to [`os_random_weak`].
#[cfg(all(windows, not(miri)))]
fn prim_random_buf(key: &mut [u8; 32]) -> bool {
    crate::prim::os_random(key)
}

/// `_mi_prim_random_buf`: `getrandom(2)` on Linux, then `/dev/urandom`, as
/// upstream's unix prim. `feature = "std"` because the file is read through
/// `std::fs`.
#[cfg(all(unix, feature = "std", not(miri)))]
fn prim_random_buf(key: &mut [u8; 32]) -> bool {
    use std::io::Read;
    #[cfg(all(test, target_os = "linux"))]
    LAST_SOURCE.with(|c| c.set(Source::None));
    #[cfg(target_os = "linux")]
    if crate::prim::os_random(key) {
        #[cfg(test)]
        LAST_SOURCE.with(|c| c.set(Source::Getrandom));
        return true;
    }
    let Ok(mut f) = std::fs::File::open("/dev/urandom") else {
        return false;
    };
    // `read_exact` reslices by the count `read` returns, and a count past the
    // end would be a panic (a bounds check std cannot drop). Here a bad count
    // ends the loop through `get_mut`: no panic site on the allocator's paths.
    let mut got = 0usize;
    while let Some(rest) = key.get_mut(got..) {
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
fn prim_random_buf(_key: &mut [u8; 32]) -> bool {
    false // deterministic fallback under the interpreter
}

/// Bare metal and unix without `std`: only Linux has a source, the syscall.
/// Elsewhere the key is weak ([`HAS_OS_RANDOM`]), so free-list encoding under
/// `secure` is corruption detection there, not an exploit mitigation. A part
/// with a hardware RNG should wire it through `prim`.
#[cfg(all(
    not(miri),
    not(windows),
    not(target_arch = "wasm32"),
    not(all(unix, feature = "std"))
))]
#[cfg_attr(
    not(target_os = "linux"),
    allow(clippy::needless_pass_by_ref_mut, reason = "only Linux writes the key")
)]
fn prim_random_buf(key: &mut [u8; 32]) -> bool {
    #[cfg(target_os = "linux")]
    return crate::prim::os_random(key);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = key;
        false
    }
}

/// Wasm exposes no host RNG without JS bindings. On `wasm32-unknown-unknown`
/// [`crate::prim::prim_clock_now`] is a counter, so [`os_random_weak`] varies
/// little: free-list encoding under `secure` is corruption detection there,
/// not an exploit mitigation.
#[cfg(all(target_arch = "wasm32", not(miri)))]
fn prim_random_buf(_key: &mut [u8; 32]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes [`RandomCtx::init`] behave as if the OS refused entropy.
    pub(super) static FORCE_WEAK_SEED: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    #[cfg(all(target_os = "linux", not(miri)))]
    mod weak_seed {
        use super::FORCE_WEAK_SEED;
        use crate::options;
        use crate::{alloc, free};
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
                for name in ["SHOW_ERRORS", "VERBOSE", "MAX_WARNINGS"] {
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

        /// Whether a theap keys a random context: its free-list keys or
        /// its guarded sampling need one.
        const KEYED: bool = crate::page::ENCODE_FREELIST || crate::page::GUARDED;

        static MESSAGES: AtomicUsize = AtomicUsize::new(0);
        static HOOK_MALLOC_OK: AtomicBool = AtomicBool::new(true);

        /// Count the warning and allocate from the hook. The C ABI callback
        /// must return without unwinding.
        extern "C" fn hook(msg: *const c_char, _arg: *mut c_void) {
            // SAFETY: `msg` is the NUL-terminated line `out_fmt` passes. The
            // block from `malloc` is freed at once.
            let (text, ok) = unsafe {
                let p = alloc::malloc(48);
                free::free(p);
                (CStr::from_ptr(msg).to_bytes(), !p.is_null())
            };
            let needle: &[u8] = b"unable to use secure randomness";
            if text.windows(needle.len()).any(|w| w == needle) {
                MESSAGES.fetch_add(1, Ordering::SeqCst);
                HOOK_MALLOC_OK.fetch_and(ok, Ordering::SeqCst);
            }
        }

        /// Make the OS refuse, then initialize a theap on each of two fresh
        /// threads. Returns whether each thread's theap ended up weak.
        fn run() -> [bool; 2] {
            FORCE_WEAK_SEED.store(true, Ordering::SeqCst);
            // SAFETY: `hook` ignores its context and may be called from any thread.
            unsafe { options::register_output(Some(hook), core::ptr::null_mut()) };
            let work = || {
                let blocks: Vec<usize> = (16..=8192)
                    .step_by(16)
                    .map(|size| alloc::malloc(size) as usize)
                    .collect();
                // SAFETY: each block came from `malloc` above, freed once.
                unsafe {
                    for p in blocks {
                        free::free(p as *mut u8);
                    }
                }
                crate::theap::theap_main().random_is_weak()
            };
            let a = std::thread::spawn(work).join().expect("thread");
            let b = std::thread::spawn(work).join().expect("thread");
            // SAFETY: no function is registered.
            unsafe { options::register_output(None, core::ptr::null_mut()) };
            [a, b]
        }

        /// `mi_random_init_ex` warns at each theap initialization the OS
        /// refuses. An output hook that allocates returns.
        #[test]
        fn weak_seed_warns_at_heap_init_and_the_hook_may_allocate() {
            if !KEYED {
                return;
            }
            isolated(
                "random::tests::weak_seed::weak_seed_warns_at_heap_init_and_the_hook_may_allocate",
                &[("MIMALLOC_SHOW_ERRORS", "1")],
                || {
                    assert_eq!(run(), [true, true], "heaps not marked weak");
                    assert_eq!(MESSAGES.load(Ordering::SeqCst), 2, "one per thread");
                    assert!(HOOK_MALLOC_OK.load(Ordering::SeqCst), "hook malloc failed");
                },
            );
        }

        /// Like upstream's warnings, silent without `show_errors` or `verbose`.
        #[test]
        fn weak_seed_warning_is_silent_by_default() {
            if !KEYED {
                return;
            }
            isolated(
                "random::tests::weak_seed::weak_seed_warning_is_silent_by_default",
                &[],
                || {
                    assert_eq!(run(), [true, true], "heaps not marked weak");
                    assert_eq!(MESSAGES.load(Ordering::SeqCst), 0);
                },
            );
        }
    }

    /// RFC 8439 §2.3.2 key: bytes 0x00..=0x1f.
    const RFC_KEY: [u8; 32] = {
        let mut k = [0u8; 32];
        let mut i = 0;
        while i < 32 {
            k[i] = i as u8;
            i += 1;
        }
        k
    };

    fn ctx(key: &[u8; 32], nonce: u64) -> RandomCtx {
        let mut r = RandomCtx::new();
        r.chacha_init(key, nonce);
        r
    }

    fn draw(r: &mut RandomCtx, n: usize) -> Vec<u32> {
        (0..n).map(|_| r.chacha_next32()).collect()
    }

    /// `chacha_test`, first vector: the RFC 8439 §2.1.1 quarter round.
    #[test]
    fn quarter_round_matches_rfc8439() {
        let mut x = [0u32; 16];
        x[..4].copy_from_slice(&[0x1111_1111, 0x0102_0304, 0x9b8d_6f43, 0x0123_4567]);
        qround(&mut x, 0, 1, 2, 3);
        assert_eq!(x[..4], [0xea2a_92f4, 0xcb1c_f8ce, 0x4581_472e, 0x5881_c4bb]);
        assert_eq!(x[4..], [0u32; 12]);
    }

    /// `chacha_test`, second vector: the RFC 8439 §2.2.1 quarter round on
    /// the state.
    #[test]
    #[rustfmt::skip]
    fn quarter_round_on_state_matches_rfc8439() {
        let mut y: [u32; 16] = [
            0x8795_31e0, 0xc5ec_f37d, 0x5164_61b1, 0xc9a6_2f8a,
            0x44c2_0ef3, 0x3390_af7f, 0xd9fc_690b, 0x2a5f_714c,
            0x5337_2767, 0xb00a_5631, 0x974c_541a, 0x359e_9963,
            0x5c97_1061, 0x3d63_1689, 0x2098_d9d6, 0x91db_d320,
        ];
        let y_out: [u32; 16] = [
            0x8795_31e0, 0xc5ec_f37d, 0xbdb8_86dc, 0xc9a6_2f8a,
            0x44c2_0ef3, 0x3390_af7f, 0xd9fc_690b, 0xcfac_afd2,
            0xe46b_ea80, 0xb00a_5631, 0x974c_541a, 0x359e_9963,
            0x5c97_1061, 0xccc0_7c79, 0x2098_d9d6, 0x91db_d320,
        ];
        qround(&mut y, 2, 7, 8, 13);
        assert_eq!(y, y_out);
    }

    /// `chacha_test`, third vector: the RFC 8439 §2.3.2 ChaCha20 block.
    #[test]
    #[rustfmt::skip]
    fn block_matches_rfc8439() {
        let mut r = RandomCtx::new();
        r.input = [
            0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574,
            0x0302_0100, 0x0706_0504, 0x0b0a_0908, 0x0f0e_0d0c,
            0x1312_1110, 0x1716_1514, 0x1b1a_1918, 0x1f1e_1d1c,
            0x0000_0001, 0x0900_0000, 0x4a00_0000, 0x0000_0000,
        ];
        let r_out: [u32; 16] = [
            0xe4e7_f110, 0x1559_3bd1, 0x1fdd_0f50, 0xc471_20a3,
            0xc7f4_d1c7, 0x0368_c033, 0x9aaa_2204, 0x4e6c_d4c3,
            0x4664_82d2, 0x09aa_9f07, 0x05d7_c214, 0xa202_8bd9,
            0xd19c_12b5, 0xb94e_16de, 0xe883_d0cb, 0x4e3c_50a2,
        ];
        r.chacha_block();
        assert_eq!(r.output, r_out);
        assert_eq!(r.output_available, 16);
        assert_eq!(r.input[12], 2, "the counter advances for the next block");
    }

    /// `chacha_init` lays the state out as the RFC does: constants, the key
    /// read little-endian, a zero counter, then the nonce.
    #[test]
    #[rustfmt::skip]
    fn init_layout_matches_rfc8439() {
        let r = ctx(&RFC_KEY, 0xdead_beef_cafe_f00d);
        assert_eq!(
            r.input,
            [
                0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574,
                0x0302_0100, 0x0706_0504, 0x0b0a_0908, 0x0f0e_0d0c,
                0x1312_1110, 0x1716_1514, 0x1b1a_1918, 0x1f1e_1d1c,
                0, 0, 0xcafe_f00d, 0xdead_beef,
            ]
        );
        assert_eq!(r.output_available, 0);
        assert!(r.is_initialized() && !r.is_weak());
    }

    /// The counter carries from word 12 into 13 and on into the nonce.
    #[test]
    fn block_counter_advances_and_carries() {
        let mut r = ctx(&[0; 32], 0);
        r.chacha_block();
        assert_eq!(r.input[12..], [1, 0, 0, 0]);
        r.input[12] = u32::MAX;
        r.chacha_block();
        assert_eq!(r.input[12..], [0, 1, 0, 0]);
        r.input[12] = u32::MAX;
        r.input[13] = u32::MAX;
        r.chacha_block();
        assert_eq!(r.input[12..], [0, 0, 1, 0]);
    }

    /// `chacha_next32` hands the block out in order, zeroes each word it
    /// hands out and refills after sixteen.
    #[test]
    fn next32_drains_and_clears_the_block() {
        let mut r = ctx(&RFC_KEY, 7);
        let mut block = ctx(&RFC_KEY, 7);
        block.chacha_block();
        assert_eq!(draw(&mut r, 16), block.output);
        assert_eq!(r.output, [0; 16]);
        assert_eq!(r.output_available, 0);
        block.chacha_block();
        assert_eq!(draw(&mut r, 16), block.output);
    }

    /// `_mi_random_next` puts the first word drawn in the high half.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn next_usize_is_high_word_first() {
        let mut r = ctx(&RFC_KEY, 7);
        let w = draw(&mut ctx(&RFC_KEY, 7), 2);
        assert_eq!(r.next_usize(), ((w[0] as usize) << 32) | w[1] as usize);
    }

    #[test]
    fn stream_is_deterministic_and_varied() {
        let xs = draw(&mut ctx(&RFC_KEY, 42), 64);
        assert_eq!(xs, draw(&mut ctx(&RFC_KEY, 42), 64));
        assert!(xs.windows(2).any(|w| w[0] != w[1]), "stream is constant");
        assert_ne!(xs, draw(&mut ctx(&RFC_KEY, 43), 64), "nonce ignored");
    }

    /// `_mi_random_split`: the new context keeps the key and the weak flag,
    /// takes a nonce from its address and a parent draw, and starts with its
    /// first block ready.
    #[test]
    fn split_gives_an_independent_stream() {
        let mut parent = ctx(&RFC_KEY, 42);
        parent.weak = true;
        let mut same = ctx(&RFC_KEY, 42);
        let nonce_rnd = same.next_usize();
        let mut child = Box::new(RandomCtx::new());
        parent.split(&mut child);
        let nonce = (core::ptr::from_ref(&*child).addr() ^ nonce_rnd) as u64;
        assert_eq!(child.input[..12], parent.input[..12]);
        assert_eq!(
            child.input[12..],
            [1, 0, nonce as u32, (nonce >> 32) as u32]
        );
        assert_eq!(child.output_available, 16);
        assert!(child.is_weak());
        let mut other = Box::new(RandomCtx::new());
        parent.split(&mut other);
        let (c, o) = (draw(&mut child, 32), draw(&mut other, 32));
        assert_ne!(c, o, "two splits collided");
        assert_ne!(c, draw(&mut parent, 32), "split repeats its parent");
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

    /// The Linux `std` path tries `getrandom(2)` before `/dev/urandom` and
    /// fills the whole key.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn prim_random_buf_prefers_getrandom() {
        if !getrandom_available() {
            return;
        }
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        assert!(prim_random_buf(&mut a) && prim_random_buf(&mut b));
        assert_eq!(LAST_SOURCE.with(core::cell::Cell::get), Source::Getrandom);
        assert_ne!(a, b);
        // Sixteen random words contain a zero with probability about 16 in 2^32.
        let mut words = a.as_chunks::<4>().0.iter().chain(b.as_chunks::<4>().0);
        assert!(words.all(|w| *w != [0; 4]), "a key contained a zero word");
    }

    /// A context nobody initialized keys itself at its first draw. The draw
    /// runs under a watchdog: from the zero state it would never return.
    #[test]
    fn draw_from_an_uninitialized_context_keys_it() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut r = Box::new(RandomCtx::new());
            let x = r.next_usize();
            // The receiver is gone only if the watchdog already fired.
            let _ = tx.send((x, r.is_initialized()));
        });
        let (x, initialized) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the draw did not return");
        assert!(x != 0 && initialized);
    }

    #[test]
    fn init_produces_distinct_streams() {
        let (mut a, mut b) = (RandomCtx::new(), RandomCtx::new());
        a.init();
        b.init();
        assert!(a.is_initialized() && b.is_initialized());
        assert_ne!(draw(&mut a, 8), draw(&mut b, 8), "two inits collided");
    }

    /// `_mi_random_init_weak` marks the context; `_mi_random_reinit_if_weak`
    /// re-keys it from the OS and leaves a strong context alone.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn reinit_if_weak_rekeys_only_a_weak_context() {
        if !getrandom_available() || FORCE_WEAK_SEED.load(core::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let mut r = RandomCtx::new();
        r.init_weak();
        assert!(r.is_initialized() && r.is_weak());
        let weak_key = r.input;
        r.reinit_if_weak();
        assert!(!r.is_weak());
        assert_ne!(r.input, weak_key);
        let strong_key = r.input;
        r.reinit_if_weak();
        assert_eq!(r.input, strong_key);
    }

    #[test]
    fn os_random_weak_is_nonzero() {
        assert!((0..64).all(|i| os_random_weak(i) != 0));
    }

    /// A keystream that is not obviously degenerate: bit balance near 50%
    /// and no repeated words, which a stuck counter or a short period would
    /// break.
    #[test]
    fn keystream_is_not_degenerate() {
        // 32 blocks under Miri: 16 Ki bits still put the balance bounds
        // twelve standard deviations out.
        let n: u32 = if cfg!(miri) { 512 } else { 4096 };
        let words = draw(&mut ctx(&[0xef; 32], 7), n as usize);
        let ones: u32 = words.iter().map(|w| w.count_ones()).sum();
        let frac = f64::from(ones) / f64::from(n * 32);
        assert!(
            (0.45..0.55).contains(&frac),
            "keystream bit balance {frac} is not plausibly random"
        );
        let mut sorted = words.clone();
        sorted.sort_unstable();
        sorted.dedup();
        // n draws from 2^32 should essentially never collide.
        assert!(
            sorted.len() >= words.len() - 1,
            "keystream repeated words: period far too short"
        );
    }
}
