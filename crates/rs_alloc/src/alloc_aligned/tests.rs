use super::*;
use crate::alloc::malloc;
use crate::page::Page;
use crate::page_map::safe_ptr_page;
use crate::theap::thread_init;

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

/// `errno` is `code` where the target lets it be read.
fn errno_is(code: i32) -> bool {
    !cfg!(all(unix, not(miri))) || crate::prim::errno() == code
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

/// The page of a live test block.
fn page_of_ptr(p: *mut u8) -> &'static Page {
    // SAFETY: `p` is a live block, so its page is live for the test's use.
    unsafe { safe_ptr_page(p).expect("a page").as_ref() }
}

/// Blocks of up to `size` bytes whose memory was used before (`0xa5`).
fn dirty(size: usize) {
    let v: Vec<*mut u8> = (0..8).map(|_| malloc(size)).collect();
    for p in v {
        // SAFETY: just allocated, `usable_size` bytes; freed once.
        unsafe {
            fill(p, usable_size(p), 0xa5);
            free(p);
        }
    }
}

const ALIGNS: [usize; 7] = [1, 8, 16, 64, 256, 4096, 1 << 16];

/// The zeroed aligned entries: the address at the offset is aligned, the
/// bytes are zero; a bad alignment is `EINVAL`, an overflowing count
/// `ENOMEM`.
#[test]
fn zeroed_aligned_allocations() {
    setup();
    for align in ALIGNS {
        for (size, offset) in [(0, 0), (10, 0), (100, 8), (3000, 24), (70_000, 0)] {
            if offset != 0 && align > PAGE_MAX_OVERALLOC_ALIGN {
                // Refused: below.
                continue;
            }
            dirty(size);
            let z = zalloc_aligned_at(size, align, offset);
            let c = calloc_aligned_at(1, size, align, offset);
            let c0 = if offset == 0 {
                calloc_aligned(size.max(1), 1, align)
            } else {
                calloc_aligned_at(size.max(1), 1, align, offset)
            };
            for p in [z, c, c0] {
                assert!(!p.is_null(), "{size} {align} {offset}");
                assert_eq!(
                    p.addr().wrapping_add(offset) % align,
                    0,
                    "{size} {align} {offset}"
                );
                assert!(check(p, size, 0), "{size} {align} {offset}");
                // SAFETY: allocated above, freed once.
                unsafe { free(p) };
            }
        }
    }
    for align in [0, 3, 24, usize::MAX] {
        crate::prim::set_errno(0);
        assert!(zalloc_aligned_at(8, align, 0).is_null());
        assert!(calloc_aligned(1, 8, align).is_null());
        assert!(errno_is(crate::prim::EINVAL), "{align}");
    }
    crate::prim::set_errno(0);
    assert!(calloc_aligned(usize::MAX, 2, 16).is_null());
    assert!(errno_is(crate::prim::ENOMEM));
    // An offset with an alignment above the over-allocation limit.
    crate::prim::set_errno(0);
    assert!(malloc_aligned_at(8, PAGE_MAX_OVERALLOC_ALIGN * 2, 8).is_null());
    assert!(errno_is(crate::prim::EINVAL));
    // Too large.
    crate::prim::set_errno(0);
    assert!(malloc_aligned(MAX_ALLOC_SIZE - PADDING_SIZE + 1, 64).is_null());
    assert!(errno_is(crate::prim::ENOMEM));
}

/// The `u` aligned entries report the usable size `usable_size` gives.
#[test]
fn umalloc_aligned_reports_the_usable_size() {
    setup();
    for align in ALIGNS {
        for size in [1, 100, 5000] {
            for (p, u) in [umalloc_aligned(size, align), uzalloc_aligned(size, align)] {
                assert_eq!(p.addr() % align, 0);
                // SAFETY: just allocated.
                assert_eq!(u, unsafe { usable_size(p) });
                // SAFETY: allocated above, freed once.
                unsafe { free(p) };
            }
        }
    }
    assert_eq!(umalloc_aligned(8, 3), (ptr::null_mut(), 0));
}

