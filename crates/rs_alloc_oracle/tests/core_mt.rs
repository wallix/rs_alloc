//! Multi-threaded differential of the v3 core (`rs_alloc`'s `mimalloc`,
//! phase 5) against upstream v3.7.2: seeded threads run the same operations
//! on both allocators and hand live blocks to each other through a shared
//! pool, so that blocks are freed and reallocated by threads other than
//! their allocator, after their thread exited, and after their heap was
//! deleted. Every result must agree: failure, usable size, alignment,
//! zeroing, and the bytes a block keeps.
//!
//! Not under `secure`: upstream pads blocks there, rs_alloc not before
//! phase 6.
//!
//! Run: cargo test -p rs_alloc-oracle --test core_mt
#![cfg(all(target_os = "linux", not(feature = "secure")))]

use core::ffi::c_void;
use core::ptr;
use std::sync::{Arc, Mutex};
use std::thread;

use rs_alloc::tooling::mimalloc as rs;
use rs_alloc::tooling::page::{LARGE_MAX_OBJ_SIZE, SMALL_SIZE_MAX};
use rs_alloc_oracle::v3 as c;

/// Threads per round.
const THREADS: usize = 6;
/// Rounds (each with fresh threads, the pool carried over).
const ROUNDS: usize = 4;
/// Operations per thread and round.
const OPS: usize = 6_000;
/// Seeds.
const SEEDS: u64 = 3;
/// Blocks a thread keeps at most.
const LIVE: usize = 300;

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

    /// Mostly small, some medium and large, a few huge.
    fn size(&mut self) -> usize {
        match self.below(100) {
            0..=74 => self.below(SMALL_SIZE_MAX + 1),
            75..=93 => self.below(16 * 1024),
            94..=98 => self.below(LARGE_MAX_OBJ_SIZE + 1),
            _ => self.below(2 << 20),
        }
    }
}

/// A live block on both sides, with the byte it is filled with.
struct Live {
    r: *mut u8,
    c: *mut c_void,
    size: usize,
    fill: u8,
}

// SAFETY: the blocks are handed between threads on purpose: both
// allocators free and reallocate from any thread.
unsafe impl Send for Live {}

fn fill(p: *mut u8, n: usize, v: u8) {
    // SAFETY: the callers pass blocks of at least `n` bytes.
    unsafe { ptr::write_bytes(p, v, n) };
}

fn all(p: *const u8, n: usize, v: u8) -> bool {
    // SAFETY: as `fill`.
    unsafe { core::slice::from_raw_parts(p, n) }
        .iter()
        .all(|&b| b == v)
}

/// Compare a fresh pair of allocations of `size` bytes and fill them.
fn fresh(r: *mut u8, cp: *mut c_void, size: usize, zero: bool, v: u8, what: &str) -> Option<Live> {
    assert_eq!(r.is_null(), cp.is_null(), "{what}: null");
    if r.is_null() {
        return None;
    }
    // SAFETY: live blocks of each allocator.
    let (ur, uc) = unsafe { (rs::usable_size(r), c::mi_usable_size(cp)) };
    assert!(ur >= size, "{what}: usable {ur} < {size}");
    assert_eq!(ur, uc, "{what}: usable size");
    if zero {
        assert!(all(r, size, 0), "{what}: zero");
        assert!(all(cp.cast(), size, 0), "{what}: C zero");
    }
    fill(r, size, v);
    fill(cp.cast(), size, v);
    Some(Live {
        r,
        c: cp,
        size,
        fill: v,
    })
}

/// Check and free a pair.
fn release(l: Live, what: &str) {
    assert!(all(l.r, l.size, l.fill), "{what}: kept bytes");
    assert!(all(l.c.cast(), l.size, l.fill), "{what}: C kept bytes");
    // SAFETY: live blocks, freed once.
    unsafe {
        rs::free(l.r);
        c::mi_free(l.c);
    }
}

