//! Slice arenas of the v3 core (upstream `src/arena/arena.c`,
//! `src/arena/arena-alloc.c`, `src/arena/arena.h`,
//! `include/mimalloc/arena/*.h` and `mi_arena_t`/`mi_subproc_t` of
//! `types.h`).
//!
//! An arena is a fixed area of OS (or program) memory cut into slices of
//! [`ARENA_SLICE_SIZE`]. Its first `info_slices` hold, under `secure`, a
//! guard slice ([`ARENA_GUARD_SLICES`]), where
//! [`PAGE_META_IS_ALIGNED`], the aligned page metadata array of its first
//! [`PAGE_META_ALIGNMENT`] area (every later area starts with its own, never
//! free, committed on first use by [`Arena::ensure_page_meta_committed`]),
//! then its descriptor and its bitmaps ([`crate::bitmap`]): the free slices (a binned [`Bbitmap`]),
//! the committed, dirty (maybe not zero) and to-purge slices, and the slices
//! that start a page, and, where [`ARENA_PAGES_META`] (`secure`), the page
//! metadata of each slice ([`Arena::page_meta_at_slice`]), then, under
//! `secure`, a guard page. A request claims a run of free slices, commits it if
//! asked, and gives it back with [`Claim::release`], which schedules the
//! slices for a purge after a delay; [`arenas_collect`] runs the purges that
//! are due. Requests an arena does not suit go to the OS directly.
//!
//! What is not upstream's:
//! - the caller names the subprocess ([`Subproc`]); upstream's public entries
//!   use the thread's. The purge guard is per subprocess (upstream's is
//!   process-wide); the rest of the subprocess is `subproc.rs`'s;
//! - a memid names its arena by index in the subprocess's table, not by
//!   pointer, and an [`ArenaId`] is the arena's address, resolved by a search
//!   of the table (upstream's secure-mode lookup);
//! - what [`arenas_alloc_aligned`] hands out is a [`Claim`], which holds the
//!   slices (or the OS mapping), lends the ranges its holder commits and
//!   purges, and is consumed by [`Claim::release`] (`_mi_arenas_free`);
//!   [`Claim::from_raw_parts`] refuses raw parts that do not match the arena
//!   (slices out of range, or free already);
//! - no sub-arenas (an area above
//!   [`ARENA_MAX_SIZE`] is used up to it), no per-bin abandoned-page bitmaps
//!   (phase 5), no custom commit functions (`mi_manage_memory`), no huge
//!   OS pages (their reservations are ordinary memory), no memory tagging, no statistics
//!   adjustments for lazily committed arenas; NUMA nodes are recorded and not
//!   matched;
//! - a fixed region and wasm have a geometry of their own ([`GEOMETRY`]):
//!   arenas of a few slices, not a whole number of bitmap chunks, and on a
//!   fixed region 8 KiB slices.

use core::ptr;
#[cfg(not(target_has_atomic = "64"))]
use core::sync::atomic::AtomicUsize as AtomicMsecsRepr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

use super::bitmap::{
    BCHUNK_BITS, BCHUNK_FIELDS, BCHUNK_SIZE, BFIELD_BITS, BITMAP_MAX_BIT_COUNT, Bbitmap, Bchunk,
    Bitmap, ChunkBin,
};
use super::geometry::{
    ARENA_SLICE_ALIGN, ARENA_SLICE_SHIFT, ARENA_SLICE_SIZE, GEOMETRY, Geometry, LARGE_PAGE_SIZE,
};
use super::memid::{MemId, MemKind};
use super::page::{MAX_SINGLETON_BIN, Page};
use super::page_map::{
    PAGE_META_ALIGNED_COUNT, PAGE_META_ALIGNMENT, PAGE_META_IDX_MUL, PAGE_META_IS_ALIGNED,
    PAGE_META_IS_SEPARATED, PAGE_META_SIZE,
};
use super::theap::{Heap, Lock};
use crate::os;
use crate::os::{
    os_secure_guard_page_set_at, os_secure_guard_page_size, os_secure_guard_pages_around,
};
use crate::prim::{EAGAIN, EINVAL, ENOMEM, EOVERFLOW, PrimError, Range, Reservation, Span};

// ---------------------------------------------------------------------------
// Arena sizes (`config.h`, `types.h`); the slice geometry is `geometry.rs`
// ---------------------------------------------------------------------------

/// `MI_ARENA_CHUNK_SIZE`: the slices of one bitmap chunk.
pub const ARENA_CHUNK_SIZE: usize = BCHUNK_BITS * ARENA_SLICE_SIZE;
/// `MI_ARENA_MIN_OBJ_SLICES`.
pub const ARENA_MIN_OBJ_SLICES: usize = 1;
/// `MI_ARENA_MAX_CHUNK_OBJ_SLICES`.
pub const ARENA_MAX_CHUNK_OBJ_SLICES: usize = BCHUNK_BITS;
/// `MI_ARENA_MIN_OBJ_SIZE`.
pub const ARENA_MIN_OBJ_SIZE: usize = ARENA_MIN_OBJ_SLICES * ARENA_SLICE_SIZE;
/// `MI_ARENA_MAX_CHUNK_OBJ_SIZE`.
pub const ARENA_MAX_CHUNK_OBJ_SIZE: usize = ARENA_MAX_CHUNK_OBJ_SLICES * ARENA_SLICE_SIZE;
/// `MI_ARENA_ALIGNMENT`: a slice, as there is no aligned page metadata yet.
pub const ARENA_ALIGNMENT: usize = if PAGE_META_IS_ALIGNED {
    PAGE_META_ALIGNMENT
} else {
    ARENA_SLICE_ALIGN
};
/// `MI_ARENA_GUARD_SLICES`: under `secure`, where pages can be protected,
/// an arena starts with a guard slice and its info ends in a guard page
/// (`arena_initialize`), and the metadata of a page allocated from the OS
/// directly lies between a guard slice and a guard page
/// (`arena_page::alloc_from_os`). Upstream also guards the aligned page
/// metadata arrays, which `secure` builds never have.
pub const ARENA_GUARD_SLICES: usize = (cfg!(feature = "secure") && crate::GUARD_PAGES) as usize;
// `MI_PAGE_META_ALIGNED_OFFSET` is 0: no guard slice in an aligned area.
const _: () = assert!(ARENA_GUARD_SLICES == 0 || !PAGE_META_IS_ALIGNED);
/// Does an arena keep the page metadata of its slices in its info
/// (`pages_meta`, upstream's `MI_PAGE_META_IS_SEPARATED &&
/// !MI_PAGE_META_IS_ALIGNED`)?
pub const ARENA_PAGES_META: bool = PAGE_META_IS_SEPARATED && !PAGE_META_IS_ALIGNED;
/// `MI_ARENA_MIN_SIZE`.
pub const ARENA_MIN_SIZE: usize = GEOMETRY.min_slices() * ARENA_SLICE_SIZE;
/// `_mi_arena_reserve`'s `small_arena_reserve`: the arena reserved when the
/// OS refuses one of the `arena_reserve` option's size. On a fixed region
/// below that size every arena is this one (`prim::fixed`).
pub const SMALL_ARENA_RESERVE: usize = 4 * ARENA_MIN_SIZE;
/// `MI_ARENA_MAX_SIZE`: 16 GiB on 64-bit, 1 GiB at most on 32-bit.
pub const ARENA_MAX_SIZE: usize = {
    let max = BITMAP_MAX_BIT_COUNT.saturating_mul(ARENA_SLICE_SIZE);
    if usize::BITS > 32 || max < (1 << 30) {
        max
    } else {
        1 << 30
    }
};
/// `MI_ARENA_BIN_COUNT`: the bins of pages that are not singletons, those
/// an abandoned page map is kept for.
pub const ARENA_BIN_COUNT: usize = MAX_SINGLETON_BIN + 1;

/// `mi_arena_pages_t`: the pages of a heap in an arena, and those of them
/// abandoned, per bin (a set bit is a page's first slice). The main heap's
/// are in the arena's info slices; another heap's are allocated on first
/// use (`arena_abandon::heap_ensure_arena_pages`).
pub struct ArenaPages {
    /// `pages`: every page of the heap in the arena, owned or abandoned.
    pub pages: &'static Bitmap,
    /// `pages_abandoned`: abandoned pages that are not full, by bin, each
    /// initialised on its first abandonment.
    pub pages_abandoned: [&'static Bitmap; ARENA_BIN_COUNT],
}

/// `mi_arena_pages_alloc`: the page maps of a heap that is not the main
/// heap in `arena`, zeroed memory from the calling thread's main theap
/// (freed by `heap::heap_free`, through the returned pointer, which keeps
/// the block's provenance). `None` when out of memory.
pub(crate) fn arena_pages_alloc(arena: &Arena) -> Option<ptr::NonNull<ArenaPages>> {
    let base = core::mem::size_of::<ArenaPages>().next_multiple_of(BCHUNK_SIZE);
    let (map_size, chunks) = Bitmap::size(arena.slice_count);
    let size = base.checked_add((1 + ARENA_BIN_COUNT).checked_mul(map_size)?)?;
    let theap = super::theap::thread_init()?;
    let p = super::alloc::theap_malloc_zero_aligned_at(theap, size, BCHUNK_SIZE, 0, true);
    if p.is_null() {
        return None;
    }
    let bitmap = |i: usize| -> *const Bitmap {
        ptr::slice_from_raw_parts(p.wrapping_add(base + i * map_size).cast::<Bchunk>(), chunks)
            as *const Bitmap
    };
    let slot = p.cast::<ArenaPages>();
    // SAFETY: `p` is a fresh, zeroed block of `size` bytes aligned to
    // `BCHUNK_SIZE`, this thread's alone until it publishes the maps; the
    // descriptor fits in front (`base`, aligned as `ArenaPages`, whose
    // alignment is at most `BCHUNK_SIZE`), each bitmap after it, aligned
    // and apart. A bitmap is atomics only, the zero bytes an empty one. The
    // block is freed only by `heap_free`, once the heap has no page and no
    // thread uses its maps, hence `'static`.
    let ap: &'static ArenaPages = unsafe {
        slot.write(ArenaPages {
            pages: &*bitmap(0),
            pages_abandoned: core::array::from_fn(|i| &*bitmap(1 + i)),
        });
        &*slot
    };
    ap.pages.init(arena.slice_count, true);
    ptr::NonNull::new(slot)
}

/// `MI_MAX_ARENAS`.
pub const MAX_ARENAS: usize = 160;
/// `MI_MAX_ALLOC_SIZE`.
const MAX_ALLOC_SIZE: usize = isize::MAX as usize;
/// The default of `mi_option_arena_max_object_size` (an option of v3 only,
/// added with the v3 option table): 2 GiB on 64-bit, 256 MiB on 32-bit.
const ARENA_MAX_OBJECT_SIZE_DEFAULT: usize = (usize::BITS as usize) * ARENA_MAX_CHUNK_OBJ_SIZE;
/// The default of `mi_option_arena_purge_immediate_size` (v3 only): ranges
/// this large are purged at once. 32 MiB on 64-bit.
pub const ARENA_PURGE_IMMEDIATE_SIZE: usize = core::mem::size_of::<usize>() * LARGE_PAGE_SIZE;
/// `_mi_os_has_virtual_reserve`: reserving address space costs no memory.
const OS_HAS_VIRTUAL_RESERVE: bool = crate::OS_PAGES;

const _: () = assert!(core::mem::align_of::<Arena>() <= BCHUNK_SIZE);
const _: () = assert!(!PAGE_META_IS_ALIGNED || ARENA_MAX_SIZE >= PAGE_META_ALIGNMENT);
const _: () = assert!(ARENA_SLICE_SIZE >= BCHUNK_SIZE);
const _: () = assert!(ARENA_MIN_SIZE <= ARENA_MAX_SIZE);
// `MI_ARENA_MAX_CHUNK_OBJ_SIZE < MI_SIZE_SIZE*1024` is an error upstream.
const _: () = assert!(ARENA_MAX_CHUNK_OBJ_SIZE >= core::mem::size_of::<usize>() * 1024);