/// An aligned reallocation stays in place when the block still fits and
/// is aligned at the offset, and otherwise moves to an aligned block with
/// the bytes kept.
#[test]
fn realloc_aligned_in_place_or_moved() {
    setup();
    for align in [32, 256, 4096] {
        for offset in [0, 8] {
            // SAFETY: null allocates.
            let p = unsafe { realloc_aligned_at(lb(ptr::null_mut()), 1000, align, offset) };
            assert_eq!(p.addr().wrapping_add(offset) % align, 0);
            fill(p, 1000, 0x11);
            // SAFETY: `p` is live.
            let u = unsafe { usable_size(p) };
            // SAFETY: `p` is live: a shrink within an eighth stays.
            let q = unsafe { realloc_aligned_at(lb(p), u - u / 8, align, offset) };
            assert_eq!(q, p, "{align} {offset}");
            // SAFETY: `q` is live: a grow moves.
            let r = unsafe { realloc_aligned_at(lb(q), 20_000, align, offset) };
            assert_ne!(r, q);
            assert_eq!(r.addr().wrapping_add(offset) % align, 0);
            assert!(check(r, 1000.min(u - u / 8), 0x11), "{align} {offset}");
            // SAFETY: `r` is live: a shrink below an eighth moves.
            let s = unsafe { realloc_aligned_at(lb(r), 100, align, offset) };
            assert_ne!(s, r);
            assert!(check(s, 100, 0x11));
            // SAFETY: freed once.
            unsafe { free(s) };
        }
    }
    // A pointer at an offset moves to the alignment asked for.
    let p = malloc_aligned_at(100, 64, 8);
    fill(p, 100, 0x22);
    // SAFETY: `p` is live.
    let q = unsafe { realloc_aligned(lb(p), 100, 64) };
    assert_eq!(q.addr() % 64, 0);
    assert!(check(q, 100, 0x22));
    // A bad alignment fails and keeps the block.
    crate::prim::set_errno(0);
    // SAFETY: `q` is live, kept on failure.
    assert!(unsafe { realloc_aligned(lb(q), 200, 48) }.is_null());
    assert!(errno_is(crate::prim::EINVAL));
    assert!(check(q, 100, 0x22));
    // Word alignment is the unaligned reallocation (0 bytes: a first byte 0).
    // SAFETY: `q` is live.
    let r = unsafe { realloc_aligned(lb(q), 0, size_of::<usize>()) };
    assert!(!r.is_null() && check(r, 1, 0));
    // SAFETY: freed once.
    unsafe { free(r) };
}

