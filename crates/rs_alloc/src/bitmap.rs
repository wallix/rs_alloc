//! Concurrent bitmap that sets and resets sequences of bits atomically
//! (upstream `bitmap.c`): a slice of fields, each a machine word.
//!
//! The plain functions take a sequence that lies in one field (at most
//! [`FIELD_BITS`] bits). The `_across` functions take one that may cross into
//! the following fields; the arenas allocate with those.
//!
//! Every function is safe and total: an index outside the bitmap, a zero
//! count, or a count that does not fit reads as "not claimed" and changes
//! nothing.
//!
//! Orderings are upstream's. A scan loads `Relaxed`: it only steers the
//! search, and every claim is decided by an `AcqRel` compare-exchange or
//! fetch on the field itself. Whoever sets a bit owns what it stands for, so
//! the release half of the RMW publishes whatever the previous owner wrote
//! there, and the acquire half receives it.

#![forbid(unsafe_code)]

#[cfg(not(loom))]
use core::sync::atomic::{AtomicUsize, Ordering};

#[cfg(loom)]
use crate::loom_sync::{AtomicUsize, Ordering};

/// One field of a bitmap (`mi_bitmap_field_t`).
pub type Field = AtomicUsize;

/// Bits in a field (`MI_BITMAP_FIELD_BITS`).
pub const FIELD_BITS: usize = usize::BITS as usize;

/// A field with every bit set (`MI_BITMAP_FIELD_FULL`).
const FIELD_FULL: usize = usize::MAX;

/// The position of a bit in a bitmap (`mi_bitmap_index_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitmapIndex(usize);

impl BitmapIndex {
    /// `mi_bitmap_index_create`: bit `bitidx` of field `idx`.
    #[inline]
    pub const fn create(idx: usize, bitidx: usize) -> Self {
        Self(idx.wrapping_mul(FIELD_BITS).wrapping_add(bitidx))
    }

    /// `mi_bitmap_index_create_from_bit`.
    #[inline]
    pub const fn from_bit(full_bitidx: usize) -> Self {
        Self(full_bitidx)
    }

    /// `mi_bitmap_index_field`: the field that holds the bit.
    #[inline]
    pub const fn field(self) -> usize {
        self.0 / FIELD_BITS
    }

    /// `mi_bitmap_index_bit_in_field`.
    #[inline]
    pub const fn bit_in_field(self) -> usize {
        self.0 % FIELD_BITS
    }

    /// `mi_bitmap_index_bit`: the bit's index in the whole bitmap.
    #[inline]
    pub const fn bit(self) -> usize {
        self.0
    }
}

/// `mi_bitmap_mask_`: `count` bits from `bitidx`. Zero when the run does not
/// fit the field.
#[inline]
const fn bitmap_mask(count: usize, bitidx: usize) -> usize {
    if count == 0 || bitidx >= FIELD_BITS || count > FIELD_BITS - bitidx {
        return 0;
    }
    if count == FIELD_BITS {
        return FIELD_FULL;
    }
    ((1usize << count) - 1) << bitidx
}

/// `arena_rollback_count`.
#[inline]
fn count_rollback() {
    #[cfg(not(loom))]
    crate::stats::main().arena_rollback_count.increase(1);
}

/// `_mi_bitmap_try_find_claim_field`: claim `count` zero bits inside field
/// `idx`.
pub fn bitmap_try_find_claim_field(
    bitmap: &[Field],
    idx: usize,
    count: usize,
) -> Option<BitmapIndex> {
    let field = bitmap.get(idx)?;
    if count == 0 || count > FIELD_BITS {
        return None;
    }
    let mut map = field.load(Ordering::Relaxed);
    if map == FIELD_FULL {
        return None;
    }
    let run = bitmap_mask(count, 0);
    let bitidx_max = FIELD_BITS - count;
    // `map` has a zero bit, so this is below `FIELD_BITS`.
    let mut bitidx = (!map).trailing_zeros() as usize;
    while bitidx <= bitidx_max {
        let m = run << bitidx;
        let mapm = map & m;
        if mapm == 0 {
            match field.compare_exchange(map, map | m, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(BitmapIndex::create(idx, bitidx)),
                // Another thread claimed in this field: go on with what it
                // left.
                Err(cur) => map = cur,
            }
        } else {
            // Skip past the highest claimed bit under the mask.
            let shift = if count == 1 {
                1
            } else {
                FIELD_BITS - mapm.leading_zeros() as usize - bitidx
            };
            bitidx += shift;
        }
    }
    None
}

