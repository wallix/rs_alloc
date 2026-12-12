//! Page allocation from arenas and the OS (upstream
//! `src/arena/arena-page-alloc.c`: `_mi_arenas_page_alloc`,
//! `mi_arenas_page_alloc_fresh`, `_mi_arenas_page_free_prim`).
//!
//! A small page is one slice, a medium page eight; a block above
//! [`LARGE_MAX_OBJ_SIZE`], or aligned above [`PAGE_MAX_OVERALLOC_ALIGN`],
//! gets a singleton page of its own. Where the metadata is aligned, a small
//! page keeps it in front of its first block and any other page uses its
//! entry in the aligned metadata array of its arena area
//! ([`aligned_ptr_page0`]); an OS page gets a `PAGE_META_ALIGNMENT`-aligned
//! mapping with the array in front of the page. Every slice entry of a page
//! with aligned metadata links to the page (`self`), the first two of a
//! singleton. Under `secure` an arena page uses the slot of its first slice
//! in its arena's `pages_meta` ([`super::arena::Arena::page_meta_at_slice`]), apart from
//! its blocks; a page allocated from the OS directly keeps it in front of
//! its area, between guard pages. Elsewhere (wasm, a fixed region) the
//! metadata is in front. Under `secure` a singleton page (a huge block) is
//! followed by a guard page, so that an overflow past the block faults.
//!
//! Not here (later phases): commit on demand (`page_commit_on_demand` is
//! 0: pages are committed), memory tags.

use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering;

use super::arena::{
    ARENA_GUARD_SLICES, Arena, Claim, Subproc, arena_max_object_size, arena_os_alloc_aligned,
    arenas_try_alloc, size_of_slices, slice_count_of_size,
};
use super::arena_abandon::{heap_ensure_arena_pages, page_arena, page_heap, try_find_abandoned};
use super::geometry::{ARENA_SLICE_ALIGN, ARENA_SLICE_SIZE, SIZE_SIZE};
use super::memid::{MemId, MemKind};
use super::page::{
    GUARDED, LARGE_MAX_OBJ_SIZE, MAX_ALIGN_SIZE, MEDIUM_PAGE_SIZE, PAGE_INFO_SIZE,
    PAGE_LARGE_CACHE_OFFSET_MAX, PAGE_LARGE_CACHE_OFFSET_UNIT, PAGE_MAX_OVERALLOC_ALIGN,
    PAGE_MAX_START_BLOCK_ALIGN2, PAGE_OSPAGE_BLOCK_ALIGN2, PAGE_SMALL_CACHE_OFFSET_MAX,
    PAGE_SMALL_CACHE_OFFSET_UNIT, Page, PageInit, SECURE, SMALL_MAX_OBJ_SIZE, SMALL_PAGE_SIZE,
    SMALL_SIZE_MAX, block_size_has_large_cache_offset, block_size_is_medium,
    natural_alignment_of_size,
};
use super::page_map::{
    PAGE_META_ALIGNMENT, PAGE_META_IS_ALIGNED, PAGE_META_IS_SEPARATED, PAGE_META_SIZE,
    aligned_ptr_page0, page_map_register, page_map_unregister, page_meta_aligned_index,
};
use super::theap::{Theap, yield_now};
use crate::os;
use crate::os::{
    os_secure_guard_page_reset_at, os_secure_guard_page_set_at, os_secure_guard_page_size,
    os_secure_guard_pages_around,
};

/// `MI_PAGE_ALIGN`.
const PAGE_ALIGN: usize = ARENA_SLICE_ALIGN;

/// `MI_PAGE_META_OS_IS_SEPARATED`: a page allocated from the OS keeps its
/// metadata in front of its area, apart from it (between guards under
/// `secure`), where the metadata is aligned or there are guard slices.
const PAGE_META_OS_IS_SEPARATED: bool =
    PAGE_META_IS_ALIGNED || (PAGE_META_IS_SEPARATED && ARENA_GUARD_SLICES != 0);

