//! The differential harness shared by `differential.rs` (single-threaded)
//! and `differential_mt.rs` (multi-threaded); see `differential.rs`.
#![allow(dead_code)]
#![allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
// Every `unsafe` below is an `mi_*` call, or a read or write, on a block this
// harness allocated and tracks in a `Slot` (or on null / a stack address for
// the ownership queries); one blanket reason instead of one per call.
#![allow(clippy::undocumented_unsafe_blocks)]

use core::ffi::{c_char, c_void};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Mutex;

use rs_alloc::tooling::page::{block_size_of, natural_alignment_of_size};
use rs_alloc::tooling::prim::{errno, set_errno};
use rs_alloc_oracle::{Api, Heap, RS, UP};

const EXPECTED: &str = include_str!("../../expected_divergence.txt");

type Ptr = *mut c_void;

const MIB: usize = 1 << 20;
/// `MI_SMALL_SIZE_MAX`: the largest block of the small-page bins.
const SMALL_SIZE_MAX: usize = 128 * size_of::<usize>();
/// Bytes touched at each end of a block when filling or verifying it.
const EDGE: usize = 256;
/// Bytes checked at each end of a range that must be zero.
const ZERO_EDGE: usize = 64 * 1024;
/// Live requested bytes per side before allocations turn into frees.
const LIVE_CAP: usize = 256 * MIB;
const SLOTS: usize = 64;
/// The PR-sized run; `expected_divergence.txt` is complete for it.
pub const DEFAULT_SEEDS: usize = 16;
pub const DEFAULT_OPS: usize = 5_000;
const HEAPS: usize = 4;

pub fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------
// Deterministic generator (splitmix64)
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, pct: usize) -> bool {
        self.below(100) < pct
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len())]
    }
}

/// Sizes biased to the bin and class edges; big ones are rare.
fn gen_size(r: &mut Rng) -> usize {
    match r.below(100) {
        0..=39 => r.below(1025),
        40..=59 => r.pick(&[
            0, 1, 7, 8, 9, 15, 16, 17, 24, 32, 48, 63, 64, 65, 127, 128, 129, 512, 1023, 1024, 1025,
        ]),
        60..=83 => 1025 + r.below(64 * 1024),
        84..=93 => r.pick(&[
            4095,
            4096,
            4097,
            8191,
            8192,
            65535,
            65536,
            65537,
            128 * 1024 - 1,
            128 * 1024,
            128 * 1024 + 1,
            512 * 1024,
        ]),
        94..=97 => 64 * 1024 + r.below(2 * MIB),
        98 if r.chance(50) => 64 * 1024 + r.below(2 * MIB),
        _ => r.pick(&[
            MIB - 1,
            MIB,
            MIB + 1,
            4 * MIB,
            8 * MIB - 1,
            16 * MIB - 1,
            16 * MIB,
            16 * MIB + 1,
            32 * MIB - 64 * 1024,
            32 * MIB + 1,
        ]),
    }
}

/// Sizes that no allocator can serve.
fn gen_bad_size(r: &mut Rng) -> usize {
    r.pick(&[
        isize::MAX as usize,
        isize::MAX as usize + 1,
        usize::MAX,
        usize::MAX - 15,
        usize::MAX / 2,
    ])
}

fn gen_align(r: &mut Rng) -> usize {
    match r.below(100) {
        0..=72 => 1 << r.below(13),
        73..=89 => 1 << (13 + r.below(9)),
        90..=96 => r.pick(&[0, 3, 24, 48, 100, 4097]),
        _ => 1 << (22 + r.below(5)),
    }
}

fn size_bucket(n: usize) -> &'static str {
    match n {
        0 => "s0",
        1..=1024 => "small",
        1025..=131_072 => "medium",
        131_073..=16_777_215 => "large",
        16_777_216..=1_073_741_824 => "huge",
        _ => "toobig",
    }
}

/// Detail token of an observable that depends on the usable size of an
/// over-allocated block (see [`Slot::loose`]).
const OVERALLOC: &str = "overalloc";

fn loose_tag(loose: bool) -> &'static str {
    if loose { "/overalloc" } else { "" }
}

/// Whether upstream serves an aligned request with a plain allocation
/// (`mi_malloc_is_naturally_aligned`), whose usable size is the bin's.
fn naturally_aligned(size: usize, align: usize, offset: usize) -> bool {
    if offset != 0 {
        return false;
    }
    if align <= 1 {
        return true;
    }
    if align > size {
        return false;
    }
    if align <= 16 {
        return true;
    }
    // With `guarded` (MI_GUARDED), the plain allocation is tried only when
    // the theap's sampling countdown would not sample it
    // (`mi_theap_should_sample`), which follows each side's history.
    if cfg!(feature = "guarded") {
        return false;
    }
    // `mi_malloc_is_naturally_aligned`.
    align <= natural_alignment_of_size(block_size_of(size))
}

fn align_bucket(a: usize) -> &'static str {
    match a {
        0 => "a0",
        a if !a.is_power_of_two() => "a_npow2",
        1..=16 => "a<=16",
        17..=4096 => "a<=4K",
        4097..=0x100_0000 => "a<=16M",
        _ => "a>16M",
    }
}

// ---------------------------------------------------------------------------
// Divergence record
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Divergences {
    /// key -> first example.
    seen: BTreeMap<String, String>,
}

impl Divergences {
    fn add(&mut self, key: String, example: String) {
        self.seen.entry(key).or_insert(example);
    }
    pub fn merge(&mut self, other: Self) {
        for (k, v) in other.seen {
            self.add(k, v);
        }
    }
}

/// The configuration this binary compares: `secure` builds upstream with
/// MI_SECURE=4 and rs_alloc with its `secure` feature.
const CONFIG: &str = if cfg!(feature = "secure") {
    "secure"
} else {
    "default"
};

/// The lines of `expected_divergence.txt` that apply to [`CONFIG`]: key ->
/// whether the PR-sized run must still produce it.
fn expected_keys() -> BTreeMap<String, bool> {
    let mut m = BTreeMap::new();
    for line in EXPECTED.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, reason) = line.split_once('#').expect("`[tag] key  # reason`");
        assert!(!reason.trim().is_empty(), "no reason: {line}");
        let key = key.trim();
        let (tag, key) = match key.strip_prefix('[') {
            Some(rest) => rest.split_once("] ").expect("`[tag] key`"),
            None => ("", key),
        };
        let must_show = match tag {
            "" => true,
            "soak" | "addr" => false,
            t if t == CONFIG => true,
            "secure" | "default" => continue,
            t => panic!("unknown tag [{t}]"),
        };
        assert!(
            m.insert(key.to_owned(), must_show).is_none(),
            "duplicate key {key}"
        );
    }
    m
}

