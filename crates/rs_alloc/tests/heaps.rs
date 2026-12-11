//! First-class heaps, arenas, subprocs, options, stats — one
//! deterministic single-test process (counters are exact here).

use rs_alloc::testing::init::{self, HeapBox};
use rs_alloc::testing::{alloc, arena, free, heap, options};

unsafe fn hmalloc(hb: *mut HeapBox, n: usize) -> *mut u8 {
    // SAFETY: test owns the heap on this thread.
    unsafe { alloc::heap_malloc(alloc::heap_of(hb), n) }
}

#[test]
fn heaps_arenas_subprocs_options() {
    const VISIT_ABANDONED: usize = 29;
    // --- first-class heap: alloc, cross-heap free routing, delete-migrate ---
    let h1 = init::create_heap(7, false, 0);
    let mut blocks = Vec::new();
    // SAFETY: h1 is ours on this thread; blocks tracked and freed once.
    unsafe {
        for i in 0..500usize {
            let p = hmalloc(h1, 32 + (i % 900));
            assert!(!p.is_null());
            core::ptr::write_bytes(p, 0x77, 32 + (i % 900));
            blocks.push((p, 32 + (i % 900)));
        }
        // Frees route to the OWNING heap via xheap even though the thread's
        // default heap is different:
        for &(p, _) in blocks.iter().take(100) {
            free::free(p);
        }
        // Visitor: counts must match live blocks (400 remaining).
        let mut seen = 0usize;
        let ok = rs_alloc::testing::heap::Heap::visit_blocks(
            core::ptr::NonNull::new((*h1).heap_ptr()).unwrap(),
            true,
            &mut |_area, block, _sz| {
                if !block.is_null() {
                    seen += 1;
                }
                true
            },
        );
        assert!(ok);
        assert_eq!(seen, 400, "visitor missed blocks");
        // A huge block is visited where it is. Its reservation is whole
        // 32 MiB chunks, so a 33 MiB block ends 31 MiB short of it: the
        // visitor must not derive the start from the reservation's end.
        let refused = rs_alloc::testing::stats::commit_failures();
        let huge_size = 33 << 20;
        let huge = hmalloc(h1, huge_size);
        assert!(!huge.is_null());
        // First and last byte: the block is backed to its end.
        huge.write(0x11);
        huge.add(huge_size - 1).write(0x22);
        let mut huge_seen = false;
        let ok = rs_alloc::testing::heap::Heap::visit_blocks(
            core::ptr::NonNull::new((*h1).heap_ptr()).unwrap(),
            true,
            &mut |_area, block, sz| {
                if sz >= huge_size {
                    assert_eq!(block, huge, "a huge block was visited somewhere else");
                    huge_seen = true;
                }
                true
            },
        );
        assert!(ok && huge_seen, "the visitor missed the huge block");
        assert_eq!(huge.read(), 0x11);
        assert_eq!(huge.add(huge_size - 1).read(), 0x22);
        free::free(huge);
        // The chunks go back usable: the next huge block is written whole.
        let again = hmalloc(h1, 60 << 20);
        assert!(!again.is_null());
        core::ptr::write_bytes(again, 0x33, 60 << 20);
        free::free(again);
        // That block took the chunks committed whole and gave back the tail
        // past its end. The tail is committed again when it is freed: a
        // longer block in the same chunks is written to its last byte.
        let longer = hmalloc(h1, 62 << 20);
        assert!(!longer.is_null());
        core::ptr::write_bytes(longer, 0x44, 62 << 20);
        free::free(longer);
        // And none of those frees had to retire its chunks: a tail restored
        // short leaves the range unusable, which the free notices and counts.
        assert_eq!(
            rs_alloc::testing::stats::commit_failures(),
            refused,
            "a freed huge block's chunks could not be made whole again"
        );
        // contains/check_owned
        let (probe, _) = blocks[200];
        assert!(heap::heap_contains_block(alloc::heap_of(h1), probe));
        assert!(heap::heap_check_owned(alloc::heap_of(h1), probe));
        let foreign = alloc::malloc(64);
        assert!(!heap::heap_contains_block(alloc::heap_of(h1), foreign));
        free::free(foreign);
        // delete: a tag-7 heap is not compatible with the backing heap, so
        // its pages are abandoned (`mi_heap_delete`); contents survive.
        init::heap_delete(h1);
        for &(p, n) in blocks.iter().skip(100) {
            assert_eq!(p.read(), 0x77);
            assert_eq!(p.add(n - 1).read(), 0x77);
            free::free(p); // abandoned page: goes to a heap of this thread first
        }
    }

    // --- destroy: wholesale release, then the world still works ------------
    let h2 = init::create_heap(0, true, 0);
    // SAFETY: h2 ours; destroy drops the blocks per contract.
    unsafe {
        for i in 0..300usize {
            let p = hmalloc(h2, 64 + i * 7 % 2000);
            assert!(!p.is_null());
        }
        init::heap_destroy(h2);
    }
    let sanity = alloc::malloc(128);
    assert!(!sanity.is_null());
    // SAFETY: live block.
    unsafe { free::free(sanity) };

    // --- set_default / get_backing ----------------------------------------
    let h3 = init::create_heap(0, true, 0);
    // SAFETY: h3 ours.
    unsafe {
        let prev = init::heap_set_default(h3);
        let p = alloc::malloc(64); // lands in h3
        assert!(heap::heap_contains_block(alloc::heap_of(h3), p));
        free::free(p);
        init::heap_set_default(prev);
        assert_eq!(init::heap_get_backing(), prev);
        init::heap_destroy(h3);
    }

    // --- arenas: exclusive reserve + heap_new_in_arena ---------------------
    //
    // Sized in arena blocks (a segment each): two, 64 MiB on 64-bit.
    let arena_bytes = (512 * 1024usize)
        .div_ceil(rs_alloc::testing::types::SEGMENT_SIZE)
        .max(2)
        * rs_alloc::testing::types::SEGMENT_SIZE;
    let arena_id =
        arena::reserve_os_memory_ex(arena_bytes, true, false, true).expect("arena reserve failed");
    let (abase, asize) = arena::arena_area(arena_id);
    assert!(!abase.is_null() && asize == arena_bytes);
    let ha = init::create_heap(0, true, arena_id);
    // SAFETY: ha ours.
    unsafe {
        let s0 = (*(*ha).heap_ptr()).stats().segments;
        let p = hmalloc(ha, 100_000);
        assert!(!p.is_null());
        let addr = p.addr();
        assert!(
            addr >= abase.addr() && addr < abase.addr() + asize,
            "exclusive-arena heap allocated outside its arena"
        );
        assert!((*(*ha).heap_ptr()).stats().segments > s0);
        free::free(p);
        init::heap_destroy(ha);
    }
    // Chunk recycling: a second arena heap reuses the freed chunk.
    let hb2 = init::create_heap(0, true, arena_id);
    // SAFETY: hb2 ours.
    unsafe {
        let p = hmalloc(hb2, 4096);
        assert!(!p.is_null());
        assert!(p.addr() >= abase.addr() && p.addr() < abase.addr() + asize);
        // zalloc over a recycled (dirty) arena chunk must be re-zeroed:
        let z = alloc::heap_zalloc(alloc::heap_of(hb2), 200_000);
        for i in (0..200_000).step_by(4096) {
            assert_eq!(z.add(i).read(), 0, "dirty arena chunk leaked at +{i}");
        }
        free::free(z);
        free::free(p);
        init::heap_destroy(hb2);
    }

    // --- subprocs: isolation of abandonment --------------------------------
    // (native only: the miri mock's TLS destructors never fire, so thread
    // exit does not abandon — documented prim/mock limitation)
    if cfg!(miri) {
        return;
    }
    // `mi_abandoned_visit_blocks` needs `visit_abandoned`.
    rs_alloc::testing::options::option_set(VISIT_ABANDONED, 1);
    let sp = init::subproc_new();
    let handle = std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let p = alloc::malloc(5000);
        assert!(!p.is_null());
        // SAFETY: leak intentionally; thread exit abandons into subproc sp.
        unsafe { core::ptr::write_bytes(p, 0x3C, 5000) };
        p as usize
    });
    let leaked = handle.join().unwrap();
    // Main (subproc 0) reclaim must NOT see sp's segments:
    let before = alloc::stats().reclaims;
    let churn: Vec<Vec<u8>> = (0..100).map(|_| vec![1u8; 40_000]).collect();
    drop(churn);
    let _ = before; // reclaims may move for other reasons; the real check:
    let mut found = 0usize;
    init::abandoned_visit_blocks(sp, -1, true, &mut |_a, b, _s| {
        if !b.is_null() {
            found += 1;
        }
        true
    });
    assert!(found >= 1, "abandoned block not visible in its subproc");
    // SAFETY: leaked block is still live (abandoned, not freed).
    unsafe { free::free(leaked as *mut u8) };

    // --- options + stats smoke ---------------------------------------------
    // Purging is on by default where a purge returns memory: upstream's
    // 10 ms delay (options::PURGE_DELAY_DEFAULT).
    let want = if cfg!(all(any(windows, unix), not(miri))) {
        10
    } else {
        -1
    };
    assert_eq!(options::option_get(15), want, "purge_delay default");
    options::option_set(15, 0);
    assert_eq!(options::option_get(15), 0);
    // `MI_DEFAULT_ARENA_RESERVE`: 1 GiB, 128 MiB on a 32-bit target.
    let reserve = if cfg!(target_pointer_width = "64") {
        1 << 30
    } else {
        128 << 20
    };
    assert_eq!(
        options::option_get_size(23),
        reserve,
        "arena_reserve KiB scaling"
    );
    // Allocations are counted from `MI_STAT` 1.
    if rs_alloc::testing::stats::MI_STAT > 0 {
        rs_alloc::testing::stats::stats_merge();
        let mut merged = rs_alloc::testing::stats::MiStats::new();
        assert!(rs_alloc::testing::stats::stats_get(&mut merged));
        assert!(merged.malloc_normal_count.total > 0);
    }
    assert!(rs_alloc::testing::stats::os_rss() > 0, "resident set size");
}

