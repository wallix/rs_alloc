//! Differential of the v3 bitmaps (`rs_alloc`'s `bitmap`) against
//! upstream v3.7.2's `src/arena/bitmap.c`: one seeded sequence of operations
//! runs on both, single-threaded, and every result and every word of both
//! bitmaps (chunk count, chunkmap, bin maps, chunks) must agree after each
//! operation. The ranges are biased to word and chunk edges.
//!
//! Run: cargo test -p rs_alloc-oracle --test core_bitmap
#![cfg(target_os = "linux")]

use core::ffi::c_void;
use std::alloc::Layout;

use rs_alloc::tooling::bitmap::{
    BCHUNK_BITS, BCHUNK_FIELDS, BCHUNK_SIZE, BFIELD_BITS, Bbitmap, Bchunk, Bitmap,
};
use rs_alloc_oracle::v3;
use rs_alloc_oracle::v3::bitmap as c;

/// Chunks of the Rust bitmaps; a run uses some or all of them.
const CAP: usize = 70;

/// Operations per seed.
const OPS: usize = 3000;

/// Seeds per chunk count.
const SEEDS: u64 = 6;

/// Chunk counts: one, a few, and past one chunkmap word.
const COUNTS: [usize; 4] = [1, 2, 5, CAP];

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
    fn tseq(&mut self) -> usize {
        if self.chance(50) {
            self.below(16)
        } else {
            self.next() as usize
        }
    }
}

/// An index in `0..max`, half the time next to a word or chunk edge.
fn gen_idx(r: &mut Rng, max: usize) -> usize {
    if r.chance(50) {
        let base = r.below(max / BCHUNK_BITS) * BCHUNK_BITS;
        let edge = [
            0,
            BFIELD_BITS,
            2 * BFIELD_BITS,
            BCHUNK_BITS / 2,
            BCHUNK_BITS,
        ][r.below(5)];
        let off = r.below(5);
        (base + edge + off).saturating_sub(2).min(max - 1)
    } else {
        r.below(max)
    }
}

/// A count `>= 1` for a range from `idx`, within `max`.
fn gen_len(r: &mut Rng, idx: usize, max: usize) -> usize {
    let n = match r.below(10) {
        0..=2 => 1 + r.below(4),
        3 => 8,
        4 => BFIELD_BITS - 1 + r.below(3),
        5 => 1 + r.below(BFIELD_BITS),
        6 => BCHUNK_BITS - 1 + r.below(3),
        7 => 1 + r.below(BCHUNK_BITS),
        _ => 1 + r.below(3 * BCHUNK_BITS),
    };
    n.min(max - idx)
}

// ---------------------------------------------------------------------------
// The C bitmaps
// ---------------------------------------------------------------------------

/// Zeroed memory for a C bitmap, aligned as its chunks.
struct CMem {
    ptr: *mut u8,
    layout: Layout,
}

impl CMem {
    fn new(size: usize) -> Self {
        let layout = Layout::from_size_align(size, BCHUNK_SIZE).unwrap();
        // SAFETY: `size` is non-zero (a bitmap has a header).
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        Self { ptr, layout }
    }
    fn p(&self) -> *mut c_void {
        self.ptr.cast()
    }
    /// The word at byte `off`.
    fn word(&self, off: usize) -> usize {
        assert!(off + size_of::<usize>() <= self.layout.size());
        // SAFETY: in bounds and word-aligned; single-threaded, so no
        // concurrent atomic write.
        unsafe { self.ptr.add(off).cast::<usize>().read() }
    }
    /// The fields of the chunk at byte `off`.
    fn chunk(&self, off: usize) -> Vec<usize> {
        (0..BCHUNK_FIELDS)
            .map(|i| self.word(off + i * size_of::<usize>()))
            .collect()
    }
}

impl Drop for CMem {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.ptr, self.layout) }
    }
}

fn subproc() -> *mut c_void {
    // SAFETY: a malloc initializes the v3 process, whose main subprocess
    // the bin statistics of `mi_bbitmap_set_chunk_bin` update.
    unsafe {
        v3::mi_free(v3::mi_malloc(8));
        let s = v3::_mi_subproc_main();
        assert!(!s.is_null());
        s
    }
}

fn some(found: bool, idx: usize) -> Option<usize> {
    found.then_some(idx)
}

// ---------------------------------------------------------------------------
// Callbacks: a deterministic claim, and a visit log that may stop early
// ---------------------------------------------------------------------------

/// A claim decided by a hash of the index and a salt, logging its calls.
struct Claim {
    salt: u64,
    log: Vec<usize>,
}