/// The zeroing aligned reallocations keep the first `oldsize` bytes and
/// zero the rest; the counted ones refuse an overflow.
#[test]
fn rezalloc_aligned_zeroes_past_the_old_size() {
    setup();
    let p = malloc_aligned(64, 128);
    fill(p, 64, 0x33);
    dirty(4000);
    // SAFETY: `p` is live.
    let q = unsafe { rezalloc_aligned_sized(lb(p), 32, 4000, 128) };
    assert_eq!(q.addr() % 128, 0);
    // SAFETY: `q` is live.
    let u = unsafe { usable_size(q) };
    // SAFETY: `[32, u)` is in `q`.
    assert!(check(q, 32, 0x33) && check(unsafe { q.add(32) }, u - 32, 0));
    // In place.
    fill(q, u, 0x44);
    // SAFETY: `q` is live.
    let r = unsafe { rezalloc_aligned_at_sized(lb(q), 10, u - 1, 128, 0) };
    assert_eq!(r, q);
    // SAFETY: `[10, u)` is in `r`.
    assert!(check(r, 10, 0x44) && check(unsafe { r.add(10) }, u - 10, 0));
    // Deprecated forms: zero from the usable size.
    fill(r, u, 0x55);
    // SAFETY: `r` is live.
    let s = unsafe { rezalloc_aligned(lb(r), 3 * u, 256) };
    // SAFETY: `s` is live.
    let us = unsafe { usable_size(s) };
    // SAFETY: `[u, us)` is in `s`.
    assert!(check(s, u, 0x55) && check(unsafe { s.add(u) }, us - u, 0));
    // SAFETY: `s` is live.
    let t = unsafe { rezalloc_aligned_at(lb(s), 4 * u, 256, 16) };
    assert_eq!(t.addr().wrapping_add(16) % 256, 0);
    assert!(check(t, u, 0x55));
    // Counted.
    // SAFETY: `t` is live.
    let v = unsafe { recalloc_aligned_sized(lb(t), 2, 100, 8, 64) };
    assert_eq!(v.addr() % 64, 0);
    // SAFETY: `[16, 800)` is in `v`.
    assert!(check(v, 16, 0x55) && check(unsafe { v.add(16) }, 800 - 16, 0));
    // SAFETY: `v` is live.
    let w = unsafe { recalloc_aligned_at_sized(lb(v), 100, 200, 8, 64, 8) };
    assert_eq!(w.addr().wrapping_add(8) % 64, 0);
    assert!(check(w, 16, 0x55));
    // SAFETY: `w` is live.
    let x = unsafe { recalloc_aligned(lb(w), 300, 8, 64) };
    // SAFETY: `x` is live.
    let y = unsafe { recalloc_aligned_at(lb(x), 400, 8, 64, 8) };
    assert!(check(y, 16, 0x55));
    crate::prim::set_errno(0);
    // SAFETY: `y` is live, kept on failure.
    assert!(unsafe { recalloc_aligned(lb(y), usize::MAX, 8, 64) }.is_null());
    assert!(errno_is(crate::prim::ENOMEM));
    // SAFETY: freed once.
    unsafe { free(y) };
}

/// `urealloc_aligned` reports the usable sizes before and after.
#[test]
fn urealloc_aligned_reports_both_sizes() {
    setup();
    let p = malloc_aligned(100, 64);
    // SAFETY: `p` is live.
    let u = unsafe { usable_size(p) };
    // SAFETY: as above.
    let (q, pre, post) = unsafe { urealloc_aligned(lb(p), 3000, 64) };
    assert_eq!(pre, u);
    // SAFETY: `q` is live.
    assert_eq!(post, unsafe { usable_size(q) });
    // SAFETY: null allocates.
    let (r, pre, post) = unsafe { urealloc_aligned(lb(ptr::null_mut()), 10, 64) };
    assert_eq!(pre, 0);
    // SAFETY: `r` is live.
    assert_eq!(post, unsafe { usable_size(r) });
    // SAFETY: freed once.
    unsafe {
        free(q);
        free(r);
    }
}

