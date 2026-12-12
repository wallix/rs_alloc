//! First-class heaps, arenas, subprocesses, options, statistics: what a
//! program does through `mi_heap_*`, `mi_reserve_*`, `mi_subproc_*` and
//! `mi_option_*`, in upstream v3's form.

use rs_alloc::capi::options;
use rs_alloc::tooling::mimalloc::{self as mi, MiHeap, MiTheap};
use rs_alloc::tooling::page::{LARGE_MAX_OBJ_SIZE, MEDIUM_MAX_OBJ_SIZE, PADDING_SIZE};

/// `mi_option_purge_delay`.
const PURGE_DELAY: usize = 15;
/// `mi_option_arena_reserve`.
const ARENA_RESERVE: usize = 23;
/// `mi_option_generic_collect`.
const GENERIC_COLLECT: usize = 34;

/// A heap as a C program holds it (`mi_heap_t*`): a `'static` reference
/// until [`destroy`] or [`delete`] takes it back.
fn new_heap() -> &'static MiHeap {
    held(mi::Heap::new().expect("heap"))
}

/// [`new_heap`] in the arena `id`.
fn new_heap_in_arena(id: mi::ArenaId) -> &'static MiHeap {
    held(mi::heap_new_in_arena(id).expect("heap in arena"))
}

/// The handle as a reference, its pointer's provenance exposed for
/// [`handle`]: freeing the heap reaches past the reference's range.
fn held(h: mi::Heap) -> &'static MiHeap {
    let p = h.into_raw();
    p.as_ptr().expose_provenance();
    // SAFETY: a heap just made; it lives until taken back.
    unsafe { p.as_ref() }
}

/// Take a heap of [`new_heap`] back.
fn handle(heap: &'static MiHeap) -> mi::Heap {
    let p = core::ptr::with_exposed_provenance_mut(core::ptr::from_ref(heap).addr());
    // SAFETY: a heap of `new_heap`, taken back once and not used after.
    unsafe { mi::Heap::from_raw(p) }.expect("a live heap")
}

/// `mi_heap_delete`.
fn delete(heap: &'static MiHeap) {
    handle(heap).delete();
}

/// `mi_heap_destroy`.
///
/// # Safety
/// No block of the heap is used afterwards.
unsafe fn destroy(heap: &'static MiHeap) {
    // SAFETY: the caller's contract.
    unsafe { handle(heap).destroy() };
}