/// `op/observable` plus the detail tokens that name a distinct behaviour
/// (refused sizes and alignments, ownership probe kind, option index); size
/// buckets are dropped so the key set does not depend on which sizes a seed
/// happened to draw. An observable of an over-allocated block has one key
/// for every operation, `*/observable/.../overalloc`.
fn coarse_key(key: &str) -> String {
    const KEEP: &[&str] = &[
        "toobig", "a0", "a_npow2", "a>16M", "stack", "start", "interior", "overflow", OVERALLOC,
    ];
    let mut parts = key.split('/');
    let op = parts.next().unwrap_or("");
    let observable = parts.next().unwrap_or("");
    let mut tags: Vec<&str> = parts
        .flat_map(|p| p.split("->"))
        .filter(|t| KEEP.contains(t) || t.parse::<u32>().is_ok())
        .collect();
    tags.sort_unstable();
    tags.dedup();
    let op = if tags.contains(&OVERALLOC) { "*" } else { op };
    let mut out = format!("{op}/{observable}");
    for t in tags {
        out.push('/');
        out.push_str(t);
    }
    out
}

// ---------------------------------------------------------------------------
// Memory helpers
// ---------------------------------------------------------------------------

/// The ranges of `[0, n)` that are touched: both ends, `edge` bytes each.
fn edges(n: usize, edge: usize) -> [(usize, usize); 2] {
    if n <= 2 * edge {
        [(0, n), (n, n)]
    } else {
        [(0, edge), (n - edge, n)]
    }
}

/// # Safety
/// `p` writable for `n` bytes.
unsafe fn fill(p: Ptr, n: usize, seed: u8) {
    for (a, b) in edges(n, EDGE) {
        for i in a..b {
            // SAFETY: `i < n`.
            unsafe { p.cast::<u8>().add(i).write(seed ^ (i as u8)) };
        }
    }
}

/// # Safety
/// `p` readable for `n` bytes.
unsafe fn verify(p: Ptr, n: usize, seed: u8) -> bool {
    edges(n, EDGE).iter().all(|&(a, b)| {
        // SAFETY: `i < n`.
        (a..b).all(|i| unsafe { p.cast::<u8>().add(i).read() } == seed ^ (i as u8))
    })
}

/// # Safety
/// `p` readable for `[from, to)`.
unsafe fn zero(p: Ptr, from: usize, to: usize) -> bool {
    let n = to.saturating_sub(from);
    edges(n, ZERO_EDGE).iter().all(|&(a, b)| {
        // SAFETY: inside `[from, to)`.
        (a..b).all(|i| unsafe { p.cast::<u8>().add(from + i).read() } == 0)
    })
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Slot {
    pub rs: Ptr,
    pub up: Ptr,
    /// Requested bytes, valid on both sides.
    size: usize,
    fill: u8,
    /// Index into `heaps` when allocated in a first-class heap.
    heap: Option<usize>,
    /// Allocated by another thread (multi-threaded run).
    foreign: bool,
    /// The operation that produced the current blocks, for examples.
    origin: &'static str,
    /// The usable size depends on the block's address: the request was not
    /// naturally aligned, so the block is over-allocated and the pointer is
    /// the first aligned position in it (or it is a small block that
    /// happened to be aligned). Where a page's blocks start depends on the
    /// page's address, so that position is not the same in two allocators.
    loose: bool,
}

// SAFETY: a slot owns its two blocks; both allocators allow freeing a block
// from any thread.
unsafe impl Send for Slot {}

/// What an allocation promises to have zeroed.
#[derive(Clone, Copy)]
enum Zero {
    No,
    /// `[0, n)`.
    Bytes(usize),
    /// `[0, usable_size)`.
    Usable,
}

/// Whether a call's result reports failure, which is when `errno` is
/// specified (see [`Harness::call`]).
trait Outcome {
    fn failed(&self) -> bool;
}

impl<T> Outcome for *mut T {
    fn failed(&self) -> bool {
        self.is_null()
    }
}

/// `mi_umalloc`: the block and its size.
impl Outcome for (Ptr, usize) {
    fn failed(&self) -> bool {
        self.0.is_null()
    }
}

/// `mi_posix_memalign`: the error code and the out-pointer.
impl Outcome for (i32, Ptr) {
    fn failed(&self) -> bool {
        self.0 != 0
    }
}

/// Results that cannot report a failure.
macro_rules! infallible {
    ($($t:ty),*) => {$(
        impl Outcome for $t {
            fn failed(&self) -> bool {
                false
            }
        }
    )*};
}
infallible!((), bool, usize, core::ffi::c_long, (bool, usize));

pub struct Harness<'a> {
    rng: Rng,
    seed: u64,
    step: usize,
    slots: Vec<Option<Slot>>,
    heaps: Vec<Option<(Heap, Heap)>>,
    live: usize,
    div: Divergences,
    /// Multi-threaded: skip observables that depend on interleaving.
    mt: bool,
    transfer: Option<&'a Mutex<Vec<Option<Slot>>>>,
    errno_preset: i32,
}

impl<'a> Harness<'a> {
    pub fn new(seed: u64, mt: bool, transfer: Option<&'a Mutex<Vec<Option<Slot>>>>) -> Self {
        warm_up();
        Self {
            rng: Rng(seed),
            seed,
            step: 0,
            slots: vec![None; SLOTS],
            heaps: vec![None; HEAPS],
            live: 0,
            div: Divergences::default(),
            mt,
            transfer,
            errno_preset: 0,
        }
    }

    /// Record a divergence under its coarse key; the full key (with size
    /// buckets) goes into the example.
    fn record(&mut self, key: String, example: String) {
        let ex = format!("{key}, seed {} step {}: {example}", self.seed, self.step);
        self.div.add(coarse_key(&key), ex);
    }

    /// Both sides must agree on `rs` vs `up`.
    fn same<T: PartialEq + Debug>(&mut self, key: String, rs: T, up: T) {
        if rs != up {
            self.record(key, format!("rs_alloc {rs:?}, mimalloc {up:?}"));
        }
    }