/// The theap and heap forms place the block in their heap, aligned.
#[test]
fn theap_and_heap_forms() {
    setup();
    let t = thread_init().expect("a theap");
    let h = crate::heap::HeapHandle::new().expect("a heap");
    let heap = h.heap();
    let v = [
        (theap_malloc_aligned(t, 100, 64), 0, false, false),
        (theap_malloc_aligned_at(t, 100, 64, 8), 8, false, false),
        (theap_zalloc_aligned(t, 100, 64), 0, true, false),
        (theap_zalloc_aligned_at(t, 100, 64, 8), 8, true, false),
        (theap_calloc_aligned(t, 10, 10, 64), 0, true, false),
        (theap_calloc_aligned_at(t, 10, 10, 64, 8), 8, true, false),
        (heap_malloc_aligned(heap, 100, 64), 0, false, true),
        (heap_malloc_aligned_at(heap, 100, 64, 8), 8, false, true),
        (heap_zalloc_aligned(heap, 100, 64), 0, true, true),
        (heap_zalloc_aligned_at(heap, 100, 64, 8), 8, true, true),
        (heap_calloc_aligned(heap, 10, 10, 64), 0, true, true),
        (heap_calloc_aligned_at(heap, 10, 10, 64, 8), 8, true, true),
    ];
    for (i, &(p, offset, zero, in_heap)) in v.iter().enumerate() {
        assert_eq!(p.addr().wrapping_add(offset) % 64, 0, "{i}");
        assert_eq!(ptr::eq(page_of_ptr(p).heap(), heap), in_heap, "{i}");
        if zero {
            assert!(check(p, 100, 0), "{i}");
        }
        fill(p, 100, 0x66);
    }
    // SAFETY: each block is live and taken once.
    let w = unsafe {
        [
            (theap_realloc_aligned(t, lb(v[0].0), 5000, 128), 0, false),
            (
                theap_realloc_aligned_at(t, lb(v[1].0), 5000, 128, 8),
                8,
                false,
            ),
            (
                theap_rezalloc_aligned_sized(t, lb(v[2].0), 100, 5000, 128),
                0,
                false,
            ),
            (
                theap_rezalloc_aligned_at_sized(t, lb(v[3].0), 100, 5000, 128, 8),
                8,
                false,
            ),
            (theap_rezalloc_aligned(t, lb(v[4].0), 5000, 128), 0, false),
            (
                theap_recalloc_aligned_sized(t, lb(v[5].0), 100, 5000, 1, 128),
                0,
                false,
            ),
            (heap_realloc_aligned(heap, lb(v[6].0), 5000, 128), 0, true),
            (
                heap_realloc_aligned_at(heap, lb(v[7].0), 5000, 128, 8),
                8,
                true,
            ),
            (
                heap_rezalloc_aligned_sized(heap, lb(v[8].0), 100, 5000, 128),
                0,
                true,
            ),
            (
                heap_rezalloc_aligned_at_sized(heap, lb(v[9].0), 100, 5000, 128, 8),
                8,
                true,
            ),
            (
                heap_recalloc_aligned_sized(heap, lb(v[10].0), 100, 5000, 1, 128),
                0,
                true,
            ),
            (
                heap_recalloc_aligned_at_sized(heap, lb(v[11].0), 100, 5000, 1, 128, 8),
                8,
                true,
            ),
        ]
    };
    for (i, &(p, offset, in_heap)) in w.iter().enumerate() {
        assert_eq!(p.addr().wrapping_add(offset) % 128, 0, "{i}");
        assert_eq!(ptr::eq(page_of_ptr(p).heap(), heap), in_heap, "{i}");
        assert!(check(p, 100, 0x66), "{i}");
    }
    // SAFETY: each block is live and taken once.
    let x = unsafe {
        [
            heap_rezalloc_aligned(heap, lb(w[6].0), 9000, 64),
            heap_rezalloc_aligned_at(heap, lb(w[7].0), 9000, 64, 8),
            heap_recalloc_aligned(heap, lb(w[8].0), 9000, 1, 64),
            heap_recalloc_aligned_at(heap, lb(w[9].0), 9000, 1, 64, 8),
        ]
    };
    for p in x {
        assert!(ptr::eq(page_of_ptr(p).heap(), heap));
        assert!(check(p, 100, 0x66));
    }
    // SAFETY: freed once.
    unsafe {
        for p in w
            .iter()
            .take(6)
            .map(|w| w.0)
            .chain(w[10..].iter().map(|w| w.0))
            .chain(x)
        {
            free(p);
        }
    }
    h.delete();
}

/// The held-block forms: an aligned reallocation of a held block, or an
/// aligned allocation for none.
#[test]
fn realloc_aligned_live_moves_or_allocates() {
    setup();
    let p = realloc_aligned(None, 100, 256);
    assert_eq!(p.addr() % 256, 0);
    fill(p, 100, 0x77);
    // SAFETY: `p` is live, held by the test.
    let b = unsafe { LiveBlock::from_raw(p) };
    let q = realloc_aligned(b, 10_000, 4096);
    assert_eq!(q.addr() % 4096, 0);
    assert!(check(q, 100, 0x77));
    let t = thread_init().expect("a theap");
    // SAFETY: `q` is live, held by the test.
    let b = unsafe { LiveBlock::from_raw(q) };
    // SAFETY: as above.
    let u = unsafe { usable_size(q) };
    assert_eq!(theap_realloc_aligned(t, b, u - 1, 4096), q, "in place");
    // SAFETY: freed once.
    unsafe { free(q) };
}