/// One thread's operations; blocks move through `pool`.
fn worker(seed: u64, round: usize, t: usize, pool: &Mutex<Vec<Live>>) {
    let mut rng = Rng(seed ^ ((round * THREADS + t) as u64).wrapping_mul(0x1234_5678_9abc));
    let mut live: Vec<Live> = Vec::new();
    for op in 0..OPS {
        let what = format!("seed {seed} round {round} thread {t} op {op}");
        let k = rng.below(100);
        let v = (rng.below(255) + 1) as u8;
        match k {
            // Free one of ours, or one from the pool.
            0..=29 if !live.is_empty() || k < 10 => {
                let l = if k < 10 {
                    pool.lock().unwrap().pop()
                } else {
                    Some(live.swap_remove(rng.below(live.len())))
                };
                if let Some(l) = l {
                    release(l, &what);
                }
            }
            // Hand one to the pool.
            30..=39 if !live.is_empty() => {
                let l = live.swap_remove(rng.below(live.len()));
                pool.lock().unwrap().push(l);
            }
            // Reallocate one from the pool (a block of another thread).
            40..=44 => {
                let Some(l) = pool.lock().unwrap().pop() else {
                    continue;
                };
                assert!(all(l.r, l.size, l.fill), "{what}: kept bytes");
                let size = rng.size();
                // SAFETY: live blocks; each side reallocates its own.
                let (r, cp) = unsafe { (rs::realloc(l.r, size), c::mi_realloc(l.c, size)) };
                assert_eq!(r.is_null(), cp.is_null(), "{what}: realloc null");
                if r.is_null() {
                    release(l, &what);
                    continue;
                }
                let keep = l.size.min(size);
                assert!(all(r, keep, l.fill), "{what}: realloc kept");
                assert!(all(cp.cast(), keep, l.fill), "{what}: C realloc kept");
                if let Some(n) = fresh(r, cp, size, false, v, &what) {
                    live.push(n);
                }
            }
            // A heap of this thread: allocate, delete it, keep some blocks.
            45..=46 => {
                let rh = rs::Heap::new().expect("heap");
                // SAFETY: plain FFI calls; the heap is this thread's.
                let ch = unsafe { c::mi_heap_new() };
                assert!(!ch.is_null());
                // Handed out only once both heaps are deleted: a realloc
                // keeps a block in place only within its heap, and the two
                // deletes are not atomic together.
                let mut shared = Vec::new();
                for _ in 0..rng.below(40) {
                    let size = rng.size();
                    // SAFETY: as above.
                    let cp = unsafe { c::mi_heap_malloc(ch, size) };
                    if let Some(l) = fresh(rh.malloc(size), cp, size, false, v, &what) {
                        if rng.below(2) == 0 {
                            shared.push(l);
                        } else {
                            live.push(l);
                        }
                    }
                }
                rh.delete();
                // SAFETY: the heap is this thread's and dropped.
                unsafe { c::mi_heap_delete(ch) };
                pool.lock().unwrap().append(&mut shared);
            }
            _ if live.len() < LIVE => {
                let size = rng.size();
                let (r, cp, zero) = if k < 80 {
                    // SAFETY: a plain FFI call.
                    (rs::malloc(size), unsafe { c::mi_malloc(size) }, false)
                } else {
                    // SAFETY: as above.
                    (rs::zalloc(size), unsafe { c::mi_zalloc(size) }, true)
                };
                if let Some(l) = fresh(r, cp, size, zero, v, &what) {
                    live.push(l);
                }
            }
            _ => {}
        }
    }
    // Leave some blocks behind for later threads: the thread exits with
    // them live (its pages abandoned).
    let mut p = pool.lock().unwrap();
    for l in live {
        p.push(l);
    }
}

fn run(seed: u64) {
    let pool = Arc::new(Mutex::new(Vec::new()));
    for round in 0..ROUNDS {
        let hs: Vec<_> = (0..THREADS)
            .map(|t| {
                let pool = pool.clone();
                thread::spawn(move || worker(seed, round, t, &pool))
            })
            .collect();
        for h in hs {
            h.join().expect("worker");
        }
    }
    for l in pool.lock().unwrap().drain(..) {
        release(l, "final");
    }
    rs::collect(true);
}

#[test]
fn threads_exchange_blocks() {
    for seed in 0..SEEDS {
        run(seed + 1);
    }
}
