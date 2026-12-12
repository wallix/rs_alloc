//! The v3 page map: address to page metadata (upstream
//! `src/heap/page-map.c`, `include/mimalloc/heap/page-map.h`, and the
//! aligned metadata lookup of `config.h`).
//!
//! Two lookups, as upstream:
//!
//! - The **page map**, two levels: a top-level array of [`Submap`] pointers,
//!   one per [`PAGE_MAP_SUB_COUNT`] arena slices, and sub maps of one page
//!   pointer per slice, allocated on first registration in their range. It
//!   answers for any address ([`safe_ptr_page`], [`is_in_heap_region`]).
//! - The **aligned metadata** lookup ([`aligned_ptr_page`]): an arena area
//!   aligned to [`PAGE_META_ALIGNMENT`] keeps its page metadata at its start,
//!   one entry per slice, so the page of a live block is address arithmetic
//!   and one load, with no page map access. Valid only for a pointer into a
//!   live page.
//!
//! [`ptr_page`] (`mi_ptr_page`) resolves a known-live block with the lookup
//! upstream's default `mi_free` uses on this target:
//!
//! | Target | `ptr_page` | Upstream switch |
//! | --- | --- | --- |
//! | x86-64, AArch64 and other 64-bit hosts | aligned (256 MiB areas) | `MI_PAGE_META_IS_ALIGNED` |
//! | i686, 32-bit Arm hosts | aligned (32 MiB areas) | `MI_PAGE_META_IS_ALIGNED` |
//! | wasm32 | page map | `MI_FREE_USE_PAGEMAP` (`__wasi__`, `__EMSCRIPTEN__`) |
//! | fixed region (bare metal) | page map | no upstream target; as wasm |
//! | `secure` | page map, checked | `MI_FREE_IS_CHECKED` (`MI_SECURE>=2`) |
//!
//! The page map is registered on every target: it is the membership query,
//! and in debug builds the aligned lookup is checked against it.
//!
//! # Design
//!
//! The top level is a zero-initialised static (`.bss`), sized for
//! [`MAX_VABITS`] at compile time: the OS commits it page by page on first
//! touch, which is what upstream's reserve-then-commit-on-demand does, and a
//! null entry needs no committed count to read as "not mapped". Upstream's
//! committed count, its lock, its `sub0` for the null address and its
//! `max_vabits` option therefore have no counterpart.
//!
//! A sub map is published with one compare-exchange; the loser of a race
//! releases its own. A borrow of a sub map is bound to the borrow of its
//! map, and a shared map never releases one: a lookup racing a teardown
//! still reads mapped memory. Only a map held exclusively (`&mut`, which
//! the process map, a shared static, never is) may release its sub maps.
//! Clearing entries never allocates a sub map. Under `secure` a sub map lies
//! between two guard pages (`_mi_os_alloc_with_guards`).
//!
//! The operations reach a map one top-level slot and one sub map entry at a
//! time (`TopLevel`, `SubmapRef`), never through a reference to the whole
//! top level or sub map: under Miri such a reference is retagged element by
//! element wherever it is passed, which over the process map's 2^18 slots
//! takes seconds per lookup. Natively the code is the same.
//!
//! The page type is [`Page`]: only its first field, `self` (the page whose
//! slice this entry stands for), is read here.

use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, Ordering};

pub use super::page::Page;

use crate::bitmap::BCHUNK_BITS;
use crate::memid::MemId;
use crate::os::{
    os_secure_guard_page_set_at, os_secure_guard_page_size, os_secure_guard_pages_around,
};

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

use crate::geometry::{FIXED_GEOMETRY, SIZE_SIZE};

/// `MI_MAX_VABITS`: the user address bits the page map covers. 47 on x86-64
/// (the canonical lower half), 48 on other 64-bit targets, 32 on 32-bit. An
/// address above is not in the heap, and a page there cannot be registered.
pub const MAX_VABITS: usize = if cfg!(target_arch = "x86_64") {
    47
} else if SIZE_SIZE == 8 {
    48
} else {
    32
};

