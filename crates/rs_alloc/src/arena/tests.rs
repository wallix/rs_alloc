//! Unit tests of the v3 slice arenas: geometry, reservation, claims of one,
//! many and chunk-crossing slice counts, commit and zero state, purge after
//! the delay (at a chosen time), exclusive arenas, the OS fallback, refused
//! frees, and concurrent claims.

// For the unsafe census: the helpers below are test code too.
#![cfg(test)]

use super::*;
use crate::geometry::{GEOMETRY_32, GEOMETRY_64, GEOMETRY_FIXED, GEOMETRY_WASM};
use crate::os::test_hooks::fail_next_commits;

/// A fresh subprocess, so that tests do not share arenas. Dropping the
/// guard destroys its arenas and frees it: a test declares it before what
/// it claims, so that it drops last, and runs its threads in a scope.
struct TestSubproc(core::ptr::NonNull<Subproc>);

impl TestSubproc {
    fn new() -> Self {
        TestSubproc(core::ptr::NonNull::from(Box::leak(
            Box::new(Subproc::new()),
        )))
    }

    /// The subprocess, `'static` as the arena API takes it; not used once
    /// the guard drops.
    fn get(&self) -> &'static Subproc {
        // SAFETY: the box is freed only when the guard drops, after the
        // test's last use of the subprocess.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for TestSubproc {
    fn drop(&mut self) {
        // SAFETY: the guard drops after every use of the subprocess, of its
        // arenas and of their claims, and after the test's threads joined:
        // nothing uses them during or after. The box is freed once.
        unsafe {
            arenas_unsafe_destroy_all(self.0.as_ref());
            drop(Box::from_raw(self.0.as_ptr()));
        }
    }
}

/// An arena of `chunks` bitmap chunks (or the smallest arena), alone in
/// the subprocess of `owner`.
fn arena(
    owner: &TestSubproc,
    chunks: usize,
    commit: bool,
    exclusive: bool,
) -> (&'static Subproc, &'static Arena) {
    let sp = owner.get();
    let size = (chunks * ARENA_CHUNK_SIZE).max(ARENA_MIN_SIZE);
    let id = reserve_os_memory_ex(sp, size, commit, false, exclusive).expect("an arena");
    let a = arena_from_id(sp, id).expect("the arena of the id");
    (sp, a)
}

/// The slice index of `p` in `a`.
fn slice_of(a: &Arena, p: *mut u8) -> usize {
    (p.addr() - a.start.addr()) >> ARENA_SLICE_SHIFT
}

/// Serialize changes to the process-wide purge options and restore on drop.
fn purge_options(delay: i64, mult: i64) -> impl Drop {
    struct Restore {
        _lock: std::sync::MutexGuard<'static, ()>,
        delay: i64,
        mult: i64,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            crate::options::option_set(15, self.delay);
            crate::options::option_set(24, self.mult);
        }
    }
    let g = crate::options::test_lock();
    let saved = (
        crate::options::option_get(15),
        crate::options::option_get(24),
    );
    crate::options::option_set(15, delay);
    crate::options::option_set(24, mult);
    Restore {
        _lock: g,
        delay: saved.0,
        mult: saved.1,
    }
}

#[test]
fn geometry_of_this_target() {
    if crate::geometry::FIXED_GEOMETRY {
        assert_eq!((GEOMETRY, ARENA_SLICE_SIZE), (GEOMETRY_FIXED, 8 * 1024));
        assert_eq!(ARENA_MIN_SIZE, 32 << 10);
        // A bitmap of 512 (256) chunks of 512 (256) bits, of 8 KiB slices.
        let (max, chunk, purge) = if cfg!(target_pointer_width = "64") {
            (2 << 30, 4 << 20, 4 << 20)
        } else {
            (512 << 20, 2 << 20, 1 << 20)
        };
        assert_eq!(ARENA_MAX_SIZE, max);
        assert_eq!(ARENA_MAX_CHUNK_OBJ_SIZE, chunk);
        assert_eq!(arena_max_object_size(), usize::BITS as usize * chunk);
        assert_eq!(ARENA_PURGE_IMMEDIATE_SIZE, purge);
    } else if cfg!(target_pointer_width = "64") {
        assert_eq!((GEOMETRY, ARENA_SLICE_SIZE), (GEOMETRY_64, 64 * 1024));
        assert_eq!(ARENA_MIN_SIZE, 32 << 20);
        assert_eq!(ARENA_MAX_SIZE, 16 << 30);
        let max = if PAGE_META_IS_ALIGNED {
            224 << 20
        } else {
            2 << 30
        };
        assert_eq!(arena_max_object_size(), max);
        assert_eq!(ARENA_PURGE_IMMEDIATE_SIZE, 32 << 20);
    } else {
        assert_eq!((GEOMETRY, ARENA_SLICE_SIZE), (GEOMETRY_32, 32 * 1024));
        assert_eq!(ARENA_MIN_SIZE, 8 << 20);
        assert_eq!(ARENA_MAX_SIZE, 1 << 30);
        let max = if PAGE_META_IS_ALIGNED {
            24 << 20
        } else {
            256 << 20
        };
        assert_eq!(arena_max_object_size(), max);
        assert_eq!(ARENA_PURGE_IMMEDIATE_SIZE, 4 << 20);
    }
    assert_eq!(
        arena_min_alignment(),
        if PAGE_META_IS_ALIGNED {
            crate::page_map::PAGE_META_ALIGNMENT
        } else {
            ARENA_SLICE_SIZE
        }
    );
    assert_eq!(arena_min_size(), ARENA_MIN_SIZE);
    assert_eq!(slice_count_of_size(1), 1);
    assert_eq!(slice_count_of_size(ARENA_SLICE_SIZE + 1), 2);
    assert_eq!(size_of_slices(3), 3 * ARENA_SLICE_SIZE);
}

