//! Hardening gates. In every build: heaps draw distinct key streams and the
//! free lists survive churn. Under `secure` (upstream's `MI_SECURE=4`): a
//! popped block keeps no link, frees of interior pointers from another
//! thread pass the checks, and each mitigation fires (`mitigations`): a
//! scenario runs in a child process (an abort kills whoever runs it) and
//! the parent asserts how the child ended. SIGABRT is the mitigation
//! refusing; a survival or another signal means the corruption went unseen.

use rs_alloc::tooling::mimalloc as mi;

/// A heap of its own and this thread's theap of it, with the handle that
/// [`delete`] takes back.
fn heap_and_theap() -> (
    core::ptr::NonNull<mi::MiHeap>,
    &'static mi::MiHeap,
    &'static mi::Theap,
) {
    let raw = mi::Heap::new().expect("a heap").into_raw();
    // SAFETY: a live heap, deleted only by `delete`.
    let heap = unsafe { raw.as_ref() };
    let theap = mi::heap_get_theap(heap).expect("a theap");
    // SAFETY: a theap of this thread, freed only with its heap.
    (raw, heap, unsafe { theap.as_ref() })
}

/// Delete a heap of [`heap_and_theap`]; its live blocks move to the main
/// heap.
fn delete(raw: core::ptr::NonNull<mi::MiHeap>) {
    // SAFETY: the handle `heap_and_theap` made, not used again.
    unsafe { mi::Heap::from_raw(raw.as_ptr()) }
        .expect("a heap")
        .delete();
}

/// Two heaps must not share a stream (their page keys would correlate).
#[test]
fn csprng_streams_differ_per_heap() {
    let (h1, _, t1) = heap_and_theap();
    let (h2, _, t2) = heap_and_theap();
    let a: Vec<usize> = (0..8).map(|_| t1.random_next()).collect();
    let b: Vec<usize> = (0..8).map(|_| t2.random_next()).collect();
    assert_ne!(a, b, "per-heap CSPRNG streams collided");
    delete(h1);
    delete(h2);
}

/// Theaps given the same sampling seed draw different key streams: the
/// seed sets the sampling countdown alone.
#[cfg(feature = "guarded")]
#[test]
fn guarded_sample_seed_leaves_the_key_stream_alone() {
    use rs_alloc::capi::theap::theap_guarded_set_sample_rate;
    let (h1, _, a) = heap_and_theap();
    let (h2, _, b) = heap_and_theap();
    theap_guarded_set_sample_rate(a, 1000, 1234);
    theap_guarded_set_sample_rate(b, 1000, 1234);
    let ka: Vec<usize> = (0..8).map(|_| a.random_next()).collect();
    let kb: Vec<usize> = (0..8).map(|_| b.random_next()).collect();
    assert_ne!(ka, kb, "a sampling seed made two theaps' key streams equal");
    delete(h1);
    delete(h2);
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
                mi::free(p);
            }
        } else {
            let size = 8 + (rng() as usize) % 3000;
            let p = mi::malloc(size);
            assert!(!p.is_null());
            let tag = (i as u8) | 1;
            // SAFETY: fresh live block.
            unsafe {
                assert!(mi::usable_size(p) >= size);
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
            mi::free(p);
        }
    }
}

/// The first word is clear on allocation, including after a round of frees:
/// the encoded link does not leak to the caller.
#[test]
#[cfg(feature = "secure")]
fn popped_block_keeps_no_link() {
    for round in 0..2 {
        let blocks: Vec<*mut u8> = (0..64).map(|_| mi::malloc(48)).collect();
        for &p in &blocks {
            assert!(!p.is_null());
            // SAFETY: a live block of at least 48 bytes; the allocator wrote
            // its first word when it carved or freed it.
            let w = unsafe { p.cast::<usize>().read() };
            assert_eq!(w, 0, "round {round}: a popped block kept its link");
        }
        for p in blocks {
            // SAFETY: live blocks from `malloc`, freed once.
            unsafe { mi::free(p) };
        }
    }
}