/// The slice geometry (`geometry.rs`): `MI_ARENA_SLICE_SHIFT`,
/// `MI_ARENA_SLICE_SIZE`, `MI_LARGE_PAGE_SIZE`.
pub use crate::geometry::{ARENA_SLICE_SHIFT, ARENA_SLICE_SIZE, LARGE_PAGE_SIZE};

/// `MI_PAGE_MAP_SUB_SHIFT`: slices per sub map, as a shift. Upstream's 13 on
/// hosted targets (a 64 KiB sub map over 512 MiB on 64-bit; 32 KiB over
/// 256 MiB on i686). Reduced geometry where memory is scarce, one sub map
/// per allocation granule: 14 on wasm (64 KiB, one wasm page, over 1 GiB),
/// 10 on a fixed region (4 KiB, one `FIXED_PAGE`, of 8 KiB slices over
/// 8 MiB, so a top level of 2 KiB on 32-bit).
pub const PAGE_MAP_SUB_SHIFT: usize = if FIXED_GEOMETRY {
    10
} else if cfg!(target_arch = "wasm32") {
    14
} else {
    13
};

/// `MI_PAGE_MAP_SUB_COUNT`: entries in a sub map.
pub const PAGE_MAP_SUB_COUNT: usize = 1 << PAGE_MAP_SUB_SHIFT;

/// `MI_PAGE_MAP_SHIFT`: bits of the top-level index.
pub const PAGE_MAP_SHIFT: usize = MAX_VABITS - PAGE_MAP_SUB_SHIFT - ARENA_SLICE_SHIFT;

/// Entries of the top level: 2^18 on x86-64 (2 MiB of `.bss`), 2^19 on other
/// 64-bit targets, 16 on i686, 4 on wasm, 512 on a 32-bit fixed region
/// (2^24 on x86-64 under `--cfg rs_alloc_v3_fixed`: 128 MiB of `.bss`, which
/// the OS commits only where a registration touches it).
pub const PAGE_MAP_COUNT: usize = 1 << PAGE_MAP_SHIFT;

/// `MI_PAGE_META_ALIGNED_COUNT`: page metadata entries at the start of an
/// aligned area, one per slice (`MI_PAGE_META_ALIGNED_CHUNKS` =
/// `MI_SIZE_SIZE` bitmap chunks).
pub const PAGE_META_ALIGNED_COUNT: usize = SIZE_SIZE * BCHUNK_BITS;

/// `MI_PAGE_META_ALIGNMENT`: 256 MiB on 64-bit, 32 MiB on 32-bit.
pub const PAGE_META_ALIGNMENT: usize = PAGE_META_ALIGNED_COUNT * ARENA_SLICE_SIZE;

/// `MI_PAGE_META_IDX_MUL`: adjacent slices get entries this far apart. Odd,
/// so the map from slice to entry is one-to-one modulo the power-of-two
/// count.
pub const PAGE_META_IDX_MUL: usize = 5;

/// `MI_FREE_IS_CHECKED`: `secure` (upstream's `MI_SECURE>=2`) resolves every
/// freed pointer through the page map.
pub const FREE_IS_CHECKED: bool = cfg!(feature = "secure");

/// `MI_FREE_USE_PAGEMAP`: wasm (as upstream) and a fixed region, which
/// cannot reserve 32 MiB aligned areas ([`FIXED_GEOMETRY`]).
pub const FREE_USE_PAGEMAP: bool = cfg!(target_arch = "wasm32") || FIXED_GEOMETRY;

/// `MI_PAGE_META_IS_ALIGNED`: page metadata at the start of aligned areas,
/// and [`ptr_page`] by address arithmetic. `MI_PAGE_META_ALIGNED_OFFSET` is 0
/// wherever this holds: upstream puts a guard slice there only under
/// `MI_SECURE`, which `secure` builds take as level 4, checked.
pub const PAGE_META_IS_ALIGNED: bool = !FREE_IS_CHECKED && !FREE_USE_PAGEMAP;

