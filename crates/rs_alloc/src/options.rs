//! Options table, environment parsing, and the registered hooks (mirrors
//! `options.c`). Option INDICES are ABI: the enum matches the oracle v2.4.5
//! ordering exactly, deprecated slots included.
//!
//! Env: `MIMALLOC_<NAME>` (compat, legacy names too) and `RS_ALLOC_<NAME>`
//! (ours, tried first) — e.g. `MIMALLOC_SHOW_STATS=1`,
//! `MIMALLOC_PURGE_DELAY=0`. Parsed once on first option access, with
//! upstream's grammar (`mi_option_init`): booleans accept 1/0/true/false/
//! yes/no/on/off in any case, else a decimal integer; the size options
//! (`reserve_os_memory`, `arena_reserve`) take a plain number of BYTES
//! (rounded up to KiB) or a `K`/`M`/`G`/`T` suffix with optional `iB`/`B`,
//! and are stored in KiB. An invalid value keeps the default and warns.
//!
//! # Which options take effect
//!
//! Every option is ACCEPTED — set, parsed from the environment, and returned
//! by `get` / `mi_option_get` — because the indices and names are ABI. Only
//! these change what the allocator does:
//!
//! | option | effect |
//! |---|---|
//! | `show_errors` (0) | send warnings and error messages to the output hook, or to stderr with `std` |
//! | `show_stats` (1) | print the statistics when the process ends (`init::process_done`) |
//! | `verbose` (2) | send warnings through the same output path without counting them; print the options when the process starts and the statistics when it ends |
//! | `eager_commit` (3) | commit a segment in full when it is reserved (on), or each span as it is allocated (off) |
//! | `arena_eager_commit` (4) | commit an arena reserved on demand up front: 1 always, 2 (default) where the OS overcommits or with `allow_large_os_pages`, 0 never (its blocks are then committed as they are claimed) |
//! | `purge_decommits` (5) | purge by decommit (on) or by reset (off) |
//! | `allow_large_os_pages` (6) | read by `arena_eager_commit` = 2 only: there are no large OS pages |
//! | `reserve_huge_os_pages` (7) | reserve that many GiB of ordinary memory when the process starts |
//! | `reserve_huge_os_pages_at` (8) | the NUMA node of that reservation (recorded only); -1 spreads it over the nodes |
//! | `reserve_os_memory` (9) | reserve that much memory (KiB) when the process starts |
//! | `abandoned_page_purge` (12) | force the scheduled purges of a segment as it is abandoned; a segment outside the arenas always is |
//! | `eager_commit_delay` (14) | the first N segments of a heap off the main thread commit only what they use, whatever `eager_commit` says |
//! | `purge_delay` (15) | milliseconds a freed span stays resident before it is purged: `> 0` (default 10 on Windows and Unix, as upstream) schedules the purge (run on the segment's later page frees and allocations and on each collect; a forced collect purges at once), `0` purges at once, `< 0` never purges (the default where purging is a no-op). A segment created under `< 0` never purges. Blocks returned to an arena wait `arena_purge_mult` times as long. |
//! | `disallow_os_alloc` (17) | segments and huge blocks come from the arenas only; when those are full the allocation fails |
//! | `max_errors` (19) | with `show_errors`, a nonnegative `N` admits the first `N + 1` error messages. Negative values allow unlimited messages |
//! | `max_warnings` (20) | with `show_errors`, a nonnegative `N` admits the first `N + 1` warnings. Negative values allow unlimited warnings |
//! | `max_segment_reclaim` (21) | percent of the abandoned segments an allocation that needs a segment looks at (at least 8 when there are more, at most 1024) |
//! | `destroy_on_exit` (22) | `process_done` releases the memory of the calling thread's heaps and of the arenas; above 1, `process_done` does not run at exit. Set from the environment or `init::set_destroy_on_exit` (`unsafe`), not `set` |
//! | `arena_reserve` (23) | size of the arena reserved on demand (KiB), doubled every 8 arenas from the eighth; 0 reserves none |
//! | `arena_purge_mult` (24) | the purge delay of blocks returned to an arena is `purge_delay` times this (default 10) |
//! | `purge_extend_delay` (25) | milliseconds a segment's purge deadline moves out for each further span freed in it |
//! | `abandoned_reclaim_on_free` (26) | a thread that frees a block of an abandoned segment reclaims it |
//! | `disallow_arena_alloc` (27) | never place segments in the arena |
//! | `visit_abandoned` (29) | `mi_abandoned_visit_blocks` works (it reports an error otherwise), and reclaim takes the visit locks; set it before any thread ends |
//! | `guarded_min` / `guarded_max` (30, 31) | with `MI_GUARDED`: size bounds for guard-page sampling |
//! | `guarded_precise` (32) | with `MI_GUARDED`: a guarded object is not rounded up to `MAX_ALIGN_SIZE`, so it ends exactly at its guard page; the debug check refuses no unaligned pointer |
//! | `guarded_sample_rate` / `guarded_sample_seed` (33, 34) | with `MI_GUARDED`: one allocation in N within the bounds is guarded (default 4000 in a release build with `guarded`, else 0); a nonzero seed fixes the first countdown |
//! | `target_segments_per_thread` (35) | a heap that owns this many segments reclaims no more; 0 (default) for no bound |
//! | `generic_collect` (36) | generic-path trips between automatic collects |
//!
//! The other 7 have no effect, including
//! `retry_on_oom` and `allow_thp`. Setting one is harmless and changes
//! nothing. `honoured_matches_the_source` fails the build's tests if this list
//! and the code disagree, in either direction.

// The environment is read and the hooks are called at the boundary
// (`prim::env_with`, `crate::hooks`); only a test sets variables.
#![cfg_attr(not(test), forbid(unsafe_code))]

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, Ordering};

// The only 64-bit atomic left in the crate, and its width is a CONTRACT
// rather than a choice: `VALUES` backs `options::{get,set}`, which are `i64`
// in the public API. Every other 64-bit atomic in the crate is a bitmap
// narrowed to `u32` instead. On a target with the real thing this is
// `core`; only 32-bit RISC-V / Xtensa pull the shim, and only there.
#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicI64;
// With `std` on a 32-bit target, threads are real and the shim's lock table is
// the honest answer. Without it, the crate already serves `no_std` only on
// single-threaded targets — that is what `lib.rs`'s `SingleThreadCell` rests on
// — so `portable_atomic`'s lock table would buy atomicity nothing can
// observe. Two `u32` halves need no lock. See `split64` below.
#[cfg(all(not(target_has_atomic = "64"), feature = "std"))]
use portable_atomic::AtomicI64;
#[cfg(all(not(target_has_atomic = "64"), not(feature = "std")))]
use split64::AtomicI64;

/// A 64-bit atomic as two `AtomicU32` halves, for single-threaded `no_std`.
///
/// **Sound only because the crate is single-threaded wherever it is used** —
/// the same standing assumption as `lib.rs`'s `SingleThreadCell`, `prim::fixed`'s
/// constant thread id, and its never-contended spin lock. A `no_std` build on a
/// target that grows threads must revisit all four together. Nothing here is
/// `unsafe`: a struct of `AtomicU32` is `Sync` already, so this adds no unsafe
/// to the crate.
///
/// Only the four operations `options.rs` actually performs are provided; a
/// fifth would need its own thought about which half moves first.
///
/// **Orderings are normalised, not forwarded.** A caller's `Ordering` describes
/// one 64-bit access; this performs two 32-bit ones, so there is nothing
/// faithful to forward it to. Forwarding is also a panic: `AtomicU32::load`
/// rejects `Release`/`AcqRel` and `store` rejects `Acquire`/`AcqRel`, so the
/// `compare_exchange(.., AcqRel, ..)` that `set_default` performs would abort
/// the firmware. Loads use `Acquire` and stores `Release` — valid for every
/// caller, and stronger than a single-threaded target can observe.
// `test` in the cfg so the module COMPILES AND ITS TEST RUNS on the host. Gated
// only on the target that uses it, the test below would never execute anywhere
// CI or a developer runs — and a test that cannot run is worse than no test,
// because it looks like coverage.
#[cfg(any(all(not(target_has_atomic = "64"), not(feature = "std")), test))]
mod split64 {
    use core::sync::atomic::{AtomicU32, Ordering};

