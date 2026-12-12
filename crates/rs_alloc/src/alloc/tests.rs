use super::*;
use crate::page::{BIN_HUGE, natural_alignment_of_size, wsize_from_size};
use crate::page_map::safe_ptr_page;
use crate::pages::theap_collect;
use crate::theap::thread_id;

/// Under Miri, arenas of the smallest size (the mock maps them for real).
fn setup() {
    #[cfg(miri)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let kib = (crate::arena::ARENA_MIN_SIZE / 1024) as i64;
            crate::options::option_set(crate::options::ARENA_RESERVE, kib);
        });
    }
}

/// The held block at `p` (`None` for null).
///
/// # Safety
/// `p` is null or a live block of the test's, held until the value is
/// consumed.
unsafe fn lb(p: *mut u8) -> Option<LiveBlock> {
    // SAFETY: the caller's contract.
    unsafe { LiveBlock::from_raw(p) }
}

fn fill(p: *mut u8, n: usize, v: u8) {
    // SAFETY: the callers pass blocks of at least `n` usable bytes.
    unsafe { ptr::write_bytes(p, v, n) };
}

fn check(p: *mut u8, n: usize, v: u8) -> bool {
    // Compare whole slices so Miri can check large blocks in bulk.
    // SAFETY: callers initialized all n bytes and hold the block.
    let bytes = unsafe { core::slice::from_raw_parts(p, n) };
    let expected = [v; 4096];
    bytes
        .chunks(expected.len())
        .all(|part| part == &expected[..part.len()])
}

/// Small sizes: usable at least the request, aligned to the block's
/// natural alignment, writable, and given back.
#[test]
fn small_round_trip() {
    setup();
    let max = if cfg!(miri) { 300 } else { SMALL_SIZE_MAX * 2 };
    let mut v = Vec::new();
    for size in 0..=max {
        let p = malloc(size);
        assert!(!p.is_null(), "{size}");
        // SAFETY: just allocated.
        let usable = unsafe { usable_size(p) };
        assert!(usable >= size, "{size}");
        if PADDING {
            // 0 bytes are asked as a word.
            let asked = if size == 0 { SIZE_SIZE } else { size };
            assert_eq!(usable, asked, "{size}");
        } else {
            assert_eq!(usable, block_size_of(size.max(1)), "{size}");
        }
        let bsize = block_size_of(size.max(1));
        assert_eq!(p.addr() % natural_alignment_of_size(bsize), 0, "{size}");
        fill(p, usable, 0x5a);
        v.push(p);
    }
    for p in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
}

/// A freed block goes to the local free list, and is reused once the
/// page's free list runs out (under `secure` only once enough of the page
/// is free: `MI_SECURE_REUSE_DELAY`).
#[cfg(not(feature = "secure"))]
#[test]
fn freed_blocks_are_reused() {
    setup();
    let p = malloc(40);
    // SAFETY: allocated above.
    unsafe { free(p) };
    let mut v = Vec::new();
    let found = (0..20_000).any(|_| {
        let q = malloc(40);
        v.push(q);
        q == p
    });
    assert!(found);
    for q in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(q) };
    }
}

/// `zalloc` zeroes reused blocks.
#[test]
fn zalloc_zeroes_dirty_blocks() {
    setup();
    let sizes: &[usize] = if cfg!(miri) {
        &[8, 100, 1000, 5000]
    } else {
        &[8, 100, 1000, 5000, 70_000, LARGE_MAX_OBJ_SIZE + 1]
    };
    for &size in sizes {
        let p = malloc(size);
        fill(p, size, 0xff);
        // SAFETY: allocated above.
        unsafe { free(p) };
        let q = zalloc(size);
        assert!(check(q, size, 0), "{size}");
        // SAFETY: allocated above.
        unsafe { free(q) };
    }
}