/// `MI_PAGE_META_IS_SEPARATED`: page metadata apart from the page's slices,
/// in the aligned arrays where [`PAGE_META_IS_ALIGNED`], else in the arena's
/// info (`pages_meta`, `secure`). Elsewhere (wasm and a fixed region without
/// `secure`) a page keeps its metadata in front of its first block, as
/// upstream's `MI_PAGE_META_IS_SEPARATED=0`; upstream requires separated
/// metadata under `MI_SECURE`.
pub const PAGE_META_IS_SEPARATED: bool = PAGE_META_IS_ALIGNED || cfg!(feature = "secure");

const _: () = assert!(PAGE_META_IDX_MUL % 2 == 1);
const _: () = assert!(PAGE_META_ALIGNED_COUNT.is_power_of_two());
const _: () = assert!(PAGE_MAP_SUB_SHIFT + ARENA_SLICE_SHIFT <= MAX_VABITS);
const _: () = assert!(core::mem::size_of::<Submap>() == PAGE_MAP_SUB_COUNT * SIZE_SIZE);

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Bytes of a [`Page`]: two cache lines, as `sizeof(mi_page_t)` of a
/// default x86-64 release build of the v3 pin.
pub const PAGE_META_SIZE: usize = 128;

/// `mi_page_submap_t`: the page of each slice of one sub map's range, or
/// null.
#[repr(C)]
pub struct Submap {
    page_metas: [AtomicPtr<Page>; PAGE_MAP_SUB_COUNT],
}

/// `mi_page_map_t`: the top level, one sub map pointer per
/// [`PAGE_MAP_SUB_COUNT`] slices. Unsized, as [`Bitmap`](super::bitmap::Bitmap):
/// `PageMap<[AtomicPtr<Submap>; N]>` to build one, which coerces to
/// `&PageMap`, the type every operation takes. A map of `N` entries covers
/// the addresses below `N * PAGE_MAP_SUB_COUNT * ARENA_SLICE_SIZE`.
///
/// Every non-null entry was published by `TopLevel::alloc_submap_at` and
/// points at a zeroed sub map, released only through `&mut self`.
#[repr(C)]
pub struct PageMap<S: ?Sized = [AtomicPtr<Submap>]> {
    submaps: S,
}

impl<const N: usize> PageMap<[AtomicPtr<Submap>; N]> {
    /// An empty map: every lookup is `None`.
    #[allow(
        clippy::new_without_default,
        reason = "a const constructor, used in a static"
    )]
    pub const fn new() -> Self {
        PageMap {
            submaps: [const { AtomicPtr::new(ptr::null_mut()) }; N],
        }
    }
}

/// Why a page could not be registered: its range is past [`MAX_VABITS`], or
/// a sub map could not be allocated. Nothing of the range is left mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisterError;

static PAGE_MAP_STORE: PageMap<[AtomicPtr<Submap>; PAGE_MAP_COUNT]> = PageMap::new();

/// Under Miri, the map is reached through a constant reference.
/// Indexing the deref temporary retags one slot.
/// A reference to the whole top level, such as the `&self` of a `PageMap`
/// method, is retagged slot by slot on every call: seconds interpreted per
/// lookup over the 2^18 slots.
#[cfg(miri)]
static PAGE_MAP: &PageMap<[AtomicPtr<Submap>; PAGE_MAP_COUNT]> = &PAGE_MAP_STORE;

/// The process page map (`mi_page_map`). Natively a reference to the static
/// itself, so that its length is a constant and its base an address
/// operand: a reference read out of a static is a load in position-
/// independent code. The process functions below reach it slot by slot
/// ([`ProcessMap`]), not through this reference.
#[inline(always)]
pub fn page_map() -> &'static PageMap {
    &PAGE_MAP_STORE
}