    /// Each side must hold `ok`; a failure on either is a divergence (or, on
    /// both, a defect in both, recorded the same way).
    fn holds(&mut self, key: String, rs: bool, up: bool) {
        if !(rs && up) {
            self.record(key, format!("rs_alloc {rs}, mimalloc {up}"));
        }
    }

    /// Run `f` on both allocators with `errno` preset, and compare `errno`
    /// where the C library specifies it.
    ///
    /// `errno` is specified only after a call that reports failure; a call
    /// that succeeds may leave anything there. Upstream does: it does not
    /// restore `errno` after an advisory `madvise` the kernel refuses
    /// (`MADV_FREE` or `MADV_HUGEPAGE` returning `EINVAL`), so its value
    /// after a successful call depends on whether that call happened to
    /// purge or commit. So:
    /// - both sides fail: the two values must be equal;
    /// - both succeed: rs_alloc must have left `errno` alone or agree with
    ///   upstream (`realpath` succeeds with libc's `errno` on both sides);
    /// - one side fails: nothing is compared here. The caller records that
    ///   under its `null` or `ret` key, and the value on the side that
    ///   succeeded means nothing.
    fn call<T: Outcome>(&mut self, op: &str, detail: &str, f: impl Fn(&Api) -> T) -> (T, T) {
        let preset = self.errno_preset;
        set_errno(preset);
        let a = f(&RS);
        let ea = errno();
        set_errno(preset);
        let b = f(&UP);
        let eb = errno();
        let preset_tag = if preset == 0 { "e0" } else { "eset" };
        let specified = match (a.failed(), b.failed()) {
            (true, true) => true,
            (false, false) => ea != preset,
            _ => false,
        };
        if specified {
            self.same(format!("{op}/errno/{detail}/{preset_tag}"), ea, eb);
        }
        (a, b)
    }

    fn free_slot_index(&mut self) -> usize {
        let free: Vec<usize> = (0..SLOTS).filter(|&i| self.slots[i].is_none()).collect();
        if free.is_empty() {
            let i = self.rng.below(SLOTS);
            self.release(i);
            i
        } else {
            free[self.rng.below(free.len())]
        }
    }

    fn live_index(&mut self) -> Option<usize> {
        let live: Vec<usize> = (0..SLOTS).filter(|&i| self.slots[i].is_some()).collect();
        if live.is_empty() {
            None
        } else {
            Some(live[self.rng.below(live.len())])
        }
    }

    /// Free a slot with `mi_free` on both sides, checking its content first.
    fn release(&mut self, i: usize) {
        let Some(s) = self.slots[i].take() else {
            return;
        };
        self.live -= s.size;
        // SAFETY: live blocks of `s.size` bytes.
        let (a, b) = unsafe { (verify(s.rs, s.size, s.fill), verify(s.up, s.size, s.fill)) };
        self.holds(format!("free/content/{}", size_bucket(s.size)), a, b);
        // SAFETY: live blocks, freed once.
        unsafe {
            (RS.mi_free)(s.rs);
            (UP.mi_free)(s.up);
        }
    }

    /// Compare the results of an allocation and keep the pair as a slot.
    fn adopt(
        &mut self,
        op: &'static str,
        detail: &str,
        (rs, up): (Ptr, Ptr),
        size: usize,
        zero_of: Zero,
        align: usize,
        offset: usize,
        heap: Option<usize>,
    ) {
        let origin = op;
        self.same(format!("{op}/null/{detail}"), rs.is_null(), up.is_null());
        if rs.is_null() || up.is_null() {
            // SAFETY: null or a fresh block of that allocator.
            unsafe {
                (RS.mi_free)(rs);
                (UP.mi_free)(up);
            }
            return;
        }
        if align.is_power_of_two() {
            let ok = |p: Ptr| (p.addr() + offset).is_multiple_of(align);
            self.holds(format!("{op}/aligned/{detail}"), ok(rs), ok(up));
        }
        // SAFETY: fresh blocks.
        let (ua, ub) = unsafe { ((RS.mi_usable_size)(rs), (UP.mi_usable_size)(up)) };
        let loose = !naturally_aligned(size, align, offset);
        self.same(format!("{op}/usable/{detail}{}", loose_tag(loose)), ua, ub);
        self.holds(
            format!("{op}/usable_ge_size/{detail}"),
            ua >= size,
            ub >= size,
        );
        let zeroed = |p: Ptr, usable: usize| match zero_of {
            Zero::No => true,
            // SAFETY: `n <= size <= usable` bytes of a fresh block.
            Zero::Bytes(n) => unsafe { zero(p, 0, n) },
            // SAFETY: the usable extent of a fresh block.
            Zero::Usable => unsafe { zero(p, 0, usable) },
        };
        let (za, zb) = (zeroed(rs, ua), zeroed(up, ub));
        self.holds(format!("{op}/zeroed/{detail}"), za, zb);
        let fill = self.rng.next() as u8;
        // SAFETY: `size` bytes of fresh blocks.
        unsafe {
            fill_both(rs, up, size, fill);
        }
        let i = self.free_slot_index();
        self.live += size;
        self.slots[i] = Some(Slot {
            rs,
            up,
            size,
            fill,
            heap,
            foreign: false,
            origin,
            loose,
        });
    }