/// `mi_page_guards_t`: the guard page a fresh page gets after its blocks
/// (`end`, its size; 0: none). There is no front guard page: only
/// upstream's meta theaps have one.
#[derive(Clone, Copy)]
struct PageGuards {
    end: usize,
}

impl PageGuards {
    const NONE: Self = Self { end: 0 };
}

/// `mi_theap_page_guards`: under `secure`, a singleton page of `size`
/// bytes (huge blocks) is followed by a guard page, if that takes at most
/// a quarter of it, unless the theap's heap allocates from a pinned
/// exclusive arena (pinned memory cannot be protected). No theap guards
/// its other pages (upstream: meta theaps, and every page at
/// `MI_SECURE>=5`).
fn page_guards(theap: &Theap, size: usize, singleton: bool) -> PageGuards {
    let gsize = os_secure_guard_page_size();
    if theap
        .heap()
        .exclusive_arena()
        .is_some_and(|a| a.memid().is_pinned)
    {
        return PageGuards::NONE;
    }
    if singleton && SECURE && gsize > 0 && gsize <= size / 4 {
        PageGuards { end: gsize }
    } else {
        PageGuards::NONE
    }
}

/// `MI_PAGE_META_SMALL_IS_ALIGNED`: small pages keep their metadata in
/// front of their slices.
const PAGE_META_SMALL_IN_FRONT: bool = PAGE_META_IS_ALIGNED;

/// Some power-of-two block sizes up to `PAGE_MAX_START_BLOCK_ALIGN2` are
/// above `SMALL_MAX_OBJ_SIZE`, so get medium pages and a large cache offset:
/// the fixed geometry only.
const POW2_HAS_LARGE_CACHE_OFFSET: bool = PAGE_MAX_START_BLOCK_ALIGN2 > SMALL_MAX_OBJ_SIZE;

/// `x` rounded up to a multiple of `a > 0` (any `a`).
#[inline]
fn align_up_any(x: usize, a: usize) -> usize {
    if a.is_power_of_two() {
        (x + a - 1) & !(a - 1)
    } else {
        (x + a - 1).checked_div(a).unwrap_or(0).saturating_mul(a)
    }
}

/// `mi_page_cache_offset_index`: a Fibonacci hash of the page index spread
/// over `noffsets`.
fn cache_offset_index(slice_start: *mut u8, slice_count: usize, noffsets: usize) -> usize {
    let page_index = (slice_start.addr() >> super::geometry::ARENA_SLICE_SHIFT)
        .checked_div(slice_count)
        .unwrap_or(0);
    let hash = if SIZE_SIZE == 8 {
        page_index.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize)
    } else {
        page_index.wrapping_mul(0x9E37_79B9)
    };
    ((hash >> (usize::BITS - 16)) * noffsets) >> 16
}

/// `mi_page_small_block_cache_offset`.
fn small_block_cache_offset(slice_start: *mut u8, slice_count: usize, bsize: usize) -> usize {
    let unit = PAGE_SMALL_CACHE_OFFSET_UNIT.max(natural_alignment_of_size(bsize));
    if unit > PAGE_SMALL_CACHE_OFFSET_MAX {
        return 0;
    }
    cache_offset_index(
        slice_start,
        slice_count,
        1 + PAGE_SMALL_CACHE_OFFSET_MAX.checked_div(unit).unwrap_or(0),
    ) * unit
}