/// Every geometry fits its info in few slices, cuts arenas to its slice
/// granularity and over-reserves enough for the request and the info.
#[test]
fn geometries_lay_out_their_arenas() {
    let page = 4096;
    for g in [GEOMETRY_64, GEOMETRY_32, GEOMETRY_WASM, GEOMETRY_FIXED] {
        let s = g.slice_size();
        // The smallest arena holds its info and at least one free slice.
        let min = g.min_slices();
        assert!(g.info_slices(min, page) < min, "{g:?}");
        // The largest arena's info is a few slices, besides its page
        // metadata where it keeps it.
        let pages_meta = if ARENA_PAGES_META {
            BITMAP_MAX_BIT_COUNT * core::mem::size_of::<Page>()
        } else {
            0
        };
        assert!(
            g.info_slices(BITMAP_MAX_BIT_COUNT, page) * s < (4 << 20) + pages_meta,
            "{g:?}"
        );
        // Usable slices are whole slices, in the geometry's granularity.
        let n = g.usable_slices(10 * BCHUNK_BITS * s + s / 2 + 3 * s);
        assert_eq!(n % g.slice_count_align(), 0);
        assert!(n <= 10 * BCHUNK_BITS + 3);
        for req in [1, s, 7 * s + 1, BCHUNK_BITS * s, 3 * BCHUNK_BITS * s + 5] {
            let total = g.reserve_for(req, page).expect("fits");
            let slices = g.usable_slices(total);
            let n = req.div_ceil(s);
            let info = g.info_slices(slices, page);
            assert!(slices >= n + info, "{g:?} {req}");
            // The request is claimable: inside the info's chunk, or in
            // whole chunks after it.
            let after = (slices / BCHUNK_BITS).saturating_sub(info.div_ceil(BCHUNK_BITS));
            assert!(
                n + info <= BCHUNK_BITS.min(slices) || after * BCHUNK_BITS >= n,
                "{g:?} {req}"
            );
        }
        assert!(g.reserve_for(usize::MAX - 2, page).is_none());
    }
    // A small geometry takes arenas of a few slices; the others a chunk.
    assert_eq!(GEOMETRY_FIXED.usable_slices(5 * 8192 + 100), 5);
    assert_eq!(GEOMETRY_64.usable_slices(5 * 65536), 0);
    assert_eq!(GEOMETRY_FIXED.reserve_for(8192, page), Some(4 * 8192));
    // The smallest fixed-region arena fits 64 KiB of RAM with room to spare.
    assert!(GEOMETRY_FIXED.min_slices() * GEOMETRY_FIXED.slice_size() <= 32 << 10);
    // wasm keeps upstream's slice, at least its 64 KiB page.
    assert_eq!(GEOMETRY_WASM.slice_size(), 64 << 10);
}

#[test]
fn small_mod_is_the_remainder() {
    for d in 1..=MAX_ARENAS {
        for x in [0, 1, d - 1, d, d + 1, 12_345, u32::MAX as usize] {
            assert_eq!(small_mod(x, d), (x as u32 as usize) % d, "{x} % {d}");
        }
    }
    assert_eq!(small_mod(5, 0), 0);
    assert_eq!(small_mod(5, MAX_ARENAS + 1), 0);
}

/// The page metadata slots of an arena that keeps them (`secure`) are one
/// per slice, apart, inside its info slices; none elsewhere.
#[test]
fn page_meta_slots_are_one_per_slice_in_the_info() {
    let owner = TestSubproc::new();
    let (_sp, a) = arena(&owner, 1, false, false);
    if !ARENA_PAGES_META {
        assert!(a.page_meta_at_slice(0).is_null());
        return;
    }
    let info_end = a.start().addr() + size_of_slices(a.info_slices());
    let mut slots: std::vec::Vec<usize> = (0..a.slice_count())
        .map(|i| a.page_meta_at_slice(i).addr())
        .collect();
    for &s in &slots {
        assert!(s > a.start().addr() && s + core::mem::size_of::<Page>() <= info_end);
        assert_eq!(s % core::mem::align_of::<Page>(), 0);
    }
    assert_ne!(slots[1], slots[0] + core::mem::size_of::<Page>(), "spread");
    slots.sort_unstable();
    slots.dedup();
    assert_eq!(slots.len(), a.slice_count());
    assert!(a.page_meta_at_slice(a.slice_count()).is_null());
}

/// Under `secure` an arena's info lies between a guard slice (its last OS
/// page protected, or the whole slice never committed) and a guard page
/// that ends the info slices; the info itself is accessible.
#[test]
#[cfg(all(target_os = "linux", not(miri)))]
fn an_arena_info_lies_between_guard_pages() {
    use crate::os::{os_secure_guard_page_size, test_is_accessible, test_is_guarded};
    let g = os_secure_guard_page_size();
    if GEOMETRY.guard_slices() == 0 {
        assert_eq!(GEOMETRY.info_offset(), GEOMETRY.page_meta_array_size());
        return;
    }
    for commit in [true, false] {
        let owner = TestSubproc::new();
        let (_sp, a) = arena(&owner, 1, commit, false);
        let start = a.start().addr();
        let meta_start = start + ARENA_SLICE_SIZE;
        let info_end = start + size_of_slices(a.info_slices());
        assert!(
            ptr::from_ref(a).addr() >= meta_start,
            "the descriptor follows the guard slice"
        );
        assert!(
            test_is_guarded(meta_start - g),
            "commit {commit}: front guard"
        );
        assert!(test_is_guarded(info_end - g), "commit {commit}: end guard");
        assert!(test_is_accessible(meta_start) && test_is_accessible(info_end - g - 1));
        assert!(a.slices_free.is_clear_n(0, a.info_slices()));
    }
}

