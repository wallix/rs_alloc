//! Fixed-region prim backend: memory is a range someone hands us, once.
//!
//! This is the backend for a target with no OS at all — a microcontroller,
//! where "memory" is a region the linker reserved and there is no `mmap`, no
//! `VirtualAlloc`, and nothing to give it back to. It is the second
//! implementation of the prim seam; the first is the four platform arms in
//! [`super`].
//!
//! It is **always compiled** so that it is type-checked and unit-tested on the
//! host, and **selected** only where no platform arm matches. No hosted build
//! uses it.
//!
//! Every consequence of "the region is all there is", and what each one costs:
//!
//! - **The backend cannot allocate.** It *is* the allocator's memory source, so
//!   its own bookkeeping must be a fixed static: [`MAX_EXTENTS`] free extents in
//!   two `AtomicUsize` arrays, guarded by a spin lock. That bound is a real
//!   limit — a fragmentation pattern needing more than [`MAX_EXTENTS`] holes
//!   fails the free rather than corrupting anything (see [`prim_free`]).
//! - **`free` genuinely frees**, unlike the wasm backend: an extent returns to
//!   the list and coalesces with its neighbours.
//! - **There is no MMU**, so [`prim_commit`] / [`prim_decommit`] / [`prim_reset`] are no-ops
//!   over memory that is always backed, and [`prim_protect`] returns an error rather
//!   than pretending. That is the same call the wasm backend makes and for the
//!   same reason: a guard page that cannot trap would let a `secure` build
//!   claim a hardening it does not have.
//! - **There is no clock and one thread**, so [`prim_clock_now`] is a monotonic
//!   counter (purge *ordering* survives; duration does not) and [`prim_thread_id`] is
//!   a non-zero constant. TLS is a fixed static table whose destructors never
//!   run, because there is no thread exit to run them at.
//! - **Memory is not known-zero.** A `.bss` region starts zeroed, but a range
//!   handed back by [`prim_free`] and re-served does not, and the backend cannot tell
//!   the two apart. [`prim_alloc`] therefore reports `is_zero: false` always, which
//!   is the conservative direction: a caller that needs zeros writes them.
//! - **Alignment is absolute**, as an OS's is. The core's page map indexes
//!   [`ARENA_SLICE_SIZE`] slices by address, so a slice must start on a slice
//!   boundary or two pages would share an entry; and an aligned allocation is
//!   placed by address. A region therefore starts on a slice boundary
//!   ([`REGION_ALIGN`]).
//!
//! # How the v3 core consumes a region
//!
//! The core runs the fixed geometry here (`geometry.rs`, `GEOMETRY_FIXED`):
//! 8 KiB slices, small arenas, a page map of `FIXED_PAGE` sub maps. Every
//! number in the sizing API below is derived from it:
//!
//! - **Arenas.** The core first asks for an arena of a quarter of the
//!   `arena_reserve` option (32 MiB on a 32-bit target); on a smaller region
//!   that fails, and it reserves an arena of `SMALL_ARENA_RESERVE` instead:
//!   16 slices, 128 KiB, slice-aligned, from the bottom of the region. The
//!   first slices of each hold its info (descriptor and bitmaps): one on a
//!   32-bit target, two on a 64-bit one. An arena is reserved only when no
//!   arena has room for a claim, and it is never given back.
//! - **The theap.** The first allocation makes the thread's theap: one slice
//!   on a 32-bit target, two on a 64-bit one, from the first arena.
//! - **Pages.** A block up to `SMALL_MAX_OBJ_SIZE` (682 bytes) lives on a
//!   small page of one slice, one up to `MEDIUM_MAX_OBJ_SIZE` (10 KiB) on a
//!   medium page of eight; a larger one gets a singleton page of its own
//!   ([`singleton_slices`]). A page is claimed from an arena; when none has
//!   room and the rest of the region cannot hold a new arena, or the page and
//!   an arena's info do not fit one ([`Shape::from_arena`]), the page is
//!   taken from the region directly (upstream: from the OS), rounded as
//!   `os_good_alloc_size` rounds.
//! - **The page map.** Each 8 MiB window of addresses a page lies in needs a
//!   sub map of one `FIXED_PAGE` (two on a 64-bit target), placed at the top
//!   of the region. A region can straddle a window boundary, so it budgets
//!   two windows (plus one per 8 MiB of length): one slice on a 32-bit target.
//!
//! The sizing assumes the region is smaller than the first arena request; a
//! larger region gets that arena first, whose info costs less per slice, so
//! the numbers remain sufficient though no longer the smallest.
//!
//! On a hosted build the module is compiled with that build's geometry, which
//! is the fixed one only under `--cfg rs_alloc_v3_fixed`; its sizing numbers
//! describe a fixed region under that cfg and on a fixed-region build.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use super::{Alloc, MemConfig, Range, Reservation, Span, TlsDtor, align_up};
use crate::arena::{SMALL_ARENA_RESERVE, slice_count_of_size};
use crate::geometry::GEOMETRY;
use crate::page::{
    LARGE_MAX_OBJ_SIZE, MEDIUM_PAGE_SIZE, PADDING_SIZE, PAGE_INFO_SIZE,
    PAGE_LARGE_CACHE_OFFSET_MAX, PAGE_LARGE_CACHE_OFFSET_UNIT, PAGE_MAX_START_BLOCK_ALIGN2,
    PAGE_OSPAGE_BLOCK_ALIGN2, PAGE_SMALL_CACHE_OFFSET_MAX, SMALL_MAX_OBJ_SIZE, SMALL_PAGE_SIZE,
    SMALL_SIZE_MAX, bin, bin_size,
};
use crate::page_map::PAGE_MAP_SUB_COUNT;

/// The error type every fallible entry point here returns, re-exported so the
/// whole fixed-region recipe is reachable from ONE path.
///
/// It is also public as [`crate::prim::PrimError`], but only from the parent
/// module; re-exported here, a seam re-exporting this API in one `pub use`
/// can name the type `Region`, `good_region_size`, `init_region` and the
/// `FERR_*` values fail with. Same type, one more path.
pub use super::PrimError;

/// The core's slice (`MI_ARENA_SLICE_SIZE`): 8 KiB on the fixed geometry.
/// The granule of a region: arenas, pages and the theap are whole slices,
/// and a [`Region`] is a whole number of them.
pub const ARENA_SLICE_SIZE: usize = crate::geometry::ARENA_SLICE_SIZE;

/// The slice, under the short name the arithmetic below uses.
const SLICE: usize = ARENA_SLICE_SIZE;

/// Synthetic error code. The backends surface no errno, so any non-zero
/// sentinel does; this one is distinct from wasm's `0xBEEF` and the mock's.
const FERR: PrimError = 0xF13D;

/// The region is smaller than one [`FIXED_PAGE`].
pub const FERR_TOO_SMALL: PrimError = 0xF13E;

/// The region cannot hold the theap, one page and the page map
/// ([`MIN_REGION`] from its real base), so the allocator above this backend
/// could never serve anything.
pub const FERR_GEOMETRY: PrimError = 0xF13F;

/// A region is already registered; this backend takes one, once.
pub const FERR_REGISTERED: PrimError = 0xF140;

/// The region's BASE costs at least one whole slice: from this address the
/// region yields less than the same length would from a
/// [`REGION_ALIGN`]-aligned one.
///
/// This is the shape a caller who sized the region *exactly* — with
/// [`good_region_size`] or [`region_for`] — hits when the container holding
/// it is not slice-aligned, which a plain `static [u8; N]` is not: slices
/// start on slice boundaries, so the run-up to the first one is lost, and
/// against an exact length that is the region's last slice. `init_region`
/// knows the exact answer, so it refuses instead of serving less than the
/// size promised. The fix is [`Region`], which is aligned by construction.
pub const FERR_MISALIGNED: PrimError = 0xF141;

/// Page granularity reported to the layers above. A chip has no paging
/// hardware, so this is a bookkeeping unit rather than a hardware fact; 4 KiB
/// matches the flash/RAM block size the ESP parts use. The page map's sub
/// maps are one page each on a 32-bit target.
pub const FIXED_PAGE: usize = 4096;

/// The alignment a region's base needs: one slice ([`ARENA_SLICE_SIZE`]),
/// 8 KiB on the fixed geometry.
///
/// The page map indexes slices by address (`addr >> 13`), so a slice that
/// does not start on a slice boundary shares its first and last entry with
/// its neighbours, and a free in one page would resolve to the next. Every
/// slice therefore starts on a slice boundary, and so must the region: from
/// a base off that grid the run-up to the first boundary is lost.
pub const REGION_ALIGN: usize = SLICE;

// Every header the core writes at a slice start (a page's metadata, an
// arena's info, a theap) is satisfied by a slice boundary.
const _: () = assert!(
    core::mem::align_of::<crate::page::Page>() <= REGION_ALIGN
        && core::mem::align_of::<crate::arena::Arena>() <= REGION_ALIGN
        && core::mem::align_of::<crate::bitmap::Bchunk>() <= REGION_ALIGN
        && core::mem::align_of::<crate::theap::Theap>() <= REGION_ALIGN,
    "a slice boundary must satisfy every header written at one"
);

/// Slices of the arena the core reserves on a region ([`SMALL_ARENA_RESERVE`]).
const ARENA_SLICES: usize = SMALL_ARENA_RESERVE / SLICE;
/// Slices of an arena that hold its info (`mi_arena_info_slices_needed`).
const ARENA_INFO_SLICES: usize = GEOMETRY.info_slices(ARENA_SLICES, FIXED_PAGE);
/// Slices of an arena left for pages.
const ARENA_FREE_SLICES: usize = ARENA_SLICES - ARENA_INFO_SLICES;
/// Slices of the thread's theap (`theap_new`).
const THEAP_SLICES: usize = slice_count_of_size(core::mem::size_of::<crate::theap::Theap>());
/// Bytes of one page-map sub map, as `alloc_submap` reserves it: whole pages,
/// between two guard pages where `secure` can protect them.
const SUBMAP_BYTES: usize = core::mem::size_of::<crate::page_map::Submap>()
    .next_multiple_of(FIXED_PAGE)
    + if cfg!(feature = "secure") && crate::GUARD_PAGES {
        2 * FIXED_PAGE
    } else {
        0
    };