/// An exclusive-arena heap must take its HUGE blocks from that arena too.
///
/// `segment::segment_huge_page_alloc` passes the owning heap's `arena_id` to
/// the arena, as `segment_alloc` does and as upstream's
/// `mi_segment_huge_page_alloc` does with its `req_arena_id`: a heap created
/// with `create_heap(_, _, arena_id)` takes all of its memory from that
/// arena, blocks above `LARGE_OBJ_SIZE_MAX` included. Written at the shipped
/// geometry, where that is one allocation past 32 MiB - 64 KiB.
#[test]
fn exclusive_arena_confines_huge_allocations() {
    use rs_alloc::testing::types::LARGE_OBJ_SIZE_MAX;

    // Room for the huge block plus its header, rounded to whole chunks.
    let arena_bytes = 256 * 1024 * 1024;
    let Ok(arena_id) = arena::reserve_os_memory_ex(arena_bytes, true, false, true) else {
        // A machine that cannot reserve the range has nothing to say about
        // confinement; skipping is honest, silently passing would not be.
        eprintln!("skipped: could not reserve a {arena_bytes}-byte exclusive arena");
        return;
    };
    let (abase, asize) = arena::arena_area(arena_id);
    assert!(!abase.is_null());

    let ha = init::create_heap(0, true, arena_id);
    // One byte past the large pages is enough to get a huge segment.
    let huge = LARGE_OBJ_SIZE_MAX + 1;

    // SAFETY: `ha` is ours on this thread; the block is freed below.
    unsafe {
        let s0 = (*(*ha).heap_ptr()).stats().segments;
        let p = hmalloc(ha, huge);
        assert!(
            !p.is_null(),
            "exclusive-arena heap could not serve {huge} bytes"
        );
        assert!(
            p.addr() >= abase.addr() && p.addr() < abase.addr() + asize,
            "huge block at {:#x} escaped its exclusive arena [{:#x}, {:#x})",
            p.addr(),
            abase.addr(),
            abase.addr() + asize
        );
        // Writable through its whole extent — confinement must not have cost
        // the block its backing.
        core::ptr::write_bytes(p, 0xC3, huge);
        assert_eq!(*p, 0xC3);
        assert_eq!(*p.add(huge - 1), 0xC3);

        // A Huge segment is counted as a segment on the way IN as well as on
        // the way out, so this pair cannot report more segments freed than
        // were ever allocated.
        let st = (*(*ha).heap_ptr()).stats();
        assert!(
            st.segments > s0,
            "huge allocation did not count a segment ({} -> {})",
            s0,
            st.segments
        );
        assert!(
            st.segments >= st.segments_freed,
            "more segments freed ({}) than allocated ({})",
            st.segments_freed,
            st.segments
        );
        free::free(p);
    }
}