impl Claim {
    fn decide(&mut self, idx: usize) -> (bool, bool) {
        self.log.push(idx);
        let h = Rng(self.salt ^ idx as u64).next();
        (h.is_multiple_of(3), h.is_multiple_of(2))
    }
}

unsafe extern "C" fn c_claim(idx: usize, arg: *mut c_void, keep_set: *mut bool) -> bool {
    // SAFETY: `arg` is the `Claim` the test passed; `keep_set` is C's local.
    let (claimed, keep) = unsafe { (*arg.cast::<Claim>()).decide(idx) };
    // SAFETY: as above.
    unsafe { *keep_set = keep };
    claimed
}

/// A visitor that logs and stops after `limit` calls.
struct Visit {
    limit: usize,
    log: Vec<(usize, usize)>,
}

impl Visit {
    fn visit(&mut self, idx: usize, n: usize) -> bool {
        self.log.push((idx, n));
        self.log.len() < self.limit
    }
}

unsafe extern "C" fn c_visit(idx: usize, n: usize, _arena: *mut c_void, arg: *mut c_void) -> bool {
    // SAFETY: `arg` is the `Visit` the test passed.
    unsafe { (*arg.cast::<Visit>()).visit(idx, n) }
}

// ---------------------------------------------------------------------------
// mi_bitmap_t
// ---------------------------------------------------------------------------

struct Pair {
    rs: Box<Bitmap>,
    c: CMem,
    count: usize,
}

impl Pair {
    fn new(count: usize) -> Self {
        let bits = count * BCHUNK_BITS;
        let mut cc = 0;
        // SAFETY: a size query.
        let size = unsafe { c::mi_bitmap_size(bits, &raw mut cc) };
        assert_eq!(Bitmap::size(bits), (size, cc));
        let c = CMem::new(size);
        let rs: Box<Bitmap> = Box::new(Bitmap::<[Bchunk; CAP]>::new());
        // SAFETY: `c` holds `size` bytes, chunk-aligned.
        let csize = unsafe { c::mi_bitmap_init(c.p(), bits, false) };
        assert_eq!(rs.init(bits, false), csize);
        Self { rs, c, count }
    }

    fn max(&self) -> usize {
        self.count * BCHUNK_BITS
    }

    fn check(&self, what: &str) {
        let mut cw = vec![self.c.word(0)];
        let mut rw = vec![self.rs.chunk_count()];
        cw.extend(self.c.chunk(BCHUNK_SIZE));
        rw.extend(self.rs.chunkmap().load_fields());
        for k in 0..self.count {
            cw.extend(self.c.chunk((2 + k) * BCHUNK_SIZE));
            rw.extend(self.rs.chunks()[k].load_fields());
        }
        assert!(
            rw == cw,
            "bitmap words differ after {what}\nrs {rw:x?}\nc  {cw:x?}"
        );
    }

