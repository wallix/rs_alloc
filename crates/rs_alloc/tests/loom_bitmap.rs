//! Loom models of the v3 chunked bitmap (`src/bitmap.rs`, compiled here
//! over loom's atomics): concurrent claims in one chunk never overlap, a
//! claim across two fields that loses a race sets back what it took, and a
//! chunk with a bit set never ends with its chunkmap bit clear.
//!
//! Run: RUSTFLAGS="--cfg loom" cargo test -p rs_alloc --test loom_bitmap --release

#![cfg(loom)]

mod loom_sync {
    pub use loom::sync::atomic::{AtomicUsize, Ordering, fence};
}

#[allow(dead_code)]
#[path = "../src/bitmap.rs"]
mod bitmap;

use bitmap::{BCHUNK_FIELDS, BFIELD_BITS, Bchunk, Bitmap};
use loom::sync::Arc;
use loom::thread;

/// A chunk with `init` in its first fields.
fn chunk(init: &[usize]) -> Arc<Bchunk> {
    let c = Bchunk::new();
    for (i, &w) in init.iter().enumerate() {
        c.set_n(i * BFIELD_BITS, BFIELD_BITS);
        c.clear_n(i * BFIELD_BITS, BFIELD_BITS);
        for b in 0..BFIELD_BITS {
            if w >> b & 1 == 1 {
                c.set(i * BFIELD_BITS + b);
            }
        }
    }
    Arc::new(c)
}

/// The bits `count` from `idx` as a mask over the first two fields.
fn bits_of(idx: usize, count: usize) -> u128 {
    ((1u128 << count) - 1) << idx
}

fn snapshot(c: &Bchunk) -> u128 {
    let f = c.load_fields();
    assert!(f[2..BCHUNK_FIELDS].iter().all(|&w| w == 0));
    u128::from(f[0] as u64) | u128::from(f[1] as u64) << BFIELD_BITS
}

/// Two single-bit claims on a chunk with two bits set: both succeed, on
/// different bits, and leave the chunk empty.
#[test]
fn single_bit_claims_are_disjoint() {
    loom::model(|| {
        let c = chunk(&[0b1001]);
        let claim = |c: Arc<Bchunk>| thread::spawn(move || c.try_find_and_clear());
        let (t1, t2) = (claim(c.clone()), claim(c.clone()));
        let a = t1.join().unwrap().expect("a bit for each");
        let b = t2.join().unwrap().expect("a bit for each");
        assert_ne!(a, b, "the same bit claimed twice");
        assert_eq!(snapshot(&c), 0);
    });
}

/// A run of 4 across the first field boundary races a claim of one bit
/// inside it: the claims are disjoint, and the loser leaves no bit cleared.
#[test]
fn an_across_claim_sets_back_what_it_loses() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        // Field 0's top 2 bits and field 1's low 2: the only run of 4.
        let c = chunk(&[0b11 << (BFIELD_BITS - 2), 0b11]);
        let initial = snapshot(&c);
        let across = {
            let c = c.clone();
            thread::spawn(move || {
                let mut did = false;
                c.try_find_and_clear_nx(4, &mut did).map(|i| bits_of(i, 4))
            })
        };
        let inside = {
            let c = c.clone();
            thread::spawn(move || {
                let mut did = false;
                c.try_clear_n(BFIELD_BITS, 1, &mut did)
                    .0
                    .then(|| bits_of(BFIELD_BITS, 1))
            })
        };
        let m1 = across.join().unwrap().unwrap_or(0);
        let m2 = inside.join().unwrap().unwrap_or(0);
        assert_eq!(m1 & m2, 0, "overlapping claims");
        assert_eq!(
            snapshot(&c),
            initial & !(m1 | m2),
            "a lost claim left bits cleared"
        );
        assert!(m1 != 0 || m2 != 0, "neither claim succeeded");
    });
}

/// A clear that empties the chunk races a set of another bit: the
/// chunkmap ends marked, so a search still finds the set bit.
#[test]
fn a_set_racing_an_emptying_clear_keeps_the_chunkmap_bit() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        let s = Arc::new(Bitmap::<[Bchunk; 1]>::new());
        let b: &Bitmap = &*s;
        b.init(bitmap::BCHUNK_BITS, true);
        b.set(5);
        let clearer = {
            let s = s.clone();
            thread::spawn(move || (&*s as &Bitmap).clear(5))
        };
        let setter = {
            let s = s.clone();
            thread::spawn(move || (&*s as &Bitmap).set(9))
        };
        assert!(clearer.join().unwrap());
        assert!(setter.join().unwrap());
        assert_eq!(b.chunkmap().load_fields()[0] & 1, 1, "chunkmap bit lost");
        assert_eq!(b.try_find_and_claim(0, |_, _| true), Some(9));
    });
}

/// Two claims through the bitmap, one accepting and one declining and
/// keeping its bit: each bit is taken at most once and the declined one is
/// back.
#[test]
fn claims_through_the_bitmap_are_disjoint() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        let s = Arc::new(Bitmap::<[Bchunk; 1]>::new());
        let b: &Bitmap = &*s;
        b.init(bitmap::BCHUNK_BITS, true);
        b.set(3);
        b.set(BFIELD_BITS + 1);
        let take = {
            let s = s.clone();
            thread::spawn(move || (&*s as &Bitmap).try_find_and_claim(0, |_, _| true))
        };
        let decline = {
            let s = s.clone();
            thread::spawn(move || {
                let mut seen = None;
                let r = (&*s as &Bitmap).try_find_and_claim(1, |i, _| {
                    seen = Some(i);
                    false
                });
                assert_eq!(r, None);
                seen
            })
        };
        let taken = take.join().unwrap();
        decline.join().unwrap();
        // Two bits, one taken at most: the other is still set (a claim may
        // miss a bit another thread holds for a moment).
        assert_eq!(b.popcount() + usize::from(taken.is_some()), 2);
        if let Some(t) = taken {
            assert!(b.is_clear(t));
        }
    });
}