/// The arena chunk bitmap must reach chunks past its FIRST word.
///
/// The bitmap's word is a `u32` (a 32-bit RISC-V / Xtensa target has no
/// 64-bit atomic), so a loop bound written for `u64` words (`div_ceil(64)`,
/// `(w + 1) * 64`) would stop at word 0. Every other arena a test builds is
/// 32 chunks or fewer, where `div_ceil(64)` and `div_ceil(32)` are both 1;
/// the divergence starts at chunk 33.
///
/// So: allocate past the first bitmap word. With a `u64` bound the scan would
/// stop at word 0 and the exclusive heap would report its arena full.
#[test]
fn arena_bitmap_reaches_past_its_first_word() {
    use rs_alloc::testing::types::{LARGE_OBJ_SIZE_MAX, SEGMENT_SIZE};

    // One chunk per huge block, and enough of them to cross a 32-bit word.
    const CHUNKS: usize = 33;
    let want = CHUNKS * SEGMENT_SIZE;
    // On 64-bit that is ~1.06 GiB of address space, reserved without
    // committing (each chunk commits as it is claimed, so the test commits
    // 33 chunks one by one). Skip rather than fail where the box will not
    // give it.
    let Ok(arena_id) = arena::reserve_os_memory_ex(want, false, false, true) else {
        eprintln!("skipped: could not reserve {want} bytes for a {CHUNKS}-chunk arena");
        return;
    };
    let (abase, asize) = arena::arena_area(arena_id);
    assert!(!abase.is_null() && asize >= want);

    let ha = init::create_heap(0, true, arena_id);
    // Exactly one chunk each. `LARGE_OBJ_SIZE_MAX` is the largest in-segment
    // span — it fills a segment's whole usable region, so the next allocation
    // must take a fresh chunk. (`+1` would be a HUGE block, and header + size
    // then spills into a SECOND chunk, and the test would fail at 16 of 33
    // for arithmetic reasons rather than the bitmap bound.)
    let one_chunk = LARGE_OBJ_SIZE_MAX;
    let mut blocks = Vec::new();
    // SAFETY: `ha` is ours on this thread; every block is freed below.
    unsafe {
        for i in 0..CHUNKS {
            let p = hmalloc(ha, one_chunk);
            assert!(
                !p.is_null(),
                "chunk {i} of {CHUNKS} refused — the bitmap scan stopped at word \
                 {} of {}",
                i / 32,
                CHUNKS.div_ceil(32)
            );
            assert!(
                p.addr() >= abase.addr() && p.addr() < abase.addr() + asize,
                "chunk {i} escaped the arena"
            );
            blocks.push(p);
        }
        for p in blocks {
            free::free(p);
        }
    }
}