/// Freed pages drive arena purges (the RSS lever). Counter-first: a
/// deterministic count, not a timing. `mi_arenas_purge` runs the purges
/// due at once.
#[test]
#[cfg_attr(miri, ignore)] // the mock's purges are no-ops
fn purge_returns_memory() {
    const PURGE_DELAY: usize = 15;
    let delay = rs_alloc::capi::options::option_get(PURGE_DELAY);
    rs_alloc::capi::options::option_set(PURGE_DELAY, 10);
    let before = mi::stats_get().arena_purges.total;
    let size = 1 << 20; // a page of its own
    let ps: Vec<*mut u8> = (0..24).map(|_| mi::malloc(size)).collect();
    for &p in &ps {
        assert!(!p.is_null());
        // SAFETY: live block; touched to commit.
        unsafe { core::ptr::write_bytes(p, 1, size) };
    }
    // Every other block first: its arena stays in use.
    for p in ps.iter().step_by(2) {
        // SAFETY: tracked live blocks, each freed once.
        unsafe { mi::free(*p) };
    }
    rs_alloc::capi::arena::arenas_purge();
    let after = mi::stats_get().arena_purges.total;
    for p in ps.iter().skip(1).step_by(2) {
        // SAFETY: the blocks not freed above, each freed once.
        unsafe { mi::free(*p) };
    }
    rs_alloc::capi::options::option_set(PURGE_DELAY, delay);
    assert!(after > before, "no slices purged: {before} -> {after}");
}

/// The checks of `secure` accept frees from another thread of huge blocks
/// with an odd offset or a large alignment, an over-aligned block, a
/// guarded object (with `guarded`) and aligned-at blocks from full pages.
/// The child collects both heaps, so a false positive is seen: as an abort,
/// or as a report.
#[cfg(feature = "secure")]
#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn remote_frees_of_interior_and_guarded_blocks_are_accepted() {
    const MARKER: &str = "RS_ALLOC_REMOTE_ACCEPT_CHILD";
    const TEST: &str = "remote_frees_of_interior_and_guarded_blocks_are_accepted";
    if std::env::var(MARKER).is_ok() {
        let mut ps = vec![
            mi::malloc_aligned_at(40 << 20, 16, 3),
            mi::malloc_aligned_at(40 << 20, 1 << 20, 0),
            mi::malloc_aligned(300 * 1024, 64 * 1024),
        ];
        // Interior pointers on small pages, enough to fill several.
        for _ in 0..4096 {
            ps.push(mi::malloc_aligned_at(100, 128, 8));
        }
        let (raw, heap, theap) = heap_and_theap();
        #[cfg(feature = "guarded")]
        {
            use rs_alloc::capi::theap::{
                theap_guarded_set_sample_rate, theap_guarded_set_size_bound,
            };
            theap_guarded_set_size_bound(theap, 1, 64 * 1024);
            theap_guarded_set_sample_rate(theap, 1, 1);
        }
        let _ = theap;
        ps.push(mi::heap_malloc(heap, 500));
        assert!(ps.iter().all(|p| !p.is_null()));
        let addrs: Vec<usize> = ps.iter().map(|p| p.expose_provenance()).collect();
        std::thread::spawn(move || {
            // In reverse, so the first free into each page is not the
            // page's first block.
            for a in addrs.into_iter().rev() {
                // SAFETY: live blocks of the parent thread, each freed once.
                unsafe { mi::free(core::ptr::with_exposed_provenance_mut(a)) };
            }
        })
        .join()
        .expect("remote free thread");
        mi::heap_collect(heap, true);
        delete(raw);
        mi::collect(true);
        std::process::exit(0);
    }
    let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .env(MARKER, "1")
        .env("MIMALLOC_SHOW_ERRORS", "1")
        .args([TEST, "--exact", "--nocapture"])
        .output()
        .expect("spawn child");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && !all.contains("error"),
        "child failed ({}):\n{all}",
        out.status
    );
}

