//! Hardening gates. The free-list-encoding assertions only mean something
//! in a `secure` build; the purge gates run in both, the guarded-object ones
//! wherever `MI_GUARDED` is on (a debug build, or the `guarded` feature).

use rs_alloc::testing::alloc::malloc;
use rs_alloc::testing::free::{free, usable_size};
use rs_alloc::testing::init;

#[test]
fn csprng_streams_differ_per_heap() {
    // Two heaps must not share a stream (keys would correlate).
    let h1 = init::create_heap(0, true, 0);
    let h2 = init::create_heap(0, true, 0);
    // SAFETY: heaps ours on this thread.
    unsafe {
        let a: Vec<usize> = (0..8)
            .map(|_| (*(*h1).heap_ptr()).rng_mut().next_usize())
            .collect();
        let b: Vec<usize> = (0..8)
            .map(|_| (*(*h2).heap_ptr()).rng_mut().next_usize())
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
    let h1 = init::create_heap(0, true, 0);
    let h2 = init::create_heap(0, true, 0);
    // SAFETY: heaps ours on this thread.
    unsafe {
        let (a, b) = ((*h1).heap_ptr(), (*h2).heap_ptr());
        (*a).guarded_set_sample_rate(1000, 1234);
        (*b).guarded_set_sample_rate(1000, 1234);
        assert_eq!((*a).guarded_count(), (*b).guarded_count());
        let ka: Vec<usize> = (0..8).map(|_| (*a).rng_mut().next_usize()).collect();
        let kb: Vec<usize> = (0..8).map(|_| (*b).rng_mut().next_usize()).collect();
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
            // A debug build fills the block instead of clearing the link.
            let want = if rs_alloc::testing::types::MI_DEBUG_FILL {
                usize::from_ne_bytes([rs_alloc::testing::types::DEBUG_UNINIT; size_of::<usize>()])
            } else {
                0
            };
            assert_eq!(w, want, "round {round}: a popped block kept its link");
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
    if !rs_alloc::testing::types::MI_GUARDED {
        return;
    }
    let h = init::create_heap(0, true, 0);
    // SAFETY: heap ours; guard every eligible object in [1, 64 KiB].
    unsafe {
        (*(*h).heap_ptr()).guarded_set_size_bound(1, 64 * 1024);
        (*(*h).heap_ptr()).guarded_set_sample_rate(1, 0x1234);
        let before = (*(*h).heap_ptr()).stats().guarded;
        let mut ps = Vec::new();
        for size in [64usize, 500, 4096, 20_000] {
            let p =
                rs_alloc::testing::alloc::heap_malloc(rs_alloc::testing::alloc::heap_of(h), size);
            assert!(!p.is_null());
            // The object is usable end to end...
            core::ptr::write_bytes(p, 0xA7, size);
            assert_eq!(p.read(), 0xA7);
            assert_eq!(p.add(size - 1).read(), 0xA7);
            // ...and its MAX_ALIGN_SIZE-rounded extent ends at the guard page.
            let obj = size.next_multiple_of(rs_alloc::testing::types::MAX_ALIGN_SIZE);
            assert_eq!(
                (p.addr() + obj) % rs_alloc::testing::os::os_page_size(),
                0,
                "guarded object not right-aligned against its guard page"
            );
            ps.push(p);
        }
        let after = (*(*h).heap_ptr()).stats().guarded;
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
/// An aligned request without an offset is sampled too
/// (`mi_heap_malloc_guarded_aligned`); one with an offset is not.
#[test]
#[cfg(not(miri))] // guard pages need real OS protection
fn guarded_objects_are_aligned_bounded_and_zeroed() {
    use rs_alloc::testing::alloc::{expand, heap_malloc, heap_realloc, heap_zalloc};
    use rs_alloc::testing::alloc_aligned::{heap_malloc_aligned_at, heap_zalloc_aligned_at};
    use rs_alloc::testing::types::MAX_ALIGN_SIZE;
    if !rs_alloc::testing::types::MI_GUARDED {
        return;
    }
    let ps = rs_alloc::testing::os::os_page_size();
    let h = init::create_heap(0, true, 0);
    // SAFETY: heap ours on this thread; every pointer is a live block of it.
    unsafe {
        let heap = (*h).heap_ptr();
        (*heap).guarded_set_size_bound(1, 64 * 1024);
        (*heap).guarded_set_sample_rate(1, 0);
        for size in [1usize, 13, 24, 100, 5000] {
            let before = (*heap).stats().guarded;
            let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), size);
            assert!(!p.is_null());
            assert_eq!(
                (*heap).stats().guarded,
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
            // `mi_expand` is always null with padding.
            if !rs_alloc::testing::types::MI_PADDING {
                assert_eq!(
                    expand(rs_alloc::testing::alloc::LiveBlock::from_raw(p), us),
                    p
                );
            }
            assert!(
                expand(rs_alloc::testing::alloc::LiveBlock::from_raw(p), us + 1).is_null(),
                "expand past the guard"
            );
            core::ptr::write_bytes(p, 0xEE, us);
            // A moving realloc copies the old usable extent.
            let q = heap_realloc(
                rs_alloc::testing::alloc::heap_of(h),
                rs_alloc::testing::alloc::LiveBlock::from_raw(p),
                70_000,
            );
            assert!(!q.is_null());
            for i in 0..size {
                assert_eq!(q.add(i).read(), 0xEE, "realloc lost byte {i} of {size}");
            }
            free(q);
        }
        // Zeroed allocations on recycled guarded blocks.
        for _ in 0..8 {
            let p = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 5000);
            core::ptr::write_bytes(p, 0xEE, 5000);
            free(p);
            // A non-zero offset takes the over-allocation path, which is
            // never guarded (upstream `mi_heap_malloc_zero_aligned_at_overalloc`
            // allocates through `mi_heap_malloc_zero_no_guarded`) and hands
            // out an interior pointer.
            for (align, offset, size) in [(0usize, 0usize, 5000usize), (64, 8, 3000)] {
                let before = (*heap).stats().guarded;
                let z = if align == 0 {
                    heap_zalloc(rs_alloc::testing::alloc::heap_of(h), size)
                } else {
                    heap_zalloc_aligned_at(
                        rs_alloc::testing::alloc::heap_of(h),
                        size,
                        align,
                        offset,
                    )
                };
                assert!(!z.is_null());
                let guarded = align == 0;
                assert_eq!(
                    (*heap).stats().guarded,
                    before + u64::from(guarded),
                    "zalloc({align}, {offset}) sampling"
                );
                if align != 0 {
                    assert_eq!((z.addr() + offset) % align, 0, "zalloc_aligned_at = {z:?}");
                }
                if guarded {
                    assert_eq!(
                        (z.addr() + usable_size(z)) % ps,
                        0,
                        "zeroed extent does not end at the guard"
                    );
                }
                for i in 0..usable_size(z) {
                    assert_eq!(z.add(i).read(), 0, "zeroed guarded block dirty at {i}");
                }
                core::ptr::write_bytes(z, 0xEE, size);
                free(z);
            }
        }
        // Aligned requests keep their alignment, and are sampled.
        for (size, align) in [
            (24usize, 16usize),
            (100, 64),
            (1000, 32),
            (3000, 256),
            (4096, 4096),
        ] {
            let before = (*heap).stats().guarded;
            let p = heap_malloc_aligned_at(rs_alloc::testing::alloc::heap_of(h), size, align, 0);
            assert!(!p.is_null());
            assert_eq!(
                (*heap).stats().guarded,
                before + 1,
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
    // a deterministic count, not a timing. The gate sets the delay
    // explicitly for this test.
    rs_alloc::testing::options::option_set(15, 10); // purge_delay
    let before = rs_alloc::testing::alloc::stats().purges;
    let mut ps = Vec::new();
    for _ in 0..24 {
        // A large page of two slices: past `MEDIUM_OBJ_SIZE_MAX`.
        let span = rs_alloc::testing::types::SEGMENT_SLICE_SIZE * 2;
        let p = malloc(span);
        assert!(!p.is_null());
        // SAFETY: live block; touch to commit.
        unsafe { core::ptr::write_bytes(p, 1, span) };
        ps.push(p);
    }
    // Every other block first: its segment stays live, so the freed span is
    // purged rather than released with an emptied segment.
    for p in ps.iter().step_by(2) {
        // SAFETY: tracked live blocks, each freed once.
        unsafe { free(*p) };
    }
    rs_alloc::testing::heap::collect(true);
    let after = rs_alloc::testing::alloc::stats().purges;
    for p in ps.iter().skip(1).step_by(2) {
        // SAFETY: the blocks not freed above, each freed once.
        unsafe { free(*p) };
    }
    rs_alloc::testing::options::option_set(15, -1); // purging off again
    assert!(after > before, "no spans purged: {before} → {after}");
}

/// The owner must abort on an invalid link during collection. A remote
/// thread frees two large blocks, leaving `b -> a` on the delayed list. The
/// child replaces the link in `b` with a plain out-of-heap address, which
/// decodes to noise (`plain`), or with the encoding of a word-aligned address
/// outside every segment (`aligned`). Only the decode check stops the second:
/// a debug build's own misaligned-dereference check aborts on most noise.
///
/// Thread exit and heap deletion use the same check. The final exit drain
/// handles pushes after the first drain and before the page switches to NEVER.
/// This test does not schedule that race. `tests/heap_delete_race.rs` races
/// heap deletion against large and huge remote frees.
#[cfg(feature = "secure")]
#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn corrupted_delayed_link_aborts() {
    const MARKER: &str = "RS_ALLOC_DELAYED_LINK_CHILD";
    /// Word-aligned, and outside every segment.
    const OUTSIDE: usize = 0x4141_4141_4141_4140_u64 as usize;
    if let Ok(mode) = std::env::var(MARKER) {
        let a = malloc(1 << 20);
        let b = malloc(1 << 20);
        assert!(!a.is_null() && !b.is_null());
        let (aa, ba) = (a.expose_provenance(), b.expose_provenance());
        std::thread::spawn(move || {
            // SAFETY: both are live blocks of the parent thread's heap.
            unsafe {
                free(core::ptr::with_exposed_provenance_mut(aa));
                free(core::ptr::with_exposed_provenance_mut(ba));
            }
        })
        .join()
        .expect("remote free thread");
        let forged = if mode == "plain" {
            OUTSIDE
        } else {
            // SAFETY: the calling thread's backing heap is live, and its
            // delayed list with it.
            unsafe {
                (*(*(*rs_alloc::testing::init::heap_get_backing()).heap_ptr()).delayed_ptr())
                    .encode(core::ptr::without_provenance_mut(OUTSIDE))
                    .addr()
            }
        };
        // SAFETY: deliberately writing the link word of a freed, still-mapped
        // block: the corruption under test.
        unsafe { b.cast::<usize>().write(forged) };
        rs_alloc::testing::heap::collect(true);
        println!("child: corrupted delayed link was FOLLOWED");
        std::process::exit(97);
    }

    for mode in ["plain", "aligned"] {
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .env(MARKER, mode)
            .args(["--exact", "corrupted_delayed_link_aborts", "--nocapture"])
            .output()
            .expect("spawn child");
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success(),
            "[{mode}] child exited cleanly:\n{all}"
        );
        assert_ne!(
            out.status.code(),
            Some(97),
            "[{mode}] link followed:\n{all}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            const SIGABRT: i32 = 6;
            assert_eq!(
                out.status.signal(),
                Some(SIGABRT),
                "[{mode}] died, but not on the check (SIGABRT):\n{all}"
            );
        }
    }
}

/// The secure drain must accept remote frees of huge blocks with an odd offset
/// or a large alignment, an over-aligned large block, a guarded object, and
/// aligned-at blocks from full pages. The child drains both heaps so a false
/// positive is visible as an abort.
#[cfg(feature = "secure")]
#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn delayed_list_bound_accepts_interior_and_guarded_frees() {
    use rs_alloc::testing::alloc::heap_malloc;
    use rs_alloc::testing::alloc_aligned::{malloc_aligned, malloc_aligned_at};
    use rs_alloc::testing::heap::heap_collect;
    const MARKER: &str = "RS_ALLOC_DELAYED_ACCEPT_CHILD";
    if std::env::var(MARKER).is_ok() {
        use rs_alloc::testing::types::{LARGE_OBJ_SIZE_MAX, SEGMENT_SIZE};
        // Alignment is capped at `SEGMENT_SIZE / 2`; scale to the geometry so
        // a 32-bit target also exercises each case.
        let huge_align = (1 << 20).min(SEGMENT_SIZE / 4);
        let large_align = (64 * 1024).min(SEGMENT_SIZE / 8);
        let large_size = (300 * 1024).min(LARGE_OBJ_SIZE_MAX / 2);
        let mut ps = vec![
            malloc_aligned_at(40 << 20, 16, 3),
            malloc_aligned_at(40 << 20, huge_align, 0),
            malloc_aligned(large_size, large_align),
        ];
        // Interior pointers (`HAS_ALIGNED`) on small pages, enough to fill
        // and park several.
        for _ in 0..4096 {
            ps.push(malloc_aligned_at(100, 128, 8));
        }
        let h = init::create_heap(0, true, 0);
        // SAFETY: heap ours; guard every eligible object in [1, 64 KiB]
        // (`MI_GUARDED` only: a release `secure` build has none).
        let g = unsafe {
            (*(*h).heap_ptr()).guarded_set_size_bound(1, 64 * 1024);
            (*(*h).heap_ptr()).guarded_set_sample_rate(1, 0x1234);
            let before = (*(*h).heap_ptr()).stats().guarded;
            let g = heap_malloc(rs_alloc::testing::alloc::heap_of(h), 500);
            let sampled = u64::from(rs_alloc::testing::types::MI_GUARDED);
            assert_eq!((*(*h).heap_ptr()).stats().guarded, before + sampled);
            g
        };
        ps.push(g);
        assert!(ps.iter().all(|p| !p.is_null()));
        let addrs: Vec<usize> = ps.iter().map(|p| p.expose_provenance()).collect();
        std::thread::spawn(move || {
            // In reverse, so the first free into each parked page, the one
            // that takes the delayed list, is not the page's first block.
            for a in addrs.into_iter().rev() {
                // SAFETY: live blocks of the parent thread's heaps, each
                // freed once.
                unsafe { free(core::ptr::with_exposed_provenance_mut(a)) };
            }
        })
        .join()
        .expect("remote free thread");
        // SAFETY: `h` is ours and no longer used after its destroy.
        unsafe {
            heap_collect(rs_alloc::testing::alloc::heap_of(h), true);
            init::heap_destroy(h);
        }
        rs_alloc::testing::heap::collect(true);
        std::process::exit(0);
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .env(MARKER, "1")
        .args([
            "--exact",
            "delayed_list_bound_accepts_interior_and_guarded_frees",
            "--nocapture",
        ])
        .output()
        .expect("spawn child");
    assert!(
        out.status.success(),
        "child failed ({}):\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `MI_SECURE` segment guard pages: the last OS page of a segment and the
/// one that ends its header are no-access, so a linear overflow out of the
/// last page, or out of the metadata, faults instead of reaching the
/// neighbouring mapping or the first page. A huge segment has them too
/// (the `huge-` modes), and they come off before its memory is used again.
#[cfg(all(feature = "secure", unix))]
#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn segment_guard_pages_fault() {
    use rs_alloc::testing::segment::{self, HEADER_SLICES, Segment};
    use rs_alloc::testing::types::{LARGE_OBJ_SIZE_MAX, SEGMENT_SLICE_SIZE};
    const MARKER: &str = "RS_ALLOC_SEGMENT_GUARD_CHILD";
    let header_end = HEADER_SLICES * SEGMENT_SLICE_SIZE;
    if let Ok(mode) = std::env::var(MARKER) {
        let huge = mode.starts_with("huge-");
        let size = if huge { LARGE_OBJ_SIZE_MAX + 1 } else { 100 };
        let p = malloc(size);
        assert!(!p.is_null());
        let seg = segment::ptr_segment(p);
        let base = seg.cast::<u8>();
        // SAFETY: the header of the live segment of `p`.
        let end = unsafe { (*seg).segment_slices } * SEGMENT_SLICE_SIZE;
        let offset = match mode.trim_start_matches("huge-") {
            "end" => end - 1,
            "header" => header_end - 1,
            _ => p.addr() - base.addr(),
        };
        // SAFETY: deliberately writing a guard page (or, as the control, the
        // live block): the fault is what is under test.
        unsafe { base.add(offset).write_volatile(1) };
        if huge {
            // The control: a longer block that takes the same memory again
            // covers the page that was the guard.
            // SAFETY: live blocks of this thread, freed once.
            unsafe {
                free(p);
                let q = malloc(size + size / 4);
                assert!(!q.is_null());
                core::ptr::write_bytes(q, 1, size + size / 4);
                free(q);
            }
        }
        std::process::exit(0);
    }
    let ps = rs_alloc::testing::os::os_page_size();
    for mode in [
        "block",
        "end",
        "header",
        "huge-block",
        "huge-end",
        "huge-header",
    ] {
        if mode.ends_with("header") && core::mem::size_of::<Segment>() + ps > header_end {
            continue; // no room for the guard after the metadata
        }
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .env(MARKER, mode)
            .args(["--exact", "segment_guard_pages_fault", "--nocapture"])
            .output()
            .expect("spawn child");
        if mode.ends_with("block") {
            assert!(out.status.success(), "[{mode}] the control write failed");
        } else {
            use std::os::unix::process::ExitStatusExt;
            assert!(
                matches!(out.status.signal(), Some(libc::SIGSEGV | libc::SIGBUS)),
                "[{mode}] the write did not fault: {}",
                out.status
            );
        }
    }
}