/// Bytes of addresses one sub map covers.
const PAGE_MAP_WINDOW: usize = PAGE_MAP_SUB_COUNT * SLICE;

// A region holds at least the first arena's info and the theap.
const _: () = assert!(ARENA_INFO_SLICES + THEAP_SLICES < ARENA_SLICES);

/// Slices at the top of a region of `len` bytes kept for the page map: a sub
/// map for every window the region can touch, wherever its base lies.
const fn map_slices(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let windows = match len.checked_add(PAGE_MAP_WINDOW - 2) {
        Some(n) => n / PAGE_MAP_WINDOW + 1,
        None => usize::MAX / PAGE_MAP_WINDOW,
    };
    windows.saturating_mul(SUBMAP_BYTES).div_ceil(SLICE)
}

/// Slices left for pages in `page_slices` slices below the page map: every
/// whole arena loses its info slices, the rest is taken directly, and the
/// theap takes its slices.
const fn page_slices_usable(page_slices: usize) -> usize {
    let arenas = page_slices / ARENA_SLICES;
    (page_slices - arenas * ARENA_INFO_SLICES).saturating_sub(THEAP_SLICES)
}

/// The region of `pages` slices for pages plus its page map, in bytes; 0 if
/// unrepresentable.
const fn region_of_page_slices(pages: usize) -> usize {
    let mut map = map_slices(pages.saturating_mul(SLICE));
    loop {
        let Some(len) = pages.checked_add(map) else {
            return 0;
        };
        let Some(len) = len.checked_mul(SLICE) else {
            return 0;
        };
        let m = map_slices(len);
        if m <= map {
            return len;
        }
        map = m;
    }
}

/// `os_good_alloc_size` at this backend's page: what a page taken from the
/// region directly costs (`crate::os::os_good_alloc_size`, which reads the
/// page size at run time).
const fn good_alloc_size(size: usize) -> usize {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;
    let align = if size < 512 * KIB {
        FIXED_PAGE
    } else if size < 2 * MIB {
        64 * KIB
    } else if size < 8 * MIB {
        256 * KIB
    } else if size < 32 * MIB {
        MIB
    } else {
        4 * MIB
    };
    match size.checked_add(align - 1) {
        Some(s) => s & !(align - 1),
        None => size,
    }
}

/// The smallest region this backend will accept, for a [`REGION_ALIGN`]-aligned
/// base: the theap, one small page and the page map. 24 KiB on a 32-bit
/// target, 40 KiB on a 64-bit one.
///
/// Exposed so a firmware can settle its budget at COMPILE time rather than on
/// silicon:
///
/// ```ignore
/// const _: () = assert!(REGION_BYTES >= rs_alloc::fixed::MIN_REGION);
/// ```
///
/// A base off the slice grid needs up to `REGION_ALIGN - 1` more;
/// [`init_region`] checks the real base and is therefore exact where this
/// constant is optimistic. [`Region`] is aligned, and the two agree.
pub const MIN_REGION: usize = region_for(1);

/// How many bytes of `[base, base + len)` the core can turn into pages: the
/// whole slices from the first slice boundary at or above `base`, less the
/// page map's slices at the top, the info slices of every arena, and the
/// theap.
///
/// A page spends some of its bytes on its metadata and alignment, so the
/// bytes of blocks are fewer; [`region_for_allocs`] counts those.
///
/// Not monotone in `len` where an arena's info takes more than one slice
/// (64-bit): a region one slice short of a whole arena serves its remainder
/// as pages taken directly, and the slice that completes the arena costs
/// that arena its info slices. On 32-bit, where the info is one slice, that
/// slice adds nothing. [`good_region_size`] and [`region_for`] account for
/// it.
///
/// **This is not the same question as [`region_stats`]'s `free`.** That reports
/// bytes nobody has taken; this reports what the core can make of a region.
///
/// `const fn`, so a seam crate can size its region at compile time:
///
/// ```ignore
/// const _: () = assert!(usable_bytes(0, REGION_BYTES) > 0);
/// ```
#[must_use]
pub const fn usable_bytes(base: usize, len: usize) -> usize {
    let Some(end) = base.checked_add(len) else {
        return 0;
    };
    // The first slice boundary at or above `base`, without overflowing.
    let Some(run_up) = base.checked_add(SLICE - 1) else {
        return 0;
    };
    let first = run_up & !(SLICE - 1);
    if first >= end {
        return 0;
    }
    let slices = (end - first) / SLICE;
    let map = map_slices(len);
    if slices <= map {
        return 0;
    }
    page_slices_usable(slices - map) * SLICE
}

/// The region that gets the most out of `budget` bytes, for a
/// [`REGION_ALIGN`]-aligned base: the smallest region that serves as many
/// [`usable_bytes`] as any region within the budget.
///
/// A budget is a ceiling, and the largest region below it is not always the
/// best one: a whole number of slices strands nothing, and a region one
/// slice short of completing an arena serves as much as the region that
/// completes it, or more on 64-bit ([`usable_bytes`]). The rest of the budget goes back to the
/// firmware.
///
/// `const fn`, so the answer is settled where the region is declared — in
/// [`Region`], which is [`REGION_ALIGN`]-aligned by construction:
///
/// ```ignore
/// use rs_alloc::fixed::{Region, good_region_size};
/// static HEAP: Region<{ good_region_size(200 * 1024) }> = Region::new();
/// ```
///
/// Returns 0 when no region within the budget serves anything
/// (`budget < MIN_REGION`), which [`Region`]'s compile-time check turns into
/// a build error.
#[must_use]
pub const fn good_region_size(budget: usize) -> usize {
    let slices = budget / SLICE;
    let map = map_slices(budget);
    if slices <= map {
        return 0;
    }
    let pages = slices - map;
    // The best page count is the whole budget, or one slice short of the
    // last arena it completes.
    let mut best = page_slices_usable(pages);
    if pages >= ARENA_SLICES {
        let short = (pages / ARENA_SLICES) * ARENA_SLICES - 1;
        let u = page_slices_usable(short);
        if u > best {
            best = u;
        }
    }
    if best == 0 {
        return 0;
    }
    region_for(best * SLICE)
}

/// The smallest region whose [`usable_bytes`] are at least `usable`, for a
/// [`REGION_ALIGN`]-aligned base — [`good_region_size`] read from the other
/// end: a firmware that knows what it needs rather than what it can spare.
///
/// ```ignore
/// use rs_alloc::fixed::{Region, region_for};
/// static HEAP: Region<{ region_for(256 * 1024) }> = Region::new();
/// ```
///
/// A whole number of slices. `usable == 0` is [`MIN_REGION`], because a
/// region that can serve nothing is refused by [`init_region`]. Returns 0 if
/// the arithmetic would overflow.
#[must_use]
pub const fn region_for(usable: usize) -> usize {
    let need = if usable == 0 {
        1
    } else {
        usable.div_ceil(SLICE)
    };
    let Some(need) = need.checked_add(THEAP_SLICES) else {
        return 0;
    };
    // Whole arenas give ARENA_FREE_SLICES each, the remainder is taken
    // directly. When the remainder is below an arena's info, stopping one
    // arena short and taking its free slices directly is smaller.
    let full = need / ARENA_FREE_SLICES;
    let rem = need % ARENA_FREE_SLICES;
    let Some(arenas) = full.checked_mul(ARENA_SLICES) else {
        return 0;
    };
    let pages = if full >= 1 && rem < ARENA_INFO_SLICES {
        arenas - ARENA_INFO_SLICES + rem
    } else {
        match arenas.checked_add(rem) {
            Some(n) => n,
            None => return 0,
        }
    };
    region_of_page_slices(pages)
}

/// What one allocation of a given size costs, and which path serves it —
/// the compile-time answer to "why did that size behave differently?".
///
/// Every field is derived from the core's geometry instead of being a second
/// copy of its routing rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Shape {
    /// Bytes of the page the request is served from: a small page (one
    /// slice), a medium page (eight), or its singleton page — rounded as the
    /// core rounds a page taken from the region directly when it is not
    /// [`from_arena`](Self::from_arena).
    pub page_bytes: usize,
    /// Slices of the singleton page this allocation takes for ITSELF; `0`
    /// when it shares a page (see [`singleton_slices`]).
    pub singleton_slices: usize,
    /// Whether the page comes from an arena, a fresh one being reserved for
    /// it when none has room. `false` for a singleton page that does not fit
    /// a fresh arena beside its info: the core takes it from the region
    /// directly.
    pub from_arena: bool,
    /// Whether the request takes the `pages_free_direct` fast-path route,
    /// i.e. `size <= SMALL_SIZE_MAX`.
    ///
    /// **This boundary moves with the GEOMETRY**: `SMALL_SIZE_MAX` is
    /// 256 bytes on the fixed geometry at either pointer width, where a
    /// host build of upstream's geometry has 1,024 (512 on 32-bit). A sweep
    /// on a workstation steps where the device does only under
    /// `--cfg rs_alloc_v3_fixed`.
    pub direct_route: bool,
}

/// The [`Shape`] of an allocation of `size` bytes.
///
/// ```ignore
/// use rs_alloc::fixed::shape_of;
/// const _: () = assert!(shape_of(64).direct_route);
/// ```
#[must_use]
pub const fn shape_of(size: usize) -> Shape {
    let singleton = singleton_slices(size);
    let from_arena = singleton_from_arena(singleton);
    let block = size.saturating_add(PADDING_SIZE);
    let page_bytes = if singleton == 0 {
        if bin_size(bin(block)) <= SMALL_MAX_OBJ_SIZE {
            SMALL_PAGE_SIZE
        } else {
            MEDIUM_PAGE_SIZE
        }
    } else if singleton == usize::MAX {
        usize::MAX
    } else if from_arena {
        singleton * SLICE
    } else {
        good_alloc_size(singleton * SLICE)
    };
    Shape {
        page_bytes,
        singleton_slices: singleton,
        from_arena,
        direct_route: size <= SMALL_SIZE_MAX,
    }
}

/// The largest allocation that SHARES a page with other allocations
/// (`MI_LARGE_MAX_OBJ_SIZE`, less the `secure` padding): 10 KiB on the
/// fixed geometry.
///
/// At or below it a block is one of many on a small or medium page. **Above
/// it the cost jumps**: the block gets a singleton page of whole slices of
/// its own ([`singleton_slices`]).
pub const LARGEST_SHARED_ALLOC: usize = LARGE_MAX_OBJ_SIZE - PADDING_SIZE;