/// A sub map, borrowed for `'a`, the borrow of its map: a pointer rather
/// than `&'a Submap`, so that an access forms a reference to the one entry
/// it reads. Under Miri a `&Submap` is retagged entry by entry, 8192 of
/// them, wherever it is passed or returned.
#[derive(Clone, Copy)]
struct SubmapRef<'a> {
    sub: NonNull<Submap>,
    _map: PhantomData<&'a Submap>,
}

impl<'a> SubmapRef<'a> {
    /// The entry of slice `sub_idx` of the sub map; `None` past it.
    #[inline(always)]
    fn entry(self, sub_idx: usize) -> Option<&'a AtomicPtr<Page>> {
        if sub_idx >= PAGE_MAP_SUB_COUNT {
            return None;
        }
        // SAFETY: `sub` was published by `alloc_submap_at`: a committed,
        // zeroed mapping of `size_of::<Submap>()` bytes, aligned to its OS
        // page, released only through `&mut` to its map, so not for `'a`,
        // a shared borrow of the map (`TopLevel::submap_at`). The index is
        // in bounds; the entry is an atomic, so the reference may be shared.
        Some(unsafe { &(*self.sub.as_ptr()).page_metas[sub_idx] })
    }
}

/// A top level as the operations reach it: one slot at a time. Every
/// non-null slot was published by [`alloc_submap_at`](Self::alloc_submap_at),
/// and its sub map is released only through `&mut` to the map.
trait TopLevel {
    /// The slot at `idx`; `None` past the top level.
    fn slot(&self, idx: usize) -> Option<&AtomicPtr<Submap>>;

