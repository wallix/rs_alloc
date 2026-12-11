//! Core allocator tests (direct API — no global_allocator here; that test
//! lives in rs_alloc_bench/tests/selfhost.rs).

use rs_alloc::testing::alloc::{calloc, malloc, mallocn, realloc, zalloc};
use rs_alloc::testing::alloc_aligned::{malloc_aligned, zalloc_aligned};
use rs_alloc::testing::free::{free, usable_size};
use rs_alloc::testing::types::{MEDIUM_OBJ_SIZE_MAX, SMALL_PAGE_SIZE, SMALL_SIZE_MAX};

/// The offset of the first of the `n` bytes at `p` that is not `v`. One
/// slice comparison (a `memcmp`), so that Miri checks every byte at native
/// speed instead of interpreting a loop over them.
///
/// # Safety
/// `p` is valid for reads of `n` initialised bytes, none written meanwhile.
unsafe fn first_not(p: *const u8, n: usize, v: u8) -> Option<usize> {
    // SAFETY: per contract.
    let s = unsafe { core::slice::from_raw_parts(p, n) };
    if s == vec![v; n].as_slice() {
        None
    } else {
        s.iter().position(|&b| b != v)
    }
}

#[test]
fn malloc_free_roundtrip_all_regimes() {
    // small page, medium page, huge segment
    for size in [
        1,
        8,
        24,
        100,
        1024,
        4096,
        SMALL_SIZE_MAX,
        100 * 1024,
        MEDIUM_OBJ_SIZE_MAX,
        300 * 1024,
        33 * 1024 * 1024,
    ] {
        let p = malloc(size);
        assert!(!p.is_null(), "malloc({size})");
        // SAFETY: fresh live block of ≥ size bytes.
        unsafe {
            assert!(usable_size(p) >= size, "usable < size for {size}");
            p.write(1);
            p.add(size.saturating_sub(1)).write(2);
            free(p);
        }
    }
}

#[test]
fn malloc_zero_size_is_valid_unique() {
    let a = malloc(0);
    let b = malloc(0);
    assert!(!a.is_null() && !b.is_null());
    assert_ne!(a, b, "malloc(0) must return unique pointers");
    // SAFETY: both live, freed once.
    unsafe {
        free(a);
        free(b);
    }
}

#[test]
fn zalloc_is_zero_and_reuse_is_rezeroed() {
    for _ in 0..3 {
        let sizes = [16usize, 200, 1024, 8192, 200 * 1024];
        let ptrs: Vec<*mut u8> = sizes.iter().map(|&s| zalloc(s)).collect();
        for (&size, &p) in sizes.iter().zip(&ptrs) {
            assert!(!p.is_null());
            // SAFETY: live block of ≥ size bytes.
            unsafe {
                assert_eq!(first_not(p, size, 0), None, "zalloc({size}) non-zero");
                // Dirty it so the next round proves re-zeroing of recycled blocks.
                core::ptr::write_bytes(p, 0xFF, size);
                free(p);
            }
        }
    }
}

#[test]
fn calloc_overflow_returns_null() {
    assert!(calloc(usize::MAX / 2, 3).is_null());
    assert!(mallocn(usize::MAX, 2).is_null());
}

#[test]
fn block_reuse_same_size_class() {
    // Freeing then reallocating the same class must recycle memory (sharded
    // free lists working) — observed via the address coming back.
    // Pin the page with a live block: a page whose last block is
    // freed is RETIRED (its span returns to the segment), so an unpinned page
    // legitimately never hands the same address back.
    let pin = malloc(64);
    let p1 = malloc(64);
    // SAFETY: live then freed once.
    unsafe { free(p1) };
    // Hold non-matching blocks so we drain toward the recycled one. Under
    // `secure` a page whose free list runs out is extended instead of
    // collected half the time (`mi_find_free_page`), so the freed block can
    // wait until the page's whole capacity is in use: a page's worth of
    // blocks bounds the search in every build.
    let mut held = Vec::new();
    let mut seen = false;
    for _ in 0..=SMALL_PAGE_SIZE / 64 {
        let p = malloc(64);
        held.push(p);
        if p == p1 {
            seen = true;
            break;
        }
    }
    for p in held {
        // SAFETY: tracked live blocks.
        unsafe { free(p) };
    }
    // SAFETY: live block.
    unsafe { free(pin) };
    assert!(seen, "freed block never recycled — free lists broken");
}

#[test]
fn aligned_allocations() {
    for (size, align) in [
        (1usize, 16usize),
        (24, 16),
        (100, 32),
        (256, 256),
        (1000, 512),
        (5000, 4096),
        (100, 65536),
        (300_000, 4096),
        (1024, 1 << 20),
    ] {
        // Alignments are kept within SEGMENT_SIZE/2, an alignment a segment
        // can hold: 16 MiB on 64-bit and 2 MiB on 32-bit. Every case below
        // is under it.
        if align > rs_alloc::testing::types::SEGMENT_SIZE / 2 {
            continue;
        }
        let p = malloc_aligned(size, align);
        assert!(!p.is_null(), "malloc_aligned({size}, {align})");
        assert_eq!(p as usize % align, 0, "misaligned for ({size}, {align})");
        // SAFETY: live block of ≥ size bytes.
        unsafe {
            assert!(usable_size(p) >= size);
            p.write(3);
            free(p);
        }
        let z = zalloc_aligned(size, align);
        assert!(!z.is_null());
        assert_eq!(z as usize % align, 0);
        // SAFETY: live zeroed block.
        unsafe {
            assert_eq!(z.read(), 0);
            assert_eq!(z.add(size - 1).read(), 0);
            free(z);
        }
    }
}