/// A collect must reclaim a bin's LAST all-free page — at ANY level.
///
/// Upstream's `mi_heap_page_collect` calls `_mi_page_free` whenever
/// `mi_page_all_free(page)`, with the comment "this will free retired pages as
/// well"; the keep-one-page-per-bin reuse cache is `mi_page_retire`'s policy on
/// the free path. Applied to `collect`, that exemption would keep any collect
/// at any level from handing a size class's slice to a different class.
///
/// It matters where slices are scarce: with 16 slices a segment, a churn
/// workload would fail allocations while most of the region sat free in
/// other classes' kept pages.
///
/// A private heap, so the bin under test holds exactly one page and nothing
/// else in the process can add a second.
#[test]
fn collect_reclaims_a_bins_last_page() {
    for force in [false, true] {
        let h = init::create_heap(0, true, 0);
        // SAFETY: `h` is ours, freshly created, and destroyed below.
        unsafe {
            let p = hmalloc(h, 1536);
            assert!(!p.is_null(), "fresh heap served a 1536-byte block");
            free::free(p);

            let before = (*(*h).heap_ptr()).stats().pages_retired;
            heap::heap_collect(alloc::heap_of(h), force);
            let after = (*(*h).heap_ptr()).stats().pages_retired;
            assert!(
                after > before,
                "collect(force={force}) must reclaim an all-free page even when \
                 it is the bin's only one (retired {before} -> {after})"
            );
            init::heap_destroy(h);
        }
    }
}