    /// Split a `u64` into `(lo, hi)` and back. Free-standing so both wrappers
    /// share one definition of which half is which.
    const fn split(v: u64) -> (u32, u32) {
        (v as u32, (v >> 32) as u32)
    }
    const fn join(lo: u32, hi: u32) -> u64 {
        ((hi as u64) << 32) | lo as u64
    }

    #[derive(Debug)]
    pub struct AtomicU64 {
        lo: AtomicU32,
        hi: AtomicU32,
    }

    impl AtomicU64 {
        pub const fn new(v: u64) -> Self {
            let (lo, hi) = split(v);
            Self {
                lo: AtomicU32::new(lo),
                hi: AtomicU32::new(hi),
            }
        }
        pub fn load(&self, _ord: Ordering) -> u64 {
            join(
                self.lo.load(Ordering::Acquire),
                self.hi.load(Ordering::Acquire),
            )
        }
        pub fn store(&self, v: u64, _ord: Ordering) {
            let (lo, hi) = split(v);
            self.lo.store(lo, Ordering::Release);
            self.hi.store(hi, Ordering::Release);
        }
        #[cfg_attr(not(test), allow(dead_code, reason = "the unit tests call it"))]
        pub fn fetch_add(&self, v: u64, ord: Ordering) -> u64 {
            let prev = self.load(ord);
            self.store(prev.wrapping_add(v), ord);
            prev
        }
    }

    /// The signed half of the same thing: options are `i64` in the public API,
    /// and the bit pattern round-trips exactly.
    #[derive(Debug)]
    pub struct AtomicI64(AtomicU64);

    impl AtomicI64 {
        pub const fn new(v: i64) -> Self {
            Self(AtomicU64::new(v as u64))
        }
        pub fn load(&self, ord: Ordering) -> i64 {
            self.0.load(ord) as i64
        }
        pub fn store(&self, v: i64, ord: Ordering) {
            self.0.store(v as u64, ord);
        }
        /// `Ordering` pair mirrors `core`'s signature; single-threaded, so the
        /// read-compare-write cannot be interleaved.
        pub fn compare_exchange(
            &self,
            current: i64,
            new: i64,
            success: Ordering,
            _failure: Ordering,
        ) -> Result<i64, i64> {
            let seen = self.load(success);
            if seen == current {
                self.store(new, success);
                Ok(seen)
            } else {
                Err(seen)
            }
        }
    }

    /// The orderings `options.rs` actually passes, exercised so that a caller
    /// forwarding `AcqRel` cannot hit the panic the module doc names.
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn every_ordering_options_uses_is_accepted() {
            let v = AtomicI64::new(i64::MIN);
            v.store(-1, Ordering::Release);
            assert_eq!(v.load(Ordering::Acquire), -1);
            // `set_default`'s ordering pair — the one that would abort.
            assert_eq!(
                v.compare_exchange(-1, 7, Ordering::AcqRel, Ordering::Acquire),
                Ok(-1)
            );
            assert_eq!(v.load(Ordering::Acquire), 7);
            assert_eq!(
                v.compare_exchange(-1, 9, Ordering::AcqRel, Ordering::Acquire),
                Err(7)
            );

            // Halves join in the right order across the 32-bit boundary.
            let u = AtomicU64::new(u64::from(u32::MAX));
            assert_eq!(u.fetch_add(1, Ordering::Relaxed), u64::from(u32::MAX));
            assert_eq!(u.load(Ordering::Relaxed), 1u64 << 32);
        }
    }
}

/// Number of options (== `_mi_option_last` in v2.4.5).
pub const OPTION_COUNT: usize = 38;

/// Index of `generic_collect` in [`OPTION_NAMES`] — how many trips of the
/// allocator's generic (slow) path go by between automatic collects.
///
/// Named because it is the one option the allocator reads on its own hot-ish
/// path.
pub const GENERIC_COLLECT: usize = 36;
const _: () = assert!(GENERIC_COLLECT < OPTION_COUNT);

#[cfg(all(test, feature = "std", not(miri)))]
mod honoured_tests {
    use super::{DESTROY_ON_EXIT, GENERIC_COLLECT, OPTION_COUNT};

    /// The options the allocator actually reads: the module docs' table.
    const HONOURED: [usize; 31] = [
        0,
        1,
        2,
        3,
        4,
        5,
        6,
        7,
        8,
        9,
        12,
        14,
        15,
        17,
        19,
        20,
        21,
        DESTROY_ON_EXIT,
        23,
        24,
        25,
        26,
        27,
        29,
        30,
        31,
        32,
        33,
        34,
        35,
        GENERIC_COLLECT,
    ];

