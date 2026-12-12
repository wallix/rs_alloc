//! Unit tests of the v3 page map and the aligned metadata lookup.
//!
//! Most tests use a private map over made-up addresses: a registration only
//! stores pointers, so nothing is dereferenced, and no other test sees the
//! map. The aligned lookup and the process map are tested over memory the
//! test reserves, which no other test can register.

use super::*;

/// A private map of `N` top-level entries, which releases its sub maps
/// when dropped.
struct Map<const N: usize>(PageMap<[AtomicPtr<Submap>; N]>);

impl<const N: usize> Map<N> {
    fn new() -> Self {
        Map(PageMap::new())
    }
}

impl<const N: usize> core::ops::Deref for Map<N> {
    type Target = PageMap;
    fn deref(&self) -> &PageMap {
        &self.0
    }
}

impl<const N: usize> Drop for Map<N> {
    fn drop(&mut self) {
        let m: &mut PageMap = &mut self.0;
        m.release_submaps();
    }
}

/// Bytes one sub map covers.
const SUB_SPAN: usize = PAGE_MAP_SUB_COUNT * ARENA_SLICE_SIZE;

/// An address, without provenance: never dereferenced.
fn at(addr: usize) -> *const u8 {
    ptr::without_provenance(addr)
}

/// A made-up page pointer, only compared.
fn page(k: usize) -> NonNull<Page> {
    NonNull::new(ptr::without_provenance_mut(0x1000 * k)).unwrap()
}

/// What the map holds for `addr`.
fn get(m: &PageMap, addr: usize) -> Option<NonNull<Page>> {
    m.checked_ptr_page(at(addr))
}

#[test]
fn geometry_of_this_target() {
    if FIXED_GEOMETRY {
        // 8 KiB slices, an 8 KiB sub map (4 KiB on 32-bit) of 1024 slices.
        assert_eq!(ARENA_SLICE_SIZE, 8 << 10);
        assert_eq!(LARGE_PAGE_SIZE, (SIZE_SIZE * 64) << 10);
        assert_eq!(core::mem::size_of::<Submap>(), SIZE_SIZE << 10);
        assert_eq!(SUB_SPAN, 8 << 20);
        assert_eq!((FREE_USE_PAGEMAP, PAGE_META_IS_ALIGNED), (true, false));
        #[cfg(target_arch = "x86_64")]
        assert_eq!(PAGE_MAP_COUNT, 1 << 24);
        #[cfg(target_arch = "x86")]
        assert_eq!(PAGE_MAP_COUNT, 512);
    }
    #[cfg(all(target_pointer_width = "64", not(rs_alloc_v3_fixed)))]
    {
        assert_eq!(ARENA_SLICE_SIZE, 64 << 10);
        assert_eq!(PAGE_META_ALIGNMENT, 256 << 20);
        assert_eq!(LARGE_PAGE_SIZE, 4 << 20);
        assert_eq!(core::mem::size_of::<Submap>(), 64 << 10);
        assert_eq!(SUB_SPAN, 512 << 20);
    }
    #[cfg(all(target_arch = "x86_64", not(rs_alloc_v3_fixed)))]
    assert_eq!(PAGE_MAP_COUNT, 1 << 18);
    #[cfg(all(target_arch = "x86", not(rs_alloc_v3_fixed)))]
    {
        assert_eq!(ARENA_SLICE_SIZE, 32 << 10);
        assert_eq!(PAGE_META_ALIGNMENT, 32 << 20);
        assert_eq!(LARGE_PAGE_SIZE, 1 << 20);
        assert_eq!(core::mem::size_of::<Submap>(), 32 << 10);
        assert_eq!(SUB_SPAN, 256 << 20);
        assert_eq!(PAGE_MAP_COUNT, 16);
    }
    // The top level covers exactly the user address bits.
    assert_eq!(
        PAGE_MAP_COUNT.checked_mul(SUB_SPAN),
        1usize.checked_shl(MAX_VABITS as u32)
    );
    assert_eq!(page_map().count(), PAGE_MAP_COUNT);
    assert_eq!(
        PAGE_META_IS_ALIGNED,
        !cfg!(feature = "secure") && !FIXED_GEOMETRY
    );
}