/// Medium and huge sizes.
#[test]
fn larger_sizes() {
    setup();
    let sizes: &[usize] = if cfg!(miri) {
        &[20_000, 200_000]
    } else {
        &[20_000, 70_000, 200_000, 3 << 20, 40 << 20]
    };
    for &size in sizes {
        let p = malloc(size);
        assert!(!p.is_null());
        // SAFETY: allocated above.
        let usable = unsafe { usable_size(p) };
        assert!(usable >= size);
        // SAFETY: the first and last usable bytes.
        unsafe {
            p.write(1);
            p.add(usable - 1).write(2);
        }
        if size > LARGE_MAX_OBJ_SIZE {
            if !PADDING {
                assert_eq!(usable, crate::os::os_good_alloc_size(size));
            }
            // Full at once, so abandoned (to be freed by whichever
            // thread frees the block).
            assert_eq!(theap_default().queue(BIN_HUGE).count(), 0);
        }
        // SAFETY: allocated above.
        unsafe { free(p) };
    }
}

/// Aligned allocations are aligned, usable for their size, and free
/// through the interior pointer.
#[test]
fn aligned_allocations() {
    setup();
    let aligns: &[usize] = if cfg!(miri) {
        &[8, 64, 4096, 1 << 17]
    } else {
        &[8, 16, 32, 64, 256, 4096, 1 << 16, 1 << 17, 1 << 20, 1 << 22]
    };
    let sizes: &[usize] = &[0, 1, 24, 100, 4000, 70_000];
    for &align in aligns {
        for &size in sizes {
            let p = malloc_aligned(size, align);
            assert!(!p.is_null(), "{size} {align}");
            assert_eq!(p.addr() % align, 0, "{size} {align}");
            // SAFETY: allocated above.
            let usable = unsafe { usable_size(p) };
            assert!(usable >= size, "{size} {align}");
            fill(p, size, 7);
            // SAFETY: allocated above.
            unsafe { free(p) };
        }
    }
    let p = malloc_aligned_at(100, 64, 8);
    assert_eq!((p.addr() + 8) % 64, 0);
    // SAFETY: allocated above.
    unsafe { free(p) };
    assert!(malloc_aligned(8, 3).is_null());
    assert!(malloc_aligned(8, 0).is_null());
}

/// An aligned allocation of `alignment <= size <= SMALL_SIZE_MAX` gets a
/// small page, on every geometry: upstream's `config.h` invariant, which
/// the fixed geometry keeps with a smaller direct table. Power-of-two blocks
/// up to 4 KiB are aligned to their size, in small and medium pages alike
/// (not under `secure`, where the padding makes them larger).
#[test]
fn small_aligned_allocations_stay_in_small_pages() {
    setup();
    let step = if cfg!(miri) { 37 } else { 1 };
    for size in (1..=SMALL_SIZE_MAX).step_by(step) {
        let mut align = 1;
        while align <= size {
            let p = malloc_aligned(size, align);
            assert_eq!(p.addr() % align, 0, "{size} {align}");
            let page = safe_ptr_page(p).expect("a page");
            // SAFETY: `p` is live, so its page is.
            assert!(unsafe { page.as_ref() }.is_small(), "{size} {align}");
            // SAFETY: allocated above.
            unsafe { free(p) };
            align *= 2;
        }
    }
    if crate::page::PADDING {
        return;
    }
    let mut v = Vec::new();
    for bsize in [512, 1024, 2048, 4096] {
        for _ in 0..if cfg!(miri) { 4 } else { 64 } {
            let p = malloc(bsize);
            assert_eq!(p.addr() % bsize, 0, "{bsize}");
            v.push(p);
        }
        let p = malloc_aligned(bsize, bsize);
        assert_eq!(p.addr() % bsize, 0, "{bsize}");
        // SAFETY: `p` is live, so its page is.
        let page = unsafe { safe_ptr_page(p).expect("a page").as_ref() };
        assert_eq!(page.block_size(), bsize, "not over-allocated");
        v.push(p);
    }
    for p in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
}