/// `mi_page_block_cache_offset`: the offset of the first block that spreads
/// pages over the cache sets (issue #1121).
fn block_cache_offset(
    slice_start: *mut u8,
    slice_count: usize,
    bsize: usize,
    block_start: usize,
    os_align: bool,
    page_size: usize,
) -> usize {
    if os_align {
        return 0;
    }
    if !block_size_has_large_cache_offset(bsize) {
        return small_block_cache_offset(slice_start, slice_count, bsize);
    }
    if !block_can_use_large_cache_offset(bsize) {
        return 0;
    }
    // Power-of-two blocks up to `PAGE_MAX_START_BLOCK_ALIGN2` stay aligned to
    // their size (`natural_alignment_of_size`). Upstream's are all small;
    // on the fixed geometry those above `SMALL_MAX_OBJ_SIZE` (682 bytes) get
    // medium pages, and step their offset by their size.
    let unit = if POW2_HAS_LARGE_CACHE_OFFSET
        && bsize.is_power_of_two()
        && bsize <= PAGE_MAX_START_BLOCK_ALIGN2
    {
        bsize
    } else {
        PAGE_LARGE_CACHE_OFFSET_UNIT
    };
    if unit > PAGE_LARGE_CACHE_OFFSET_MAX {
        return 0;
    }
    let mut slack = page_size
        .saturating_sub(block_start)
        .checked_rem(bsize)
        .unwrap_or(0);
    if slack < unit && bsize <= page_size / 8 {
        slack += bsize;
    }
    let noffsets = 1 + slack.min(PAGE_LARGE_CACHE_OFFSET_MAX) / unit;
    cache_offset_index(slice_start, slice_count, noffsets) * unit
}

/// `mi_page_block_can_use_large_cache_offset`: under `guarded`, blocks of
/// whole OS pages stay OS-page aligned (for their guard pages).
fn block_can_use_large_cache_offset(bsize: usize) -> bool {
    block_size_has_large_cache_offset(bsize)
        && !(GUARDED && bsize.is_multiple_of(os::os_page_size()))
}

/// `mi_page_meta_in_front_block_start`.
fn in_front_block_start(bsize: usize, os_align: bool) -> usize {
    let ps = if GUARDED { os::os_page_size() } else { 0 };
    let offset = if GUARDED && !os_align && bsize.is_multiple_of(ps) && bsize > ps {
        // Blocks of two or more whole OS pages start OS-page aligned, so
        // that each can end in a guard page.
        align_up_any(PAGE_INFO_SIZE, ps)
    } else if os_align {
        PAGE_ALIGN
    } else if bsize != 0
        && ((bsize.is_power_of_two() && bsize <= PAGE_MAX_START_BLOCK_ALIGN2)
            || bsize <= SMALL_SIZE_MAX)
    {
        // Power-of-two blocks up to 4 KiB, and small blocks: to their size.
        align_up_any(PAGE_INFO_SIZE, bsize)
    } else if bsize != 0 && bsize & (PAGE_OSPAGE_BLOCK_ALIGN2 - 1) == 0 {
        let alignment = if block_can_use_large_cache_offset(bsize) {
            PAGE_LARGE_CACHE_OFFSET_UNIT
        } else {
            PAGE_OSPAGE_BLOCK_ALIGN2
        };
        align_up_any(PAGE_INFO_SIZE, alignment)
    } else {
        PAGE_INFO_SIZE
    };
    align_up_any(offset, MAX_ALIGN_SIZE)
}

/// `mi_page_meta_os_aligned_size`: the bytes of an aligned OS area's
/// metadata array up to the entries of a page at `page_offset`.
fn page_meta_os_aligned_size(page_offset: usize, max_page_meta_count: usize) -> usize {
    let first = page_offset >> super::geometry::ARENA_SLICE_SHIFT;
    let end = (page_offset + ARENA_SLICE_SIZE).div_ceil(ARENA_SLICE_SIZE) + max_page_meta_count;
    let count = (first..end)
        .map(|i| page_meta_aligned_index(i) + 1)
        .max()
        .unwrap_or(0);
    count * PAGE_META_SIZE
}

/// What [`alloc_fresh_area`] hands out.
struct FreshArea {
    claim: Claim,
    /// Start of the page's memory (its slices, or its OS area).
    start: *mut u8,
    /// The aligned metadata entry of the page, if any.
    page_meta: Option<NonNull<Page>>,
}