#[test]
fn aligned_index_is_one_to_one() {
    let mut seen = vec![false; PAGE_META_ALIGNED_COUNT];
    for s in 0..PAGE_META_ALIGNED_COUNT {
        let i = page_meta_aligned_index(s);
        assert!(!seen[i], "slice {s} collides at entry {i}");
        seen[i] = true;
    }
    // The entries of adjacent slices are not adjacent.
    assert_eq!(page_meta_aligned_index(1), PAGE_META_IDX_MUL);
    // And the index wraps with the area: slice `COUNT + s` maps as `s`.
    assert_eq!(
        page_meta_aligned_index(PAGE_META_ALIGNED_COUNT + 3),
        page_meta_aligned_index(3)
    );
}

#[test]
fn aligned_entry_is_in_the_area_of_its_pointer() {
    let area = 7 * PAGE_META_ALIGNMENT;
    for s in [0, 1, 2, PAGE_META_ALIGNED_COUNT - 1] {
        let p = at(area + s * ARENA_SLICE_SIZE + 17);
        let e = aligned_ptr_page0(p).addr();
        assert_eq!(
            e,
            area + page_meta_aligned_index(7 * PAGE_META_ALIGNED_COUNT + s) * PAGE_META_SIZE
        );
        assert!(e - area < PAGE_META_ALIGNED_COUNT * PAGE_META_SIZE);
    }
    // Only the first slice of the address space has a null entry.
    assert!(aligned_ptr_page0(ptr::null()).is_null());
    assert!(aligned_ptr_page0(at(ARENA_SLICE_SIZE - 1)).is_null());
    assert!(!aligned_ptr_page0(at(ARENA_SLICE_SIZE)).is_null());
}

#[test]
fn an_empty_map_maps_nothing() {
    static STATIC: u8 = 0;
    let m = Map::<8>::new();
    let m: &PageMap = &m;
    for a in [
        0,
        1,
        ARENA_SLICE_SIZE,
        SUB_SPAN,
        8 * SUB_SPAN - 1,
        usize::MAX,
    ] {
        assert_eq!(get(m, a), None, "{a:#x}");
    }
    // The process map: null, a stack address, a static's, a heap block of
    // the test's own allocator. None is a page of this core.
    let local = 0u8;
    let boxed = std::boxed::Box::new(0u8);
    for p in [
        ptr::null(),
        &raw const local,
        &raw const STATIC,
        &raw const *boxed,
    ] {
        assert_eq!(safe_ptr_page(p), None);
        assert!(!is_in_heap_region(p));
        if p.is_null() {
            // SAFETY: null is in `ptr_page`'s contract.
            assert_eq!(unsafe { ptr_page(p) }, None);
        }
    }
}

#[test]
fn addresses_past_the_map_are_foreign() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    let end = 4 * SUB_SPAN;
    m.register(page(1), at(end - ARENA_SLICE_SIZE), ARENA_SLICE_SIZE)
        .unwrap();
    assert_eq!(get(m, end - 1), Some(page(1)));
    assert_eq!(get(m, end), None);
    assert_eq!(get(m, usize::MAX), None);
    // A page past the end cannot be registered, and one that crosses the
    // end is not left half mapped.
    assert_eq!(
        m.register(page(2), at(end), ARENA_SLICE_SIZE),
        Err(RegisterError)
    );
    assert_eq!(
        m.register(
            page(3),
            at(end - 2 * ARENA_SLICE_SIZE),
            3 * ARENA_SLICE_SIZE
        ),
        Err(RegisterError)
    );
    assert_eq!(get(m, end - 2 * ARENA_SLICE_SIZE), None);
    assert_eq!(get(m, end - 1), None, "the rollback clears the whole range");
    // The process map: an address above the user address bits.
    if let Some(high) = 1usize.checked_shl(MAX_VABITS as u32) {
        assert!(!is_in_heap_region(at(high)));
        assert!(!is_in_heap_region(at(usize::MAX)));
    }
}