#[test]
fn a_reserved_arena_frees_all_but_its_info() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, false, false);
    assert_eq!(sp.arenas_get_count(), 1);
    assert_eq!(a.arena_idx(), 0);
    assert_eq!(a.slice_count(), BCHUNK_BITS);
    let info = a.info_slices();
    let meta = page_meta_aligned_array_slices();
    // On 8 KiB slices the page metadata of the arena takes a few more.
    let most = if GEOMETRY.small { 16 } else { 8 };
    assert!((1..most).contains(&(info - meta)), "info slices: {info}");
    assert!(a.slices_free.is_clear_n(0, info));
    assert!(a.slices_free.is_set_n(info, a.slice_count() - info));
    assert!(a.slices_committed.is_set_n(0, meta) || meta == 0);
    assert!(a.slices_committed.is_clear_n(meta, a.slice_count() - meta));
    // Fresh OS memory is zero: no slice is dirty.
    assert!(a.memid().initially_zero);
    assert!(a.slices_dirty.is_clear_n(0, a.slice_count()));
    assert_eq!(a.used_slices(), info);
    assert!(!a.is_exclusive() && a.numa_node() == -1);
    let id = arena_id_from_arena(a);
    let size = size_of_slices(a.slice_count());
    assert_eq!(arena_area(sp, id), Some((a.start(), size)));
    assert!(arena_contains(sp, id, a.start().wrapping_add(size - 1)));
    assert!(!arena_contains(sp, id, a.start().wrapping_add(size)));
    assert!(arena_from_id(sp, ARENA_ID_NONE).is_none());
    assert!(arena_from_id(sp, ArenaId(id.0 + 64)).is_none());
}

/// One slice, many in a field, a field-crossing count and a chunk-crossing
/// count: each run is where its memid says, disjoint from the others, and
/// free again after its release.
#[test]
fn claims_of_one_many_and_chunk_crossing_counts() {
    let owner = TestSubproc::new();
    // On 32-bit an aligned area is 4 chunks: 8 keep a whole second area,
    // past its metadata array, for the largest claim.
    let chunks = if cfg!(target_pointer_width = "32") {
        8
    } else {
        6
    };
    let (sp, a) = arena(&owner, chunks, true, true);
    let counts = [
        1,
        8,
        37,
        BCHUNK_BITS / 2 + 3,
        BCHUNK_BITS + 5,
        2 * BCHUNK_BITS,
    ];
    let mut held = Vec::new();
    for (tseq, &n) in counts.iter().enumerate() {
        let c = arenas_alloc(sp, size_of_slices(n), true, false, Some(a), tseq)
            .unwrap_or_else(|| panic!("a claim of {n} slices"));
        let MemKind::Arena {
            arena_idx,
            slice_index,
            slice_count,
        } = c.memid().kind
        else {
            panic!("not an arena claim");
        };
        assert_eq!((arena_idx, slice_count as usize), (0, n));
        assert_eq!(c.ptr(), a.slice_start(slice_index as usize));
        assert_eq!(c.size(), size_of_slices(n));
        assert!(c.memid().initially_committed);
        assert!(a.slices_free.is_clear_n(slice_index as usize, n));
        if n > BCHUNK_BITS {
            assert_eq!(slice_index as usize % BCHUNK_BITS, 0, "starts a chunk");
        }
        held.push(c);
    }
    let mut runs: Vec<_> = held.iter().map(|c| (c.ptr().addr(), c.size())).collect();
    runs.sort_unstable();
    for w in runs.windows(2) {
        assert!(w[0].0 + w[0].1 <= w[1].0, "overlapping claims");
    }
    // Write both ends of each claim: committed.
    for c in &held {
        // SAFETY: the claim's committed bytes, ours.
        unsafe {
            c.ptr().write(0xAB);
            c.ptr().add(c.size() - 1).write(0xCD);
        }
    }
    for c in held {
        let (idx, n) = (slice_of(a, c.ptr()), c.size() >> ARENA_SLICE_SHIFT);
        c.release();
        assert!(a.slices_free.is_set_n(idx, n));
    }
    // Free again: all but the info and later areas' metadata arrays.
    let info = a.info_slices();
    let array = page_meta_aligned_array_slices();
    for i in info..a.slice_count() {
        let in_array = i >= PAGE_META_ALIGNED_COUNT && i % PAGE_META_ALIGNED_COUNT < array;
        assert_eq!(a.slices_free.is_set_n(i, 1), !in_array, "slice {i}");
    }
}

/// A reserve-only arena commits on claim; a claim without commit reports
/// what is committed and forgets a partial commit.
#[test]
fn commit_on_claim() {
    // A zero delay would purge the slices at their release.
    let _opts = purge_options(10, 10);
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, false, true);
    let c = arenas_alloc(sp, size_of_slices(3), true, false, Some(a), 0).expect("claim");
    let idx = slice_of(a, c.ptr());
    assert!(c.memid().initially_committed);
    assert!(a.slices_committed.is_set_n(idx, 3));
    // SAFETY: committed by the claim.
    unsafe { c.ptr().add(3 * ARENA_SLICE_SIZE - 1).write(1) };
    let (p, size, memid) = c.into_raw_parts();
    // SAFETY: the parts of the claim above, taken back once.
    let c = unsafe { Claim::from_raw_parts(sp, p, size, memid) }.expect("the claim back");
    c.release();

    // The same slices without commit: committed in full.
    let c = arenas_alloc(sp, size_of_slices(3), false, false, Some(a), 0).expect("claim");
    assert_eq!(slice_of(a, c.ptr()), idx);
    assert!(c.memid().initially_committed);
    c.release();

    // Five slices over the three committed ones: partly committed, so
    // counted as not committed at all.
    let c = arenas_alloc(sp, size_of_slices(5), false, false, Some(a), 0).expect("claim");
    let idx5 = slice_of(a, c.ptr());
    assert!(!c.memid().initially_committed);
    assert!(a.slices_committed.is_clear_n(idx5, 5));
    c.release();
}

