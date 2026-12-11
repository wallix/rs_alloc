//! Loom models of the arena bitmap (`src/bitmap.rs`, compiled here over
//! loom's atomics): concurrent claims never overlap, and a claim across
//! fields that loses a race rolls back every bit it took.
//!
//! Run: RUSTFLAGS="--cfg loom" cargo test -p rs_alloc --test loom_bitmap --release

#![cfg(loom)]

mod loom_sync {
    pub use loom::sync::atomic::{AtomicUsize, Ordering};
}

#[allow(dead_code)]
#[path = "../src/bitmap.rs"]
mod bitmap;

use bitmap::{BitmapIndex, FIELD_BITS, Field};
use loom::sync::Arc;
use loom::thread;
use loom_sync::Ordering;

fn fields<const N: usize>(init: [usize; N]) -> Arc<[Field; N]> {
    Arc::new(init.map(Field::new))
}

fn bits_of(idx: BitmapIndex, count: usize) -> u128 {
    ((1u128 << count) - 1) << idx.bit()
}

fn snapshot(b: &[Field]) -> u128 {
    b.iter().enumerate().fold(0, |acc, (i, f)| {
        acc | (u128::from(f.load(Ordering::Acquire) as u64) << (i * FIELD_BITS))
    })
}

/// Two claims inside one field: both succeed, on disjoint bits.
#[test]
fn single_field_claims_are_disjoint() {
    loom::model(|| {
        let b = fields([0usize]);
        let claim = |b: Arc<[Field; 1]>, count| {
            thread::spawn(move || {
                bitmap::bitmap_try_find_from_claim(&b[..], 0, count).map(|i| bits_of(i, count))
            })
        };
        let (t1, t2) = (claim(b.clone(), 3), claim(b.clone(), 5));
        let m1 = t1.join().unwrap().expect("room for both");
        let m2 = t2.join().unwrap().expect("room for both");
        assert_eq!(m1 & m2, 0, "overlapping claims");
        assert_eq!(snapshot(&b[..]), m1 | m2);
    });
}

/// A claim across two fields races a claim inside the second: whatever
/// each gets is disjoint, and a claim that failed left no bit behind.
#[test]
fn an_across_claim_rolls_back_what_it_loses() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        // Field 0 is full but for its last 2 bits; field 1 is empty but for
        // its last 60: the only run of 4 crosses the fields.
        let b = fields([usize::MAX >> 2, !0usize << 4]);
        let across = {
            let b = b.clone();
            thread::spawn(move || {
                bitmap::bitmap_try_find_from_claim_across(&b[..], 0, 4).map(|i| bits_of(i, 4))
            })
        };
        let inside = {
            let b = b.clone();
            thread::spawn(move || {
                bitmap::bitmap_try_find_from_claim(&b[..], 1, 1).map(|i| bits_of(i, 1))
            })
        };
        let m1 = across.join().unwrap().unwrap_or(0);
        let m2 = inside.join().unwrap().unwrap_or(0);
        assert_ne!(m2, 0, "a single free bit was not found");
        assert_eq!(m1 & m2, 0, "overlapping claims");
        let initial = u128::from((usize::MAX >> 2) as u64)
            | (u128::from((!0usize << 4) as u64) << FIELD_BITS);
        assert_eq!(
            snapshot(&b[..]),
            initial | m1 | m2,
            "a lost claim kept bits"
        );
    });
}

/// An unclaim across fields makes the whole run claimable again, once.
#[test]
fn an_across_unclaim_frees_the_run_once() {
    loom::model(|| {
        let b = fields([usize::MAX, usize::MAX]);
        let idx = BitmapIndex::from_bit(FIELD_BITS - 2);
        let free = {
            let b = b.clone();
            thread::spawn(move || bitmap::bitmap_unclaim_across(&b[..], 4, idx))
        };
        let claim = {
            let b = b.clone();
            thread::spawn(move || bitmap::bitmap_try_find_from_claim_across(&b[..], 0, 4))
        };
        assert!(free.join().unwrap(), "the run was claimed in full");
        let got = claim.join().unwrap();
        let expect = if got.is_some() {
            u128::MAX
        } else {
            !bits_of(idx, 4)
        };
        assert_eq!(snapshot(&b[..]), expect);
    });
}

/// The arena's claim against its purge pass (`Arena::try_alloc_at`,
/// `Arena::try_purge`): a tenant claims a run in `blocks_inuse` and
/// unschedules it, while the pass claims the longest free prefix of the
/// scheduled run, purges the blocks still scheduled and gives the run back.
/// The two never hold a block at once, and a block the tenant holds is not
/// purged.
#[test]
fn a_purge_never_holds_a_claimed_block() {
    use loom::sync::atomic::AtomicUsize;
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        // Blocks 0..3 are free and scheduled for a purge; block 3 is used.
        let inuse = fields([!0usize << 3]);
        let purge = fields([0b111usize]);
        let owners: Arc<[AtomicUsize; 3]> = Arc::new(core::array::from_fn(|_| AtomicUsize::new(0)));
        let hold = |owners: &[AtomicUsize; 3], first: usize, count: usize, who: usize| {
            for o in &owners[first..first + count] {
                assert_eq!(o.swap(who, Ordering::AcqRel), 0, "a block held twice");
            }
            for o in &owners[first..first + count] {
                assert_eq!(o.swap(0, Ordering::AcqRel), who);
            }
        };
        let tenant = {
            let (inuse, purge, owners) = (inuse.clone(), purge.clone(), owners.clone());
            thread::spawn(move || {
                let i = bitmap::bitmap_try_find_from_claim_across(&inuse[..], 0, 2)?;
                bitmap::bitmap_unclaim_across(&purge[..], 2, i);
                hold(&owners, i.bit(), 2, 1);
                Some(i)
            })
        };
        let pass = {
            let (inuse, purge, owners) = (inuse.clone(), purge.clone(), owners.clone());
            thread::spawn(move || {
                let at = BitmapIndex::from_bit(0);
                let mut bitlen = 3;
                while bitlen > 0 && !bitmap::bitmap_try_claim(&inuse[..], bitlen, at) {
                    bitlen -= 1;
                }
                if bitlen == 0 {
                    return 0;
                }
                let scheduled = purge[0].load(Ordering::Acquire);
                for bit in (0..bitlen).filter(|b| scheduled & (1 << b) != 0) {
                    hold(&owners, bit, 1, 2);
                    bitmap::bitmap_unclaim(&purge[..], 1, BitmapIndex::from_bit(bit));
                }
                assert!(bitmap::bitmap_unclaim(&inuse[..], bitlen, at));
                bitlen
            })
        };
        let got = tenant.join().unwrap();
        pass.join().unwrap();
        if let Some(i) = got {
            // The tenant's run is still claimed and no longer scheduled.
            assert!(bitmap::bitmap_is_claimed(&inuse[..], 2, i));
            assert!(!bitmap::bitmap_is_any_claimed(&purge[..], 2, i));
        }
    });
}