#[test]
fn a_page_across_two_sub_maps() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    let edge = 2 * SUB_SPAN;
    // Last slice of sub map 1 and first of sub map 2.
    m.register(page(1), at(edge - ARENA_SLICE_SIZE), 2 * ARENA_SLICE_SIZE)
        .unwrap();
    assert_eq!(get(m, edge - ARENA_SLICE_SIZE - 1), None);
    assert_eq!(get(m, edge - ARENA_SLICE_SIZE), Some(page(1)));
    assert_eq!(get(m, edge - 1), Some(page(1)));
    assert_eq!(get(m, edge), Some(page(1)));
    assert_eq!(get(m, edge + ARENA_SLICE_SIZE - 1), Some(page(1)));
    assert_eq!(get(m, edge + ARENA_SLICE_SIZE), None);
    // First slice of sub map 0 beside the null address, last of the map.
    m.register(page(2), at(0), ARENA_SLICE_SIZE).unwrap();
    assert_eq!(get(m, 0), Some(page(2)));
    m.register(page(3), at(4 * SUB_SPAN - 1), 1).unwrap();
    assert_eq!(get(m, 4 * SUB_SPAN - ARENA_SLICE_SIZE), Some(page(3)));
    // Unregistering across the edge clears both sub maps.
    m.unregister(at(edge - ARENA_SLICE_SIZE), 2 * ARENA_SLICE_SIZE);
    assert_eq!(get(m, edge - 1), None);
    assert_eq!(get(m, edge), None);
    assert_eq!(get(m, 0), Some(page(2)));
}

#[test]
fn a_huge_page_is_mapped_over_its_first_large_page() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    let area = SUB_SPAN + 3 * ARENA_SLICE_SIZE;
    let size = 64 << 20;
    m.register(page(1), at(area), size).unwrap();
    let reach = LARGE_PAGE_SIZE - ARENA_SLICE_SIZE;
    assert_eq!(get(m, area), Some(page(1)));
    assert_eq!(get(m, area + reach - 1), Some(page(1)));
    assert_eq!(get(m, area + reach), None);
    assert_eq!(get(m, area + size - 1), None);
    m.unregister(at(area), size);
    assert_eq!(get(m, area), None);
    assert_eq!(get(m, area + reach - 1), None);
}

#[test]
fn an_unaligned_area_maps_every_slice_it_touches() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    // An area that starts mid-slice (an aligned block past the page start)
    // and ends mid-slice: three slices.
    let area = SUB_SPAN + ARENA_SLICE_SIZE / 2;
    let size = 2 * ARENA_SLICE_SIZE;
    assert_eq!(page_map_get_idx(area, size).1, 3);
    m.register(page(1), at(area), size).unwrap();
    assert_eq!(get(m, SUB_SPAN), Some(page(1)));
    assert_eq!(get(m, area + size - 1), Some(page(1)));
    assert_eq!(get(m, SUB_SPAN + 3 * ARENA_SLICE_SIZE), None);
    assert_eq!(get(m, SUB_SPAN - 1), None);
    // A zero size is one slice; a range at the top of the address space
    // does not wrap.
    assert_eq!(page_map_get_idx(area, 0), (area >> ARENA_SLICE_SHIFT, 1));
    let top = usize::MAX - 10;
    assert_eq!(page_map_get_idx(top, 100), (top >> ARENA_SLICE_SHIFT, 1));
}