/// `mi_arenas_page_alloc_from_slices` and `mi_arenas_page_alloc_from_os`.
/// `allow_large`: the memory may be pinned (large OS pages), which cannot
/// hold a guard page.
fn alloc_fresh_area(
    theap: &Theap,
    slice_count: usize,
    max_page_meta_count: usize,
    block_alignment: usize,
    os_align: bool,
    allow_large: bool,
) -> Option<FreshArea> {
    let subproc = theap.heap().subproc();
    // A heap of an exclusive arena allocates nowhere else.
    let req_arena = theap.heap().exclusive_arena();
    let os_allowed = req_arena.is_none()
        && !crate::options::option_is_enabled(crate::options::DISALLOW_OS_ALLOC);
    let extra_slices = if os_align {
        block_alignment / ARENA_SLICE_SIZE - 1
    } else {
        0
    };
    if !crate::options::option_is_enabled(crate::options::DISALLOW_ARENA_ALLOC)
        && (!os_align || !os_allowed)
        && slice_count + extra_slices <= arena_max_object_size() / ARENA_SLICE_SIZE
    {
        let alignment = if os_align {
            block_alignment
        } else {
            ARENA_SLICE_ALIGN
        };
        let align_offset = if os_align && !PAGE_META_IS_SEPARATED {
            PAGE_ALIGN
        } else {
            0
        };
        if let Some(claim) = arenas_try_alloc(
            subproc,
            slice_count,
            alignment,
            align_offset,
            true,
            allow_large,
            req_arena,
            0,
        ) {
            let start = claim.ptr();
            let MemKind::Arena {
                arena_idx,
                slice_index,
                ..
            } = claim.memid().kind
            else {
                claim.release();
                return None;
            };
            let arena = subproc.arena_from_index(arena_idx as usize)?;
            if !arena.ensure_page_meta_committed(slice_index as usize) {
                claim.release();
                return None;
            }
            let page_meta = if PAGE_META_IS_ALIGNED {
                NonNull::new(aligned_ptr_page0(start))
            } else {
                NonNull::new(arena.page_meta_at_slice(slice_index as usize))
            };
            return Some(FreshArea {
                claim,
                start,
                page_meta,
            });
        }
    }
    alloc_from_os(
        slice_count,
        max_page_meta_count,
        block_alignment,
        os_align,
        allow_large,
        req_arena,
    )
}