/// Slices of the singleton page one allocation of `size` bytes takes FOR
/// ITSELF; `0` when it shares a page ([`LARGEST_SHARED_ALLOC`]).
///
/// The page holds its metadata in front (`PAGE_INFO_SIZE`), room for its
/// cache offset (`PAGE_LARGE_CACHE_OFFSET_MAX`) and the block, rounded as
/// `os_good_alloc_size` rounds (`mi_arenas_page_singleton_alloc`); so a block
/// of exactly one slice takes two.
///
/// `usize::MAX` when `size` is unrepresentable: 0 already means "shares",
/// and a firmware `assert!(singleton_slices(size) <= 4)` must fail closed.
#[must_use]
pub const fn singleton_slices(size: usize) -> usize {
    if size <= LARGEST_SHARED_ALLOC {
        return 0;
    }
    let Some(block) = size.checked_add(PADDING_SIZE) else {
        return usize::MAX;
    };
    let block = good_alloc_size(block);
    // The guard page a `secure` build ends it with where pages can be
    // protected (`mi_theap_page_guards`); never on a fixed region.
    let guard = if cfg!(feature = "secure") && crate::GUARD_PAGES {
        FIXED_PAGE
    } else {
        0
    };
    match block.checked_add(PAGE_INFO_SIZE + PAGE_LARGE_CACHE_OFFSET_MAX + guard) {
        Some(page) => slice_count_of_size(page),
        None => usize::MAX,
    }
}

/// Whether a singleton page of `slices` slices gets a fresh arena when no
/// arena has room: the arena the core reserves must hold it and the info
/// (`_mi_arena_reserve`: `SMALL_ARENA_RESERVE > reserve_for(size)`).
const fn singleton_from_arena(slices: usize) -> bool {
    if slices == 0 {
        return true;
    }
    let Some(bytes) = slices.checked_mul(SLICE) else {
        return false;
    };
    match GEOMETRY.reserve_for(bytes, FIXED_PAGE) {
        Some(reserve) => reserve < SMALL_ARENA_RESERVE,
        None => false,
    }
}

/// The offset of the first block of a page of `bsize`-byte blocks with its
/// metadata in front (`mi_page_meta_in_front_block_start`, without
/// `guarded`, which a fixed region does not have).
const fn block_start(bsize: usize) -> usize {
    let align = if (bsize.is_power_of_two() && bsize <= PAGE_MAX_START_BLOCK_ALIGN2)
        || bsize <= SMALL_SIZE_MAX
    {
        bsize
    } else if bsize & (PAGE_OSPAGE_BLOCK_ALIGN2 - 1) == 0 {
        if bsize > SMALL_MAX_OBJ_SIZE {
            PAGE_LARGE_CACHE_OFFSET_UNIT
        } else {
            PAGE_OSPAGE_BLOCK_ALIGN2
        }
    } else {
        1
    };
    PAGE_INFO_SIZE
        .next_multiple_of(align)
        .next_multiple_of(crate::page::MAX_ALIGN_SIZE)
}

/// Blocks a page holds at least for allocations of `size` bytes that share a
/// page: its bytes past the first block's offset and the largest cache
/// offset (`mi_page_block_cache_offset`), in blocks of the size class.
const fn page_capacity(size: usize) -> usize {
    let bsize = bin_size(bin(size + PADDING_SIZE));
    let (page, offset_max) = if bsize <= SMALL_MAX_OBJ_SIZE {
        (SMALL_PAGE_SIZE, PAGE_SMALL_CACHE_OFFSET_MAX)
    } else {
        (MEDIUM_PAGE_SIZE, PAGE_LARGE_CACHE_OFFSET_MAX)
    };
    (page - block_start(bsize) - offset_max) / bsize
}

/// The region of `pages` pages of `p` slices each, a page from an arena
/// (a fresh one reserved when none has room), plus the theap and one small
/// page: slices below the page map, `None` on overflow.
///
/// Arenas are reserved from the bottom as long as the rest of the region
/// can hold one, so a region of `k * ARENA_SLICES + r` slices (`r` below an
/// arena) has `k` arenas and takes `r` slices' worth of pages directly. The
/// band of `k` arenas is the smallest that holds every page; within it, the
/// smallest `r`. The small page is placed first (in the first arena) and
/// last (in an arena's leftover, else directly), and the region holds both
/// orders.
const fn arena_page_slices(pages: usize, p: usize) -> Option<usize> {
    let (a, f) = (ARENA_SLICES, ARENA_FREE_SLICES);
    let f1 = f - THEAP_SLICES;
    // No arena: every page, the theap and the small page taken directly.
    let direct = match pages.checked_mul(p) {
        Some(n) => match n.checked_add(THEAP_SLICES + 1) {
            Some(n) => n,
            None => return None,
        },
        None => return None,
    };
    if direct < a {
        return Some(direct);
    }
    let c = f / p;
    if c == 0 {
        return None;
    }
    // The first band that could hold the pages, then upwards.
    let mut k = 1 + pages.saturating_sub((f1 - 1) / p + (a - 1) / p).div_ceil(c);
    loop {
        let mut r = 0;
        let mut order = 0;
        while order < 2 {
            let small_first = order == 0;
            let c1 = (f1 - small_first as usize) / p;
            let cap = c1 + (k - 1) * c;
            let held = if pages < cap { pages } else { cap };
            let leftover = (f1 - small_first as usize) + (k - 1) * f - held * p;
            let small = (!small_first && leftover == 0) as usize;
            let rv = (pages - held) * p + small;
            if rv > r {
                r = rv;
            }
            order += 1;
        }
        if r < a {
            return match k.checked_mul(a) {
                Some(n) => n.checked_add(r),
                None => None,
            };
        }
        k += 1;
    }
}

/// The smallest region that can hold `count` simultaneously-live allocations
/// of `size` bytes each, for a [`REGION_ALIGN`]-aligned base — the question
/// a firmware actually has, answered including the costs that are easy to
/// forget.
///
/// Those are: a page's metadata and its blocks' alignment ([`Shape`]); the
/// info slices of every arena; the theap; the page map; the slices an arena
/// cannot fit a page into (a medium page of eight slices leaves an arena's
/// other free slices to small pages); a singleton page that does not fit an
/// arena, taken directly at `os_good_alloc_size`; and the small
/// allocations every program makes — a `Vec`'s spine, a formatting buffer —
/// one small page, placed before and after the large ones.
///
/// ```ignore
/// use rs_alloc::fixed::{Region, region_for_allocs};
/// // three live 16 KiB tables, plus room for everything smaller
/// static HEAP: Region<{ region_for_allocs(16 * 1024, 3) }> = Region::new();
/// ```
///
/// A whole number of slices, at least [`MIN_REGION`]. Returns 0 if the
/// arithmetic would overflow.
#[must_use]
pub const fn region_for_allocs(size: usize, count: usize) -> usize {
    let shape = shape_of(size);
    let pages = if shape.singleton_slices == usize::MAX {
        return 0;
    } else if shape.singleton_slices > 0 && !shape.from_arena {
        // Taken directly, after the first arena (made for the theap) when
        // the region holds one; the small page shares that arena.
        let g = shape.page_bytes / SLICE;
        let Some(pages) = g.checked_mul(count) else {
            return 0;
        };
        let Some(direct) = pages.checked_add(THEAP_SLICES + 1) else {
            return 0;
        };
        if direct < ARENA_SLICES {
            direct
        } else {
            match pages.checked_add(ARENA_SLICES) {
                Some(n) => n,
                None => return 0,
            }
        }
    } else {
        let (n, p) = if shape.singleton_slices > 0 {
            (count, shape.singleton_slices)
        } else {
            (
                count.div_ceil(page_capacity(size)),
                shape.page_bytes / SLICE,
            )
        };
        match arena_page_slices(n, p) {
            Some(s) => s,
            None => return 0,
        }
    };
    region_of_page_slices(pages)
}
/// Free extents tracked at once.
///
/// The bound exists because this backend cannot allocate its own bookkeeping.
/// 32 is far more than a chip needs — the layers above make a handful of large
/// reservations, not many small ones — and exceeding it is reported, never
/// papered over.
///
/// This is a real bound, not a hint: a [`prim_free`] that would need a slot the
/// table does not have is refused, and that range is lost to the allocator
/// until a neighbouring free coalesces over it. A free extent is bounded on
/// each side by a live block or the region's end, so the table can never need
/// more slots than there are live blocks plus one.
const MAX_EXTENTS: usize = 32;

/// The region, published once by [`init_region`]. Zero length means "no region
/// yet", which every entry point checks.
static REGION_BASE: AtomicUsize = AtomicUsize::new(0);
static REGION_LEN: AtomicUsize = AtomicUsize::new(0);

/// The free list: `EXT_BASE[i] .. EXT_BASE[i] + EXT_LEN[i]`, kept sorted by
/// base so that coalescing is a look at the two neighbours. Only ever touched
/// with [`LOCK`] held, so plain `Relaxed` access is correct.
static EXT_BASE: [AtomicUsize; MAX_EXTENTS] = [const { AtomicUsize::new(0) }; MAX_EXTENTS];
static EXT_LEN: [AtomicUsize; MAX_EXTENTS] = [const { AtomicUsize::new(0) }; MAX_EXTENTS];
static EXT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Spin lock over the free list. On the single-threaded target this backend is
/// for it never contends; it is here so the statics are sound under the
/// `Sync` the seam requires, not for throughput.
static LOCK: AtomicBool = AtomicBool::new(false);

/// Guards one named lock. Not reentrant — hold at most one at a time, and
/// never call out to something that takes the same one.
struct Guard(&'static AtomicBool);

impl Guard {
    fn acquire(lock: &'static AtomicBool) -> Self {
        while lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Under `rs_alloc_single_threaded` a genuinely contended acquire is not a
            // race, because there is no second thread to race with. It can only
            // be REENTRANCY: an interrupt handler that allocated while the main
            // context was inside the allocator. That wedges forever -- the
            // preempted context can never run to release the lock -- and
            // surfaces as a watchdog reset with a backtrace pointing into
            // `spin_loop`, which names nothing.
            //
            // The LOAD is not redundant. `compare_exchange_weak` may fail
            // SPURIOUSLY, so a failed CAS is not by itself proof of anything;
            // only a lock actually observed held is. Getting this wrong would
            // panic firmwares at random, which is worse than a hang.
            #[cfg(rs_alloc_single_threaded)]
            if lock.load(Ordering::Relaxed) {
                reentered();
            }
            core::hint::spin_loop();
        }
        Self(lock)
    }
}