/// The arena layout of a geometry.
impl Geometry {
    /// `mi_arena_info_slices_needed`: the slices that hold the descriptor
    /// and bitmaps of an arena of `slice_count` slices, the info rounded up
    /// to an OS page of `page_size` bytes, then the guard page that ends it
    /// (if any).
    pub const fn info_slices(self, slice_count: usize, page_size: usize) -> usize {
        let slice_count = if slice_count == 0 {
            self.slice_count_align()
        } else {
            slice_count
        };
        let size = MetaLayout::new(slice_count, self.info_offset()).end;
        // Power-of-two roundings: no division on the allocation path.
        let page_size = if page_size == 0 { 1 } else { page_size }.next_power_of_two();
        let guard_size = if self.guard_slices() > 0 {
            page_size
        } else {
            0
        };
        let info_size = match align_up(size, page_size) {
            Some(s) => s.saturating_add(guard_size),
            None => size,
        };
        info_size.div_ceil(self.slice_size()) // a power of two: a shift
    }

    /// `MI_ARENA_GUARD_SLICES`: none on a small geometry, whose targets
    /// cannot protect memory.
    pub const fn guard_slices(self) -> usize {
        if self.small { 0 } else { ARENA_GUARD_SLICES }
    }

    /// `mi_arena_info_offset`: bytes from an arena's start to its
    /// descriptor, past the guard slice and the aligned page metadata array
    /// (if any).
    const fn info_offset(self) -> usize {
        self.guard_slices() * self.slice_size() + self.page_meta_array_size()
    }

    /// Bytes of the aligned page metadata array in front of an arena's
    /// info, whole slices: none on a small geometry (whose targets have no
    /// aligned metadata).
    const fn page_meta_array_size(self) -> usize {
        if PAGE_META_IS_ALIGNED && !self.small {
            (PAGE_META_ALIGNED_COUNT * PAGE_META_SIZE).next_multiple_of(self.slice_size())
        } else {
            0
        }
    }

    /// The size to reserve so that an arena holds a request of `req_size`
    /// bytes besides its info (`_mi_arena_reserve`'s over-reservation): a
    /// chunk more, in whole chunks, or just the info slices on a small
    /// geometry when the info and the request fit the first chunk. A claim
    /// is a run inside one chunk, or whole free chunks
    /// (`Bbitmap::try_find_and_clear_n`), so a larger request on a small
    /// geometry takes whole chunks too. `None` when it does not fit a word.
    pub const fn reserve_for(self, req_size: usize, page_size: usize) -> Option<usize> {
        if self.small {
            let n = req_size.div_ceil(self.slice_size()); // a shift
            let Some(mut total) = n.checked_add(self.info_slices(n + 1, page_size)) else {
                return None;
            };
            if self.info_slices(total, page_size) + n > total {
                total += 1;
            }
            if total <= BCHUNK_BITS {
                let total = if total < self.min_slices() {
                    self.min_slices()
                } else {
                    total
                };
                return total.checked_mul(self.slice_size());
            }
        }
        let chunk = BCHUNK_BITS * self.slice_size();
        match req_size.checked_add(chunk) {
            Some(n) => align_up(n, chunk),
            None => None,
        }
    }
}

/// Where the bitmaps of an arena of `slice_count` slices lie, in bytes from
/// the arena's start (`mi_arena_info_slices_needed`, `mi_arena_initialize`):
/// the aligned page metadata array (if any), the descriptor, then the free,
/// committed, dirty, purge and pages bitmaps and the main heap's abandoned
/// pages bitmaps (one per bin), each a multiple of [`BCHUNK_SIZE`], then,
/// where [`ARENA_PAGES_META`], the page metadata of every slice.
struct MetaLayout {
    chunks: usize,
    info: usize,
    free: usize,
    committed: usize,
    dirty: usize,
    purge: usize,
    pages: usize,
    /// The first abandoned bitmap; they follow each other, `map_size` apart.
    abandoned: usize,
    map_size: usize,
    /// `pages_meta`: one [`Page`] per slice, 64-byte aligned (0: none).
    pages_meta: usize,
    end: usize,
}

impl MetaLayout {
    const fn new(slice_count: usize, info_offset: usize) -> Self {
        let info = info_offset;
        let free = info + core::mem::size_of::<Arena>().next_multiple_of(BCHUNK_SIZE);
        let (free_size, chunks) = Bbitmap::size(slice_count);
        let (map_size, _) = Bitmap::size(slice_count);
        let committed = free + free_size;
        let dirty = committed + map_size;
        let purge = dirty + map_size;
        let pages = purge + map_size;
        let abandoned = pages + map_size;
        let bitmaps_end = abandoned + ARENA_BIN_COUNT * map_size;
        let (pages_meta, end) = if ARENA_PAGES_META {
            let pages_meta = bitmaps_end.next_multiple_of(64);
            let size = slice_count.saturating_mul(core::mem::size_of::<Page>());
            (pages_meta, pages_meta.saturating_add(size))
        } else {
            (0, bitmaps_end)
        };
        Self {
            chunks,
            info,
            free,
            committed,
            dirty,
            purge,
            pages,
            abandoned,
            map_size,
            pages_meta,
            end,
        }
    }
}

/// `_mi_slice_count_of_size`.
#[inline]
pub const fn slice_count_of_size(size: usize) -> usize {
    size.div_ceil(ARENA_SLICE_SIZE)
}

/// `_mi_size_of_slices`.
#[inline]
pub const fn size_of_slices(count: usize) -> usize {
    count.saturating_mul(ARENA_SLICE_SIZE)
}

/// `mi_arena_page_meta_aligned_array_slices`: the slices of the aligned page
/// metadata array at the start of each [`PAGE_META_ALIGNMENT`] area, none
/// without aligned metadata.
pub const fn page_meta_aligned_array_slices() -> usize {
    if PAGE_META_IS_ALIGNED {
        (PAGE_META_ALIGNED_COUNT * PAGE_META_SIZE).div_ceil(ARENA_SLICE_SIZE)
    } else {
        0
    }
}

/// `mi_arena_min_alignment`.
pub const fn arena_min_alignment() -> usize {
    ARENA_ALIGNMENT
}

/// `mi_arena_min_size`.
pub const fn arena_min_size() -> usize {
    ARENA_MIN_SIZE
}

/// `mi_arena_max_fixed_object_size`: with aligned metadata, what fits in an
/// aligned area beside its metadata array.
const fn arena_max_fixed_object_size() -> usize {
    if PAGE_META_IS_ALIGNED {
        (PAGE_META_ALIGNED_COUNT / BCHUNK_BITS - 1) * ARENA_CHUNK_SIZE
    } else {
        ARENA_MAX_SIZE - ARENA_CHUNK_SIZE
    }
}

/// `mi_arena_max_object_size`: larger requests go to the OS.
pub const fn arena_max_object_size() -> usize {
    let max_size = ARENA_MAX_OBJECT_SIZE_DEFAULT.next_multiple_of(ARENA_SLICE_SIZE);
    if max_size <= ARENA_MIN_OBJ_SIZE {
        ARENA_MIN_OBJ_SIZE
    } else if max_size >= arena_max_fixed_object_size() {
        arena_max_fixed_object_size()
    } else {
        max_size
    }
}

/// `x` rounded up to `a`, a power of two; `None` past the address space.
#[inline]
const fn align_up(x: usize, a: usize) -> Option<usize> {
    match x.checked_add(a - 1) {
        Some(v) => Some(v & !(a - 1)),
        None => None,
    }
}

/// `floor(2^64 / d) + 1` for each `d <= MAX_ARENAS` (Lemire's fastmod), so
/// that [`small_mod`] compiles to multiplies (`tools/div-scan-targets.sh`).
const ARENA_MOD: [u64; MAX_ARENAS + 1] = {
    let mut t = [0u64; MAX_ARENAS + 1];
    let mut d = 1;
    while d <= MAX_ARENAS {
        t[d] = (u64::MAX / d as u64).wrapping_add(1);
        d += 1;
    }
    t
};

/// `(uint32_t)x % d` for `1 <= d <= MAX_ARENAS`; 0 for any other `d`.
#[inline]
fn small_mod(x: usize, d: usize) -> usize {
    let Some(&m) = ARENA_MOD.get(d).filter(|_| d > 0) else {
        return 0;
    };
    let low = m.wrapping_mul(u64::from(x as u32));
    ((u128::from(low) * d as u128) >> 64) as usize
}

/// `_mi_clock_now`: milliseconds.
fn clock_now() -> i64 {
    (crate::prim::prim_clock_now() / 1_000_000) as i64
}

// ---------------------------------------------------------------------------
// Atomic times and the spin lock
// ---------------------------------------------------------------------------

/// A time in milliseconds of [`clock_now`], atomically
/// (`_Atomic(mi_msecs_t)`). Where there is no 64-bit atomic it is kept in a
/// word, so an expiry wraps after 49 days and reads as due: at worst one
/// purge comes early.
struct AtomicMsecs(
    #[cfg(target_has_atomic = "64")] core::sync::atomic::AtomicI64,
    #[cfg(not(target_has_atomic = "64"))] AtomicMsecsRepr,
);

impl AtomicMsecs {
    const fn new() -> Self {
        #[cfg(target_has_atomic = "64")]
        {
            Self(core::sync::atomic::AtomicI64::new(0))
        }
        #[cfg(not(target_has_atomic = "64"))]
        {
            Self(AtomicMsecsRepr::new(0))
        }
    }

    #[inline]
    #[allow(
        clippy::unnecessary_cast,
        reason = "a word where there is no 64-bit atomic"
    )]
    fn load(&self, order: Ordering) -> i64 {
        self.0.load(order) as i64
    }

    /// `mi_atomic_exchangei64_acq_rel`.
    #[inline]
    #[allow(
        clippy::unnecessary_cast,
        reason = "a word where there is no 64-bit atomic"
    )]
    fn swap(&self, v: i64) -> i64 {
        self.0.swap(v as _, Ordering::AcqRel) as i64
    }

    /// `mi_atomic_mini64_nonzero_acq_rel`: lower the time to `x`, or set it
    /// when it is 0; the previous time. `AcqRel`: orders a free's purge bits
    /// with the purger's reset of the expiry (`arenas_try_purge`).
    #[allow(
        clippy::unnecessary_cast,
        reason = "a word where there is no 64-bit atomic"
    )]
    fn mini_nonzero(&self, x: i64) -> i64 {
        let mut current = self.load(Ordering::Relaxed);
        loop {
            let desired = if current == 0 || x < current {
                x
            } else {
                current
            };
            match self.0.compare_exchange_weak(
                current as _,
                desired as _,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return current,
                Err(c) => current = c as i64,
            }
        }
    }
}

/// A held spin lock (`mi_lock_t`, `mi_atomic_guard`): released on drop.
struct SpinGuard<'a>(&'a AtomicBool);

impl<'a> SpinGuard<'a> {
    /// Take the lock, spinning. `Acquire` takes what the last holder
    /// released.
    fn lock(l: &'a AtomicBool) -> Self {
        while l
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self(l)
    }

    /// Take the lock if it is free.
    fn try_lock(l: &'a AtomicBool) -> Option<Self> {
        l.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self(l))
    }
}

impl Drop for SpinGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Subprocess and arena ids
// ---------------------------------------------------------------------------

/// `mi_subproc_t`: the arenas of a subprocess, its heaps and its
/// statistics (`subproc.rs`).
pub struct Subproc {
    /// `arena_count`: slots in use in `arenas`, at most [`MAX_ARENAS`].
    arena_count: AtomicUsize,
    /// `arenas`. A slot is published with a `Release` store or CAS after
    /// the arena is initialised, and read `Acquire`.
    arenas: [AtomicPtr<Arena>; MAX_ARENAS],
    /// `arena_reserve_lock`: one thread reserves an arena at a time.
    arena_reserve_lock: AtomicBool,
    /// `purge_expire`: set while some arena has slices to purge.
    purge_expire: AtomicMsecs,
    /// `_mi_process.arena_purge_guard`: one thread purges at a time.
    purge_guard: AtomicBool,
    /// `stats`: the arena counts, and what the heaps of the subprocess
    /// left when they were freed.
    pub(crate) stats: crate::stats::Stats,
    /// `subproc_seq`: 0 for the main subprocess, then in creation order.
    pub(crate) seq: usize,
    /// `next`, `prev`: the list of subprocesses (`subproc.rs`, under its
    /// lock).
    pub(crate) next: AtomicPtr<Subproc>,
    pub(crate) prev: AtomicPtr<Subproc>,
    /// `heap_main`: the main heap, set before the subprocess is published;
    /// null for the main subprocess, whose main heap is a static.
    pub(crate) heap_main: AtomicPtr<Heap>,
    /// `heaps_lock`: guards `heaps` and the heaps' `next`/`prev` links.
    pub(crate) heaps_lock: Lock,
    /// `heaps`: the heaps of the subprocess but its main heap, newest
    /// first.
    pub(crate) heaps: AtomicPtr<Heap>,
    /// `heap_total_count`: heaps made, the main heap (`heap_seq` 0)
    /// included.
    pub(crate) heap_total_count: AtomicUsize,
    /// Visits of `heaps` under way (`visit.rs::subproc_visit_heaps`): no
    /// heap leaves the list meanwhile ([`Subproc::heaps_lock_for_unlink`]).
    pub(crate) heaps_visitors: AtomicUsize,
}