/// A commit the OS refuses gives the slices back.
#[test]
fn a_refused_commit_gives_the_slices_back() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, false, true);
    let info = a.info_slices();
    fail_next_commits(1);
    assert!(arenas_alloc(sp, size_of_slices(2), true, false, Some(a), 0).is_none());
    assert!(a.slices_free.is_set_n(info, a.slice_count() - info));
    assert!(a.slices_committed.is_clear_n(info, a.slice_count() - info));
    let c = arenas_alloc(sp, size_of_slices(2), true, false, Some(a), 0).expect("claim");
    c.release();
}

/// Fresh slices are zero; slices used before are not.
#[test]
fn reused_slices_are_not_zero() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, true, true);
    let c = arenas_alloc(sp, size_of_slices(2), true, false, Some(a), 0).expect("claim");
    assert!(c.memid().initially_zero);
    let idx = slice_of(a, c.ptr());
    assert!(a.slices_dirty.is_set_n(idx, 2));
    // SAFETY: committed by the claim.
    unsafe { c.ptr().write_bytes(0x77, 64) };
    c.release();
    let c = arenas_alloc(sp, size_of_slices(2), true, false, Some(a), 0).expect("claim");
    assert_eq!(slice_of(a, c.ptr()), idx);
    assert!(!c.memid().initially_zero);
    // Overlapping fresh slices: not zero as a whole either.
    let d = arenas_alloc(sp, size_of_slices(1), true, false, Some(a), 0).expect("claim");
    assert!(d.memid().initially_zero);
    c.release();
    d.release();
}

/// A release schedules a purge; a collect before the expiry leaves it, one
/// at the expiry purges it and resets the expiries; a forced one purges
/// whatever the expiry.
#[test]
fn a_release_is_purged_after_the_delay() {
    let _opts = purge_options(10, 10);
    assert_eq!(arena_purge_delay(), 100);
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, false, true);
    let c = arenas_alloc(sp, size_of_slices(4), true, false, Some(a), 0).expect("claim");
    let idx = slice_of(a, c.ptr());
    c.release();
    assert!(a.slices_purge.is_set_n(idx, 4));
    let expire = a.purge_expire.load(Ordering::Relaxed);
    assert!(expire > 0);
    assert_eq!(sp.purge_expire.load(Ordering::Relaxed), expire);

    arenas_try_purge_at(sp, false, false, 0, expire - 1);
    assert!(a.slices_purge.is_set_n(idx, 4), "purged before the delay");
    assert_eq!(
        sp.purge_expire.load(Ordering::Relaxed),
        expire,
        "pending again"
    );

    arenas_try_purge_at(sp, false, false, 0, expire);
    assert!(
        a.slices_purge.is_clear_n(idx, 4),
        "not purged at the expiry"
    );
    assert_eq!(a.purge_expire.load(Ordering::Relaxed), 0);
    // An unforced pass purges a quarter of the arenas plus one, then stops
    // and sets the subprocess's expiry to now, to go on next time.
    assert_eq!(sp.purge_expire.load(Ordering::Relaxed), expire);
    assert!(
        a.slices_free.is_set_n(idx, 4),
        "purged slices are free again"
    );
    // The next pass finds nothing due in the arena and resets nothing.
    arenas_try_purge_at(sp, false, false, 0, expire);
    assert_eq!(
        sp.purge_expire.load(Ordering::Relaxed),
        0,
        "nothing pending"
    );

    // Forced: whatever the expiry.
    let c = arenas_alloc(sp, size_of_slices(4), true, false, Some(a), 0).expect("claim");
    assert_eq!(slice_of(a, c.ptr()), idx);
    c.release();
    assert!(a.slices_purge.is_set_n(idx, 4));
    arenas_try_purge_at(sp, true, false, 0, 0);
    assert!(a.slices_purge.is_clear_n(idx, 4), "a forced purge waited");

    // Slices claimed again before the purge are not purged: their bits go.
    let c = arenas_alloc(sp, size_of_slices(4), true, false, Some(a), 0).expect("claim");
    c.release();
    let c = arenas_alloc(sp, size_of_slices(4), true, false, Some(a), 0).expect("claim");
    assert_eq!(slice_of(a, c.ptr()), idx);
    // SAFETY: committed by the claim.
    unsafe { c.ptr().write(0x5A) };
    arenas_purge(sp);
    // SAFETY: as above; the purge left the held slices alone.
    assert_eq!(unsafe { c.ptr().read() }, 0x5A);
    assert!(a.slices_purge.is_clear_n(idx, 4));
    c.release();
}

/// A large release is purged at once; nothing is purged under a negative
/// delay; a zero delay purges at once.
#[test]
fn immediate_and_disabled_purges() {
    let _opts = purge_options(10, 10);
    let n = slice_count_of_size(ARENA_PURGE_IMMEDIATE_SIZE);
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, n.div_ceil(BCHUNK_BITS) + 1, false, true);
    let c = arenas_alloc(sp, ARENA_PURGE_IMMEDIATE_SIZE, true, false, Some(a), 0).expect("claim");
    let idx = slice_of(a, c.ptr());
    c.release();
    assert!(a.slices_purge.is_clear_n(idx, n), "a large range waited");
    assert_eq!(a.purge_expire.load(Ordering::Relaxed), 0);

    crate::options::option_set(15, -1);
    let c = arenas_alloc(sp, size_of_slices(2), true, false, Some(a), 0).expect("claim");
    let idx = slice_of(a, c.ptr());
    c.release();
    assert!(a.slices_purge.is_clear_n(idx, 2));
    assert!(
        a.slices_committed.is_set_n(idx, 2),
        "purged under a negative delay"
    );

    crate::options::option_set(15, 0);
    let c = arenas_alloc(sp, size_of_slices(2), true, false, Some(a), 0).expect("claim");
    c.release();
    assert!(a.slices_purge.is_clear_n(idx, 2));
    assert_eq!(a.purge_expire.load(Ordering::Relaxed), 0);
}