/// The allocator was re-entered on a target that promised one context.
///
/// Separated and `#[cold]` so the happy path pays nothing: the CAS happens
/// anyway, and only its failure arm adds a load and a call that never
/// returns.
///
/// If the firmware's panic handler itself allocates it will re-enter here and
/// panic again, which aborts. That is a defined ending and a diagnosable one;
/// the alternative is an unbounded spin with no message at all.
#[cfg(rs_alloc_single_threaded)]
#[cold]
#[inline(never)]
fn reentered() -> ! {
    // A literal, not a format: `core::fmt` is not on this crate's `no_std`
    // budget, and this message must survive a build that has no formatter.
    panic!(
        "rs_alloc: the allocator was re-entered. On a target built with \
         --cfg rs_alloc_single_threaded nothing else can hold this lock, so this is \
         almost certainly an interrupt handler that allocated while the main \
         context was inside the allocator. prim::fixed's lock is NOT \
         reentrant: do not allocate in an ISR. Note that rs_alloc_single_threaded \
         means single CONTEXT, and an interrupt handler is a second context on \
         one core."
    )
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Hand the backend the region it will serve from, once.
///
/// Takes `&'static mut [u8]` because that is exactly the claim being made: the
/// range lives forever and nobody else may touch it. On a chip this is the
/// linker-reserved heap symbol; in a test it is a `static mut` array or a
/// leaked box.
///
/// Returns `Err` if a region is already registered, or if this one is too small
/// to hold anything after alignment.
///
/// # Errors
/// - [`FERR_TOO_SMALL`] — below one [`FIXED_PAGE`].
/// - [`FERR_GEOMETRY`] — from its real base it cannot hold the theap, one
///   page and the page map ([`usable_bytes`] is 0), so the allocator above
///   could never serve an allocation. Accepting it would build clean and fail
///   at the first allocation on the board.
/// - [`FERR_MISALIGNED`] — the base costs a slice against what this length
///   would yield from an aligned base, so the caller's model of the size is
///   wrong for this address. Use [`Region`], or size from [`usable_bytes`] on
///   the real base.
/// - [`FERR_REGISTERED`] — a region is already registered.
pub fn init_region(region: &'static mut [u8]) -> Result<(), PrimError> {
    let len = region.len();
    if len < FIXED_PAGE {
        return Err(FERR_TOO_SMALL);
    }
    let base = region.as_mut_ptr().expose_provenance();

    // EXACT, not conservative. `MIN_REGION` assumes a slice-aligned base; the
    // real base is in hand here, so ask the question that actually matters.
    if usable_bytes(base, len) == 0 {
        return Err(FERR_GEOMETRY);
    }
    // The base can cost a slice, and this is the one place that holds both
    // numbers: `usable_bytes` on the real base is exact, and on base 0 it is
    // what this length promises from an aligned container. When the real
    // base yields less, the caller believed a size that this address cannot
    // deliver, and serving the smaller heap ends in `handle_alloc_error`
    // short of the promised size.
    if usable_bytes(base, len) < usable_bytes(0, len) {
        return Err(FERR_MISALIGNED);
    }

    let _g = Guard::acquire(&LOCK);
    if REGION_LEN.load(Ordering::Relaxed) != 0 {
        return Err(FERR_REGISTERED);
    }
    install_region(base, len);
    Ok(())
}

/// The install half of [`init_region`], with no geometry check.
///
/// Split out for the unit tests, which exercise this backend as a plain extent
/// allocator -- first fit, coalescing, two-ended placement -- on regions of
/// their own shape. That is a legitimate thing to test and NOT a legitimate
/// thing to ship: an allocator handed a region that cannot hold a page is
/// dead on arrival, which is exactly what [`init_region`] refuses. Private,
/// so the refusal has no public bypass.
fn install_region(base: usize, len: usize) {
    // Whole pages: every request is, and a partial page at either end could
    // serve none. The callers have established that a page fits.
    let origin = align_up(base, FIXED_PAGE);
    let end = (base + len) & !(FIXED_PAGE - 1);
    let len = end.saturating_sub(origin);
    REGION_BASE.store(origin, Ordering::Relaxed);
    REGION_LEN.store(len, Ordering::Relaxed);
    EXT_BASE[0].store(origin, Ordering::Relaxed);
    EXT_LEN[0].store(len, Ordering::Relaxed);
    EXT_COUNT.store(1, Ordering::Relaxed);
}

/// A firmware's heap region: `N` bytes of static storage, aligned to a slice
/// ([`REGION_ALIGN`]) by construction, a whole number of slices, handed to
/// the allocator once.
///
/// ```ignore
/// use rs_alloc::fixed::{Region, good_region_size};
///
/// static HEAP: Region<{ good_region_size(200 * 1024) }> = Region::new();
///
/// fn main() {
///     let usable = HEAP.give().expect("the region is accepted, and given once");
///     assert_eq!(usable, HEAP.usable());
/// }
/// ```
///
/// This exists because the caller's own `static [u8; N]` has alignment 1,
/// every sizing rule in this module assumes a slice-aligned base, and from
/// any other base the run-up to the first slice boundary is lost — against
/// an exact size, the region's last slice, which [`init_region`] refuses
/// with [`FERR_MISALIGNED`].
///
/// `const fn new()`, so it is a `static` and the bytes sit in the image's
/// `.bss` rather than on anybody's stack; `N` is checked at compile time to
/// be at least [`MIN_REGION`] and a multiple of [`ARENA_SLICE_SIZE`], so
/// `Region<{ good_region_size(x) }>` for a budget below the floor is a build
/// error rather than a board run.
///
/// Its alignment is a slice, 8 KiB, which the linker may pay as a gap in
/// front of it. The page map requires it: see [`REGION_ALIGN`]. (A hosted
/// build aligns it to that build's slice.)
// `GEOMETRY.slice_shift` as a `cfg` (`geometry.rs`), as `repr(align)`
// takes only a literal; the assertion below holds them together.
#[cfg_attr(
    any(
        rs_alloc_v3_fixed,
        all(not(miri), not(windows), not(unix), not(target_arch = "wasm32"))
    ),
    repr(C, align(8192))
)]
#[cfg_attr(
    all(
        not(any(
            rs_alloc_v3_fixed,
            all(not(miri), not(windows), not(unix), not(target_arch = "wasm32"))
        )),
        any(target_pointer_width = "64", target_arch = "wasm32")
    ),
    repr(C, align(65536))
)]
#[cfg_attr(
    all(
        not(any(
            rs_alloc_v3_fixed,
            all(not(miri), not(windows), not(unix), not(target_arch = "wasm32"))
        )),
        target_pointer_width = "32",
        not(target_arch = "wasm32")
    ),
    repr(C, align(32768))
)]
pub struct Region<const N: usize> {
    bytes: core::cell::UnsafeCell<[u8; N]>,
}

/// Whether any [`Region`] has been given. ONE flag for every instance rather
/// than a field in each: a field — even one byte — beside the array pads the
/// type to its alignment. One region can ever be registered per program, so
/// one flag is exact, and it is swapped BEFORE the `&mut` is formed so a
/// second `give` on the same instance never aliases the first.
static REGION_GIVEN: AtomicBool = AtomicBool::new(false);

// The literal in `repr(align)` cannot name a constant, so pin it to the
// alignment a region's base needs; and a whole-slice size must not be padded.
const _: () = assert!(
    core::mem::align_of::<Region<MIN_REGION>>() == REGION_ALIGN,
    "Region's alignment must equal REGION_ALIGN"
);
const _: () = assert!(
    core::mem::size_of::<Region<MIN_REGION>>() == MIN_REGION,
    "Region must carry no padding"
);

// SAFETY: the bytes are handed out exactly once. `give` swaps the
// module-wide `REGION_GIVEN` first and every later call, on any instance, is
// refused without touching `bytes`; nothing else in this module reads or
// writes `bytes`, so the one `&'static mut` that `give` produces is never
// aliased.
unsafe impl<const N: usize> Sync for Region<N> {}

impl<const N: usize> Region<N> {
    /// Bytes the core can turn into pages from this region
    /// ([`usable_bytes`]); spelled out so a firmware's `const` assertions
    /// read as what they mean.
    pub const USABLE: usize = usable_bytes(0, N);

    /// Reserve `N` bytes. A build error when `N` is not a whole number of
    /// slices, or is below [`MIN_REGION`].
    #[must_use]
    pub const fn new() -> Self {
        const {
            assert!(
                N >= MIN_REGION,
                "Region<N>: N cannot hold the theap, a page and the page map (MIN_REGION)"
            );
            assert!(
                N.is_multiple_of(SLICE),
                "Region<N>: N must be a whole number of slices - size it with \
                 good_region_size(budget), region_for(usable) or region_for_allocs"
            );
        }
        Region {
            bytes: core::cell::UnsafeCell::new([0; N]),
        }
    }

    /// Hand the region to the allocator. Call once, before the first
    /// allocation. Returns the bytes the core can turn into pages, which for
    /// this type is [`Region::USABLE`].
    ///
    /// # Errors
    /// [`FERR_REGISTERED`] on a second call, on any `Region`, or when a
    /// region was registered through [`init_region`] directly;
    /// [`init_region`]'s other codes as documented there
    /// ([`FERR_MISALIGNED`] cannot occur — that is what this type is for).
    pub fn give(&'static self) -> Result<usize, PrimError> {
        if REGION_GIVEN.swap(true, Ordering::AcqRel) {
            return Err(FERR_REGISTERED);
        }
        // SAFETY: the swap above succeeded, so this is the first `give` on
        // any `Region` in the program; `self` is `'static`, so the bytes live
        // for the program; and no other code touches `bytes`, so this is the
        // only reference to them there will ever be.
        let bytes: &'static mut [u8] = unsafe { &mut *self.bytes.get() };
        let base = bytes.as_ptr().expose_provenance();
        init_region(bytes)?;
        Ok(usable_bytes(base, N))
    }