impl Default for Subproc {
    fn default() -> Self {
        Self::new()
    }
}

impl Subproc {
    /// A subprocess with no arena.
    pub const fn new() -> Self {
        Self {
            arena_count: AtomicUsize::new(0),
            arenas: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS],
            arena_reserve_lock: AtomicBool::new(false),
            purge_expire: AtomicMsecs::new(),
            purge_guard: AtomicBool::new(false),
            stats: crate::stats::Stats::new(),
            seq: 0,
            next: AtomicPtr::new(ptr::null_mut()),
            prev: AtomicPtr::new(ptr::null_mut()),
            heap_main: AtomicPtr::new(ptr::null_mut()),
            heaps_lock: Lock::new(),
            heaps: AtomicPtr::new(ptr::null_mut()),
            heap_total_count: AtomicUsize::new(1),
            heaps_visitors: AtomicUsize::new(0),
        }
    }

    /// `heaps_lock`, once no visit of the heaps is under way: what taking
    /// a heap off the list holds, so that a visit's heaps stay live. Waits
    /// (yields) while a visit runs; the visiting thread itself never
    /// unlinks a heap (`visit::refuse_in_callback`).
    pub(crate) fn heaps_lock_for_unlink(&self) -> super::theap::LockGuard<'_> {
        loop {
            let g = self.heaps_lock.lock();
            // Acquire: pairs with the release of a visit's end, whose reads
            // of the heaps come before the heap is freed. A visit counts
            // itself in under this lock.
            if self.heaps_visitors.load(Ordering::Acquire) == 0 {
                return g;
            }
            drop(g);
            super::theap::yield_now();
        }
    }

    /// A subprocess with no arena, the `seq`th made (`mi_subproc_init`).
    pub(crate) const fn with_seq(seq: usize) -> Self {
        let mut s = Self::new();
        s.seq = seq;
        s
    }

    /// `mi_arenas_get_count`.
    #[inline]
    pub fn arenas_get_count(&self) -> usize {
        // Relaxed, as upstream: a slot at or past a stale count is not
        // visited, and one below it that is not published yet reads null.
        self.arena_count.load(Ordering::Relaxed).min(MAX_ARENAS)
    }

    /// `mi_arena_from_index`: the arena in slot `idx`, if any.
    #[inline]
    pub fn arena_from_index(&self, idx: usize) -> Option<&'static Arena> {
        let p = self.arenas.get(idx)?.load(Ordering::Acquire);
        // SAFETY: a non-null slot holds an arena that `arena_initialize`
        // wrote in full before `arenas_add` published it (the `Acquire` load
        // pairs with that `Release`). It lives in its own info slices until
        // `arenas_unsafe_destroy_all`, whose caller vouches that no arena is
        // used afterwards; what changes in it is atomic.
        unsafe { p.as_ref() }
    }
}

/// The main subprocess (`_mi_subproc_main`).
static SUBPROC_MAIN: Subproc = Subproc::new();

/// `_mi_subproc_main`.
pub const fn subproc_main() -> &'static Subproc {
    &SUBPROC_MAIN
}

/// An arena id (`mi_arena_id_t`): the arena's address, which is never
/// dereferenced but looked up in a subprocess (upstream's secure-mode
/// `_mi_arena_from_id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArenaId(usize);

/// `_mi_arena_id_none`.
pub const ARENA_ID_NONE: ArenaId = ArenaId(0);

impl ArenaId {
    /// Whether this is [`ARENA_ID_NONE`].
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }

    /// The id as the C ABI's `mi_arena_id_t`, an opaque pointer with no
    /// provenance (null for [`ARENA_ID_NONE`]).
    pub fn to_ptr(self) -> *mut core::ffi::c_void {
        ptr::without_provenance_mut(self.0)
    }

    /// The id a `mi_arena_id_t` holds. Any value is accepted: an id that
    /// names no arena is refused where it is resolved ([`arena_from_id`]).
    pub fn from_ptr(p: *const core::ffi::c_void) -> Self {
        Self(p.addr())
    }
}

/// `mi_arena_id_from_arena`.
pub fn arena_id_from_arena(arena: &Arena) -> ArenaId {
    ArenaId(ptr::from_ref(arena).addr())
}

/// `_mi_arena_from_id`: the arena of `subproc` with id `id`; `None` for
/// [`ARENA_ID_NONE`] or an id that names no arena of `subproc`, which is
/// reported as `EINVAL` (upstream checks only in secure mode, as `EFAULT`,
/// which aborts there).
pub fn arena_from_id(subproc: &Subproc, id: ArenaId) -> Option<&'static Arena> {
    if id.is_none() {
        return None;
    }
    let found = (0..subproc.arenas_get_count())
        .filter_map(|i| subproc.arena_from_index(i))
        .find(|a| arena_id_from_arena(a) == id);
    if found.is_none() {
        crate::options::error_message(
            EINVAL,
            "invalid arena id (the arena does not exist in the subprocess)\n",
        );
    }
    found
}

/// `mi_arena_is_suitable`: may a request for `req_arena` use `arena` (`None`:
/// memory outside the arenas)?
pub fn arena_is_suitable(arena: Option<&Arena>, req_arena: Option<&Arena>) -> bool {
    match (arena, req_arena) {
        (None, None) => true,
        (Some(a), Some(r)) => ptr::eq(a, r),
        (Some(a), None) => !a.is_exclusive,
        (None, Some(_)) => false,
    }
}

/// `_mi_arena_memid_is_suitable`.
pub fn arena_memid_is_suitable(subproc: &Subproc, memid: MemId, req_arena: Option<&Arena>) -> bool {
    match memid.kind {
        MemKind::Arena { arena_idx, .. } => {
            arena_is_suitable(subproc.arena_from_index(arena_idx as usize), req_arena)
        }
        _ => arena_is_suitable(None, req_arena),
    }
}

// ---------------------------------------------------------------------------
// The arena
// ---------------------------------------------------------------------------

/// A memory arena (`mi_arena_t`). It lies at the start of its own memory,
/// written once before it is published in its subprocess.
#[allow(clippy::struct_field_names, reason = "upstream's field names")]
pub struct Arena {
    /// Provenance of the memory area.
    memid: MemId,
    /// The subprocess whose table holds the arena.
    subproc: &'static Subproc,
    /// `arena_idx`: the slot in the table. Stored `Relaxed` before the
    /// `Release` that publishes the slot.
    arena_idx: AtomicUsize,
    /// Start of the area: slice 0.
    start: *mut u8,
    /// Size of the area in slices.
    slice_count: usize,
    /// The first slices, which hold the descriptor and the bitmaps.
    info_slices: usize,
    /// Associated NUMA node; recorded and not matched.
    numa_node: i32,
    /// Only requests for this arena allocate from it.
    is_exclusive: bool,
    /// When the slices in `slices_purge` may be purged; 0 when none are.
    purge_expire: AtomicMsecs,
    /// Is the slice free? Binned by size class.
    slices_free: &'static Bbitmap,
    /// Is the slice committed?
    slices_committed: &'static Bitmap,
    /// May the slice be non-zero?
    slices_dirty: &'static Bitmap,
    /// Slices to purge.
    slices_purge: &'static Bitmap,
    /// `pages_main`: the main heap's pages in the arena and their abandoned
    /// maps.
    pages_main: ArenaPages,
    /// `pages_meta`: the page metadata of each slice, in the info slices,
    /// where [`ARENA_PAGES_META`]; null elsewhere.
    pages_meta: *mut Page,
}

impl Arena {
    /// `mi_arena_start`.
    #[inline]
    pub fn start(&self) -> *mut u8 {
        self.start
    }

    /// `slice_count`.
    #[inline]
    pub fn slice_count(&self) -> usize {
        self.slice_count
    }

    /// `mi_arena_info_slices`.
    #[inline]
    pub fn info_slices(&self) -> usize {
        self.info_slices
    }

    /// `is_exclusive`.
    #[inline]
    pub fn is_exclusive(&self) -> bool {
        self.is_exclusive
    }

    /// The NUMA node the arena was made for (-1: any).
    #[inline]
    pub fn numa_node(&self) -> i32 {
        self.numa_node
    }

