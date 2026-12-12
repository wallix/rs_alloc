//! Differential of the v3 allocation entry points (`rs_alloc`'s `mimalloc`,
//! phase 4) against upstream v3.7.2: one seeded sequence of allocations,
//! reallocations and frees runs on both, single-threaded, and every result
//! must agree: failure, usable size (the size class), alignment, zeroing,
//! and the bytes a reallocation keeps.
//!
//! Not under `secure`: upstream pads blocks there, rs_alloc not before
//! phase 6.
//!
//! Run: cargo test -p rs_alloc-oracle --test core_alloc
#![cfg(all(target_os = "linux", not(feature = "secure")))]

use core::ffi::c_void;
use core::ptr;

use rs_alloc::tooling::mimalloc as rs;
use rs_alloc::tooling::page::{LARGE_MAX_OBJ_SIZE, SMALL_SIZE_MAX, natural_alignment_of_size};
use rs_alloc_oracle::v3 as c;

/// Operations per seed.
const OPS: usize = 20_000;

/// Seeds.
const SEEDS: u64 = 8;

/// Live blocks at most.
const LIVE: usize = 600;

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

    /// A size: mostly small, some medium and large, a few huge.
    fn size(&mut self) -> usize {
        match self.below(100) {
            0..=69 => self.below(SMALL_SIZE_MAX + 1),
            70..=89 => self.below(16 * 1024),
            90..=98 => self.below(LARGE_MAX_OBJ_SIZE + 1),
            _ => self.below(4 << 20),
        }
    }

    fn align(&mut self) -> usize {
        1 << self.below(19)
    }
}

/// A live block on both sides, with the byte it is filled with.
struct Live {
    r: *mut u8,
    c: *mut c_void,
    size: usize,
    fill: u8,
}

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

/// Compare a fresh pair of allocations of `size` bytes.
fn check_fresh(r: *mut u8, cp: *mut c_void, size: usize, align: usize, zero: bool, what: &str) {
    assert_eq!(r.is_null(), cp.is_null(), "{what}: null");
    if r.is_null() {
        return;
    }
    // SAFETY: live blocks of each allocator.
    let (ur, uc) = unsafe { (rs::usable_size(r), c::mi_usable_size(cp)) };
    assert!(ur >= size && uc >= size, "{what}: usable {ur} {uc}");
    if align <= 1 {
        assert_eq!(ur, uc, "{what}: usable size");
        let nat = natural_alignment_of_size(ur).max(1);
        if ur <= LARGE_MAX_OBJ_SIZE {
            assert_eq!(r.addr() % nat, 0, "{what}: natural alignment");
            assert_eq!(cp.addr() % nat, 0, "{what}: C natural alignment");
        }
    } else {
        assert_eq!(r.addr() % align, 0, "{what}: alignment");
        assert_eq!(cp.addr() % align, 0, "{what}: C alignment");
    }
    if zero {
        assert!(all(r, size, 0), "{what}: zero");
        assert!(all(cp.cast(), size, 0), "{what}: C zero");
    }
}

fn run(seed: u64) {
    let mut rng = Rng(seed);
    let mut live: Vec<Live> = Vec::new();
    for op in 0..OPS {
        let what = format!("seed {seed} op {op}");
        let k = rng.below(100);
        if (k < 40 || live.len() >= LIVE) && !live.is_empty() {
            let l = live.swap_remove(rng.below(live.len()));
            assert!(all(l.r, l.size, l.fill), "{what}: kept bytes");
            // SAFETY: live blocks, freed once.
            unsafe {
                rs::free(l.r);
                c::mi_free(l.c);
            }
            continue;
        }
        let size = rng.size();
        let (r, cp, align, zero) = match k {
            40..=69 => (rs::malloc(size), unsafe { c::mi_malloc(size) }, 0, false),
            70..=79 => (rs::zalloc(size), unsafe { c::mi_zalloc(size) }, 0, true),
            80..=89 => {
                let align = rng.align();
                let r = rs::malloc_aligned(size, align);
                // SAFETY: an FFI call with plain values.
                (
                    r,
                    unsafe { c::mi_malloc_aligned(size, align) },
                    align,
                    false,
                )
            }
            _ if !live.is_empty() => {
                let i = rng.below(live.len());
                let l = &mut live[i];
                // SAFETY: live blocks; each side reallocates its own.
                let (r, cp) = unsafe { (rs::realloc(l.r, size), c::mi_realloc(l.c, size)) };
                assert_eq!(r.is_null(), cp.is_null(), "{what}: realloc null");
                if r.is_null() {
                    continue;
                }
                let keep = l.size.min(size);
                assert!(all(r, keep, l.fill), "{what}: realloc kept");
                assert!(all(cp.cast(), keep, l.fill), "{what}: C realloc kept");
                // SAFETY: live blocks.
                let (ur, uc) = unsafe { (rs::usable_size(r), c::mi_usable_size(cp)) };
                assert!(ur >= size && uc >= size, "{what}: realloc usable");
                let v = (op & 0xff) as u8;
                fill(r, size, v);
                fill(cp.cast(), size, v);
                *l = Live {
                    r,
                    c: cp,
                    size,
                    fill: v,
                };
                continue;
            }
            _ => continue,
        };
        check_fresh(r, cp, size, align, zero, &what);
        if r.is_null() {
            continue;
        }
        let v = (op & 0xff) as u8;
        fill(r, size, v);
        fill(cp.cast(), size, v);
        live.push(Live {
            r,
            c: cp,
            size,
            fill: v,
        });
    }
    for l in live {
        // SAFETY: live blocks, freed once.
        unsafe {
            rs::free(l.r);
            c::mi_free(l.c);
        }
    }
}

