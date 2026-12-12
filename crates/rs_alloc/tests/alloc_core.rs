//! Core allocator tests (direct API — no global_allocator here; that test
//! lives in rs_alloc_bench/tests/selfhost.rs).

use rs_alloc::tooling::geometry::ARENA_SLICE_SIZE;
use rs_alloc::tooling::mimalloc::{
    self as mi, LiveBlock, MiHeap, calloc, free, malloc, malloc_aligned, mallocn, realloc,
    usable_size, zalloc, zalloc_aligned,
};
use rs_alloc::tooling::page::{
    LARGE_MAX_OBJ_SIZE, MEDIUM_MAX_OBJ_SIZE, PADDING_SIZE, SMALL_SIZE_MAX,
};

/// `MI_SMALL_PAGE_SIZE`: a slice.
const SMALL_PAGE_SIZE: usize = ARENA_SLICE_SIZE;

/// A heap as a C program holds it (`mi_heap_t*`), until [`destroy`].
fn new_heap() -> &'static MiHeap {
    let p = mi::Heap::new().expect("heap").into_raw();
    // Exposed for `destroy`: freeing the heap reaches past the reference's
    // range.
    p.as_ptr().expose_provenance();
    // SAFETY: a heap just made; it lives until `destroy` takes it back.
    unsafe { p.as_ref() }
}

/// `mi_heap_destroy` of a heap of [`new_heap`].
///
/// # Safety
/// No block of the heap is used afterwards.
unsafe fn destroy(heap: &'static MiHeap) {
    // SAFETY: a heap of `new_heap`, taken back once; the caller's contract.
    unsafe {
        mi::Heap::from_raw(core::ptr::with_exposed_provenance_mut(
            core::ptr::from_ref(heap).addr(),
        ))
        .expect("a live heap")
        .destroy();
    }
}