    /// The subprocess the arena belongs to.
    #[inline]
    pub fn subproc(&self) -> &'static Subproc {
        self.subproc
    }

    /// Provenance of the memory area.
    #[inline]
    pub fn memid(&self) -> MemId {
        self.memid
    }

    /// `arena_idx`.
    #[inline]
    pub fn arena_idx(&self) -> usize {
        self.arena_idx.load(Ordering::Relaxed)
    }

    /// The bitmap of the slices that start a page of the main heap.
    #[inline]
    pub fn pages(&self) -> &'static Bitmap {
        self.pages_main.pages
    }

    /// `pages_main`: the main heap's page maps of the arena.
    #[inline]
    pub fn pages_main(&self) -> &ArenaPages {
        &self.pages_main
    }

    /// `mi_arena_page_meta_at_slice`: the slot of the page metadata of a page
    /// whose first slice is `slice_index`, in `pages_meta`; null without
    /// one. Adjacent slices get slots [`PAGE_META_IDX_MUL`] apart within
    /// their bitmap chunk (one-to-one, as the multiplier is odd); in a
    /// trailing partial chunk (small geometries) the slot is the slice's.
    /// The slot is written by the page made at that slice and read through
    /// the page map.
    pub fn page_meta_at_slice(&self, slice_index: usize) -> *mut Page {
        if !ARENA_PAGES_META || slice_index >= self.slice_count {
            return ptr::null_mut();
        }
        let chunk = slice_index & !(BCHUNK_BITS - 1);
        let idx = if chunk + BCHUNK_BITS <= self.slice_count {
            chunk + (slice_index.wrapping_mul(PAGE_META_IDX_MUL) & (BCHUNK_BITS - 1))
        } else {
            slice_index
        };
        // `wrapping_add`: inside the array (`idx < slice_count`), with the
        // arena's provenance.
        self.pages_meta.wrapping_add(idx)
    }

    /// `mi_arena_page_at_slice`: the page whose first slice is
    /// `slice_index`, by the page map (null if none is registered there).
    pub fn page_at_slice(&self, slice_index: usize) -> *mut Page {
        if slice_index >= self.slice_count {
            return ptr::null_mut();
        }
        super::page_map::safe_ptr_page(self.slice_start(slice_index))
            .map_or(ptr::null_mut(), core::ptr::NonNull::as_ptr)
    }

    /// `mi_arena_size`.
    #[inline]
    fn size(&self) -> usize {
        size_of_slices(self.slice_count)
    }

    /// `mi_arena_slice_start`.
    #[inline]
    pub(crate) fn slice_start(&self, slice_index: usize) -> *mut u8 {
        // `wrapping_add`: a safe offset, with the arena's provenance. Every
        // index this is called with is inside the arena.
        self.start.wrapping_add(size_of_slices(slice_index))
    }

    /// `mi_arena_strictly_contains`.
    #[inline]
    fn strictly_contains(&self, p: *const u8) -> bool {
        p.addr()
            .checked_sub(self.start.addr())
            .is_some_and(|off| off < self.size())
    }

    /// `mi_arena_used_slices`: the slice past the last one in use.
    pub fn used_slices(&self) -> usize {
        self.slices_free
            .bsr_inv()
            .map_or(self.info_slices, |idx| idx + 1)
    }

    /// `_mi_arena_commit`: commit the span, `stat_already_committed` bytes of
    /// which the statistics count already. `Ok(true)` when it is known zero.
    fn commit(span: &Span<'_>, stat_already_committed: usize) -> Result<bool, PrimError> {
        os::os_commit_ex(span, span.len().saturating_sub(stat_already_committed))
    }

    // -----------------------------------------------------------------------
    // Allocation (`arena-alloc.c`)
    // -----------------------------------------------------------------------

    /// `mi_arena_try_claim`: claim `slice_count` free slices whose start
    /// plus `align_offset` is `alignment`-aligned. For a large alignment,
    /// claim extra slices and free the unaligned front and back again.
    fn try_claim(
        &'static self,
        slice_count: usize,
        alignment: usize,
        align_offset: usize,
        tseq: usize,
    ) -> Option<Run> {
        let extra = arena_align_extra_slices(alignment);
        let claim_count = slice_count.checked_add(extra)?;
        let mut slice_index = self.slices_free.try_find_and_clear_n(tseq, claim_count)?;
        if extra > 0 {
            let start = self
                .slice_start(slice_index)
                .addr()
                .wrapping_add(align_offset);
            let front = align_up(start, alignment)
                .map_or(0, |aligned| (aligned - start) >> ARENA_SLICE_SHIFT)
                .min(extra);
            if front > 0 {
                self.slices_free.set_n(slice_index, front);
            }
            if extra > front {
                self.slices_free
                    .set_n(slice_index + front + slice_count, extra - front);
            }
            slice_index += front;
        }
        let run = Run::new(self, slice_index, slice_count);
        if run.is_none() {
            // Not reached: free bits lie inside the arena. Give them back.
            self.slices_free.set_n(slice_index, slice_count);
        }
        run
    }

    /// `mi_arena_try_alloc_at`: claim slices in this arena and bring them to
    /// the commit state asked for.
    fn try_alloc_at(
        &'static self,
        slice_count: usize,
        alignment: usize,
        align_offset: usize,
        commit: bool,
        tseq: usize,
    ) -> Option<Claim> {
        let run = self.try_claim(slice_count, alignment, align_offset, tseq)?;
        let (slice_index, slice_count) = (run.slice_index, run.slice_count);
        let p = run.start();
        let Some(mut memid) = memid_create_arena(self, slice_index, slice_count) else {
            let _ = run.unclaim(); // our own bits: they were clear
            return None;
        };
        memid.is_pinned = self.memid.is_pinned;

        // Set the dirty bits. They are never cleared, so check first to
        // avoid writing to the shared bitmap.
        if self.memid.initially_zero {
            memid.initially_zero = if self.slices_dirty.is_set_n(slice_index, slice_count) {
                false
            } else {
                self.slices_dirty.set_n(slice_index, slice_count).0
            };
        }

        // Set the commit state.
        let already_committed = self.slices_committed.popcount_n(slice_index, slice_count);
        if commit {
            // The range may not be committed as a whole: commit it now.
            if already_committed < slice_count {
                let size = size_of_slices(slice_count);
                let committed = run.range(0, size).map_or(Err(EINVAL as PrimError), |r| {
                    Self::commit(r.span(), size_of_slices(already_committed))
                });
                match committed {
                    Ok(commit_zero) => {
                        if commit_zero {
                            memid.initially_zero = true;
                        }
                    }
                    Err(_) => {
                        // Release the slices; the dirty bits stay, which is
                        // fine.
                        let _ = run.unclaim(); // our own bits: they were clear
                        return None;
                    }
                }
                self.slices_committed.set_n(slice_index, slice_count);
            }
            memid.initially_committed = true;
        } else {
            // No need to commit, but check if it is committed already.
            memid.initially_committed = already_committed == slice_count;
            if !memid.initially_committed {
                // Partly committed: it is committed again in full when
                // used, so count it as not committed at all.
                self.slices_committed.clear_n(slice_index, slice_count);
                crate::stats::main()
                    .committed
                    .decrease(size_of_slices(already_committed));
            }
        }
        Some(Claim {
            p,
            memid,
            backing: Backing::Arena(run),
        })
    }

    /// `mi_arena_page_meta_ensure_committed`: commit the aligned page
    /// metadata array of the area that holds slice `slice_index`, if it is
    /// not yet. True without aligned metadata.
    pub fn ensure_page_meta_committed(&self, slice_index: usize) -> bool {
        if !PAGE_META_IS_ALIGNED {
            return true;
        }
        // The arena start is `PAGE_META_ALIGNMENT`-aligned: areas start at
        // multiples of `PAGE_META_ALIGNED_COUNT` slices.
        let area = slice_index & !(PAGE_META_ALIGNED_COUNT - 1);
        if area >= self.slice_count {
            return false;
        }
        if self.slices_committed.is_set(area) {
            return true;
        }
        let n = page_meta_aligned_array_slices();
        let size = size_of_slices(n);
        // SAFETY: the array lies in the arena: an area starts inside it
        // (checked) and its array slices are never free (`arena_initialize`)
        // nor handed out, so the arena alone holds them, for as long as the
        // arena lives. Concurrent commits of the same array only commit;
        // no one destroys its contents.
        let range = unsafe { Range::from_raw_parts(self.slice_start(area), size) };
        let Some(range) = range else { return false };
        if Self::commit(range.span(), 0).is_err() {
            return false;
        }
        self.slices_committed.set_n(area, n);
        true
    }

    // -----------------------------------------------------------------------
    // Purge
    // -----------------------------------------------------------------------

    /// `mi_arena_purge`: reset or decommit the slices of `run` and update
    /// the commit bitmap. True when they are no longer committed.
    fn purge(&self, run: &Run) -> bool {
        let (slice_index, slice_count) = (run.slice_index, run.slice_count);
        let size = size_of_slices(slice_count);
        let already_committed = self.slices_committed.popcount_n(slice_index, slice_count);
        let all_committed = already_committed == slice_count;
        // No reset of a range that is not committed in full.
        let needs_recommit = run
            .range(0, size)
            .is_some_and(|r| os::os_purge_ex(&r, all_committed, size_of_slices(already_committed)));
        if needs_recommit || !all_committed {
            // Drop partial commit tracking: the range is committed again in
            // full on reuse.
            self.slices_committed.clear_n(slice_index, slice_count);
        }
        needs_recommit
    }

    /// `mi_arena_schedule_purge`: purge `run` now under a zero delay or when
    /// it is large, else mark it and lower the expiries. The caller still
    /// holds the slices.
    fn schedule_purge(&self, run: &Run) {
        let delay = arena_purge_delay();
        if self.memid.is_pinned || delay < 0 {
            return;
        }
        if delay == 0 || size_of_slices(run.slice_count) >= ARENA_PURGE_IMMEDIATE_SIZE {
            let _ = self.purge(run); // the commit bits say what is left
        } else {
            // First the purge bits, then lower the arena's expiry, and if we
            // lowered it, the subprocess's. The read-modify-writes order
            // with the exchanges of `arenas_try_purge` and `try_purge`:
            // either the purger sees our expiry and bits, or we see its
            // reset to 0 and publish our expiry again.
            self.slices_purge.set_n(run.slice_index, run.slice_count);
            let expire = clock_now().saturating_add(delay);
            let prev = self.purge_expire.mini_nonzero(expire);
            if prev == 0 || expire < prev {
                self.subproc.purge_expire.mini_nonzero(expire);
            }
        }
    }

    /// `mi_arena_try_purge_range`: claim the free slices, purge them and
    /// free them again. False when they are in use.
    fn try_purge_range(&'static self, slice_index: usize, slice_count: usize) -> bool {
        if !self.slices_free.try_clear_nc(slice_index, slice_count) {
            return false; // allocated again already
        }
        let Some(run) = Run::new(self, slice_index, slice_count) else {
            // Not reached: purge bits lie inside the arena.
            self.slices_free.set_n(slice_index, slice_count);
            return false;
        };
        let _ = self.purge(&run); // the commit bits say what is left
        let _ = run.unclaim(); // our own bits: they were clear
        true
    }

    /// `mi_arena_try_purge`: purge the scheduled slices once the expiry has
    /// passed, or at once with `force`. True when some were purged. An
    /// expiry not reached yet lowers `pending_expire` to it.
    fn try_purge(&'static self, now: i64, force: bool, pending_expire: &mut i64) -> bool {
        if self.memid.is_pinned {
            return false;
        }
        // Relaxed, as upstream: a stale expiry delays or repeats one pass.
        let expire = self.purge_expire.load(Ordering::Relaxed);
        if expire == 0 {
            return false;
        }
        if !force && expire > now {
            if *pending_expire == 0 || expire < *pending_expire {
                *pending_expire = expire;
            }
            return false;
        }
        // Reset the expiry, ordered with `schedule_purge`: we see the purge
        // bits of any free that saw the old expiry.
        self.purge_expire.swap(0);
        self.subproc.stats.arena_purges.increase(1, false);

        // Visit the purge bits, clearing them as we go (a slice freed
        // meanwhile is purged next time), at least `minslices` at a time so
        // that transparent huge pages stay whole.
        let mut all_purged = true;
        let mut any_purged = false;
        let minslices = slice_count_of_size(os::os_page_size());
        self.slices_purge
            .forall_setc_rangesn(minslices, |slice_index, slice_count| {
                if self.try_purge_range(slice_index, slice_count) {
                    any_purged = true;
                    all_purged = true;
                } else if slice_count > 1 {
                    // Not the whole range: try slice by slice.
                    for i in 0..slice_count {
                        let purged = self.try_purge_range(slice_index + i, 1);
                        any_purged = any_purged || purged;
                        all_purged = all_purged && purged;
                    }
                }
                true
            });
        let _ = all_purged; // upstream computes and does not read it
        any_purged
    }
}

/// `mi_memid_create_arena`. `None` when an index does not fit a memid.
fn memid_create_arena(arena: &Arena, slice_index: usize, slice_count: usize) -> Option<MemId> {
    Some(MemId::create(MemKind::Arena {
        arena_idx: u32::try_from(arena.arena_idx()).ok()?,
        slice_index: u32::try_from(slice_index).ok()?,
        slice_count: u32::try_from(slice_count).ok()?,
    }))
}

/// `mi_arena_align_extra_slices`: the slices to claim beyond the request so
/// that an `alignment`-aligned run lies inside.
const fn arena_align_extra_slices(alignment: usize) -> usize {
    if alignment > ARENA_SLICE_ALIGN {
        (alignment >> ARENA_SLICE_SHIFT) - 1
    } else {
        0
    }
}

/// `mi_arena_purge_delay`: below 0 no purging, 0 purges at once, above 0 a
/// delay in milliseconds. Where purging is no OS call (wasm, a fixed region)
/// nothing is purged, and the code that would do it folds away.
fn arena_purge_delay() -> i64 {
    if !crate::OS_PAGES {
        return -1;
    }
    let delay = crate::options::option_get(crate::options::PURGE_DELAY);
    let mult = crate::options::option_get(crate::options::ARENA_PURGE_MULT);
    if delay < 0 || mult < 0 {
        -1
    } else if delay == 0 || mult == 0 {
        0
    } else {
        delay.checked_mul(mult).unwrap_or(delay)
    }
}

// ---------------------------------------------------------------------------
// Runs of slices and claims
// ---------------------------------------------------------------------------

/// A run of an arena's slices whose `slices_free` bits its holder cleared:
/// the right to destroy their contents (commit, purge) and, once, to free
/// them. Not `Copy`: [`unclaim`](Self::unclaim) consumes it, and the ranges
/// cut from it borrow it.
#[must_use = "a run that is dropped stays in use for the process"]
struct Run {
    arena: &'static Arena,
    slice_index: usize,
    slice_count: usize,
}

impl Run {
    /// The run of `slice_count` slices at `slice_index`, if it is inside
    /// the arena's free slices. The caller has cleared their free bits.
    fn new(arena: &'static Arena, slice_index: usize, slice_count: usize) -> Option<Self> {
        let end = slice_index.checked_add(slice_count)?;
        (slice_count > 0 && slice_index >= arena.info_slices && end <= arena.slice_count).then_some(
            Self {
                arena,
                slice_index,
                slice_count,
            },
        )
    }

    #[inline]
    fn start(&self) -> *mut u8 {
        self.arena.slice_start(self.slice_index)
    }

    #[inline]
    fn size(&self) -> usize {
        size_of_slices(self.slice_count)
    }

    /// The bytes `offset..offset + len` of the run, `len` rounded up to
    /// whole OS pages, as a range whose contents the holder may destroy.
    /// `None` when they are not all in the run.
    fn range(&self, offset: usize, len: usize) -> Option<Range<'_>> {
        let extent = align_up(len, os::os_page_size())?;
        if len == 0 || offset.checked_add(extent)? > self.size() {
            return None;
        }
        let p = self.start().wrapping_add(offset);
        // SAFETY: the bytes lie in the run (checked above), which lies in the
        // arena (`Run::new`), whose memory is one live reservation (an OS
        // mapping or memory the program ceded) until the arena is destroyed.
        // The run's holder cleared the slices' free bits, so no one else
        // uses their contents while the range lives.
        unsafe { Range::from_raw_parts(p, len) }
    }

    /// Set the free bits again: the slices are free for others. False when
    /// one was set already.
    fn unclaim(self) -> bool {
        self.arena
            .slices_free
            .set_n(self.slice_index, self.slice_count)
    }
}