#[test]
fn address_reuse_maps_the_new_page() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    let area = 3 * SUB_SPAN - 4 * ARENA_SLICE_SIZE;
    for k in 1..=3 {
        m.register(page(k), at(area), 2 * ARENA_SLICE_SIZE).unwrap();
        assert_eq!(get(m, area + ARENA_SLICE_SIZE), Some(page(k)));
        m.unregister(at(area), 2 * ARENA_SLICE_SIZE);
        assert_eq!(get(m, area), None);
    }
    // Reused as a smaller page: the slices it no longer covers stay clear.
    m.register(page(4), at(area), 4 * ARENA_SLICE_SIZE).unwrap();
    m.unregister(at(area), 4 * ARENA_SLICE_SIZE);
    m.register(page(5), at(area), ARENA_SLICE_SIZE).unwrap();
    assert_eq!(get(m, area), Some(page(5)));
    assert_eq!(get(m, area + ARENA_SLICE_SIZE), None);
    // `unregister_range` counts whole slices from its start.
    m.register(page(6), at(area), 4 * ARENA_SLICE_SIZE).unwrap();
    m.unregister_range(at(area), ARENA_SLICE_SIZE + 1);
    assert_eq!(get(m, area + ARENA_SLICE_SIZE), None);
    assert_eq!(get(m, area + 2 * ARENA_SLICE_SIZE), Some(page(6)));
    m.unregister_range(at(area), 4 * ARENA_SLICE_SIZE);
    assert_eq!(get(m, area + 3 * ARENA_SLICE_SIZE), None);
}

#[test]
fn clearing_never_allocates_a_sub_map() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    test_hooks::fail_next_submaps(usize::MAX);
    m.unregister(at(SUB_SPAN), SUB_SPAN);
    m.unregister_range(at(0), 4 * SUB_SPAN);
    test_hooks::fail_next_submaps(0);
    assert!(
        m.submaps
            .iter()
            .all(|s| s.load(Ordering::Relaxed).is_null())
    );
}

#[test]
fn a_failed_registration_rolls_back() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    // Sub map 1 exists, with a neighbour page in it; sub map 2 does not.
    m.register(page(1), at(SUB_SPAN), ARENA_SLICE_SIZE).unwrap();
    let area = 2 * SUB_SPAN - 2 * ARENA_SLICE_SIZE;
    test_hooks::fail_next_submaps(1);
    assert_eq!(
        m.register(page(2), at(area), 4 * ARENA_SLICE_SIZE),
        Err(RegisterError)
    );
    for s in 0..4 {
        assert_eq!(get(m, area + s * ARENA_SLICE_SIZE), None, "slice {s}");
    }
    assert_eq!(get(m, SUB_SPAN), Some(page(1)), "the neighbour stays");
    assert!(m.submaps[2].load(Ordering::Relaxed).is_null());
    // The next attempt allocates the sub map and succeeds.
    m.register(page(2), at(area), 4 * ARENA_SLICE_SIZE).unwrap();
    assert_eq!(get(m, area), Some(page(2)));
    assert_eq!(get(m, 2 * SUB_SPAN + ARENA_SLICE_SIZE), Some(page(2)));
}

/// Under `secure` a sub map lies between two guard pages
/// (`_mi_os_alloc_with_guards`); its own pages are accessible.
#[test]
#[cfg(all(target_os = "linux", not(miri)))]
fn a_sub_map_lies_between_guard_pages() {
    use crate::os::{os_secure_guard_page_size, test_is_accessible, test_is_guarded};
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    m.register(page(1), at(SUB_SPAN), ARENA_SLICE_SIZE).unwrap();
    let sub = m.submaps[1].load(Ordering::Relaxed).addr();
    let size = core::mem::size_of::<Submap>();
    assert!(test_is_accessible(sub) && test_is_accessible(sub + size - 1));
    let g = os_secure_guard_page_size();
    if g > 0 {
        assert!(test_is_guarded(sub - g), "front guard");
        assert!(test_is_guarded(
            sub + size.next_multiple_of(crate::os::os_page_size())
        ));
    }
}