/// `mi_arenas_page_alloc_from_os`. Where [`PAGE_META_OS_IS_SEPARATED`],
/// the mapping is `[guard slice | page metadata | guard page | ... | page]`
/// (the guards under `secure` only); with aligned metadata it is
/// `PAGE_META_ALIGNMENT`-aligned and the metadata is the aligned array, by
/// slice. Else the metadata is in front of the page. Refused for a
/// request of a specific arena (`req_arena`).
fn alloc_from_os(
    slice_count: usize,
    max_page_meta_count: usize,
    block_alignment: usize,
    os_align: bool,
    allow_large: bool,
    req_arena: Option<&Arena>,
) -> Option<FreshArea> {
    let alloc_size = size_of_slices(slice_count);
    if PAGE_META_OS_IS_SEPARATED {
        let page_alignment = block_alignment.max(PAGE_ALIGN);
        if PAGE_META_IS_ALIGNED && block_alignment >= PAGE_META_ALIGNMENT {
            crate::options::warning_message(
                "rs_alloc: warning: requested alignment is too large\n",
            );
            crate::prim::set_errno(crate::prim::EINVAL);
            return None;
        }
        let os_page = os::os_page_size();
        let guard_size = os_secure_guard_page_size();
        // The page area leaves room for the guards around the metadata.
        let meta_offset = size_of_slices(ARENA_GUARD_SLICES);
        let mut page_offset =
            align_up_any(size_of_slices(2 * ARENA_GUARD_SLICES + 1), page_alignment);
        let (meta_size, os_alignment) = if PAGE_META_IS_ALIGNED {
            let mut meta_size = page_meta_os_aligned_size(page_offset, max_page_meta_count);
            while meta_offset + align_up_any(meta_size, os_page) + guard_size > page_offset {
                // The spread entries need more room in front of the page.
                page_offset += page_alignment;
                meta_size = page_meta_os_aligned_size(page_offset, max_page_meta_count);
            }
            (meta_size, PAGE_META_ALIGNMENT)
        } else {
            (core::mem::size_of::<Page>(), page_alignment)
        };
        let mut claim = arena_os_alloc_aligned(
            alloc_size.checked_add(page_offset)?,
            os_alignment,
            0,
            false,
            false,
            req_arena,
        )?;
        let committed = claim
            .range(meta_offset, meta_size)
            .is_some_and(|r| os::os_commit(r.span()).is_ok())
            && claim
                .range(page_offset, alloc_size)
                .is_some_and(|r| os::os_commit(r.span()).is_ok());
        if !committed {
            claim.release();
            return None;
        }
        let memid = claim.memid();
        if guard_size > 0 && memid.initially_committed && !memid.is_pinned {
            // Else the guards were never committed: inaccessible already.
            let meta_start = claim.ptr().wrapping_add(meta_offset);
            for guard in os_secure_guard_pages_around(meta_start, meta_size) {
                let offset = guard.addr().wrapping_sub(claim.ptr().addr());
                os_secure_guard_page_set_at(claim.range(offset, guard_size), memid);
            }
        }
        let start = claim.ptr().wrapping_add(page_offset);
        let page_meta = if PAGE_META_IS_ALIGNED {
            NonNull::new(aligned_ptr_page0(start))
        } else {
            NonNull::new(claim.ptr().wrapping_add(meta_offset).cast::<Page>())
        };
        Some(FreshArea {
            claim,
            start,
            page_meta,
        })
    } else {
        let claim = if os_align {
            arena_os_alloc_aligned(
                alloc_size,
                block_alignment,
                PAGE_ALIGN,
                true,
                allow_large,
                req_arena,
            )?
        } else {
            arena_os_alloc_aligned(alloc_size, PAGE_ALIGN, 0, true, allow_large, req_arena)?
        };
        let start = claim.ptr();
        Some(FreshArea {
            claim,
            start,
            page_meta: None,
        })
    }
}