/// The held block `p` (null: none).
///
/// # Safety
/// `p` is null or a live block of this allocator, held by the caller.
unsafe fn held(p: *mut u8) -> Option<LiveBlock> {
    // SAFETY: the caller's contract.
    unsafe { LiveBlock::from_raw(p) }
}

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
    // small page, medium page, huge page
    for size in [
        1,
        8,
        24,
        100,
        1024,
        4096,
        SMALL_SIZE_MAX,
        100 * 1024,
        MEDIUM_MAX_OBJ_SIZE,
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
    // free lists working), observed via an address coming back.
    // Pin the page with a live block: a page whose last block is freed may
    // be freed (its slices go back to the arena), so an unpinned page
    // legitimately never hands the same address back.
    let pin = malloc(64);
    // Under `secure` a freed block waits while its page is nearly full
    // (`MI_SECURE_REUSE_DELAY`), and the latest few are held back: free a
    // batch.
    let freed: Vec<*mut u8> = (0..64).map(|_| malloc(64)).collect();
    for &p in &freed {
        // SAFETY: live, freed once.
        unsafe { free(p) };
    }
    // Hold non-matching blocks so we drain toward a recycled one. Under
    // `secure` a page whose free list runs out is extended instead of
    // collected half the time, so the freed blocks can wait until the
    // page's whole capacity is in use: a page's worth of blocks bounds the
    // search in every build.
    let mut held = Vec::new();
    let mut seen = false;
    for _ in 0..=SMALL_PAGE_SIZE / 64 {
        let p = malloc(64);
        held.push(p);
        if freed.contains(&p) {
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
    // The allocation count is a statistic: debug builds and the `stats`
    // feature only.
    if rs_alloc::tooling::stats::MI_STAT > 0 {
        let s = rs_alloc::tooling::alloc::stats();
        assert!(s.allocs >= iters / 2);
    }
}

#[test]
fn aligned_at_offsets() {
    use rs_alloc::tooling::mimalloc::{malloc_aligned_at, zalloc_aligned_at};
    // (p + offset) % align == 0 across tiers: natural-fit, oversize-adjust
    // (interior pointer), huge pages, and huge placement.
    for (size, align, offset) in [
        (64usize, 64usize, 0usize),
        (100, 128, 8),
        (100, 128, 24),
        (1000, 4096, 16),
        (5000, 512, 128),
        (200 * 1024, 4096, 32),          // huge page, adjusted
        (100, 65536, 40),                // big align, small size
        (20 * 1024 * 1024, 1 << 20, 0),  // huge placement
        (20 * 1024 * 1024, 1 << 20, 64), // refused: offset with a huge alignment
    ] {
        // Upstream v3 refuses an offset with an alignment above
        // `MI_PAGE_MAX_OVERALLOC_ALIGN` (a slice).
        if align > ARENA_SLICE_SIZE && offset != 0 {
            assert!(malloc_aligned_at(size, align, offset).is_null());
            assert!(zalloc_aligned_at(size, align, offset).is_null());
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
            assert!(usable_size(p) >= size);
            p.write(0xEE);
            p.add(size - 1).write(0xDD);
            assert_eq!(p.read(), 0xEE);
            free(p); // interior-pointer recovery path
        }
        let z = zalloc_aligned_at(size.min(300_000), align, offset);
        assert!(!z.is_null());
        // SAFETY: live zeroed block.
        unsafe {
            assert_eq!((z as usize + offset) % align, 0);
            assert_eq!(z.read(), 0);
            assert_eq!(z.add(size.min(300_000) - 1).read(), 0);
            free(z);
        }
    }
}

#[test]
fn rezalloc_grows_zero() {
    use rs_alloc::tooling::mimalloc::{recalloc, rezalloc};
    let p = zalloc(100);
    // SAFETY: zalloc lineage maintained throughout; each pointer consumed once.
    unsafe {
        core::ptr::write_bytes(p, 0x11, 100);
        // Grow far: moved; prefix kept; tail reads zero to the new usable end.
        let p2 = rezalloc(held(p), 5000);
        assert!(!p2.is_null());
        for i in 0..100 {
            assert_eq!(p2.add(i).read(), 0x11, "prefix lost at {i}");
        }
        let us = usable_size(p2);
        assert_eq!(
            first_not(p2.add(100), us - 100, 0),
            None,
            "rezalloc tail not zero"
        );
        // recalloc overflow guard.
        assert!(recalloc(None, usize::MAX / 2, 3).is_null());
        free(p2);
    }
}

#[test]
fn align_storm() {
    use rs_alloc::tooling::mimalloc::malloc_aligned_at;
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

/// A huge block's usable size is the request padded to the OS good size
/// (upstream's `_mi_os_good_alloc_size` of a huge page's block), not the
/// slices the page reserves around it.
///
/// `realloc` copies `usable_size` bytes when it moves a block: a 33 MB block
/// reporting its whole reservation as usable would copy (and first-touch,
/// on both sides) more than the caller could have written.
#[test]
fn huge_usable_size_is_the_request_not_the_reservation() {
    // Under Miri a move costs per byte copied: the first huge
    // size only.
    let mbs: &[usize] = if cfg!(miri) { &[33] } else { &[33, 64] };
    for &mb in mbs {
        let size = mb << 20;
        assert!(
            size > LARGE_MAX_OBJ_SIZE,
            "{mb} MB must be a huge allocation"
        );
        let p = malloc(size);
        assert!(!p.is_null(), "malloc({size})");
        // SAFETY: fresh live block of ≥ size bytes; freed once below.
        unsafe {
            let us = usable_size(p);
            assert!(us >= size, "usable {us} < requested {size}");
            // With padding the usable size is the requested one.
            let want = if PADDING_SIZE != 0 {
                size
            } else {
                mi::good_size(size)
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
    // capped past the binned range (huge pages) instead of at 2 MiB.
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

/// The same through a first-class heap's realloc (`mi_heap_realloc`, the
/// route `Vec::new_in(&heap)` grows through).
#[test]
fn heap_realloc_keeps_every_byte_for_every_short_copy_length() {
    let h = new_heap();
    for len in 1..=160usize {
        // SAFETY: blocks are written and read within their sizes and die
        // with the heap.
        unsafe {
            let p = mi::heap_malloc(h, len);
            assert!(!p.is_null());
            for i in 0..len {
                p.add(i)
                    .write((i as u8).wrapping_mul(37).wrapping_add(len as u8));
            }
            let q = mi::heap_realloc(h, held(p), 2 * len + 200);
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
    unsafe { destroy(h) };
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
    use rs_alloc::tooling::mimalloc::{heap_malloc, heap_zalloc_aligned_at};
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
    let h = new_heap();
    // SAFETY: the blocks are live until `destroy`, and written within
    // their usable sizes.
    unsafe {
        let a = heap_malloc(h, 64);
        core::ptr::write_bytes(a, 0xA5, 64);
        let mut live: Vec<(*mut u8, usize)> = vec![(a, 64)];
        for _ in 0..8 {
            let p = heap_zalloc_aligned_at(h, 1, 64, 7);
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
                let q = heap_malloc(h, 64);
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
                let p = heap_zalloc_aligned_at(h, 24, 64, 7);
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
            let p = heap_zalloc_aligned_at(h, 24, 64, 7);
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
        destroy(h);
    }
}

/// `mi_heap_contains` and `mi_any_heap_contains` (upstream v3): an address
/// belongs to a heap when it lies in a page of the heap, through the page
/// map: a block's start and its interior, a huge block's far end, with or
/// without provenance. A block of another heap, of another thread's theap
/// of the main heap, or memory of no page, is not the heap's.
#[test]
fn heap_contains_follows_upstream() {
    let h = new_heap();
    let p = mi::heap_malloc(h, 64);
    let huge = mi::heap_malloc(h, LARGE_MAX_OBJ_SIZE + 64);
    let q = malloc(64);
    assert!(!p.is_null() && !huge.is_null() && !q.is_null());
    let r = std::thread::spawn(|| malloc(64).expose_provenance())
        .join()
        .unwrap();
    let r = core::ptr::with_exposed_provenance_mut::<u8>(r);
    let main = mi::heap_main();
    let on_stack = 0u8;
    // SAFETY: the probes are live blocks or addresses in them; the stack
    // variable is in no page.
    unsafe {
        for probe in [
            p,
            p.wrapping_add(1),
            huge,
            huge.wrapping_add(LARGE_MAX_OBJ_SIZE),
        ] {
            let bare = core::ptr::without_provenance::<u8>(probe.addr());
            assert!(mi::heap_contains(h, probe) && mi::heap_contains(h, bare));
            assert!(!mi::heap_contains(main, probe));
            assert!(mi::any_heap_contains(bare));
        }
        for other in [q, r] {
            assert!(!mi::heap_contains(h, other));
            assert!(mi::heap_contains(main, other));
        }
        assert!(!mi::heap_contains(h, &raw const on_stack));
        assert!(!mi::any_heap_contains(&raw const on_stack));
        free(r);
        free(q);
        free(huge);
        free(p);
        destroy(h);
    }
}

/// Fill a block, shrink it in place (by an eighth of its usable size at
/// most, upstream's `MI_REALLOC_SHRINK_FACTOR`), then grow it past its
/// usable size. The shrink keeps the usable size, so the block's content
/// is all of it: kept by the grow, which zeroes from the old usable size
/// to the new usable end (upstream v3; the bytes past the shrunk size are
/// the caller's, not zeroed).
#[test]
fn rezalloc_in_place_shrink_then_grow_zeroes_past_the_usable_size() {
    use rs_alloc::tooling::mimalloc::{rezalloc, rezalloc_aligned};
    for align in [1usize, 16] {
        // SAFETY: rezalloc starts with null. Each resize consumes the live
        // zero-initialized allocation, and only the final pointer is freed.
        unsafe {
            let p = rezalloc_aligned(None, 100, align);
            assert!(!p.is_null());
            let u = usable_size(p);
            core::ptr::write_bytes(p, 0xFF, u);
            let shrunk = u - u / 8;
            let q = if align == 1 {
                rezalloc(held(p), shrunk)
            } else {
                rezalloc_aligned(held(p), shrunk, align)
            };
            assert_eq!(q, p, "the shrink did not stay in place");
            let r = if align == 1 {
                rezalloc(held(q), u + 64)
            } else {
                rezalloc_aligned(held(q), u + 64, align)
            };
            assert!(!r.is_null() && r != q);
            for i in 0..u {
                assert_eq!(r.add(i).read(), 0xFF, "content lost at {i}");
            }
            for i in u..usable_size(r) {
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

/// A remote free through an interior pointer of a huge block must push the
/// block's start: on the owner's page while it lives or, after the owner's
/// exit, on the abandoned page. Each case runs in a child because a
/// misaligned link write aborts in debug builds.
#[cfg_attr(miri, ignore)] // spawns a child process
#[test]
fn huge_aligned_at_interior_pointer_frees_across_threads() {
    use rs_alloc::tooling::mimalloc::malloc_aligned_at;
    const SIZE: usize = 40 << 20;
    if let Ok(mode) = std::env::var(HUGE_INTERIOR_MARKER) {
        let addr = if mode == "owned" {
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
            // SAFETY: a live block of the exited thread's abandoned page,
            // freed once.
            unsafe { free(core::ptr::with_exposed_provenance_mut(addr)) };
            addr
        };
        assert_eq!((addr + 3) % 16, 0);
        assert_ne!(addr % 8, 0, "the block is not an odd interior pointer");
        mi::collect(true);
        std::process::exit(0);
    }
    for mode in ["owned", "abandoned"] {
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

/// `_mi_theap_realloc_zero`: `realloc(p, 0)` is a fresh zero-sized block
/// whose first byte is 0 (upstream issue #725), and `p` is freed. Its
/// aligned twin forwards small alignments to plain `realloc` and refuses a
/// bad one (`mi_theap_realloc_zero_aligned_at`).
#[test]
fn realloc_to_zero_and_aligned_follow_upstream() {
    use rs_alloc::tooling::mimalloc::{heap_realloc, realloc_aligned};
    // SAFETY: every pointer is a live block of this thread, freed once.
    unsafe {
        let p = malloc(32);
        p.write_bytes(0xFF, 32);
        let q = realloc(p, 0);
        assert!(!q.is_null() && q != p);
        assert_eq!(q.read(), 0);
        let h = new_heap();
        let p = mi::heap_malloc(h, 32);
        p.write_bytes(0xFF, 32);
        let r = heap_realloc(h, held(p), 0);
        assert!(!r.is_null() && r != p);
        assert_eq!(r.read(), 0);
        free(r);
        destroy(h);
        let s = realloc_aligned(held(q), 100, 8);
        assert!(!s.is_null());
        assert!(
            realloc_aligned(held(s), 200, 3).is_null(),
            "non-power-of-two alignment"
        );
        free(s);
    }
}

/// A reallocation that cannot be served returns null and leaves the block
/// live, its content intact; a move copies a prefix never written.
#[test]
fn a_failed_realloc_keeps_the_block() {
    use rs_alloc::tooling::mimalloc::{realloc_aligned_at, rezalloc};
    for size in [24usize, 5000, 300 * 1024] {
        let p = malloc(size);
        assert!(!p.is_null());
        // SAFETY: `p` is live with `size` bytes throughout; each realloc
        // fails, so it stays live, and it is freed once.
        unsafe {
            p.write_bytes(0x3C, size);
            assert!(realloc(p, usize::MAX / 2).is_null(), "realloc({size})");
            assert!(
                rezalloc(held(p), usize::MAX / 2).is_null(),
                "rezalloc({size})"
            );
            assert!(
                realloc_aligned_at(held(p), usize::MAX / 2, 64, 0).is_null(),
                "realloc_aligned_at({size})"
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