/// `_mi_bitmap_try_find_from_claim`: claim `count` zero bits in one field,
/// searching every field once from `start_field_idx` and wrapping around.
pub fn bitmap_try_find_from_claim(
    bitmap: &[Field],
    start_field_idx: usize,
    count: usize,
) -> Option<BitmapIndex> {
    let fields = bitmap.len();
    let mut idx = start_field_idx;
    for _ in 0..fields {
        if idx >= fields {
            idx = 0;
        }
        if let Some(found) = bitmap_try_find_claim_field(bitmap, idx, count) {
            return Some(found);
        }
        idx += 1;
    }
    None
}

/// `_mi_bitmap_unclaim`: clear `count` bits at `bitmap_idx`. True when all of
/// them were set.
pub fn bitmap_unclaim(bitmap: &[Field], count: usize, bitmap_idx: BitmapIndex) -> bool {
    let m = bitmap_mask(count, bitmap_idx.bit_in_field());
    let Some(field) = bitmap.get(bitmap_idx.field()) else {
        return false;
    };
    let prev = field.fetch_and(!m, Ordering::AcqRel);
    m != 0 && prev & m == m
}

/// `_mi_bitmap_claim`: set `count` bits at `bitmap_idx`. Returns (all of them
/// were zero, any of them was zero).
#[cfg_attr(not(test), allow(dead_code))] // the abandoned-segment bitmap uses it
pub fn bitmap_claim(bitmap: &[Field], count: usize, bitmap_idx: BitmapIndex) -> (bool, bool) {
    let m = bitmap_mask(count, bitmap_idx.bit_in_field());
    let Some(field) = bitmap.get(bitmap_idx.field()) else {
        return (false, false);
    };
    let prev = field.fetch_or(m, Ordering::AcqRel);
    (m != 0 && prev & m == 0, prev & m != m)
}

/// `_mi_bitmap_try_claim`: set `count` bits at `bitmap_idx` if all of them
/// are zero.
pub fn bitmap_try_claim(bitmap: &[Field], count: usize, bitmap_idx: BitmapIndex) -> bool {
    let m = bitmap_mask(count, bitmap_idx.bit_in_field());
    let Some(field) = bitmap.get(bitmap_idx.field()) else {
        return false;
    };
    if m == 0 {
        return false;
    }
    let mut expected = field.load(Ordering::Relaxed);
    loop {
        if expected & m != 0 {
            return false;
        }
        match field.compare_exchange(expected, expected | m, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(cur) => expected = cur,
        }
    }
}

/// `_mi_bitmap_is_claimed`: all `count` bits at `bitmap_idx` are set.
#[cfg_attr(not(test), allow(dead_code))] // the abandoned-segment bitmap uses it
pub fn bitmap_is_claimed(bitmap: &[Field], count: usize, bitmap_idx: BitmapIndex) -> bool {
    let m = bitmap_mask(count, bitmap_idx.bit_in_field());
    bitmap
        .get(bitmap_idx.field())
        .is_some_and(|f| m != 0 && f.load(Ordering::Relaxed) & m == m)
}

/// `_mi_bitmap_is_any_claimed`: one of the `count` bits at `bitmap_idx` is
/// set.
#[cfg_attr(not(test), allow(dead_code))] // the abandoned-segment bitmap uses it
pub fn bitmap_is_any_claimed(bitmap: &[Field], count: usize, bitmap_idx: BitmapIndex) -> bool {
    let m = bitmap_mask(count, bitmap_idx.bit_in_field());
    bitmap
        .get(bitmap_idx.field())
        .is_some_and(|f| f.load(Ordering::Relaxed) & m != 0)
}

/// How one attempt of [`bitmap_try_find_claim_field_across`] ended.
enum Across {
    Claimed(BitmapIndex),
    NotFound,
    RolledBack,
}