/// `mi_arenas_page_alloc_fresh`: a fresh page of `slice_count` slices for
/// blocks of `block_size`, with the guard pages `guards`, registered and
/// owned by `theap`, its free list not yet initialised.
fn page_alloc_fresh(
    theap: &'static Theap,
    slice_count: usize,
    block_size: usize,
    block_alignment: usize,
    guards: PageGuards,
) -> Option<&'static Page> {
    let os_align = block_alignment > PAGE_MAX_OVERALLOC_ALIGN;
    let singleton = os_align || block_size > LARGE_MAX_OBJ_SIZE;
    let max_page_meta_count = if singleton && slice_count > 2 {
        2
    } else {
        slice_count
    };
    let area = alloc_fresh_area(
        theap,
        slice_count,
        max_page_meta_count,
        block_alignment,
        os_align,
        guards.end == 0, // large OS pages cannot be protected
    )?;
    let alloc_size = size_of_slices(slice_count);
    let slice_start = area.start;
    // `mi_page_meta_select`.
    let (page_ptr, mut block_start) = match area.page_meta {
        Some(meta)
            if !(PAGE_META_SMALL_IN_FRONT && !os_align && block_size <= SMALL_MAX_OBJ_SIZE) =>
        {
            (meta.as_ptr(), 0)
        }
        _ => (
            slice_start.cast::<Page>(),
            in_front_block_start(block_size, os_align),
        ),
    };
    block_start += block_cache_offset(
        slice_start,
        slice_count,
        block_size,
        block_start,
        os_align,
        alloc_size - guards.end,
    );
    let reserved = if os_align {
        1
    } else {
        alloc_size
            .saturating_sub(guards.end)
            .saturating_sub(block_start)
            .checked_div(block_size)
            .unwrap_or(0)
    };
    // The end guard page is right after the blocks.
    let page_end = if guards.end > 0 {
        (block_start + reserved * block_size).next_multiple_of(os::os_page_size())
    } else {
        alloc_size
    };
    if reserved == 0 || reserved > usize::from(u16::MAX) || page_end + guards.end > alloc_size {
        release_area(area.claim);
        return None;
    }
    // The heap's maps of the arena, made now so that the page can always
    // be registered and abandoned.
    let heap = theap.heap();
    let arena_pages = match area.claim.memid().kind {
        MemKind::Arena { arena_idx, .. } => {
            let Some(ap) = heap
                .subproc()
                .arena_from_index(arena_idx as usize)
                .and_then(|arena| heap_ensure_arena_pages(heap, arena))
            else {
                release_area(area.claim);
                return None;
            };
            Some(ap)
        }
        _ => None,
    };
    let mut claim = area.claim;
    let mut memid = claim.memid();
    memid.initially_committed = true;
    memid.guard_end = guards.end > 0;
    if memid.guard_end {
        // `mi_arenas_page_init_memory`: the end guard page, reset by
        // `PageMemory::release` (a refusal is reported, as upstream).
        let offset = slice_start.addr() - claim.ptr().addr() + page_end;
        os_secure_guard_page_set_at(claim.range(offset, guards.end), memid);
    }
    let _ = claim.into_raw_parts(); // recorded by `memid`: `page_area`
    let init = PageInit {
        page_start: slice_start.wrapping_add(block_start),
        block_size,
        reserved,
        memid,
        is_huge: singleton,
        slice_pcommitted: 0,
        theap,
        heap,
        thread_id: theap.thread_id(),
    };
    // SAFETY: `page_ptr` is the page's metadata: in front of its slices
    // (the first `PAGE_INFO_SIZE` bytes of the claimed, committed memory,
    // which the first block follows), its entry in the aligned metadata
    // array of the area that holds the slices (committed above, 64-byte
    // aligned, two cache lines, and the entry of this page's first slice,
    // which no other live page has), or the slot of its first slice in the
    // arena's `pages_meta` (in the committed info slices, aligned, one
    // `Page` each, one-to-one with the slices, so no other live page has
    // it), or, for an OS page under `secure`, the committed metadata page
    // in front of its area in the same mapping (page aligned). Either way
    // the memory is the page's alone from the claim on and lives until
    // `page_free_prim` gives the claim back; the page is unlinked from
    // every theap before that, so the `'static` reference is never used
    // past it.
    let page: &'static Page = unsafe {
        page_ptr.write(Page::new(&init));
        &*page_ptr
    };
    if PAGE_META_IS_ALIGNED {
        link_aligned_meta(page, slice_start, slice_count, max_page_meta_count);
    }
    // `mi_arenas_page_register` (the page is owned from `Page::new` on).
    match (memid.kind, arena_pages) {
        (MemKind::Arena { slice_index, .. }, Some(ap)) => {
            ap.pages.set(slice_index as usize);
        }
        _ => {
            heap.os_page_count_adjust(true);
            heap.stats().pages_os_allocated.increase(1, false);
        }
    }
    let (area_start, area_size) = page_area(page);
    if page_map_register(NonNull::from(page), area_start, area_size).is_err() {
        page_free_prim(page).release();
        return None;
    }
    let stats = theap.stats();
    stats.pages.increase(1, true);
    if let Some(b) = stats.page_bins.get(super::pages::page_stats_bin(page)) {
        b.increase(1, true);
    }
    Some(page)
}