    fn step(&mut self, r: &mut Rng) -> String {
        let max = self.max();
        let b = self.c.p();
        let idx = gen_idx(r, max);
        let n = gen_len(r, idx, max);
        let op = r.below(15);
        let what = format!("op {op} idx {idx} n {n}");
        // SAFETY: every call passes the C bitmap and a range inside it.
        unsafe {
            match op {
                0 | 1 => {
                    let mut already = 0;
                    let cr = c::mi_bitmap_setN(b, idx, n, &raw mut already);
                    assert_eq!(self.rs.set_n(idx, n), (cr, already), "{what}");
                }
                2 | 3 => assert_eq!(
                    self.rs.clear_n(idx, n),
                    c::mi_bitmap_clearN(b, idx, n),
                    "{what}"
                ),
                4 => assert_eq!(self.rs.set(idx), c::mi_bitmap_set(b, idx), "{what}"),
                5 => assert_eq!(self.rs.clear(idx), c::mi_bitmap_clear(b, idx), "{what}"),
                6 => {
                    for set in [true, false] {
                        assert_eq!(
                            self.rs.is_xset_n(set, idx, n),
                            c::mi_bitmap_is_xsetN(set, b, idx, n),
                            "{what}"
                        );
                    }
                    assert_eq!(
                        self.rs.popcount_n(idx, n),
                        c::mi_bitmap_popcountN(b, idx, n),
                        "{what}"
                    );
                }
                7 => {
                    assert_eq!(self.rs.popcount(), c::mi_bitmap_popcount(b), "{what}");
                    assert_eq!(
                        self.rs.is_all_clear(),
                        c::mi_bitmap_is_all_clear(b),
                        "{what}"
                    );
                    let mut ci = 0;
                    let cf = c::mi_bitmap_bsr(b, &raw mut ci);
                    assert_eq!(self.rs.bsr(), some(cf, ci), "{what}");
                }
                8 => c::mi_bitmap_unsafe_setN(b, idx, n),
                9 | 10 => {
                    let tseq = r.tseq();
                    let salt = r.next();
                    let mut cc = Claim {
                        salt,
                        log: Vec::new(),
                    };
                    let mut ci = 0;
                    let cf = c::mi_bitmap_try_find_and_claim(
                        b,
                        tseq,
                        &raw mut ci,
                        c_claim,
                        (&raw mut cc).cast(),
                    );
                    let mut rc = Claim {
                        salt,
                        log: Vec::new(),
                    };
                    let rf = self.rs.try_find_and_claim(tseq, |i, keep| {
                        let (claimed, k) = rc.decide(i);
                        *keep = k;
                        claimed
                    });
                    assert_eq!(rf, some(cf, ci), "{what} tseq {tseq}");
                    assert_eq!(rc.log, cc.log, "{what} tseq {tseq}");
                }
                11 => {
                    if self.rs.is_set(idx) {
                        c::mi_bitmap_clear_once_set(subproc(), b, idx);
                        self.rs
                            .clear_once_set(idx, || panic!("waited on a set bit"));
                    }
                }
                12..=14 => {
                    let limit = if r.chance(70) {
                        usize::MAX
                    } else {
                        1 + r.below(40)
                    };
                    let rngslices = [0, 1, 2, 4, 8, 16, 33, BFIELD_BITS, 100][r.below(9)];
                    let mut cv = Visit {
                        limit,
                        log: Vec::new(),
                    };
                    let mut rv = Visit {
                        limit,
                        log: Vec::new(),
                    };
                    let arg = (&raw mut cv).cast();
                    let null = core::ptr::null_mut();
                    let (cr, rr) = match op {
                        12 => (
                            c::_mi_bitmap_forall_set(b, c_visit, null, arg),
                            self.rs.forall_set(|i, n| rv.visit(i, n)),
                        ),
                        13 => (
                            c::_mi_bitmap_forall_setc_ranges(b, c_visit, null, arg),
                            self.rs.forall_setc_ranges(|i, n| rv.visit(i, n)),
                        ),
                        _ => (
                            c::_mi_bitmap_forall_setc_rangesn(b, rngslices, c_visit, null, arg),
                            self.rs
                                .forall_setc_rangesn(rngslices, |i, n| rv.visit(i, n)),
                        ),
                    };
                    let what = format!("{what} limit {limit} rngslices {rngslices}");
                    assert_eq!(rr, cr, "{what}");
                    assert_eq!(rv.log, cv.log, "{what}");
                }
                _ => unreachable!(),
            }
            if op == 8 {
                self.rs.unsafe_set_n(idx, n);
            }
        }
        what
    }
}