/// One attempt to claim `count` zero bits that start in the free top bits of
/// field `idx` and run into the following fields.
fn bitmap_try_find_claim_field_across_once(bitmap: &[Field], idx: usize, count: usize) -> Across {
    let Some(initial_field) = bitmap.get(idx) else {
        return Across::NotFound;
    };
    // The zero bits at the top of the first field.
    let initial = initial_field.load(Ordering::Relaxed).leading_zeros() as usize;
    if initial == 0 {
        return Across::NotFound;
    }
    if initial >= count {
        // No need to cross fields.
        return match bitmap_try_find_claim_field(bitmap, idx, count) {
            Some(found) => Across::Claimed(found),
            None => Across::NotFound,
        };
    }
    if (count - initial).div_ceil(FIELD_BITS) >= bitmap.len() - idx {
        return Across::NotFound; // not enough fields left
    }

    // Scan ahead: whole free fields, then the low bits of a final one.
    let mut found = initial;
    let mut final_idx = idx;
    let mut final_mask = 0;
    while found < count {
        final_idx += 1;
        let Some(field) = bitmap.get(final_idx) else {
            return Across::NotFound;
        };
        let mask_bits = (count - found).min(FIELD_BITS);
        final_mask = bitmap_mask(mask_bits, 0);
        if field.load(Ordering::Relaxed) & final_mask != 0 {
            return Across::NotFound; // some part is claimed already
        }
        found += mask_bits;
    }

    // The range was free when scanned. Claim it field by field; `failed`
    // names the field another thread got to first.
    let initial_idx = FIELD_BITS - initial;
    let initial_mask = bitmap_mask(initial, initial_idx);
    let failed = 'claim: {
        let mut map = initial_field.load(Ordering::Relaxed);
        loop {
            if map & initial_mask != 0 {
                break 'claim idx;
            }
            match initial_field.compare_exchange(
                map,
                map | initial_mask,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(cur) => map = cur,
            }
        }
        for (i, field) in bitmap
            .iter()
            .enumerate()
            .take(final_idx)
            .skip(idx.saturating_add(1))
        {
            if field
                .compare_exchange(0, FIELD_FULL, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                break 'claim i;
            }
        }
        let Some(final_field) = bitmap.get(final_idx) else {
            break 'claim final_idx;
        };
        let mut map = final_field.load(Ordering::Relaxed);
        loop {
            if map & final_mask != 0 {
                break 'claim final_idx;
            }
            match final_field.compare_exchange(
                map,
                map | final_mask,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Across::Claimed(BitmapIndex::create(idx, initial_idx)),
                Err(cur) => map = cur,
            }
        }
    };

    // Roll back what this attempt claimed: the whole fields between the
    // first and the failed one (this thread set all their bits, so nobody
    // else changes them), then the first field's bits.
    for field in bitmap.iter().take(failed).skip(idx.saturating_add(1)).rev() {
        field.store(0, Ordering::Release);
    }
    if failed > idx {
        initial_field.fetch_and(!initial_mask, Ordering::AcqRel);
    }
    count_rollback();
    Across::RolledBack
}

/// `mi_bitmap_try_find_claim_field_across`: claim `count` zero bits starting
/// in field `idx` and crossing into the next ones. A claim that loses a race
/// is rolled back and tried again, four attempts in all.
fn bitmap_try_find_claim_field_across(
    bitmap: &[Field],
    idx: usize,
    count: usize,
) -> Option<BitmapIndex> {
    for _ in 0..4 {
        match bitmap_try_find_claim_field_across_once(bitmap, idx, count) {
            Across::Claimed(found) => return Some(found),
            Across::NotFound => return None,
            Across::RolledBack => {}
        }
    }
    None
}

/// `_mi_bitmap_try_find_from_claim_across`: claim `count` zero bits, which
/// may cross fields, searching every field once from `start_field_idx` and
/// wrapping around.
pub fn bitmap_try_find_from_claim_across(
    bitmap: &[Field],
    start_field_idx: usize,
    count: usize,
) -> Option<BitmapIndex> {
    if count == 0 {
        return None;
    }
    if count <= 2 {
        // Not worth crossing fields for.
        return bitmap_try_find_from_claim(bitmap, start_field_idx, count);
    }
    let fields = bitmap.len();
    let mut idx = start_field_idx;
    for _ in 0..fields {
        if idx >= fields {
            idx = 0;
        }
        // Inside a field first, then across.
        if count <= FIELD_BITS
            && let Some(found) = bitmap_try_find_claim_field(bitmap, idx, count)
        {
            return Some(found);
        }
        if let Some(found) = bitmap_try_find_claim_field_across(bitmap, idx, count) {
            return Some(found);
        }
        idx += 1;
    }
    None
}