/// An exclusive arena serves only requests for it; a request for it fails
/// when it is full rather than going elsewhere.
#[test]
fn exclusive_arenas() {
    let owner = TestSubproc::new();
    let (sp, ex) = arena(&owner, 1, true, true);
    // Only the exclusive arena: a plain request reserves another arena.
    let c = arenas_alloc(sp, size_of_slices(1), true, false, None, 0).expect("claim");
    let MemKind::Arena { arena_idx, .. } = c.memid().kind else {
        panic!("not an arena claim")
    };
    assert_ne!(arena_idx as usize, ex.arena_idx());
    assert_eq!(sp.arenas_get_count(), 2);
    assert!(arena_memid_is_suitable(sp, c.memid(), None));
    assert!(!arena_memid_is_suitable(sp, c.memid(), Some(ex)));
    c.release();

    let free = ex.slice_count() - ex.info_slices();
    let all = arenas_alloc(sp, size_of_slices(free), true, false, Some(ex), 0).expect("all of it");
    assert!(arena_memid_is_suitable(sp, all.memid(), Some(ex)));
    assert!(!arena_memid_is_suitable(sp, all.memid(), None));
    assert!(
        arenas_alloc(sp, size_of_slices(1), true, false, Some(ex), 0).is_none(),
        "a full exclusive arena went elsewhere"
    );
    // A size for the OS, with a specific arena: refused too.
    assert!(arenas_alloc(sp, arena_max_object_size() + 1, true, false, Some(ex), 0).is_none());
    all.release();
    assert!(arena_is_suitable(None, None));
    assert!(!arena_is_suitable(None, Some(ex)));
}

/// Requests no arena suits go to the OS, and come back to it.
#[test]
fn the_os_takes_what_arenas_do_not() {
    let owner = TestSubproc::new();
    let sp = owner.get();
    // Too large for an arena (reserve only: never touched).
    let big = arena_max_object_size() + ARENA_SLICE_SIZE;
    if let Some(c) = arenas_alloc(sp, big, false, false, None, 0) {
        assert!(c.memid().is_os());
        assert!(!c.memid().initially_committed);
        assert!(c.size() >= big);
        c.release();
    }
    assert_eq!(
        sp.arenas_get_count(),
        0,
        "an arena for an oversized request"
    );
    // An alignment above a slice's.
    let align = 4 * ARENA_SLICE_SIZE;
    let c = arenas_alloc_aligned(sp, ARENA_SLICE_SIZE, align, 0, true, false, None, 0)
        .expect("aligned");
    assert!(c.memid().is_os() && c.ptr().addr().is_multiple_of(align));
    c.release();
    // Aligned at an offset: the start is overallocated, and its head
    // decommitted.
    let off = 3 * os::os_page_size();
    let mut c = arenas_alloc_aligned(sp, 2 * ARENA_SLICE_SIZE, align, off, true, false, None, 0)
        .expect("aligned at an offset");
    assert!((c.ptr().addr() + off).is_multiple_of(align));
    let MemKind::Os { base, .. } = c.memid().kind else {
        panic!("not an OS claim")
    };
    assert!(c.ptr().addr() > base.addr());
    assert!(c.range(0, 2 * ARENA_SLICE_SIZE).is_some());
    assert!(c.range(0, c.size() + 1).is_none());
    // SAFETY: the claim's committed bytes.
    unsafe { c.ptr().write(1) };
    c.release();
    // Too small for an arena.
    let c = arenas_alloc(sp, 64, true, false, None, 0).expect("small");
    assert!(c.memid().is_os());
    c.release();
    // Nothing for a size of zero, a bad alignment, or past the address space.
    assert!(arenas_alloc(sp, 0, true, false, None, 0).is_none());
    assert!(arenas_alloc_aligned(sp, 64, 3, 0, true, false, None, 0).is_none());
    assert!(arenas_alloc(sp, usize::MAX - 4096, false, false, None, 0).is_none());
    assert!(arenas_try_alloc(sp, 0, ARENA_SLICE_SIZE, 0, true, false, None, 0).is_none());
    assert!(arenas_try_alloc(sp, 1, ARENA_SLICE_SIZE, 17, true, false, None, 0).is_none());
}

/// A plain request with no arena reserves one, sized for it.
#[test]
fn a_request_reserves_an_arena_on_demand() {
    let owner = TestSubproc::new();
    let sp = owner.get();
    let n = BCHUNK_BITS + 9;
    let c = arenas_alloc(sp, size_of_slices(n), false, false, None, 3).expect("claim");
    assert_eq!(sp.arenas_get_count(), 1);
    let a = sp.arena_from_index(0).expect("the reserved arena");
    assert!(a.slice_count() >= n + a.info_slices());
    assert!(a.strictly_contains(c.ptr()));
    c.release();
}

/// Slices with a larger alignment: the unaligned front and back go back.
#[test]
fn aligned_slices_free_their_front_and_back() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, true, true);
    let align = 8 * ARENA_SLICE_SIZE;
    let c = arenas_try_alloc(sp, 3, align, 0, true, false, Some(a), 0).expect("claim");
    assert!(c.ptr().addr().is_multiple_of(align));
    let idx = slice_of(a, c.ptr());
    let info = a.info_slices();
    let free = a.slice_count() - info;
    assert_eq!(
        (info..a.slice_count())
            .filter(|&i| a.slices_free.is_set_n(i, 1))
            .count(),
        free - 3
    );
    assert!(a.slices_free.is_clear_n(idx, 3));
    c.release();
}