    /// `mi_page_map_at`: the sub map at top-level index `idx`, if allocated.
    #[inline(always)]
    fn submap_at(&self, idx: usize) -> Option<SubmapRef<'_>> {
        // Acquire: pairs with the publishing compare-exchange of
        // `alloc_submap_at`, so the sub map's zeroing is visible.
        let sub = NonNull::new(self.slot(idx)?.load(Ordering::Acquire))?;
        Some(SubmapRef {
            sub,
            _map: PhantomData,
        })
    }

    /// `mi_checked_ptr_page`: [`PageMap::checked_ptr_page`].
    #[inline(always)]
    fn checked_ptr_page(&self, p: *const u8) -> Option<NonNull<Page>> {
        let (idx, sub_idx) = page_map_index(p.addr());
        let sub = self.submap_at(idx)?;
        // Relaxed: the entry was stored before the page's blocks were handed
        // out, and a block reaches another thread through a synchronising
        // hand-off; a racing re-registration of a reused range is
        // upstream's relaxed store as well.
        NonNull::new(sub.entry(sub_idx)?.load(Ordering::Relaxed))
    }

    /// `mi_page_map_ensure_submap_at`: the sub map at `idx`, allocated if
    /// absent; `None` past the map or when the allocation fails.
    #[inline]
    fn ensure_submap_at(&self, idx: usize) -> Option<SubmapRef<'_>> {
        match self.submap_at(idx) {
            Some(sub) => Some(sub),
            None => self.alloc_submap_at(idx),
        }
    }

    /// `mi_page_map_alloc_submap_at`: allocate the sub map at `idx` and
    /// publish it, unless another thread did first. A compare-exchange in
    /// place of upstream's lock: the loser releases its own sub map and
    /// takes the winner's.
    #[cold]
    #[inline(never)]
    fn alloc_submap_at(&self, idx: usize) -> Option<SubmapRef<'_>> {
        let slot = self.slot(idx)?;
        let (res, fresh) = alloc_submap()?;
        // AcqRel: the release publishes the zeroed sub map (`submap_at`'s
        // acquire); the acquire on failure takes the winner's.
        match slot.compare_exchange(ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                // Published: the mapping is the page map's, released only
                // through `&mut` to it.
                let (_base, _size) = res.into_raw_parts();
            }
            Err(_) => {
                // Never published, so nothing refers to it.
                let _ = crate::os::os_free(res); // a failed release leaks one sub map, nothing else
            }
        }
        self.submap_at(idx)
    }

    /// `mi_page_map_set_range_prim`: set the entries of `count` slices from
    /// slice `first` to `page`. Setting allocates the sub maps it needs and
    /// stops at the first that it cannot have; clearing (`page` null) skips
    /// absent sub maps and never allocates. Whether every entry was set.
    fn set_range_prim(&self, page: *mut Page, first: usize, count: usize) -> bool {
        let mut u = first;
        let mut left = count;
        while left > 0 {
            let idx = u >> PAGE_MAP_SUB_SHIFT;
            let sub_idx = u & (PAGE_MAP_SUB_COUNT - 1);
            let n = left.min(PAGE_MAP_SUB_COUNT - sub_idx);
            let sub = if page.is_null() {
                self.submap_at(idx)
            } else {
                match self.ensure_submap_at(idx) {
                    Some(sub) => Some(sub),
                    None => return false,
                }
            };
            if let Some(sub) = sub {
                for i in sub_idx..sub_idx + n {
                    if let Some(e) = sub.entry(i) {
                        // Relaxed, as upstream: the entries of a range
                        // released to the OS may be set by a thread that
                        // maps it again, and the lookup's argument does not
                        // rest on ordering between entries.
                        e.store(page, Ordering::Relaxed);
                    }
                }
            }
            u += n;
            left -= n;
        }
        true
    }

    /// `mi_page_map_set_range`: [`set_range_prim`](Self::set_range_prim),
    /// clearing the whole range again when setting fails part way.
    fn set_range(&self, page: *mut Page, first: usize, count: usize) -> bool {
        if self.set_range_prim(page, first, count) {
            return true;
        }
        if !page.is_null() {
            // Clearing never fails: it allocates nothing.
            self.set_range_prim(ptr::null_mut(), first, count);
        }
        false
    }

    /// `_mi_page_map_register`: [`PageMap::register`].
    fn register(
        &self,
        page: NonNull<Page>,
        area: *const u8,
        size: usize,
    ) -> Result<(), RegisterError> {
        let (first, count) = page_map_get_idx(area.addr(), size);
        if self.set_range(page.as_ptr(), first, count) {
            Ok(())
        } else {
            Err(RegisterError)
        }
    }

    /// `_mi_page_map_unregister`: [`PageMap::unregister`].
    fn unregister(&self, area: *const u8, size: usize) {
        let (first, count) = page_map_get_idx(area.addr(), size);
        self.set_range_prim(ptr::null_mut(), first, count);
    }

    /// `_mi_page_map_unregister_range`: [`PageMap::unregister_range`].
    fn unregister_range(&self, start: *const u8, size: usize) {
        let first = start.addr() >> ARENA_SLICE_SHIFT;
        self.set_range_prim(ptr::null_mut(), first, size.div_ceil(ARENA_SLICE_SIZE));
    }

    /// `_mi_page_map_unsafe_destroy`: [`PageMap::unsafe_destroy`].
    fn unsafe_destroy(&self) {
        let mut idx = 0;
        while let Some(slot) = self.slot(idx) {
            // Relaxed: a peek, so untouched top-level pages stay so.
            if !slot.load(Ordering::Relaxed).is_null() {
                slot.store(ptr::null_mut(), Ordering::Release);
            }
            idx += 1;
        }
    }
}

impl TopLevel for PageMap {
    #[inline(always)]
    fn slot(&self, idx: usize) -> Option<&AtomicPtr<Submap>> {
        self.submaps.get(idx)
    }
}

/// The process page map, reached slot by slot through its static (see
/// `PAGE_MAP`). Natively the same code as through [`page_map`].
struct ProcessMap;

impl TopLevel for ProcessMap {
    #[inline(always)]
    fn slot(&self, idx: usize) -> Option<&AtomicPtr<Submap>> {
        #[cfg(miri)]
        {
            (idx < PAGE_MAP_COUNT).then(|| &PAGE_MAP.submaps[idx])
        }
        #[cfg(not(miri))]
        {
            PAGE_MAP_STORE.submaps.get(idx)
        }
    }
}