/// Realloc keeps the bytes, in place when shrinking a little.
#[test]
fn realloc_keeps_bytes() {
    setup();
    // SAFETY: null reallocates as malloc.
    let mut p = unsafe { realloc(ptr::null_mut(), 10) };
    fill(p, 10, 3);
    let mut size = 10;
    for &newsize in &[100usize, 2000, 30_000, 300_000, 1000, 5] {
        // SAFETY: `p` is live.
        let q = unsafe { realloc(p, newsize) };
        assert!(!q.is_null());
        let keep = size.min(newsize);
        assert!(check(q, keep, 3), "{size} -> {newsize}");
        fill(q, newsize, 3);
        p = q;
        size = newsize;
    }
    // SAFETY: `p` is live; a shrink by less than an eighth stays.
    let usable = unsafe { usable_size(p) };
    // SAFETY: as above.
    let q = unsafe { realloc(p, usable - usable / 8) };
    assert_eq!(q, p);
    // SAFETY: freed once.
    unsafe { free(q) };
}

/// A huge block shrunk to at least half its usable size stays in place
/// (its tail reset), keeping its usable size; below half it moves.
#[test]
fn huge_realloc_shrinks_in_place() {
    setup();
    // A negative purge delay keeps blocks from resetting their tail: hold
    // it at upstream's default (Miri's mock has -1), against the tests that
    // set it.
    let _lock = crate::options::test_lock();
    let delay = crate::options::option_get(crate::options::PURGE_DELAY);
    crate::options::option_set(crate::options::PURGE_DELAY, 10);
    let p = malloc(LARGE_MAX_OBJ_SIZE * 8);
    assert!(!p.is_null());
    // SAFETY: just allocated.
    let usable = unsafe { usable_size(p) };
    fill(p, usable, 7);
    let newsize = usable / 2 + 1;
    assert!(newsize > LARGE_MAX_OBJ_SIZE && newsize < usable - usable / REALLOC_SHRINK_FACTOR);
    // SAFETY: `p` is live.
    let q = unsafe { realloc(p, newsize) };
    assert_eq!(q, p, "a huge shrink to half stays in place");
    // SAFETY: `q` is live.
    assert_eq!(unsafe { usable_size(q) }, usable);
    assert!(check(q, newsize, 7));
    // The reset tail stays usable.
    fill(q, usable, 9);
    assert!(check(q, usable, 9));
    // SAFETY: `q` is live.
    let r = unsafe { realloc(q, usable / 2 - 1) };
    assert_ne!(r, q, "below half it moves");
    assert!(check(r, usable / 2 - 1, 9));
    // SAFETY: freed once.
    unsafe { free(r) };
    crate::options::option_set(crate::options::PURGE_DELAY, delay);
}

/// Null is a no-op for free and has no usable size.
#[test]
fn null_pointers() {
    // SAFETY: null is allowed.
    unsafe {
        free(ptr::null_mut());
        assert_eq!(usable_size(ptr::null_mut()), 0);
    }
}

/// Pages that become unused are retired, then freed by a forced collect.
#[test]
fn collect_frees_unused_pages() {
    setup();
    let n = if cfg!(miri) { 300 } else { 5000 };
    let v: Vec<_> = (0..n).map(|_| malloc(256)).collect();
    let theap = theap_default();
    assert!(theap.page_count() >= 2);
    for p in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
    theap_collect(theap, true);
    let small = theap.queue_for_size(256);
    assert_eq!(small.count(), 0);
}

/// Each thread allocates from its own theap.
#[test]
fn threads_have_their_own_theap() {
    setup();
    let p = malloc(16);
    let tid = thread_id();
    let other = std::thread::spawn(move || {
        let q = malloc(16);
        assert_ne!(thread_id(), tid);
        assert!(theap_default().is_initialized());
        // SAFETY: allocated by this thread.
        unsafe { free(q) };
        q.addr()
    })
    .join()
    .expect("thread");
    assert_ne!(other, p.addr());
    // SAFETY: allocated by this thread.
    unsafe { free(p) };
}

/// `good_size` is the usable size of a fresh allocation (with padding,
/// what the block holds; the usable size is then the size asked for).
#[test]
fn good_size_is_the_usable_size() {
    setup();
    for size in [1, 17, 1000, 12_000, 81_000] {
        let p = malloc(size);
        // SAFETY: allocated above.
        let usable = unsafe { usable_size(p) };
        if PADDING {
            assert_eq!(usable, size);
            assert!(good_size(size) >= size);
        } else {
            assert_eq!(good_size(size), usable);
        }
        // SAFETY: freed once.
        unsafe { free(p) };
    }
}