/// `mi_bitmap_mask_across`: the masks of a run of `count` bits at
/// `bitmap_idx` in its first field, in each of `mid_count` whole fields, and
/// in a last field (0 when the run ends on a field boundary). Returns
/// (pre_mask, mid_count, post_mask).
fn bitmap_mask_across(bitmap_idx: BitmapIndex, count: usize) -> (usize, usize, usize) {
    let bitidx = bitmap_idx.bit_in_field();
    if count <= FIELD_BITS - bitidx {
        return (bitmap_mask(count, bitidx), 0, 0);
    }
    let pre_bits = FIELD_BITS - bitidx;
    let rest = count - pre_bits;
    (
        bitmap_mask(pre_bits, bitidx),
        rest / FIELD_BITS,
        bitmap_mask(rest % FIELD_BITS, 0),
    )
}

/// The fields of a run with their masks: (field, mask) for the first field,
/// the whole ones and the last. Empty when the run does not lie inside
/// `bitmap`.
fn fields_across(
    bitmap: &[Field],
    count: usize,
    bitmap_idx: BitmapIndex,
) -> impl Iterator<Item = (&Field, usize)> {
    let (pre_mask, mid_count, post_mask) = bitmap_mask_across(bitmap_idx, count);
    let idx = bitmap_idx.field();
    let post = usize::from(post_mask != 0);
    let run = idx
        .checked_add(1 + mid_count + post)
        .and_then(|end| bitmap.get(idx..end))
        .unwrap_or(&[]);
    let last = run.len().wrapping_sub(1);
    run.iter().enumerate().map(move |(i, field)| {
        let m = if i == 0 {
            pre_mask
        } else if post != 0 && i == last {
            post_mask
        } else {
            FIELD_FULL
        };
        (field, m)
    })
}

/// `_mi_bitmap_unclaim_across`: clear `count` bits at `bitmap_idx`. True when
/// all of them were set.
pub fn bitmap_unclaim_across(bitmap: &[Field], count: usize, bitmap_idx: BitmapIndex) -> bool {
    let mut all_one = count != 0;
    let mut any = false;
    for (field, m) in fields_across(bitmap, count, bitmap_idx) {
        any = true;
        let prev = field.fetch_and(!m, Ordering::AcqRel);
        if prev & m != m {
            all_one = false;
        }
    }
    all_one && any
}

/// What [`bitmap_claim_across`] found before it set the bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claimed {
    /// All the bits were zero.
    pub all_zero: bool,
    /// At least one bit was zero.
    pub any_zero: bool,
    /// How many bits were set already.
    pub already_set: usize,
}

/// `_mi_bitmap_claim_across`: set `count` bits at `bitmap_idx`.
pub fn bitmap_claim_across(bitmap: &[Field], count: usize, bitmap_idx: BitmapIndex) -> Claimed {
    let mut r = Claimed {
        all_zero: true,
        any_zero: false,
        already_set: 0,
    };
    for (field, m) in fields_across(bitmap, count, bitmap_idx) {
        let prev = field.fetch_or(m, Ordering::AcqRel);
        if prev & m != 0 {
            r.all_zero = false;
            r.already_set += (prev & m).count_ones() as usize;
        }
        if prev & m != m {
            r.any_zero = true;
        }
    }
    r
}

/// `_mi_bitmap_is_claimed_across`: (all `count` bits at `bitmap_idx` are set,
/// how many are).
pub fn bitmap_is_claimed_across(
    bitmap: &[Field],
    count: usize,
    bitmap_idx: BitmapIndex,
) -> (bool, usize) {
    let mut all_ones = count != 0;
    let mut any = false;
    let mut already_set = 0;
    for (field, m) in fields_across(bitmap, count, bitmap_idx) {
        any = true;
        let cur = field.load(Ordering::Relaxed);
        if cur & m != m {
            all_ones = false;
        }
        already_set += (cur & m).count_ones() as usize;
    }
    (all_ones && any, already_set)
}