/// Memory [`arenas_alloc_aligned`] handed out, held until
/// [`release`](Self::release) gives it back (`_mi_arenas_free`): a run of
/// arena slices, or an OS mapping. Not `Copy`: the release consumes it, and
/// the ranges its holder commits and purges borrow it.
///
/// Where the claim cannot live as a value (page metadata),
/// [`into_raw_parts`](Self::into_raw_parts) records it and
/// [`from_raw_parts`](Self::from_raw_parts) takes it back.
#[must_use = "a claim that is dropped keeps its memory for the process; release it or record its raw parts"]
pub struct Claim {
    /// What was handed out.
    p: *mut u8,
    /// Its memid; its kind matches the backing.
    memid: MemId,
    backing: Backing,
}

/// What backs a [`Claim`].
enum Backing {
    /// Slices of an arena.
    Arena(Run),
    /// An OS mapping (`p` is inside it, past an `align_offset`).
    Os(Reservation),
}

impl Claim {
    /// Start of the memory.
    #[inline]
    pub fn ptr(&self) -> *mut u8 {
        self.p
    }

    /// Bytes from [`ptr`](Self::ptr) the claim holds: whole slices, or the
    /// rest of the OS mapping.
    #[inline]
    pub fn size(&self) -> usize {
        match &self.backing {
            Backing::Arena(run) => run.size(),
            Backing::Os(r) => (r.base().addr() + r.size()).saturating_sub(self.p.addr()),
        }
    }

    /// Where the memory comes from and its state when handed out.
    #[inline]
    pub fn memid(&self) -> MemId {
        self.memid
    }

    /// The bytes `offset..offset + len` from [`ptr`](Self::ptr), rounded up
    /// to whole OS pages, as a range the holder may commit, decommit, reset
    /// or protect. `None` when they are not all the claim's.
    pub fn range(&mut self, offset: usize, len: usize) -> Option<Range<'_>> {
        let size = self.size();
        match &mut self.backing {
            Backing::Arena(run) => run.range(offset, len),
            Backing::Os(r) => {
                let end = offset.checked_add(align_up(len, os::os_page_size())?)?;
                if end > size {
                    return None;
                }
                r.range(self.p.wrapping_add(offset), len)
            }
        }
    }

    /// Give up the claim for its raw parts: [`ptr`](Self::ptr),
    /// [`size`](Self::size) and [`memid`](Self::memid). The memory stays
    /// claimed; [`from_raw_parts`](Self::from_raw_parts) takes it back.
    pub fn into_raw_parts(self) -> (*mut u8, usize, MemId) {
        let parts = (self.p, self.size(), self.memid);
        match self.backing {
            // The memid records the slices.
            Backing::Arena(_run) => {}
            // The memid records the mapping.
            Backing::Os(r) => {
                let _ = r.into_raw_parts();
            }
        }
        parts
    }

    /// Take back the claim whose raw parts
    /// [`into_raw_parts`](Self::into_raw_parts) gave out, from `subproc`.
    /// Parts that do not match their arena (no such arena, slices outside
    /// it or free already, a size or pointer that is not the slices') are
    /// reported and give `None`, as a null `p`, a zero `size` and a memid of
    /// memory that needs no free do.
    ///
    /// # Safety
    /// The parts are those of one claim made in `subproc` that is not
    /// released, and the claim is not taken back twice.
    pub unsafe fn from_raw_parts(
        subproc: &Subproc,
        p: *mut u8,
        size: usize,
        memid: MemId,
    ) -> Option<Self> {
        if p.is_null() || size == 0 {
            return None;
        }
        match memid.kind {
            MemKind::Os {
                base,
                size: os_size,
                ..
            } => {
                if p.addr().checked_sub(base.addr())? >= os_size {
                    return None;
                }
                // SAFETY: the memid records the mapping that
                // `os_alloc_aligned_at_offset` made for this claim, which the
                // caller takes back once.
                let r = unsafe { Reservation::from_raw_parts(base, os_size) }?;
                Some(Self {
                    p,
                    memid,
                    backing: Backing::Os(r),
                })
            }
            MemKind::Arena {
                arena_idx,
                slice_index,
                slice_count,
            } => {
                let Some(arena) = subproc.arena_from_index(arena_idx as usize) else {
                    crate::options::error_message(EINVAL, "trying to free from an invalid arena\n");
                    return None;
                };
                let run = Run::new(arena, slice_index as usize, slice_count as usize)
                    .filter(|run| run.size() == size && run.start() == p);
                let Some(run) = run else {
                    crate::options::error_message(
                        EINVAL,
                        "trying to free from an invalid arena block\n",
                    );
                    return None;
                };
                // Checked before the release touches the slices, which may be
                // another owner's when they are free already.
                if !arena
                    .slices_free
                    .is_clear_n(run.slice_index, run.slice_count)
                {
                    crate::options::error_message(
                        EAGAIN,
                        "trying to free an already freed arena block\n",
                    );
                    // The bits are not ours to set: the run goes unused.
                    return None;
                }
                Some(Self {
                    p,
                    memid,
                    backing: Backing::Arena(run),
                })
            }
            MemKind::None | MemKind::External { .. } | MemKind::Static { .. } => None,
        }
    }

    /// `_mi_arenas_free`: give the memory back. Arena slices are scheduled
    /// for a purge and made available again; an OS mapping is released.
    pub fn release(self) {
        match self.backing {
            Backing::Os(r) => os_free(r, self.memid.os_committed()),
            Backing::Arena(run) => {
                let arena = run.arena;
                // Potentially decommit.
                if !arena.memid.is_pinned {
                    arena.schedule_purge(&run);
                }
                // And make the slices available to others again.
                if !run.unclaim() {
                    crate::options::error_message(
                        EAGAIN,
                        "trying to free an already freed arena block\n",
                    );
                }
            }
        }
        // Upstream purges expired ranges here only under
        // `MI_ARENA_PURGE_ON_FREE`, which is off.
    }
}

/// `_mi_arenas_free` on raw parts: [`Claim::from_raw_parts`], then
/// [`Claim::release`].
///
/// # Safety
/// As [`Claim::from_raw_parts`].
pub unsafe fn arenas_free(subproc: &Subproc, p: *mut u8, size: usize, memid: MemId) {
    // SAFETY: the caller's contract is `from_raw_parts`'s.
    if let Some(claim) = unsafe { Claim::from_raw_parts(subproc, p, size, memid) } {
        claim.release();
    }
}

// ---------------------------------------------------------------------------
// Arena allocation
// ---------------------------------------------------------------------------

/// `mi_arena_is_suitable_ex`, NUMA ignored.
fn arena_is_suitable_ex(arena: &Arena, req_arena: Option<&Arena>, allow_pinned: bool) -> bool {
    (allow_pinned || !arena.memid.is_pinned) && arena_is_suitable(Some(arena), req_arena)
}

/// `mi_arena_start_idx` of a program with one heap: threads start their
/// search at different arenas.
fn arena_start_idx(tseq: usize, arena_cycle: usize) -> usize {
    if arena_cycle <= 1 {
        0
    } else {
        small_mod(tseq, arena_cycle)
    }
}

/// `mi_forall_suitable_arenas` with `mi_forall_arenas`: `visit` the arenas
/// a request for `req_arena` may use, the ones below the last first, from
/// the thread's start, until it returns a value. NUMA is ignored.
pub(crate) fn forall_suitable_arenas<R>(
    subproc: &Subproc,
    req_arena: Option<&'static Arena>,
    tseq: usize,
    allow_pinned: bool,
    mut visit: impl FnMut(&'static Arena) -> Option<R>,
) -> Option<R> {
    let arena_count = subproc.arenas_get_count();
    // First the arenas below the last one.
    let arena_cycle = arena_count.saturating_sub(1);
    let start = match req_arena {
        None => arena_start_idx(tseq, arena_cycle),
        Some(r) => r.arena_idx().min(arena_count),
    };
    for i in 0..arena_count {
        let idx = if i < arena_cycle {
            // Rotate through the cycle.
            let j = i + start;
            if j >= arena_cycle { j - arena_cycle } else { j }
        } else {
            i // the arenas after the cycle
        };
        let Some(arena) = subproc.arena_from_index(idx) else {
            continue;
        };
        if req_arena.is_some_and(|r| !ptr::eq(arena, r)) {
            continue; // only the requested arena
        }
        if !arena_is_suitable_ex(arena, req_arena, allow_pinned) {
            continue;
        }
        if let Some(r) = visit(arena) {
            return Some(r);
        }
    }
    None
}

/// `mi_arenas_try_find_free`: claim slices in the arenas.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "mirrors upstream's signature"
)]
fn arenas_try_find_free(
    subproc: &Subproc,
    slice_count: usize,
    alignment: usize,
    align_offset: usize,
    commit: bool,
    allow_large: bool,
    req_arena: Option<&'static Arena>,
    tseq: usize,
) -> Option<Claim> {
    forall_suitable_arenas(subproc, req_arena, tseq, allow_large, |arena| {
        arena.try_alloc_at(slice_count, alignment, align_offset, commit, tseq)
    })
}

/// `_mi_arenas_try_alloc`: claim `slice_count` slices whose start plus
/// `align_offset` is `alignment`-aligned, in the arenas a request for
/// `req_arena` may use, reserving a fresh arena when none has room (and no
/// specific arena was asked for). `alignment` is a power of two and
/// `align_offset` a whole number of slices, else `None`.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "mirrors upstream's signature"
)]
pub fn arenas_try_alloc(
    subproc: &'static Subproc,
    slice_count: usize,
    alignment: usize,
    align_offset: usize,
    commit: bool,
    allow_large: bool,
    req_arena: Option<&'static Arena>,
    tseq: usize,
) -> Option<Claim> {
    if slice_count == 0
        || !alignment.is_power_of_two()
        || align_offset & (ARENA_SLICE_SIZE - 1) != 0
    {
        return None;
    }
    // Not too large, with the extra slices of a large alignment.
    let claim_count = slice_count.checked_add(arena_align_extra_slices(alignment))?;
    if claim_count.checked_mul(ARENA_SLICE_SIZE)? > ARENA_MAX_SIZE {
        return None;
    }

    // Free slices in the arenas?
    let find = || {
        arenas_try_find_free(
            subproc,
            slice_count,
            alignment,
            align_offset,
            commit,
            allow_large,
            req_arena,
            tseq,
        )
    };
    if let Some(claim) = find() {
        return Some(claim);
    }
    // Was a specific arena asked for?
    if req_arena.is_some() {
        return None;
    }
    // No arenas if OS allocation is disallowed.
    if crate::options::option_is_enabled(crate::options::DISALLOW_OS_ALLOC) {
        return None;
    }
    // Reserve a fresh arena, one thread at a time.
    let arena_count = subproc.arenas_get_count();
    {
        let _lock = SpinGuard::lock(&subproc.arena_reserve_lock);
        if arena_count == subproc.arenas_get_count() {
            // The first to take the lock: reserve. Failing is fine, the
            // search below fails too.
            let _ = arena_reserve(subproc, size_of_slices(claim_count), allow_large);
        }
        // Else another thread reserved an arena.
    }
    // Try once more, in the new arena.
    find()
}

/// `_mi_arenas_alloc_aligned`: `size` bytes aligned to `alignment` (at
/// `align_offset` bytes in), from an arena when the request suits one, else
/// from the OS. With `commit` the memory is committed. A request for
/// `req_arena` gets memory from that arena only.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "mirrors upstream's signature"
)]
pub fn arenas_alloc_aligned(
    subproc: &'static Subproc,
    size: usize,
    alignment: usize,
    align_offset: usize,
    commit: bool,
    allow_large: bool,
    req_arena: Option<&'static Arena>,
    tseq: usize,
) -> Option<Claim> {
    if size == 0 || !alignment.is_power_of_two() {
        return None;
    }
    // An arena, if arenas are allowed, the size is neither too small nor too
    // large, and the alignment is a slice's at most.
    if !crate::options::option_is_enabled(crate::options::DISALLOW_ARENA_ALLOC)
        && size >= ARENA_MIN_OBJ_SIZE
        && size <= arena_max_object_size()
        && alignment <= ARENA_SLICE_ALIGN
        && align_offset == 0
    {
        let slice_count = slice_count_of_size(size);
        if let Some(claim) = arenas_try_alloc(
            subproc,
            slice_count,
            alignment,
            0,
            commit,
            allow_large,
            req_arena,
            tseq,
        ) {
            return Some(claim);
        }
    }
    // Fall back to the OS.
    arena_os_alloc_aligned(
        size,
        alignment,
        align_offset,
        commit,
        allow_large,
        req_arena,
    )
}