/// With padding, a block freed twice (at once, or after another free) is
/// refused: no block is handed out twice afterwards.
#[cfg(feature = "secure")]
#[test]
fn a_double_free_is_refused() {
    setup();
    let a = malloc(48);
    let b = malloc(48);
    // SAFETY: the double frees under test; `a` and `b` are live blocks, and
    // a refused free touches only their padding.
    unsafe {
        free(a);
        free(a); // the head of `local_free`
        free(b);
        free(a); // found by its padding
    }
    let v: Vec<*mut u8> = (0..64).map(|_| malloc(48)).collect();
    for (i, p) in v.iter().enumerate() {
        assert!(!v[..i].contains(p), "a block handed out twice");
    }
    for p in v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
}

/// With padding, the usable size of an aligned block is the size asked
/// for (what an over-allocation asked for, less the pointer's move).
#[cfg(feature = "secure")]
#[test]
fn padding_keeps_the_size_asked_for() {
    setup();
    for (size, align) in [(1, 1), (24, 8), (100, 64), (3000, 1024), (50, 4096)] {
        let p = malloc_aligned(size, align);
        assert_eq!(p.addr() % align, 0);
        // SAFETY: allocated above.
        let usable = unsafe { usable_size(p) };
        assert!(usable >= size && usable < size + align, "{size} {align}");
        fill(p, size, 7);
        // SAFETY: freed once.
        unsafe { free(p) };
    }
}

/// Under `secure` a freed block is zeroed, and its page's free blocks are
/// reused once an eighth of the page is free.
#[cfg(feature = "secure")]
#[test]
fn freed_blocks_are_zeroed_and_reused_later() {
    setup();
    let v: Vec<*mut u8> = (0..4096).map(|_| malloc(40)).collect();
    for &p in &v {
        fill(p, 40, 0xa5);
    }
    for &p in &v {
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
        // SAFETY: the bytes past the link word of a freed block, which the
        // test still owns the memory of (no allocation in between).
        assert!(check(p.wrapping_add(8), 32, 0), "not zeroed");
    }
    let w: Vec<*mut u8> = (0..4096).map(|_| malloc(40)).collect();
    assert!(w.iter().any(|q| v.contains(q)), "freed blocks never reused");
    for q in w {
        // SAFETY: allocated above, freed once.
        unsafe { free(q) };
    }
}

/// `errno` is `code` where the target lets it be read.
fn errno_is(code: i32) -> bool {
    !cfg!(all(unix, not(miri))) || crate::prim::errno() == code
}

/// The page of a live test block.
fn page_of_ptr(p: *mut u8) -> &'static Page {
    // SAFETY: `p` is a live block, so its page is live for the test's use.
    unsafe { safe_ptr_page(p).expect("a page").as_ref() }
}

/// A block of `size` bytes whose memory was used before (`0xa5`), so a
/// zeroed allocation of the size must clear it.
fn dirty(size: usize) {
    let p = malloc(size);
    // SAFETY: just allocated, `usable_size` bytes.
    fill(p, unsafe { usable_size(p) }, 0xa5);
    // SAFETY: allocated above, freed once.
    unsafe { free(p) };
}