    /// A resize of slot `i` by `f`. `zero_tail`: the grown part must be zero.
    /// `frees_on_fail`: `reallocf` semantics.
    fn resize(
        &mut self,
        op: &'static str,
        i: usize,
        newsize: usize,
        align: usize,
        zero_tail: bool,
        frees_on_fail: bool,
        f: impl Fn(&Api, Ptr) -> Ptr,
    ) {
        let s = self.slots[i].take().expect("live slot");
        self.live -= s.size;
        let detail = format!(
            "{}->{}{}",
            size_bucket(s.size),
            size_bucket(newsize),
            if align > 1 {
                format!("/{}", align_bucket(align))
            } else {
                String::new()
            }
        );
        // An aligned realloc keeps a block that is already aligned. A block
        // is at a multiple of its size, so that is decided by the block size
        // only when the alignment divides it (or the block has its own
        // slices); else by the address.
        // SAFETY: a live block; `mi_good_size` is a pure function.
        let bsize = unsafe { (UP.mi_good_size)((UP.mi_usable_size)(s.up)) };
        let pinned = align <= 16 || bsize > 64 * 1024 || bsize & (align - 1) == 0;
        let (ra, rb) = self.call(op, &detail, |api| {
            f(api, if core::ptr::eq(api, &RS) { s.rs } else { s.up })
        });
        self.same(format!("{op}/null/{detail}"), ra.is_null(), rb.is_null());
        let origin = op;
        if ra.is_null() || rb.is_null() {
            // SAFETY: each side owns either its old block (failed resize
            // without `frees_on_fail`) or its new one.
            unsafe {
                for (api, old, new) in [(&RS, s.rs, ra), (&UP, s.up, rb)] {
                    if !new.is_null() {
                        (api.mi_free)(new);
                    } else if !frees_on_fail {
                        (api.mi_free)(old);
                    }
                }
            }
            return;
        }
        // The in-place decision follows the usable size of the old block, and
        // its address unless `pinned`. The new block is loose if it is the
        // old one, a new one that is not naturally aligned, or the old one
        // on one side only.
        let new_loose = align > 1 && !naturally_aligned(newsize, align, 0);
        let stayed = (ra == s.rs, rb == s.up);
        if !self.mt {
            self.same(
                format!(
                    "{op}/in_place/{detail}{}",
                    loose_tag(s.loose || new_loose || !pinned)
                ),
                stayed.0,
                stayed.1,
            );
        }
        let loose =
            (s.loose && (stayed.0 || stayed.1)) || new_loose || (!pinned && stayed.0 != stayed.1);
        let keep = s.size.min(newsize);
        // SAFETY: `keep` bytes of the resized blocks were the old content.
        let (ka, kb) = unsafe { (verify(ra, keep, s.fill), verify(rb, keep, s.fill)) };
        // `verify` checks both ends of `keep`; the old tail end moved if the
        // block shrank, so only the head is comparable then.
        let (ka, kb) = if newsize < s.size {
            // SAFETY: as above.
            unsafe {
                (
                    verify(ra, keep.min(EDGE), s.fill),
                    verify(rb, keep.min(EDGE), s.fill),
                )
            }
        } else {
            (ka, kb)
        };
        self.holds(format!("{op}/content/{detail}"), ka, kb);
        if align.is_power_of_two() {
            let ok = |p: Ptr| p.addr().is_multiple_of(align);
            self.holds(format!("{op}/aligned/{detail}"), ok(ra), ok(rb));
        }
        // SAFETY: live blocks.
        let (ua, ub) = unsafe { ((RS.mi_usable_size)(ra), (UP.mi_usable_size)(rb)) };
        self.same(format!("{op}/usable/{detail}{}", loose_tag(loose)), ua, ub);
        if zero_tail && newsize > s.size {
            // SAFETY: `[old, new)` is inside the resized blocks.
            let (za, zb) = unsafe { (zero(ra, s.size, newsize), zero(rb, s.size, newsize)) };
            self.holds(format!("{op}/zero_tail/{detail}"), za, zb);
        }
        let fill = self.rng.next() as u8;
        // SAFETY: `newsize` bytes of live blocks.
        unsafe { fill_both(ra, rb, newsize, fill) };
        self.live += newsize;
        self.slots[i] = Some(Slot {
            rs: ra,
            up: rb,
            size: newsize,
            fill,
            origin,
            loose,
            ..s
        });
    }

    pub fn one_op(&mut self) {
        self.step += 1;
        self.errno_preset = if self.rng.chance(20) { 77 } else { 0 };
        let full = self.live > LIVE_CAP;
        // Multi-threaded runs leave out heaps, ownership and collect: see
        // `differential_mt.rs`.
        let choice = self.rng.below(if self.mt { 70 } else { 100 });
        match choice {
            _ if full => {
                if let Some(i) = self.live_index() {
                    self.release(i);
                }
            }
            0..=11 => self.op_alloc(),
            12..=17 => self.op_aligned(),
            18..=21 => self.op_posix_family(),
            22..=31 => self.op_resize(),
            32..=45 => {
                if let Some(i) = self.live_index() {
                    self.op_free(i);
                }
            }
            46..=49 => self.op_usize(),
            50..=53 => self.op_edge(),
            54..=57 => self.op_strings(),
            58..=61 => self.op_bad_size(),
            62..=65 => self.op_expand(),
            66..=69 => self.op_transfer(),
            70..=79 => self.op_ownership(),
            80..=89 => self.op_heap(),
            _ => self.op_misc(),
        }
    }

    fn op_alloc(&mut self) {
        let n = gen_size(&mut self.rng);
        let d = size_bucket(n);
        let pick = self.rng.below(8);
        let (op, res, zero_of) = match pick {
            0 => (
                "malloc",
                self.call("malloc", d, |a| unsafe { (a.mi_malloc)(n) }),
                Zero::No,
            ),
            1 => {
                let r = self.call("zalloc", d, |a| unsafe { (a.mi_zalloc)(n) });
                ("zalloc", r, Zero::Usable)
            }
            2 => {
                let c = 1 + self.rng.below(8);
                let r = self.call("calloc", d, |a| unsafe { (a.mi_calloc)(c, n / c) });
                return self.adopt(
                    "calloc",
                    d,
                    r,
                    n / c * c,
                    Zero::Bytes(n / c * c),
                    1,
                    0,
                    None,
                );
            }
            3 => {
                let r = self.call("mallocn", d, |a| unsafe { (a.mi_mallocn)(1, n) });
                ("mallocn", r, Zero::No)
            }
            4 if n <= 1024 => {
                let r = self.call("malloc_small", d, |a| unsafe { (a.mi_malloc_small)(n) });
                ("malloc_small", r, Zero::No)
            }
            5 if n <= 1024 => {
                let r = self.call("zalloc_small", d, |a| unsafe { (a.mi_zalloc_small)(n) });
                ("zalloc_small", r, Zero::Bytes(n))
            }
            6 => {
                let r = self.call("new_nothrow", d, |a| unsafe { (a.mi_new_nothrow)(n) });
                ("new_nothrow", r, Zero::No)
            }
            _ => {
                let mut bs = (0usize, 0usize);
                let (ra, rb) = self.call("umalloc", d, |a| {
                    let mut b = 0;
                    // SAFETY: valid out-pointer.
                    let p = unsafe { (a.mi_umalloc)(n, &mut b) };
                    (p, b)
                });
                bs.0 = ra.1;
                bs.1 = rb.1;
                if !ra.0.is_null() && !rb.0.is_null() {
                    self.same(format!("umalloc/bsize/{d}"), bs.0, bs.1);
                }
                ("umalloc", (ra.0, rb.0), Zero::No)
            }
        };
        self.adopt(op, d, res, n, zero_of, 1, 0, None);
    }