#[test]
fn destroy_forgets_every_sub_map() {
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    m.register(page(1), at(SUB_SPAN), ARENA_SLICE_SIZE).unwrap();
    m.register(page(2), at(3 * SUB_SPAN), ARENA_SLICE_SIZE)
        .unwrap();
    let forgotten = Map::<4>::new();
    for (to, from) in forgotten.submaps.iter().zip(&m.submaps) {
        to.store(from.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    m.unsafe_destroy();
    assert_eq!(get(m, SUB_SPAN), None);
    assert_eq!(get(m, 3 * SUB_SPAN), None);
    m.register(page(3), at(SUB_SPAN), ARENA_SLICE_SIZE).unwrap();
    assert_eq!(get(m, SUB_SPAN), Some(page(3)));
    assert_ne!(
        m.submaps[1].load(Ordering::Relaxed),
        forgotten.submaps[1].load(Ordering::Relaxed),
        "a fresh sub map"
    );
    // The forgotten sub maps stay mapped; `forgotten` releases them.
    assert_eq!(forgotten.checked_ptr_page(at(3 * SUB_SPAN)), Some(page(2)));
}

/// Threads race to allocate the same sub maps and register disjoint pages
/// in them, while readers look up every slice: a reader sees null or the
/// page of that slice's owner, never another, and every registration lands.
#[test]
fn concurrent_register_and_lookup() {
    const THREADS: usize = 4;
    // Fewer under Miri, whose six interpreted threads take minutes over
    // the native counts.
    const SLICES: usize = if cfg!(miri) { 16 } else { 64 };
    const ROUNDS: usize = if cfg!(miri) { 10 } else { 200 };
    let m = Map::<4>::new();
    let m: &PageMap = &m;
    // Slice `s` of sub map `j` belongs to thread `s % THREADS`; each thread
    // registers in all four sub maps, so the first registrations race on
    // the allocation of each.
    let slice_addr = |j: usize, s: usize| j * SUB_SPAN + s * ARENA_SLICE_SIZE;
    let owner_page = |t: usize, round: usize| page(1 + t * ROUNDS + round);
    std::thread::scope(|scope| {
        for t in 0..THREADS {
            scope.spawn(move || {
                for round in 0..ROUNDS {
                    for j in 0..4 {
                        for s in (t..SLICES).step_by(THREADS) {
                            let a = at(slice_addr(j, s));
                            m.register(owner_page(t, round), a, 1).unwrap();
                            assert_eq!(m.checked_ptr_page(a), Some(owner_page(t, round)));
                        }
                    }
                    if round + 1 < ROUNDS {
                        for j in 0..4 {
                            for s in (t..SLICES).step_by(THREADS) {
                                m.unregister(at(slice_addr(j, s)), 1);
                            }
                        }
                    }
                }
            });
        }
        for _ in 0..2 {
            scope.spawn(move || {
                for _ in 0..ROUNDS {
                    for j in 0..4 {
                        for s in 0..SLICES {
                            if let Some(p) = m.checked_ptr_page(at(slice_addr(j, s) + 5)) {
                                let k = p.addr().get() / 0x1000 - 1;
                                assert_eq!(k / ROUNDS, s % THREADS, "slice {s} of sub map {j}");
                            }
                        }
                    }
                }
            });
        }
    });
    for j in 0..4 {
        for s in 0..SLICES {
            assert_eq!(
                get(m, slice_addr(j, s)),
                Some(owner_page(s % THREADS, ROUNDS - 1))
            );
        }
    }
}

/// An aligned area as the arena lays it out: reserved at
/// `PAGE_META_ALIGNMENT`, its metadata entries at its start, committed.
struct Area {
    res: Option<crate::prim::Reservation>,
}

impl Area {
    fn new() -> Self {
        let res =
            crate::os::os_alloc_aligned(PAGE_META_ALIGNMENT, PAGE_META_ALIGNMENT, false, false)
                .expect("reserve an aligned area");
        res.span(res.base(), PAGE_META_ALIGNED_COUNT * PAGE_META_SIZE)
            .unwrap()
            .commit()
            .expect("commit the metadata");
        Area { res: Some(res) }
    }

    fn base(&self) -> *mut u8 {
        self.res.as_ref().unwrap().base()
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        page_map_unregister_range(self.base(), PAGE_META_ALIGNMENT);
        crate::os::os_free(self.res.take().unwrap()).unwrap();
    }
}

/// Pages linked in an aligned area as the arena does (registered, then each
/// slice's entry pointed at the page) resolve by address arithmetic to the
/// page the page map holds.
#[test]
fn the_aligned_lookup_finds_the_page_of_interior_pointers() {
    /// Link a page of `slices` slices from slice `first`: every entry's
    /// `self` names `to`.
    fn link(area: &Area, first: usize, slices: usize, to: *mut Page) {
        for s in first..first + slices {
            let meta = aligned_ptr_page0(area.base().wrapping_add(s * ARENA_SLICE_SIZE));
            // SAFETY: an entry of the committed metadata of this test's own
            // area, 64-byte aligned; only its atomic `self` is borrowed.
            unsafe { &(*meta).self_page }.store(to, Ordering::Release);
        }
    }
    let meta_slices = PAGE_META_ALIGNED_COUNT * PAGE_META_SIZE / ARENA_SLICE_SIZE;

    // A page of three slices after the metadata.
    let area = Area::new();
    let first = meta_slices + 2;
    let start = area.base().wrapping_add(first * ARENA_SLICE_SIZE);
    let page = NonNull::new(aligned_ptr_page0(start)).unwrap();
    page_map_register(page, start, 3 * ARENA_SLICE_SIZE).unwrap();
    link(&area, first, 3, page.as_ptr());
    for off in [0, 1, ARENA_SLICE_SIZE, 3 * ARENA_SLICE_SIZE - 8] {
        let p = start.wrapping_add(off);
        assert_eq!(safe_ptr_page(p), Some(page), "+{off:#x}");
        assert!(is_in_heap_region(p));
        // SAFETY: `p` is in the page just registered and linked, derived
        // from the area's reservation.
        assert_eq!(unsafe { aligned_ptr_page(p) }, Some(page), "+{off:#x}");
        // SAFETY: as above.
        assert_eq!(unsafe { ptr_page(p) }, Some(page), "+{off:#x}");
    }
    // SAFETY: null.
    assert_eq!(unsafe { ptr_page(ptr::null()) }, None);
    assert_eq!(
        safe_ptr_page(start.wrapping_add(3 * ARENA_SLICE_SIZE)),
        None
    );
    // Unregistered before the range is reused.
    page_map_unregister(start, 3 * ARENA_SLICE_SIZE);
    assert_eq!(safe_ptr_page(start), None);
    link(&area, first, 3, ptr::null_mut());
    drop(area);

    // A huge page over the rest of an area, with an aligned block deep in
    // its first large page.
    let area = Area::new();
    let slices = PAGE_META_ALIGNED_COUNT - meta_slices;
    let start = area.base().wrapping_add(meta_slices * ARENA_SLICE_SIZE);
    let page = NonNull::new(aligned_ptr_page0(start)).unwrap();
    page_map_register(page, start, slices * ARENA_SLICE_SIZE).unwrap();
    link(&area, meta_slices, slices, page.as_ptr());
    let reach = LARGE_PAGE_SIZE - ARENA_SLICE_SIZE;
    let block = start.wrapping_add(reach - 64);
    assert_eq!(safe_ptr_page(block), Some(page));
    // SAFETY: an interior pointer of the live, linked page, with the
    // area's provenance.
    assert_eq!(unsafe { ptr_page(block) }, Some(page));
    // Beyond the first large page the page map does not answer.
    assert_eq!(safe_ptr_page(start.wrapping_add(reach)), None);
    page_map_unregister(start, slices * ARENA_SLICE_SIZE);
    assert_eq!(safe_ptr_page(block), None);
}

#[test]
fn the_process_map_registers_reserved_memory_concurrently() {
    // Threads register pages of their own reservations in the process map
    // while others look them up.
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let res = crate::os::os_alloc_aligned(
                    16 * ARENA_SLICE_SIZE,
                    ARENA_SLICE_SIZE,
                    false,
                    false,
                )
                .unwrap();
                let base = res.base();
                for round in 0..100 {
                    for s in 0..16 {
                        let p = base.wrapping_add(s * ARENA_SLICE_SIZE);
                        let pg = page(1 + round * 16 + s);
                        page_map_register(pg, p, ARENA_SLICE_SIZE).unwrap();
                        assert_eq!(safe_ptr_page(p.wrapping_add(100)), Some(pg));
                    }
                    page_map_unregister_range(base, 16 * ARENA_SLICE_SIZE);
                    assert!(!is_in_heap_region(base));
                }
                crate::os::os_free(res).unwrap();
            });
        }
    });
}