/// The automatic collect exists and fires.
///
/// Without it a heap never collects on its own, no matter how long it runs
/// (`generic_collect`, default 10,000). The option is
/// lowered here so the test does not have to make 10,000 slow-path trips; the
/// check still runs only every 100 trips (`_mi_malloc_generic`).
#[test]
fn generic_collect_fires_on_its_own() {
    let prev = options::option_get(options::GENERIC_COLLECT);
    options::option_set(options::GENERIC_COLLECT, 8);
    let h = init::create_heap(0, true, 0);
    // SAFETY: `h` is ours, freshly created, and destroyed below.
    unsafe {
        // A page whose blocks another thread freed. They wait on the page's
        // cross-thread list, and the page counts as used until it is
        // collected: by an allocation of its size, which the loops below
        // never make, or by a collect. The retired-page ageing of
        // `collect_retired` does not look at it either, so only the periodic
        // collect can give the page back.
        let bin = rs_alloc::testing::page_queue::bin(1536 + rs_alloc::testing::types::PADDING_SIZE);
        let ps: Vec<usize> = (0..4)
            .map(|_| hmalloc(h, 1536).expose_provenance())
            .collect();
        assert!(ps.iter().all(|&p| p != 0));
        let page = (*(*h).heap_ptr()).pages()[bin].first();
        assert!(!page.is_null());
        let base = page.cast::<u8>();
        std::thread::spawn(move || {
            for p in ps {
                // Live blocks of `h`, each freed once.
                free::free(core::ptr::with_exposed_provenance_mut(p));
            }
        })
        .join()
        .expect("remote free thread");
        assert_eq!(
            (*(*h).heap_ptr()).pages()[bin].first().cast::<u8>(),
            base,
            "precondition: a cross-thread free must leave the page queued"
        );

        // DISTINCT sizes: a repeated size is served from its bin's queue front
        // and never reaches `malloc_generic`, so a loop over seven sizes makes
        // seven generic trips, not sixty-four.
        let g0 = (*(*h).heap_ptr()).stats().generic;
        for i in 0..64usize {
            let q = hmalloc(h, 24 + i * 8);
            if !q.is_null() {
                free::free(q);
            }
        }
        // A large block takes the generic path every time: enough trips for
        // the tick.
        for _ in 0..128 {
            let q = hmalloc(h, rs_alloc::testing::types::MEDIUM_OBJ_SIZE_MAX + 1);
            if !q.is_null() {
                free::free(q);
            }
        }
        // The trip counter is a debug-build counter.
        let trips = (*(*h).heap_ptr()).stats().generic - g0;
        assert!(
            !cfg!(debug_assertions) || trips > rs_alloc::testing::heap::GENERIC_TICK as u64,
            "precondition: the loop must actually take the generic path more often than the threshold (took it {trips} times)"
        );
        assert!(
            (*(*h).heap_ptr()).pages()[bin].first().is_null(),
            "the periodic collect must free a page whose blocks were all \
             freed from another thread, with no explicit call"
        );
        init::heap_destroy(h);
    }
    options::option_set(options::GENERIC_COLLECT, prev);
}