    fn op_aligned(&mut self) {
        let n = gen_size(&mut self.rng);
        let al = gen_align(&mut self.rng);
        let d = format!("{}/{}", size_bucket(n), align_bucket(al));
        match self.rng.below(5) {
            0 => {
                let r = self.call("malloc_aligned", &d, |a| unsafe {
                    (a.mi_malloc_aligned)(n, al)
                });
                self.adopt("malloc_aligned", &d, r, n, Zero::No, al, 0, None);
            }
            1 => {
                let off = if self.rng.chance(70) {
                    self.rng.below(al.max(1))
                } else {
                    al + 8
                };
                let d = format!("{d}/{}", if off < al.max(1) { "off<a" } else { "off>=a" });
                let r = self.call("malloc_aligned_at", &d, |a| unsafe {
                    (a.mi_malloc_aligned_at)(n, al, off)
                });
                self.adopt("malloc_aligned_at", &d, r, n, Zero::No, al, off, None);
            }
            2 => {
                let r = self.call("zalloc_aligned", &d, |a| unsafe {
                    (a.mi_zalloc_aligned)(n, al)
                });
                self.adopt("zalloc_aligned", &d, r, n, Zero::Usable, al, 0, None);
            }
            3 => {
                let r = self.call("calloc_aligned", &d, |a| unsafe {
                    (a.mi_calloc_aligned)(1, n, al)
                });
                self.adopt("calloc_aligned", &d, r, n, Zero::Bytes(n), al, 0, None);
            }
            _ => {
                let r = self.call("memalign", &d, |a| unsafe { (a.mi_memalign)(al, n) });
                self.adopt("memalign", &d, r, n, Zero::No, al, 0, None);
            }
        }
    }

    fn op_posix_family(&mut self) {
        let n = if self.rng.chance(10) {
            gen_bad_size(&mut self.rng)
        } else {
            gen_size(&mut self.rng)
        };
        let al = if self.rng.chance(30) {
            self.rng.pick(&[0, 1, 2, 4, 3, 24, 48])
        } else {
            gen_align(&mut self.rng)
        };
        let d = format!("{}/{}", size_bucket(n), align_bucket(al));
        if self.rng.chance(50) {
            let mut sentinel_a = 0u8;
            let mut sentinel_b = 0u8;
            let sa: Ptr = (&raw mut sentinel_a).cast();
            let sb: Ptr = (&raw mut sentinel_b).cast();
            let (ra, rb) = self.call("posix_memalign", &d, |a| {
                let mut out = if core::ptr::eq(a, &RS) { sa } else { sb };
                // SAFETY: valid out-pointer.
                let e = unsafe { (a.mi_posix_memalign)(&mut out, al, n) };
                (e, out)
            });
            self.same(format!("posix_memalign/ret/{d}"), ra.0, rb.0);
            let untouched = |r: (i32, Ptr), s: Ptr| r.0 == 0 || r.1 == s;
            self.holds(
                format!("posix_memalign/out_untouched/{d}"),
                untouched(ra, sa),
                untouched(rb, sb),
            );
            let pa = if ra.0 == 0 {
                ra.1
            } else {
                core::ptr::null_mut()
            };
            let pb = if rb.0 == 0 {
                rb.1
            } else {
                core::ptr::null_mut()
            };
            self.adopt("posix_memalign", &d, (pa, pb), n, Zero::No, al, 0, None);
        } else {
            let r = self.call("aligned_alloc", &d, |a| unsafe {
                (a.mi_aligned_alloc)(al, n)
            });
            self.adopt("aligned_alloc", &d, r, n, Zero::No, al, 0, None);
        }
    }

    fn op_resize(&mut self) {
        let Some(i) = self.live_index() else {
            return self.op_alloc();
        };
        let slot = self.slots[i].expect("live");
        let n = gen_size(&mut self.rng);
        // A block of a first-class heap is only resized within that heap: a
        // plain `realloc` that moves it lands in the default heap, and the
        // slot would then name the wrong heap.
        let pick = if slot.heap.is_some() {
            8
        } else {
            self.rng.below(9)
        };
        match pick {
            0 => self.resize("realloc", i, n, 1, false, false, |a, p| unsafe {
                (a.mi_realloc)(p, n)
            }),
            1 => self.resize("reallocf", i, n, 1, false, true, |a, p| unsafe {
                (a.mi_reallocf)(p, n)
            }),
            2 => self.resize("reallocn", i, n, 1, false, false, |a, p| unsafe {
                (a.mi_reallocn)(p, 1, n)
            }),
            3 => self.resize("reallocarray", i, n, 1, false, false, |a, p| unsafe {
                (a.mi_reallocarray)(p, 1, n)
            }),
            4 if slot.heap.is_none() && self.zeroed_slot(i) => {
                self.resize("rezalloc", i, n, 1, true, false, |a, p| unsafe {
                    (a.mi_rezalloc)(p, n)
                });
            }
            5 if slot.heap.is_none() && self.zeroed_slot(i) => {
                self.resize("recalloc", i, n, 1, true, false, |a, p| unsafe {
                    (a.mi_recalloc)(p, 1, n)
                });
            }
            6 => {
                let al = 1 << self.rng.below(13);
                self.resize("realloc_aligned", i, n, al, false, false, |a, p| unsafe {
                    (a.mi_realloc_aligned)(p, n, al)
                });
            }
            7 => self.resize("urealloc", i, n, 1, false, false, |a, p| {
                let (mut pre, mut post) = (0, 0);
                // SAFETY: valid out-pointers; `p` live.
                unsafe { (a.mi_urealloc)(p, n, &mut pre, &mut post) }
            }),
            _ => {
                let s = slot;
                if s.heap.is_some() {
                    let n2 = n;
                    let h = s.heap.and_then(|h| self.heaps[h]);
                    if let Some((ha, hb)) = h {
                        self.resize("heap_realloc", i, n2, 1, false, false, |a, p| unsafe {
                            let heap = if core::ptr::eq(a, &RS) { ha } else { hb };
                            (a.mi_heap_realloc)(heap, p, n2)
                        });
                        return;
                    }
                }
                self.resize("realloc", i, n, 1, false, false, |a, p| unsafe {
                    (a.mi_realloc)(p, n)
                });
            }
        }
    }