/// `_mi_arenas_alloc`: slice-aligned.
pub fn arenas_alloc(
    subproc: &'static Subproc,
    size: usize,
    commit: bool,
    allow_large: bool,
    req_arena: Option<&'static Arena>,
    tseq: usize,
) -> Option<Claim> {
    arenas_alloc_aligned(
        subproc,
        size,
        ARENA_SLICE_SIZE,
        0,
        commit,
        allow_large,
        req_arena,
        tseq,
    )
}

/// `_mi_arena_os_alloc_aligned`: from the OS, unless OS allocation is
/// disallowed or a specific arena was asked for (`ENOMEM`).
pub(crate) fn arena_os_alloc_aligned(
    size: usize,
    alignment: usize,
    align_offset: usize,
    commit: bool,
    allow_large: bool,
    req_arena: Option<&Arena>,
) -> Option<Claim> {
    if crate::options::option_is_enabled(crate::options::DISALLOW_OS_ALLOC) || req_arena.is_some() {
        crate::prim::set_errno(ENOMEM);
        return None;
    }
    os_alloc_aligned_at_offset(size, alignment, align_offset, commit, allow_large)
}

/// `_mi_os_alloc_aligned_at_offset` (and `_mi_os_alloc_aligned` at offset
/// 0): `size` bytes whose address plus `offset` is `alignment`-aligned,
/// overallocating by the offset's remainder.
fn os_alloc_aligned_at_offset(
    size: usize,
    alignment: usize,
    offset: usize,
    commit: bool,
    allow_large: bool,
) -> Option<Claim> {
    if offset > size || !alignment.is_power_of_two() {
        return None;
    }
    let alignment = alignment.max(os::os_page_size());
    let extra = if offset == 0 {
        0
    } else {
        align_up(offset, alignment)? - offset
    };
    let oversize = os::os_good_alloc_size(size.checked_add(extra)?);
    let mut r = os::os_alloc_aligned(oversize, alignment, commit, allow_large).ok()?;
    let mut memid = MemId::create_os(
        r.base(),
        r.size(),
        if commit { r.size() } else { 0 },
        r.is_zero(),
        r.is_large(),
    );
    // Decommit the overallocation at the start. If the OS refuses it stays
    // committed, which costs memory and nothing else.
    let page = os::os_page_size();
    if commit && extra >= page {
        let decommit_size = extra & !(page - 1);
        let base = r.base();
        if let Some(head) = r.range(base, decommit_size)
            && os::os_decommit(&head) == Ok(true)
        {
            memid.os_set_committed(memid.os_committed() - decommit_size);
        }
    }
    let p = r.base().wrapping_add(extra);
    Some(Claim {
        p,
        memid,
        backing: Backing::Os(r),
    })
}

/// `_mi_os_free_ex`: release a mapping of which `committed` bytes are
/// counted as committed. Where the OS cannot take memory back (wasm), the
/// mapping stays, as upstream's.
fn os_free(block: Reservation, committed: usize) {
    let stats = crate::stats::main();
    stats.committed.decrease(committed);
    stats.reserved.decrease(block.size());
    // A mapping the OS will not release stays mapped; there is nothing to
    // undo (upstream warns and goes on).
    let _ = block.release();
}

// ---------------------------------------------------------------------------
// Purge (`arena-alloc.c`)
// ---------------------------------------------------------------------------

/// `mi_arenas_try_purge`: purge the arenas whose expiry has passed, a
/// quarter of them plus one unless `visit_all`; with `force`, whatever the
/// expiry.
fn arenas_try_purge(subproc: &Subproc, force: bool, visit_all: bool, tseq: usize) {
    arenas_try_purge_at(subproc, force, visit_all, tseq, clock_now());
}

/// [`arenas_try_purge`] at the time `now`.
fn arenas_try_purge_at(subproc: &Subproc, force: bool, visit_all: bool, tseq: usize, now: i64) {
    // Called often: run only when needed.
    let delay = arena_purge_delay();
    if delay <= 0 {
        return; // nothing is scheduled
    }
    // Does any arena need purging? `Acquire`: pairs with the expiry a free
    // published after its purge bits.
    let arenas_expire = subproc.purge_expire.load(Ordering::Acquire);
    if !visit_all && !force && (arenas_expire == 0 || arenas_expire > now) {
        return;
    }
    // One thread purges at a time; the others skip the pass.
    let Some(_guard) = SpinGuard::try_lock(&subproc.purge_guard) else {
        return;
    };
    // Reset the expiry, ordered with `schedule_purge`: a free that saw the
    // old one has its arena's expiry visible to us; a later free publishes
    // its expiry again.
    subproc.purge_expire.swap(0);
    let mut pending_expire = 0; // earliest expiry of the arenas not purged
    let max_arena = subproc.arenas_get_count();
    let arena_start = small_mod(tseq, max_arena);
    let mut max_purge_count = if visit_all {
        max_arena
    } else {
        (max_arena >> 2) + 1
    };
    for k in 0..max_arena {
        let mut i = k + arena_start;
        if i >= max_arena {
            i -= max_arena;
        }
        let Some(arena) = subproc.arena_from_index(i) else {
            continue;
        };
        if arena.try_purge(now, force, &mut pending_expire) {
            if max_purge_count <= 1 {
                pending_expire = now; // not all visited: go on next time
                break;
            }
            max_purge_count -= 1;
        }
    }
    // Publish the earliest pending expiry again.
    if pending_expire != 0 {
        subproc.purge_expire.mini_nonzero(pending_expire);
    }
}

/// `_mi_arenas_collect`: purge the arenas of `subproc`; with `force_purge`
/// also the ranges whose expiry has not passed. `tseq` spreads the threads
/// over the arenas.
pub fn arenas_collect(subproc: &Subproc, force_purge: bool, visit_all: bool, tseq: usize) {
    arenas_try_purge(subproc, force_purge, visit_all, tseq);
}

/// `mi_arenas_purge`: purge everything that can be, now.
pub fn arenas_purge(subproc: &Subproc) {
    arenas_try_purge(subproc, true, true, 0);
}

// ---------------------------------------------------------------------------
// Reserve, add and manage arenas (`arena.c`)
// ---------------------------------------------------------------------------

/// `_mi_arena_reserve`: reserve a fresh arena that holds `req_size` bytes,
/// sized by the `arena_reserve` option, doubled every 8 arenas, within
/// [`ARENA_MIN_SIZE`] and [`ARENA_MAX_SIZE`]. Falls back to a smaller arena
/// when the OS refuses.
pub fn arena_reserve(
    subproc: &'static Subproc,
    req_size: usize,
    allow_large: bool,
) -> Option<ArenaId> {
    let arena_count = subproc.arenas_get_count();
    if arena_count > MAX_ARENAS - 4 {
        return None;
    }
    let mut arena_reserve = crate::options::option_get_size(crate::options::ARENA_RESERVE);
    if arena_reserve == 0 {
        return None;
    }
    if !OS_HAS_VIRTUAL_RESERVE {
        // Conservative where reserving is committing (wasm).
        arena_reserve >>= 2;
    }
    arena_reserve = align_up(arena_reserve, ARENA_SLICE_SIZE).unwrap_or(ARENA_MAX_SIZE);
    if (1..=128).contains(&arena_count) {
        // Scale up exponentially every 8 arenas.
        let multiplier = 1usize << (arena_count >> 3).min(16);
        if let Some(reserve) = multiplier.checked_mul(arena_reserve) {
            arena_reserve = reserve;
        }
    }
    // Room for the request beside the arena's info.
    let req_size = GEOMETRY.reserve_for(req_size, os::os_page_size())?;
    arena_reserve = arena_reserve
        .max(req_size)
        .clamp(ARENA_MIN_SIZE, ARENA_MAX_SIZE);
    if arena_reserve < req_size {
        return None; // cannot hold the request
    }
    // Commit eagerly?
    let arena_commit = match crate::options::option_get(crate::options::ARENA_EAGER_COMMIT) {
        2 => {
            os::os_has_overcommit()
                || crate::options::option_is_enabled(crate::options::ALLOW_LARGE_OS_PAGES)
        }
        1 => true,
        _ => false,
    };
    match reserve_os_memory_ex2(subproc, arena_reserve, arena_commit, allow_large, false, -1) {
        Ok(id) => Some(id),
        Err(_) => {
            // Try a smaller arena.
            if arena_reserve > SMALL_ARENA_RESERVE && SMALL_ARENA_RESERVE > req_size {
                reserve_os_memory_ex2(
                    subproc,
                    SMALL_ARENA_RESERVE,
                    arena_commit,
                    allow_large,
                    false,
                    -1,
                )
                .ok()
            } else {
                None
            }
        }
    }
}

/// `mi_arena_contains`: is `p` inside the arena `arena_id`?
pub fn arena_contains(subproc: &Subproc, arena_id: ArenaId, p: *const u8) -> bool {
    arena_from_id(subproc, arena_id).is_some_and(|a| a.strictly_contains(p))
}

/// `mi_arena_area`: the start and size of the arena `arena_id`.
pub fn arena_area(subproc: &Subproc, arena_id: ArenaId) -> Option<(*mut u8, usize)> {
    arena_from_id(subproc, arena_id).map(|a| (a.start, a.size()))
}

/// `_mi_arenas_unsafe_destroy_all` (`mi_arenas_unsafe_destroy`): clear every
/// slot of `subproc` and give the memory of each arena reserved from the OS
/// back, whatever still lies in it. Memory the program ceded stays.
///
/// # Safety
/// No thread uses an arena of `subproc`, a claim or memory from one, or an
/// arena reference from it, during or after the call (`destroy_on_exit`).
pub unsafe fn arenas_unsafe_destroy_all(subproc: &Subproc) {
    let arena_count = subproc.arenas_get_count();
    for i in 0..arena_count {
        let Some(arena) = subproc.arena_from_index(i) else {
            continue;
        };
        let memid = arena.memid;
        if let Some(slot) = subproc.arenas.get(i) {
            // Release: as the store that published the slot.
            slot.store(ptr::null_mut(), Ordering::Release);
        }
        if let MemKind::Os { base, size, .. } = memid.kind {
            let committed = memid.os_committed();
            // SAFETY: the mapping `reserve_os_memory_ex2` made for this
            // arena and recorded in its memid, released once: no slot names
            // the arena any more, and the caller vouches that nothing in it
            // (the descriptor included) is used again.
            if let Some(block) = unsafe { Reservation::from_raw_parts(base, size) } {
                os_free(block, committed);
            }
        }
    }
    // Lower the count; fine if an arena was added meanwhile.
    let _ =
        subproc
            .arena_count
            .compare_exchange(arena_count, 0, Ordering::AcqRel, Ordering::Relaxed);
}

/// `mi_arenas_add`: publish `arena` in a free slot of `subproc`, or a new
/// one. `None` when the table is full.
fn arenas_add(subproc: &Subproc, arena: &'static Arena) -> Option<usize> {
    let p = ptr::from_ref(arena).cast_mut();
    let publish = |i: usize| -> bool {
        let Some(slot) = subproc.arenas.get(i) else {
            return false;
        };
        // Relaxed: the `Release` CAS below publishes it.
        arena.arena_idx.store(i, Ordering::Relaxed);
        slot.compare_exchange(ptr::null_mut(), p, Ordering::Release, Ordering::Relaxed)
            .is_ok()
    };
    // A slot a destroyed arena left?
    let mut count = subproc.arenas_get_count();
    if let Some(i) = (0..count).find(|&i| subproc.arena_from_index(i).is_none() && publish(i)) {
        return Some(i);
    }
    // Else a fresh slot.
    while count < MAX_ARENAS {
        match subproc.arena_count.compare_exchange(
            count,
            count + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                if publish(count) {
                    subproc.stats.arena_count.increase(1, false);
                    return Some(count);
                }
            }
            Err(c) => count = c,
        }
    }
    None
}

/// The bitmaps an arena's info slices hold.
struct ArenaMaps {
    slices_free: &'static Bbitmap,
    slices_committed: &'static Bitmap,
    slices_dirty: &'static Bitmap,
    slices_purge: &'static Bitmap,
    pages_main: ArenaPages,
    /// The `pages_meta` array (zeroed), or null.
    pages_meta: *mut Page,
}

