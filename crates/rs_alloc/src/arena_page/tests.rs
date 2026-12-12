use super::*;
use crate::arena::ARENA_PAGES_META;
use crate::heap::HeapHandle;
use crate::page::{bin, bin_size, block_size_of};
use crate::page_map::{PAGE_META_IS_SEPARATED, ptr_page, safe_ptr_page};
use crate::theap::heap_theap;

/// A theap of a heap of the test's own, deleted on drop. A regular
/// `page_alloc` first takes an abandoned page of the theap's heap: one of
/// the main heap could be another test's, with blocks in use that a
/// `page_free_prim` here would free under it.
struct TestTheap {
    heap: Option<HeapHandle>,
    theap: &'static Theap,
}

impl Drop for TestTheap {
    fn drop(&mut self) {
        if let Some(heap) = self.heap.take() {
            heap.delete();
        }
    }
}

fn setup() -> TestTheap {
    #[cfg(miri)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let kib = (crate::arena::ARENA_MIN_SIZE / 1024) as i64;
            crate::options::option_set(23, kib); // arena_reserve
        });
    }
    let heap = HeapHandle::new().expect("a heap");
    let theap = heap_theap(heap.heap()).expect("a theap");
    TestTheap {
        heap: Some(heap),
        theap,
    }
}

/// A fresh page's blocks resolve to it, by the page map and by the free
/// path's lookup, until it is freed.
fn check_page(page: &'static Page, natural: usize) {
    let start = page.page_start();
    assert!(page.capacity() > 0 && page.reserved() >= page.capacity());
    assert_eq!(start.addr() % natural, 0);
    let last = start.wrapping_add((page.capacity() - 1) * page.block_size());
    for p in [start, last, last.wrapping_add(page.block_size() - 1)] {
        assert_eq!(safe_ptr_page(p), Some(NonNull::from(page)));
        // SAFETY: `p` points into the live page just made.
        assert_eq!(unsafe { ptr_page(p) }, Some(NonNull::from(page)));
    }
}

/// Small, medium and huge pages: where their metadata is, how many blocks
/// they hold, and that freeing one unregisters it.
#[test]
fn pages_of_each_kind() {
    let t = setup();
    let theap = t.theap;
    // The largest bin of small pages.
    let small = bin_size(bin(SMALL_MAX_OBJ_SIZE + 1) - 1);
    assert!(small <= SMALL_MAX_OBJ_SIZE);
    for (bsize, slices) in [
        (64, 1),
        (small, 1),
        (block_size_of(SMALL_MAX_OBJ_SIZE + 1), 8),
    ] {
        let page = page_alloc(theap, bsize, 1).expect("page");
        check_page(page, natural_alignment_of_size(bsize));
        let (area, size) = page_area(page);
        assert_eq!(size, size_of_slices(slices));
        if PAGE_META_IS_ALIGNED && bsize > SMALL_MAX_OBJ_SIZE {
            assert_eq!(ptr::from_ref(page).cast_mut(), aligned_ptr_page0(area));
        } else if ARENA_PAGES_META {
            let MemKind::Arena {
                arena_idx,
                slice_index,
                ..
            } = page.memid().kind
            else {
                panic!("an arena page");
            };
            let owner = theap
                .heap()
                .subproc()
                .arena_from_index(arena_idx as usize)
                .expect("its arena");
            assert_eq!(
                ptr::from_ref(page).cast_mut(),
                owner.page_meta_at_slice(slice_index as usize)
            );
        } else {
            assert_eq!(ptr::from_ref(page).cast::<u8>(), area.cast_const());
        }
        let start = page.page_start();
        assert!(page.reserved() * bsize + (start.addr() - area.addr()) <= size);
        page_free_prim(page).release();
        assert_eq!(safe_ptr_page(start), None);
    }
}

/// Where the metadata is separated (`secure`), no page of any kind keeps
/// it among its slices: an overflow of the blocks cannot reach it, and the
/// first block starts within the first slice.
#[test]
fn separated_page_meta_is_apart_from_the_blocks() {
    if !PAGE_META_IS_SEPARATED {
        return;
    }
    let t = setup();
    let theap = t.theap;
    for bsize in [
        64,
        bin_size(bin(SMALL_MAX_OBJ_SIZE + 1) - 1),
        block_size_of(SMALL_MAX_OBJ_SIZE + 1),
        crate::os::os_good_alloc_size(LARGE_MAX_OBJ_SIZE + 1),
    ] {
        let page = page_alloc(theap, bsize, 1).expect("page");
        let (area, size) = page_area(page);
        let meta = ptr::from_ref(page).addr();
        let blocks_end = page.page_start().addr() + page.reserved() * bsize;
        let small_in_front = PAGE_META_IS_ALIGNED && bsize <= SMALL_MAX_OBJ_SIZE;
        if !small_in_front {
            assert!(
                meta + core::mem::size_of::<Page>() <= area.addr() || meta >= area.addr() + size,
                "{bsize}: metadata inside the page area"
            );
            assert!(page.page_start().addr() - area.addr() < ARENA_SLICE_SIZE);
            assert!(
                meta + core::mem::size_of::<Page>() <= page.page_start().addr()
                    || meta >= blocks_end
            );
        }
        page_free_prim(page).release();
    }
}