    /// `rezalloc`/`recalloc` promise zeroed growth only for blocks that were
    /// zero-allocated; this harness refills every block, so instead zero the
    /// slot's usable tail on both sides first, as a zeroed block would be.
    fn zeroed_slot(&self, i: usize) -> bool {
        let Some(s) = self.slots[i] else {
            return false;
        };
        if s.size > MIB {
            return false;
        }
        // SAFETY: live blocks; zeroing `[size, usable)` stays inside them.
        unsafe {
            let ua = (RS.mi_usable_size)(s.rs);
            let ub = (UP.mi_usable_size)(s.up);
            core::ptr::write_bytes(s.rs.cast::<u8>().add(s.size), 0, ua - s.size);
            core::ptr::write_bytes(s.up.cast::<u8>().add(s.size), 0, ub - s.size);
        }
        true
    }

    fn op_free(&mut self, i: usize) {
        let s = self.slots[i].expect("live");
        match self.rng.below(5) {
            0 => {
                self.slots[i] = None;
                self.live -= s.size;
                // `mi_free_size` takes a size up to `MI_SMALL_SIZE_MAX` for a
                // block of a small page: v3 frees it by the small-page
                // layout. A block shrunk in place by `mi_expand`, or
                // over-allocated for its alignment, is freed by `mi_free`.
                // SAFETY: live blocks, freed once with their requested size.
                unsafe {
                    if s.size <= SMALL_SIZE_MAX && (UP.mi_usable_size)(s.up) > SMALL_SIZE_MAX {
                        (RS.mi_free)(s.rs);
                        (UP.mi_free)(s.up);
                    } else {
                        (RS.mi_free_size)(s.rs, s.size);
                        (UP.mi_free_size)(s.up, s.size);
                    }
                }
            }
            1 => {
                self.slots[i] = None;
                self.live -= s.size;
                let (mut fa, mut fb) = (0, 0);
                // SAFETY: live blocks, freed once.
                unsafe {
                    let ua = (RS.mi_usable_size)(s.rs);
                    let ub = (UP.mi_usable_size)(s.up);
                    (RS.mi_ufree)(s.rs, &mut fa);
                    (UP.mi_ufree)(s.up, &mut fb);
                    self.holds(
                        format!("ufree/size_is_usable/{}", size_bucket(s.size)),
                        fa == ua,
                        fb == ub,
                    );
                }
            }
            _ => self.release(i),
        }
    }

    fn op_usize(&mut self) {
        let n = if self.rng.chance(10) {
            gen_bad_size(&mut self.rng)
        } else {
            gen_size(&mut self.rng)
        };
        let d = size_bucket(n);
        let (a, b) = self.call("good_size", d, |a| unsafe { (a.mi_good_size)(n) });
        self.same(format!("good_size/value/{d}"), a, b);
        if let Some(i) = self.live_index() {
            let s = self.slots[i].expect("live");
            // SAFETY: live blocks.
            let (ua, ub) = unsafe { ((RS.mi_usable_size)(s.rs), (UP.mi_usable_size)(s.up)) };
            self.holds(
                format!("usable_size/ge_size/{}", size_bucket(s.size)),
                ua >= s.size,
                ub >= s.size,
            );
        }
    }

    fn op_bad_size(&mut self) {
        let n = gen_bad_size(&mut self.rng);
        let d = size_bucket(n);
        let c = self.rng.pick(&[2usize, 16, 1000, usize::MAX]);
        let res = match self.rng.below(7) {
            0 => (
                "malloc",
                self.call("malloc", d, |a| unsafe { (a.mi_malloc)(n) }),
            ),
            1 => (
                "calloc",
                self.call("calloc", d, |a| unsafe { (a.mi_calloc)(c, n / 2 + 1) }),
            ),
            2 => (
                "mallocn",
                self.call("mallocn", d, |a| unsafe { (a.mi_mallocn)(c, n / 2 + 1) }),
            ),
            3 => (
                "zalloc",
                self.call("zalloc", d, |a| unsafe { (a.mi_zalloc)(n) }),
            ),
            4 => (
                "new_nothrow",
                self.call("new_nothrow", d, |a| unsafe { (a.mi_new_nothrow)(n) }),
            ),
            5 => {
                let al = 1 << self.rng.below(13);
                (
                    "malloc_aligned",
                    self.call("malloc_aligned", d, |a| unsafe {
                        (a.mi_malloc_aligned)(n, al)
                    }),
                )
            }
            _ => (
                "realloc_null",
                self.call("realloc_null", d, |a| unsafe {
                    (a.mi_realloc)(core::ptr::null_mut(), n)
                }),
            ),
        };
        self.adopt(res.0, d, res.1, 0, Zero::No, 1, 0, None);
        // Overflowing count * size on a live block.
        if let Some(i) = self.live_index() {
            let s = self.slots[i].expect("live");
            let (ra, rb) = self.call("reallocn", "overflow", |a| unsafe {
                (a.mi_reallocn)(if core::ptr::eq(a, &RS) { s.rs } else { s.up }, c, n)
            });
            self.same(
                "reallocn/null/overflow".to_owned(),
                ra.is_null(),
                rb.is_null(),
            );
            if !ra.is_null() || !rb.is_null() {
                // A side that "succeeded" owns a new block and freed the old
                // one; drop the slot to keep the books straight.
                self.slots[i] = None;
                self.live -= s.size;
                // SAFETY: whatever each side holds now.
                unsafe {
                    (RS.mi_free)(if ra.is_null() { s.rs } else { ra });
                    (UP.mi_free)(if rb.is_null() { s.up } else { rb });
                }
            }
        }
    }