/// Lay an arena's metadata out from `start`: zero the `meta_size` bytes at
/// `start + meta_offset` if `zero`, view the bitmaps of `layout` in them,
/// and write the descriptor `build` makes of those at its offset.
///
/// # Safety
/// `start` is aligned to [`BCHUNK_SIZE`]. `[start + meta_offset, start +
/// meta_offset + meta_size)` is committed, writable memory of a live
/// reservation that the caller owns exclusively and gives up to the arena
/// until `arenas_unsafe_destroy_all`; it reads as zeros unless `zero`.
/// `meta_offset <= layout.info` and `layout.end <= meta_offset + meta_size`.
unsafe fn arena_meta_init(
    start: *mut u8,
    meta_offset: usize,
    meta_size: usize,
    zero: bool,
    layout: &MetaLayout,
    build: impl FnOnce(ArenaMaps) -> Arena,
) -> &'static Arena {
    let bitmap = |offset: usize| -> *const Bitmap {
        ptr::slice_from_raw_parts(start.wrapping_add(offset).cast::<Bchunk>(), layout.chunks)
            as *const Bitmap
    };
    let free = ptr::slice_from_raw_parts(
        start.wrapping_add(layout.free).cast::<Bchunk>(),
        layout.chunks,
    ) as *const Bbitmap;
    // SAFETY: the bytes are the caller's alone, committed and writable
    // (contract), so zeroing them races nothing. The descriptor and each
    // bitmap lie inside them (`meta_offset <= layout.info`, `layout.end <=
    // meta_offset + meta_size`), at an offset that is a multiple of
    // `BCHUNK_SIZE` from an address aligned to it, so aligned; the layout
    // keeps the bitmaps and the descriptor apart. A bitmap is atomics only,
    // valid for every bit pattern and shared through `&`; the zero bytes
    // are an empty bitmap with no chunk in use, as `init` expects. The
    // descriptor slot is aligned (`align_of::<Arena>() <= BCHUNK_SIZE`) and
    // written before the reference to it is formed; `pages_meta` is only a
    // pointer to the zeroed array past the bitmaps. The memory lives until
    // `arenas_unsafe_destroy_all`, whose caller vouches nothing uses it
    // after, hence `'static`.
    unsafe {
        if zero {
            ptr::write_bytes(start.wrapping_add(meta_offset), 0, meta_size);
        }
        let maps = ArenaMaps {
            slices_free: &*free,
            slices_committed: &*bitmap(layout.committed),
            slices_dirty: &*bitmap(layout.dirty),
            slices_purge: &*bitmap(layout.purge),
            pages_main: ArenaPages {
                pages: &*bitmap(layout.pages),
                pages_abandoned: core::array::from_fn(|i| {
                    &*bitmap(layout.abandoned + i * layout.map_size)
                }),
            },
            pages_meta: if ARENA_PAGES_META {
                start.wrapping_add(layout.pages_meta).cast::<Page>()
            } else {
                ptr::null_mut()
            },
        };
        let slot = start.wrapping_add(layout.info).cast::<Arena>();
        slot.write(build(maps));
        &*slot
    }
}

/// `mi_arena_initialize`: make the `slice_count` slices at `start`, inside
/// `area`, an arena of `subproc` and publish it. The area comes back when
/// no arena could be made of it.
fn arena_initialize(
    subproc: &'static Subproc,
    mut area: Reservation,
    start: *mut u8,
    slice_count: usize,
    numa_node: i32,
    exclusive: bool,
    memid: MemId,
) -> Result<&'static Arena, Reservation> {
    if slice_count > BITMAP_MAX_BIT_COUNT {
        crate::options::warning_message(
            "rs_alloc: warning: cannot use OS memory since it is too large\n",
        );
        return Err(area);
    }
    let info_slices = GEOMETRY.info_slices(slice_count, os::os_page_size());
    if slice_count < info_slices + 1 {
        crate::options::warning_message(
            "rs_alloc: warning: cannot use OS memory since it is not large enough\n",
        );
        return Err(area);
    }
    // The metadata lies between the leading guard slice and the guard page
    // that ends the info slices (under `secure`).
    let meta_offset = size_of_slices(GEOMETRY.guard_slices());
    let guard_size = if GEOMETRY.guard_slices() > 0 {
        os_secure_guard_page_size()
    } else {
        0
    };
    let meta_start = start.wrapping_add(meta_offset);
    let meta_size = size_of_slices(info_slices)
        .saturating_sub(meta_offset)
        .saturating_sub(guard_size);
    // Commit the metadata if needed, leaving the guards decommitted (and
    // check it lies in the area); else guard it.
    let meta_ok = area
        .range(meta_start, meta_size)
        .is_some_and(|r| memid.initially_committed || os::os_commit(r.span()).is_ok());
    if !meta_ok {
        crate::options::warning_message(
            "rs_alloc: warning: unable to commit meta-data for OS memory\n",
        );
        return Err(area);
    }
    if guard_size > 0 && memid.initially_committed && !memid.is_pinned {
        // `_mi_os_secure_guard_pages_set_around`; as upstream, the arena is
        // made even if the OS refuses (reported).
        for guard in os_secure_guard_pages_around(meta_start, meta_size) {
            os_secure_guard_page_set_at(area.range(guard, guard_size), memid);
        }
    }
    let layout = MetaLayout::new(slice_count, GEOMETRY.info_offset());
    if layout.end > meta_offset + meta_size
        || layout.info < meta_offset
        || !start.addr().is_multiple_of(BCHUNK_SIZE)
    {
        return Err(area); // not reached: the info slices hold the layout
    }
    let numa_node = if numa_node < 0 { -1 } else { numa_node };
    // SAFETY: `[meta_start, meta_start + meta_size)` lies in `area` (cut
    // above) and is committed: initially, or by the commit above; the guard
    // pages are outside it. The area is ours alone: fresh from the OS or
    // ceded by the program, and no arena of it is published yet; it is given
    // up to the arena below, or comes back to the caller with no reference
    // into it left. It reads as zeros when the memid says so, else it is
    // zeroed. `start` is aligned to a slice, a multiple of `BCHUNK_SIZE`,
    // and the layout lies inside the metadata (checked).
    let new_arena = unsafe {
        arena_meta_init(
            start,
            meta_offset,
            meta_size,
            !memid.initially_zero,
            &layout,
            |maps| Arena {
                memid,
                subproc,
                arena_idx: AtomicUsize::new(0),
                start,
                slice_count,
                info_slices,
                numa_node,
                is_exclusive: exclusive,
                purge_expire: AtomicMsecs::new(),
                slices_free: maps.slices_free,
                slices_committed: maps.slices_committed,
                slices_dirty: maps.slices_dirty,
                slices_purge: maps.slices_purge,
                pages_main: maps.pages_main,
                pages_meta: maps.pages_meta,
            },
        )
    };
    // Initialise the bitmaps over the zeroed memory.
    new_arena.slices_free.init(slice_count, true);
    new_arena.slices_committed.init(slice_count, true);
    new_arena.slices_dirty.init(slice_count, true);
    new_arena.slices_purge.init(slice_count, true);
    // The abandoned maps stay uninitialised (no chunk in use) until their
    // first abandonment (`Bitmap::ensure_init`).
    new_arena.pages_main.pages.init(slice_count, true);
    // The free slices are those past the info, and past the page metadata
    // array of each later aligned area.
    if PAGE_META_IS_ALIGNED {
        let mut i = 0;
        while i < slice_count {
            let meta = if i == 0 {
                info_slices
            } else {
                page_meta_aligned_array_slices()
            };
            let first = i + meta;
            if first < slice_count {
                let count = (PAGE_META_ALIGNED_COUNT - meta).min(slice_count - first);
                new_arena.slices_free.unsafe_set_n(first, count);
            }
            i += PAGE_META_ALIGNED_COUNT;
        }
    } else {
        new_arena
            .slices_free
            .unsafe_set_n(info_slices, slice_count - info_slices);
    }
    if memid.initially_committed {
        new_arena.slices_committed.unsafe_set_n(0, slice_count);
    } else if PAGE_META_IS_ALIGNED {
        // The first area's array was committed with the info.
        new_arena
            .slices_committed
            .unsafe_set_n(0, page_meta_aligned_array_slices());
    }
    if !memid.initially_zero {
        new_arena.slices_dirty.unsafe_set_n(0, slice_count);
    }
    if arenas_add(subproc, new_arena).is_none() {
        return Err(area);
    }
    // The memid records the area; the arena holds it from now on.
    let _ = area.into_raw_parts();
    Ok(new_arena)
}

/// `mi_manage_os_memory_ex2`: make `area` (`size` bytes at `start`) an
/// arena, from its first [`ARENA_ALIGNMENT`] boundary on. The area comes
/// back when no arena could be made of it. An area above [`ARENA_MAX_SIZE`]
/// is used up to it (upstream adds sub-arenas).
#[allow(clippy::too_many_arguments, reason = "mirrors upstream's signature")]
fn manage_os_memory_ex2(
    subproc: &'static Subproc,
    area: Reservation,
    start: *mut u8,
    size: usize,
    numa_node: i32,
    exclusive: bool,
    memid: MemId,
) -> Result<ArenaId, Reservation> {
    if start.is_null() {
        return Err(area);
    }
    // Align the start.
    let diff = start.addr().wrapping_neg() & (ARENA_ALIGNMENT - 1);
    if diff >= size || size - diff < ARENA_SLICE_SIZE {
        crate::options::warning_message(
            "rs_alloc: warning: after alignment, the size of the arena becomes too small\n",
        );
        return Err(area);
    }
    let start = start.wrapping_add(diff);
    let size = size - diff;
    let slice_count = GEOMETRY.usable_slices(size);
    if slice_count < GEOMETRY.min_slices() {
        crate::options::warning_message(
            "rs_alloc: warning: cannot use OS memory since it is not large enough\n",
        );
        return Err(area);
    }
    let slice_count = slice_count.min(BITMAP_MAX_BIT_COUNT);
    arena_initialize(
        subproc,
        area,
        start,
        slice_count,
        numa_node,
        exclusive,
        memid,
    )
    .map(arena_id_from_arena)
}

/// `mi_reserve_os_memory_ex2`: reserve `size` bytes of OS memory, rounded
/// up to whole slices, as an arena for `numa_node` (-1: any). With `commit`
/// it is committed up front, else slice by slice as it is claimed. `Err`
/// holds the errno.
fn reserve_os_memory_ex2(
    subproc: &'static Subproc,
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
    numa_node: i32,
) -> Result<ArenaId, i32> {
    let size = if size <= MAX_ALLOC_SIZE {
        align_up(size, ARENA_SLICE_SIZE).unwrap_or(usize::MAX)
    } else {
        size
    };
    if size > MAX_ALLOC_SIZE {
        crate::options::error_message(EOVERFLOW, "memory reservation request is too large\n");
        return Err(ENOMEM);
    }
    if size == 0 {
        return Err(ENOMEM);
    }
    let r = os::os_alloc_aligned(size, ARENA_ALIGNMENT, commit, allow_large).map_err(|_| ENOMEM)?;
    let memid = MemId::create_os(
        r.base(),
        r.size(),
        if commit { r.size() } else { 0 },
        r.is_zero(),
        r.is_large(),
    );
    let (start, rsize) = (r.base(), r.size());
    match manage_os_memory_ex2(subproc, r, start, rsize, numa_node, exclusive, memid) {
        Ok(id) => {
            crate::options::verbose_message(format_args!(
                "reserved {} KiB memory{}\n",
                size.div_ceil(1024),
                if memid.is_pinned {
                    " (in large os pages)"
                } else {
                    ""
                }
            ));
            Ok(id)
        }
        Err(r) => {
            os_free(r, memid.os_committed());
            crate::options::verbose_message(format_args!(
                "failed to reserve {} KiB memory\n",
                size.div_ceil(1024)
            ));
            Err(ENOMEM)
        }
    }
}

/// `mi_reserve_os_memory_ex`: reserve `size` bytes of OS memory as an arena
/// of `subproc`, exclusive or not. `Err` holds the errno.
pub fn reserve_os_memory_ex(
    subproc: &'static Subproc,
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
) -> Result<ArenaId, i32> {
    reserve_os_memory_ex2(subproc, size, commit, allow_large, exclusive, -1)
}

/// `mi_reserve_os_memory`.
pub fn reserve_os_memory(
    subproc: &'static Subproc,
    size: usize,
    commit: bool,
    allow_large: bool,
) -> Result<ArenaId, i32> {
    reserve_os_memory_ex(subproc, size, commit, allow_large, false)
}

