//! M8 hardening gates. The free-list-encoding assertions only mean something
//! in a `secure` build; the guarded-object and purge gates run in both.

use rs_alloc::alloc::{free, malloc, usable_size};
use rs_alloc::init;

#[test]
fn csprng_streams_differ_per_heap() {
    // Two heaps must not share a stream (keys would correlate).
    let h1 = init::create_heap(0, true, -1);
    let h2 = init::create_heap(0, true, -1);
    // SAFETY: heaps ours on this thread.
    unsafe {
        let a: Vec<usize> = (0..8)
            .map(|_| (*(*h1).heap.get()).rng.next_usize())
            .collect();
        let b: Vec<usize> = (0..8)
            .map(|_| (*(*h2).heap.get()).rng.next_usize())
            .collect();
        assert_ne!(a, b, "per-heap CSPRNG streams collided");
        init::heap_destroy(h1);
        init::heap_destroy(h2);
    }
}

/// Heaps given the same sampling seed start with equal countdowns and draw
/// different key streams.
#[test]
fn guarded_sample_seed_leaves_the_key_stream_alone() {
    let h1 = init::create_heap(0, true, -1);
    let h2 = init::create_heap(0, true, -1);
    // SAFETY: heaps ours on this thread.
    unsafe {
        let (a, b) = ((*h1).heap.get(), (*h2).heap.get());
        (*a).guarded_set_sample_rate(1000, 1234);
        (*b).guarded_set_sample_rate(1000, 1234);
        assert_eq!((*a).guarded_count, (*b).guarded_count);
        let ka: Vec<usize> = (0..8).map(|_| (*a).rng.next_usize()).collect();
        let kb: Vec<usize> = (0..8).map(|_| (*b).rng.next_usize()).collect();
        assert_ne!(ka, kb, "a sampling seed made two heaps' key streams equal");
        (*a).guarded_set_sample_rate(0, 0);
        (*b).guarded_set_sample_rate(0, 0);
        init::heap_destroy(h1);
        init::heap_destroy(h2);
    }
}

#[test]
fn free_list_survives_heavy_churn() {
    // Encoding must be transparent: same behaviour, secure or not.
    let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
    let mut state = 0x5EC0_0DE5_1234_5678u64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let iters = if cfg!(miri) { 500 } else { 50_000 };
    for i in 0..iters {
        if !live.is_empty() && (live.len() > 800 || rng() % 2 == 0) {
            let idx = (rng() as usize) % live.len();
            let (p, size, tag) = live.swap_remove(idx);
            // SAFETY: tracked live block.
            unsafe {
                assert_eq!(p.read(), tag);
                assert_eq!(p.add(size - 1).read(), tag);
                free(p);
            }
        } else {
            let size = 8 + (rng() as usize) % 3000;
            let p = malloc(size);
            assert!(!p.is_null());
            let tag = (i as u8) | 1;
            // SAFETY: fresh live block.
            unsafe {
                assert!(usable_size(p) >= size);
                p.write(tag);
                p.add(size - 1).write(tag);
            }
            live.push((p, size, tag));
        }
    }
    for (p, size, tag) in live.drain(..) {
        // SAFETY: tracked live blocks.
        unsafe {
            assert_eq!(p.read(), tag);
            assert_eq!(p.add(size - 1).read(), tag);
            free(p);
        }
    }
}

/// The first word is clear on allocation, including after a round of frees.
/// Clearing the link on both pop paths keeps it private and avoids a scan
/// caused by a retained link when the caller leaves the block untouched.
#[test]
#[cfg(feature = "secure")]
fn popped_block_keeps_no_link() {
    for round in 0..2 {
        let blocks: Vec<*mut u8> = (0..64).map(|_| malloc(48)).collect();
        for &p in &blocks {
            assert!(!p.is_null());
            // SAFETY: a live block of at least 48 bytes; the allocator wrote
            // its first word when it carved or freed it.
            let w = unsafe { p.cast::<usize>().read() };
            assert_eq!(w, 0, "round {round}: a popped block kept its link");
        }
        for p in blocks {
            // SAFETY: live blocks from `malloc`, freed once.
            unsafe { free(p) };
        }
    }
}

#[test]
#[cfg(not(miri))] // guard pages need real OS protection
fn guarded_objects_are_protected() {
    let h = init::create_heap(0, true, -1);
    // SAFETY: heap ours; guard every eligible object in [1, 64 KiB].
    unsafe {
        (*(*h).heap.get()).guarded_set_size_bound(1, 64 * 1024);
        (*(*h).heap.get()).guarded_set_sample_rate(1, 0x1234);
        let before = (*(*h).heap.get()).stats.guarded;
        let mut ps = Vec::new();
        for size in [64usize, 500, 4096, 20_000] {
            let p = rs_alloc::alloc::heap_malloc(h, size);
            assert!(!p.is_null());
            // The object is usable end to end...
            core::ptr::write_bytes(p, 0xA7, size);
            assert_eq!(p.read(), 0xA7);
            assert_eq!(p.add(size - 1).read(), 0xA7);
            // ...and its MAX_ALIGN_SIZE-rounded extent ends at the guard page.
            let obj = size.next_multiple_of(rs_alloc::types::MAX_ALIGN_SIZE);
            assert_eq!(
                (p.addr() + obj) % rs_alloc::os::page_size(),
                0,
                "guarded object not right-aligned against its guard page"
            );
            ps.push(p);
        }
        let after = (*(*h).heap.get()).stats.guarded;
        assert!(
            after - before >= 4,
            "guarded sampling did not fire: {before} → {after}"
        );
        for p in ps {
            free(p);
        }
        init::heap_destroy(h);
    }
}