// ---------------------------------------------------------------------------
// Index arithmetic
// ---------------------------------------------------------------------------

/// `mi_page_map_index`: the top-level index and the sub map index of `addr`.
#[inline(always)]
pub const fn page_map_index(addr: usize) -> (usize, usize) {
    let u = addr >> ARENA_SLICE_SHIFT;
    (u >> PAGE_MAP_SUB_SHIFT, u & (PAGE_MAP_SUB_COUNT - 1))
}

/// `mi_page_map_get_idx`: the first slice and the slice count a page of
/// `size` bytes at `area` is registered over. A page larger than
/// [`LARGE_PAGE_SIZE`] is registered over its first `LARGE_PAGE_SIZE -
/// ARENA_SLICE_SIZE` bytes only, the furthest a block start or an aligned
/// interior pointer can be from the page start. A size of 0 counts as 1.
#[inline]
pub const fn page_map_get_idx(area: usize, size: usize) -> (usize, usize) {
    let size = if size > LARGE_PAGE_SIZE {
        LARGE_PAGE_SIZE - ARENA_SLICE_SIZE
    } else if size == 0 {
        1
    } else {
        size
    };
    let first = area >> ARENA_SLICE_SHIFT;
    let last = area.saturating_add(size - 1) >> ARENA_SLICE_SHIFT;
    (first, last - first + 1)
}

/// `mi_page_meta_aligned_index`: the entry of slice `slice_idx` in its
/// aligned area.
#[inline(always)]
pub const fn page_meta_aligned_index(slice_idx: usize) -> usize {
    slice_idx.wrapping_mul(PAGE_META_IDX_MUL) & (PAGE_META_ALIGNED_COUNT - 1)
}

// ---------------------------------------------------------------------------
// Lookups
// ---------------------------------------------------------------------------

/// `mi_aligned_ptr_page0`: the aligned metadata entry of the slice holding
/// `p`, with `p`'s provenance; null for an address in the first slice. Pure
/// arithmetic: what it points at is the caller's to know.
#[inline(always)]
pub fn aligned_ptr_page0(p: *const u8) -> *mut Page {
    let idx = page_meta_aligned_index(p.addr() >> ARENA_SLICE_SHIFT);
    p.map_addr(|a| (a & !(PAGE_META_ALIGNMENT - 1)) | (idx * PAGE_META_SIZE))
        .cast_mut()
        .cast()
}

/// `mi_aligned_ptr_page`: the page of a pointer into a live page, through
/// its aligned metadata entry; `None` for null.
///
/// # Safety
/// `p` is null, or points into the area of a page that is live for the
/// call and whose aligned metadata entries are linked (`self` written), and
/// carries the provenance of the arena area that holds the metadata.
#[inline(always)]
pub unsafe fn aligned_ptr_page(p: *const u8) -> Option<NonNull<Page>> {
    let meta = NonNull::new(aligned_ptr_page0(p))?;
    // SAFETY: by the contract, `meta` is the linked metadata entry of `p`'s
    // slice in its live area: committed, initialised and 64-byte aligned
    // (the area base is `PAGE_META_ALIGNMENT`-aligned and the entries are
    // `PAGE_META_SIZE` apart). Only the `self` field is borrowed, for one
    // load. Acquire pairs with the release that linked the entry.
    let page = unsafe { &(*meta.as_ptr()).self_page }.load(Ordering::Acquire);
    let page = NonNull::new(page);
    debug_assert!(
        page == safe_ptr_page(p),
        "aligned page lookup differs from the page map"
    );
    page
}