/// `mi_arenas_page_link_aligned_meta`: point the aligned entries of the
/// page's slices (the first `max_page_meta_count`) at the page.
fn link_aligned_meta(
    page: &'static Page,
    slice_start: *mut u8,
    slice_count: usize,
    max_page_meta_count: usize,
) {
    let count = if slice_count > 1 {
        max_page_meta_count
    } else {
        1
    };
    for i in 0..count {
        let meta = aligned_ptr_page0(slice_start.wrapping_add(size_of_slices(i)));
        if meta.is_null() {
            continue;
        }
        // SAFETY: `meta` is the aligned entry of a slice of this page, in
        // the committed metadata array of its area (`alloc_fresh_area`);
        // only its `self` field is written, an atomic. Release pairs with
        // the acquire of `aligned_ptr_page`.
        unsafe { &(*meta).self_page }.store(ptr::from_ref(page).cast_mut(), Ordering::Release);
    }
}

/// Give back a claim that no page was made of.
fn release_area(claim: Claim) {
    claim.release();
}

/// The memory a page was handed, as `mi_page_slice_start` and
/// `mi_page_full_size`: its arena slices; for an OS page the rest of the
/// mapping from the page's metadata (in front) or slices (aligned
/// metadata). What the page map registers and the free gives back.
fn page_area(page: &Page) -> (*mut u8, usize) {
    let subproc = page_heap(page).subproc();
    match page.memid().kind {
        MemKind::Arena {
            arena_idx,
            slice_index,
            slice_count,
        } => match subproc.arena_from_index(arena_idx as usize) {
            Some(arena) => (
                arena.slice_start(slice_index as usize),
                size_of_slices(slice_count as usize),
            ),
            None => (ptr::null_mut(), 0),
        },
        MemKind::Os { base, size, .. } => {
            let start = if PAGE_META_OS_IS_SEPARATED {
                page.slice_start()
            } else {
                ptr::from_ref(page).cast_mut().cast::<u8>()
            };
            let end = base.addr().saturating_add(size);
            (start, end.saturating_sub(start.addr()))
        }
        _ => (ptr::null_mut(), 0),
    }
}

/// The memory of an unregistered page, not yet given back: the page's
/// metadata may live in it. Given back by `release`, once no frame holds
/// the page as an argument any more (a reference argument stays protected
/// until its call returns).
#[must_use = "the page's memory leaks unless released"]
pub struct PageMemory {
    subproc: &'static Subproc,
    area: *mut u8,
    size: usize,
    memid: MemId,
    /// The end guard page, where `memid.guard_end`.
    guard_end: *mut u8,
}

impl PageMemory {
    /// The second half of `_mi_arenas_page_free_prim`: lift the end guard
    /// page, then give the memory back. Every reference to the page is dead
    /// from here on. Arena slices whose guard page the OS keeps protected
    /// are not given back: a later page over them would fault there.
    pub fn release(self) {
        // SAFETY: the raw parts are those `page_alloc_fresh` recorded of
        // the page's claim in its heap's subprocess (`page_area`, `memid`),
        // taken back once: a `PageMemory` is made once per page, by
        // `page_free_prim`, and consumed here.
        let claim =
            unsafe { Claim::from_raw_parts(self.subproc, self.area, self.size, self.memid) };
        let Some(mut claim) = claim else { return };
        if self.memid.guard_end {
            let offset = self.guard_end.addr().wrapping_sub(self.area.addr());
            let range = claim.range(offset, os_secure_guard_page_size());
            if !os_secure_guard_page_reset_at(range, self.memid)
                && matches!(self.memid.kind, MemKind::Arena { .. })
            {
                let _ = claim.into_raw_parts(); // the slices stay claimed
                return;
            }
        }
        claim.release();
    }
}