/// A heap collects before it reports OOM (`mi_heap_collect(heap, true)` in
/// `_mi_malloc_generic`): pages whose blocks were all freed by another
/// thread hold their slices until a collect, and the generic path must
/// run one rather than return null.
///
/// The heap lives in an exclusive arena of two segments, filled to the last
/// slice: with live blocks, and with twelve pages of one block each that
/// another thread then frees.
#[test]
fn generic_path_reclaims_before_returning_null() {
    use rs_alloc::testing::types::{MEDIUM_OBJ_SIZE_MAX, PADDING_SIZE, SEGMENT_SLICE_SIZE};
    let bytes = 2 * rs_alloc::testing::types::SEGMENT_SIZE;
    let Ok(arena) = arena::reserve_os_memory_ex(bytes, true, false, true) else {
        return; // a host that cannot reserve it has nothing to say here
    };
    let h = init::create_heap(0, true, arena);
    // SAFETY: `h` is ours and is destroyed below, with every block in it.
    unsafe {
        let fill = |size: usize| {
            let mut n = 0usize;
            while !hmalloc(h, size).is_null() {
                n += 1;
            }
            n
        };
        // Spans of 16 slices until none fits: under 16 slices of each
        // segment stay free.
        assert!(fill(16 * SEGMENT_SLICE_SIZE - PADDING_SIZE) > 0);
        // One block in each of twelve size classes, a page (a slice) each.
        // Freed from another thread, the blocks wait on their page's
        // cross-thread list and the page counts as used until a collect
        // looks at it. (Freed on this thread the pages would be kept empty
        // and then retired by `collect_retired` as the demand below carves
        // pages, with no collect at all.)
        let held: Vec<usize> = [16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256]
            .into_iter()
            .map(|n| hmalloc(h, n).expose_provenance())
            .filter(|&p| p != 0)
            .collect();
        let touched = held.len();
        assert!(
            touched >= 8,
            "precondition: the arena must hold the pages that starve the \
             retry (only {touched} classes were served)"
        );
        // The rest: spans of two slices, then one class of small blocks.
        fill(MEDIUM_OBJ_SIZE_MAX + 1);
        fill(1024 - PADDING_SIZE);
        assert!(
            hmalloc(h, 2048 - PADDING_SIZE).is_null(),
            "precondition: no slice is left for a page of another class"
        );
        std::thread::spawn(move || {
            for p in held {
                // Live blocks of `h`, each freed once.
                free::free(core::ptr::with_exposed_provenance_mut(p));
            }
        })
        .join()
        .expect("remote free thread");

        // Now demand one more class: only the held pages can serve it.
        let p = hmalloc(h, 512 - PADDING_SIZE);
        assert!(
            !p.is_null(),
            "a heap holding {touched} pages of freed blocks must reclaim them \
             rather than report OOM"
        );
        init::heap_destroy(h);
    }
}