/// `mi_ptr_page`: the page of a known-live block, by the lookup of this
/// target's free path (module docs); `None` for null.
///
/// # Safety
/// `p` is null, or points into a live page of this allocator: registered
/// in the page map and, where [`PAGE_META_IS_ALIGNED`], linked in its
/// aligned area, with the area's provenance ([`aligned_ptr_page`]).
#[inline(always)]
pub unsafe fn ptr_page(p: *const u8) -> Option<NonNull<Page>> {
    if PAGE_META_IS_ALIGNED {
        // SAFETY: the caller's contract is `aligned_ptr_page`'s.
        unsafe { aligned_ptr_page(p) }
    } else {
        safe_ptr_page(p)
    }
}

/// `_mi_safe_ptr_page`: the page registered for any address, or `None`.
/// Reads only the page map. A racing unregistration can flip the answer: a
/// membership query, not a proof that the page stays live.
#[inline]
pub fn safe_ptr_page(p: *const u8) -> Option<NonNull<Page>> {
    ProcessMap.checked_ptr_page(p)
}

/// `mi_is_in_heap_region`: whether a page is registered over `p`.
#[inline]
pub fn is_in_heap_region(p: *const u8) -> bool {
    safe_ptr_page(p).is_some()
}

/// `_mi_page_map_register` on the process page map.
///
/// # Errors
/// [`RegisterError`] as [`PageMap::register`].
pub fn page_map_register(
    page: NonNull<Page>,
    area: *const u8,
    size: usize,
) -> Result<(), RegisterError> {
    ProcessMap.register(page, area, size)
}

/// `_mi_page_map_unregister` on the process page map.
pub fn page_map_unregister(area: *const u8, size: usize) {
    ProcessMap.unregister(area, size);
}

/// `_mi_page_map_unregister_range` on the process page map.
pub fn page_map_unregister_range(start: *const u8, size: usize) {
    ProcessMap.unregister_range(start, size);
}

/// `_mi_page_map_unsafe_destroy` on the process page map.
pub fn page_map_unsafe_destroy() {
    ProcessMap.unsafe_destroy();
}

impl PageMap {
    /// Entries of the top level.
    #[inline]
    pub fn count(&self) -> usize {
        self.submaps.len()
    }

    /// `mi_checked_ptr_page`: the page registered for `p`, or `None` for an
    /// address past the map, under no sub map or in an unregistered slice.
    /// Also `mi_unchecked_ptr_page`: on the 32-bit targets whose free path
    /// takes it, the top-level index cannot leave the map and its bounds
    /// check folds away.
    #[inline(always)]
    pub fn checked_ptr_page(&self, p: *const u8) -> Option<NonNull<Page>> {
        TopLevel::checked_ptr_page(self, p)
    }

    /// `_mi_page_map_register`: map every slice of a page's area of `size`
    /// bytes at `area` ([`page_map_get_idx`]) to `page`. Done before any
    /// block of the page is handed out.
    ///
    /// # Errors
    /// [`RegisterError`] when the range leaves the map or a sub map cannot
    /// be allocated; the range is then unmapped.
    pub fn register(
        &self,
        page: NonNull<Page>,
        area: *const u8,
        size: usize,
    ) -> Result<(), RegisterError> {
        TopLevel::register(self, page, area, size)
    }

    /// `_mi_page_map_unregister`: unmap the slices [`register`](Self::register)
    /// mapped for a page of `size` bytes at `area`. Done before the range is
    /// reused; harmless on a range never registered.
    pub fn unregister(&self, area: *const u8, size: usize) {
        TopLevel::unregister(self, area, size);
    }

    /// `_mi_page_map_unregister_range`: unmap the `size.div_ceil(slice)`
    /// slices from the one holding `start` (an arena being unloaded).
    pub fn unregister_range(&self, start: *const u8, size: usize) {
        TopLevel::unregister_range(self, start, size);
    }

    /// `_mi_page_map_unsafe_destroy`: forget every sub map, for
    /// `destroy_on_exit`; every lookup is `None` afterwards. The sub maps
    /// stay mapped (a lookup racing the teardown may still hold one) where
    /// upstream frees them.
    pub fn unsafe_destroy(&self) {
        TopLevel::unsafe_destroy(self);
    }