    fn op_edge(&mut self) {
        match self.rng.below(6) {
            0 => {
                self.call("free_null", "-", |a| unsafe {
                    (a.mi_free)(core::ptr::null_mut())
                });
            }
            1 => {
                let r = self.call("realloc_null", "s0", |a| unsafe {
                    (a.mi_realloc)(core::ptr::null_mut(), 0)
                });
                self.adopt("realloc_null", "s0", r, 0, Zero::No, 1, 0, None);
            }
            2 => {
                let r = self.call("reallocarray_null", "0x16", |a| unsafe {
                    (a.mi_reallocarray)(core::ptr::null_mut(), 0, 16)
                });
                self.adopt("reallocarray_null", "0x16", r, 0, Zero::No, 1, 0, None);
            }
            3 => {
                // Two malloc(0) are distinct and freeable.
                let (a, b) = self.call("malloc0_pair", "-", |a| unsafe {
                    let p = (a.mi_malloc)(0);
                    let q = (a.mi_malloc)(0);
                    let distinct = p != q && !p.is_null() && !q.is_null();
                    (a.mi_free)(p);
                    (a.mi_free)(q);
                    distinct
                });
                self.holds("malloc0/distinct/-".to_owned(), a, b);
            }
            4 => {
                let (a, b) = self.call("realloc_zero", "-", |a| unsafe {
                    let p = (a.mi_malloc)(16);
                    let q = (a.mi_realloc)(p, 0);
                    let nonnull = !q.is_null();
                    (a.mi_free)(if q.is_null() { p } else { q });
                    nonnull
                });
                self.same("realloc_zero/nonnull/-".to_owned(), a, b);
            }
            _ => {
                let (a, b) = self.call("calloc0", "-", |a| unsafe {
                    let p = (a.mi_calloc)(0, 1000);
                    let u = (a.mi_usable_size)(p);
                    (a.mi_free)(p);
                    (p.is_null(), u)
                });
                self.same("calloc0/null_usable/-".to_owned(), a, b);
            }
        }
    }

    fn op_strings(&mut self) {
        let len = self.rng.below(300);
        let mut s: Vec<u8> = (0..len).map(|_| b'a' + self.rng.below(26) as u8).collect();
        s.push(0);
        let sp = s.as_ptr().cast::<c_char>();
        let d = size_bucket(len + 1);
        let res = match self.rng.below(3) {
            0 => (
                "strdup",
                self.call("strdup", d, |a| unsafe { (a.mi_strdup)(sp) }.cast()),
                len,
            ),
            1 => {
                let n = self.rng.below(len + 10);
                (
                    "strndup",
                    self.call("strndup", d, |a| unsafe { (a.mi_strndup)(sp, n) }.cast()),
                    len.min(n),
                )
            }
            _ => {
                let path = if self.rng.chance(50) {
                    c".".as_ptr()
                } else {
                    c"/nonexistent/x".as_ptr()
                };
                let (a, b) = self.call("realpath", "-", |a| unsafe {
                    (a.mi_realpath)(path, core::ptr::null_mut())
                });
                self.same("realpath/null/-".to_owned(), a.is_null(), b.is_null());
                // SAFETY: NUL-terminated results of realpath, then freed.
                unsafe {
                    if !a.is_null() && !b.is_null() {
                        self.same(
                            "realpath/value/-".to_owned(),
                            core::ffi::CStr::from_ptr(a).to_owned(),
                            core::ffi::CStr::from_ptr(b).to_owned(),
                        );
                    }
                    (RS.mi_free)(a.cast());
                    (UP.mi_free)(b.cast());
                }
                return;
            }
        };
        let (op, (a, b), want): (&str, (Ptr, Ptr), usize) = res;
        // SAFETY: NUL-terminated copies.
        let ok = |p: Ptr| {
            p.is_null() || unsafe { core::ffi::CStr::from_ptr(p.cast()) }.to_bytes() == &s[..want]
        };
        self.holds(format!("{op}/value/{d}"), ok(a), ok(b));
        self.adopt(op, d, (a, b), want + 1, Zero::No, 1, 0, None);
    }

    fn op_expand(&mut self) {
        let Some(i) = self.live_index() else {
            return;
        };
        let s = self.slots[i].expect("live");
        // SAFETY: live blocks.
        let ua = unsafe { (RS.mi_usable_size)(s.rs) };
        let n = match self.rng.below(3) {
            0 => ua,
            1 => s.size / 2,
            _ => gen_size(&mut self.rng),
        };
        let d = format!("{}->{}", size_bucket(s.size), size_bucket(n));
        let (a, b) = self.call("expand", &d, |a| unsafe {
            (a.mi_expand)(if core::ptr::eq(a, &RS) { s.rs } else { s.up }, n)
        });
        self.same(
            format!("expand/null/{d}{}", loose_tag(s.loose)),
            a.is_null(),
            b.is_null(),
        );
        self.holds(
            format!("expand/same_ptr/{d}"),
            a.is_null() || a == s.rs,
            b.is_null() || b == s.up,
        );
        if !a.is_null() && !b.is_null() && n < s.size {
            // Both shrank in place: the slot's valid extent shrinks too, and
            // its tail end moves, so refill.
            unsafe { fill_both(s.rs, s.up, n, s.fill) };
            self.live -= s.size - n;
            self.slots[i] = Some(Slot { size: n, ..s });
        } else if !a.is_null() && !b.is_null() && n > s.size {
            // SAFETY: both blocks now hold `n` bytes.
            unsafe { fill_both(s.rs, s.up, n, s.fill) };
            self.live += n - s.size;
            self.slots[i] = Some(Slot { size: n, ..s });
        }
    }

    fn op_ownership(&mut self) {
        let mut stack = 0u64;
        let sp: Ptr = (&raw mut stack).cast();
        let (a, b) = self.call("check_owned", "stack", |a| unsafe {
            (a.mi_check_owned)(sp)
        });
        self.same("check_owned/value/stack".to_owned(), a, b);
        let (a, b) = self.call("is_in_heap_region", "stack", |a| unsafe {
            (a.mi_is_in_heap_region)(sp)
        });
        self.same("is_in_heap_region/value/stack".to_owned(), a, b);
        let Some(i) = self.live_index() else {
            return;
        };
        let s = self.slots[i].expect("live");
        if s.foreign {
            return;
        }
        let d = size_bucket(s.size);
        for (what, off) in [("start", 0usize), ("interior", s.size / 2)] {
            if off >= s.size.max(1) {
                continue;
            }
            // SAFETY: inside live blocks.
            let (pa, pb): (Ptr, Ptr) = unsafe { (s.rs.byte_add(off), s.up.byte_add(off)) };
            // SAFETY: ownership queries on live addresses.
            let (a, b) = unsafe { ((RS.mi_is_in_heap_region)(pa), (UP.mi_is_in_heap_region)(pb)) };
            let d = format!("{d}/from:{}", s.origin);
            self.same(format!("is_in_heap_region/value/{what}/{d}"), a, b);
            if let Some(h) = s.heap.and_then(|h| self.heaps[h]) {
                // SAFETY: live heaps of this thread.
                let (a, b) = unsafe {
                    (
                        (RS.mi_heap_contains)(h.0, pa),
                        (UP.mi_heap_contains)(h.1, pb),
                    )
                };
                self.same(format!("heap_contains/value/{what}/{d}"), a, b);
            } else if s.heap.is_none() {
                // SAFETY: as above.
                let (a, b) = unsafe { ((RS.mi_check_owned)(pa), (UP.mi_check_owned)(pb)) };
                self.same(
                    format!("check_owned/value/{what}/{d}{}", loose_tag(s.loose)),
                    a,
                    b,
                );
                // SAFETY: as above.
                let (a, b) =
                    unsafe { ((RS.mi_any_heap_contains)(pa), (UP.mi_any_heap_contains)(pb)) };
                self.same(format!("any_heap_contains/value/{what}/{d}"), a, b);
            }
        }
    }