#[test]
fn churn_sweep_randomized() {
    // Bounded random churn across the full size spectrum with content checks —
    // an in-process version of the trace replay's checks.
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
    // miri interprets every instruction — same shape, 200× smaller run.
    let iters: u64 = if cfg!(miri) { 1_000 } else { 200_000 };
    for i in 0..iters {
        if !live.is_empty() && (live.len() > 2000 || rng() % 100 < 47) {
            let idx = (rng() as usize) % live.len();
            let (p, size, tag) = live.swap_remove(idx);
            // SAFETY: tracked live block; verify canary then free.
            unsafe {
                assert_eq!(p.read(), tag, "canary head corrupted");
                assert_eq!(p.add(size - 1).read(), tag, "canary tail corrupted");
                free(p);
            }
        } else {
            let r = rng() % 1000;
            let size = if r < 800 {
                8 + (rng() as usize % 1016)
            } else if r < 980 {
                1024 + (rng() as usize % 15 * 1024)
            } else {
                16 * 1024 + (rng() as usize % (256 * 1024))
            }
            .max(1);
            let p = malloc(size);
            assert!(!p.is_null());
            let tag = (i as u8) | 1;
            // SAFETY: fresh live block of ≥ size bytes.
            unsafe {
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
    // Counters are process-global and tests run in parallel — a strict
    // allocs==frees leak check needs a single-test process (the replay gate
    // does it); here just assert the counters observed our work.
    //
    // DEBUG ONLY: `stats.allocs` is itself `#[cfg(debug_assertions)]` (see
    // `Heap::stat_alloc`), so in a release build it is never incremented and
    // stays 0 — the assertion would fail every time.
    #[cfg(debug_assertions)]
    {
        let s = rs_alloc::testing::alloc::stats();
        assert!(s.allocs >= iters / 2);
    }
}

#[test]
fn aligned_at_offsets() {
    use rs_alloc::testing::alloc_aligned::{malloc_aligned_at, zalloc_aligned_at};
    // (p + offset) % align == 0 across tiers: natural-fit, oversize-adjust
    // (interior pointer), large spans, and huge placement.
    for (size, align, offset) in [
        (64usize, 64usize, 0usize),
        (100, 128, 8),
        (100, 128, 24),
        (1000, 4096, 16),
        (5000, 512, 128),
        (200 * 1024, 4096, 32),          // large span, adjusted
        (100, 65536, 40),                // big align, small size
        (20 * 1024 * 1024, 1 << 20, 64), // huge placement
    ] {
        // Same ceiling as `aligned_allocations` above: SEGMENT_SIZE/2.
        if align > rs_alloc::testing::types::SEGMENT_SIZE / 2 {
            continue;
        }
        let p = malloc_aligned_at(size, align, offset);
        assert!(!p.is_null(), "malloc_aligned_at({size},{align},{offset})");
        assert_eq!(
            (p as usize + offset) % align,
            0,
            "constraint violated ({size},{align},{offset})"
        );
        // SAFETY: live block of ≥ size usable bytes from p.
        unsafe {
            assert!(rs_alloc::testing::free::usable_size(p) >= size);
            p.write(0xEE);
            p.add(size - 1).write(0xDD);
            assert_eq!(p.read(), 0xEE);
            rs_alloc::testing::free::free(p); // interior-pointer recovery path
        }
        let z = zalloc_aligned_at(size.min(300_000), align, offset);
        assert!(!z.is_null());
        // SAFETY: live zeroed block.
        unsafe {
            assert_eq!((z as usize + offset) % align, 0);
            assert_eq!(z.read(), 0);
            assert_eq!(z.add(size.min(300_000) - 1).read(), 0);
            rs_alloc::testing::free::free(z);
        }
    }
}

#[test]
fn rezalloc_grows_zero() {
    use rs_alloc::testing::alloc::{recalloc, rezalloc, zalloc};
    let p = zalloc(100);
    // SAFETY: zalloc lineage maintained throughout; each pointer consumed once.
    unsafe {
        core::ptr::write_bytes(p, 0x11, 100);
        // Grow far: moved; prefix kept; tail reads zero to the new usable end.
        let p2 = rezalloc(rs_alloc::testing::alloc::LiveBlock::from_raw(p), 5000);
        assert!(!p2.is_null());
        for i in 0..100 {
            assert_eq!(p2.add(i).read(), 0x11, "prefix lost at {i}");
        }
        let us = rs_alloc::testing::free::usable_size(p2);
        assert_eq!(
            first_not(p2.add(100), us - 100, 0),
            None,
            "rezalloc tail not zero"
        );
        // recalloc overflow guard.
        assert!(
            recalloc(
                rs_alloc::testing::alloc::LiveBlock::from_raw(core::ptr::null_mut()),
                usize::MAX / 2,
                3
            )
            .is_null()
        );
        rs_alloc::testing::free::free(p2);
    }
}

#[test]
fn align_storm() {
    use rs_alloc::testing::alloc_aligned::malloc_aligned_at;
    use rs_alloc::testing::free::{free, usable_size};
    // Randomized aligned churn with canaries — a fuzz-shaped gate.
    let mut state = 0xA11C_C0FF_EE55_EED5u64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let iters = if cfg!(miri) { 400 } else { 30_000 };
    let mut live: Vec<(*mut u8, usize, usize, usize, u8)> = Vec::new(); // p,size,align,offset,tag
    for i in 0..iters {
        if !live.is_empty() && (live.len() > 600 || rng() % 2 == 0) {
            let idx = (rng() as usize) % live.len();
            let (p, size, align, offset, tag) = live.swap_remove(idx);
            // SAFETY: tracked live block.
            unsafe {
                assert_eq!((p as usize + offset) % align, 0);
                assert_eq!(p.read(), tag);
                assert_eq!(p.add(size - 1).read(), tag);
                free(p);
            }
        } else {
            let size = 1 + (rng() as usize) % 20_000;
            let align = 1usize << (3 + (rng() as usize) % 12); // 8..16 KiB
            let offset = if rng() % 3 == 0 {
                (rng() as usize) % 256
            } else {
                0
            };
            let p = malloc_aligned_at(size, align, offset);
            assert!(!p.is_null());
            let tag = (i as u8) | 1;
            // SAFETY: fresh live block; usable ≥ size from p.
            unsafe {
                assert!(usable_size(p) >= size);
                p.write(tag);
                p.add(size - 1).write(tag);
            }
            live.push((p, size, align, offset, tag));
        }
    }
    for (p, size, align, offset, tag) in live.drain(..) {
        // SAFETY: tracked live blocks.
        unsafe {
            assert_eq!((p as usize + offset) % align, 0);
            assert_eq!(p.read(), tag);
            assert_eq!(p.add(size - 1).read(), tag);
            free(p);
        }
    }
}

/// A huge block's usable size is the OS good size of the request in whole
/// slices (upstream's `psize`), not the chunk-rounded reservation it lives
/// in.
///
/// `realloc` copies `usable_size` bytes when it moves a block: a 33 MB block
/// reporting the whole 64 MiB chunk pair as usable would copy (and
/// first-touch, on both sides) twice what the caller wrote. The reservation
/// is unchanged; only what is REPORTED, and therefore what is copied and what
/// `zalloc` zeroes on a recycled chunk.
#[test]
fn huge_usable_size_is_the_request_not_the_reservation() {
    use rs_alloc::testing::types::{MI_PADDING, SEGMENT_SIZE, SEGMENT_SLICE_SIZE};
    // Under Miri a move costs per byte copied: the first huge
    // size only.
    let mbs: &[usize] = if cfg!(miri) { &[33] } else { &[33, 64] };
    for &mb in mbs {
        let size = mb << 20;
        assert!(size > SEGMENT_SIZE, "{mb} MB must be a huge allocation");
        let p = malloc(size);
        assert!(!p.is_null(), "malloc({size})");
        // SAFETY: fresh live block of ≥ size bytes; freed once below.
        unsafe {
            let us = usable_size(p);
            assert!(us >= size, "usable {us} < requested {size}");
            // With padding the usable size is the requested one.
            let want = if MI_PADDING {
                size
            } else {
                rs_alloc::testing::os::os_good_alloc_size(size).next_multiple_of(SEGMENT_SLICE_SIZE)
            };
            assert_eq!(us, want, "usable size of a {mb} MB block");
            // The bytes a move preserves are exactly the ones the caller
            // could have written: fill the whole usable extent, grow past
            // the reservation, and check the prefix survived.
            p.write(0xA5);
            p.add(us - 1).write(0x5A);
            let np = realloc(p, 2 * size);
            assert!(!np.is_null(), "realloc({size} -> {})", 2 * size);
            assert_eq!(np.read(), 0xA5);
            assert_eq!(np.add(us - 1).read(), 0x5A);
            assert!(usable_size(np) >= 2 * size);
            free(np);
        }
    }
}

#[test]
fn realloc_storm() {
    // Seeded randomized realloc churn with content verification — a
    // fuzz-shaped gate (the cargo-fuzz targets extend it).
    let mut state = 0xC0FF_EE00_D15E_A5E5u64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // Under Miri a move costs per byte copied: fewer rounds, and growth
    // capped past the medium range (large spans) instead of at 2 MiB.
    let (iters, max): (u64, usize) = if cfg!(miri) {
        (500, 1 << 18)
    } else {
        (60_000, 1 << 21)
    };
    let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
    for i in 0..iters {
        match rng() % 10 {
            // realloc a random live block
            0..=3 if !live.is_empty() => {
                let idx = (rng() as usize) % live.len();
                let (p, size, tag) = live[idx];
                let grow = rng() % 3 != 0;
                let newsize = if grow {
                    (size * 2 + rng() as usize % 512).min(max)
                } else {
                    (size / 3).max(1)
                };
                // SAFETY: tracked live block; prefix checked below.
                unsafe {
                    let np = realloc(p, newsize);
                    assert!(!np.is_null());
                    for j in 0..size.min(newsize).min(64) {
                        assert_eq!(np.add(j).read(), tag, "storm: prefix lost at {j}");
                    }
                    let ntag = (i as u8) | 1;
                    core::ptr::write_bytes(np, ntag, newsize);
                    live[idx] = (np, newsize, ntag);
                }
            }
            // free
            4..=6 if !live.is_empty() => {
                let idx = (rng() as usize) % live.len();
                let (p, size, tag) = live.swap_remove(idx);
                // SAFETY: tracked live block.
                unsafe {
                    assert_eq!(p.read(), tag);
                    assert_eq!(p.add(size - 1).read(), tag);
                    free(p);
                }
            }
            // alloc
            _ => {
                if live.len() > 1200 {
                    continue;
                }
                let size = 1 + (rng() as usize) % 100_000;
                let p = malloc(size);
                assert!(!p.is_null());
                let tag = (i as u8) | 1;
                // SAFETY: fresh live block.
                unsafe { core::ptr::write_bytes(p, tag, size) };
                live.push((p, size, tag));
            }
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

/// Every copy length a moving `realloc` makes in line (up to 128 bytes, the
/// leaf's ladder and its 65..=128 arm) and the first lengths past it keep
/// every byte, growing and shrinking, with a pattern that differs per byte so
/// a copy that overlaps wrongly or stops short is seen.
#[test]
fn realloc_keeps_every_byte_for_every_short_copy_length() {
    for len in 1..=160usize {
        // SAFETY: each block is written within the size it was allocated
        // with, read within the size realloc kept, and freed once.
        unsafe {
            let p = malloc(len);
            assert!(!p.is_null());
            for i in 0..len {
                p.add(i)
                    .write((i as u8).wrapping_mul(31).wrapping_add(len as u8));
            }
            // Growth: the whole old block is the copy.
            let q = realloc(p, 2 * len + 200);
            assert!(!q.is_null());
            for i in 0..len {
                assert_eq!(
                    q.add(i).read(),
                    (i as u8).wrapping_mul(31).wrapping_add(len as u8),
                    "grow from {len}: byte {i}"
                );
            }
            // Shrink below half: the new size is the copy.
            let keep = len.div_ceil(4);
            let r = realloc(q, keep);
            assert!(!r.is_null());
            for i in 0..keep {
                assert_eq!(
                    r.add(i).read(),
                    (i as u8).wrapping_mul(31).wrapping_add(len as u8),
                    "shrink from {len} to {keep}: byte {i}"
                );
            }
            free(r);
        }
    }
}

/// The same through a first-class heap's realloc (`heap_realloc_fast`, the
/// route `Vec::new_in(&heap)` grows through), which has a leaf of its own.
#[test]
fn heap_realloc_keeps_every_byte_for_every_short_copy_length() {
    let h = rs_alloc::testing::init::create_heap(0, true, 0);
    for len in 1..=160usize {
        // SAFETY: the heap is this thread's; blocks are written and read
        // within their sizes and die with the heap.
        unsafe {
            let p =
                rs_alloc::testing::alloc::heap_malloc(rs_alloc::testing::alloc::heap_of(h), len);
            assert!(!p.is_null());
            for i in 0..len {
                p.add(i)
                    .write((i as u8).wrapping_mul(37).wrapping_add(len as u8));
            }
            let q = rs_alloc::testing::alloc::heap_realloc_fast(
                rs_alloc::testing::alloc::heap_of(h),
                rs_alloc::testing::alloc::LiveBlock::from_raw(
                    core::ptr::NonNull::new(p).expect("live").as_ptr(),
                )
                .unwrap(),
                2 * len + 200,
            );
            assert!(!q.is_null());
            for i in 0..len {
                assert_eq!(
                    q.add(i).read(),
                    (i as u8).wrapping_mul(37).wrapping_add(len as u8),
                    "heap grow from {len}: byte {i}"
                );
            }
        }
    }
    // SAFETY: nothing of the heap is used after this.
    unsafe { rs_alloc::testing::init::heap_destroy(h) };
}

const SHORT_TAIL_MARKER: &str = "RS_ALLOC_ZALLOC_ALIGNED_AT_SHORT_TAIL_CHILD";

/// Check that the seven-byte tail is zero, live blocks are disjoint, the
/// neighbour keeps its contents, and a reused block is zeroed again. A
/// corrupt free-list link can crash the allocator, so the parent checks the
/// child process's exit status.
// Miri cannot spawn the child (see `tests/double_free.rs`).
#[cfg_attr(miri, ignore)]
#[test]
fn zalloc_aligned_at_short_tail_stays_in_its_block() {
    use rs_alloc::testing::alloc::heap_malloc;
    use rs_alloc::testing::alloc_aligned::heap_zalloc_aligned_at;
    if std::env::var(SHORT_TAIL_MARKER).is_err() {
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .env(SHORT_TAIL_MARKER, "1")
            .args(["--exact", "zalloc_aligned_at_short_tail_stays_in_its_block"])
            .output()
            .expect("spawn child");
        assert!(
            out.status.success(),
            "child failed ({}):\n{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let h = rs_alloc::testing::init::create_heap(0, true, 0);
    // SAFETY: this test assumes heap creation and the first allocation succeed.
    // This thread owns the heap and holds the blocks live until heap_destroy.
    unsafe {
        let a = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 64);
        core::ptr::write_bytes(a, 0xA5, 64);
        let mut live: Vec<(*mut u8, usize)> = vec![(a, 64)];
        for _ in 0..8 {
            let p = heap_zalloc_aligned_at(rs_alloc::testing::alloc::heap_of(h), 1, 64, 7);
            assert!(!p.is_null());
            assert_eq!((p.addr() + 7) % 64, 0);
            let us = usable_size(p);
            assert!(us >= 1);
            for i in 0..us {
                assert_eq!(p.add(i).read(), 0, "zalloc_aligned_at not zero at {i}");
            }
            core::ptr::write_bytes(p, 0x5A, us);
            live.push((p, us));
            for _ in 0..32 {
                let q = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 64);
                assert!(!q.is_null());
                core::ptr::write_bytes(q, 0x3C, 64);
                live.push((q, 64));
            }
        }
        live.sort_by_key(|&(p, _)| p.addr());
        for w in live.windows(2) {
            assert!(
                w[0].0.addr() + w[0].1 <= w[1].0.addr(),
                "{:?}+{} overlaps {:?}",
                w[0].0,
                w[0].1,
                w[1].0
            );
        }
        for i in 0..64 {
            assert_eq!(a.add(i).read(), 0xA5, "a live neighbour changed at {i}");
        }
        // Blocks that were written and freed come back zeroed as well.
        let dirty: Vec<*mut u8> = (0..64)
            .map(|_| {
                let p = heap_zalloc_aligned_at(rs_alloc::testing::alloc::heap_of(h), 24, 64, 7);
                assert!(!p.is_null());
                core::ptr::write_bytes(p, 0x5A, usable_size(p));
                p
            })
            .collect();
        for &p in &dirty {
            free(p);
        }
        let mut reused = 0;
        for _ in 0..4096 {
            let p = heap_zalloc_aligned_at(rs_alloc::testing::alloc::heap_of(h), 24, 64, 7);
            assert!(!p.is_null());
            reused += usize::from(dirty.contains(&p));
            for i in 0..usable_size(p) {
                assert_eq!(p.add(i).read(), 0, "a reused block is not zero at {i}");
            }
        }
        assert!(
            reused > 0,
            "precondition: no freed block was handed out again"
        );
        rs_alloc::testing::init::heap_destroy(h);
    }
}

/// `mi_heap_check_owned` takes only word-aligned pointers inside a page's
/// carved blocks (`[start, start + capacity * block_size)`), and
/// `mi_check_owned` asks the default heap only.
#[test]
fn check_owned_follows_upstream() {
    use rs_alloc::testing::alloc::heap_malloc;
    use rs_alloc::testing::free::free;
    use rs_alloc::testing::heap::{check_owned, heap_check_owned, heap_contains_block};
    let h = rs_alloc::testing::init::create_heap(0, true, 0);
    // SAFETY: this thread owns the heap; probes are used only for queries.
    unsafe {
        let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 64);
        assert!(heap_contains_block(rs_alloc::testing::alloc::heap_of(h), p));
        assert!(heap_check_owned(rs_alloc::testing::alloc::heap_of(h), p));
        assert!(
            !heap_check_owned(rs_alloc::testing::alloc::heap_of(h), p.add(1)),
            "unaligned pointer owned"
        );
        // Past the carved blocks of a fresh page, still in its area. An
        // extend carves at most 4 KiB or `MI_MIN_EXTEND` blocks, so some
        // class's first page has an uncarved tail.
        let mut probed = false;
        for size in [64, 1024, 4096, 16 * 1024] {
            let b = heap_malloc(rs_alloc::testing::alloc::heap_of(h), size);
            let pg = rs_alloc::testing::segment::segment_page_of(
                rs_alloc::testing::segment::ptr_segment(b),
                b,
            );
            let (area, cap, res, bsize) = (
                (*pg).area,
                (*pg).capacity as usize,
                (*pg).reserved as usize,
                (*pg).block_size,
            );
            if cap < res {
                assert!(!heap_check_owned(
                    rs_alloc::testing::alloc::heap_of(h),
                    area.add(cap * bsize)
                ));
                probed = true;
            }
            free(b);
        }
        assert!(probed, "no page with an uncarved tail");
        // A block of another heap of this thread is not the default heap's.
        assert!(!check_owned(p));
        let q = rs_alloc::testing::alloc::malloc(64);
        assert!(check_owned(q));
        assert!(!heap_contains_block(
            rs_alloc::testing::alloc::heap_of(h),
            q
        ));
        // Another thread's block is never this heap's.
        let r = std::thread::spawn(|| rs_alloc::testing::alloc::malloc(64).expose_provenance())
            .join()
            .unwrap();
        let r = core::ptr::with_exposed_provenance_mut::<u8>(r);
        assert!(!check_owned(r));
        free(r);
        free(q);
        free(p);
        rs_alloc::testing::init::heap_destroy(h);
    }
}

/// The heap owns the returned blocks. Normal and Huge headers and uncarved
/// normal slices have no owning page.
#[test]
fn heap_check_owned_rejects_header_and_uncarved_slices() {
    use rs_alloc::testing::alloc::heap_malloc;
    use rs_alloc::testing::free::free;
    use rs_alloc::testing::heap::{heap_check_owned, heap_contains_block};
    use rs_alloc::testing::segment::ptr_segment;
    use rs_alloc::testing::types::{LARGE_OBJ_SIZE_MAX, SEGMENT_SIZE, SEGMENT_SLICE_SIZE};
    let h = rs_alloc::testing::init::create_heap(0, true, 0);
    // SAFETY: this thread owns the heap and uses the probe addresses only
    // for ownership queries.
    unsafe {
        let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 100);
        assert!(heap_check_owned(rs_alloc::testing::alloc::heap_of(h), p));
        let seg = ptr_segment(p).addr();
        for probe in [
            seg + 8,
            seg + SEGMENT_SLICE_SIZE - 1,
            seg + SEGMENT_SIZE - 8,
        ] {
            assert!(
                !heap_check_owned(rs_alloc::testing::alloc::heap_of(h), p.with_addr(probe)),
                "{probe:#x} (segment {seg:#x}) claimed owned"
            );
            assert!(
                !heap_contains_block(rs_alloc::testing::alloc::heap_of(h), p.with_addr(probe)),
                "{probe:#x} (segment {seg:#x}) claimed contained"
            );
        }
        let q = heap_malloc(rs_alloc::testing::alloc::heap_of(h), LARGE_OBJ_SIZE_MAX + 1);
        assert!(!q.is_null());
        assert!(heap_check_owned(rs_alloc::testing::alloc::heap_of(h), q));
        let hseg = ptr_segment(q).addr();
        assert!(
            !heap_check_owned(rs_alloc::testing::alloc::heap_of(h), q.with_addr(hseg + 8)),
            "huge segment {hseg:#x} header claimed owned"
        );
        // No area bound here: only the slice range of `owned_page_of` keeps
        // the header of a huge segment from its one page.
        assert!(
            !heap_contains_block(rs_alloc::testing::alloc::heap_of(h), q.with_addr(hseg + 8)),
            "huge segment {hseg:#x} header claimed contained"
        );
        free(q);
        rs_alloc::testing::init::heap_destroy(h);
    }
}

/// A free span's interior owner-table entries are left as they were (as
/// upstream's `slice_offset`): one can name a live page that now starts the
/// span. Ownership is the page's slice range, not that entry.
#[test]
fn heap_contains_block_ignores_a_stale_owner_entry() {
    use rs_alloc::testing::alloc::heap_malloc;
    use rs_alloc::testing::free::free;
    use rs_alloc::testing::heap::heap_contains_block;
    use rs_alloc::testing::segment::{ptr_segment, segment_page_of};
    use rs_alloc::testing::types::SEGMENT_SLICE_SIZE;
    let h = rs_alloc::testing::init::create_heap(0, true, 0);
    // SAFETY: this thread owns the heap; the probe is used only for queries
    // and for the owner-table read of a live segment.
    unsafe {
        // A 10-slice large page, freed: its span becomes the start of a free
        // span. A 3-slice page then takes the start of that span. `keep`
        // keeps the segment from being released in between.
        let keep = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 64);
        let big = heap_malloc(
            rs_alloc::testing::alloc::heap_of(h),
            9 * SEGMENT_SLICE_SIZE + 4096,
        );
        assert!(!big.is_null());
        let seg = ptr_segment(big);
        assert_eq!(ptr_segment(keep), seg);
        free(big);
        let small = heap_malloc(
            rs_alloc::testing::alloc::heap_of(h),
            2 * SEGMENT_SLICE_SIZE + 4096,
        );
        assert!(!small.is_null());
        assert_eq!(ptr_segment(small), seg);
        let probe = small.with_addr(small.addr() + 6 * SEGMENT_SLICE_SIZE);
        assert!(heap_contains_block(
            rs_alloc::testing::alloc::heap_of(h),
            small
        ));
        if !cfg!(feature = "secure") && small == big {
            // The entry of the probe still names the old span's slot.
            assert_eq!(segment_page_of(seg, probe), segment_page_of(seg, small));
        }
        assert!(
            !heap_contains_block(rs_alloc::testing::alloc::heap_of(h), probe),
            "an address of a free span is claimed through a stale entry"
        );
        free(small);
        free(keep);
        rs_alloc::testing::init::heap_destroy(h);
    }
}

/// Queries accept addresses without provenance, including interior addresses
/// beyond the first segment-sized window of a huge allocation.
#[test]
fn owned_page_uses_only_the_probe_address() {
    use rs_alloc::testing::alloc::heap_malloc;
    use rs_alloc::testing::heap::{heap_check_owned, heap_contains_block};
    use rs_alloc::testing::types::SEGMENT_SIZE;

    let heap = rs_alloc::testing::init::create_heap(0, true, 0);
    // SAFETY: the owner holds both blocks through all queries and destroys
    // the heap once. No memory is accessed through the probes.
    unsafe {
        let small = heap_malloc(rs_alloc::testing::alloc::heap_of(heap), 64);
        let huge = heap_malloc(rs_alloc::testing::alloc::heap_of(heap), SEGMENT_SIZE + 64);
        assert!(!small.is_null() && !huge.is_null());
        for addr in [small.addr(), huge.addr() + SEGMENT_SIZE] {
            let probe = core::ptr::without_provenance(addr);
            assert!(heap_contains_block(
                rs_alloc::testing::alloc::heap_of(heap),
                probe
            ));
            assert!(heap_check_owned(
                rs_alloc::testing::alloc::heap_of(heap),
                probe
            ));
        }
        rs_alloc::testing::init::heap_destroy(heap);
    }
}

/// Fill 100 bytes, shrink to 60 in place, then grow to 110. The first 60
/// bytes keep the fill. From offset 60 to the usable end, every byte is zero.
#[test]
fn rezalloc_in_place_shrink_then_grow_reads_zero() {
    use rs_alloc::testing::alloc::rezalloc;
    use rs_alloc::testing::alloc_aligned::rezalloc_aligned;
    for align in [1usize, 16] {
        // SAFETY: rezalloc starts with null. Each resize consumes the live
        // zero-initialized allocation, and only the final pointer is freed.
        unsafe {
            let p = rezalloc_aligned(
                rs_alloc::testing::alloc::LiveBlock::from_raw(core::ptr::null_mut()),
                100,
                align,
            );
            assert!(!p.is_null());
            core::ptr::write_bytes(p, 0xFF, 100);
            let q = if align == 1 {
                rezalloc(rs_alloc::testing::alloc::LiveBlock::from_raw(p), 60)
            } else {
                rezalloc_aligned(rs_alloc::testing::alloc::LiveBlock::from_raw(p), 60, align)
            };
            assert_eq!(q, p, "the shrink did not stay in place");
            let r = if align == 1 {
                rezalloc(rs_alloc::testing::alloc::LiveBlock::from_raw(q), 110)
            } else {
                rezalloc_aligned(rs_alloc::testing::alloc::LiveBlock::from_raw(q), 110, align)
            };
            assert!(!r.is_null());
            for i in 0..60 {
                assert_eq!(r.add(i).read(), 0xFF, "prefix lost at {i}");
            }
            for i in 60..usable_size(r) {
                assert_eq!(
                    r.add(i).read(),
                    0,
                    "rezalloc tail not zero at {i} (align {align})"
                );
            }
            free(r);
        }
    }
}

const HUGE_INTERIOR_MARKER: &str = "RS_ALLOC_HUGE_INTERIOR_REMOTE_CHILD";

/// A remote free through `area + 13` must link the block start on the owner's
/// delayed list or, after owner exit, on the abandoned page's list. Each case
/// runs in a child because a misaligned link write aborts in debug builds.
#[cfg_attr(miri, ignore)] // spawns a child process
#[test]
fn huge_aligned_at_interior_pointer_frees_across_threads() {
    use rs_alloc::testing::alloc_aligned::malloc_aligned_at;
    const SIZE: usize = 40 << 20;
    if let Ok(mode) = std::env::var(HUGE_INTERIOR_MARKER) {
        let addr = if mode == "delayed" {
            let p = malloc_aligned_at(SIZE, 16, 3);
            assert!(!p.is_null());
            let addr = p.expose_provenance();
            std::thread::spawn(move || {
                // SAFETY: a live block of the parent thread's heap, freed once.
                unsafe { free(core::ptr::with_exposed_provenance_mut(addr)) };
            })
            .join()
            .expect("remote free thread");
            addr
        } else {
            let addr = std::thread::spawn(|| {
                let p = malloc_aligned_at(SIZE, 16, 3);
                assert!(!p.is_null());
                p.expose_provenance()
            })
            .join()
            .expect("allocating thread");
            // SAFETY: a live block of the exited thread's abandoned heap,
            // freed once.
            unsafe { free(core::ptr::with_exposed_provenance_mut(addr)) };
            addr
        };
        assert_eq!((addr + 3) % 16, 0);
        assert_ne!(addr % 8, 0, "the block is not an odd interior pointer");
        rs_alloc::testing::heap::collect(true);
        std::process::exit(0);
    }
    for mode in ["delayed", "never"] {
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .env(HUGE_INTERIOR_MARKER, mode)
            .args([
                "--exact",
                "huge_aligned_at_interior_pointer_frees_across_threads",
            ])
            .output()
            .expect("spawn child");
        assert!(
            out.status.success(),
            "[{mode}] child failed ({}):\n{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// `_mi_heap_realloc_zero`: `realloc(p, 0)` is a fresh zero-sized block whose
/// first byte is 0 (upstream issue #725), and `p` is freed. Its aligned twin forwards
/// small alignments to plain `realloc` and refuses a bad one
/// (`mi_heap_realloc_zero_aligned_at`).
#[test]
fn realloc_to_zero_and_aligned_follow_upstream() {
    use rs_alloc::testing::alloc::{heap_malloc, heap_realloc, malloc, realloc};
    use rs_alloc::testing::alloc_aligned::realloc_aligned;
    use rs_alloc::testing::free::free;
    // SAFETY: every pointer is a live block of this thread, freed once.
    unsafe {
        let p = malloc(32);
        p.write_bytes(0xFF, 32);
        let q = realloc(p, 0);
        assert!(!q.is_null() && q != p);
        assert_eq!(q.read(), 0);
        let h = rs_alloc::testing::init::create_heap(0, false, 0);
        let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 32);
        p.write_bytes(0xFF, 32);
        let r = heap_realloc(
            rs_alloc::testing::alloc::heap_of(h),
            rs_alloc::testing::alloc::LiveBlock::from_raw(p),
            0,
        );
        assert!(!r.is_null() && r != p);
        assert_eq!(r.read(), 0);
        free(r);
        rs_alloc::testing::init::heap_delete(h);
        let s = realloc_aligned(rs_alloc::testing::alloc::LiveBlock::from_raw(q), 100, 8);
        assert!(!s.is_null());
        assert!(
            realloc_aligned(rs_alloc::testing::alloc::LiveBlock::from_raw(s), 200, 3).is_null(),
            "non-power-of-two alignment"
        );
        free(s);
    }
}

/// `MI_DEBUG_UNINIT` on allocation, in a build at `MI_DEBUG` > 0: every
/// usable byte of a block that was not asked zeroed, a huge one excepted.
#[test]
fn debug_fill_marks_fresh_blocks() {
    use rs_alloc::testing::types::{DEBUG_UNINIT, MI_DEBUG_FILL};
    if !MI_DEBUG_FILL {
        return;
    }
    for size in [1usize, 40, 1000, SMALL_SIZE_MAX, MEDIUM_OBJ_SIZE_MAX - 64] {
        for _ in 0..2 {
            let p = malloc(size);
            assert!(!p.is_null());
            // SAFETY: a live block of `usable_size` initialised bytes.
            unsafe {
                let n = usable_size(p);
                assert!(n >= size);
                assert_eq!(first_not(p, n, DEBUG_UNINIT), None, "size {size}");
                // Dirty it: the next round's block is filled again.
                core::ptr::write_bytes(p, 0x11, n);
                free(p);
            }
        }
        let z = zalloc(size);
        // SAFETY: a live zeroed block.
        unsafe {
            assert_eq!(first_not(z, usable_size(z), 0), None, "zalloc({size})");
            free(z);
        }
    }
}

/// `MI_DEBUG_FREED` on free: the block reads 0xDF past its link word, as
/// upstream's test-api-fill checks it. A neighbour keeps the page live.
#[test]
#[cfg_attr(miri, ignore)] // reads a freed block
fn debug_fill_marks_freed_blocks() {
    use rs_alloc::testing::types::{DEBUG_FREED, MI_DEBUG_FILL};
    if !MI_DEBUG_FILL {
        return;
    }
    // Binned sizes: a freed span of its own may be decommitted.
    for size in [40usize, 1000] {
        let keep = malloc(size);
        let p = malloc(size);
        assert!(!keep.is_null() && !p.is_null());
        // SAFETY: `p` is freed once; its page stays mapped while `keep`
        // lives, and the read is of memory the allocator filled.
        unsafe {
            core::ptr::write_bytes(p, 0x11, size);
            free(p);
            for i in size_of::<usize>()..size {
                assert_eq!(
                    p.add(i).read_volatile(),
                    DEBUG_FREED,
                    "size {size}, byte {i}"
                );
            }
            free(keep);
        }
    }
}

/// A reallocation that cannot be served returns null and leaves the block
/// live, its content intact; a move copies a prefix never written.
#[test]
fn a_failed_realloc_keeps_the_block() {
    use rs_alloc::testing::alloc::rezalloc;
    use rs_alloc::testing::alloc_aligned::realloc_aligned_at;
    for size in [24usize, 5000, 300 * 1024] {
        let p = malloc(size);
        assert!(!p.is_null());
        // SAFETY: `p` is live with `size` bytes throughout; each realloc
        // fails, so it stays live, and it is freed once.
        unsafe {
            p.write_bytes(0x3C, size);
            assert!(realloc(p, usize::MAX / 2).is_null(), "realloc({size})");
            assert!(
                rezalloc(
                    rs_alloc::testing::alloc::LiveBlock::from_raw(p),
                    usize::MAX / 2
                )
                .is_null(),
                "rezalloc(rs_alloc::testing::alloc::LiveBlock::from_raw({size}))"
            );
            assert!(
                realloc_aligned_at(
                    rs_alloc::testing::alloc::LiveBlock::from_raw(p),
                    usize::MAX / 2,
                    64,
                    0
                )
                .is_null(),
                "realloc_aligned_at(rs_alloc::testing::alloc::LiveBlock::from_raw({size}))"
            );
            assert_eq!(first_not(p, size, 0x3C), None, "{size}: content changed");
            free(p);
        }
        // An unwritten block moves: only the moved-to size is checked.
        let q = malloc(size);
        // SAFETY: live, moved once, the result freed once.
        unsafe {
            let r = realloc(q, 4 * size);
            assert!(!r.is_null() && usable_size(r) >= 4 * size);
            free(r);
        }
    }
}