    /// Release every sub map and clear the map. `&mut self` is what makes
    /// it sound where [`unsafe_destroy`](Self::unsafe_destroy) cannot free:
    /// every sub map borrow is bound to a shared borrow of the map, so none
    /// is live. For the maps tests own; the process map is never `&mut`.
    #[cfg(test)]
    pub(crate) fn release_submaps(&mut self) {
        for slot in &mut self.submaps {
            let sub = core::mem::replace(slot.get_mut(), ptr::null_mut());
            // SAFETY: a non-null entry is the sub map `alloc_submap` made,
            // a guard page past the base of its reservation of
            // `submap_reserved_size()` bytes (`mi_page_map_submap_memid`),
            // and published here (and nowhere else). Swapped out above, it
            // is released once, and nothing borrows it (`&mut self`).
            if let Some(res) = unsafe {
                crate::prim::Reservation::from_raw_parts(
                    sub.cast::<u8>().wrapping_sub(os_secure_guard_page_size()),
                    submap_reserved_size(),
                )
            } {
                let _ = crate::os::os_free(res);
            }
        }
    }
}

/// Bytes of a sub map's reservation: its size rounded up to OS pages, as
/// [`os_alloc_aligned`](crate::os::os_alloc_aligned) reserves it, and its
/// two guard pages under `secure`.
#[cfg(test)]
fn submap_reserved_size() -> usize {
    crate::os::page_align_up(core::mem::size_of::<Submap>()) + 2 * os_secure_guard_page_size()
}

/// `mi_page_map_alloc_submap` with `_mi_os_alloc_with_guards`: a
/// committed, zeroed sub map, not yet published, and the reservation that
/// holds it, between two guard pages under `secure`.
fn alloc_submap() -> Option<(crate::prim::Reservation, *mut Submap)> {
    #[cfg(all(test, feature = "std"))]
    if test_hooks::take_submap_failure() {
        return None;
    }
    let size = core::mem::size_of::<Submap>();
    let guard_size = os_secure_guard_page_size();
    let reserve = crate::os::page_align_up(size).checked_add(2 * guard_size)?;
    let mut res =
        crate::os::os_alloc_aligned(reserve, core::mem::align_of::<Submap>(), true, false).ok()?;
    #[cfg(test)]
    debug_assert_eq!(res.size(), submap_reserved_size());
    let sub = res.base().wrapping_add(guard_size);
    if guard_size > 0 {
        let memid = MemId::create_os(
            res.base(),
            res.size(),
            res.size(),
            res.is_zero(),
            res.is_large(),
        );
        for guard in os_secure_guard_pages_around(sub, size) {
            // As upstream, a refusal is reported and the sub map used.
            os_secure_guard_page_set_at(res.range(guard, guard_size), memid);
        }
    }
    if !res.is_zero() {
        // SAFETY: `sub` is the start of `size` committed bytes of the fresh
        // mapping `res` (`os_alloc_aligned` rounds up; the guard pages lie
        // around them), not yet published, so this thread alone writes it.
        unsafe { sub.write_bytes(0, size) };
    }
    Some((res, sub.cast()))
}

/// Test-only fault injection: fail this thread's next `n` sub map
/// allocations.
#[cfg(all(test, feature = "std"))]
pub(crate) mod test_hooks {
    use core::cell::Cell;

    std::thread_local! {
        static FAIL_SUBMAPS: Cell<usize> = const { Cell::new(0) };
    }

    /// Fail this thread's next `n` sub map allocations.
    pub fn fail_next_submaps(n: usize) {
        FAIL_SUBMAPS.with(|c| c.set(n));
    }

    pub(super) fn take_submap_failure() -> bool {
        FAIL_SUBMAPS.with(|c| {
            let n = c.get();
            c.set(n.saturating_sub(1));
            n > 0
        })
    }
}

#[cfg(test)]
mod tests;