    /// Every option index read in `src/`, by call shape: `option_get(N)`,
    /// `option_is_enabled(N)`, `option_get_size(N)`, plus the named `GENERIC_COLLECT` and
    /// `DESTROY_ON_EXIT`.
    fn read_in_source() -> std::collections::BTreeSet<usize> {
        fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).expect("read src") {
                let p = e.expect("dir entry").path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(std::fs::read_to_string(&p).expect("read .rs"));
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let mut read = std::collections::BTreeSet::new();
        for src in &files {
            for call in ["option_get(", "option_is_enabled(", "option_get_size("] {
                for (at, _) in src.match_indices(call) {
                    // A method like `.get(` on a slice is not an option read.
                    if src[..at].ends_with('.')
                        || src[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_')
                    {
                        continue;
                    }
                    let rest = &src[at + call.len()..];
                    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                    if !digits.is_empty() && rest[digits.len()..].starts_with(')') {
                        read.insert(digits.parse().expect("digits"));
                    }
                }
            }
            if src.contains("options::GENERIC_COLLECT") {
                read.insert(GENERIC_COLLECT);
            }
            if src.contains("options::DESTROY_ON_EXIT)") {
                read.insert(DESTROY_ON_EXIT);
            }
        }
        read
    }

    #[test]
    fn honoured_matches_the_source() {
        let documented: std::collections::BTreeSet<usize> = HONOURED.into_iter().collect();
        assert!(documented.iter().all(|&i| i < OPTION_COUNT));
        assert_eq!(
            read_in_source(),
            documented,
            "options read in src/ differ from HONOURED: update HONOURED and the \
             module docs' table together"
        );
    }
}

/// Default of `generic_collect`: trips of the generic path between
/// automatic collects (upstream's 10,000).
pub const GENERIC_COLLECT_DEFAULT: i64 = 10_000;

/// Option names in ABI index order (also the env-var suffixes, uppercased).
pub const OPTION_NAMES: [&str; OPTION_COUNT] = [
    "show_errors",
    "show_stats",
    "verbose",
    "eager_commit",
    "arena_eager_commit",
    "purge_decommits",
    "allow_large_os_pages",
    "reserve_huge_os_pages",
    "reserve_huge_os_pages_at",
    "reserve_os_memory",
    "deprecated_segment_cache",
    "deprecated_page_reset",
    "abandoned_page_purge",
    "deprecated_segment_reset",
    "eager_commit_delay",
    "purge_delay",
    "use_numa_nodes",
    "disallow_os_alloc",
    "os_tag",
    "max_errors",
    "max_warnings",
    "max_segment_reclaim",
    "destroy_on_exit",
    "arena_reserve",
    "arena_purge_mult",
    "purge_extend_delay",
    "abandoned_reclaim_on_free",
    "disallow_arena_alloc",
    "retry_on_oom",
    "visit_abandoned",
    "guarded_min",
    "guarded_max",
    "guarded_precise",
    "guarded_sample_rate",
    "guarded_sample_seed",
    "target_segments_per_thread",
    "generic_collect",
    "allow_thp",
];

/// `purge_delay`'s default: upstream's 10 ms wherever a purge returns memory
/// to an OS, and off where it is a no-op (the fixed-region and wasm prims;
/// miri's mock).
///
/// With a real delay a span or chunk is purged only once it has stayed free
/// for 10 ms; `0` purges every freed span as it is freed, which makes a loop
/// over a 1 MiB buffer about 300x slower.
const PURGE_DELAY_DEFAULT: i64 = if cfg!(all(any(windows, unix), not(miri))) {
    10
} else {
    -1
};

/// The options table defaults of `options.c`. `show_errors` is 1 there in
/// `MI_DEBUG` builds; Rust has no such build flavour, so it is the release
/// value. `guarded_sample_rate` is `MI_DEFAULT_GUARDED_SAMPLE_RATE`: 4000
/// with `MI_GUARDED` in a build without `MI_DEBUG`, else 0.
const DEFAULTS: [i64; OPTION_COUNT] = [
    0,  // show_errors
    0,  // show_stats
    0,  // verbose
    1,  // eager_commit
    2,  // arena_eager_commit
    1,  // purge_decommits
    0,  // allow_large_os_pages
    0,  // reserve_huge_os_pages
    -1, // reserve_huge_os_pages_at
    0,  // reserve_os_memory (KiB)
    0,
    0,
    0, // deprecated x2 / abandoned_page_purge
    0,
    // `eager_commit_delay`: 0 on NetBSD, as upstream.
    if cfg!(target_os = "netbsd") { 0 } else { 1 },
    PURGE_DELAY_DEFAULT, // purge_delay (ms)
    0,                   // use_numa_nodes
    0,                   // disallow_os_alloc
    100,                 // os_tag
    32,                  // max_errors
    32,                  // max_warnings
    10,                  // max_segment_reclaim (%)
    0,                   // destroy_on_exit
    // arena_reserve (KiB): 1 GiB, or 128 MiB on a 32-bit target.
    if usize::BITS > 32 { 1_048_576 } else { 131_072 },
    10,  // arena_purge_mult
    1,   // purge_extend_delay
    0,   // abandoned_reclaim_on_free
    0,   // disallow_arena_alloc
    400, // retry_on_oom (ms)
    0,   // visit_abandoned
    0,
    1 << 30,
    0,                           // guarded_min/max (1 GiB)/precise
    GUARDED_SAMPLE_RATE_DEFAULT, // guarded_sample_rate
    0,                           // guarded_sample_seed
    0,                           // target_segments_per_thread
    GENERIC_COLLECT_DEFAULT,     // generic_collect
    // allow_thp: 0 on Android, as upstream.
    if cfg!(target_os = "android") { 0 } else { 1 },
];

static VALUES: [AtomicI64; OPTION_COUNT] = [const { AtomicI64::new(i64::MIN) }; OPTION_COUNT];
static ENV_PARSED: AtomicBool = AtomicBool::new(false);

/// Fill an option's `slot` with `v` during the start-up pass, unless it was
/// [`option_set`] meanwhile. Takes the slot, not an index, so it has no bounds check
/// of its own: callers index inside loops over the table's own length.
///
/// The pass runs on whichever thread reads an option first, AFTER the
/// `ENV_PARSED` swap, so other threads already take the fast path and may
/// [`option_set`] an option while the pass is still writing the table. A plain store
/// here would overwrite that `set`: a test that lowers `generic_collect` to 8
/// (`tests/heaps.rs`, `generic_collect_fires_on_its_own`) would get the
/// default 10,000 back whenever a neighbouring test's first option read runs
/// the pass. Filling only the `i64::MIN` sentinel keeps the pass's precedence
/// (environment first, then the defaults fill what is left) and lets an
/// explicit `set` win whenever it lands. Cold path only: `get` and `set` pay
/// nothing for it.
fn fill(slot: &AtomicI64, v: i64) {
    let _ = slot.compare_exchange(i64::MIN, v, Ordering::AcqRel, Ordering::Acquire);
}

/// Parse the environment once. Every call after the first is one load and a
/// branch; the swap in the cold arm decides which thread runs the pass.
#[inline(always)]
fn ensure_init() {
    if !ENV_PARSED.load(Ordering::Acquire) {
        ensure_init_slow();
    }
}

#[cold]
#[inline(never)]
fn ensure_init_slow() {
    if ENV_PARSED.swap(true, Ordering::AcqRel) {
        return;
    }
    // A firmware has no environment, no owned strings and no formatter, so
    // without `std` every option keeps its compiled-in default — the whole of
    // the no_std option story. This
    // is deletion, not a port: there is nothing to read, so the environment
    // pass does not exist rather than existing and returning nothing.
    // ...and neither has `wasm32-unknown-unknown`. `std::env::var` there is a
    // stub that always fails, so the pass would read an environment that
    // cannot exist, on every startup, and drag `core::fmt` and string
    // handling into a module that otherwise needs none of them. Same deletion
    // as the `no_std` arm above, for the same reason — there is nothing to
    // read — and it keeps the wasm size ratchet where it is.
    //
    // `target_os = "unknown"` and not `target_arch` alone: wasm32-wasip1 does
    // have an environment and keeps the pass.
    #[cfg(all(
        feature = "std",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    env::pass();
    // The defaults take every slot the environment left unset and no
    // concurrent `set` has claimed (see `fill`).
    for (slot, &d) in VALUES.iter().zip(DEFAULTS.iter()) {
        fill(slot, d);
    }
}

/// The environment pass, and why it owns no memory.
///
/// An allocation here would land in the heap that is still being set up. So
/// the key is built by hand in a stack buffer sized by the table, the value
/// lands in a second stack buffer through `prim::prim_getenv` — the raw `getenv` /
/// `GetEnvironmentVariableA` that upstream's prim calls — and the parse reads
/// the bytes in place.
/// `crates/rs_alloc_api/tests/reentrancy.rs` fails if the pass allocates.
#[cfg(all(
    feature = "std",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
mod env {
    use super::{OPTION_COUNT, OPTION_NAMES, VALUES};

    /// Upstream's legacy environment names (`MI_OPTION_LEGACY`), read as
    /// `MIMALLOC_<legacy>` when `MIMALLOC_<name>` is unset, with a warning.
    const LEGACY_NAMES: [(usize, &str); 7] = [
        (4, "eager_region_commit"),
        (5, "reset_decommits"),
        (6, "large_os_pages"),
        (12, "abandoned_page_reset"),
        (15, "reset_delay"),
        (17, "limit_os_alloc"),
        (25, "decommit_extend_delay"),
    ];

    /// `mi_option_has_size_in_kib`.
    const fn option_has_size_in_kib(option: usize) -> bool {
        option == 9 || option == 23
    }

    /// Longest option name: the key buffer is sized by the table, not by hand.
    const MAX_NAME_LEN: usize = {
        let mut m = 0;
        let mut i = 0;
        while i < OPTION_COUNT {
            if OPTION_NAMES[i].len() > m {
                m = OPTION_NAMES[i].len();
            }
            i += 1;
        }
        m
    };
    /// `RS_ALLOC_` is the longer prefix; `+ 1` for the NUL a C `getenv` needs.
    /// Legacy names are all shorter than the longest name.
    const KEY_CAP: usize = "RS_ALLOC_".len() + MAX_NAME_LEN + 1;
    /// Values are integers and booleans; upstream's buffer is 64 bytes as well.
    const VALUE_CAP: usize = 64;

    /// `RS_ALLOC_<NAME>` first, `MIMALLOC_<NAME>` second.
    pub(super) fn pass() {
        #[cfg(all(target_os = "linux", not(miri)))]
        {
            scan_pass();
        }
        #[cfg(not(all(target_os = "linux", not(miri))))]
        {
            keyed_pass();
        }
    }