/// Raw parts that do not match the arena are refused: a double free,
/// another size, another pointer, an arena that does not exist.
#[test]
fn mismatched_raw_parts_are_refused() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, true, true);
    let c = arenas_alloc(sp, size_of_slices(2), true, false, Some(a), 0).expect("claim");
    let (p, size, memid) = c.into_raw_parts();
    // SAFETY: each set of parts is refused before anything is taken.
    unsafe {
        assert!(Claim::from_raw_parts(sp, p, size + ARENA_SLICE_SIZE, memid).is_none());
        assert!(Claim::from_raw_parts(sp, p.wrapping_add(8), size, memid).is_none());
        assert!(Claim::from_raw_parts(TestSubproc::new().get(), p, size, memid).is_none());
        assert!(Claim::from_raw_parts(sp, core::ptr::null_mut(), size, memid).is_none());
        assert!(Claim::from_raw_parts(sp, p, size, MemId::none()).is_none());
    }
    // SAFETY: the parts of the claim, taken back once.
    unsafe { arenas_free(sp, p, size, memid) };
    // SAFETY: refused: the slices are free already.
    assert!(unsafe { Claim::from_raw_parts(sp, p, size, memid) }.is_none());
    // The info slices are never an arena block.
    let mut info = memid;
    info.kind = MemKind::Arena {
        arena_idx: 0,
        slice_index: 0,
        slice_count: 1,
    };
    // SAFETY: refused.
    assert!(unsafe { Claim::from_raw_parts(sp, a.start(), ARENA_SLICE_SIZE, info) }.is_none());
}

/// Memory the program cedes becomes an arena once, and stays its own.
#[test]
#[cfg_attr(miri, ignore = "maps an aligned metadata area")]
fn managed_memory_becomes_an_arena() {
    let owner = TestSubproc::new();
    let sp = owner.get();
    let size = ARENA_MIN_SIZE + ARENA_ALIGNMENT;
    let r = os::os_alloc_aligned(size, ARENA_ALIGNMENT, true, false).expect("memory");
    let (base, rsize) = r.into_raw_parts();
    // A misaligned start: the arena starts at the next arena alignment.
    let start = base.wrapping_add(100);
    // SAFETY: a fresh mapping that the test cedes for good.
    let id = unsafe { manage_os_memory(sp, start, rsize - 100, true, false, true, -1) }
        .expect("an arena");
    let a = arena_from_id(sp, id).expect("the arena");
    assert_eq!(a.start(), base.wrapping_add(ARENA_ALIGNMENT));
    assert!(matches!(a.memid().kind, MemKind::External { .. }));
    // SAFETY: refused: it meets the arena.
    assert!(unsafe { manage_os_memory(sp, base, rsize, true, false, true, -1) }.is_err());
    let c = arenas_alloc(sp, ARENA_SLICE_SIZE, true, false, Some(a), 0).expect("claim");
    // SAFETY: committed memory of the claim.
    unsafe { c.ptr().write(9) };
    c.release();
    // SAFETY: nothing of the subprocess is used afterwards; external memory
    // is not freed.
    unsafe { arenas_unsafe_destroy_all(sp) };
    // SAFETY: still mapped: destroy does not free memory it was given.
    unsafe { base.add(rsize - 1).write(1) };
    // SAFETY: the parts of `r`, unreleased, taken back once; no arena
    // holds the memory any more.
    let r = unsafe { Reservation::from_raw_parts(base, rsize) }.expect("the mapping");
    os::os_free(r).expect("release the mapping");
}

/// Destroying the arenas empties the table and frees what was reserved.
#[test]
fn destroy_empties_the_table() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, false, false);
    let id = arena_id_from_arena(a);
    // SAFETY: nothing of the subprocess is used afterwards (`a` is not).
    unsafe { arenas_unsafe_destroy_all(sp) };
    assert_eq!(sp.arenas_get_count(), 0);
    assert!(sp.arena_from_index(0).is_none());
    assert!(arena_area(sp, id).is_none());
    // The slot is reused.
    let id2 = reserve_os_memory(sp, ARENA_MIN_SIZE, false, false).expect("an arena");
    assert_eq!(arena_from_id(sp, id2).map(Arena::arena_idx), Some(0));
}

/// Threads claim and release runs of many sizes in one arena while another
/// purges: no two held runs meet (each thread's tag survives in its runs),
/// and every slice is free at the end.
#[test]
fn concurrent_claims_are_disjoint() {
    // Fewer under Miri, whose seven interpreted threads take minutes over
    // the native count.
    const ROUNDS: usize = if cfg!(miri) { 300 } else { 3000 };
    let _opts = purge_options(10, 10);
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 4, true, true);
    let id = arena_id_from_arena(a);
    let stop = AtomicBool::new(false);
    let results: Vec<_> = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                arenas_try_purge_at(sp, true, true, 0, i64::MAX);
                std::thread::yield_now();
            }
        });
        let workers: Vec<_> = (0..6usize)
            .map(|t| {
                scope.spawn(move || {
                    let a = arena_from_id(sp, id).expect("the arena");
                    let tag = 0x1000_0000 + t;
                    let counts = [1, 2, 8, 9, 63, 70, BCHUNK_BITS - 1, BCHUNK_BITS + 3];
                    let mut held: Vec<Claim> = Vec::new();
                    let mut seed = 0x9E37_79B9usize.wrapping_mul(t + 1);
                    let mut claimed = 0;
                    for _ in 0..ROUNDS {
                        seed ^= seed << 7;
                        seed ^= seed >> 9;
                        let n = counts[seed % counts.len()];
                        if let Some(c) =
                            arenas_alloc(sp, size_of_slices(n), true, false, Some(a), t)
                        {
                            let words = c.size() / core::mem::size_of::<usize>();
                            // SAFETY: committed memory of the claim.
                            unsafe {
                                c.ptr().cast::<usize>().write(tag);
                                c.ptr().cast::<usize>().add(words - 1).write(tag);
                            }
                            held.push(c);
                            claimed += 1;
                        }
                        if held.len() > 3 || (seed & 1 == 0 && !held.is_empty()) {
                            let c = held.swap_remove(seed % held.len());
                            let words = c.size() / core::mem::size_of::<usize>();
                            // SAFETY: as above; still held.
                            unsafe {
                                assert_eq!(c.ptr().cast::<usize>().read(), tag);
                                assert_eq!(c.ptr().cast::<usize>().add(words - 1).read(), tag);
                            }
                            c.release();
                        }
                    }
                    for c in held {
                        c.release();
                    }
                    claimed
                })
            })
            .collect();
        let mut results = Vec::new();
        for w in workers {
            results.push(w.join());
        }
        stop.store(true, Ordering::Relaxed);
        results
    });
    for r in results {
        let claimed = r.expect("a worker failed");
        assert!(claimed > ROUNDS / 3, "only {claimed} claims");
    }
    let info = a.info_slices();
    assert!(a.slices_free.is_set_n(info, a.slice_count() - info));
}