/// The mitigations fire.
#[cfg(all(feature = "secure", unix, not(miri)))]
mod mitigations {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    use super::mi;

    const MARKER: &str = "RS_ALLOC_V3_SECURE_CHILD";
    const SURVIVED: &str = "child survived";
    const SIGABRT: i32 = 6;

    /// Run this test binary again with `scenario` in [`MARKER`]; the output and
    /// the signal that ended the child, if any.
    fn run_child(scenario: &str, test: &str) -> (String, Option<i32>) {
        let exe = std::env::current_exe().expect("current_exe");
        let out = Command::new(exe)
            .env(MARKER, scenario)
            .args([test, "--exact", "--test-threads=1", "--nocapture"])
            .output()
            .expect("spawn child");
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (output, out.status.signal())
    }

    /// The scenario this process runs as a child, if it is one.
    fn child() -> Option<String> {
        std::env::var(MARKER).ok()
    }

    fn assert_aborts(scenario: &str, test: &str) {
        let (output, signal) = run_child(scenario, test);
        assert!(
            !output.contains(SURVIVED),
            "[{scenario}] not detected\n{output}"
        );
        assert_eq!(signal, Some(SIGABRT), "[{scenario}] not an abort\n{output}");
    }

    /// The child dies of an access to a guard page: SIGSEGV (SIGBUS on some
    /// BSDs), after it reached the line before.
    fn assert_faults(scenario: &str, test: &str) {
        let (output, signal) = run_child(scenario, test);
        assert!(
            !output.contains(SURVIVED),
            "[{scenario}] no guard page\n{output}"
        );
        assert!(
            output.contains("touching the guard"),
            "[{scenario}] died early\n{output}"
        );
        assert!(
            matches!(signal, Some(libc::SIGSEGV | libc::SIGBUS)),
            "[{scenario}] not a fault: {signal:?}\n{output}"
        );
    }