/// `_mi_bitmap_is_any_claimed_across`: one of the `count` bits at
/// `bitmap_idx` is set.
#[cfg_attr(not(test), allow(dead_code))] // the abandoned-segment bitmap uses it
pub fn bitmap_is_any_claimed_across(
    bitmap: &[Field],
    count: usize,
    bitmap_idx: BitmapIndex,
) -> bool {
    bitmap_is_claimed_across(bitmap, count, bitmap_idx).1 != 0
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn bitmap<const N: usize>() -> [Field; N] {
        [const { Field::new(0) }; N]
    }

    fn words(b: &[Field]) -> Vec<usize> {
        b.iter().map(|f| f.load(Ordering::Relaxed)).collect()
    }

    #[test]
    fn index_splits_into_field_and_bit() {
        let i = BitmapIndex::create(3, 5);
        assert_eq!(
            (i.field(), i.bit_in_field(), i.bit()),
            (3, 5, 3 * FIELD_BITS + 5)
        );
        assert_eq!(BitmapIndex::from_bit(i.bit()), i);
    }

    #[test]
    fn mask_is_total() {
        assert_eq!(bitmap_mask(1, 0), 1);
        assert_eq!(bitmap_mask(3, 2), 0b11100);
        assert_eq!(bitmap_mask(FIELD_BITS, 0), FIELD_FULL);
        assert_eq!(bitmap_mask(0, 4), 0);
        assert_eq!(bitmap_mask(2, FIELD_BITS - 1), 0);
        assert_eq!(bitmap_mask(1, FIELD_BITS), 0);
    }

    #[test]
    fn claim_field_takes_the_first_run_that_fits() {
        let b = bitmap::<1>();
        b[0].store(0b0110_1001, Ordering::Relaxed);
        // One bit: the lowest zero.
        assert_eq!(
            bitmap_try_find_claim_field(&b, 0, 1),
            Some(BitmapIndex::create(0, 1))
        );
        // Two bits: none below bit 7 now (0b0110_1011).
        assert_eq!(
            bitmap_try_find_claim_field(&b, 0, 2),
            Some(BitmapIndex::create(0, 7))
        );
        assert_eq!(b[0].load(Ordering::Relaxed), 0b1_1110_1011);
        assert_eq!(bitmap_try_find_claim_field(&b, 0, 0), None);
        assert_eq!(bitmap_try_find_claim_field(&b, 0, FIELD_BITS + 1), None);
        assert_eq!(bitmap_try_find_claim_field(&b, 1, 1), None);
    }

    #[test]
    fn claim_field_fills_a_field_exactly() {
        let b = bitmap::<1>();
        assert_eq!(
            bitmap_try_find_claim_field(&b, 0, FIELD_BITS),
            Some(BitmapIndex::create(0, 0))
        );
        assert_eq!(b[0].load(Ordering::Relaxed), FIELD_FULL);
        assert_eq!(bitmap_try_find_claim_field(&b, 0, 1), None);
        // A run that only fits at the very top.
        b[0].store(FIELD_FULL >> 3, Ordering::Relaxed);
        assert_eq!(
            bitmap_try_find_claim_field(&b, 0, 3),
            Some(BitmapIndex::create(0, FIELD_BITS - 3))
        );
        b[0].store(FIELD_FULL >> 3, Ordering::Relaxed);
        assert_eq!(bitmap_try_find_claim_field(&b, 0, 4), None);
        // The top bit set and a full-width request: the skip leaves the field.
        b[0].store(1 << (FIELD_BITS - 1), Ordering::Relaxed);
        assert_eq!(bitmap_try_find_claim_field(&b, 0, FIELD_BITS), None);
    }

    #[test]
    fn find_from_wraps_around() {
        let b = bitmap::<3>();
        b[1].store(FIELD_FULL, Ordering::Relaxed);
        b[2].store(FIELD_FULL, Ordering::Relaxed);
        assert_eq!(
            bitmap_try_find_from_claim(&b, 1, 4),
            Some(BitmapIndex::create(0, 0))
        );
        // A start past the end wraps to field 0.
        assert_eq!(
            bitmap_try_find_from_claim(&b, 7, 4),
            Some(BitmapIndex::create(0, 4))
        );
        b[0].store(FIELD_FULL, Ordering::Relaxed);
        assert_eq!(bitmap_try_find_from_claim(&b, 0, 1), None);
        assert_eq!(bitmap_try_find_from_claim(&[], 0, 1), None);
    }

    #[test]
    fn claim_unclaim_and_queries() {
        let b = bitmap::<2>();
        let i = BitmapIndex::create(1, 4);
        assert_eq!(bitmap_claim(&b, 3, i), (true, true));
        assert!(bitmap_is_claimed(&b, 3, i));
        assert!(bitmap_is_any_claimed(&b, 8, BitmapIndex::create(1, 0)));
        assert!(!bitmap_is_claimed(&b, 4, i));
        // Overlapping: not all zero, but one was.
        assert_eq!(bitmap_claim(&b, 4, i), (false, true));
        assert_eq!(bitmap_claim(&b, 4, i), (false, false));
        assert!(!bitmap_try_claim(&b, 2, BitmapIndex::create(1, 7)));
        assert!(bitmap_try_claim(&b, 2, BitmapIndex::create(1, 8)));
        assert!(bitmap_unclaim(&b, 6, i));
        assert!(!bitmap_unclaim(&b, 6, i));
        assert_eq!(words(&b), [0, 0]);
        // Outside the bitmap: nothing claimed, nothing changed.
        let out = BitmapIndex::create(2, 0);
        assert_eq!(bitmap_claim(&b, 1, out), (false, false));
        assert!(!bitmap_try_claim(&b, 1, out));
        assert!(!bitmap_unclaim(&b, 1, out));
        assert!(!bitmap_is_claimed(&b, 1, out));
        assert!(!bitmap_is_any_claimed(&b, 1, out));
        // A run that does not fit its field.
        let edge = BitmapIndex::create(0, FIELD_BITS - 1);
        assert!(!bitmap_try_claim(&b, 2, edge));
        assert_eq!(words(&b), [0, 0]);
    }

    #[test]
    fn across_claims_over_field_boundaries() {
        let b = bitmap::<4>();
        // Leave the top 5 bits of field 0 free.
        b[0].store(FIELD_FULL >> 5, Ordering::Relaxed);
        let count = 5 + FIELD_BITS + 7;
        let got = bitmap_try_find_from_claim_across(&b, 0, count);
        assert_eq!(got, Some(BitmapIndex::create(0, FIELD_BITS - 5)));
        assert_eq!(words(&b), [FIELD_FULL, FIELD_FULL, 0x7f, 0]);
        let (all, set) = bitmap_is_claimed_across(&b, count, got.unwrap());
        assert!(all);
        assert_eq!(set, count);
        assert!(bitmap_unclaim_across(&b, count, got.unwrap()));
        assert_eq!(words(&b), [FIELD_FULL >> 5, 0, 0, 0]);
        assert!(!bitmap_unclaim_across(&b, count, got.unwrap()));
    }

    #[test]
    fn across_ends_on_a_field_boundary() {
        let b = bitmap::<3>();
        b[0].store(FIELD_FULL >> 4, Ordering::Relaxed);
        let count = 4 + FIELD_BITS;
        let got = bitmap_try_find_from_claim_across(&b, 0, count).unwrap();
        assert_eq!(got, BitmapIndex::create(0, FIELD_BITS - 4));
        assert_eq!(words(&b), [FIELD_FULL, FIELD_FULL, 0]);
        assert_eq!(
            bitmap_mask_across(got, count),
            (bitmap_mask(4, FIELD_BITS - 4), 1, 0)
        );
    }

    #[test]
    fn across_prefers_a_single_field_and_small_counts_never_cross() {
        let b = bitmap::<2>();
        b[0].store(FIELD_FULL >> 1, Ordering::Relaxed);
        // Two bits do not cross: field 1 serves them.
        assert_eq!(
            bitmap_try_find_from_claim_across(&b, 0, 2),
            Some(BitmapIndex::create(1, 0))
        );
        // Three bits fit field 1 and are found there before crossing.
        assert_eq!(
            bitmap_try_find_from_claim_across(&b, 0, 3),
            Some(BitmapIndex::create(1, 2))
        );
        assert_eq!(bitmap_try_find_from_claim_across(&b, 0, 0), None);
    }

    #[test]
    fn across_fails_without_room_and_leaves_no_trace() {
        let b = bitmap::<2>();
        // Two free bits at the top of field 0; in field 1 every fourth bit is
        // set, so no gap holds 6 bits and the 4 that a crossing run needs
        // are not free.
        b[0].store(FIELD_FULL >> 2, Ordering::Relaxed);
        b[1].store(FIELD_FULL / 0xf * 8, Ordering::Relaxed);
        assert_eq!(bitmap_try_find_from_claim_across(&b, 0, 6), None);
        // Too many for the fields that are left.
        let c = bitmap::<2>();
        assert_eq!(
            bitmap_try_find_from_claim_across(&c, 0, 2 * FIELD_BITS + 1),
            None
        );
        assert_eq!(words(&c), [0, 0]);
        assert_eq!(
            bitmap_try_find_from_claim_across(&c, 0, 2 * FIELD_BITS),
            Some(BitmapIndex::create(0, 0))
        );
    }

    #[test]
    fn bitmap_claim_across_counts_what_was_set() {
        let b = bitmap::<3>();
        b[1].store(0b1011, Ordering::Relaxed);
        let i = BitmapIndex::create(0, FIELD_BITS - 2);
        let count = 2 + FIELD_BITS + 1;
        assert_eq!(
            bitmap_claim_across(&b, count, i),
            Claimed {
                all_zero: false,
                any_zero: true,
                already_set: 3
            }
        );
        assert_eq!(
            bitmap_claim_across(&b, count, i),
            Claimed {
                all_zero: false,
                any_zero: false,
                already_set: count
            }
        );
        assert!(bitmap_is_any_claimed_across(
            &b,
            1,
            BitmapIndex::create(2, 0)
        ));
        assert!(!bitmap_is_any_claimed_across(
            &b,
            1,
            BitmapIndex::create(2, 1)
        ));
        // Inside one field.
        let c = bitmap::<1>();
        assert_eq!(
            bitmap_claim_across(&c, 4, BitmapIndex::create(0, 8)),
            Claimed {
                all_zero: true,
                any_zero: true,
                already_set: 0
            }
        );
        assert_eq!(
            bitmap_is_claimed_across(&c, 4, BitmapIndex::create(0, 8)),
            (true, 4)
        );
        assert_eq!(
            bitmap_is_claimed_across(&c, 5, BitmapIndex::create(0, 8)),
            (false, 4)
        );
    }

    #[test]
    fn across_outside_the_bitmap_changes_nothing() {
        let b = bitmap::<2>();
        let i = BitmapIndex::create(1, FIELD_BITS - 1);
        // The run needs a third field.
        let r = bitmap_claim_across(&b, 2, i);
        assert_eq!(r.already_set, 0);
        assert_eq!(words(&b), [0, 0]);
        assert!(!bitmap_unclaim_across(&b, 2, i));
        assert_eq!(bitmap_is_claimed_across(&b, 2, i), (false, 0));
        assert!(!bitmap_unclaim_across(&b, 0, BitmapIndex::create(0, 0)));
        assert_eq!(
            bitmap_is_claimed_across(&b, 0, BitmapIndex::create(0, 0)),
            (false, 0)
        );
    }

    /// Concurrent claims of runs that cross fields never overlap, and every
    /// bit is free again once all are released.
    #[test]
    #[cfg_attr(miri, ignore)] // real threads, many iterations
    fn concurrent_across_claims_are_disjoint() {
        use std::sync::Arc;
        const FIELDS: usize = 4;
        let b: Arc<[Field; FIELDS]> = Arc::new(bitmap::<FIELDS>());
        let owners: Arc<Vec<AtomicUsize>> = Arc::new(
            (0..FIELDS * FIELD_BITS)
                .map(|_| AtomicUsize::new(0))
                .collect(),
        );
        #[allow(clippy::needless_collect, reason = "spawn them all before joining")]
        let threads: Vec<_> = (1..=4usize)
            .map(|t| {
                let (b, owners) = (b.clone(), owners.clone());
                std::thread::spawn(move || {
                    let mut claimed = 0usize;
                    for round in 0..4000 {
                        let count = 1 + (round * 7 + t * 13) % (FIELD_BITS + 9);
                        let Some(i) =
                            bitmap_try_find_from_claim_across(&b[..], round % FIELDS, count)
                        else {
                            continue;
                        };
                        claimed += 1;
                        for bit in i.bit()..i.bit() + count {
                            assert_eq!(owners[bit].swap(t, Ordering::AcqRel), 0, "bit {bit}");
                        }
                        for bit in i.bit()..i.bit() + count {
                            assert_eq!(owners[bit].swap(0, Ordering::AcqRel), t, "bit {bit}");
                        }
                        assert!(bitmap_unclaim_across(&b[..], count, i));
                    }
                    claimed
                })
            })
            .collect();
        let total: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(total > 0);
        assert_eq!(words(&b[..]), [0; FIELDS]);
    }
}
