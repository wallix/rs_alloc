use std::thread;

use super::*;
use crate::alloc::{malloc, malloc_small, zalloc};
use crate::alloc_aligned::malloc_aligned;
use crate::geometry::SIZE_SIZE;
use crate::page::{PADDING, block_size_of};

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

/// The page of a live test block.
fn page_of_ptr(p: *mut u8) -> &'static Page {
    let page = safe_ptr_page(p).expect("a page");
    // SAFETY: `p` is a live block, so its page is live for the test's use.
    unsafe { page.as_ref() }
}

/// Every sized, aligned and small free gives its block back: the page's
/// count of used blocks drops by one (a second block keeps the page).
#[test]
fn sized_aligned_and_small_frees_free() {
    setup();
    for name in [
        "free_small",
        "free_small_nonnull",
        "free_sized",
        "free_sized_aligned",
        "free_aligned",
        "ufree",
    ] {
        let keep = malloc(48);
        let p = malloc(48);
        let page = page_of_ptr(keep);
        assert!(ptr::eq(page, page_of_ptr(p)), "{name}");
        let used = page.used();
        // SAFETY: a live block, freed once.
        unsafe {
            match name {
                "free_small" => free_small(p),
                "free_small_nonnull" => free_small_nonnull(p),
                "free_sized" => free_sized(p, 48),
                "free_sized_aligned" => free_sized_aligned(p, 48, 16),
                "free_aligned" => free_aligned(p, 16),
                _ => assert_eq!(ufree(p), if PADDING { 48 } else { block_size_of(48) }),
            }
        }
        assert_eq!(page.used(), used - 1, "{name}");
        // SAFETY: allocated above, freed once.
        unsafe { free(keep) };
    }
    // Null is accepted.
    // SAFETY: null.
    unsafe {
        free_small(ptr::null_mut());
        free_sized(ptr::null_mut(), 0);
        free_sized_aligned(ptr::null_mut(), 0, 64);
        free_aligned(ptr::null_mut(), 64);
        assert_eq!(ufree(ptr::null_mut()), 0);
    }
}

/// `ufree` reports the usable size of an aligned (interior) pointer.
#[test]
fn ufree_of_an_aligned_block_is_its_usable_size() {
    setup();
    let p = malloc_aligned(100, 4096);
    assert_eq!(p.addr() % 4096, 0);
    // SAFETY: just allocated.
    let u = unsafe { usable_size(p) };
    assert!(u >= 100);
    // SAFETY: as above, freed once.
    assert_eq!(unsafe { ufree(p) }, u);
}

/// `cfree` frees a block of this allocator and refuses null and memory
/// that no page holds.
#[test]
fn cfree_checks_the_pointer() {
    setup();
    let mut local = [0u64; 4];
    // SAFETY: null and a stack address are in no page.
    unsafe {
        assert!(!cfree(ptr::null_mut()));
        assert!(!cfree(local.as_mut_ptr().cast()));
    }
    let keep = malloc(64);
    let p = malloc(64);
    let page = page_of_ptr(p);
    let used = page.used();
    // SAFETY: a live block, freed once.
    assert!(unsafe { cfree(p) });
    assert_eq!(page.used(), used - 1);
    // SAFETY: allocated above, freed once.
    unsafe { free(keep) };
}

/// `allocated_size` is the block size, at least the usable size.
#[test]
fn allocated_size_is_the_block_size() {
    setup();
    for size in [0, 1, 8, 100, 1000, 10_000, 100_000] {
        let p = malloc(size);
        // SAFETY: just allocated.
        let (a, u) = unsafe { (allocated_size(p), usable_size(p)) };
        assert_eq!(a, page_of_ptr(p).block_size(), "{size}");
        assert!(a >= u && u >= size, "{size}");
        // SAFETY: allocated above, freed once.
        unsafe { free(p) };
    }
    // SAFETY: null.
    assert_eq!(unsafe { allocated_size(ptr::null_mut()) }, 0);
}

/// `thread_id_of` is the owner's id, 0 for null.
#[test]
fn thread_id_of_names_the_owner() {
    setup();
    let p = malloc(32);
    // SAFETY: a live block.
    assert_eq!(unsafe { thread_id_of(p) }, thread_id());
    // SAFETY: null.
    assert_eq!(unsafe { thread_id_of(ptr::null_mut()) }, 0);
    let (q, tid, owner) = thread::spawn(|| {
        let q = malloc(32);
        // SAFETY: a live block.
        (q.expose_provenance(), thread_id(), unsafe {
            thread_id_of(q)
        })
    })
    .join()
    .expect("thread");
    assert_eq!(owner, tid);
    assert_ne!(tid, thread_id());
    // Once its thread exited the page is abandoned (0), or reclaimed by
    // another thread.
    let q = ptr::with_exposed_provenance_mut::<u8>(q);
    // SAFETY: allocated above, freed once.
    unsafe {
        free(p);
        free(q);
    }
}

/// A held block: its sizes, zeroing a range of it, and its free.
#[test]
fn live_block() {
    setup();
    // SAFETY: null.
    assert!(unsafe { LiveBlock::from_raw(ptr::null_mut()) }.is_none());
    let p = malloc(100);
    // SAFETY: `p` is live and held by this test.
    unsafe { ptr::write_bytes(p, 0xa5, 100) };
    // SAFETY: as above.
    let mut b = unsafe { LiveBlock::from_raw(p) }.expect("a block");
    assert_eq!(b.as_ptr(), p);
    // SAFETY: as above.
    assert_eq!(b.usable_size(), unsafe { usable_size(p) });
    assert_eq!(b.allocated_size(), page_of_ptr(p).block_size());
    b.zero(10, 20);
    // Cut at the usable size.
    b.zero(90, usize::MAX);
    // SAFETY: as above.
    let bytes = unsafe { core::slice::from_raw_parts(p, 100) };
    assert!(bytes[..10].iter().all(|&x| x == 0xa5));
    assert!(bytes[10..20].iter().all(|&x| x == 0));
    assert!(bytes[20..90].iter().all(|&x| x == 0xa5));
    assert!(bytes[90..].iter().all(|&x| x == 0));
    let keep = malloc(100);
    let page = page_of_ptr(keep);
    let used = page.used();
    b.free();
    assert_eq!(page.used(), used - 1);
    // SAFETY: allocated above, freed once.
    unsafe { free(keep) };
}

/// The small and word-sized frees take what the small allocations give.
#[test]
fn small_blocks_round_trip() {
    setup();
    for size in [0, 1, SIZE_SIZE, 1000] {
        let p = malloc_small(size);
        let q = zalloc(size);
        // SAFETY: allocated above, freed once.
        unsafe {
            free_small(p);
            free_small_nonnull(q);
        }
    }
}