    /// Bytes the core can turn into pages from this region at its real base.
    /// Equal to [`Region::USABLE`], because the base is aligned; exposed so a
    /// firmware can log what it measured rather than what it assumed.
    #[must_use]
    pub fn usable(&self) -> usize {
        usable_bytes(self.bytes.get().expose_provenance(), N)
    }

    /// The region's size in bytes.
    #[must_use]
    pub const fn len(&self) -> usize {
        N
    }

    /// Whether the region is empty; never, since `N >= MIN_REGION`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        N == 0
    }
}

impl<const N: usize> Default for Region<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether `addr` lies inside the registered region: memory we own, not
/// memory currently allocated. `false` before a region is registered.
#[must_use]
pub fn region_contains(addr: usize) -> bool {
    let base = REGION_BASE.load(Ordering::Relaxed);
    let len = REGION_LEN.load(Ordering::Relaxed);
    len != 0 && addr >= base && addr - base < len
}

/// The region's occupancy: `(used, free, total)` bytes.
///
/// A fixed-region allocator that cannot report how much of its region is out
/// is unmeasurable on exactly the deployment it exists for (compare
/// `esp_alloc::HEAP`'s `used()`/`free()`). `used` is derived (`total - free`)
/// rather than counted, so it cannot drift from the free list. Arenas count
/// as used whole: the backend does not see which of their slices are free.
///
/// A snapshot: another thread could change it, though on the single-threaded
/// targets this backend serves there is no other thread.
#[must_use]
pub fn region_stats() -> (usize, usize, usize) {
    let _g = Guard::acquire(&LOCK);
    let total = REGION_LEN.load(Ordering::Relaxed);
    let free: usize = (0..EXT_COUNT.load(Ordering::Relaxed))
        .map(|i| EXT_LEN[i].load(Ordering::Relaxed))
        .sum();
    (total - free, free, total)
}

/// What the region can still SERVE, which is not what is merely free:
/// `(arenas still placeable, largest page in bytes placeable outside one)`.
///
/// [`region_stats`] answers "how many bytes are unclaimed", which **hides the
/// constraint that actually fails an allocation**: the core places arenas
/// and pages on slice boundaries, and a page as one run of slices. The first
/// value counts the arenas of `SMALL_ARENA_RESERVE` the free extents can
/// still hold; the second is the longest slice-aligned run, the largest page
/// the core can take from the region directly.
///
/// The free slices inside the arenas already reserved are not the backend's
/// to see, so a request may still succeed above these figures: treat them as
/// the floor of what will work, not the ceiling.
///
/// A snapshot, as [`region_stats`] is.
#[must_use]
pub fn region_capacity() -> (usize, usize) {
    let _g = Guard::acquire(&LOCK);
    let mut arenas = 0usize;
    let mut largest = 0usize;
    for i in 0..EXT_COUNT.load(Ordering::Relaxed) {
        let base = EXT_BASE[i].load(Ordering::Relaxed);
        let end = base + EXT_LEN[i].load(Ordering::Relaxed);
        let first = align_up(base, SLICE);
        if first >= end {
            continue;
        }
        let run = (end - first) & !(SLICE - 1);
        arenas += run / SMALL_ARENA_RESERVE;
        largest = largest.max(run);
    }
    (arenas, largest)
}

/// Remove the extent at `idx`, shifting the tail down to keep the list sorted.
fn remove_at(idx: usize) {
    let n = EXT_COUNT.load(Ordering::Relaxed);
    for i in idx..n - 1 {
        EXT_BASE[i].store(EXT_BASE[i + 1].load(Ordering::Relaxed), Ordering::Relaxed);
        EXT_LEN[i].store(EXT_LEN[i + 1].load(Ordering::Relaxed), Ordering::Relaxed);
    }
    EXT_COUNT.store(n - 1, Ordering::Relaxed);
}

/// Insert `(base, len)` at `idx`, shifting the tail up. Caller has checked
/// there is room.
fn insert_at(idx: usize, base: usize, len: usize) {
    let n = EXT_COUNT.load(Ordering::Relaxed);
    let mut i = n;
    while i > idx {
        EXT_BASE[i].store(EXT_BASE[i - 1].load(Ordering::Relaxed), Ordering::Relaxed);
        EXT_LEN[i].store(EXT_LEN[i - 1].load(Ordering::Relaxed), Ordering::Relaxed);
        i -= 1;
    }
    EXT_BASE[idx].store(base, Ordering::Relaxed);
    EXT_LEN[idx].store(len, Ordering::Relaxed);
    EXT_COUNT.store(n + 1, Ordering::Relaxed);
}

// The core's slices are whole pages of this backend: every request it
// makes is a whole number of pages.
const _: () = assert!(
    SLICE >= FIXED_PAGE && SLICE.is_multiple_of(FIXED_PAGE),
    "ARENA_SLICE_SIZE must be a whole number of FIXED_PAGEs"
);

pub(super) fn prim_mem_init() -> MemConfig {
    MemConfig {
        page_size: FIXED_PAGE,
        alloc_granularity: FIXED_PAGE,
        os_large_page_size: 0,
        os_has_overcommit: false,
        // A sub-range can be returned independently: `free` takes any extent.
        has_partial_free: true,
    }
}

/// Where inside `[base, base + len)` a `size`-byte `align`-aligned block goes:
/// the HIGHEST such address when `from_top`, the lowest otherwise. `None` when
/// it does not fit. `align` is a power of two (it comes from a `Layout` or from
/// [`FIXED_PAGE`]), so the top-down case is a mask. Alignment is absolute, as
/// an OS's is: the page map indexes slices by address, and an aligned
/// allocation is placed by address.
fn place(base: usize, len: usize, size: usize, align: usize, from_top: bool) -> Option<usize> {
    if size > len {
        return None;
    }
    let at = if from_top {
        (base + len - size) & !(align - 1)
    } else {
        align_up(base, align)
    };
    // Top-down can mask below `base`; bottom-up can align past the end. Compare
    // on the sum, not a subtraction that would wrap.
    if at < base || at.saturating_add(size) > base + len {
        return None;
    }
    Some(at)
}

/// Two-ended first-fit over the free list, honouring `try_alignment`.
///
/// **Coarsely-aligned requests take the bottom; merely page-aligned ones take
/// the top.** The core's arenas and pages are slice-aligned
/// ([`ARENA_SLICE_SIZE`]); its page-map sub maps are page-aligned. A sub map
/// placed at the bottom would push every arena a slice up and could cost the
/// last arena that fits; at the top it costs the slice it sits in. Requests
/// that do NOT care about coarse alignment are the ones that can move, so
/// they are the ones that move.
///
/// Alignment slack around the chosen placement is not lost: head and tail stay
/// on the list as their own extents.
///
/// # Errors
/// [`FERR`] when no region is registered, when no extent can hold
/// `size` at `try_alignment` — which is what the core's first, `arena_reserve`
/// sized arena request does on a region smaller than it — or when splitting
/// would need more than [`MAX_EXTENTS`] entries.
pub(super) fn prim_alloc(
    size: usize,
    try_alignment: usize,
    _commit: bool,
    _allow_large: bool,
) -> Result<Alloc, PrimError> {
    if size == 0 {
        return Err(FERR);
    }
    let align = try_alignment.max(FIXED_PAGE);
    let size = align_up(size, FIXED_PAGE);

    let _g = Guard::acquire(&LOCK);
    if REGION_LEN.load(Ordering::Relaxed) == 0 {
        return Err(FERR);
    }

    // Page-aligned requests search from the HIGHEST extent down and settle at
    // its top; coarsely-aligned ones search from the lowest up.
    let from_top = align == FIXED_PAGE;
    let n = EXT_COUNT.load(Ordering::Relaxed);
    for k in 0..n {
        let i = if from_top { n - 1 - k } else { k };
        let base = EXT_BASE[i].load(Ordering::Relaxed);
        let len = EXT_LEN[i].load(Ordering::Relaxed);
        let Some(aligned) = place(base, len, size, align, from_top) else {
            continue;
        };
        let head = aligned - base;
        let tail = (base + len) - (aligned + size);

        // Splitting an extent into head + tail costs one extra entry; growing
        // the list by one must stay inside the bound, or nothing moves.
        if head > 0 && tail > 0 && n + 1 > MAX_EXTENTS {
            return Err(FERR);
        }

        remove_at(i);
        let mut at = i;
        if head > 0 {
            insert_at(at, base, head);
            at += 1;
        }
        if tail > 0 {
            insert_at(at, aligned + size, tail);
        }
        return Ok(Alloc {
            ptr: core::ptr::with_exposed_provenance_mut(aligned),
            is_large: false,
            // Conservative: a recycled extent holds whatever its last tenant
            // left. See the module doc.
            is_zero: false,
        });
    }
    Err(FERR)
}

/// Return an extent to the free list, coalescing with either neighbour.
///
/// # Errors
/// [`FERR`] if the range is not inside the registered region, or if the list is
/// full and the range touches neither neighbour. The latter is the
/// [`MAX_EXTENTS`] bound biting; it refuses rather than dropping the range.
pub(super) fn prim_free(res: Reservation) -> Result<(), PrimError> {
    let (ptr, size) = res.into_raw_parts();
    let base = ptr.expose_provenance();
    let size = align_up(size, FIXED_PAGE);

    let _g = Guard::acquire(&LOCK);
    let rbase = REGION_BASE.load(Ordering::Relaxed);
    let rlen = REGION_LEN.load(Ordering::Relaxed);
    if rlen == 0 || base < rbase || base + size > rbase + rlen {
        return Err(FERR);
    }

    let n = EXT_COUNT.load(Ordering::Relaxed);
    // Sorted insertion point: the first extent starting above `base`.
    let idx = EXT_BASE[..n]
        .iter()
        .position(|e| e.load(Ordering::Relaxed) > base)
        .unwrap_or(n);

    let prev_touches = idx > 0 && {
        let pb = EXT_BASE[idx - 1].load(Ordering::Relaxed);
        pb + EXT_LEN[idx - 1].load(Ordering::Relaxed) == base
    };
    let next_touches = idx < n && EXT_BASE[idx].load(Ordering::Relaxed) == base + size;

    match (prev_touches, next_touches) {
        // Bridges two extents: absorb both into the earlier one.
        (true, true) => {
            let grown = EXT_LEN[idx - 1].load(Ordering::Relaxed)
                + size
                + EXT_LEN[idx].load(Ordering::Relaxed);
            EXT_LEN[idx - 1].store(grown, Ordering::Relaxed);
            remove_at(idx);
        }
        (true, false) => {
            let grown = EXT_LEN[idx - 1].load(Ordering::Relaxed) + size;
            EXT_LEN[idx - 1].store(grown, Ordering::Relaxed);
        }
        (false, true) => {
            EXT_BASE[idx].store(base, Ordering::Relaxed);
            let grown = EXT_LEN[idx].load(Ordering::Relaxed) + size;
            EXT_LEN[idx].store(grown, Ordering::Relaxed);
        }
        (false, false) => {
            if n >= MAX_EXTENTS {
                return Err(FERR);
            }
            insert_at(idx, base, size);
        }
    }
    Ok(())
}