/// `mi_manage_os_memory_ex`: make memory the caller provides an arena of
/// `subproc`. It is never freed here. Memory that meets an arena already,
/// or that the OS does not know as mapped, is refused.
///
/// # Safety
/// `[start, start + size)` is mapped memory that its owner cedes to the
/// allocator for the rest of the process, from this call on and whether or
/// not an arena is made of it: nothing else reads, writes, unmaps or
/// remaps it. With `is_committed`, the whole range is committed; with
/// `is_zero`, it reads as zeros.
#[allow(clippy::result_unit_err, reason = "upstream returns a bool")]
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "mirrors mi_manage_os_memory_ex"
)]
pub unsafe fn manage_os_memory_ex(
    subproc: &'static Subproc,
    start: *mut u8,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: i32,
    exclusive: bool,
) -> Result<ArenaId, ()> {
    if start.is_null() || size == 0 {
        return Err(());
    }
    let end = start.addr().checked_add(size).ok_or(())?;
    let meets_an_arena = (0..subproc.arenas_get_count())
        .filter_map(|i| subproc.arena_from_index(i))
        .any(|a| a.start.addr() < end && start.addr() < a.start.addr() + a.size());
    if meets_an_arena || (crate::OS_PAGES && !os::range_is_reserved(start, size)) {
        return Err(());
    }
    let mut memid = MemId::create(MemKind::External { base: start, size });
    memid.initially_committed = is_committed;
    memid.initially_zero = is_zero;
    memid.is_pinned = is_pinned;
    // SAFETY: the caller cedes the range for good (contract).
    let area = unsafe { Reservation::external(start, size) }.ok_or(())?;
    manage_os_memory_ex2(subproc, area, start, size, numa_node, exclusive, memid).map_err(|_| ())
}

/// `mi_manage_os_memory`: not exclusive.
///
/// # Safety
/// As [`manage_os_memory_ex`].
#[allow(clippy::result_unit_err, reason = "upstream returns a bool")]
#[allow(
    clippy::fn_params_excessive_bools,
    reason = "mirrors mi_manage_os_memory"
)]
pub unsafe fn manage_os_memory(
    subproc: &'static Subproc,
    start: *mut u8,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: i32,
) -> Result<ArenaId, ()> {
    // SAFETY: the caller's contract is `manage_os_memory_ex`'s.
    unsafe {
        manage_os_memory_ex(
            subproc,
            start,
            size,
            is_committed,
            is_pinned,
            is_zero,
            numa_node,
            false,
        )
    }
}

// ---------------------------------------------------------------------------
// Huge OS pages (`arena.c`)
// ---------------------------------------------------------------------------

/// `MI_HUGE_OS_PAGE_SIZE`: what a huge OS page request counts in.
pub const HUGE_OS_PAGE_SIZE: usize = 1 << 30;

/// `mi_reserve_huge_os_pages_at_ex`: reserve `pages` huge OS pages (1 GiB
/// each) as an arena of `subproc` for `numa_node` (-1: any). Huge OS pages
/// are deferred (`docs/v3-migration.md`): the memory is ordinary, committed
/// up front, and the timeout is not used. `Ok(ARENA_ID_NONE)` for no page;
/// `Err` holds the errno.
pub fn reserve_huge_os_pages_at_ex(
    subproc: &'static Subproc,
    pages: usize,
    numa_node: i32,
    _timeout_msecs: usize,
    exclusive: bool,
) -> Result<ArenaId, i32> {
    if pages == 0 {
        return Ok(ARENA_ID_NONE);
    }
    let numa_node = if numa_node < 0 {
        -1
    } else {
        let count = i32::try_from(crate::prim::prim_numa_node_count()).unwrap_or(i32::MAX);
        numa_node.checked_rem(count).unwrap_or(0)
    };
    let reserved = pages.checked_mul(HUGE_OS_PAGE_SIZE).and_then(|size| {
        reserve_os_memory_ex2(subproc, size, true, true, exclusive, numa_node).ok()
    });
    let Some(id) = reserved else {
        crate::options::warning_message("rs_alloc: warning: failed to reserve huge pages\n");
        return Err(ENOMEM);
    };
    crate::options::verbose_message(format_args!(
        "numa node {numa_node}: reserved {pages} GiB huge pages (of the {pages} GiB requested)\n"
    ));
    Ok(id)
}

/// `mi_reserve_huge_os_pages_at`: not exclusive.
pub fn reserve_huge_os_pages_at(
    subproc: &'static Subproc,
    pages: usize,
    numa_node: i32,
    timeout_msecs: usize,
) -> Result<(), i32> {
    reserve_huge_os_pages_at_ex(subproc, pages, numa_node, timeout_msecs, false).map(|_| ())
}

/// `mi_reserve_huge_os_pages_interleave`: reserve `pages` huge OS pages
/// spread evenly over `numa_nodes` nodes (0: the nodes the OS reports), an
/// arena a node; stops at the first node that fails.
pub fn reserve_huge_os_pages_interleave(
    subproc: &'static Subproc,
    pages: usize,
    numa_nodes: usize,
    timeout_msecs: usize,
) -> Result<(), i32> {
    if pages == 0 {
        return Ok(());
    }
    let numa_count = if numa_nodes > 0 && i32::try_from(numa_nodes).is_ok() {
        numa_nodes
    } else {
        crate::prim::prim_numa_node_count().max(1)
    };
    let pages_per = pages.checked_div(numa_count).unwrap_or(pages);
    let pages_mod = pages.checked_rem(numa_count).unwrap_or(0);
    let timeout_per = if timeout_msecs == 0 {
        0
    } else {
        timeout_msecs.checked_div(numa_count).unwrap_or(0) + 50
    };
    let mut left = pages;
    for numa_node in 0..numa_count {
        if left == 0 {
            break;
        }
        let node_pages = pages_per + usize::from(numa_node < pages_mod);
        let node = i32::try_from(numa_node).unwrap_or(-1);
        reserve_huge_os_pages_at(subproc, node_pages, node, timeout_per)?;
        left = left.saturating_sub(node_pages);
    }
    Ok(())
}

/// `mi_reserve_huge_os_pages` (deprecated upstream, and warned about):
/// [`reserve_huge_os_pages_interleave`] over the OS's nodes. The pages
/// reserved, or the errno.
pub fn reserve_huge_os_pages(
    subproc: &'static Subproc,
    pages: usize,
    max_secs: f64,
) -> Result<usize, i32> {
    crate::options::warning_message(
        "rs_alloc: warning: mi_reserve_huge_os_pages is deprecated: use \
         mi_reserve_huge_os_pages_interleave/at instead\n",
    );
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a float to integer `as` saturates; a timeout"
    )]
    let timeout_msecs = (max_secs * 1000.0) as usize;
    reserve_huge_os_pages_interleave(subproc, pages, 0, timeout_msecs).map(|()| pages)
}

// ---------------------------------------------------------------------------
// Debugging (`arena.c`)
// ---------------------------------------------------------------------------

/// The fields of a chunk printed on one line (upstream's `narrow` form).
const DEBUG_FIELDS_PER_LINE: usize = 2;

/// `mi_debug_show_arenas` (and `mi_arenas_print`): print each arena of
/// `subproc`, then a map of its slices, a chunk a line: `p` the first slice
/// of a page, `-` the rest of it, `i` the arena's info and page metadata,
/// `~` free and to purge, `_` free and committed, `.` free and reserved,
/// `?` claimed by no page (a theap, a block from the OS fallback), `o` past
/// the arena. Only atomics are read, as the pages may be other threads':
/// upstream's page kinds (full, singleton, meta) and commit-use colours are
/// not shown.
pub fn debug_show_arenas(subproc: &Subproc) {
    use core::fmt::Write as _;
    let mut page_total = 0;
    for i in 0..subproc.arenas_get_count() {
        let Some(arena) = subproc.arena_from_index(i) else {
            continue;
        };
        let mut line = crate::stats::Text::<160>::new();
        let _ = writeln!(
            line,
            "arena {i} at {:p}: {} slices ({} MiB){}{}, subproc: {}, numa: {}",
            ptr::from_ref(arena),
            arena.slice_count,
            size_of_slices(arena.slice_count) >> 20,
            if arena.memid.is_pinned {
                ", pinned"
            } else {
                ""
            },
            if arena.is_exclusive {
                ", exclusive"
            } else {
                ""
            },
            arena.subproc.seq,
            arena.numa_node,
        );
        crate::options::out_fmt(line.as_str());
        page_total += debug_show_slices(arena);
    }
    let mut line = crate::stats::Text::<64>::new();
    let _ = writeln!(line, "total pages in arenas: {page_total}");
    crate::options::out_fmt(line.as_str());
}

/// `mi_debug_show_chunks` over the pages of `arena`: the slice map of
/// [`debug_show_arenas`]. The pages it shows.
fn debug_show_slices(arena: &Arena) -> usize {
    use core::fmt::Write as _;
    crate::options::out_fmt(
        "chunks (p:page, -:page continued, i:arena-info, ~:free-purgable, _:free-committed, \
         .:free-reserved, ?:claimed) (chunk bin: S:small, M:medium, L:large, H:huge, X:other)\n",
    );
    let used = arena.used_slices();
    let chunk_count = arena.slices_free.chunk_count();
    let mut state = SliceShow {
        arena,
        prev: None,
        in_page: false,
        pages: 0,
    };
    let mut bit = 0;
    let mut i = 0;
    while i < chunk_count && bit < arena.slice_count {
        if bit > used && i + 2 < chunk_count {
            // Skip the unused chunks but the last.
            bit += (chunk_count - 1 - i) * BCHUNK_BITS;
            i = chunk_count - 1;
            crate::options::out_fmt("  |\n");
            state.prev = None;
            state.in_page = false;
        }
        let mut line = crate::stats::Text::<160>::new();
        let kind = match arena.slices_free.debug_get_bin(i) {
            ChunkBin::Small => 'S',
            ChunkBin::Medium => 'M',
            ChunkBin::Large => 'L',
            ChunkBin::Huge => 'H',
            ChunkBin::Other => 'X',
            ChunkBin::None => ' ',
        };
        let _ = write!(line, "{i:<3}{kind} ");
        for j in 0..BCHUNK_FIELDS {
            if j > 0 && j.is_multiple_of(DEBUG_FIELDS_PER_LINE) {
                let _ = line.write_char('\n');
                crate::options::out_fmt(line.as_str());
                line = crate::stats::Text::new();
                let _ = line.write_str("     ");
            }
            for b in 0..BFIELD_BITS {
                let _ = line.write_char(state.slice_char(bit + b));
            }
            let _ = line.write_char(' ');
            bit += BFIELD_BITS;
        }
        let _ = line.write_char('\n');
        crate::options::out_fmt(line.as_str());
        i += 1;
    }
    let mut line = crate::stats::Text::<64>::new();
    let _ = writeln!(line, "  total pages: {}", state.pages);
    crate::options::out_fmt(line.as_str());
    state.pages
}

/// The walk of [`debug_show_slices`] over an arena's slices.
struct SliceShow<'a> {
    arena: &'a Arena,
    /// The page of the previous slice.
    prev: Option<core::ptr::NonNull<Page>>,
    /// The previous slice belongs to a page.
    in_page: bool,
    /// Pages seen.
    pages: usize,
}

impl SliceShow<'_> {
    /// The character of slice `idx`.
    fn slice_char(&mut self, idx: usize) -> char {
        let arena = self.arena;
        if idx >= arena.slice_count {
            return 'o';
        }
        let page = super::page_map::safe_ptr_page(arena.slice_start(idx));
        if let Some(p) = page {
            let first = self.prev != Some(p);
            self.prev = Some(p);
            self.in_page = true;
            if first {
                self.pages += 1;
                return 'p';
            }
            return '-';
        }
        self.prev = None;
        let in_meta_array = PAGE_META_IS_ALIGNED
            && (idx & (PAGE_META_ALIGNED_COUNT - 1)) < page_meta_aligned_array_slices();
        if idx < arena.info_slices || in_meta_array {
            self.in_page = false;
            'i'
        } else if arena.slices_free.is_set_n(idx, 1) {
            self.in_page = false;
            if arena.slices_purge.is_set(idx) {
                '~'
            } else if arena.slices_committed.is_set(idx) {
                '_'
            } else {
                '.'
            }
        } else if self.in_page {
            '-' // a slice past the page's registered metadata entries
        } else {
            '?'
        }
    }
}

// A path relative to this file.
#[cfg(all(test, feature = "std"))]
#[path = "arena/tests.rs"]
mod tests;