#[test]
fn seeded_sequences_agree() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

/// Every size up to the large objects, and a sample past them, gets the
/// same usable size (`mi_good_size` and a fresh allocation).
#[test]
fn size_classes_agree() {
    for size in (0..=LARGE_MAX_OBJ_SIZE + 4096)
        .step_by(7)
        .chain([1 << 20, (8 << 20) + 3])
    {
        // SAFETY: an FFI call with a plain value.
        assert_eq!(
            rs::good_size(size),
            unsafe { c::mi_good_size(size) },
            "{size}"
        );
    }
    for size in (0..=70_000).step_by(97) {
        let r = rs::malloc(size);
        // SAFETY: as above.
        let cp = unsafe { c::mi_malloc(size) };
        check_fresh(r, cp, size, 0, false, &format!("size {size}"));
        // SAFETY: live blocks, freed once.
        unsafe {
            rs::free(r);
            c::mi_free(cp);
        }
    }
}

/// Requests that must fail fail on both: too large, a bad alignment.
#[test]
fn failures_agree() {
    for size in [usize::MAX, usize::MAX / 2 + 1, isize::MAX as usize + 1] {
        // SAFETY: an FFI call with a plain value.
        assert!(rs::malloc(size).is_null() && unsafe { c::mi_malloc(size) }.is_null());
        // SAFETY: as above.
        assert!(rs::zalloc(size).is_null() && unsafe { c::mi_zalloc(size) }.is_null());
        // SAFETY: as above.
        assert!(
            rs::malloc_aligned(size, 64).is_null()
                && unsafe { c::mi_malloc_aligned(size, 64) }.is_null()
        );
    }
    for align in [0, 3, 24, 1000] {
        // SAFETY: as above.
        let cp = unsafe { c::mi_malloc_aligned(64, align) };
        assert_eq!(
            rs::malloc_aligned(64, align).is_null(),
            cp.is_null(),
            "{align}"
        );
    }
    // SAFETY: null pointers.
    unsafe {
        assert_eq!(
            rs::usable_size(ptr::null_mut()),
            c::mi_usable_size(ptr::null())
        );
        rs::free(ptr::null_mut());
        c::mi_free(ptr::null_mut());
    }
    // realloc(NULL, n) allocates; realloc(p, 0) returns a block.
    // SAFETY: null, then live blocks.
    unsafe {
        let r = rs::realloc(ptr::null_mut(), 0);
        let cp = c::mi_realloc(ptr::null_mut(), 0);
        assert!(!r.is_null() && !cp.is_null());
        let r2 = rs::realloc(r, 0);
        let c2 = c::mi_realloc(cp, 0);
        assert_eq!(rs::usable_size(r2), c::mi_usable_size(c2));
        rs::free(r2);
        c::mi_free(c2);
    }
}

/// Huge blocks shrunk by reallocation: in place down to half their usable
/// size (the tail reset), moved below; the usable sizes agree.
#[test]
fn huge_reallocations_agree() {
    let size = 3 << 20;
    // SAFETY: plain FFI calls, then live blocks, each freed once.
    unsafe {
        let (mut r, mut cp) = (rs::malloc(size), c::mi_malloc(size));
        let usable = rs::usable_size(r);
        assert_eq!(usable, c::mi_usable_size(cp));
        for newsize in [usable - usable / 8, usable / 2 + 1, usable / 2 - 1] {
            let (r2, c2) = (rs::realloc(r, newsize), c::mi_realloc(cp, newsize));
            assert_eq!(r2 == r, c2 == cp, "{newsize}: in place");
            assert_eq!(
                rs::usable_size(r2),
                c::mi_usable_size(c2),
                "{newsize}: usable size"
            );
            rs::free(r2);
            c::mi_free(c2);
            let (r3, c3) = (rs::malloc(size), c::mi_malloc(size));
            assert_eq!(rs::usable_size(r3), usable);
            (r, cp) = (r3, c3);
        }
        rs::free(r);
        c::mi_free(cp);
    }
}

/// Aligned allocations of each alignment, sizes around it: aligned and
/// large enough on both; the same usable size where no pointer is moved.
#[test]
fn aligned_allocations_agree() {
    for shift in 0..23 {
        let align = 1usize << shift;
        for size in [
            0,
            1,
            align / 2,
            align.saturating_sub(1),
            align,
            align + 1,
            3 * align,
        ] {
            let r = rs::malloc_aligned(size, align);
            // SAFETY: an FFI call with plain values.
            let cp = unsafe { c::mi_malloc_aligned(size, align) };
            check_fresh(
                r,
                cp,
                size,
                align,
                false,
                &format!("align {align} size {size}"),
            );
            // SAFETY: as above.
            let (rz, cz) = (rs::zalloc_aligned(size, align), unsafe {
                c::mi_zalloc_aligned(size, align)
            });
            check_fresh(
                rz,
                cz,
                size,
                align,
                true,
                &format!("zalloc align {align} size {size}"),
            );
            // SAFETY: live blocks, freed once.
            unsafe {
                rs::free(r);
                c::mi_free(cp);
                rs::free(rz);
                c::mi_free(cz);
            }
        }
    }
}