/// Always backed; reports NOT-known-zero, because [`prim_decommit`] preserves
/// contents here.
#[allow(
    clippy::unnecessary_wraps,
    reason = "the prim backends share one signature; a no-op backend still returns the contract's Result"
)]
pub(super) fn prim_commit(_span: &Span<'_>) -> Result<bool, PrimError> {
    Ok(false)
}

/// No-op. `false` = no re-commit needed, contents preserved.
#[allow(
    clippy::unnecessary_wraps,
    reason = "the prim backends share one signature; a no-op backend still returns the contract's Result"
)]
pub(super) fn prim_decommit(_range: &Range<'_>) -> Result<bool, PrimError> {
    Ok(false)
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "the prim backends share one signature; a no-op backend still returns the contract's Result"
)]
pub(super) fn prim_reset(_range: &Range<'_>) -> Result<(), PrimError> {
    Ok(())
}

/// No MMU. Fail loudly rather than pretend — same reasoning as the wasm arm.
pub(super) fn prim_protect(_range: &Range<'_>, _on: bool) -> Result<(), PrimError> {
    Err(FERR)
}

pub(super) fn range_is_reserved(ptr: *const u8, size: usize) -> bool {
    let start = ptr as usize;
    let Some(last) = start.checked_add(size.saturating_sub(1)) else {
        return false;
    };
    region_contains(start) && region_contains(last)
}

pub(super) fn prim_numa_node_count() -> usize {
    1
}

/// One thread, so one id. Must be non-zero: zero is the allocator's "page is
/// abandoned" sentinel.
#[inline]
pub(super) fn prim_thread_id() -> usize {
    1
}

/// No clock. A monotonic counter preserves purge ORDERING, which is all the
/// purge policy reads; duration does not survive.
///
/// **Two 32-bit words, not one `AtomicU64`.** The seam's return type is `u64`,
/// but this backend's whole reason to exist is a target without 64-bit
/// atomics, where an `AtomicU64` cannot be used. Widening two `AtomicU32`s under their own lock keeps the full
/// range without one, and a 32-bit counter alone would wrap and invert purge
/// ordering, which is exactly the property this function exists to provide.
///
/// The lock is separate from [`LOCK`] on purpose: [`Guard`] is not reentrant,
/// and a shared lock would deadlock the moment an allocation path wanted a
/// timestamp.
static CLOCK_LOCK: AtomicBool = AtomicBool::new(false);
static TICK_LO: AtomicU32 = AtomicU32::new(0);
static TICK_HI: AtomicU32 = AtomicU32::new(0);

pub(super) fn prim_clock_now() -> u64 {
    let _g = Guard::acquire(&CLOCK_LOCK);
    let (lo, carry) = TICK_LO.load(Ordering::Relaxed).overflowing_add(1);
    TICK_LO.store(lo, Ordering::Relaxed);
    let hi = if carry {
        let h = TICK_HI.load(Ordering::Relaxed).wrapping_add(1);
        TICK_HI.store(h, Ordering::Relaxed);
        h
    } else {
        TICK_HI.load(Ordering::Relaxed)
    };
    (u64::from(hi) << 32) | u64::from(lo)
}

/// TLS for a single-threaded world: a fixed static table. Destructors are
/// accepted and never run — there is no thread exit.
const MAX_TLS: usize = 8;
static TLS_VALUES: [AtomicUsize; MAX_TLS] = [const { AtomicUsize::new(0) }; MAX_TLS];
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);

pub(super) struct TlsSlotImpl(usize);

pub(super) fn tls_new(_dtor: Option<TlsDtor>) -> Option<TlsSlotImpl> {
    let idx = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
    if idx < MAX_TLS {
        Some(TlsSlotImpl(idx))
    } else {
        None
    }
}

pub(super) fn tls_get(slot: &TlsSlotImpl) -> *mut c_void {
    core::ptr::with_exposed_provenance_mut(TLS_VALUES[slot.0].load(Ordering::Relaxed))
}

pub(super) fn tls_set(slot: &TlsSlotImpl, value: *mut c_void) {
    TLS_VALUES[slot.0].store(value.expose_provenance(), Ordering::Relaxed);
}

pub(super) fn tls_raw(slot: &TlsSlotImpl) -> usize {
    slot.0
}