/// This thread's theap of `heap`.
fn theap(heap: &'static MiHeap) -> &'static MiTheap {
    let t = mi::heap_get_theap(heap).expect("a theap");
    // SAFETY: this thread's theap of a live heap, used on this thread
    // before the heap goes.
    unsafe { t.as_ref() }
}

/// Whether `p` lies in a page of `heap`.
fn contains(heap: &MiHeap, p: *const u8) -> bool {
    // SAFETY: `p` is a live block of this test.
    unsafe { mi::heap_contains(heap, p) }
}

/// Live blocks of `heap` its visit shows.
fn live_blocks(heap: &MiHeap) -> usize {
    let mut seen = 0usize;
    assert!(heap.visit_blocks(true, |_, block, _| {
        seen += usize::from(!block.is_null());
        true
    }));
    seen
}

/// An exclusive arena of at least `size` bytes, committed or not; `None`
/// where the host refuses the range.
fn exclusive_arena(size: usize, commit: bool) -> Option<(mi::ArenaId, usize, usize)> {
    let size = size.max(mi::arena_min_size());
    let id = mi::reserve_os_memory_ex(size, commit, false, true).ok()?;
    let (base, len) = mi::arena_area(id).expect("the arena's area");
    assert!(!base.is_null() && len >= size);
    Some((id, base.addr(), len))
}

#[test]
fn heaps_arenas_subprocs_options() {
    // --- a heap: allocation, frees into it, its visit, delete --------------
    let h1 = new_heap();
    let mut blocks = Vec::new();
    for i in 0..500usize {
        let n = 32 + (i % 900);
        let p = mi::heap_malloc(h1, n);
        assert!(!p.is_null());
        // SAFETY: `n` bytes we own.
        unsafe { core::ptr::write_bytes(p, 0x77, n) };
        blocks.push((p, n));
    }
    // Frees go to the block's heap, whatever the thread's default.
    for &(p, _) in blocks.iter().take(100) {
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
    }
    assert_eq!(live_blocks(h1), 400, "the visitor missed blocks");
    // A huge block is visited where it is, and backed to its end.
    let huge_size = 33 << 20;
    let huge = mi::heap_malloc(h1, huge_size);
    assert!(!huge.is_null());
    // SAFETY: a live block of `huge_size` bytes, freed once below.
    unsafe {
        huge.write(0x11);
        huge.add(huge_size - 1).write(0x22);
    }
    let mut huge_seen = false;
    assert!(h1.visit_blocks(true, |_, block, sz| {
        if !block.is_null() && sz >= huge_size {
            assert_eq!(block, huge, "a huge block was visited somewhere else");
            huge_seen = true;
        }
        true
    }));
    assert!(huge_seen, "the visitor missed the huge block");
    // SAFETY: as above.
    unsafe {
        assert_eq!(huge.read(), 0x11);
        assert_eq!(huge.add(huge_size - 1).read(), 0x22);
        mi::free(huge);
    }
    // The memory goes back usable: larger blocks after it are written whole.
    for size in [60 << 20, 62 << 20] {
        let p = mi::heap_malloc(h1, size);
        assert!(!p.is_null());
        // SAFETY: a live block of `size` bytes, freed once.
        unsafe {
            core::ptr::write_bytes(p, 0x33, size);
            mi::free(p);
        }
    }
    let (probe, _) = blocks[200];
    assert!(contains(h1, probe));
    let foreign = mi::malloc(64);
    assert!(!contains(h1, foreign) && contains(mi::heap_main(), foreign));
    // SAFETY: live, freed once.
    unsafe { mi::free(foreign) };
    // Delete: the pages move to the main heap; the contents survive.
    delete(h1);
    for &(p, n) in blocks.iter().skip(100) {
        assert!(contains(mi::heap_main(), p));
        // SAFETY: a live block of `n` bytes, freed once.
        unsafe {
            assert_eq!(p.read(), 0x77);
            assert_eq!(p.add(n - 1).read(), 0x77);
            mi::free(p);
        }
    }

    // --- destroy: wholesale release, then the world still works ------------
    let h2 = new_heap();
    for i in 0..300usize {
        assert!(!mi::heap_malloc(h2, 64 + i * 7 % 2000).is_null());
    }
    // SAFETY: the blocks of `h2` are never used again.
    unsafe { destroy(h2) };
    let sanity = mi::malloc(128);
    assert!(!sanity.is_null());
    // SAFETY: live block.
    unsafe { mi::free(sanity) };

    // --- the default theap ------------------------------------------------
    let h3 = new_heap();
    let prev = mi::theap_set_default(Some(theap(h3)));
    let p = mi::malloc(64); // lands in h3
    assert!(contains(h3, p));
    // SAFETY: live, freed once.
    unsafe { mi::free(p) };
    // SAFETY: the theap `theap_set_default` returned, this thread's.
    mi::theap_set_default(prev.map(|t| unsafe { t.as_ref() }));
    assert!(contains(mi::heap_main(), {
        let q = mi::malloc(64);
        // SAFETY: live, freed once; the address only is compared.
        unsafe { mi::free(q) };
        q
    }));
    // SAFETY: no block of `h3` is left.
    unsafe { destroy(h3) };

    // --- arenas: an exclusive reservation and a heap in it -----------------
    let (arena_id, abase, asize) = exclusive_arena(64 << 20, true).expect("arena reserve failed");
    let in_arena = |p: *mut u8| p.addr() >= abase && p.addr() < abase + asize;
    let ha = new_heap_in_arena(arena_id);
    assert!(ha.exclusive_arena().is_some());
    let p = mi::heap_malloc(ha, 100_000);
    assert!(!p.is_null());
    assert!(
        in_arena(p),
        "exclusive-arena heap allocated outside its arena"
    );
    assert!(mi::arena_contains(arena_id, p));
    // SAFETY: live, freed once.
    unsafe { mi::free(p) };
    // SAFETY: no block of `ha` is left.
    unsafe { destroy(ha) };
    // A second heap in the arena reuses its memory, zeroed where asked.
    let hb = new_heap_in_arena(arena_id);
    let p = mi::heap_malloc(hb, 4096);
    assert!(!p.is_null() && in_arena(p));
    let z = mi::heap_zalloc(hb, 200_000);
    assert!(!z.is_null() && in_arena(z));
    for i in (0..200_000).step_by(4096) {
        // SAFETY: a live zeroed block of 200 000 bytes.
        assert_eq!(unsafe { z.add(i).read() }, 0, "dirty arena memory at +{i}");
    }
    // SAFETY: live, freed once.
    unsafe {
        mi::free(z);
        mi::free(p);
    }
    // SAFETY: no block of `hb` is left.
    unsafe { destroy(hb) };

    // --- subprocesses: abandonment stays in its subprocess -----------------
    // (native only: the miri mock's TLS destructors never fire, so a thread's
    // exit does not abandon)
    if cfg!(miri) {
        return;
    }
    let sp = mi::subproc_new().expect("a subprocess");
    let leaked = std::thread::spawn(move || {
        assert!(mi::subproc_add_current_thread(sp));
        let p = mi::malloc(5000);
        assert!(!p.is_null());
        // SAFETY: leaked on purpose; the thread's exit abandons its page in
        // subprocess `sp`.
        unsafe { core::ptr::write_bytes(p, 0x3C, 5000) };
        p as usize
    })
    .join()
    .unwrap();
    // The main subprocess's threads never reclaim it.
    let churn: Vec<Vec<u8>> = (0..100).map(|_| vec![1u8; 40_000]).collect();
    drop(churn);
    let mut found = 0usize;
    assert!(mi::subproc_visit_heaps(sp, |heap| {
        heap.visit_blocks(true, |_, b, _| {
            found += usize::from(b.addr() == leaked);
            true
        })
    }));
    assert_eq!(found, 1, "abandoned block not visible in its subprocess");
    assert!(!contains(mi::heap_main(), leaked as *const u8));
    // SAFETY: the leaked block is still live (abandoned, not freed).
    unsafe { mi::free(leaked as *mut u8) };
    // SAFETY: no thread of `sp` is left, and nothing of it is used after.
    assert!(unsafe { mi::subproc_destroy(sp) });

    // --- options, statistics, geometry --------------------------------------
    // A hosted build has the hosted geometry; the fixed region's is for a
    // fixed region (or `--cfg rs_alloc_v3_fixed`).
    assert_eq!(
        rs_alloc::tooling::geometry::FIXED_GEOMETRY,
        cfg!(rs_alloc_v3_fixed),
        "a hosted build runs a fixed region's geometry"
    );
    // Upstream's 1000 ms where a purge returns memory.
    let want = if cfg!(all(any(windows, unix), not(miri))) {
        1000
    } else {
        -1
    };
    assert_eq!(
        options::option_get(PURGE_DELAY),
        want,
        "purge_delay default"
    );
    options::option_set(PURGE_DELAY, 0);
    assert_eq!(options::option_get(PURGE_DELAY), 0);
    // `MI_DEFAULT_ARENA_RESERVE`: 1 GiB, 128 MiB on a 32-bit target.
    let reserve = if cfg!(target_pointer_width = "64") {
        1 << 30
    } else {
        128 << 20
    };
    assert_eq!(
        options::option_get_size(ARENA_RESERVE),
        reserve,
        "arena_reserve KiB scaling"
    );
    // Allocations are counted from `MI_STAT` 1.
    if rs_alloc::tooling::stats::MI_STAT > 0 {
        mi::collect(false);
        assert!(mi::stats_get().malloc_normal_count.total > 0);
    }
    assert!(mi::process_info().current_rss > 0, "resident set size");
}

/// An exclusive-arena heap takes its huge blocks from that arena too
/// (upstream's `req_arena` of `mi_arenas_page_alloc`).
#[test]
fn exclusive_arena_confines_huge_allocations() {
    // Room for the huge block, rounded to the arena's granularity.
    let Some((arena_id, abase, asize)) = exclusive_arena(256 << 20, true) else {
        // A machine that cannot reserve the range has nothing to say about
        // confinement; skipping is honest, silently passing would not be.
        eprintln!("skipped: could not reserve an exclusive arena");
        return;
    };
    let ha = new_heap_in_arena(arena_id);
    let huge = LARGE_MAX_OBJ_SIZE + 1;
    let p = mi::heap_malloc(ha, huge);
    assert!(
        !p.is_null(),
        "exclusive-arena heap could not serve {huge} bytes"
    );
    assert!(
        p.addr() >= abase && p.addr() < abase + asize,
        "huge block at {:#x} escaped its exclusive arena [{abase:#x}, {:#x})",
        p.addr(),
        abase + asize
    );
    // Writable through its whole extent: confinement must not have cost
    // the block its backing.
    // SAFETY: a live block of `huge` bytes.
    unsafe {
        core::ptr::write_bytes(p, 0xC3, huge);
        assert_eq!(*p, 0xC3);
        assert_eq!(*p.add(huge - 1), 0xC3);
    }
    // A block larger than the arena is refused, not taken elsewhere.
    assert!(mi::heap_malloc(ha, asize + (1 << 20)).is_null());
    // SAFETY: live, freed once.
    unsafe { mi::free(p) };
    delete(ha);
}

/// An exclusive arena serves blocks from its whole extent, past the first
/// chunk of its slice bitmaps: allocated until it refuses, it has handed
/// out most of its memory.
#[test]
fn an_exclusive_arena_is_usable_to_its_end() {
    let want = 64 << 20;
    let Some((arena_id, abase, asize)) = exclusive_arena(want, false) else {
        eprintln!("skipped: could not reserve {want} bytes for an arena");
        return;
    };
    let h = new_heap_in_arena(arena_id);
    let size = 1 << 20;
    let mut blocks = Vec::new();
    loop {
        let p = mi::heap_malloc(h, size);
        if p.is_null() {
            break;
        }
        assert!(
            p.addr() >= abase && p.addr() < abase + asize,
            "escaped the arena"
        );
        blocks.push(p);
    }
    assert!(
        blocks.len() * size >= asize * 3 / 4,
        "only {} blocks of {size} bytes in an arena of {asize}",
        blocks.len()
    );
    let last = blocks.iter().map(|p| p.addr()).max().unwrap();
    assert!(
        last >= abase + asize / 2,
        "the second half of the arena is unused"
    );
    for p in blocks {
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
    }
    delete(h);
}

/// A collect frees a bin's last all-free page, at any level: upstream's
/// `mi_theap_collect_ex` frees each page with `mi_page_all_free`; keeping a
/// page per bin is `_mi_page_retire`'s policy on the free path. A private
/// heap, so that the bin holds exactly one page.
#[test]
fn collect_reclaims_a_bins_last_page() {
    for force in [false, true] {
        let h = new_heap();
        let p = mi::heap_malloc(h, 1536);
        assert!(!p.is_null(), "fresh heap served a 1536-byte block");
        // SAFETY: live, freed once.
        unsafe { mi::free(p) };
        let t = theap(h);
        assert_eq!(t.page_count(), 1, "precondition: the page is kept");
        mi::heap_collect(h, force);
        assert_eq!(
            t.page_count(),
            0,
            "collect(force={force}) must free an all-free page even when it \
             is the bin's only one"
        );
        // SAFETY: no block of `h` is left.
        unsafe { destroy(h) };
    }
}

/// The periodic collect (`generic_collect`) exists and fires: without it a
/// theap never collects on its own. Lowered to its minimum, it fires on
/// the first admin round (every 1000 generic allocations).
#[test]
#[cfg_attr(
    miri,
    ignore = "1000 generic allocations per admin round: over half an hour under Miri"
)]
fn generic_collect_fires_on_its_own() {
    let prev = options::option_get(GENERIC_COLLECT);
    options::option_set(GENERIC_COLLECT, 1);
    let h = new_heap();
    // A page whose blocks another thread freed. They wait on the page's
    // cross-thread list, and the page counts as used until it is
    // collected: by an allocation of its size, which the loop below never
    // makes, or by a collect.
    let ps: Vec<usize> = (0..4)
        .map(|_| mi::heap_malloc(h, 1536).expose_provenance())
        .collect();
    assert!(ps.iter().all(|&p| p != 0));
    let t = theap(h);
    let pq = t.queue_for_size(1536 + PADDING_SIZE);
    let page = pq.first().map(|p| core::ptr::from_ref(p).addr());
    assert!(page.is_some());
    std::thread::spawn(move || {
        for p in ps {
            // SAFETY: live blocks of `h`, each freed once.
            unsafe { mi::free(core::ptr::with_exposed_provenance_mut(p)) };
        }
    })
    .join()
    .expect("remote free thread");
    assert_eq!(
        pq.first().map(|p| core::ptr::from_ref(p).addr()),
        page,
        "precondition: a cross-thread free must leave the page queued"
    );
    // Large blocks take the generic path every time.
    for _ in 0..2500 {
        let q = mi::heap_malloc(h, MEDIUM_MAX_OBJ_SIZE + 1);
        if !q.is_null() {
            // SAFETY: live, freed once.
            unsafe { mi::free(q) };
        }
    }
    assert!(
        pq.first().is_none(),
        "the periodic collect must free a page whose blocks were all freed \
         from another thread, with no explicit call"
    );
    // SAFETY: no block of `h` is left.
    unsafe { destroy(h) };
    options::option_set(GENERIC_COLLECT, prev);
}