/// `calloc` zeroes `count * size` bytes; an overflowing product fails with
/// `ENOMEM`, as a request the generic path refuses.
#[test]
fn calloc_zeroes_and_refuses_overflow() {
    setup();
    for (count, size) in [(1, 0), (0, 8), (3, 7), (10, 100), (1, 5000), (100, 1000)] {
        dirty(count * size);
        let p = calloc(count, size);
        assert!(!p.is_null());
        // SAFETY: just allocated.
        let usable = unsafe { usable_size(p) };
        assert!(check(p, usable, 0), "{count} * {size}");
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
    for (count, size) in [(usize::MAX, 2), (2, usize::MAX / 2 + 1), (1, usize::MAX)] {
        crate::prim::set_errno(0);
        assert!(calloc(count, size).is_null());
        assert!(errno_is(crate::prim::ENOMEM));
    }
}

/// `mallocn` checks the product, and does not zero.
#[test]
fn mallocn_checks_the_product() {
    setup();
    let p = mallocn(4, 25);
    assert!(!p.is_null());
    // SAFETY: just allocated.
    assert!(unsafe { usable_size(p) } >= 100);
    // SAFETY: allocated above, freed once.
    unsafe { free(p) };
    crate::prim::set_errno(0);
    assert!(mallocn(usize::MAX / 2, 3).is_null());
    assert!(errno_is(crate::prim::ENOMEM));
}

/// The small entries, in bytes and in words, zeroed or not; a request
/// above the small sizes is a full allocation.
#[test]
fn small_allocations() {
    setup();
    for size in [0, 1, 8, 24, 100, SMALL_SIZE_MAX] {
        let p = malloc_small(size);
        // SAFETY: just allocated.
        assert!(unsafe { usable_size(p) } >= size);
        dirty(size);
        let z = zalloc_small(size);
        // SAFETY: just allocated.
        assert!(check(z, unsafe { usable_size(z) }, 0), "{size}");
        // SAFETY: allocated above, freed once.
        unsafe {
            free(p);
            free(z);
        }
    }
    for wsize in [0, 1, 3, SMALL_SIZE_MAX / SIZE_SIZE] {
        let p = wmalloc_small(wsize);
        // SAFETY: just allocated.
        assert!(unsafe { usable_size(p) } >= wsize * SIZE_SIZE);
        dirty(wsize * SIZE_SIZE);
        let z = wzalloc_small(wsize);
        // SAFETY: just allocated.
        assert!(check(z, unsafe { usable_size(z) }, 0), "{wsize}");
        // SAFETY: allocated above, freed once.
        unsafe {
            free(p);
            free(z);
        }
    }
    let big = malloc_small(SMALL_SIZE_MAX + 1);
    // SAFETY: just allocated.
    assert!(unsafe { usable_size(big) } > SMALL_SIZE_MAX);
    // SAFETY: allocated above, freed once.
    unsafe { free(big) };
    assert_eq!(wsize_from_size(0), 0);
    assert_eq!(wsize_from_size(1), 1);
    assert_eq!(wsize_from_size(SIZE_SIZE + 1), 2);
}

/// The `u` entries report the usable size `usable_size` gives.
#[test]
fn umalloc_reports_the_usable_size() {
    setup();
    for size in [0, 1, 16, 100, 1000, 20_000, 200_000] {
        for (name, (p, u)) in [
            ("umalloc", umalloc(size)),
            ("uzalloc", uzalloc(size)),
            ("umalloc_small", umalloc_small(size)),
            ("uzalloc_small", uzalloc_small(size)),
            ("ucalloc", ucalloc(1, size)),
        ] {
            assert!(!p.is_null(), "{name} {size}");
            // SAFETY: just allocated.
            assert_eq!(u, unsafe { usable_size(p) }, "{name} {size}");
            if name.contains('z') || name == "ucalloc" {
                assert!(check(p, u, 0), "{name} {size}");
            }
            // SAFETY: allocated above, freed once.
            unsafe { free(p) };
        }
    }
    crate::prim::set_errno(0);
    assert_eq!(ucalloc(usize::MAX, 2), (ptr::null_mut(), 0));
    assert!(errno_is(crate::prim::ENOMEM));
}

/// `realloc` of null allocates; to 0 bytes it moves to a block whose
/// first byte is 0; `reallocn` checks the product and keeps the block.
#[test]
fn realloc_edges() {
    setup();
    // SAFETY: null.
    let p = unsafe { realloc(ptr::null_mut(), 0) };
    assert!(!p.is_null());
    fill(p, 1, 0xff);
    // SAFETY: `p` is live.
    let q = unsafe { realloc(p, 0) };
    assert!(!q.is_null() && q != p);
    assert!(check(q, 1, 0));
    // SAFETY: `q` is live.
    let r = unsafe { reallocn(lb(q), 10, 10) };
    // SAFETY: `r` is live.
    assert!(unsafe { usable_size(r) } >= 100);
    crate::prim::set_errno(0);
    // SAFETY: `r` is live, kept on failure.
    assert!(unsafe { reallocn(lb(r), usize::MAX, 2) }.is_null());
    assert!(errno_is(crate::prim::ENOMEM));
    // SAFETY: `r` is live, freed once.
    unsafe { free(r) };
}

/// `reallocf` frees the block when the reallocation fails; `realloc`
/// keeps it.
#[test]
fn reallocf_frees_on_failure() {
    setup();
    let keep = malloc(40);
    let p = malloc(40);
    let page = page_of_ptr(keep);
    assert!(ptr::eq(page, page_of_ptr(p)));
    let used = page.used();
    // SAFETY: `p` is live, kept on failure.
    assert!(unsafe { realloc(p, usize::MAX) }.is_null());
    assert_eq!(page.used(), used);
    // SAFETY: `p` is live; freed on failure.
    assert!(unsafe { reallocf(lb(p), usize::MAX) }.is_null());
    assert_eq!(page.used(), used - 1);
    // SAFETY: null allocates.
    let q = unsafe { reallocf(lb(ptr::null_mut()), 8) };
    // SAFETY: allocated above, freed once.
    unsafe {
        free(q);
        free(keep);
    }
}

/// `rezalloc_sized` keeps the first `oldsize` bytes and zeroes the rest up
/// to the usable size, in place and on a move; the deprecated `rezalloc`
/// zeroes from the old usable size.
#[test]
fn rezalloc_zeroes_past_the_old_size() {
    setup();
    // A move.
    let p = malloc(64);
    // SAFETY: just allocated.
    let u = unsafe { usable_size(p) };
    fill(p, u, 0xaa);
    dirty(1000);
    // SAFETY: `p` is live.
    let q = unsafe { rezalloc_sized(lb(p), 16, 1000) };
    assert_ne!(q, p);
    // SAFETY: `q` is live.
    let uq = unsafe { usable_size(q) };
    assert!(check(q, 16, 0xaa));
    // SAFETY: `[16, uq)` is in `q`.
    assert!(check(unsafe { q.add(16) }, uq - 16, 0));
    // In place: a shrink by less than an eighth.
    fill(q, uq, 0xbb);
    // SAFETY: `q` is live.
    let r = unsafe { rezalloc_sized(lb(q), 100, uq - 1) };
    assert_eq!(r, q);
    assert!(check(r, 100, 0xbb));
    // SAFETY: `[100, uq)` is in `r`.
    assert!(check(unsafe { r.add(100) }, uq - 100, 0));
    // `rezalloc`: the old usable bytes are kept.
    fill(r, uq, 0xcc);
    // SAFETY: `r` is live.
    let s = unsafe { rezalloc(lb(r), 4 * uq) };
    // SAFETY: `s` is live.
    let us = unsafe { usable_size(s) };
    assert!(check(s, uq, 0xcc));
    // SAFETY: `[uq, us)` is in `s`.
    assert!(check(unsafe { s.add(uq) }, us - uq, 0));
    // Null: zeroed.
    dirty(300);
    // SAFETY: null.
    let z = unsafe { rezalloc_sized(lb(ptr::null_mut()), 0, 300) };
    assert!(check(z, 300, 0));
    // SAFETY: allocated above, freed once.
    unsafe {
        free(s);
        free(z);
    }
}

/// `recalloc_sized` counts in elements and refuses an overflow (the block
/// kept).
#[test]
fn recalloc_counts_elements() {
    setup();
    // SAFETY: null.
    let p = unsafe { recalloc_sized(lb(ptr::null_mut()), 0, 4, 8) };
    assert!(check(p, 32, 0));
    fill(p, 32, 1);
    // SAFETY: `p` is live.
    let q = unsafe { recalloc_sized(lb(p), 2, 100, 8) };
    assert!(check(q, 16, 1));
    // SAFETY: `[16, 800)` is in `q`.
    assert!(check(unsafe { q.add(16) }, 800 - 16, 0));
    crate::prim::set_errno(0);
    // SAFETY: `q` is live, kept on failure.
    assert!(unsafe { recalloc_sized(lb(q), 100, usize::MAX, 8) }.is_null());
    assert!(errno_is(crate::prim::ENOMEM));
    // SAFETY: `q` is live.
    let r = unsafe { recalloc(lb(q), 200, 8) };
    assert!(check(r, 16, 1));
    // SAFETY: allocated above, freed once.
    unsafe { free(r) };
}

/// `expand` keeps the block when it holds the new size, and fails
/// otherwise; always with padding.
#[test]
fn expand_is_in_place_only() {
    setup();
    let p = malloc(100);
    // SAFETY: `p` is live.
    let u = unsafe { usable_size(p) };
    // SAFETY: as above.
    unsafe {
        assert!(expand(lb(ptr::null_mut()), 1).is_null());
        assert!(expand(lb(p), u + 1).is_null());
        if PADDING {
            assert!(expand(lb(p), 10).is_null());
        } else {
            assert_eq!(expand(lb(p), u), p);
            assert_eq!(expand(lb(p), 10), p);
        }
        free(p);
    }
}

/// `urealloc` reports the usable sizes before and after.
#[test]
fn urealloc_reports_both_sizes() {
    setup();
    let (p, UsableSizes { pre, post }) = urealloc(None, 50);
    assert_eq!(pre, 0);
    // SAFETY: `p` is live.
    assert_eq!(post, Some(unsafe { usable_size(p) }));
    // SAFETY: `p` is live.
    let (q, UsableSizes { pre, post }) = unsafe { urealloc(lb(p), 5000) };
    assert!(pre >= 50);
    // SAFETY: `q` is live.
    assert_eq!(post, Some(unsafe { usable_size(q) }));
    // SAFETY: `q` is live, kept on failure.
    let (r, UsableSizes { pre, post }) = unsafe { urealloc(lb(q), usize::MAX) };
    assert!(r.is_null() && post.is_none());
    // SAFETY: as above.
    assert_eq!(pre, unsafe { usable_size(q) });
    // SAFETY: freed once.
    unsafe { free(q) };
}

/// The theap forms allocate from the theap given.
#[test]
fn theap_forms() {
    setup();
    let t = crate::theap::thread_init().expect("a theap");
    let p = theap_malloc(t, 10);
    let z = theap_zalloc(t, 10);
    let c = theap_calloc(t, 5, 2);
    let s = theap_malloc_small(t, 10);
    let zs = theap_zalloc_small(t, 10);
    let w = theap_wmalloc_small(t, 2);
    let wz = theap_wzalloc_small(t, 2);
    for q in [p, z, c, s, zs, w, wz] {
        assert!(!q.is_null());
        assert!(ptr::eq(page_of_ptr(q).heap(), t.heap()));
    }
    for q in [z, c, zs] {
        assert!(check(q, 10, 0));
    }
    // Two words: 8 bytes on a 32-bit target.
    assert!(check(wz, 2 * size_of::<usize>(), 0));
    fill(p, 10, 4);
    // SAFETY: `p` is live.
    let p = unsafe { theap_realloc(t, lb(p), 3000) };
    assert!(check(p, 10, 4));
    // SAFETY: `p` is live.
    let p = unsafe { theap_rezalloc_sized(t, lb(p), 10, 6000) };
    // SAFETY: `[10, 6000)` is in `p`.
    assert!(check(p, 10, 4) && check(unsafe { p.add(10) }, 5990, 0));
    // SAFETY: `p` is live.
    let p = unsafe { theap_rezalloc(t, lb(p), 9000) };
    // SAFETY: `p` is live.
    let p = unsafe { theap_recalloc_sized(t, lb(p), 9000, 1, 10_000) };
    // SAFETY: `p` is live.
    let p = unsafe { theap_reallocf(t, lb(p), 20) };
    assert!(check(p, 10, 4));
    let b = Some(
        // SAFETY: `p` is live, held by the test.
        unsafe { LiveBlock::from_raw(p) }.expect("a block"),
    );
    let p = theap_realloc(t, b, 40_000);
    assert!(check(p, 10, 4));
    let q = theap_realloc(t, None, 8);
    // SAFETY: allocated above, freed once.
    unsafe {
        for r in [p, q, z, c, s, zs, w, wz] {
            free(r);
        }
    }
}

/// `realloc_live` of a held block, or of none.
#[test]
fn realloc_live_moves_or_allocates() {
    setup();
    let p = realloc_live(None, 24);
    fill(p, 24, 6);
    // SAFETY: `p` is live, held by the test.
    let b = unsafe { LiveBlock::from_raw(p) };
    let q = realloc_live(b, 2400);
    assert_ne!(q, p);
    assert!(check(q, 24, 6));
    // SAFETY: `q` is live, held by the test.
    let b = unsafe { LiveBlock::from_raw(q) };
    // SAFETY: as above.
    let u = unsafe { usable_size(q) };
    assert_eq!(realloc_live(b, u - u / 8), q, "in place");
    // SAFETY: freed once.
    unsafe { free(q) };
}

/// The heap forms allocate in the heap given, through the calling
/// thread's theap of it; a reallocation stays in place only within the
/// heap of the reallocating theap.
#[test]
fn heap_forms() {
    setup();
    let h = crate::heap::HeapHandle::new().expect("a heap");
    let heap = h.heap();
    let p = heap_malloc(heap, 100);
    let z = heap_zalloc(heap, 100);
    let c = heap_calloc(heap, 10, 10);
    let n = heap_mallocn(heap, 10, 10);
    let s = heap_malloc_small(heap, 100);
    let zs = heap_zalloc_small(heap, 100);
    for q in [p, z, c, n, s, zs] {
        assert!(!q.is_null());
        assert!(ptr::eq(page_of_ptr(q).heap(), heap));
    }
    for q in [z, c, zs] {
        assert!(check(q, 100, 0));
    }
    crate::prim::set_errno(0);
    assert!(heap_mallocn(heap, usize::MAX, 2).is_null());
    assert!(errno_is(crate::prim::ENOMEM));
    fill(p, 100, 2);
    // SAFETY: `p` is live.
    let u = unsafe { usable_size(p) };
    // SAFETY: as above: in place within its heap.
    let p2 = unsafe { heap_realloc(heap, lb(p), u - 1) };
    assert_eq!(p2, p);
    // SAFETY: as above: the default theap is of the main heap, so it moves.
    let p3 = unsafe { realloc(p2, u - 1) };
    assert_ne!(p3, p2);
    assert!(!ptr::eq(page_of_ptr(p3).heap(), heap));
    // With padding the usable size is the size asked for: 99 bytes move.
    assert!(check(p3, 99, 2));
    // SAFETY: `p3` is live: back into the heap.
    let p4 = unsafe { heap_reallocn(heap, lb(p3), 2, 1000) };
    assert!(ptr::eq(page_of_ptr(p4).heap(), heap));
    assert!(check(p4, 99, 2));
    // SAFETY: `p4` is live.
    let p5 = unsafe { heap_rezalloc_sized(heap, lb(p4), 99, 4000) };
    // SAFETY: `[99, 4000)` is in `p5`.
    assert!(check(p5, 99, 2) && check(unsafe { p5.add(99) }, 3901, 0));
    // SAFETY: `p5` is live.
    let p6 = unsafe { heap_recalloc_sized(heap, lb(p5), 4000, 2, 4000) };
    // SAFETY: `p6` is live.
    let p7 = unsafe { heap_rezalloc(heap, lb(p6), 9000) };
    // SAFETY: `p7` is live.
    let p8 = unsafe { heap_recalloc(heap, lb(p7), 3, 4000) };
    assert!(check(p8, 99, 2));
    let keep = heap_malloc(heap, 4000);
    let page = page_of_ptr(keep);
    // SAFETY: `p8` is live.
    let p9 = unsafe { heap_reallocf(heap, lb(p8), 4000) };
    assert!(ptr::eq(page_of_ptr(p9).heap(), heap));
    let used = page.used();
    if ptr::eq(page, page_of_ptr(p9)) {
        // SAFETY: `p9` is live: freed on failure.
        assert!(unsafe { heap_reallocf(heap, lb(p9), usize::MAX) }.is_null());
        assert_eq!(page.used(), used - 1);
    } else {
        // SAFETY: freed once.
        unsafe { free(p9) };
    }
    // SAFETY: allocated above, freed once.
    unsafe {
        for q in [z, c, n, s, zs, keep] {
            free(q);
        }
    }
    h.delete();
}