pub(super) fn tls_from_raw(raw: usize) -> TlsSlotImpl {
    TlsSlotImpl(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::FIXED_GEOMETRY;

    /// A hosted `secure` build guards sub maps and singleton pages with
    /// pages a fixed region cannot protect, so its sizes are larger.
    const GUARDS: bool = cfg!(feature = "secure") && crate::GUARD_PAGES;

    /// [`prim_free`] of the raw parts of a block [`prim_alloc`] served.
    ///
    /// # Safety
    /// `p` and `n` are one unfreed block of [`prim_alloc`]'s.
    unsafe fn free_raw(p: *mut u8, n: usize) -> Result<(), PrimError> {
        // SAFETY: per contract.
        prim_free(unsafe { Reservation::from_raw_parts(p, n) }.ok_or(FERR)?)
    }

    /// The whole free list, as `(base_offset, len)` against the region base.
    fn extents() -> Vec<(usize, usize)> {
        let _g = Guard::acquire(&LOCK);
        let rbase = REGION_BASE.load(Ordering::Relaxed);
        (0..EXT_COUNT.load(Ordering::Relaxed))
            .map(|i| {
                (
                    EXT_BASE[i].load(Ordering::Relaxed) - rbase,
                    EXT_LEN[i].load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    fn free_total() -> usize {
        extents().iter().map(|e| e.1).sum()
    }

    /// The fixed geometry's slice and arena, whatever this build's geometry:
    /// the extent allocator is tested on the requests a fixed region gets.
    const TSLICE: usize = REGION_ALIGN;
    const TARENA: usize = 16 * TSLICE;
    /// Two arenas and ONE page, so that a page placed at the wrong end
    /// costs the second arena.
    const N: usize = 2 * TARENA + FIXED_PAGE;
    static mut BACKING: [u8; N + 2 * TSLICE] = [0; N + 2 * TSLICE];

    /// A static region of two arenas plus one page, served and recycled.
    ///
    /// One `#[test]` rather than several, because the free list is process-wide
    /// state that `init_region` deliberately refuses to re-initialise — so the
    /// ordering has to be explicit rather than left to the harness.
    /// `static mut` rather than a leak so the test needs no allocator of its
    /// own — the one under test is the allocator.
    ///
    /// The odd page is what makes the two-ended placement test's half two
    /// able to fail: in a region of whole arenas a page off either end costs
    /// an arena, so the assertion would pass under the bug it exists to
    /// catch. The base is carved at run time on a slice boundary, as
    /// [`Region`] places it.
    #[test]
    fn serves_and_recycles_a_static_region() {
        let bp = (&raw mut BACKING).cast::<u8>();
        let skip = align_up(bp.expose_provenance(), TSLICE) - bp.expose_provenance();
        // SAFETY: `skip < TSLICE`, so `skip + N` is inside BACKING.
        let rp = unsafe { bp.add(skip) };
        assert_eq!(
            rp.expose_provenance() % REGION_ALIGN,
            0,
            "on the slice grid"
        );

        // The negative case FIRST: refused without consuming the one
        // registration this backend accepts.
        let tiny: &'static mut [u8] = &mut [];
        assert_eq!(
            init_region(tiny),
            Err(FERR_TOO_SMALL),
            "a region below one page is refused, and says which"
        );
        // Installed directly: `init_region` sizes against this build's
        // geometry, and this region is shaped for the fixed one.
        {
            let _g = Guard::acquire(&LOCK);
            assert_eq!(REGION_LEN.load(Ordering::Relaxed), 0, "first registration");
            install_region(rp.expose_provenance(), N);
        }
        assert_eq!(free_total(), N, "the whole region starts free");
        assert_eq!(extents().len(), 1, "as one extent");
        assert!(region_contains(rp.expose_provenance()));
        assert!(region_contains(rp.expose_provenance() + N - 1));
        assert!(!region_contains(rp.expose_provenance() + N));

        // Serve three page-aligned blocks.
        let (a, b, c) = (
            prim_alloc(16 * 1024, FIXED_PAGE, true, false).expect("a"),
            prim_alloc(32 * 1024, FIXED_PAGE, true, false).expect("b"),
            prim_alloc(16 * 1024, FIXED_PAGE, true, false).expect("c"),
        );
        assert_eq!(free_total(), N - 64 * 1024, "three blocks are out");
        assert!(!a.is_zero, "recycled memory is never claimed zero");
        assert_eq!(region_stats(), (64 * 1024, N - 64 * 1024, N));

        // Blocks are distinct, in the region, and do not overlap.
        let base = REGION_BASE.load(Ordering::Relaxed);
        for (p, len) in [(a.ptr, 16 * 1024), (b.ptr, 32 * 1024), (c.ptr, 16 * 1024)] {
            let off = p.expose_provenance() - base;
            assert!(off + len <= N, "block lies inside the region");
        }
        assert_ne!(a.ptr, b.ptr);
        assert_ne!(b.ptr, c.ptr);

        // Write a pattern through each and read it back: the region is real
        // memory, not just bookkeeping.
        for (p, len, tag) in [(a.ptr, 16 * 1024, 0xA5u8), (b.ptr, 32 * 1024, 0x5Au8)] {
            // SAFETY: `p` is a live block of `len` bytes from `alloc` above.
            unsafe {
                core::ptr::write_bytes(p, tag, len);
                assert_eq!(*p, tag);
                assert_eq!(*p.add(len - 1), tag);
            }
        }

        // Free the middle block: it becomes its own extent, no coalescing.
        let holes = extents().len();
        // SAFETY: `b` came from `alloc` and is unfreed.
        unsafe { free_raw(b.ptr, 32 * 1024).expect("free b") };
        assert_eq!(free_total(), N - 32 * 1024);
        assert_eq!(extents().len(), holes + 1, "an isolated hole");

        // Free its neighbours: everything coalesces back to one extent.
        // SAFETY: both came from `alloc` and are unfreed.
        unsafe {
            free_raw(a.ptr, 16 * 1024).expect("free a");
            free_raw(c.ptr, 16 * 1024).expect("free c");
        }
        assert_eq!(free_total(), N, "the whole region is back");
        assert_eq!(extents().len(), 1, "coalesced into one extent");

        // ---- alignment is absolute ----
        //
        // Here, and not in a test of its own, because the free list is
        // process-wide and the harness orders tests arbitrarily.
        let s = prim_alloc(FIXED_PAGE, TSLICE, true, false).expect("a slice-aligned page");
        assert_eq!(
            s.ptr.expose_provenance(),
            base,
            "the base is a slice boundary"
        );
        // SAFETY: `s` is live and unfreed.
        unsafe { free_raw(s.ptr, FIXED_PAGE).expect("free") };
        let s2 = prim_alloc(FIXED_PAGE, 2 * TSLICE, true, false).expect("a 16 KiB-aligned page");
        assert_eq!(
            s2.ptr.expose_provenance() % (2 * TSLICE),
            0,
            "aligned by address, wherever the region's base is"
        );
        // SAFETY: `s2` is live and unfreed.
        unsafe { free_raw(s2.ptr, FIXED_PAGE).expect("free") };
        assert_eq!(free_total(), N);

        // ---- the two-ended placement, both halves ----
        //
        // HALF ONE, the mechanism: a merely page-aligned request (a page-map
        // sub map) goes to the TOP, leaving the low end contiguous.
        let top = prim_alloc(FIXED_PAGE, FIXED_PAGE, true, false).expect("top");
        assert_eq!(
            top.ptr.expose_provenance() - base,
            N - FIXED_PAGE,
            "a page-aligned request is placed at the top of the region"
        );
        assert_eq!(
            extents(),
            vec![(0, N - FIXED_PAGE)],
            "and leaves the low end as ONE contiguous extent"
        );
        // SAFETY: `top` is live and unfreed.
        unsafe { free_raw(top.ptr, FIXED_PAGE).expect("free top") };
        assert_eq!(free_total(), N);

        // HALF TWO, the consequence: taking that page must not cost an
        // arena. Counted both ways rather than asserted, so the test states
        // the property itself.
        let clean = greedy_arenas();
        assert_eq!(clean, 2, "two arenas fit the region");
        assert_eq!(free_total(), N, "counting arenas leaves the region whole");
        let map = prim_alloc(FIXED_PAGE, FIXED_PAGE, true, false).expect("map");
        assert_eq!(
            greedy_arenas(),
            clean,
            "a page-sized block must not cost an arena"
        );
        // SAFETY: `map` is live and unfreed.
        unsafe { free_raw(map.ptr, FIXED_PAGE).expect("free map") };
        assert_eq!(free_total(), N, "and the region ends whole");

        // ---- what the region can still serve ----
        if FIXED_GEOMETRY {
            assert_eq!(region_capacity(), (2, 2 * TARENA));
            let one = prim_alloc(TARENA, TSLICE, true, false).expect("an arena");
            assert_eq!(region_capacity(), (1, TARENA));
            // SAFETY: `one` is live and unfreed.
            unsafe { free_raw(one.ptr, TARENA).expect("free") };
        }
        assert_eq!(free_total(), N, "and the region ends whole");
    }

    /// Serve slice-aligned arenas until the region refuses, then hand them
    /// all back. Returns how many it managed — the region's arena *reach*,
    /// which the two-ended placement protects.
    fn greedy_arenas() -> usize {
        let mut held = Vec::new();
        while let Ok(a) = prim_alloc(TARENA, TSLICE, true, false) {
            held.push(a.ptr);
        }
        let n = held.len();
        for p in held {
            // SAFETY: each `p` came from the `alloc` above and is unfreed.
            unsafe { free_raw(p, TARENA).expect("free a counted arena") };
        }
        n
    }

    /// The sizing numbers on the fixed geometry, against the core's own.
    #[test]
    #[cfg_attr(
        not(rs_alloc_v3_fixed),
        ignore = "the fixed geometry: --cfg rs_alloc_v3_fixed"
    )]
    fn the_sizing_constants_are_the_cores() {
        let wide = core::mem::size_of::<usize>() == 8;
        assert_eq!(SLICE, 8192);
        assert_eq!(REGION_ALIGN, SLICE);
        assert_eq!(SMALL_ARENA_RESERVE, 128 * 1024);
        assert_eq!(ARENA_SLICES, 16);
        assert_eq!(ARENA_INFO_SLICES, if wide { 2 } else { 1 });
        assert_eq!(THEAP_SLICES, if wide { 2 } else { 1 });
        if !GUARDS {
            assert_eq!(map_slices(1), 1, "a byte touches one window");
            assert_eq!(
                map_slices(SLICE),
                if wide { 2 } else { 1 },
                "a slice may touch two"
            );
            assert_eq!(MIN_REGION, if wide { 40 } else { 24 } * 1024);
        }
        assert_eq!(LARGEST_SHARED_ALLOC + PADDING_SIZE, 10 * 1024);
        // The page size `os_good_alloc_size` reads is this backend's.
        assert_eq!(crate::os::os_page_size(), FIXED_PAGE);
        let mut size = 1;
        while size < 64 << 20 {
            assert_eq!(good_alloc_size(size), crate::os::os_good_alloc_size(size));
            size = size * 3 / 2 + 4093;
        }
        // A fresh arena holds a singleton page while it and the info fit.
        assert!(singleton_from_arena(ARENA_FREE_SLICES - 1));
        assert!(!singleton_from_arena(ARENA_FREE_SLICES + 1));
    }

    /// `region_for` is the smallest region serving what is asked, and
    /// `good_region_size` the smallest region serving the most a budget can;
    /// both against `usable_bytes`, by brute force over every whole-slice
    /// region up to 600 slices.
    #[test]
    #[cfg_attr(
        not(rs_alloc_v3_fixed),
        ignore = "the fixed geometry: --cfg rs_alloc_v3_fixed"
    )]
    fn region_for_and_good_region_size_match_usable_bytes() {
        const MAX: usize = 600;
        let usable: Vec<usize> = (0..=MAX).map(|s| usable_bytes(0, s * SLICE)).collect();
        for need in 1..usable[MAX] / SLICE {
            let u = need * SLICE;
            let r = region_for(u);
            assert_eq!(r % SLICE, 0, "whole slices");
            assert!(
                usable_bytes(0, r) >= u,
                "region_for({u}) = {r} serves too little"
            );
            let first = usable.iter().position(|&x| x >= u).expect("in range");
            assert_eq!(r, first * SLICE, "region_for({u}) is not the smallest");
            // A byte more than a slice boundary rounds up.
            assert_eq!(region_for(u - SLICE + 1), r);
        }
        assert_eq!(region_for(0), MIN_REGION);
        assert_eq!(region_for(1), MIN_REGION);
        assert_eq!(usable_bytes(0, MIN_REGION), SLICE);
        assert_eq!(usable_bytes(0, MIN_REGION - SLICE), 0);

        for budget_slices in 0..MAX {
            let budget = budget_slices * SLICE + SLICE / 2;
            let best = usable[..=budget_slices].iter().copied().max().unwrap_or(0);
            let g = good_region_size(budget);
            if best == 0 {
                assert_eq!(g, 0, "nothing within {budget} serves");
                continue;
            }
            assert!(
                g <= budget,
                "good_region_size({budget}) = {g} is over budget"
            );
            assert_eq!(
                usable_bytes(0, g),
                best,
                "good_region_size({budget}) is not the best"
            );
            assert_eq!(g, region_for(best), "and is the smallest such region");
        }
        // The arena step, spelled out: one slice short of an arena serves
        // as much as the arena, more where its info is several slices.
        let one_short = (ARENA_SLICES + map_slices(SLICE) - 1) * SLICE;
        let (short, whole) = (
            usable_bytes(0, one_short),
            usable_bytes(0, one_short + SLICE),
        );
        assert_eq!(short, whole + (ARENA_INFO_SLICES - 1) * SLICE);
    }

    /// The cliff a firmware with a large allocation unit must design
    /// against, and what a singleton page costs.
    #[test]
    #[cfg_attr(
        not(rs_alloc_v3_fixed),
        ignore = "the fixed geometry: --cfg rs_alloc_v3_fixed"
    )]
    fn singleton_slices_names_the_large_allocation_cliff() {
        assert_eq!(singleton_slices(0), 0);
        assert_eq!(singleton_slices(LARGEST_SHARED_ALLOC), 0);
        assert!(singleton_slices(LARGEST_SHARED_ALLOC + 1) >= 2);
        // A block of whole slices does not fit them beside its metadata.
        assert!(singleton_slices(4 * SLICE) > 4);
        let mut prev = 0;
        let mut size = 0;
        while size < 4 << 20 {
            let s = singleton_slices(size);
            assert!(s >= prev, "cost cannot fall as the request grows");
            if s > 0 {
                assert!(
                    s * SLICE >= size + PAGE_INFO_SIZE,
                    "holds metadata and block"
                );
                let shape = shape_of(size);
                assert_eq!(shape.singleton_slices, s);
                assert!(shape.page_bytes >= s * SLICE);
                assert_eq!(shape.from_arena, singleton_from_arena(s));
            }
            prev = s;
            size += SLICE / 3 + 1;
        }
        // Up to the cliff, small and medium pages; the direct table stops
        // at 256 bytes at either pointer width on this geometry.
        assert_eq!(shape_of(16).page_bytes, SLICE);
        assert_eq!(
            shape_of(SMALL_MAX_OBJ_SIZE - PADDING_SIZE - 64).page_bytes,
            SLICE
        );
        assert_eq!(shape_of(LARGEST_SHARED_ALLOC).page_bytes, 8 * SLICE);
        assert!(shape_of(SMALL_SIZE_MAX).direct_route);
        assert!(!shape_of(SMALL_SIZE_MAX + 1).direct_route);
        assert_eq!(SMALL_SIZE_MAX, 256);
        // A singleton too large for a fresh arena is taken directly, at the
        // rounding the core gives it.
        let big = shape_of(256 * 1024);
        assert!(!big.from_arena);
        assert_eq!(
            big.page_bytes,
            good_alloc_size(big.singleton_slices * SLICE)
        );
    }

    /// `region_for_allocs`, worked through: medium pages one per arena,
    /// singletons taken directly after the theap's arena, small blocks
    /// many to a page.
    #[test]
    #[cfg_attr(
        not(rs_alloc_v3_fixed),
        ignore = "the fixed geometry: --cfg rs_alloc_v3_fixed"
    )]
    fn region_for_allocs_counts_what_the_core_spends() {
        let map = map_slices(SLICE);
        // Nothing live still needs the theap, a page and the map.
        assert_eq!(region_for_allocs(64, 0), MIN_REGION);
        // The blocks' page is not the small page of everything else, which
        // is of other size classes.
        assert_eq!(region_for_allocs(64, 1), MIN_REGION + SLICE);
        let cap = page_capacity(64);
        assert!(cap >= 64, "{cap} blocks of 64 bytes on an 8 KiB page");
        assert_eq!(
            region_for_allocs(64, cap),
            MIN_REGION + SLICE,
            "one page's worth"
        );
        assert_eq!(region_for_allocs(64, cap + 1), MIN_REGION + 2 * SLICE);
        // Three medium pages: none fits beside another in an arena.
        let medium = region_for_allocs(
            LARGEST_SHARED_ALLOC,
            3 * page_capacity(LARGEST_SHARED_ALLOC),
        );
        assert!(medium >= (3 * 8 + THEAP_SLICES + 1 + map) * SLICE);
        // Singletons too large for an arena: each taken directly, after the
        // first arena (the theap's).
        let big = shape_of(256 * 1024);
        let three = region_for_allocs(256 * 1024, 3);
        assert_eq!(
            three,
            (ARENA_SLICES + 3 * big.page_bytes / SLICE + map) * SLICE
        );
        // Monotone in the count, and every answer a valid `Region` size.
        for size in [
            0,
            8,
            64,
            200,
            682,
            1024,
            4096,
            10 * 1024,
            20 * 1024,
            100 * 1024,
            300 * 1024,
        ] {
            let mut prev = 0;
            for count in 0..200 {
                let r = region_for_allocs(size, count);
                assert!(
                    r >= MIN_REGION && r.is_multiple_of(SLICE),
                    "({size}, {count}) = {r}"
                );
                assert!(r >= prev, "({size}, {count}): {r} < {prev}");
                prev = r;
            }
        }
    }

    /// Against the core itself, on the fixed geometry: every size class gets
    /// the page kind `shape_of` names, a page holds at least the blocks
    /// `region_for_allocs` counts, and a singleton page spans no more slices
    /// than `singleton_slices`. The arena layout (`info_slices`,
    /// `reserve_for`, `SMALL_ARENA_RESERVE`) is the core's own `const`s.
    #[test]
    #[cfg(not(miri))]
    #[cfg_attr(
        not(rs_alloc_v3_fixed),
        ignore = "the fixed geometry: --cfg rs_alloc_v3_fixed"
    )]
    fn the_core_serves_what_the_sizing_assumes() {
        let mut size = 1;
        while size < 512 * 1024 {
            let p = crate::alloc::malloc(size);
            assert!(!p.is_null());
            let page = crate::page_map::safe_ptr_page(p).expect("a registered page");
            // SAFETY: `p` is live, so its page is.
            let page = unsafe { page.as_ref() };
            let shape = shape_of(size);
            assert_eq!(
                page.is_singleton(),
                shape.singleton_slices > 0,
                "size {size}"
            );
            let span = page.page_start().addr() - page.slice_start().addr() + page.area_size();
            if shape.singleton_slices == 0 {
                assert!(
                    page.reserved() >= page_capacity(size),
                    "size {size}: {} blocks, {} counted",
                    page.reserved(),
                    page_capacity(size)
                );
                assert!(span <= shape.page_bytes, "size {size}");
            } else {
                assert!(span <= shape.singleton_slices * SLICE, "size {size}");
            }
            // SAFETY: `p` came from `malloc` above.
            unsafe { crate::free::free(p) };
            size = size * 5 / 4 + 1;
        }
    }

    /// For any base, a region sized exactly either delivers what its size
    /// implies, or the caller is told it did not.
    #[test]
    fn a_misaligned_exact_region_is_refused_not_served_short() {
        let n = region_for(2 * SLICE);
        // 16 bytes past a slice boundary: off the grid, so the first slice
        // starts one slice in, and against an EXACT length that is the
        // region's last slice.
        let base = 7 * SLICE + 16;
        assert!(
            usable_bytes(base, n) < usable_bytes(0, n),
            "the base costs a slice"
        );
        assert_eq!(
            usable_bytes(base - 16, n),
            usable_bytes(0, n),
            "on the grid it does not"
        );
        assert_eq!(
            usable_bytes(base, n + SLICE),
            usable_bytes(0, n),
            "a slice of slack absorbs it"
        );
        assert!(
            usable_bytes(base, n) > 0,
            "so it is MISALIGNED, not GEOMETRY"
        );

        // And `init_region` says so, before it touches any state -- so this
        // probe neither needs nor consumes the process-wide registration.
        // Not under Miri: the backing static is a few slices of this build's
        // geometry.
        #[cfg(not(miri))]
        {
            const M: usize = region_for(2 * crate::geometry::ARENA_SLICE_SIZE);
            const PAD: usize = 2 * crate::geometry::ARENA_SLICE_SIZE;
            static mut MIS: [u8; M + PAD] = [0; M + PAD];
            let bp = (&raw mut MIS).cast::<u8>().expose_provenance();
            let skip = align_up(bp, SLICE) + 16 - bp;
            assert!(skip + M <= M + PAD);
            // SAFETY: `skip + M <= M + PAD` by the bound just asserted, and
            // this slice is refused before anything retains it.
            let region: &'static mut [u8] = unsafe {
                core::slice::from_raw_parts_mut((&raw mut MIS).cast::<u8>().add(skip), M)
            };
            assert_eq!(
                init_region(region),
                Err(FERR_MISALIGNED),
                "an exact size at a base that costs a slice must be refused, not served short"
            );
        }
    }

    /// The container that makes the refusal unreachable: aligned by
    /// construction, whole slices so it is not padded, handed over once.
    #[test]
    fn region_type_is_aligned_and_unpadded() {
        assert_eq!(core::mem::align_of::<Region<MIN_REGION>>(), REGION_ALIGN);
        assert_eq!(
            core::mem::size_of::<Region<MIN_REGION>>(),
            MIN_REGION,
            "a whole-slice region carries no padding"
        );
        assert_eq!(Region::<MIN_REGION>::USABLE, usable_bytes(0, MIN_REGION));
        const { assert!(Region::<MIN_REGION>::USABLE > 0) };
        // Not under Miri: the static is a few slices.
        #[cfg(not(miri))]
        {
            // A plain `static`, exactly as a firmware declares it.
            static R: Region<MIN_REGION> = Region::new();
            let r: &'static Region<MIN_REGION> = &R;
            assert_eq!(r.usable(), Region::<MIN_REGION>::USABLE);
            assert_eq!(r.len(), MIN_REGION);
            assert!(!r.is_empty());
            // NOT given here: the process-wide registration belongs to the
            // region test above, and a second registration is refused.
            // `give` itself is exercised in `tests/region.rs`, its own process.
        }
    }

    /// The reentrancy detector, watched firing: a failure mode nobody has
    /// watched fire is a claim, not a defence. Only compiled where the
    /// detector is: run it with
    /// `RUSTFLAGS="--cfg rs_alloc_single_threaded" cargo test -p rs_alloc --lib prim::fixed`,
    /// which CI does.
    ///
    /// Deliberately NOT in `tools/gate-selftest.sh`: poisoning this gate
    /// removes the detector, and the test then HANGS instead of failing --
    /// which is the whole point of the defect, and useless in a CI job. The
    /// evidence that it fires is this test passing where the detector exists
    /// and the code not compiling it where it does not.
    #[cfg(rs_alloc_single_threaded)]
    #[test]
    #[should_panic(expected = "re-entered")]
    fn a_reentrant_acquire_is_diagnosed_not_hung() {
        static LOCK2: AtomicBool = AtomicBool::new(false);
        let _outer = Guard::acquire(&LOCK2);
        // Exactly what an allocating ISR does: acquire while the outer context
        // still holds it. Without the detector this line never returns.
        let _inner = Guard::acquire(&LOCK2);
    }

    /// The no-MMU decisions, pinned so a future edit has to mean it.
    #[test]
    fn no_mmu_semantics_are_explicit() {
        let cfg = prim_mem_init();
        assert_eq!(cfg.page_size, FIXED_PAGE);
        assert_eq!(cfg.os_large_page_size, 0, "no large pages without an MMU");
        assert!(!cfg.os_has_overcommit, "nothing to overcommit");
        assert!(cfg.has_partial_free, "any extent can be returned");
        assert_ne!(prim_thread_id(), 0, "zero is the abandoned-page sentinel");
        assert_eq!(prim_numa_node_count(), 1);
        // A monotonic counter, not a clock.
        assert!(prim_clock_now() < prim_clock_now());
        // SAFETY: `protect` on this backend inspects nothing and always fails;
        // it never touches the range, so a dangling one is in contract.
        let range = unsafe {
            super::super::Range::from_raw_parts(core::ptr::NonNull::dangling().as_ptr(), FIXED_PAGE)
        }
        .expect("a page");
        let p = prim_protect(&range, true);
        assert!(
            p.is_err(),
            "a guard page that cannot trap must not report success"
        );
    }
}