/// Under `secure` a singleton page ends in a guard page right after its
/// block (the block's end rounded up to an OS page), lifted when the page
/// is freed; other pages have none.
#[test]
#[cfg(all(target_os = "linux", not(miri)))]
fn a_singleton_is_followed_by_a_guard_page() {
    use crate::os::{os_secure_guard_page_size, test_is_accessible, test_is_guarded};
    let t = setup();
    let theap = t.theap;
    let small = page_alloc(theap, 64, 1).expect("page");
    assert!(!small.memid().guard_end);
    page_free_prim(small).release();
    for (bsize, align) in [
        (crate::os::os_good_alloc_size(LARGE_MAX_OBJ_SIZE + 1), 1),
        (crate::os::os_good_alloc_size(1 << 20) + 4096, 1),
        (8192, 2 * PAGE_MAX_OVERALLOC_ALIGN),
    ] {
        if bsize == 8192 && ARENA_SLICE_SIZE < 4 * os_secure_guard_page_size() {
            // One 8 KiB slice: a guard would take more than a quarter.
            continue;
        }
        let page = page_alloc(theap, bsize, align).expect("page");
        let guarded = os_secure_guard_page_size() > 0;
        assert_eq!(page.memid().guard_end, guarded, "{bsize}");
        if guarded {
            let end = page.page_start().addr() + bsize;
            let guard = page.slice_start().addr() + page.guard_end_offset();
            assert_eq!(guard, end.next_multiple_of(crate::os::os_page_size()));
            assert!(
                test_is_accessible(end - 1),
                "{bsize}: the block's last byte"
            );
            assert!(test_is_guarded(guard), "{bsize}: the end guard");
            let (area, size) = page_area(page);
            assert!(guard + os_secure_guard_page_size() <= area.addr() + size);
        }
        page_free_prim(page).release();
    }
}

/// Under `secure` a page allocated from the OS directly keeps its metadata
/// in front of its area, between a guard slice and a guard page.
#[test]
#[cfg(all(target_os = "linux", not(miri)))]
fn an_os_page_meta_lies_between_guard_pages() {
    use crate::os::{os_secure_guard_page_size, test_is_accessible, test_is_guarded};
    if !PAGE_META_OS_IS_SEPARATED || PAGE_META_IS_ALIGNED {
        return;
    }
    let t = setup();
    let theap = t.theap;
    let g = os_secure_guard_page_size();
    let page = page_alloc(theap, 8192, 2 * PAGE_MAX_OVERALLOC_ALIGN).expect("page");
    assert!(page.memid().is_os());
    let meta = ptr::from_ref(page).addr();
    assert!(meta < page.slice_start().addr());
    assert!(test_is_accessible(meta));
    assert!(test_is_guarded(meta - g), "front guard");
    let after = (meta + core::mem::size_of::<Page>()).next_multiple_of(crate::os::os_page_size());
    assert!(test_is_guarded(after), "end guard");
    page_free_prim(page).release();
}

/// A block above the large size gets a singleton page, its size rounded
/// to the OS's good size.
#[test]
fn singleton_pages() {
    let t = setup();
    let theap = t.theap;
    let bsize = crate::os::os_good_alloc_size(LARGE_MAX_OBJ_SIZE + 1);
    let page = page_alloc(theap, bsize, 1).expect("page");
    assert!(page.is_huge() && page.is_singleton());
    check_page(page, MAX_ALIGN_SIZE);
    page_free_prim(page).release();
}

/// An alignment above a slice gets an OS-aligned singleton page whose one
/// block is aligned.
#[test]
#[cfg_attr(miri, ignore = "maps an aligned metadata area")]
fn os_aligned_singleton_pages() {
    let t = setup();
    let theap = t.theap;
    for align in [2 * PAGE_MAX_OVERALLOC_ALIGN, 1 << 22] {
        let page = page_alloc(theap, 4096, align).expect("page");
        assert!(page.is_huge() && page.is_singleton());
        assert_eq!(page.page_start().addr() % align, 0);
        check_page(page, align);
        page_free_prim(page).release();
    }
}

/// The cache offset of a page stays below the small offset limit and
/// keeps the natural alignment.
#[test]
fn cache_offsets_keep_natural_alignment() {
    for bsize in [16, 48, 64, 128, 256, 640, 1024] {
        if bsize > SMALL_MAX_OBJ_SIZE {
            continue;
        }
        for i in 0..32usize {
            let start = ptr::without_provenance_mut::<u8>(i << 16);
            let off = block_cache_offset(start, 1, bsize, 0, false, SMALL_PAGE_SIZE);
            assert!(off <= PAGE_SMALL_CACHE_OFFSET_MAX);
            assert_eq!(off % natural_alignment_of_size(bsize), 0);
        }
    }
    let off = block_cache_offset(ptr::null_mut(), 8, 5 * 4096, 0, false, MEDIUM_PAGE_SIZE);
    assert_eq!(off % PAGE_LARGE_CACHE_OFFSET_UNIT, 0);
    assert_eq!(
        block_cache_offset(ptr::null_mut(), 1, 64, 0, true, 1 << 16),
        0
    );
}