/// A theap collects before it reports out of memory (`mi_theap_collect(theap,
/// true)` in `_mi_malloc_generic`): pages whose blocks were all freed by
/// another thread hold their slices until a collect, and the generic path
/// must run one rather than return null.
///
/// The heap lives in an exclusive arena, filled to the last slice: with
/// live blocks, and with pages of one block each that another thread then
/// frees.
#[test]
fn generic_path_reclaims_before_returning_null() {
    let Some((arena, ..)) = exclusive_arena(0, true) else {
        return; // a host that cannot reserve it has nothing to say here
    };
    let h = new_heap_in_arena(arena);
    // One block in each of twelve size classes, a page each. Freed from
    // another thread, the blocks wait on their page's cross-thread list and
    // the page counts as used until a collect looks at it.
    let held: Vec<usize> = [16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256]
        .into_iter()
        .map(|n| mi::heap_malloc(h, n).expose_provenance())
        .filter(|&p| p != 0)
        .collect();
    let touched = held.len();
    assert!(
        touched >= 8,
        "precondition: the arena must hold the pages that starve the retry \
         (only {touched} classes were served)"
    );
    // The rest, largest first, until nothing fits.
    let fill = |size: usize| {
        let mut n = 0usize;
        while !mi::heap_malloc(h, size).is_null() {
            n += 1;
        }
        n
    };
    fill(1 << 20);
    fill(MEDIUM_MAX_OBJ_SIZE);
    fill(1024);
    assert!(
        mi::heap_malloc(h, 2048).is_null(),
        "precondition: no slice is left for a page of another class"
    );
    std::thread::spawn(move || {
        for p in held {
            // SAFETY: live blocks of `h`, each freed once.
            unsafe { mi::free(core::ptr::with_exposed_provenance_mut(p)) };
        }
    })
    .join()
    .expect("remote free thread");
    // Now demand one more class: only the held pages can serve it.
    let p = mi::heap_malloc(h, 512);
    assert!(
        !p.is_null(),
        "a heap holding {touched} pages of freed blocks must reclaim them \
         rather than report out of memory"
    );
    // SAFETY: no block of `h` is used again.
    unsafe { destroy(h) };
}