/// A guarded object starts at a `MAX_ALIGN_SIZE` boundary and its usable
/// extent ends at the guard. Zeroed allocations clear that extent on reuse.
/// Natural-fit requests with stricter alignment skip sampling.
#[test]
#[cfg(not(miri))] // guard pages need real OS protection
fn guarded_objects_are_aligned_bounded_and_zeroed() {
    use rs_alloc::alloc::{
        expand, heap_malloc, heap_malloc_aligned_at, heap_realloc, heap_zalloc,
        heap_zalloc_aligned_at,
    };
    use rs_alloc::types::MAX_ALIGN_SIZE;
    let ps = rs_alloc::os::page_size();
    let h = init::create_heap(0, true, -1);
    // SAFETY: heap ours on this thread; every pointer is a live block of it.
    unsafe {
        let heap = (*h).heap.get();
        (*heap).guarded_set_size_bound(1, 64 * 1024);
        (*heap).guarded_set_sample_rate(1, 0);
        for size in [1usize, 13, 24, 100, 5000] {
            let before = (*heap).stats.guarded;
            let p = heap_malloc(h, size);
            assert!(!p.is_null());
            assert_eq!(
                (*heap).stats.guarded,
                before + 1,
                "malloc({size}) not guarded"
            );
            assert_eq!(
                p.addr() % MAX_ALIGN_SIZE,
                0,
                "guarded malloc({size}) = {p:?}"
            );
            let us = usable_size(p);
            assert!(
                us >= size && us < size + MAX_ALIGN_SIZE,
                "usable {us} for {size}"
            );
            assert_eq!(
                (p.addr() + us) % ps,
                0,
                "usable extent does not end at the guard"
            );
            assert_eq!(expand(p, us), p);
            assert!(expand(p, us + 1).is_null(), "expand past the guard");
            core::ptr::write_bytes(p, 0xEE, us);
            // A moving realloc copies the old usable extent.
            let q = heap_realloc(h, p, 70_000);
            assert!(!q.is_null());
            for i in 0..size {
                assert_eq!(q.add(i).read(), 0xEE, "realloc lost byte {i} of {size}");
            }
            free(q);
        }
        // Zeroed allocations on recycled guarded segments.
        for _ in 0..8 {
            let p = heap_malloc(h, 5000);
            core::ptr::write_bytes(p, 0xEE, 5000);
            free(p);
            // A non-zero offset takes the oversize path, which is sampled and
            // hands out an interior pointer.
            for (align, offset) in [(0usize, 0usize), (64, 8)] {
                let before = (*heap).stats.guarded;
                let z = if align == 0 {
                    heap_zalloc(h, 5000)
                } else {
                    heap_zalloc_aligned_at(h, 5000, align, offset)
                };
                assert!(!z.is_null());
                assert_eq!((*heap).stats.guarded, before + 1, "zalloc not guarded");
                if align != 0 {
                    assert_eq!((z.addr() + offset) % align, 0, "zalloc_aligned_at = {z:?}");
                }
                assert_eq!(
                    (z.addr() + usable_size(z)) % ps,
                    0,
                    "zeroed extent does not end at the guard"
                );
                for i in 0..usable_size(z) {
                    assert_eq!(z.add(i).read(), 0, "zeroed guarded block dirty at {i}");
                }
                core::ptr::write_bytes(z, 0xEE, 5000);
                free(z);
            }
        }
        // Natural-fit aligned requests keep their alignment; only those up to
        // `MAX_ALIGN_SIZE` are sampled.
        for (size, align) in [
            (24usize, 16usize),
            (100, 64),
            (1000, 32),
            (3000, 256),
            (4096, 4096),
        ] {
            let before = (*heap).stats.guarded;
            let p = heap_malloc_aligned_at(h, size, align, 0);
            assert!(!p.is_null());
            let sampled = u64::from(align <= MAX_ALIGN_SIZE);
            assert_eq!(
                (*heap).stats.guarded,
                before + sampled,
                "aligned({size}, {align}) sampling"
            );
            assert_eq!(p.addr() % align, 0, "aligned({size}, {align}) = {p:?}");
            assert!(usable_size(p) >= size);
            core::ptr::write_bytes(p, 0xEE, size);
            free(p);
        }
        (*heap).guarded_set_sample_rate(0, 0);
        init::heap_destroy(h);
    }
}

#[test]
fn purge_returns_memory() {
    // Retiring large spans must drive purges (the RSS lever). Counter-first:
    // a deterministic count, not a timing. Purging is opt-in in v1, so the
    // gate turns it on explicitly for this test.
    rs_alloc::options::set(15, 10); // purge_delay
    let before = rs_alloc::alloc::stats().purges;
    let mut ps = Vec::new();
    for _ in 0..24 {
        // A span big enough to purge: `span_free` only purges spans of
        // >= MEDIUM_PAGE_SLICES. Derived, because "600 KiB" encodes the
        // shipped geometry — under a different one it can land past
        // LARGE_OBJ_SIZE_MAX and become a huge segment, which is released
        // rather than purged.
        let span = rs_alloc::types::SEGMENT_SLICE_SIZE * rs_alloc::types::MEDIUM_PAGE_SLICES
            + rs_alloc::types::SEGMENT_SLICE_SIZE;
        let p = malloc(span);
        assert!(!p.is_null());
        // SAFETY: live block; touch to commit.
        unsafe { core::ptr::write_bytes(p, 1, span) };
        ps.push(p);
    }
    for p in ps {
        // SAFETY: tracked live blocks.
        unsafe { free(p) };
    }
    rs_alloc::alloc::collect(true);
    let after = rs_alloc::alloc::stats().purges;
    rs_alloc::options::set(15, -1); // restore the v1 default
    assert!(after > before, "no spans purged: {before} → {after}");
}