    /// The OS page size.
    fn os_page_size() -> usize {
        // SAFETY: `sysconf` reads a configuration value.
        usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).expect("a page size")
    }

    /// Write one byte at `addr`, announcing it first, then report survival.
    fn touch(p: *mut u8, addr: usize) -> ! {
        println!("touching the guard at {addr:#x}");
        // SAFETY: the access under test: a guard page, which faults; `p`
        // carries the provenance of the memory around it.
        unsafe { p.with_addr(addr).write_volatile(0x41) };
        println!("{SURVIVED}");
        std::process::exit(0);
    }

    /// A write past the size asked for reaches the padding of the 48-byte
    /// bin's block (40 bytes asked, 8 of padding): its free aborts, from the
    /// owning thread or another one.
    fn overflow_child(remote: bool) -> ! {
        let p = mi::malloc(40);
        assert!(!p.is_null());
        // SAFETY: the overflow under test, inside the block's own slot.
        unsafe { p.add(40).write(0x41) };
        let addr = p.expose_provenance();
        // SAFETY: a live block, freed once.
        let free = move || unsafe { mi::free(std::ptr::with_exposed_provenance_mut(addr)) };
        if remote {
            std::thread::spawn(free).join().expect("free thread");
        } else {
            free();
        }
        println!("{SURVIVED}");
        std::process::exit(0);
    }

    #[test]
    fn an_overflow_aborts_the_free() {
        match child().as_deref() {
            Some("local") => overflow_child(false),
            Some(_) => return,
            None => {}
        }
        assert_aborts("local", "mitigations::an_overflow_aborts_the_free");
    }

    #[test]
    fn an_overflow_aborts_a_cross_thread_free() {
        match child().as_deref() {
            Some("remote") => overflow_child(true),
            Some(_) => return,
            None => {}
        }
        assert_aborts(
            "remote",
            "mitigations::an_overflow_aborts_a_cross_thread_free",
        );
    }

    /// A link of the free list overwritten through a freed block (a write
    /// after free) decodes to garbage: the allocation that pops it aborts.
    #[test]
    fn a_poisoned_link_aborts() {
        match child().as_deref() {
            Some("poison") => {
                let blocks: Vec<*mut u8> = (0..64).map(|_| mi::malloc(64)).collect();
                for &p in &blocks {
                    // SAFETY: allocated above, freed once.
                    unsafe { mi::free(p) };
                }
                for &p in &blocks {
                    // SAFETY: the write after free under test: the link word.
                    unsafe { p.cast::<usize>().write(0x4141_4141) };
                }
                for _ in 0..10_000 {
                    std::hint::black_box(mi::malloc(64));
                }
                println!("{SURVIVED}");
                std::process::exit(0);
            }
            Some(_) => return,
            None => {}
        }
        assert_aborts("poison", "mitigations::a_poisoned_link_aborts");
    }

    /// A write running off the end of a huge block (a singleton page) hits the
    /// guard page right after the block, before any other memory.
    #[test]
    fn a_write_past_a_huge_block_faults() {
        match child().as_deref() {
            Some("huge") => {
                let n = (1 << 20) + 1000;
                let p = mi::malloc(n);
                assert!(!p.is_null());
                let page = rs_alloc::tooling::page_map::safe_ptr_page(p).expect("a page");
                // SAFETY: the page of the live block `p`.
                let page = unsafe { page.as_ref() };
                let end = page.page_start().addr() + page.block_size();
                let guard = end.next_multiple_of(os_page_size());
                // SAFETY: the last byte of the block's slot, inside the block.
                unsafe { p.with_addr(end - 1).write_volatile(0x41) };
                touch(p, guard)
            }
            Some(_) => return,
            None => {}
        }
        assert_faults("huge", "mitigations::a_write_past_a_huge_block_faults");
    }

    /// The guard slice in front of an arena's info, and the guard page that
    /// ends it, fault.
    #[test]
    fn a_write_to_an_arena_guard_faults() {
        use rs_alloc::tooling::arena::subproc_main;
        use rs_alloc::tooling::geometry::ARENA_SLICE_SIZE;
        let arena_start = || {
            let p = mi::malloc(64); // an arena exists
            assert!(!p.is_null());
            let arena = subproc_main().arena_from_index(0).expect("an arena");
            (p, arena.start().addr(), arena.info_slices())
        };
        match child().as_deref() {
            Some("front") => {
                let (p, start, _) = arena_start();
                touch(p, start + ARENA_SLICE_SIZE - 1)
            }
            Some("end") => {
                let (p, start, info_slices) = arena_start();
                touch(p, start + info_slices * ARENA_SLICE_SIZE - 1)
            }
            Some(_) => return,
            None => {}
        }
        assert_faults("front", "mitigations::a_write_to_an_arena_guard_faults");
        assert_faults("end", "mitigations::a_write_to_an_arena_guard_faults");
    }

    /// The page metadata of a page allocated from the OS directly (an
    /// alignment above a slice) lies between guard pages.
    #[test]
    fn a_write_around_os_page_meta_faults() {
        let meta = || {
            let p = mi::malloc_aligned(4096, 1 << 22);
            assert!(!p.is_null());
            let page = rs_alloc::tooling::page_map::safe_ptr_page(p).expect("a page");
            (p, page.as_ptr().addr())
        };
        match child().as_deref() {
            Some("before") => {
                let (p, meta) = meta();
                touch(p, meta - 1)
            }
            Some("after") => {
                let (p, meta) = meta();
                touch(p, (meta + 1).next_multiple_of(os_page_size()))
            }
            Some(_) => return,
            None => {}
        }
        assert_faults("before", "mitigations::a_write_around_os_page_meta_faults");
        assert_faults("after", "mitigations::a_write_around_os_page_meta_faults");
    }
}