/// Each aligned area of an arena keeps its page metadata array out of the
/// free slices; the first area's is committed with the info, a later one's
/// on first use.
#[test]
#[cfg_attr(miri, ignore = "maps two aligned metadata areas")]
fn aligned_areas_reserve_their_page_meta_array() {
    if !PAGE_META_IS_ALIGNED {
        assert_eq!(page_meta_aligned_array_slices(), 0);
        return;
    }
    let owner = TestSubproc::new();
    let sp = owner.get();
    let id = reserve_os_memory(sp, 2 * PAGE_META_ALIGNMENT, false, false).expect("an arena");
    let a = arena_from_id(sp, id).expect("the arena");
    assert!(a.start().addr().is_multiple_of(PAGE_META_ALIGNMENT));
    let n = page_meta_aligned_array_slices();
    assert_eq!(
        n * ARENA_SLICE_SIZE,
        PAGE_META_ALIGNED_COUNT * PAGE_META_SIZE
    );
    assert!(a.info_slices() > n);
    let second = PAGE_META_ALIGNED_COUNT;
    assert!(a.slices_free.is_clear_n(0, a.info_slices()));
    assert!(
        a.slices_free
            .is_set_n(a.info_slices(), second - a.info_slices())
    );
    assert!(a.slices_free.is_clear_n(second, n));
    assert!(
        a.slices_free
            .is_set_n(second + n, a.slice_count() - second - n)
    );
    assert!(a.slices_committed.is_set_n(0, n));
    assert!(a.slices_committed.is_clear_n(second, n));
    assert!(a.ensure_page_meta_committed(second + n + 3));
    assert!(a.slices_committed.is_set_n(second, n));
    assert!(a.ensure_page_meta_committed(5));
    assert!(!a.ensure_page_meta_committed(a.slice_count() + PAGE_META_ALIGNED_COUNT));
    // SAFETY: nothing of the subprocess is used afterwards.
    unsafe { arenas_unsafe_destroy_all(sp) };
}

/// An id goes through the C ABI's opaque pointer and back; the null
/// pointer is no arena.
#[test]
fn arena_ids_round_trip_through_pointers() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, false, false);
    let id = arena_id_from_arena(a);
    let p = id.to_ptr();
    assert_eq!(p.addr(), ptr::from_ref(a).addr());
    assert_eq!(ArenaId::from_ptr(p), id);
    assert!(ARENA_ID_NONE.to_ptr().is_null());
    assert!(ArenaId::from_ptr(ptr::null()).is_none());
    assert!(arena_from_id(sp, ArenaId::from_ptr(p)).is_some_and(|b| ptr::eq(a, b)));
}

/// `mi_arena_area`, `mi_arena_contains`: the area of an arena holds its
/// claims and nothing past it; a foreign pointer (the stack, another arena,
/// null) is not in it, and an unknown id has no area.
#[test]
fn arena_area_and_contains() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 1, false, true);
    let (_, b) = arena(&owner, 1, false, true);
    let id = arena_id_from_arena(a);
    let (start, size) = arena_area(sp, id).expect("the area");
    assert_eq!(start, a.start());
    assert_eq!(size, size_of_slices(a.slice_count()));
    let c = arenas_alloc(sp, ARENA_SLICE_SIZE, false, false, Some(a), 0).expect("claim");
    assert!(arena_contains(sp, id, c.ptr()));
    assert!(arena_contains(sp, id, start));
    assert!(arena_contains(sp, id, start.wrapping_add(size - 1)));
    assert!(!arena_contains(sp, id, start.wrapping_add(size)));
    assert!(!arena_contains(sp, id, start.wrapping_sub(1)));
    assert!(!arena_contains(sp, id, ptr::null()));
    let local = 0u8;
    assert!(!arena_contains(sp, id, &raw const local));
    assert!(!arena_contains(sp, id, b.start()));
    assert!(!arena_contains(sp, ARENA_ID_NONE, c.ptr()));
    assert!(arena_area(sp, ARENA_ID_NONE).is_none());
    // An id of another subprocess's arena is no arena of this one.
    let other = TestSubproc::new();
    assert!(arena_area(other.get(), id).is_none());
    assert!(!arena_contains(other.get(), id, c.ptr()));
    c.release();
}

/// The arena limits are those of the geometry.
#[test]
fn arena_limits() {
    assert!(arena_min_alignment().is_power_of_two());
    assert_eq!(arena_min_alignment(), ARENA_ALIGNMENT);
    assert_eq!(arena_min_size(), ARENA_MIN_SIZE);
    let max = arena_max_object_size();
    assert!(max >= ARENA_MIN_OBJ_SIZE && max.is_multiple_of(ARENA_SLICE_SIZE));
    assert!(max < ARENA_MAX_SIZE);
}