#[test]
fn bitmap_matches_c() {
    for &count in &COUNTS {
        for seed in 0..SEEDS {
            let mut r = Rng(seed ^ (count as u64) << 32);
            let mut p = Pair::new(count);
            p.check("init");
            for i in 0..OPS {
                let what = p.step(&mut r);
                p.check(&format!("step {i} ({what}), count {count} seed {seed}"));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// mi_bbitmap_t
// ---------------------------------------------------------------------------

struct BPair {
    rs: Box<Bbitmap>,
    c: CMem,
    count: usize,
}

/// Byte offsets in `mi_bbitmap_t`: the chunkmap, the bin maps, the chunks.
const BB_CHUNKMAP: usize = BCHUNK_SIZE;
const BB_BINS: usize = 2 * BCHUNK_SIZE;
const BB_CHUNKS: usize = 7 * BCHUNK_SIZE;

impl BPair {
    fn new(count: usize) -> Self {
        let bits = count * BCHUNK_BITS;
        let mut cc = 0;
        // SAFETY: a size query.
        let size = unsafe { c::mi_bbitmap_size(bits, &raw mut cc) };
        assert_eq!(Bbitmap::size(bits), (size, cc));
        let c = CMem::new(size);
        let rs: Box<Bbitmap> = Box::new(Bbitmap::<[Bchunk; CAP]>::new());
        // SAFETY: `c` holds `size` bytes, chunk-aligned.
        let csize = unsafe { c::mi_bbitmap_init(subproc(), c.p(), bits, false) };
        assert_eq!(rs.init(bits, false), csize);
        Self { rs, c, count }
    }

    fn max(&self) -> usize {
        self.count * BCHUNK_BITS
    }

    fn check(&self, what: &str) {
        let mut cw = vec![self.c.word(0), self.c.word(size_of::<usize>())];
        let mut rw = vec![self.rs.chunk_count(), self.rs.chunk_max_accessed()];
        cw.extend(self.c.chunk(BB_CHUNKMAP));
        rw.extend(self.rs.chunkmap().load_fields());
        for (k, bin) in self.rs.chunkmap_bins().iter().enumerate() {
            cw.extend(self.c.chunk(BB_BINS + k * BCHUNK_SIZE));
            rw.extend(bin.load_fields());
        }
        for k in 0..self.count {
            cw.extend(self.c.chunk(BB_CHUNKS + k * BCHUNK_SIZE));
            rw.extend(self.rs.chunks()[k].load_fields());
        }
        assert!(
            rw == cw,
            "bbitmap words differ after {what}\nrs {rw:x?}\nc  {cw:x?}"
        );
    }

    fn step(&mut self, r: &mut Rng) -> String {
        let max = self.max();
        let b = self.c.p();
        let idx = gen_idx(r, max);
        let n = gen_len(r, idx, max);
        let op = r.below(12);
        let what = format!("op {op} idx {idx} n {n}");
        // SAFETY: every call passes the C bitmap and a range inside it.
        unsafe {
            match op {
                0..=2 => assert_eq!(
                    self.rs.set_n(idx, n),
                    c::mi_bbitmap_setN(b, idx, n),
                    "{what}"
                ),
                3 | 4 => {
                    let n = n.min(BCHUNK_BITS - idx % BCHUNK_BITS);
                    assert_eq!(
                        self.rs.try_clear_nc(idx, n),
                        c::mi_bbitmap_try_clearNC(b, idx, n),
                        "{what} -> {n}"
                    );
                }
                5 => {
                    for set in [true, false] {
                        assert_eq!(
                            self.rs.is_xset_n(set, idx, n),
                            c::mi_bbitmap_is_xsetN(set, b, idx, n),
                            "{what}"
                        );
                    }
                }
                6..=9 => {
                    let tseq = r.tseq();
                    let n = match r.below(6) {
                        0 | 1 => 1,
                        2 => 8,
                        3 => 1 + r.below(BFIELD_BITS),
                        4 => 1 + r.below(BCHUNK_BITS),
                        _ => 1 + r.below(max),
                    };
                    let mut ci = 0;
                    let pi = &raw mut ci;
                    let cf = match n {
                        1 => c::mi_bbitmap_try_find_and_clear(b, tseq, pi),
                        8 => c::mi_bbitmap_try_find_and_clear8(b, tseq, pi),
                        n if n <= BFIELD_BITS => c::mi_bbitmap_try_find_and_clearNX(b, tseq, n, pi),
                        n if n <= BCHUNK_BITS => c::mi_bbitmap_try_find_and_clearNC(b, tseq, n, pi),
                        n => c::mi_bbitmap_try_find_and_clearN_(b, tseq, n, pi),
                    };
                    assert_eq!(
                        self.rs.try_find_and_clear_n(tseq, n),
                        some(cf, ci),
                        "{what} find {n} tseq {tseq}"
                    );
                }
                10 => {
                    c::mi_bbitmap_unsafe_setN(b, idx, n);
                    self.rs.unsafe_set_n(idx, n);
                }
                11 => {
                    let mut ci = 0;
                    let cf = c::mi_bbitmap_bsr_inv(b, &raw mut ci);
                    assert_eq!(self.rs.bsr_inv(), some(cf, ci), "{what}");
                    let bins = self.c.ptr.add(BB_BINS).cast::<c_void>();
                    for k in 0..self.count {
                        let cb = c::mi_bbitmap_debug_get_bin(bins, k);
                        assert_eq!(self.rs.debug_get_bin(k) as i32, cb, "{what} chunk {k}");
                    }
                }
                _ => unreachable!(),
            }
        }
        what
    }
}

#[test]
fn bbitmap_matches_c() {
    for &count in &COUNTS {
        for seed in 0..SEEDS {
            let mut r = Rng(seed ^ (count as u64) << 32 ^ 0xbb);
            let mut p = BPair::new(count);
            // An arena starts with all its slices free.
            if seed % 2 == 0 {
                // SAFETY: the whole C bitmap.
                unsafe { c::mi_bbitmap_unsafe_setN(p.c.p(), 0, p.max()) };
                p.rs.unsafe_set_n(0, p.max());
            }
            p.check("init");
            for i in 0..OPS {
                let what = p.step(&mut r);
                p.check(&format!("step {i} ({what}), count {count} seed {seed}"));
            }
        }
    }
}