    fn op_heap(&mut self) {
        let h = self.rng.below(HEAPS);
        match (self.heaps[h], self.rng.below(10)) {
            (None, _) => {
                // SAFETY: plain heap creation.
                let pair = unsafe { ((RS.mi_heap_new)(), (UP.mi_heap_new)()) };
                self.same(
                    "heap_new/null/-".to_owned(),
                    pair.0.is_null(),
                    pair.1.is_null(),
                );
                if !pair.0.is_null() && !pair.1.is_null() {
                    self.heaps[h] = Some(pair);
                }
            }
            (Some((ha, hb)), 0) => {
                // Delete: the heap's blocks migrate to the default heap.
                // SAFETY: live heaps of this thread.
                unsafe {
                    (RS.mi_heap_delete)(ha);
                    (UP.mi_heap_delete)(hb);
                }
                self.heaps[h] = None;
                for s in self.slots.iter_mut().flatten() {
                    if s.heap == Some(h) {
                        s.heap = None;
                    }
                }
            }
            (Some((ha, hb)), 1) => {
                // Destroy: every block of the heap is gone.
                // SAFETY: live heaps of this thread.
                unsafe {
                    (RS.mi_heap_destroy)(ha);
                    (UP.mi_heap_destroy)(hb);
                }
                self.heaps[h] = None;
                for slot in &mut self.slots {
                    if slot.is_some_and(|s| s.heap == Some(h)) {
                        self.live -= slot.expect("live").size;
                        *slot = None;
                    }
                }
            }
            (Some((ha, hb)), k) => {
                let n = gen_size(&mut self.rng);
                if k < 6 {
                    let d = size_bucket(n);
                    let r = self.call("heap_malloc", d, |a| unsafe {
                        (a.mi_heap_malloc)(if core::ptr::eq(a, &RS) { ha } else { hb }, n)
                    });
                    self.adopt("heap_malloc", d, r, n, Zero::No, 1, 0, Some(h));
                } else {
                    let al = gen_align(&mut self.rng);
                    let d = format!("{}/{}", size_bucket(n), align_bucket(al));
                    let r = self.call("heap_zalloc_aligned", &d, |a| unsafe {
                        (a.mi_heap_zalloc_aligned)(
                            if core::ptr::eq(a, &RS) { ha } else { hb },
                            n,
                            al,
                        )
                    });
                    self.adopt(
                        "heap_zalloc_aligned",
                        &d,
                        r,
                        n,
                        Zero::Usable,
                        al,
                        0,
                        Some(h),
                    );
                }
            }
        }
    }

    fn op_misc(&mut self) {
        match self.rng.below(4) {
            0 | 1 => {
                let force = self.rng.chance(20);
                self.call("collect", "-", |a| unsafe { (a.mi_collect)(force) });
            }
            _ => self.op_alloc(),
        }
    }

    /// Multi-threaded only: swap a slot with the shared transfer table, so
    /// blocks are freed, resized and checked by threads that did not
    /// allocate them.
    fn op_transfer(&mut self) {
        let Some(t) = self.transfer else {
            return self.op_alloc();
        };
        let i = self.rng.below(SLOTS);
        if self.slots[i].is_some_and(|s| s.heap.is_some()) {
            return;
        }
        let j = self.rng.below(t.lock().unwrap().len());
        let mine = self.slots[i].take();
        if let Some(s) = mine {
            self.live -= s.size;
        }
        let theirs = core::mem::replace(&mut t.lock().unwrap()[j], mine);
        if let Some(mut s) = theirs {
            s.foreign = true;
            self.live += s.size;
            self.slots[i] = Some(s);
        }
    }

    pub fn finish(mut self) -> Divergences {
        for i in 0..SLOTS {
            self.release(i);
        }
        for h in self.heaps.iter_mut() {
            if let Some((ha, hb)) = h.take() {
                // SAFETY: live heaps of this thread; their blocks were freed.
                unsafe {
                    (RS.mi_heap_delete)(ha);
                    (UP.mi_heap_delete)(hb);
                }
            }
        }
        self.div
    }
}

/// # Safety
/// Both writable for `n` bytes.
unsafe fn fill_both(a: Ptr, b: Ptr, n: usize, seed: u8) {
    // SAFETY: caller contract.
    unsafe {
        fill(a, n, seed);
        fill(b, n, seed);
    }
}

pub fn report(div: &Divergences, ratchet_unseen: bool) {
    let expected = expected_keys();
    let mut problems = Vec::new();
    for (k, ex) in &div.seen {
        if !expected.contains_key(k) {
            problems.push(format!("new divergence {k}  ({ex})"));
        }
    }
    if ratchet_unseen {
        for (k, &must_show) in &expected {
            if must_show && !div.seen.contains_key(k) {
                problems.push(format!(
                    "{k}: no longer diverges; remove it from expected_divergence.txt"
                ));
            }
        }
    }
    assert!(problems.is_empty(), "[{CONFIG}]\n{}", problems.join("\n"));
}

/// Initialise both allocators once before any comparison: first-use side
/// effects (upstream leaves `errno` = ENOENT from its start-up probes) are
/// pinned by `first_use_errno` below, not attributed to a random first op.
pub fn warm_up() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        (RS.mi_free)((RS.mi_malloc)(8));
        (UP.mi_free)((UP.mi_malloc)(8));
    });
}

/// Every option's default value, by index (`mi_option_e`).
pub fn compare_options(h: &mut Harness<'_>) {
    for o in 0..55 {
        let (a, b) = h.call("option_get", "-", |a| unsafe { (a.mi_option_get)(o) });
        h.same(format!("option_get/value/{o}"), a, b);
    }
}