/// Huge OS pages are reserved as an ordinary arena, committed, for the
/// node asked (modulo the nodes); none asked is none reserved.
#[test]
#[cfg_attr(miri, ignore)]
fn huge_os_pages_are_an_ordinary_arena() {
    let owner = TestSubproc::new();
    let sp = owner.get();
    assert_eq!(
        reserve_huge_os_pages_at_ex(sp, 0, 0, 0, true),
        Ok(ARENA_ID_NONE)
    );
    assert_eq!(reserve_huge_os_pages_interleave(sp, 0, 0, 0), Ok(()));
    assert_eq!(sp.arenas_get_count(), 0);
    match reserve_huge_os_pages_at_ex(sp, 1, 0, 100, true) {
        Ok(id) => {
            let a = arena_from_id(sp, id).expect("the arena");
            assert!(a.is_exclusive());
            assert_eq!(a.numa_node(), 0);
            assert!(a.memid().initially_committed);
            let (_, size) = arena_area(sp, id).expect("the area");
            assert!(size + ARENA_SLICE_SIZE >= HUGE_OS_PAGE_SIZE.min(ARENA_MAX_SIZE));
            let c = arenas_alloc(sp, ARENA_SLICE_SIZE, false, false, Some(a), 0).expect("claim");
            // SAFETY: committed memory of the claim.
            unsafe { c.ptr().write(1) };
            c.release();
        }
        // A 1 GiB mapping may not fit a 32-bit address space.
        Err(e) => assert!(usize::BITS < 64 && e == ENOMEM, "error {e}"),
    }
    if usize::BITS >= 64 {
        let before = sp.arenas_get_count();
        assert_eq!(reserve_huge_os_pages_interleave(sp, 2, 2, 0), Ok(()));
        assert_eq!(sp.arenas_get_count(), before + 2);
        let numa: Vec<i32> = (before..before + 2)
            .filter_map(|i| sp.arena_from_index(i))
            .map(Arena::numa_node)
            .collect();
        // Node 1 modulo the nodes the OS reports.
        let nodes = i32::try_from(crate::prim::prim_numa_node_count()).expect("a count");
        assert_eq!(numa, [0, 1 % nodes]);
        assert_eq!(reserve_huge_os_pages(sp, 1, 0.5), Ok(1));
    }
}

/// The arena map prints without reading the pages' own fields.
#[test]
fn debug_show_arenas_prints() {
    let owner = TestSubproc::new();
    let (sp, a) = arena(&owner, 2, false, false);
    let c = arenas_alloc(sp, 3 * ARENA_SLICE_SIZE, true, false, Some(a), 0).expect("claim");
    debug_show_arenas(sp);
    c.release();
    debug_show_arenas(sp);
}

/// The arena entry points of `mimalloc.rs` act on the calling thread's
/// subprocess: an exclusive arena reserved there is found, contains its
/// heap's blocks, is shown and purged, and is not another subprocess's.
#[test]
#[cfg_attr(miri, ignore)] // reserves arenas of the minimum size
fn api_arenas_of_the_current_subprocess() {
    use crate::mimalloc;
    std::thread::spawn(|| {
        let id = mimalloc::subproc_new().expect("a subprocess");
        assert!(mimalloc::subproc_add_current_thread(id));
        let size = mimalloc::arena_min_size();
        let arena = mimalloc::reserve_os_memory_ex(size, true, false, true).expect("an arena");
        assert_ne!(arena, mimalloc::ARENA_ID_NONE);
        let (start, len) = mimalloc::arena_area(arena).expect("its area");
        assert!(len >= size && start.addr() % mimalloc::arena_min_alignment() == 0);
        assert!(mimalloc::arena_contains(arena, start.wrapping_add(len / 2)));
        assert!(!mimalloc::arena_contains(arena, start.wrapping_add(len)));
        assert!(!mimalloc::arena_contains(mimalloc::ARENA_ID_NONE, start));
        assert!(mimalloc::arena_max_object_size() > 0);
        // An id that names no arena makes no heap.
        let bogus = mimalloc::ArenaId::from_ptr(core::ptr::without_provenance(0x1000));
        assert!(mimalloc::heap_new_in_arena(bogus).is_none());
        let heap = mimalloc::heap_new_in_arena(arena).expect("a heap");
        // A small block: an arena of the minimum size has room for one
        // small page beside its info on every geometry.
        let p = heap.malloc(100);
        assert!(mimalloc::arena_contains(arena, p));
        assert!(mimalloc::reserve_os_memory(size, false, false).is_ok());
        assert_eq!(
            mimalloc::reserve_huge_os_pages_at_ex(0, 0, 0, false),
            Ok(mimalloc::ARENA_ID_NONE)
        );
        assert!(mimalloc::reserve_huge_os_pages_at(0, 0, 0).is_ok());
        assert!(mimalloc::reserve_huge_os_pages_interleave(0, 0, 0).is_ok());
        assert_eq!(mimalloc::reserve_huge_os_pages(0, 0.0), Ok(0));
        mimalloc::debug_show_arenas();
        mimalloc::arenas_purge();
        // The visit of this subprocess's main heap does not show it.
        let mut shown = false;
        assert!(mimalloc::heap_main_visit_blocks(true, |_, b, _| {
            shown |= b == p;
            true
        }));
        assert!(!shown);
        // SAFETY: a block of the test, freed once.
        unsafe { crate::alloc::free(p) };
        heap.delete();
        crate::theap::thread_done();
        // From the main subprocess, the arena is not found.
        std::thread::spawn(move || assert!(mimalloc::arena_area(arena).is_none()))
            .join()
            .unwrap();
        // SAFETY: no thread uses the subprocess any more.
        assert!(unsafe { mimalloc::subproc_destroy(id) });
    })
    .join()
    .unwrap();
}