/// `_mi_arenas_page_free_prim`: take a page, which is in no theap and no
/// abandoned registry any more and which the caller owns, out of its heap,
/// unregister it, and hand out its memory.
pub fn page_free_prim(page: &Page) -> PageMemory {
    let memid = page.memid();
    let (area, size) = page_area(page);
    let heap = page_heap(page);
    match page_arena(page) {
        Some((page_arena_, slice_index)) => {
            // Waits while a heap move holds the bit (`heap::move_page_at`).
            if let Some(ap) = heap.arena_pages(page_arena_) {
                ap.pages.clear_once_set(slice_index, yield_now);
            }
        }
        None => {
            heap.stats().pages_os_allocated.decrease(1, false);
            // The last access to the heap (`heap::move_pages` waits for it).
            heap.os_page_count_adjust(false);
        }
    }
    page_map_unregister(area, size);
    let guard_end = if memid.guard_end {
        page.slice_start().wrapping_add(page.guard_end_offset())
    } else {
        ptr::null_mut()
    };
    PageMemory {
        subproc: heap.subproc(),
        area,
        size,
        memid,
        guard_end,
    }
}

/// `_mi_page_init`: key the page and build its first free blocks.
fn page_init(theap: &Theap, page: &Page) {
    if super::page::ENCODE_FREELIST {
        page.set_keys(theap.random_next(), theap.random_next());
    }
    super::pages::page_extend_free(theap, page);
}

/// `_mi_arenas_page_alloc`: a fresh page for blocks of `block_size`, at
/// `block_alignment` if that is above [`PAGE_MAX_OVERALLOC_ALIGN`].
pub fn page_alloc(
    theap: &'static Theap,
    block_size: usize,
    block_alignment: usize,
) -> Option<&'static Page> {
    let page = if block_alignment > PAGE_MAX_OVERALLOC_ALIGN {
        singleton_alloc(theap, block_size, block_alignment)
    } else if block_size <= SMALL_MAX_OBJ_SIZE {
        return regular_alloc(theap, slice_count_of_size(SMALL_PAGE_SIZE), block_size);
    } else if block_size_is_medium(block_size) {
        return regular_alloc(theap, slice_count_of_size(MEDIUM_PAGE_SIZE), block_size);
    } else {
        singleton_alloc(theap, block_size, block_alignment)
    }?;
    page_init(theap, page);
    Some(page)
}

/// `mi_arenas_page_regular_alloc`: an abandoned page of the heap (owned,
/// still abandoned, for the caller to reclaim), or a fresh one.
fn regular_alloc(
    theap: &'static Theap,
    slice_count: usize,
    block_size: usize,
) -> Option<&'static Page> {
    if let Some(page) = try_find_abandoned(theap, block_size) {
        return Some(page);
    }
    let page = page_alloc_fresh(theap, slice_count, block_size, 1, PageGuards::NONE)?;
    page_init(theap, page);
    Some(page)
}

/// `mi_arenas_page_singleton_alloc`.
fn singleton_alloc(
    theap: &'static Theap,
    block_size: usize,
    block_alignment: usize,
) -> Option<&'static Page> {
    let os_align = block_alignment > PAGE_MAX_OVERALLOC_ALIGN;
    let info_size = if PAGE_META_OS_IS_SEPARATED {
        0
    } else if os_align {
        PAGE_ALIGN
    } else {
        PAGE_INFO_SIZE
    };
    let cache_offset_size = if !os_align && block_size_has_large_cache_offset(block_size) {
        PAGE_LARGE_CACHE_OFFSET_MAX
    } else {
        0
    };
    let size = info_size
        .checked_add(cache_offset_size)?
        .checked_add(block_size)?;
    // The guard pages by the page size without them.
    let guards = page_guards(theap, size_of_slices(slice_count_of_size(size)), true);
    page_alloc_fresh(
        theap,
        slice_count_of_size(size.checked_add(guards.end)?),
        block_size,
        block_alignment,
        guards,
    )
}

#[cfg(test)]
mod tests;