    /// The same pass as ONE walk of the environment (`prim::env_with`)
    /// instead of two `getenv` calls an option, each of which walks all of
    /// it, as upstream's `_mi_prim_getenv` does. Keeps [`keyed_pass`]'s
    /// semantics exactly: the FIRST occurrence of a key is the one `getenv`
    /// returns, a value too long for `VALUE_CAP` reads as unset (so it falls
    /// back to `MIMALLOC_`), and a present-but-unparsable `RS_ALLOC_` value
    /// keeps the default without consulting `MIMALLOC_`.
    #[cfg(all(target_os = "linux", not(miri)))]
    fn scan_pass() {
        use crate::prim::EnvStr;
        crate::prim::env_with(|entries| {
            let mut rs: [Option<EnvStr<'_>>; OPTION_COUNT] = [None; OPTION_COUNT];
            let mut mi: [Option<EnvStr<'_>>; OPTION_COUNT] = [None; OPTION_COUNT];
            let mut legacy: [Option<EnvStr<'_>>; OPTION_COUNT] = [None; OPTION_COUNT];
            for e in entries {
                let (is_mi, rest) = if let Some(r) = e.strip_prefix_ignore_ascii_case(b"RS_ALLOC_")
                {
                    (false, r)
                } else if let Some(r) = e.strip_prefix_ignore_ascii_case(b"MIMALLOC_") {
                    (true, r)
                } else {
                    continue;
                };
                let table = if is_mi { &mut mi } else { &mut rs };
                if let Some((i, v)) = (0..OPTION_COUNT)
                    .find_map(|i| Some((i, match_name(rest, OPTION_NAMES[i].as_bytes())?)))
                {
                    if let Some(slot) = table.get_mut(i).filter(|s| s.is_none()) {
                        *slot = Some(v);
                    }
                    continue;
                }
                if is_mi
                    && let Some((i, v)) = LEGACY_NAMES
                        .iter()
                        .find_map(|&(i, name)| Some((i, match_name(rest, name.as_bytes())?)))
                    && let Some(slot) = legacy.get_mut(i).filter(|s| s.is_none())
                {
                    *slot = Some(v);
                }
            }
            let mut val = [0u8; VALUE_CAP];
            for i in 0..OPTION_COUNT {
                let got = copy_value(rs[i], &mut val)
                    .or_else(|| copy_value(mi[i], &mut val))
                    .or_else(|| {
                        let len = copy_value(legacy[i], &mut val)?;
                        warn_legacy(i);
                        Some(len)
                    });
                if let Some(v) = got.and_then(|len| val.get(..len)) {
                    apply(i, v);
                }
            }
        });
    }

    /// The value after `NAME=` when `rest` is exactly `name`, in any case,
    /// followed by `=` (upstream's `_mi_prim_getenv` compares with
    /// `_mi_strnicmp`).
    #[cfg(all(target_os = "linux", not(miri)))]
    fn match_name<'e>(
        rest: crate::prim::EnvStr<'e>,
        name: &[u8],
    ) -> Option<crate::prim::EnvStr<'e>> {
        rest.strip_prefix_ignore_ascii_case(name)?
            .strip_prefix_ignore_ascii_case(b"=")
    }

    /// `prim::prim_getenv`'s copy: the value into `out`, `None` when there is none
    /// or it does not fit.
    #[cfg(all(target_os = "linux", not(miri)))]
    fn copy_value(v: Option<crate::prim::EnvStr<'_>>, out: &mut [u8]) -> Option<usize> {
        let v = v?.to_bytes();
        // Longer than the buffer: not an option value.
        let n = v.len();
        if n >= out.len() {
            return None;
        }
        out.get_mut(..n)?.copy_from_slice(v);
        Some(n)
    }

    /// One `getenv` per key: every host without `prim::env_with`.
    #[cfg_attr(all(target_os = "linux", not(miri)), allow(dead_code))]
    fn keyed_pass() {
        let mut key = [0u8; KEY_CAP];
        let mut val = [0u8; VALUE_CAP];
        for (i, name) in OPTION_NAMES.iter().enumerate() {
            let name = name.as_bytes();
            let n = build_key(&mut key, b"RS_ALLOC_", name);
            let got = lookup(&key[..n], &mut val)
                .or_else(|| {
                    let n = build_key(&mut key, b"MIMALLOC_", name);
                    lookup(&key[..n], &mut val)
                })
                .or_else(|| {
                    let &(_, old) = LEGACY_NAMES.iter().find(|&&(j, _)| j == i)?;
                    let n = build_key(&mut key, b"MIMALLOC_", old.as_bytes());
                    let len = lookup(&key[..n], &mut val)?;
                    warn_legacy(i);
                    Some(len)
                });
            if let Some(v) = got.and_then(|len| val.get(..len)) {
                apply(i, v);
            }
        }
    }

    /// Store option `i`'s environment value `v`, or keep the default and
    /// warn when it does not parse (`mi_option_init`).
    fn apply(i: usize, v: &[u8]) {
        // `get`, not `[i]`: no bounds-check panic when `apply` is not inlined.
        let (Some(slot), Some(name)) = (VALUES.get(i), OPTION_NAMES.get(i)) else {
            return;
        };
        match parse_value(v, option_has_size_in_kib(i)) {
            Some(x) => super::fill(slot, x),
            None => warn_option(
                b"environment option mimalloc_",
                name,
                b" has an invalid value.\n",
            ),
        }
    }

    /// `"environment option \"mimalloc_<legacy>\" is deprecated"`.
    fn warn_legacy(i: usize) {
        if let Some(&(_, old)) = LEGACY_NAMES.iter().find(|&&(j, _)| j == i) {
            warn_option(
                b"environment option mimalloc_",
                old,
                b" is deprecated -- use mimalloc_",
            );
            warn_option(b"", OPTION_NAMES[i], b" instead.\n");
        }
    }

    /// A warning line `<head><name><tail>`, built on the stack.
    fn warn_option(head: &[u8], name: &str, tail: &[u8]) {
        let mut buf = [0u8; 160];
        let mut n = 0;
        for part in [
            b"rs_alloc: warning: ".as_slice(),
            head,
            name.as_bytes(),
            tail,
        ] {
            for (d, &b) in buf.iter_mut().skip(n).zip(part) {
                *d = b;
                n += 1;
            }
        }
        if let Some(Ok(line)) = buf.get(..n).map(core::str::from_utf8) {
            super::warning_message(line);
        }
    }

    /// `<prefix><NAME>\0`, `name` ASCII-uppercased, into `key`; returns the
    /// length written, NUL included. `KEY_CAP` bounds every combination.
    fn build_key(key: &mut [u8; KEY_CAP], prefix: &[u8], name: &[u8]) -> usize {
        let mut n = 0;
        for &b in prefix {
            key[n] = b;
            n += 1;
        }
        for &b in name {
            key[n] = b.to_ascii_uppercase();
            n += 1;
        }
        key[n] = 0;
        n + 1
    }

    /// One variable, no allocation: `prim::prim_getenv` on a hosted OS.
    #[cfg(all(any(windows, unix), not(miri)))]
    fn lookup(key: &[u8], out: &mut [u8]) -> Option<usize> {
        crate::prim::prim_getenv(key, out)
    }

    /// The same through `std::env` where there is no raw `getenv` to call:
    /// Miri, which interprets `std::env` itself, and wasm32-wasip1. This arm
    /// allocates, and that is accepted — neither is a shipping host.
    #[cfg(not(all(any(windows, unix), not(miri))))]
    fn lookup(key: &[u8], out: &mut [u8]) -> Option<usize> {
        let name = core::str::from_utf8(key.split_last()?.1).ok()?;
        let v = std::env::var_os(name)?;
        let v = v.to_str()?.as_bytes();
        if v.len() >= out.len() {
            return None;
        }
        out[..v.len()].copy_from_slice(v);
        Some(v.len())
    }

    /// `mi_option_init`'s value grammar, on the bytes in place: an empty
    /// value or 1/true/yes/on is 1, 0/false/no/off is 0 (any case), else a
    /// decimal integer as `strtol` reads it (leading blanks and a sign) with
    /// nothing after it. For a size option (`size_kib`) the number is bytes,
    /// rounded up to KiB, unless a `K`/`M`/`G`/`T` suffix (optionally
    /// followed by `iB` or `B`) gives the unit; the result is KiB.
    fn parse_value(v: &[u8], size_kib: bool) -> Option<i64> {
        /// `MI_MAX_ALLOC_SIZE / MI_KiB`: the largest size option, in KiB.
        const MAX_KIB: u64 = (crate::types::MAX_ALLOC_SIZE as u64) / 1024;
        let mut up = [0u8; super::env::VALUE_CAP];
        let up = up.get_mut(..v.len())?;
        for (d, s) in up.iter_mut().zip(v) {
            *d = s.to_ascii_uppercase();
        }
        let up: &[u8] = up;
        if matches!(up, b"" | b"1" | b"TRUE" | b"YES" | b"ON") {
            return Some(1);
        }
        if matches!(up, b"0" | b"FALSE" | b"NO" | b"OFF") {
            return Some(0);
        }
        // `strtol`: blanks, a sign, at least one digit. Slices only, no
        // index: this runs inside the no-unwind allocator path.
        let mut rest = up;
        while let Some((b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c, r)) = rest.split_first() {
            rest = r;
        }
        let neg = match rest.split_first() {
            Some((b'-', r)) => {
                rest = r;
                true
            }
            Some((b'+', r)) => {
                rest = r;
                false
            }
            _ => false,
        };
        let mut digits = 0;
        let mut mag: i64 = 0;
        while let Some((&c, r)) = rest.split_first().filter(|(c, _)| c.is_ascii_digit()) {
            mag = mag.checked_mul(10)?.checked_add(i64::from(c - b'0'))?;
            rest = r;
            digits += 1;
        }
        if digits == 0 {
            return None;
        }
        let mut value = if neg { -mag } else { mag };
        if size_kib {
            let size = value.max(0) as u64;
            let (mul, r) = match rest.split_first() {
                Some((b'K', r)) => (Some(1), r),
                Some((b'M', r)) => (Some(1 << 10), r),
                Some((b'G', r)) => (Some(1 << 20), r),
                Some((b'T', r)) => (Some(1 << 30), r),
                _ => (None, rest),
            };
            let kib = match mul {
                Some(m) => size.saturating_mul(m),
                None => size.div_ceil(1024),
            };
            rest = r
                .strip_prefix(b"IB")
                .or_else(|| r.strip_prefix(b"B"))
                .unwrap_or(r);
            value = kib.min(MAX_KIB) as i64;
        }
        rest.is_empty().then_some(value)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn keys_are_the_uppercased_names_with_a_nul_and_always_fit() {
            let mut key = [0u8; KEY_CAP];
            let n = build_key(&mut key, b"RS_ALLOC_", b"purge_delay");
            assert_eq!(&key[..n], b"RS_ALLOC_PURGE_DELAY\0");
            let n = build_key(&mut key, b"MIMALLOC_", b"show_stats");
            assert_eq!(&key[..n], b"MIMALLOC_SHOW_STATS\0");
            // The longest name with the longer prefix is exactly what the
            // buffer was sized for; `build_key` would panic past it.
            for name in OPTION_NAMES {
                let n = build_key(&mut key, b"RS_ALLOC_", name.as_bytes());
                assert!(n <= KEY_CAP, "{name}");
                assert_eq!(key[n - 1], 0);
            }
        }

        /// `mi_option_init`: no trimming beyond `strtol`'s leading blanks.
        #[test]
        fn values_follow_mimalloc_grammar() {
            assert_eq!(parse_value(b"", false), Some(1));
            assert_eq!(parse_value(b"On", false), Some(1));
            assert_eq!(parse_value(b"  On ", false), None);
            assert_eq!(parse_value(b"TRUE", false), Some(1));
            assert_eq!(parse_value(b"off", false), Some(0));
            assert_eq!(parse_value(b"No", false), Some(0));
            assert_eq!(parse_value(b" -1", false), Some(-1));
            assert_eq!(parse_value(b" -1 ", false), None);
            assert_eq!(parse_value(b"1048576", false), Some(1_048_576));
            assert_eq!(parse_value(b"1G", false), None);
            assert_eq!(parse_value(b"maybe", false), None);
            assert_eq!(parse_value(&[0xff, 0xfe], false), None);
        }

        /// `mi_option_init` for the KiB-sized options: plain bytes round up
        /// to KiB, suffixes scale, `iB`/`B` are optional.
        #[test]
        fn sizes_follow_mimalloc_grammar() {
            assert_eq!(parse_value(b"1048576", true), Some(1024));
            assert_eq!(parse_value(b"1", true), Some(1));
            assert_eq!(parse_value(b"1025", true), Some(2));
            assert_eq!(parse_value(b"0", true), Some(0));
            assert_eq!(parse_value(b"64k", true), Some(64));
            assert_eq!(parse_value(b"1GiB", true), Some(1 << 20));
            assert_eq!(parse_value(b"2MB", true), Some(2048));
            // Clamped to `MI_MAX_ALLOC_SIZE / MI_KiB`, which 1 TiB exceeds on
            // a 32-bit target.
            let max_kib = (crate::types::MAX_ALLOC_SIZE / 1024) as i64;
            assert_eq!(parse_value(b"1T", true), Some((1 << 30).min(max_kib)));
            assert_eq!(parse_value(b"-5", true), Some(0));
            assert_eq!(parse_value(b"1X", true), None);
            assert_eq!(parse_value(b"1GiBs", true), None);
        }

        #[test]
        fn lookup_reads_the_process_environment_in_place() {
            // SAFETY: this test is the only writer of these names, and the
            // one reader of the environment in this process — the one-shot
            // option pass — ran when the harness made its first allocation.
            unsafe {
                std::env::set_var("RS_ALLOC_TEST_PROBE", " 42 ");
                std::env::set_var("RS_ALLOC_TEST_LONG_PROBE", "x".repeat(VALUE_CAP));
            }
            let mut out = [0u8; VALUE_CAP];
            let n = lookup(b"RS_ALLOC_TEST_PROBE\0", &mut out).expect("set");
            assert_eq!(&out[..n], b" 42 ");
            assert_eq!(parse_value(&out[..n], false), None);
            assert_eq!(lookup(b"RS_ALLOC_TEST_PROBE_UNSET\0", &mut out), None);
            // A value that does not fit is not an option value.
            assert_eq!(lookup(b"RS_ALLOC_TEST_LONG_PROBE\0", &mut out), None);
        }
    }
}

/// `mi_option_get`.
///
/// On a one-region (bare-metal) build this is the compiled-in default, folded
/// at each call site: there is no environment to read and [`option_set`] is a no-op
/// there, so the 38-entry table of 64-bit atomics — 304 bytes of `.data`,
/// paid once in flash and once in RAM that the linker takes from the stack —
/// and the split-word atomics that emulate it on a 32-bit chip have no
/// reader left and leave the image.
pub fn option_get(option: usize) -> i64 {
    if option >= OPTION_COUNT {
        return 0;
    }
    if crate::ONE_REGION {
        return DEFAULTS[option];
    }
    ensure_init();
    let v = VALUES[option].load(Ordering::Acquire);
    if v == i64::MIN { DEFAULTS[option] } else { v }
}

/// `mi_option_set`.
///
/// A no-op on a one-region (bare-metal) build, where options are compile-time
/// constants (see [`option_get`]). A firmware that needs a different value changes
/// the default it is built with; there is no environment to read one from.
///
/// `destroy_on_exit` is not set here: it hands the exit hook a promise only
/// an `unsafe` caller can make ([`crate::init::set_destroy_on_exit`]). The
/// call warns and changes nothing.
pub fn option_set(option: usize, value: i64) {
    if option == DESTROY_ON_EXIT {
        destroy_on_exit_refused();
        return;
    }
    set_raw(option, value);
}

/// [`option_set`] of any option, `destroy_on_exit` included.
pub(crate) fn set_raw(option: usize, value: i64) {
    if crate::ONE_REGION {
        return;
    }
    if option < OPTION_COUNT {
        ensure_init();
        VALUES[option].store(value, Ordering::Release);
        // Keep `guarded_min <= guarded_max`, as upstream's `mi_option_set`.
        if option == GUARDED_MIN && option_get(GUARDED_MAX) < value {
            option_set(GUARDED_MAX, value);
        } else if option == GUARDED_MAX && option_get(GUARDED_MIN) > value {
            option_set(GUARDED_MIN, value);
        }
    }
}

/// `MI_DEFAULT_GUARDED_SAMPLE_RATE`.
const GUARDED_SAMPLE_RATE_DEFAULT: i64 = if crate::types::MI_GUARDED && crate::types::MI_DEBUG == 0
{
    4000
} else {
    0
};

/// The `MI_GUARDED` part of `_mi_options_init`: guarded objects need
/// pages that can be protected, so `allow_large_os_pages` is turned off
/// while sampling is on.
pub fn guarded_init() {
    if crate::types::MI_GUARDED && option_get(33) > 0 && option_is_enabled(6) {
        // guarded_sample_rate, allow_large_os_pages
        option_set(6, 0);
        warning_message("option 'allow_large_os_pages' is disabled to allow for guarded objects\n");
    }
}

/// `mi_option_destroy_on_exit`.
pub const DESTROY_ON_EXIT: usize = 22;

/// The warning of a safe [`option_set`] or [`option_set_default`] of `destroy_on_exit`.
#[cold]
fn destroy_on_exit_refused() {
    warning_message("option 'destroy_on_exit' is set through init::set_destroy_on_exit\n");
}

/// `mi_option_guarded_min`.
const GUARDED_MIN: usize = 30;
/// `mi_option_guarded_max`.
const GUARDED_MAX: usize = 31;

/// `mi_option_set_default`: only if still at the built-in default.
/// A no-op on a one-region build, and for `destroy_on_exit`, as [`option_set`].
pub fn option_set_default(option: usize, value: i64) {
    if option == DESTROY_ON_EXIT {
        destroy_on_exit_refused();
        return;
    }
    set_default_raw(option, value);
}

/// [`option_set_default`] of any option, `destroy_on_exit` included.
pub(crate) fn set_default_raw(option: usize, value: i64) {
    if crate::ONE_REGION {
        return;
    }
    if option < OPTION_COUNT {
        ensure_init();
        let _ = VALUES[option].compare_exchange(
            DEFAULTS[option],
            value,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// `mi_option_is_enabled`.
pub fn option_is_enabled(option: usize) -> bool {
    option_get(option) != 0
}

/// `mi_option_get_clamp`.
///
/// Inverted bounds (`min > max`) are swapped, not a panic from `i64::clamp`.
pub fn option_get_clamp(option: usize, min: i64, max: i64) -> i64 {
    option_get(option).clamp(min.min(max), min.max(max))
}

/// `mi_option_get_size`: `_size` options are stored in KiB.
pub fn option_get_size(option: usize) -> usize {
    let v = option_get(option).max(0) as usize;
    match option {
        // Overflow is "unrepresentable", not a wrapped small reserve.
        9 | 23 => v.saturating_mul(1024),
        _ => v,
    }
}

/// `mi_options_print` via the output hook. Each line is built on the stack:
/// the first heap prints the options under `verbose`.
pub fn options_print() {
    use core::fmt::Write as _;
    ensure_init();
    for (i, name) in OPTION_NAMES.iter().enumerate() {
        let mut line = crate::stats::Text::<128>::new();
        let _ = writeln!(line, "option '{name}': {}", option_get(i));
        out_fmt(line.as_str());
    }
}

// ---------------------------------------------------------------------------
// Registered hooks (mi_register_output / _error / _deferred_free)
// ---------------------------------------------------------------------------

pub use crate::hooks::{
    DeferredFreeFun, ErrorFun, OutputFun, OutputTo, register_deferred_free, register_error,
    register_output,
};

rs_thread_local! {
    /// The thread's heartbeat (`tld->heartbeat`), counted per hook call.
    static HEARTBEAT: Cell<u64> = const { Cell::new(0) };
    static IN_DEFERRED: Cell<bool> = const { Cell::new(false) };
    static IN_ERROR: Cell<bool> = const { Cell::new(false) };
    static IN_OUTPUT: Cell<bool> = const { Cell::new(false) };
    /// [`TOKEN_HELD`] while the thread holds its owner token
    /// ([`under_token`]); [`TOKEN_PENDING`] while `PENDING_ERRORS` holds
    /// anything; [`TOKEN_DEFERRED`] once the generic path's heartbeat has
    /// found the deferred-free hook due. One cell, so an entry with
    /// nothing pending pays one read-modify-write to take the token and
    /// one to drop it.
    static TOKEN: Cell<u8> = const { Cell::new(0) };
    /// Error codes reported under the token, for the registered error hook
    /// once the token is gone: the count, whether output is pending
    /// (`PENDING_OUT`), then the first codes.
    static PENDING_ERRORS: Cell<Pending> = const { Cell::new(NO_PENDING) };
    /// Messages for the registered output hook written under the token,
    /// for the hook once the token is gone.
    static PENDING_OUT: RefCell<PendingOut> = const { RefCell::new(PendingOut::new()) };
}

/// Bytes of output kept per entry for the output hook ([`under_token`]);
/// a message that does not fit whole is dropped. The messages written
/// under a token are the error, warning and verbose lines, a line each.
const PENDING_OUT_MAX: usize = 512;

/// Whole messages, in order.
struct PendingOut {
    len: usize,
    bytes: [u8; PENDING_OUT_MAX],
}

impl PendingOut {
    const fn new() -> Self {
        Self {
            len: 0,
            bytes: [0; PENDING_OUT_MAX],
        }
    }
}

/// Errors kept for the hook per entry; later ones are dropped (upstream's
/// generic path reports at most three: two `EOVERFLOW` or alignment
/// refusals, then `ENOMEM`).
const PENDING_MAX: usize = 4;

/// What an entry left for the hooks: errors, output.
type Pending = (usize, bool, [i32; PENDING_MAX]);

const NO_PENDING: Pending = (0, false, [0; PENDING_MAX]);

/// [`TOKEN`]: the owner token is held.
const TOKEN_HELD: u8 = 1;
/// [`TOKEN`]: `PENDING_ERRORS` is not [`NO_PENDING`].
const TOKEN_PENDING: u8 = 2;
/// [`TOKEN`]: the deferred-free hook is due ([`mark_deferred`]).
const TOKEN_DEFERRED: u8 = 4;
/// [`TOKEN`]: the hooks wait for the end of an operation that spans more
/// than its token entry ([`hold_hooks`]).
const TOKEN_HOLD: u8 = 8;

/// Whether the thread holds its owner token.
fn token_held() -> bool {
    TOKEN.try_with(Cell::get).is_ok_and(|t| t & TOKEN_HELD != 0)
}

/// Whether a hook must wait: the thread holds its owner token, or runs an
/// operation that holds the hooks back ([`hold_hooks`]).
fn hooks_wait() -> bool {
    TOKEN
        .try_with(Cell::get)
        .is_ok_and(|t| t & (TOKEN_HELD | TOKEN_HOLD) != 0)
}

/// A hook is about to be called: abort, in every build, if the thread
/// holds its owner token. Every call of a registered or supplied function
/// goes through here (`hooks`): the reports wait for the end of the entry
/// ([`under_token`]), so this is reached under a token only by a defect of
/// the crate, and the hook would run under a `&mut Heap`.
pub(crate) fn hook_entry() {
    if token_held() {
        token_nested();
    }
}

/// Run `f`, an operation that uses a heap after a token entry of its own
/// (a heap's deletion frees the box once its pages are gone), with the
/// hooks held back until it returns: a hook called at the end of the entry
/// may end the thread's heaps (`mi_thread_done`), the operation's among
/// them. Nests: the outermost call dispatches.
pub(crate) fn hold_hooks<R>(f: impl FnOnce() -> R) -> R {
    let outer = TOKEN
        .try_with(|c| {
            let t = c.get();
            c.set(t | TOKEN_HOLD);
            t & TOKEN_HOLD != 0
        })
        .unwrap_or(true);
    let r = f();
    if !outer
        && let Ok(t) = TOKEN.try_with(|c| {
            let t = c.get();
            // Under a token (no caller is): the entry's end dispatches.
            c.set(if t & TOKEN_HELD != 0 {
                t & !TOKEN_HOLD
            } else {
                0
            });
            t
        })
        && t & TOKEN_HELD == 0
        && t & (TOKEN_PENDING | TOKEN_DEFERRED) != 0
    {
        token_exit_slow(t & !TOKEN_HOLD);
    }
    r
}

/// Update `PENDING_ERRORS` and flag it in [`TOKEN`].
fn pend(f: impl FnOnce(Pending) -> Pending) {
    let _ = PENDING_ERRORS.try_with(|c| c.set(f(c.get())));
    let _ = TOKEN.try_with(|c| c.set(c.get() | TOKEN_PENDING));
}

/// Run `f`, an entry that holds the thread's owner token, then call the
/// registered error hook with the errors `f` reported. A hook called under
/// the token that allocates or frees would re-enter a heap that a `&mut Heap`
/// of `f` borrows (Stacked and Tree Borrows,
/// `tests/token_reentrancy.rs`); upstream calls it at the report. An error
/// that aborts calls no hook.
///
/// The token is the thread's one right to its heaps: `f` runs only when the
/// thread holds no token, in every build, so no two `f`s of a thread
/// overlap. An entry made under a token (code `f` calls that re-enters the
/// allocator) aborts the process instead (`tests/token_nesting.rs`).
#[inline(always)]
pub(crate) fn under_token<R>(f: impl FnOnce() -> R) -> R {
    // `.ok()`: single-threaded builds have an infallible `try_with`. So has
    // `std`'s for a `const` cell with no destructor on the targets the
    // crate builds for; were it to fail, the token could not be checked,
    // which is an abort too.
    let held = TOKEN
        .try_with(|c| {
            let t = c.get();
            c.set(t | TOKEN_HELD);
            t & TOKEN_HELD != 0
        })
        .ok();
    if held != Some(false) {
        token_nested();
    }
    let clear = HookExit(|| {
        let _ = TOKEN.try_with(|c| c.set(c.get() & !TOKEN_HELD));
    });
    let r = f();
    // `clear`'s work, fused with the pending test: one read-modify-write.
    core::mem::forget(clear);
    if let Ok(t) = TOKEN.try_with(|c| c.replace(0))
        && t & (TOKEN_PENDING | TOKEN_DEFERRED | TOKEN_HOLD) != 0
    {
        token_exit_slow(t);
    }
    r
}

/// The deferred-free hook is due (`_mi_malloc_generic`'s heartbeat, under
/// the token): it runs when the entry ends, once the token is gone
/// ([`under_token`]). Upstream calls it at the start of the generic path;
/// run under a `&mut Heap`, a hook that allocates would re-enter the heap
/// while it is borrowed (Stacked Borrows,
/// `deferred_free_hook_that_mallocs_is_contained`), and the hook's
/// contract ("called occasionally, with a heartbeat") allows the end of
/// the entry.
///
/// The mark is the thread's, not a heap's: the hook may end the thread's
/// heaps (`mi_thread_done`), and nothing of a heap is read to fire it.
#[inline(always)]
pub(crate) fn mark_deferred() {
    let _ = TOKEN.try_with(|c| c.set(c.get() | TOKEN_DEFERRED));
}

/// The end of a token entry that left something for the hooks: the errors
/// and the output it reported, then the deferred-free hook if it marked it
/// due. The token is gone: the hooks may allocate. Under [`hold_hooks`]
/// they stay marked for its end.
#[cold]
#[inline(never)]
fn token_exit_slow(t: u8) {
    if t & TOKEN_HOLD != 0 {
        let _ = TOKEN.try_with(|c| c.set(t & !TOKEN_HELD));
        return;
    }
    if t & TOKEN_PENDING != 0 {
        dispatch_pending();
    }
    if t & TOKEN_DEFERRED != 0 {
        deferred_free(false);
    }
}

/// The fast paths take no token and are not refused under one in a release
/// build: `malloc`'s pop reads the heap's direct table, and a free that
/// empties a page writes the heap's retired range, both under a `&mut Heap`
/// that a token entry may hold. No code of the crate makes an allocator
/// entry under the token; debug and `debug_checks` builds check it here, on
/// every fast-path entry, and abort like a nested token entry.
#[inline(always)]
pub(crate) fn debug_no_token() {
    #[cfg(any(debug_assertions, feature = "debug_checks"))]
    if token_held() {
        token_nested();
    }
}

/// An entry under a live owner token ([`under_token`]): a second `&mut` of
/// the thread's heaps. Aborts, in every build.
#[cold]
#[inline(never)]
fn token_nested() -> ! {
    crate::abort()
}

/// [`under_token`] out of line, for a cold arm of a hot caller.
#[cold]
#[inline(never)]
pub(crate) fn under_token_cold<R>(f: impl FnOnce() -> R) -> R {
    under_token(f)
}

/// The output written under the token, to the output hook: copied out
/// first, so that the hook may write more.
fn dispatch_output() {
    let pending = PENDING_OUT.try_with(|c| {
        c.try_borrow_mut()
            .map(|mut b| core::mem::replace(&mut *b, PendingOut::new()))
            .ok()
    });
    if let Some(p) = pending.ok().flatten()
        && let Some(bytes) = p.bytes.get(..p.len)
        && let Ok(msg) = core::str::from_utf8(bytes)
    {
        out_fmt(msg);
    }
}

#[cold]
#[inline(never)]
fn dispatch_pending() {
    let Some((n, out, codes)) = PENDING_ERRORS.try_with(|c| c.replace(NO_PENDING)).ok() else {
        return;
    };
    if out {
        dispatch_output();
    }
    for &err in codes.iter().take(n) {
        call_error_hook(err);
    }
}

/// Re-arms one of the in-hook flags above on scope exit, so a hook that
/// returns early — or unwinds, in a debug build — still clears its guard.
struct HookExit(fn());

impl Drop for HookExit {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Route a message to the registered output hook, else stderr.
///
/// Takes `&str` and needs no allocation, so this SEAM survives `no_std` — a
/// firmware that registers an output hook still gets the allocator's messages
/// over its serial log. Only the *stderr fallback* and the `format!`-based
/// CALLERS are std-only.
pub fn out_fmt(msg: &str) {
    out_fmt_at(msg, false);
}

/// [`out_fmt`]; with `defer`, from a path that may hold a view of a page's
/// or a heap's fields without the token ([`error_deferred`]): the hook
/// waits for the end of the thread's next token entry, as under the token.
/// The stderr fallback writes at once: it calls nothing of the allocator
/// (`prim::prim_out_stderr`).
fn out_fmt_at(msg: &str, defer: bool) {
    let Some(hook) = crate::hooks::Output::registered() else {
        // `write_all`, not `eprint!`. The macro formats, and formatting is not
        // free: `core::fmt`, `Display for str` and `Display for u64` are ~2.5 KiB
        // of wasm that this one interpolation of an ALREADY-`&str` argument
        // would pull into every build. Bytes to a writer need none of it.
        #[cfg(feature = "std")]
        crate::prim::prim_out_stderr(msg.as_bytes());
        return;
    };
    // Under the owner token, or under a view: kept for the end of the
    // (next) entry. A hook that allocates there would re-enter a heap the
    // token borrows, or the page the view does.
    if defer || hooks_wait() {
        defer_output(msg);
        return;
    }
    // A hook that calls `out_fmt` again recurses until the stack dies.
    // `try_with`: `with` panics once the thread's locals are gone, and a hook
    // may be called that late; there the call is dropped.
    if IN_OUTPUT.try_with(|c| c.replace(true)).unwrap_or(true) {
        return;
    }
    let _clear = HookExit(|| {
        let _ = IN_OUTPUT.try_with(|c| c.set(false));
    });
    hook.call(msg);
}

/// Keep `msg` for the output hook, when the token ends; dropped when it
/// does not fit whole.
#[cold]
#[inline(never)]
fn defer_output(msg: &str) {
    let _ = PENDING_OUT.try_with(|c| {
        if let Ok(mut b) = c.try_borrow_mut() {
            let at = b.len;
            if let Some(dst) = b.bytes.get_mut(at..at + msg.len()) {
                dst.copy_from_slice(msg.as_bytes());
                b.len = at + msg.len();
            }
        }
    });
    pend(|(n, _, codes)| (n, true, codes));
}

/// `_mi_fputs(out, arg, NULL, msg)`: `msg` to `out`, or through [`out_fmt`]
/// when `out` is `None`.
pub fn fputs(out: Option<OutputTo>, msg: &str) {
    match out {
        None => out_fmt(msg),
        Some(out) => out.call(msg),
    }
}

/// Whether a deferred-free hook is registered: the function-pointer peek of
/// [`deferred_free`], without calling anything. The generic path's heartbeat
/// uses it to mark a hook call DUE; the call itself happens at the
/// raw-pointer boundary in `alloc`, where no `&mut Heap` is alive.
#[inline]
pub fn deferred_registered() -> bool {
    crate::hooks::deferred_registered()
}

/// Fire the deferred-free hook. Called at the end of the token entry whose
/// heartbeat marked it due ([`mark_deferred`]) and by a collect, never with
/// a `&mut Heap` live.
pub fn deferred_free(force: bool) {
    // The function pointer alone first: nearly no process registers a hook.
    if !crate::hooks::deferred_registered() {
        return;
    }
    fire_deferred(force);
}

/// Actually call the registered hook.
///
/// The re-entry guard is a thread-local, read only once a hook is known to
/// be registered.
#[cold]
#[inline(never)]
fn fire_deferred(force: bool) {
    // A hook that allocates re-enters `malloc_generic` → `deferred_free`.
    // Without a per-thread guard that recurses until the stack dies.
    if IN_DEFERRED.with(|c| c.get()) {
        return;
    }
    IN_DEFERRED.with(|c| c.set(true));
    let _clear = HookExit(|| IN_DEFERRED.with(|c| c.set(false)));
    if let Some(hook) = crate::hooks::Deferred::registered() {
        let hb = HEARTBEAT.with(|c| {
            let n = c.get() + 1;
            c.set(n);
            n
        });
        hook.call(force, hb);
    }
}

/// Error messages counted under `show_errors` with a nonnegative limit.
static ERRORS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// `_mi_error_message`: show `msg` (always under `verbose`; under
/// `show_errors` up to `max_errors` lines), then call the registered error
/// hook with `err`, or else the default handler, which sets `errno` only
/// when it is 0: `EINVAL` for `EINVAL`, `ENOMEM` for anything else
/// (`mi_error_default`). Under `secure` and in a debug build, `EFAULT`
/// (corrupted metadata) aborts as there. Reported under the owner token,
/// the hook is called when the entry ends ([`under_token`]).
pub fn error_message(err: i32, msg: &str) {
    report(err, msg, false);
}

/// [`error_message`] from a path that holds no token but may hold a view
/// of a page's or a heap's fields (the malloc fast path's pop, a free's
/// push and its checks): the hook is always kept for the end of the
/// thread's next token entry, since one called here that allocates or
/// frees re-enters the page the view borrows; so is the output hook, for
/// the line of the report. Without a hook the default handler runs at the
/// report. An error that aborts calls no hook.
#[cold]
#[inline(never)]
pub(crate) fn error_deferred(err: i32, msg: &str) {
    report(err, msg, true);
}

fn report(err: i32, msg: &str, defer: bool) {
    let show = option_is_enabled(2)
        || (option_is_enabled(0) && {
            let max = option_get(19); // max_errors
            // Relaxed: the counter only rations messages.
            max < 0 || ERRORS.fetch_add(1, Ordering::Relaxed) as u64 <= max as u64
        });
    if show {
        // One line, built on the stack: no formatter, no allocation.
        const PREFIX: &[u8] = b"rs_alloc: error: ";
        let mut buf = [0u8; 256];
        let m = msg.as_bytes();
        let n = PREFIX.len() + m.len().min(buf.len() - PREFIX.len());
        buf[..PREFIX.len()].copy_from_slice(PREFIX);
        buf[PREFIX.len()..n].copy_from_slice(&m[..n - PREFIX.len()]);
        out_fmt_at(
            core::str::from_utf8(&buf[..n]).unwrap_or("rs_alloc: error\n"),
            defer,
        );
    }
    if crate::hooks::Error::registered().is_none() {
        error_default(err);
        return;
    }
    // Under the owner token, or under a view: kept for the end of the
    // (next) entry.
    if defer || hooks_wait() {
        pend(|(n, out, mut codes)| match codes.get_mut(n) {
            Some(slot) => {
                *slot = err;
                (n + 1, out, codes)
            }
            None => (n, out, codes),
        });
        return;
    }
    call_error_hook(err);
}

/// Call the registered error hook with `err`, unless it is running already
/// on this thread. The default handler when none is registered any more.
fn call_error_hook(err: i32) {
    let Some(hook) = crate::hooks::Error::registered() else {
        error_default(err);
        return;
    };
    // A hook that reports an error again recurses until the stack dies.
    // `try_with`: this runs on allocation failures, which can happen after
    // the thread's locals are gone; there the hook is skipped.
    if IN_ERROR.try_with(|c| c.replace(true)).unwrap_or(true) {
        return;
    }
    let _clear = HookExit(|| {
        let _ = IN_ERROR.try_with(|c| c.set(false));
    });
    hook.call(err);
}

/// `mi_error_default`.
fn error_default(err: i32) {
    if (crate::types::MI_DEBUG > 0 || crate::types::MI_SECURE > 0) && err == crate::prim::EFAULT {
        crate::abort();
    }
    if crate::prim::errno() == 0 {
        crate::prim::set_errno(if err == crate::prim::EINVAL {
            crate::prim::EINVAL
        } else {
            crate::prim::ENOMEM
        });
    }
}

/// Warning attempts counted under `show_errors` with a nonnegative limit.
static WARNINGS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Send a whole line through [`out_fmt`] using upstream's `_mi_warning_message`
/// rules. `verbose` bypasses the count. With `show_errors`, the count before
/// increment must be at most `max_warnings`, so a limit of zero admits one
/// line. A negative limit admits every line. The default keeps `LD_PRELOAD`
/// programs quiet.
pub fn warning_message(msg: &str) {
    if !option_is_enabled(2) {
        if !option_is_enabled(0) {
            return;
        }
        let max = option_get(20); // max_warnings
        // Relaxed: the counter only rations messages; it publishes nothing.
        if max >= 0 && WARNINGS.fetch_add(1, Ordering::Relaxed) as u64 > max as u64 {
            return;
        }
    }
    out_fmt(msg);
}

/// `_mi_verbose_message`: under `verbose`, one line through [`out_fmt`].
pub fn verbose_message(args: core::fmt::Arguments<'_>) {
    use core::fmt::Write as _;
    if !option_is_enabled(2) {
        return;
    }
    let mut line = crate::stats::Text::<256>::new();
    let _ = line.write_str("rs_alloc: ");
    let _ = line.write_fmt(args);
    out_fmt(line.as_str());
}
