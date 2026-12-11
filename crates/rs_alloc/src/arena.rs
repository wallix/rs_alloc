//! Arenas (upstream `arena.c`): fixed areas of OS memory from which segments
//! and huge blocks are allocated in blocks of [`ARENA_BLOCK_SIZE`], with the
//! OS as the fallback. Arenas are shared between threads; a block is claimed
//! in an atomic bitmap ([`crate::bitmap`]).
//!
//! An arena has a bitmap of the blocks in use, one of the blocks that may no
//! longer be zero, one of the committed blocks and one of the blocks to
//! purge. Memory that cannot be decommitted (`is_pinned`) has neither of the
//! last two.
//!
//! What is not upstream's:
//! - no arena is reserved or registered on a fixed-region target
//!   (`crate::FIXED_REGION`), and none is reserved on demand on wasm, where
//!   [`adopt_os_block`] turns freed OS blocks into arena blocks instead;
//! - what [`arena_alloc_aligned`] hands out is a [`Claim`], which holds the run of
//!   blocks or the OS reservation, lends the ranges its holder commits and
//!   purges, and is consumed by [`Claim::release`] (`_mi_arena_free`, which
//!   takes a pointer, a size and a memid);
//! - [`fork_lock`] holds the purge guard across `fork`;
//! - NUMA nodes are recorded and not matched, and there are no huge OS pages.

use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

use crate::bitmap::{self, BitmapIndex, FIELD_BITS, Field};
use crate::os;
use crate::prim::{EINVAL, ENOMEM, PrimError, Range, Reservation};
use crate::types::{ArenaId, MemId, MemKind, SEGMENT_SIZE};

/// Size of an arena block (`MI_ARENA_BLOCK_SIZE`).
pub const ARENA_BLOCK_SIZE: usize = SEGMENT_SIZE;
/// Smallest request an arena serves (`MI_ARENA_MIN_OBJ_SIZE`).
const ARENA_MIN_OBJ_SIZE: usize = ARENA_BLOCK_SIZE / 2;
/// `MI_MAX_ARENAS`: the reservation grows exponentially, so few are needed.
pub const MAX_ARENAS: usize = 132;
/// `MI_MAX_ALLOC_SIZE`.
const MAX_ALLOC_SIZE: usize = isize::MAX as usize;
/// `EAGAIN`, for the double-free report.
const EAGAIN: i32 = 11;
/// Blocks an arena made by [`adopt_os_block`] has bitmap room for, so that
/// later adjacent blocks extend it.
const ADOPT_CAPACITY: usize = 1024;

#[path = "arena_abandon.rs"]
mod abandon;
pub(crate) use abandon::{
    FieldCursor, Header, Held, Hold, SUBPROCS, Taken, arena_segment_clear_abandoned, header,
    remark, subproc_from_id,
};
pub use abandon::{MAX_SUBPROCS, SegAbandon, abandoned_visit_blocks};
#[cfg(all(unix, not(miri)))]
pub(crate) use abandon::{abandoned_fork_child_reset, abandoned_fork_lock, abandoned_fork_unlock};

/// `_mi_arena_id_none`.
pub const ARENA_ID_NONE: ArenaId = 0;

/// A time in milliseconds of [`crate::segment::clock_now`], atomically
/// (`_Atomic(mi_msecs_t)`).
#[cfg(target_has_atomic = "64")]
type AtomicMsecs = core::sync::atomic::AtomicI64;

/// Where there is no 64-bit atomic the time is kept in a word, so an expiry
/// wraps after 49 days and reads as due: at worst one purge comes early. No
/// such target has arenas (they are fixed-region targets).
#[cfg(not(target_has_atomic = "64"))]
struct AtomicMsecs(AtomicUsize);

#[cfg(not(target_has_atomic = "64"))]
impl AtomicMsecs {
    const fn new(v: i64) -> Self {
        Self(AtomicUsize::new(v as usize))
    }
    fn load(&self, order: Ordering) -> i64 {
        self.0.load(order) as i64
    }
    fn store(&self, v: i64, order: Ordering) {
        self.0.store(v as usize, order);
    }
    fn compare_exchange(
        &self,
        current: i64,
        new: i64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<i64, i64> {
        self.0
            .compare_exchange(current as usize, new as usize, success, failure)
            .map(|v| v as i64)
            .map_err(|v| v as i64)
    }
}

/// A memory arena descriptor (`mi_arena_t`). It is written once, before it
/// is published in [`ARENAS`], and lives for the rest of the process.
struct Arena {
    /// Arena id; the index in [`ARENAS`] plus one.
    id: ArenaId,
    /// Memid of the memory area.
    memid: MemId,
    /// The memory area: the OS reservation, or the memory the program
    /// handed over. Commits and purges are cut from it, which bounds them to
    /// the area. An adopted arena (wasm) that grew past it commits and
    /// purges: it is pinned.
    area: Reservation,
    /// Start of the blocks: `area`'s base, aligned up to a segment.
    start: *mut u8,
    /// Size of the area in blocks. Fixed, except that [`adopt_os_block`]
    /// grows it within `field_count`.
    block_count: AtomicUsize,
    /// Number of fields in each bitmap.
    field_count: usize,
    /// Associated NUMA node; recorded and not matched.
    #[allow(dead_code)]
    numa_node: i32,
    /// Only heaps created in this arena allocate from it.
    exclusive: bool,
    /// Large OS pages, always committed.
    is_large: bool,
    /// Field where the last claim was found. Not used to start a search, as
    /// upstream's `mi_arena_try_claim` starts at 0.
    search_idx: AtomicUsize,
    /// When the blocks in `blocks_purge` are to be purged; 0 when nothing is
    /// scheduled.
    purge_expire: AtomicMsecs,
    /// The blocks in use. The bits past `block_count` are set.
    blocks_inuse: &'static [Field],
    /// Blocks that may no longer be zero.
    blocks_dirty: &'static [Field],
    /// Committed blocks; `None` for memory that cannot be decommitted.
    blocks_committed: Option<&'static [Field]>,
    /// Blocks to purge; `None` for memory that cannot be purged.
    blocks_purge: Option<&'static [Field]>,
    /// Blocks that start with an abandoned segment (`arena-abandon.c`).
    blocks_abandoned: &'static [Field],
    /// Taken by reclaim and visits of `blocks_abandoned` under the
    /// `visit_abandoned` option.
    abandoned_visit_lock: abandon::Lock,
}

/// The available arenas (`mi_arenas`). A slot is written once, with a
/// `Release` store that publishes the descriptor's fields to the `Acquire`
/// load of [`arena_from_index`].
static ARENAS: [AtomicPtr<Arena>; MAX_ARENAS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS];
/// `mi_arena_count`.
static ARENA_COUNT: AtomicUsize = AtomicUsize::new(0);
/// `mi_arenas_purge_expire`: set while some arena has blocks to purge.
static ARENAS_PURGE_EXPIRE: AtomicMsecs = AtomicMsecs::new(0);
/// `purge_guard` of `mi_arenas_try_purge`: one thread purges at a time, and
/// the others skip the pass.
static PURGE_GUARD: AtomicBool = AtomicBool::new(false);
/// Serialises [`adopt_os_block`]'s in-place extensions.
static ADOPT_LOCK: AtomicBool = AtomicBool::new(false);

/* -----------------------------------------------------------
  Arena id's
  id = arena_index + 1
----------------------------------------------------------- */

/// `mi_arena_id_index`: [`MAX_ARENAS`] for an id that names no arena.
fn arena_id_index(id: ArenaId) -> usize {
    if id <= 0 {
        MAX_ARENAS
    } else {
        (id - 1) as usize
    }
}

/// `mi_arena_id_create`.
fn arena_id_create(arena_index: usize) -> ArenaId {
    arena_index as ArenaId + 1
}

/// `mi_arena_id_is_suitable`.
fn arena_id_is_suitable(
    arena_id: ArenaId,
    arena_is_exclusive: bool,
    req_arena_id: ArenaId,
) -> bool {
    (!arena_is_exclusive && req_arena_id == ARENA_ID_NONE) || arena_id == req_arena_id
}

/// `_mi_arena_memid_is_suitable`: may a heap restricted to
/// `request_arena_id` use memory with this `memid`? Memory outside the
/// arenas counts as a non-exclusive arena with no id.
pub fn arena_memid_is_suitable(memid: MemId, request_arena_id: ArenaId) -> bool {
    match memid.kind {
        MemKind::Arena {
            id, is_exclusive, ..
        } => arena_id_is_suitable(id, is_exclusive, request_arena_id),
        _ => arena_id_is_suitable(ARENA_ID_NONE, false, request_arena_id),
    }
}

/// `mi_arena_get_count`.
fn arena_get_count() -> usize {
    // Relaxed, as upstream: a slot at or past a stale count is not visited,
    // and a slot below the count that is not published yet reads null.
    ARENA_COUNT.load(Ordering::Relaxed).min(MAX_ARENAS)
}

/// `mi_arena_from_index`.
fn arena_from_index(idx: usize) -> Option<&'static Arena> {
    let p = ARENAS.get(idx)?.load(Ordering::Acquire);
    // SAFETY: a non-null slot holds a descriptor that `manage_os_memory_ex2`
    // initialised before publishing it, and descriptors are never freed or
    // written again (the fields that change are atomics).
    unsafe { p.as_ref() }
}

/// `mi_block_count_of_size`.
fn block_count_of_size(size: usize) -> usize {
    size.div_ceil(ARENA_BLOCK_SIZE)
}

/// `mi_arena_block_size`.
fn arena_block_size(bcount: usize) -> usize {
    bcount.saturating_mul(ARENA_BLOCK_SIZE)
}

/// `mi_memid_create_arena`.
fn memid_create_arena(id: ArenaId, is_exclusive: bool, bitmap_index: BitmapIndex) -> MemId {
    MemId::create(MemKind::Arena {
        id,
        block_index: bitmap_index.bit(),
        is_exclusive,
    })
}

/* -----------------------------------------------------------
  Special static area for mimalloc internal structures
  to avoid OS calls (for example, for the arena metadata)
----------------------------------------------------------- */

/// `MI_ARENA_STATIC_MAX` in words: 4 KiB on a 64-bit target.
const ARENA_STATIC_WORDS: usize =
    (crate::types::INTPTR_SIZE / 2) * 1024 / crate::types::INTPTR_SIZE;
/// `mi_arena_static`. Words, so that a bitmap is a slice of it.
static ARENA_STATIC: [Field; ARENA_STATIC_WORDS] = [const { Field::new(0) }; ARENA_STATIC_WORDS];
/// `mi_arena_static_top`, in words.
static ARENA_STATIC_TOP: AtomicUsize = AtomicUsize::new(0);

/// `mi_arena_static_zalloc`: `words` zero words of the static area.
fn arena_static_zalloc(words: usize) -> Option<&'static [Field]> {
    if words == 0 || words > ARENA_STATIC_WORDS {
        return None;
    }
    // Relaxed: the counter is the whole state, and each claim is its own
    // `fetch_add` range.
    let toplow = ARENA_STATIC_TOP.load(Ordering::Relaxed);
    if toplow.checked_add(words)? > ARENA_STATIC_WORDS {
        return None;
    }
    let oldtop = ARENA_STATIC_TOP.fetch_add(words, Ordering::AcqRel);
    let top = oldtop.checked_add(words)?;
    if top > ARENA_STATIC_WORDS {
        // Try to roll back; fine if another claim got in between.
        let _ = ARENA_STATIC_TOP.compare_exchange(top, oldtop, Ordering::AcqRel, Ordering::Relaxed);
        return None;
    }
    ARENA_STATIC.get(oldtop..top)
}

/// `_mi_arena_meta_zalloc`: `words` zero words for an arena's metadata, from
/// the static area or else from the OS.
fn arena_meta_zalloc(words: usize) -> Option<&'static [Field]> {
    if let Some(meta) = arena_static_zalloc(words) {
        return Some(meta);
    }
    let size = words.checked_mul(core::mem::size_of::<Field>())?;
    let b = os::os_alloc_aligned(size, os::os_page_size(), true, false).ok()?;
    let is_zero = b.is_zero();
    // Never freed: the metadata lives for the process.
    let (base, _) = b.into_raw_parts();
    // SAFETY: a fresh committed mapping of at least `size` bytes,
    // page-aligned, that nothing else names and that is never freed. Every
    // bit pattern is a valid `Field`.
    let meta = unsafe { core::slice::from_raw_parts(base.cast::<Field>(), words) };
    if !is_zero {
        for f in meta {
            f.store(0, Ordering::Relaxed);
        }
    }
    Some(meta)
}

impl Arena {
    /// `mi_arena_block_start`.
    fn block_start(&self, bindex: BitmapIndex) -> *mut u8 {
        // `wrapping_add`: a safe offset. Every index this is called with was
        // claimed in or checked against this arena's bitmaps.
        self.start.wrapping_add(arena_block_size(bindex.bit()))
    }

    /// `mi_arena_size`.
    fn size(&self) -> usize {
        // Relaxed: only `adopt_os_block` changes the count, and it publishes
        // the new blocks through `blocks_inuse` afterwards.
        arena_block_size(self.block_count.load(Ordering::Relaxed))
    }

    /* -----------------------------------------------------------
      Thread safe allocation in an arena
    ----------------------------------------------------------- */

    /// `mi_arena_try_claim`: claim the `blocks_inuse` bits of a free run.
    fn try_claim(&'static self, blocks: usize) -> Option<Run> {
        let found = bitmap::bitmap_try_find_from_claim_across(self.blocks_inuse, 0, blocks)?;
        // Relaxed: a hint.
        self.search_idx.store(found.field(), Ordering::Relaxed);
        Some(Run {
            arena: self,
            index: found,
            blocks,
        })
    }

    /// Claim the `blocks_inuse` bits of the run of `blocks` at `index`,
    /// inside one field, if they are all free.
    fn try_claim_at(&'static self, index: BitmapIndex, blocks: usize) -> Option<Run> {
        bitmap::bitmap_try_claim(self.blocks_inuse, blocks, index).then_some(Run {
            arena: self,
            index,
            blocks,
        })
    }

    /// `mi_arena_try_alloc_at`.
    fn try_alloc_at(&'static self, needed_bcount: usize, commit: bool) -> Option<Claim> {
        let run = self.try_claim(needed_bcount)?;

        // Claimed it.
        let bitmap_index = run.index;
        let p = self.block_start(bitmap_index);
        let mut memid = memid_create_arena(self.id, self.exclusive, bitmap_index);
        memid.is_pinned = self.memid.is_pinned;

        // None of the claimed blocks should be scheduled for a decommit. A
        // purge only touches blocks it has claimed in `blocks_inuse`, so
        // this does not race with one.
        if let Some(purge) = self.blocks_purge {
            bitmap::bitmap_unclaim_across(purge, needed_bcount, bitmap_index);
        }

        // Set the dirty bits.
        if self.memid.initially_zero {
            memid.initially_zero =
                bitmap::bitmap_claim_across(self.blocks_dirty, needed_bcount, bitmap_index)
                    .all_zero;
        }

        // Set the commit state.
        let Some(committed) = self.blocks_committed else {
            memid.initially_committed = true; // always committed
            return Some(Claim::arena(p, memid, run));
        };
        if commit {
            // The range may not be committed as a whole: ensure it is.
            memid.initially_committed = true;
            let commit_size = arena_block_size(needed_bcount);
            let claimed = bitmap::bitmap_claim_across(committed, needed_bcount, bitmap_index);
            if claimed.any_zero {
                let already = arena_block_size(claimed.already_set);
                // A run outside the arena is refused as the OS would refuse it.
                let committed_now = match run.blocks().range(0, commit_size) {
                    Some(r) => os::os_commit_ex(r.span(), commit_size - already),
                    None => Err(EINVAL as PrimError),
                };
                match committed_now {
                    Ok(commit_zero) => {
                        if commit_zero {
                            memid.initially_zero = true;
                        }
                    }
                    Err(_) => {
                        // Set all as uncommitted. The blocks that were
                        // committed leave the statistic with their bits
                        // (upstream keeps counting them).
                        bitmap::bitmap_unclaim_across(committed, needed_bcount, bitmap_index);
                        crate::stats::main().committed.decrease(already);
                        memid.initially_committed = false;
                    }
                }
            }
        } else {
            // No need to commit, but check if already fully committed.
            let (all, already_committed) =
                bitmap::bitmap_is_claimed_across(committed, needed_bcount, bitmap_index);
            memid.initially_committed = all;
            if !all && already_committed > 0 {
                // Partially committed: it will be committed at some time, so
                // adjust the statistic and pretend the range is not
                // committed at all.
                crate::stats::main()
                    .committed
                    .decrease(arena_block_size(already_committed));
                bitmap::bitmap_unclaim_across(committed, needed_bcount, bitmap_index);
            }
        }
        Some(Claim::arena(p, memid, run))
    }
}

/// `mi_arena_try_alloc_at_id`: allocate in a specific arena.
fn arena_try_alloc_at_id(
    arena_id: ArenaId,
    size: usize,
    commit: bool,
    allow_large: bool,
    req_arena_id: ArenaId,
) -> Option<Claim> {
    let bcount = block_count_of_size(size);
    let arena = arena_from_index(arena_id_index(arena_id))?;
    if !allow_large && arena.is_large {
        return None;
    }
    if !arena_id_is_suitable(arena.id, arena.exclusive, req_arena_id) {
        return None;
    }
    // NUMA affinity is not matched: every arena is suitable for every node.
    arena.try_alloc_at(bcount, commit)
}

/// `mi_arena_try_alloc`: allocate from an arena.
fn arena_try_alloc(
    size: usize,
    commit: bool,
    allow_large: bool,
    req_arena_id: ArenaId,
) -> Option<Claim> {
    let max_arena = arena_get_count();
    if max_arena == 0 {
        return None;
    }
    if req_arena_id != ARENA_ID_NONE {
        // Try a specific arena if requested.
        if arena_id_index(req_arena_id) < max_arena {
            return arena_try_alloc_at_id(req_arena_id, size, commit, allow_large, req_arena_id);
        }
        return None;
    }
    (0..max_arena).find_map(|i| {
        arena_try_alloc_at_id(arena_id_create(i), size, commit, allow_large, req_arena_id)
    })
}

/// Whether reserving an arena on demand pays for itself. Not on wasm:
/// `memory.grow` backs every byte at once, so a reservation is real linear
/// memory before the first `malloc` returns. Upstream reserves a quarter
/// where there is no virtual reserve; here [`adopt_os_block`] grows the
/// arenas to the workload's peak instead.
const ARENA_RESERVE_PAYS: bool = !cfg!(all(target_arch = "wasm32", not(miri)));

/// `mi_arena_reserve`: try to reserve a fresh arena.
fn arena_reserve(req_size: usize, allow_large: bool) -> Option<ArenaId> {
    if !ARENA_RESERVE_PAYS {
        return None;
    }
    let arena_count = ARENA_COUNT.load(Ordering::Acquire);
    if arena_count > MAX_ARENAS - 4 {
        return None;
    }
    let mut arena_reserve = crate::options::option_get_size(23); // arena_reserve
    if arena_reserve == 0 {
        return None;
    }
    arena_reserve = arena_reserve.checked_next_multiple_of(ARENA_BLOCK_SIZE)?;
    if (8..=128).contains(&arena_count) {
        // Scale up the arena sizes exponentially every 8 entries.
        let multiplier = 1usize << (arena_count / 8).min(16);
        if let Some(reserve) = multiplier.checked_mul(arena_reserve) {
            arena_reserve = reserve;
        }
    }
    if arena_reserve < req_size {
        return None; // should be able to at least handle the current allocation size
    }
    // Commit eagerly?
    let arena_commit = match crate::options::option_get(4) {
        // arena_eager_commit
        2 => os::os_has_overcommit() || crate::options::option_is_enabled(6), // allow_large_os_pages
        1 => true,
        _ => false,
    };
    reserve_os_memory_ex(arena_reserve, arena_commit, allow_large, false).ok()
}

/// `_mi_os_alloc_aligned` / `_mi_os_alloc_aligned_at_offset` as the fallback
/// of [`arena_alloc_aligned`].
///
/// wasm: the page pool first, which recycles memory in wasm pages, then a
/// fresh page-aligned reservation (segments there are found through the
/// segment map, not by masking the address).
fn os_alloc_aligned(
    size: usize,
    alignment: usize,
    align_offset: usize,
    commit: bool,
    allow_large: bool,
) -> Option<Claim> {
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    {
        use crate::slice_pool::UNIT;
        let _ = (alignment, align_offset, commit, allow_large);
        let size = os::page_align_up(size); // a wasm page is the pool's unit
        if let Some(addr) = crate::slice_pool::alloc_run(size / UNIT) {
            // The pool's addresses were exposed when their blocks were freed.
            let base = core::ptr::with_exposed_provenance_mut(addr);
            let mut memid = MemId::create(MemKind::Os { base, size });
            memid.initially_committed = true;
            return Some(Claim {
                p: base,
                state: State::of(memid),
                backing: Backing::Pool(size),
            });
        }
        let b = os::os_alloc_aligned(size, UNIT, true, false).ok()?;
        // The memid records the reservation, for the segment header.
        let mut memid = MemId::create(MemKind::Os {
            base: b.base(),
            size: b.size(),
        });
        memid.initially_committed = true;
        memid.initially_zero = b.is_zero();
        Some(Claim::os(b.base(), memid, b))
    }
    #[cfg(not(all(target_arch = "wasm32", not(miri))))]
    {
        // Overallocate to align at an offset.
        let extra = if align_offset == 0 {
            0
        } else {
            align_offset.checked_next_multiple_of(alignment)? - align_offset
        };
        let oversize = size.checked_add(extra)?;
        let mut b = os::os_alloc_aligned(oversize, alignment, commit, allow_large).ok()?;
        if commit && extra > os::os_page_size() {
            // Decommit the overallocation at the start. If the OS refuses
            // it stays committed, which costs memory and nothing else.
            let base = b.base();
            if let Some(head) = b.range(base, extra) {
                let _ = os::os_decommit(&head);
            }
        }
        // The memid records the reservation, for the segment header.
        let mut memid = MemId::create(MemKind::Os {
            base: b.base(),
            size: b.size(),
        });
        memid.initially_committed = commit;
        memid.initially_zero = b.is_zero();
        memid.is_pinned = b.is_large();
        Some(Claim::os(b.base().wrapping_add(extra), memid, b))
    }
}

/// `_mi_os_free` for memory from [`os_alloc_aligned`]: `p` is what was
/// handed out, `block` the mapping.
fn os_free(p: *mut u8, block: Reservation) {
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    if crate::slice_pool::free_range(block.base().expose_provenance(), block.size()) {
        // The pool names the memory now.
        let _ = block.into_raw_parts();
        return;
    }
    // `_mi_os_free_ex`: the part in front of an aligned-at-offset block was
    // decommitted when it was allocated.
    let diff = p.addr().saturating_sub(block.base().addr());
    crate::stats::main().committed.increase(diff);
    // A mapping the OS will not release stays mapped; there is nothing to
    // undo (upstream warns and goes on).
    let _ = os::os_free(block);
}

/// `_mi_arena_alloc_aligned`: allocate `size` bytes aligned to `alignment`
/// (at `align_offset` bytes in), from an arena when the request suits one
/// and else from the OS. With `commit` the memory is committed, unless the
/// OS refuses: the memid's `initially_committed` tells.
///
/// A heap created in an arena (`req_arena_id`) gets memory from that arena
/// only.
pub fn arena_alloc_aligned(
    size: usize,
    alignment: usize,
    align_offset: usize,
    commit: bool,
    allow_large: bool,
    req_arena_id: ArenaId,
) -> Option<Claim> {
    if size == 0 {
        return None;
    }
    // Try to allocate in an arena if the alignment is small enough and the
    // object is not too small (as for heap meta data). A fixed-region target
    // has no arenas.
    if !crate::FIXED_REGION
        && !crate::options::option_is_enabled(27) // disallow_arena_alloc
        && size >= ARENA_MIN_OBJ_SIZE
        && alignment <= SEGMENT_SIZE
        && align_offset == 0
    {
        if let Some(r) = arena_try_alloc(size, commit, allow_large, req_arena_id) {
            return Some(r);
        }
        // Otherwise, try to first eagerly reserve a new arena, and try to
        // allocate in there.
        if req_arena_id == ARENA_ID_NONE
            && let Some(arena_id) = arena_reserve(size, allow_large)
            && let Some(r) =
                arena_try_alloc_at_id(arena_id, size, commit, allow_large, req_arena_id)
        {
            return Some(r);
        }
    }

    // If we cannot use OS allocation, return null.
    if crate::options::option_is_enabled(17) || req_arena_id != ARENA_ID_NONE {
        // disallow_os_alloc
        crate::prim::set_errno(ENOMEM);
        return None;
    }

    // Finally, fall back to the OS.
    os_alloc_aligned(size, alignment, align_offset, commit, allow_large)
}

/// `_mi_arena_alloc`.
#[cfg_attr(
    not(feature = "__testing"),
    allow(dead_code, reason = "the integration tests call it")
)]
pub fn arena_alloc(
    size: usize,
    commit: bool,
    allow_large: bool,
    req_arena_id: ArenaId,
) -> Option<Claim> {
    arena_alloc_aligned(size, ARENA_BLOCK_SIZE, 0, commit, allow_large, req_arena_id)
}

/// `mi_arena_area`: the arena's start and size, or null and 0.
pub fn arena_area(arena_id: ArenaId) -> (*mut u8, usize) {
    match arena_from_index(arena_id_index(arena_id)) {
        Some(arena) => (arena.start, arena.size()),
        None => (ptr::null_mut(), 0),
    }
}

/* -----------------------------------------------------------
  Arena purge
----------------------------------------------------------- */

/// `mi_arena_purge_delay`: below 0 no purging is allowed, 0 purges at once,
/// above 0 it is a delay in milliseconds.
fn arena_purge_delay() -> i64 {
    // A purge is a no-op without OS pages, so none is allowed or scheduled
    // there, and the code that would run it folds away (`OS_PAGES`).
    if !crate::OS_PAGES {
        return -1;
    }
    // purge_delay * arena_purge_mult
    crate::options::option_get(15).saturating_mul(crate::options::option_get(24))
}

/// A run of an arena's blocks whose `blocks_inuse` bits its holder set: the
/// right to destroy the blocks' contents (commit, purge) and, once, to clear
/// the bits. Not `Copy`: [`unclaim`](Self::unclaim) consumes it, and the
/// ranges cut from it ([`Blocks`]) borrow it.
#[must_use = "a run that is dropped stays in use for the process"]
struct Run {
    arena: &'static Arena,
    index: BitmapIndex,
    blocks: usize,
}

impl Run {
    /// The whole run, borrowed.
    fn blocks(&self) -> Blocks<'_> {
        Blocks {
            arena: self.arena,
            index: self.index,
            count: self.blocks,
            _run: PhantomData,
        }
    }

    /// Clear the `blocks_inuse` bits: the blocks are free for others. False
    /// when a bit was clear already.
    fn unclaim(self) -> bool {
        bitmap::bitmap_unclaim_across(self.arena.blocks_inuse, self.blocks, self.index)
    }
}

/// Blocks of a [`Run`], for as long as the run is borrowed.
#[derive(Clone, Copy)]
struct Blocks<'r> {
    arena: &'static Arena,
    index: BitmapIndex,
    count: usize,
    _run: PhantomData<&'r Run>,
}

/// The address of the bytes `offset..offset + len` of the run of `count`
/// blocks of `block_size` bytes at block `first` of an arena whose
/// `block_count` blocks start at `start`, `len` rounded up to `page`: `None`
/// when they are not all inside the run, the run is not inside the arena,
/// or an address does not fit a word. Kani proves the bounds
/// (`proofs::arena_run_bytes_*`).
#[allow(
    clippy::too_many_arguments,
    reason = "the arena geometry and the run, apart, for the Kani proof"
)]
pub(crate) fn run_bytes(
    start: usize,
    block_count: usize,
    block_size: usize,
    first: usize,
    count: usize,
    offset: usize,
    len: usize,
    page: usize,
) -> Option<usize> {
    if len == 0 || first.checked_add(count)? > block_count {
        return None;
    }
    let extent = len.checked_next_multiple_of(page)?;
    if offset.checked_add(extent)? > count.checked_mul(block_size)? {
        return None;
    }
    // The arena's end is an address: the run's bytes are below it.
    start.checked_add(block_count.checked_mul(block_size)?)?;
    start
        .checked_add(first.checked_mul(block_size)?)?
        .checked_add(offset)
}

impl<'r> Blocks<'r> {
    /// `count` of these blocks from the `offset`th; `None` past their end.
    fn sub(self, offset: usize, count: usize) -> Option<Blocks<'r>> {
        if count == 0 || offset.checked_add(count)? > self.count {
            return None;
        }
        Some(Blocks {
            index: BitmapIndex::from_bit(self.index.bit() + offset),
            count,
            ..self
        })
    }

    /// The bytes `offset..offset + len` of the blocks, as a range whose
    /// contents the holder may destroy: cut from the arena's `area`, or,
    /// where the blocks are or reach past it (an adopted arena that grew),
    /// from the blocks [`adopt_os_block`] appended, which the arena keeps
    /// for the process. `None` outside the blocks.
    fn range(self, offset: usize, len: usize) -> Option<Range<'r>> {
        let arena = self.arena;
        let start = arena.start.addr();
        // Acquire: blocks an adoption appended are published by the count.
        let block_count = arena.block_count.load(Ordering::Acquire);
        let addr = run_bytes(
            start,
            block_count,
            ARENA_BLOCK_SIZE,
            self.index.bit(),
            self.count,
            offset,
            len,
            os::os_page_size(),
        )?;
        let p = arena.start.wrapping_add(addr - start);
        // SAFETY: the bytes lie in blocks of the borrowed `Run`, whose
        // `blocks_inuse` bits its holder set: no one else uses their
        // contents while the range lives. They are inside the arena
        // (`run_bytes`): in `area`, or in blocks `adopt_os_block` appended
        // past it, whose reservation the arena keeps for the process.
        unsafe {
            arena
                .area
                .range_shared(p, len)
                .or_else(|| Range::from_raw_parts(p, len))
        }
    }

    /// `mi_arena_purge`: reset or decommit the blocks and update the
    /// bitmaps.
    fn purge(self) {
        let arena = self.arena;
        let (Some(committed), Some(purge)) = (arena.blocks_committed, arena.blocks_purge) else {
            return;
        };
        let (blocks, bitmap_idx) = (self.count, self.index);
        let size = arena_block_size(blocks);
        let (all, already_committed) =
            bitmap::bitmap_is_claimed_across(committed, blocks, bitmap_idx);
        let needs_recommit = match self.range(0, size) {
            // All blocks are committed: purge freely.
            Some(range) if all => os::os_purge_ex(&range, true, size),
            // Some blocks are not committed (a partly committed range is
            // freed as not committed, and still scheduled). No reset, which
            // is not valid for memory that is not committed.
            Some(range) => os::os_purge_ex(&range, false, arena_block_size(already_committed)),
            None => false,
        };
        // Clear the purged blocks.
        bitmap::bitmap_unclaim_across(purge, blocks, bitmap_idx);
        // Update the committed bitmap.
        if needs_recommit {
            bitmap::bitmap_unclaim_across(committed, blocks, bitmap_idx);
        }
    }

    /// `mi_arena_schedule_purge`: purge now under a zero delay, else mark
    /// the blocks and set the expiry unless one is set.
    fn schedule_purge(self) {
        let arena = self.arena;
        let Some(purge) = arena.blocks_purge else {
            return;
        };
        let delay = arena_purge_delay();
        if delay < 0 {
            return; // is purging allowed at all?
        }
        if delay == 0 {
            self.purge(); // decommit directly
            return;
        }
        // Schedule the purge.
        let expire = crate::segment::clock_now().saturating_add(delay);
        if arena
            .purge_expire
            .compare_exchange(0, expire, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // The expiration was not set yet: maybe set the global one too.
            let _ = ARENAS_PURGE_EXPIRE.compare_exchange(
                0,
                expire,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        bitmap::bitmap_claim_across(purge, self.count, self.index);
    }

    /// `mi_arena_purge_range`: purge the runs of set bits of `purge`, the
    /// field these blocks lie in, whose first bit is `startidx`. True when
    /// the whole range was one run.
    fn purge_range(self, startidx: usize, purge: usize) -> bool {
        let bitlen = self.count;
        let endidx = startidx + bitlen;
        let mut bitidx = startidx;
        let mut all_purged = false;
        while bitidx < endidx {
            // Count consecutive ones in the purge mask.
            let mut count = 0;
            while bitidx + count < endidx && purge & (1usize << (bitidx + count)) != 0 {
                count += 1;
            }
            if let Some(part) = self.sub(bitidx - startidx, count) {
                part.purge();
                if count == bitlen {
                    all_purged = true;
                }
            }
            bitidx += count + 1; // skip the zero bit (or the end)
        }
        all_purged
    }
}

impl Arena {
    /// `mi_arena_try_purge`: purge the scheduled blocks of this arena once
    /// its expiry has passed, or at once when `force`.
    fn try_purge(&'static self, now: i64, force: bool) -> Purged {
        let Some(blocks_purge) = self.blocks_purge else {
            return Purged::Nothing; // pinned
        };
        // Relaxed, as upstream: a stale expiry delays or repeats one pass.
        let expire = self.purge_expire.load(Ordering::Relaxed);
        if !force {
            if expire == 0 {
                return Purged::Nothing;
            }
            if expire > now {
                return Purged::NotYet;
            }
        }
        // Reset the expiry, unless it was set again concurrently.
        let _ = self
            .purge_expire
            .compare_exchange(expire, 0, Ordering::AcqRel, Ordering::Acquire);
        crate::stats::main().arena_purges.increase(1);

        // Potential purges scheduled: walk through the bitmap.
        let mut any_purged = false;
        let mut full_purge = true;
        for (i, field) in blocks_purge.iter().enumerate() {
            let mut purge = field.load(Ordering::Relaxed);
            if purge == 0 {
                continue;
            }
            let mut bitidx = 0;
            while bitidx < FIELD_BITS {
                // Find a consecutive range of ones in the purge mask.
                let mut bitlen = 0;
                while bitidx + bitlen < FIELD_BITS && purge & (1usize << (bitidx + bitlen)) != 0 {
                    bitlen += 1;
                }
                // Claim the purge range as in use, to be safe against
                // allocation: the longest part of it that is free.
                let bitmap_index = BitmapIndex::create(i, bitidx);
                let mut run = None;
                while bitlen > 0 {
                    run = self.try_claim_at(bitmap_index, bitlen);
                    if run.is_some() {
                        break;
                    }
                    bitlen -= 1;
                }
                if let Some(run) = run {
                    // Read the purge bits again now that the blocks are
                    // ours: `Acquire` pairs with the claim in
                    // `schedule_purge` and the unclaim of a tenant.
                    purge = field.load(Ordering::Acquire);
                    if !run.blocks().purge_range(bitidx, purge) {
                        full_purge = false;
                    }
                    any_purged = true;
                    // Release the claimed blocks again.
                    let _ = run.unclaim();
                }
                bitidx += bitlen + 1; // skip the zero bit (or the end)
            }
        }
        // If not fully purged, make sure to purge again in the future.
        if !full_purge {
            let delay = arena_purge_delay();
            let _ = self.purge_expire.compare_exchange(
                0,
                crate::segment::clock_now().saturating_add(delay),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        if any_purged {
            Purged::Some
        } else {
            Purged::Nothing
        }
    }
}

/// What [`Arena::try_purge`] did (upstream's -1, 0 and 1).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purged {
    /// Nothing was purged.
    Nothing,
    /// Nothing yet: the expiry has not passed.
    NotYet,
    /// Some blocks were purged.
    Some,
}

/// `mi_arenas_try_purge`: purge the arenas whose expiry has passed, at most
/// two of them unless `visit_all`; with `force`, whatever the expiry.
fn arenas_try_purge(force: bool, visit_all: bool) {
    let delay = arena_purge_delay();
    if delay <= 0 {
        return; // nothing will be scheduled
    }
    // Check if any arena needs purging.
    let now = crate::segment::clock_now();
    let arenas_expire = ARENAS_PURGE_EXPIRE.load(Ordering::Acquire);
    if !force && (arenas_expire == 0 || arenas_expire > now) {
        return;
    }
    let max_arena = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
    if max_arena == 0 {
        return;
    }
    // Allow only one thread to purge at a time. `Acquire` takes the guard
    // and the `Release` store below hands it on.
    if PURGE_GUARD
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    // Increase the global expire: at most one purge per delay cycle.
    ARENAS_PURGE_EXPIRE.store(now.saturating_add(delay), Ordering::Release);
    let mut max_purge_count = if visit_all { max_arena } else { 2 };
    let mut all_visited = true;
    let mut any_purged = false;
    for i in 0..max_arena {
        let Some(arena) = arena_from_index(i) else {
            continue;
        };
        let purged = arena.try_purge(now, force);
        if purged != Purged::Nothing {
            // Purged, or the expiry is not reached yet.
            any_purged = true;
            if purged == Purged::Some {
                if max_purge_count <= 1 {
                    all_visited = false;
                    break;
                }
                max_purge_count -= 1;
            }
        }
    }
    if all_visited && !any_purged {
        // Every arena was visited and nothing needed a purge: reset the
        // global expire.
        ARENAS_PURGE_EXPIRE.store(0, Ordering::Release);
    }
    PURGE_GUARD.store(false, Ordering::Release);
}

/// Take the purge guard for `fork`, so that the child does not inherit it
/// held by a thread it does not have (it would never purge again). Upstream
/// registers no fork handler.
#[cfg(all(unix, not(miri)))]
pub(crate) fn fork_lock() {
    while PURGE_GUARD
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

/// Release what [`fork_lock`] took.
#[cfg(all(unix, not(miri)))]
pub(crate) fn fork_unlock() {
    PURGE_GUARD.store(false, Ordering::Release);
}

/* -----------------------------------------------------------
  Arena free
----------------------------------------------------------- */

/// Memory [`arena_alloc_aligned`] handed out, held until [`release`](Self::release)
/// gives it back (`_mi_arena_free`): a run of arena blocks with their
/// `blocks_inuse` bits, or an OS reservation. Not `Copy`: the release
/// consumes it, and the ranges its holder commits and purges in borrow it.
///
/// Where the claim cannot live as a value (a segment header inside the
/// memory), [`into_raw_parts`](Self::into_raw_parts) records it, and
/// [`from_raw_parts`](Self::from_raw_parts) takes it back.
#[must_use = "a claim that is dropped keeps its memory for the process; release it or record its raw parts"]
pub struct Claim {
    /// What was handed out.
    p: *mut u8,
    /// The memid's state: its kind is the backing's.
    state: State,
    backing: Backing,
}

/// The flags of a [`MemId`].
#[derive(Clone, Copy)]
#[allow(clippy::struct_excessive_bools, reason = "the flags of a `MemId`")]
struct State {
    is_pinned: bool,
    initially_committed: bool,
    initially_zero: bool,
}

impl State {
    fn of(memid: MemId) -> State {
        State {
            is_pinned: memid.is_pinned,
            initially_committed: memid.initially_committed,
            initially_zero: memid.initially_zero,
        }
    }
}

/// What backs a [`Claim`].
enum Backing {
    /// Blocks of an arena.
    Arena(Run),
    /// An OS reservation (`p` is inside it, past an `align_offset`).
    Os(Reservation),
    /// A run of `.0` bytes of the wasm page pool, which takes it back.
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    Pool(usize),
}

impl Claim {
    /// The run `run` of blocks, which start at `p`.
    fn arena(p: *mut u8, memid: MemId, run: Run) -> Claim {
        Claim {
            p,
            state: State::of(memid),
            backing: Backing::Arena(run),
        }
    }

    /// The reservation `r`, of which `p` on is handed out.
    fn os(p: *mut u8, memid: MemId, r: Reservation) -> Claim {
        Claim {
            p,
            state: State::of(memid),
            backing: Backing::Os(r),
        }
    }

    /// Start of the memory.
    #[inline]
    #[cfg_attr(
        not(any(test, feature = "__testing")),
        allow(dead_code, reason = "the tests read it")
    )]
    pub fn ptr(&self) -> *mut u8 {
        self.p
    }

    /// Bytes from [`ptr`](Self::ptr) the claim holds: whole arena blocks,
    /// or the rest of the OS reservation.
    #[inline]
    #[cfg_attr(
        not(any(test, feature = "__testing")),
        allow(dead_code, reason = "the tests read it")
    )]
    pub fn size(&self) -> usize {
        match &self.backing {
            Backing::Arena(run) => arena_block_size(run.blocks),
            Backing::Os(r) => r.base().addr() + r.size() - self.p.addr(),
            #[cfg(all(target_arch = "wasm32", not(miri)))]
            Backing::Pool(size) => *size,
        }
    }

    /// Where the memory comes from and its state when handed out.
    #[inline]
    pub fn memid(&self) -> MemId {
        let kind = match &self.backing {
            Backing::Arena(run) => MemKind::Arena {
                id: run.arena.id,
                block_index: run.index.bit(),
                is_exclusive: run.arena.exclusive,
            },
            Backing::Os(r) => MemKind::Os {
                base: r.base(),
                size: r.size(),
            },
            #[cfg(all(target_arch = "wasm32", not(miri)))]
            Backing::Pool(size) => MemKind::Os {
                base: self.p,
                size: *size,
            },
        };
        let State {
            is_pinned,
            initially_committed,
            initially_zero,
        } = self.state;
        MemId {
            kind,
            is_pinned,
            initially_committed,
            initially_zero,
        }
    }

    /// The bytes `offset..offset + len` from [`ptr`](Self::ptr), rounded up
    /// to whole OS pages, as a range the holder may commit, decommit, reset
    /// or protect. `None` when they are not all the claim's (or in the wasm
    /// page pool, whose memory is committed and has no OS calls).
    pub fn range(&mut self, offset: usize, len: usize) -> Option<Range<'_>> {
        let size = self.size();
        match &mut self.backing {
            Backing::Arena(run) => run.blocks().range(offset, len),
            Backing::Os(r) => {
                let end = offset.checked_add(os::page_align_up(len))?;
                if end > size {
                    return None;
                }
                r.range(self.p.wrapping_add(offset), len)
            }
            #[cfg(all(target_arch = "wasm32", not(miri)))]
            Backing::Pool(_) => None,
        }
    }

    /// Give up the claim for its raw parts: [`ptr`](Self::ptr),
    /// [`size`](Self::size) and [`memid`](Self::memid). The memory stays
    /// claimed; [`from_raw_parts`](Self::from_raw_parts) takes it back.
    pub fn into_raw_parts(self) -> (*mut u8, usize, MemId) {
        (self.p, self.size(), self.memid())
    }

    /// Take back the claim whose raw parts [`into_raw_parts`]
    /// (Self::into_raw_parts) gave out. Raw parts that do not match the
    /// arena's bitmaps (blocks that are not in use, or outside the arena)
    /// are reported and give `None`, as a null `p`, a zero `size` and a
    /// memid of no memory do.
    ///
    /// # Safety
    /// The parts are those of one claim that is not released, and the
    /// claim is not taken back twice.
    #[inline(always)]
    pub unsafe fn from_raw_parts(p: *mut u8, size: usize, memid: MemId) -> Option<Claim> {
        if p.is_null() || size == 0 {
            return None;
        }
        match memid.kind {
            MemKind::Os {
                base,
                size: os_size,
            } => {
                // The claim is the reservation from `p` on, whatever `size`
                // says.
                if p.addr().checked_sub(base.addr())? >= os_size {
                    return None;
                }
                // SAFETY: the memid records the reservation `os_alloc_aligned`
                // made for this claim, which the caller takes back once.
                let r = unsafe { Reservation::from_raw_parts(base, os_size) }?;
                Some(Claim::os(p, memid, r))
            }
            MemKind::Arena {
                id, block_index, ..
            } => {
                let Some(arena) = arena_from_index(arena_id_index(id)) else {
                    crate::options::error_message(EINVAL, "trying to free from an invalid arena\n");
                    return None;
                };
                let blocks = block_count_of_size(size);
                let index = BitmapIndex::from_bit(block_index);
                // Relaxed: a block count only grows, and these blocks are
                // below the one that was current when they were claimed.
                let in_arena = block_index
                    .checked_add(blocks)
                    .is_some_and(|end| end <= arena.block_count.load(Ordering::Relaxed));
                if !in_arena {
                    crate::options::error_message(
                        EINVAL,
                        "trying to free from an invalid arena block\n",
                    );
                    return None;
                }
                // Checked before the release touches the memory, which may
                // be another owner's when the blocks are free already.
                if !bitmap::bitmap_is_claimed_across(arena.blocks_inuse, blocks, index).0 {
                    crate::options::error_message(
                        EAGAIN,
                        "trying to free an already freed arena block\n",
                    );
                    return None;
                }
                let run = Run {
                    arena,
                    index,
                    blocks,
                };
                Some(Claim::arena(p, memid, run))
            }
            // No memory of the allocator's.
            MemKind::None | MemKind::External => None,
        }
    }

    /// `_mi_arena_free`: give the memory back, of which `committed_size`
    /// bytes are committed. Arena blocks are scheduled for a purge and made
    /// available again; OS memory is released.
    #[inline(always)]
    pub fn release(self, committed_size: usize) {
        let size = self.size();
        let all_committed = committed_size == size;
        let decommitted_size = size.saturating_sub(committed_size);
        match self.backing {
            Backing::Os(block) => {
                // A direct OS allocation: pass through. If partially
                // committed, adjust the statistic first, as the OS free
                // takes off the full size.
                if !all_committed && decommitted_size > 0 {
                    crate::stats::main().committed.increase(decommitted_size);
                }
                os_free(self.p, block);
            }
            #[cfg(all(target_arch = "wasm32", not(miri)))]
            Backing::Pool(_) => {
                // The pool names the memory now.
                let _ = crate::slice_pool::free_range(self.p.expose_provenance(), size);
            }
            Backing::Arena(run) => {
                let (arena, blocks, bitmap_idx) = (run.arena, run.blocks, run.index);
                // Potentially decommit.
                if let Some(committed) = arena.blocks_committed {
                    if !all_committed {
                        // Mark the entire range as no longer committed, so
                        // that the full range is committed again when it is
                        // reused, and take what was committed off the
                        // statistic: the delayed purge does not, for a range
                        // that is not marked committed as a whole.
                        bitmap::bitmap_unclaim_across(committed, blocks, bitmap_idx);
                        crate::stats::main().committed.decrease(committed_size);
                    }
                    // (Delay) purge the entire range.
                    run.blocks().schedule_purge();
                }
                // And make it available to others again.
                if !run.unclaim() {
                    crate::options::error_message(
                        EAGAIN,
                        "trying to free an already freed arena block\n",
                    );
                    return;
                }
            }
        }
        // Purge expired decommits.
        arenas_try_purge(false, false);
    }
}

/// `_mi_arenas_collect`: purge the arenas; with `force_purge`, also the
/// blocks whose expiry has not passed.
pub fn arenas_collect(force_purge: bool) {
    arenas_try_purge(force_purge, force_purge);
}

/// `_mi_arena_unsafe_destroy_all` (`mi_arenas_unsafe_destroy`): return the
/// memory of every arena that the allocator reserved from the OS, whatever
/// still lies in it, and purge the others. For `destroy_on_exit`, where a
/// library that is unloaded has to release all of its memory.
///
/// A destroyed arena's slot is cleared, so nothing allocates in it or frees
/// into it again; its descriptor and bitmaps stay (upstream frees them with
/// `_mi_arena_meta_free`), since a thread that read the slot before may
/// still hold them.
pub(crate) fn arena_unsafe_destroy_all() {
    let max_arena = ARENA_COUNT.load(Ordering::Relaxed).min(MAX_ARENAS);
    let mut new_max_arena = 0;
    for i in 0..max_arena {
        let Some(arena) = arena_from_index(i) else {
            continue;
        };
        if let (false, MemKind::Os { base, size }) = (arena.start.is_null(), arena.memid.kind) {
            if let Some(slot) = ARENAS.get(i) {
                // Release: as the store that published the slot.
                slot.store(ptr::null_mut(), Ordering::Release);
            }
            // `_mi_os_free`, as for memory that is committed in full.
            // SAFETY: the reservation `reserve_os_memory_ex` made for this
            // arena, which no slot names any more; the caller (the
            // `destroy_on_exit` option) vouches that nothing in it is used,
            // and the descriptor's `area` is not used again.
            if let Some(block) = unsafe { Reservation::from_raw_parts(base, size) } {
                os_free(arena.start, block);
            }
        } else {
            new_max_arena = i;
        }
    }
    // Try to lower the arena count; fine if an arena was added meanwhile.
    let _ = ARENA_COUNT.compare_exchange(
        max_arena,
        new_max_arena,
        Ordering::AcqRel,
        Ordering::Relaxed,
    );
    // Purge the arenas that are not the allocator's to free.
    arenas_collect(true);
}

/// `_mi_arena_contains`: is `p` inside any of the arenas?
#[cfg_attr(
    not(feature = "__testing"),
    allow(dead_code, reason = "the integration tests call it")
)]
pub fn arena_contains(p: *const u8) -> bool {
    (0..arena_get_count()).any(|i| {
        arena_from_index(i).is_some_and(|arena| {
            let start = arena.start.addr();
            start <= p.addr() && p.addr() - start < arena.size()
        })
    })
}

/// Does `[lo, hi)` meet the area of an arena?
fn overlaps_arena(lo: usize, hi: usize) -> bool {
    (0..arena_get_count()).any(|i| {
        arena_from_index(i).is_some_and(|arena| {
            let base = arena.area.base().addr();
            base < hi && lo - base.min(lo) < arena.area.size()
        })
    })
}

/* -----------------------------------------------------------
  Add an arena.
----------------------------------------------------------- */

/// `mi_arena_add`: claim the index of the next arena. `None` when the table
/// is full.
fn arena_add() -> Option<usize> {
    let mut i = ARENA_COUNT.load(Ordering::Relaxed);
    while i < MAX_ARENAS {
        match ARENA_COUNT.compare_exchange(i, i + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                crate::stats::main().arena_count.increase(1);
                return Some(i);
            }
            Err(cur) => i = cur,
        }
    }
    None
}

/// `mi_manage_os_memory_ex2`: make `area` an arena. Its bitmaps have room
/// for `capacity` blocks if that is more than the area holds. The area comes
/// back when no arena could be made of it.
fn manage_os_memory_ex2(
    area: Reservation,
    is_large: bool,
    numa_node: i32,
    exclusive: bool,
    memid: MemId,
    capacity: usize,
) -> Result<ArenaId, Reservation> {
    if crate::FIXED_REGION {
        return Err(area); // no arenas on a one-region target
    }
    let size = area.size();
    if size < ARENA_BLOCK_SIZE {
        crate::options::warning_message("rs_alloc: warning: the arena size is too small\n");
        return Err(area);
    }
    if size > MAX_ALLOC_SIZE {
        crate::options::error_message(ENOMEM, "the arena size is too large\n");
        return Err(area);
    }
    // Align the start up to a segment.
    let diff = area.base().addr().wrapping_neg() & (SEGMENT_SIZE - 1);
    if diff >= size || size - diff < ARENA_BLOCK_SIZE {
        crate::options::warning_message(
            "rs_alloc: warning: after alignment, the size of the arena becomes too small\n",
        );
        return Err(area);
    }
    let start = area.base().wrapping_add(diff);
    let size = size - diff;

    let bcount = size / ARENA_BLOCK_SIZE;
    let fields = bcount.max(capacity).div_ceil(FIELD_BITS);
    let Some(meta) = arena_meta(fields, memid.is_pinned) else {
        return Err(area);
    };
    let ArenaMeta {
        slot,
        blocks_inuse,
        blocks_dirty,
        blocks_abandoned,
        blocks_committed,
        blocks_purge,
    } = meta;

    // Initialise the committed bitmap.
    if let Some(committed) = blocks_committed
        && memid.initially_committed
    {
        for f in committed {
            f.store(usize::MAX, Ordering::Relaxed);
        }
    }
    // And claim the leftover blocks (so we never allocate there).
    let post = fields * FIELD_BITS - bcount;
    for bit in bcount..bcount + post {
        bitmap::bitmap_claim(blocks_inuse, 1, BitmapIndex::from_bit(bit));
    }

    let Some(i) = arena_add() else {
        return Err(area);
    };
    let id = arena_id_create(i);
    // SAFETY: `slot` is aligned and lies with the whole descriptor inside
    // words set aside for it alone (`arena_meta`), that live for the process
    // and are writable through a shared reference (`Field` is an atomic).
    // Nothing else names them until the store below publishes the pointer.
    unsafe {
        slot.write(Arena {
            id,
            memid,
            area,
            start,
            block_count: AtomicUsize::new(bcount),
            field_count: fields,
            numa_node,
            exclusive,
            is_large,
            search_idx: AtomicUsize::new(0),
            purge_expire: AtomicMsecs::new(0),
            blocks_inuse,
            blocks_dirty,
            blocks_committed,
            blocks_purge,
            blocks_abandoned,
            abandoned_visit_lock: abandon::Lock::new(),
        });
    }
    // `i < MAX_ARENAS`: `arena_add` claimed it below the bound.
    if let Some(s) = ARENAS.get(i) {
        s.store(slot, Ordering::Release);
    }
    Ok(id)
}

/// The metadata of an arena: room for its descriptor, and its bitmaps.
struct ArenaMeta {
    slot: *mut Arena,
    blocks_inuse: &'static [Field],
    blocks_dirty: &'static [Field],
    blocks_abandoned: &'static [Field],
    blocks_committed: Option<&'static [Field]>,
    blocks_purge: Option<&'static [Field]>,
}

/// Zeroed metadata for an arena of `fields` bitmap fields; three bitmaps
/// when the memory is `pinned`, five otherwise.
fn arena_meta(fields: usize, pinned: bool) -> Option<ArenaMeta> {
    let bitmaps: usize = if pinned { 3 } else { 5 };
    // The descriptor, padded so that it can be aligned inside the words,
    // then the bitmaps.
    let word = core::mem::size_of::<Field>();
    let header = (core::mem::size_of::<Arena>() + core::mem::align_of::<Arena>()).div_ceil(word);
    let words = bitmaps.checked_mul(fields)?.checked_add(header)?;
    let meta = arena_meta_zalloc(words)?;
    let (head, maps) = meta.split_at_checked(header)?;
    let (blocks_inuse, maps) = maps.split_at_checked(fields)?;
    let (blocks_dirty, maps) = maps.split_at_checked(fields)?;
    let (blocks_abandoned, maps) = maps.split_at_checked(fields)?;
    let (blocks_committed, blocks_purge) = if pinned {
        (None, None)
    } else {
        let (committed, maps) = maps.split_at_checked(fields)?;
        (Some(committed), Some(maps.get(..fields)?))
    };
    let base = head.as_ptr().cast::<u8>().cast_mut();
    let pad = base.addr().wrapping_neg() & (core::mem::align_of::<Arena>() - 1);
    if pad + core::mem::size_of::<Arena>() > core::mem::size_of_val(head) {
        return None;
    }
    Some(ArenaMeta {
        slot: base.wrapping_add(pad).cast::<Arena>(),
        blocks_inuse,
        blocks_dirty,
        blocks_abandoned,
        blocks_committed,
        blocks_purge,
    })
}

/// `mi_manage_os_memory_ex`: make memory the caller provides an arena. It is
/// never freed here. The memory is used from the first segment boundary, in
/// whole blocks. Returns the arena id.
///
/// A range the OS does not know as mapped, or that holds one of the
/// allocator's segments, is refused; nothing else about it can be checked.
///
/// # Safety
/// `[start, start + size)` is mapped memory that its owner cedes to the
/// allocator for the rest of the process, from this call on and whether or
/// not an arena is made of it: nothing else reads, writes, unmaps or
/// remaps it, and no other owner (a `Vec`, an allocator, a mapping a
/// library tracks) still holds it. With `is_committed`, the whole range is
/// committed; with `is_zero`, it reads as zeros.
#[allow(clippy::result_unit_err)] // C error-code mapping at the FFI edge
#[allow(
    clippy::fn_params_excessive_bools,
    reason = "mirrors mi_manage_os_memory_ex's C signature"
)]
pub unsafe fn manage_os_memory_ex(
    start: *mut u8,
    size: usize,
    is_committed: bool,
    is_large: bool,
    is_zero: bool,
    numa_node: i32,
    exclusive: bool,
) -> Result<ArenaId, ()> {
    if crate::FIXED_REGION || start.is_null() {
        return Err(());
    }
    // The whole blocks of the range, from its first segment boundary.
    let end = start.addr().checked_add(size).ok_or(())?;
    let lo = start
        .addr()
        .checked_next_multiple_of(SEGMENT_SIZE)
        .ok_or(())?;
    let hi = end & !(ARENA_BLOCK_SIZE - 1);
    if hi <= lo {
        crate::options::warning_message("rs_alloc: warning: the arena size is too small\n");
        return Err(());
    }
    let aligned = start.with_addr(lo);
    // Memory the allocator already manages, or addresses the OS does not
    // know, cannot become an arena: the next allocation would write a
    // segment header there. Managed means in an arena, used or not, or in a
    // segment of its own reservation; segments start on a boundary.
    if overlaps_arena(lo, hi)
        || (lo..hi)
            .step_by(SEGMENT_SIZE)
            .any(|a| crate::segment_map::contains(start.with_addr(a)))
        || !crate::os::range_is_reserved(aligned, hi - lo)
    {
        return Err(());
    }
    let mut memid = MemId::create(MemKind::External);
    memid.initially_committed = is_committed;
    memid.initially_zero = is_zero;
    memid.is_pinned = is_large;
    // SAFETY: `[aligned, hi)` lies inside `[start, start + size)`, which the
    // caller cedes for good (contract).
    let Some(area) = (unsafe { Reservation::external(aligned, hi - lo) }) else {
        return Err(());
    };
    // An area that makes no arena is the caller's again.
    manage_os_memory_ex2(area, is_large, numa_node, exclusive, memid, 0).map_err(|_| ())
}

/// `mi_reserve_os_memory_ex`: reserve `size` bytes of OS memory, rounded up
/// to whole blocks, as an arena. With `commit` it is committed up front,
/// else block by block as it is claimed. Returns the arena id.
#[allow(clippy::result_unit_err)] // C error-code mapping at the FFI edge
pub fn reserve_os_memory_ex(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
) -> Result<ArenaId, ()> {
    if crate::FIXED_REGION {
        return Err(()); // nothing to reserve from on a one-region target
    }
    let size = size
        .checked_next_multiple_of(ARENA_BLOCK_SIZE)
        .filter(|&s| s <= MAX_ALLOC_SIZE)
        .ok_or_else(|| {
            crate::options::error_message(ENOMEM, "memory reservation request is too large\n");
        })?;
    if size == 0 {
        return Err(());
    }
    let b = os::os_alloc_aligned(size, SEGMENT_SIZE, commit, allow_large).map_err(|_| ())?;
    let is_large = b.is_large();
    let mut memid = MemId::create(MemKind::Os {
        base: b.base(),
        size: b.size(),
    });
    memid.initially_committed = commit;
    memid.initially_zero = b.is_zero();
    memid.is_pinned = is_large;
    match manage_os_memory_ex2(b, is_large, -1, exclusive, memid, 0) {
        Ok(id) => {
            crate::options::verbose_message(format_args!(
                "reserved {} KiB memory{}\n",
                size.div_ceil(1024),
                if is_large { " (in large os pages)" } else { "" }
            ));
            Ok(id)
        }
        Err(b) => {
            if !commit {
                // `_mi_os_free_ex` with `still_committed` false: the free
                // takes the whole size off `committed`, which never counted
                // it.
                crate::stats::main().committed.increase(b.size());
            }
            let _ = os::os_free(b);
            crate::options::verbose_message(format_args!(
                "failed to reserve {} KiB memory\n",
                size.div_ceil(1024)
            ));
            Err(())
        }
    }
}

/// `mi_manage_os_memory`.
///
/// # Safety
/// As [`manage_os_memory_ex`].
#[cfg_attr(not(test), allow(dead_code, reason = "the unit tests call it"))]
#[allow(clippy::result_unit_err)] // C error-code mapping at the FFI edge
pub unsafe fn manage_os_memory(
    start: *mut u8,
    size: usize,
    is_committed: bool,
    is_large: bool,
    is_zero: bool,
    numa_node: i32,
) -> Result<ArenaId, ()> {
    // SAFETY: the caller's contract is `manage_os_memory_ex`'s.
    unsafe {
        manage_os_memory_ex(
            start,
            size,
            is_committed,
            is_large,
            is_zero,
            numa_node,
            false,
        )
    }
}

/// `mi_reserve_os_memory`.
#[allow(clippy::result_unit_err)] // C error-code mapping at the FFI edge
pub fn reserve_os_memory(size: usize, commit: bool, allow_large: bool) -> Result<ArenaId, ()> {
    reserve_os_memory_ex(size, commit, allow_large, false)
}

/// Adopt an OS block that cannot be returned to the host (wasm, where
/// `prim_free` is a no-op): its memory becomes free arena blocks, which is
/// what recycles it. [`crate::os::os_free`] calls this where
/// `prim::FREE_RETURNS_MEMORY` is false. Upstream has no counterpart.
///
/// A block that starts where an arena made here ends extends that arena in
/// place, within the room its bitmaps have: consecutive `memory.grow`
/// reservations are contiguous, so a grow-and-free pattern fills one arena
/// and not the table. Otherwise the block becomes an arena of its own. The
/// blocks are not zero.
///
/// Returns the arena id, or the block back when it is not whole segments on
/// a segment boundary, or when the table is full.
pub(crate) fn adopt_os_block(block: Reservation) -> Result<ArenaId, Reservation> {
    let (addr, size) = (block.base().addr(), block.size());
    if !addr.is_multiple_of(SEGMENT_SIZE) || !size.is_multiple_of(SEGMENT_SIZE) {
        return Err(block);
    }
    let n = size / ARENA_BLOCK_SIZE;
    // One extension at a time: two would both start from the same count.
    while ADOPT_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let extended = (0..arena_get_count()).find_map(|i| {
        let arena = arena_from_index(i)?;
        let adopted = matches!(arena.memid.kind, MemKind::Os { .. }) && !arena.memid.initially_zero;
        let bcount = arena.block_count.load(Ordering::Acquire);
        if arena.exclusive
            || !adopted
            || arena.start.addr().checked_add(arena_block_size(bcount))? != addr
            || bcount.checked_add(n)? > arena.field_count * FIELD_BITS
        {
            return None;
        }
        // The new blocks are in use (the bits past the count are). Give
        // them their state, then the count, then release them: a claim
        // sees a block only once all of it is published.
        let first = BitmapIndex::from_bit(bcount);
        if let Some(committed) = arena.blocks_committed {
            bitmap::bitmap_claim_across(committed, n, first);
        }
        if let Some(purge) = arena.blocks_purge {
            bitmap::bitmap_unclaim_across(purge, n, first);
        }
        arena.block_count.store(bcount + n, Ordering::Release);
        bitmap::bitmap_unclaim_across(arena.blocks_inuse, n, first);
        Some(arena.id)
    });
    ADOPT_LOCK.store(false, Ordering::Release);
    if let Some(id) = extended {
        // The arena names the memory now, past the end of its `area`.
        let _ = block.into_raw_parts();
        return Ok(id);
    }
    // No arena ends here: the block becomes its own. It arrives committed
    // and it held data.
    let mut memid = MemId::create(MemKind::Os {
        base: block.base(),
        size,
    });
    memid.initially_committed = true;
    memid.is_pinned = !crate::OS_PAGES;
    manage_os_memory_ex2(block, false, -1, false, memid, ADOPT_CAPACITY)
}

/* -----------------------------------------------------------
  Debugging
----------------------------------------------------------- */

/// `mi_debug_show_bitmap`: one line a field, `x` for a set bit. Returns the
/// number of set bits.
fn debug_show_bitmap(header: &str, block_count: usize, fields: &[Field]) -> usize {
    use core::fmt::Write as _;
    let mut line = crate::stats::Text::<128>::new();
    let _ = writeln!(line, "rs_alloc:   {header}:");
    crate::options::out_fmt(line.as_str());
    let mut bcount = 0;
    let mut inuse_count = 0;
    for f in fields {
        let field = f.load(Ordering::Relaxed);
        let mut line = crate::stats::Text::<128>::new();
        let _ = line.write_str("rs_alloc:     ");
        for bit in 0..FIELD_BITS {
            let c = if bcount >= block_count {
                ' '
            } else if field & (1usize << bit) != 0 {
                inuse_count += 1;
                'x'
            } else {
                '.'
            };
            let _ = line.write_char(c);
            bcount += 1;
        }
        let _ = line.write_char('\n');
        crate::options::out_fmt(line.as_str());
    }
    let mut line = crate::stats::Text::<128>::new();
    let _ = writeln!(line, "rs_alloc:     total ('x'): {inuse_count}");
    crate::options::out_fmt(line.as_str());
    inuse_count
}

/// `mi_debug_show_arenas`: print each arena's blocks in use and committed
/// blocks.
pub fn debug_show_arenas() {
    use core::fmt::Write as _;
    let mut inuse_total = 0;
    for i in 0..arena_get_count() {
        let Some(arena) = arena_from_index(i) else {
            break;
        };
        // Relaxed: a report.
        let block_count = arena.block_count.load(Ordering::Relaxed);
        let mut line = crate::stats::Text::<128>::new();
        let _ = writeln!(
            line,
            "rs_alloc: arena {i}: {block_count} blocks of size {}MiB (in {} fields) {}",
            ARENA_BLOCK_SIZE / (1024 * 1024),
            arena.field_count,
            if arena.memid.is_pinned {
                ", pinned"
            } else {
                ""
            }
        );
        crate::options::out_fmt(line.as_str());
        inuse_total += debug_show_bitmap("inuse blocks", block_count, arena.blocks_inuse);
        if let Some(committed) = arena.blocks_committed {
            debug_show_bitmap("committed blocks", block_count, committed);
        }
    }
    let mut line = crate::stats::Text::<128>::new();
    let _ = writeln!(line, "rs_alloc: total inuse blocks    : {inuse_total}");
    crate::options::out_fmt(line.as_str());
}

/* -----------------------------------------------------------
  Reserve a huge page arena.
----------------------------------------------------------- */

/// `mi_reserve_huge_os_pages_at_ex`: reserve `pages` GiB as an arena. There
/// are no huge OS pages here: the memory is ordinary, committed up front,
/// and `numa_node` is recorded only. `Err` holds the error code.
pub fn reserve_huge_os_pages_at_ex(
    pages: usize,
    numa_node: i32,
    _timeout_msecs: usize,
    exclusive: bool,
) -> Result<ArenaId, i32> {
    if pages == 0 {
        return Ok(ARENA_ID_NONE);
    }
    let numa_node = numa_node.max(-1);
    let reserved = pages
        .checked_mul(1 << 30)
        .and_then(|size| reserve_os_memory_ex(size, true, true, exclusive).ok());
    let Some(id) = reserved else {
        crate::options::warning_message("rs_alloc: warning: failed to reserve huge pages\n");
        return Err(ENOMEM);
    };
    crate::options::verbose_message(format_args!(
        "numa node {numa_node}: reserved {pages} GiB huge pages (of the {pages} GiB requested)\n"
    ));
    Ok(id)
}

/// `mi_reserve_huge_os_pages_at`.
pub fn reserve_huge_os_pages_at(
    pages: usize,
    numa_node: i32,
    timeout_msecs: usize,
) -> Result<(), i32> {
    reserve_huge_os_pages_at_ex(pages, numa_node, timeout_msecs, false).map(|_| ())
}

/// `mi_reserve_huge_os_pages_interleave`: reserve `pages` GiB spread evenly
/// over `numa_nodes` nodes (0: the nodes the OS reports).
pub fn reserve_huge_os_pages_interleave(
    pages: usize,
    numa_nodes: usize,
    timeout_msecs: usize,
) -> Result<(), i32> {
    if pages == 0 {
        return Ok(());
    }
    // Pages per NUMA node.
    let numa_count = if numa_nodes > 0 && i32::try_from(numa_nodes).is_ok() {
        numa_nodes
    } else {
        crate::prim::prim_numa_node_count().max(1)
    };
    let pages_per = pages / numa_count;
    let pages_mod = pages % numa_count;
    let timeout_per = if timeout_msecs == 0 {
        0
    } else {
        timeout_msecs / numa_count + 50
    };
    // Reserve evenly among the nodes.
    let mut left = pages;
    for numa_node in 0..numa_count {
        if left == 0 {
            break;
        }
        let node_pages = pages_per + usize::from(numa_node < pages_mod);
        reserve_huge_os_pages_at(node_pages, numa_node as i32, timeout_per)?;
        left = left.saturating_sub(node_pages);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod adopt_tests {
    use super::*;

    /// One lock for the adoption tests and for every test that sets a
    /// process-wide option or needs a block of an arena it adopted to stay
    /// free: adopted arenas are not exclusive, and two adopted OS blocks can
    /// be adjacent, in which case the second extends the first's arena.
    pub fn lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// For the block of an arena at `p`: (committed, scheduled for a
    /// purge). `None` outside the arenas.
    pub fn block_state(p: *const u8) -> Option<(bool, bool)> {
        (0..arena_get_count()).find_map(|i| {
            let arena = arena_from_index(i)?;
            let off = p.addr().checked_sub(arena.start.addr())?;
            if off >= arena.size() {
                return None;
            }
            let idx = BitmapIndex::from_bit(off / ARENA_BLOCK_SIZE);
            Some((
                arena
                    .blocks_committed
                    .is_none_or(|c| bitmap::bitmap_is_claimed(c, 1, idx)),
                arena
                    .blocks_purge
                    .is_some_and(|c| bitmap::bitmap_is_claimed(c, 1, idx)),
            ))
        })
    }

    /// [`super::alloc`], the claim given up for its address and memid.
    pub fn alloc(
        size: usize,
        commit: bool,
        allow_large: bool,
        id: ArenaId,
    ) -> Option<(*mut u8, MemId)> {
        super::arena_alloc(size, commit, allow_large, id).map(|c| {
            let (p, _, memid) = c.into_raw_parts();
            (p, memid)
        })
    }

    /// Take back and release a test's own claim from its raw parts.
    pub fn release(p: *mut u8, size: usize, committed_size: usize, memid: MemId) {
        // SAFETY: every test frees a block it claimed and no longer uses, or
        // a range the arena refuses before it touches it.
        if let Some(c) = unsafe { Claim::from_raw_parts(p, size, memid) } {
            c.release(committed_size);
        }
    }

    /// Write `byte` over the first `len` bytes at `p`.
    pub fn fill(p: *mut u8, byte: u8, len: usize) {
        // SAFETY: every test fills the start of a committed block it holds.
        unsafe { p.write_bytes(byte, len) };
    }

    /// Claim blocks of arena `id` one at a time until it has none left.
    fn drain(id: ArenaId) -> Vec<(*mut u8, MemId)> {
        let mut held = Vec::new();
        while let Some(got) = alloc(ARENA_BLOCK_SIZE, true, false, id) {
            held.push(got);
            assert!(
                held.len() <= ADOPT_CAPACITY,
                "drain exceeded the arena's capacity"
            );
        }
        held
    }

    fn free_all(held: &[(*mut u8, MemId)]) {
        for &(p, memid) in held {
            release(p, ARENA_BLOCK_SIZE, ARENA_BLOCK_SIZE, memid);
        }
    }

    fn addrs_in(held: &[(*mut u8, MemId)], ours: &[usize]) -> Vec<usize> {
        let mut got: Vec<usize> = held
            .iter()
            .map(|&(p, _)| p.addr())
            .filter(|a| ours.contains(a))
            .collect();
        got.sort_unstable();
        got
    }

    /// An adopted OS block comes back from the arena, block by block, and
    /// never as zero memory: it held data.
    #[test]
    fn adopted_block_recycles_through_the_arena() {
        let _g = lock();
        let b = os::os_alloc_aligned(2 * SEGMENT_SIZE, SEGMENT_SIZE, true, false)
            .expect("test reservation");
        let ours = [b.base().addr(), b.base().addr() + SEGMENT_SIZE];
        let id = adopt_os_block(b).expect("adoptable block");
        for round in 0..3 {
            let held = drain(id);
            assert_eq!(
                addrs_in(&held, &ours),
                ours,
                "round {round}: adopted blocks not recycled"
            );
            for &(p, memid) in &held {
                if ours.contains(&p.addr()) {
                    assert!(!memid.initially_zero, "an adopted block claimed to be zero");
                    assert!(memid.initially_committed);
                }
            }
            free_all(&held);
        }
        // Not freed: an arena holds its memory for the life of the process.
    }

    /// A block that starts where an adopted arena ends extends it: the same
    /// id, a larger area.
    #[test]
    fn adjacent_adoption_extends_in_place() {
        let _g = lock();
        let b = os::os_alloc_aligned(3 * SEGMENT_SIZE, SEGMENT_SIZE, true, false)
            .expect("test reservation");
        let (base, _) = b.into_raw_parts();
        // SAFETY: the two pieces split the test reservation, each handed on
        // once.
        let (lo, hi) = unsafe {
            (
                Reservation::from_raw_parts(base, SEGMENT_SIZE).expect("head"),
                Reservation::from_raw_parts(base.wrapping_add(SEGMENT_SIZE), 2 * SEGMENT_SIZE)
                    .expect("tail"),
            )
        };
        let b_ptr = base;
        let first = adopt_os_block(lo).expect("first block");
        let second = adopt_os_block(hi).expect("adjacent block");
        // The arena that ends at `mid` is unique, so wherever the first
        // block landed, the second lands there too.
        assert_eq!(
            first, second,
            "an adjacent block made a new arena instead of extending"
        );
        let (base, sz) = arena_area(first);
        assert!(
            base.addr() <= b_ptr.addr() && base.addr() + sz >= b_ptr.addr() + 3 * SEGMENT_SIZE,
            "the extension did not publish the larger area"
        );
        assert!(arena_contains(b_ptr.wrapping_add(3 * SEGMENT_SIZE - 1)));
        let ours = [
            b_ptr.addr(),
            b_ptr.addr() + SEGMENT_SIZE,
            b_ptr.addr() + 2 * SEGMENT_SIZE,
        ];
        let held = drain(first);
        assert_eq!(
            addrs_in(&held, &ours),
            ours,
            "the extended arena did not serve all three blocks"
        );
        free_all(&held);
        // The extension is contiguous with what it extends: one run.
        // Its claim lends ranges across the end of the first block's
        // reservation, and none past the run.
        let mut c =
            super::arena_alloc(3 * ARENA_BLOCK_SIZE, true, false, first).expect("a run of three");
        let whole = c
            .range(0, 3 * ARENA_BLOCK_SIZE)
            .map(|r| (r.span().ptr(), r.span().len()));
        assert_eq!(whole, Some((c.ptr(), 3 * ARENA_BLOCK_SIZE)));
        let tail = c
            .range(ARENA_BLOCK_SIZE, 2 * ARENA_BLOCK_SIZE)
            .map(|r| r.span().ptr());
        assert_eq!(tail, Some(c.ptr().wrapping_add(ARENA_BLOCK_SIZE)));
        assert!(c.range(0, 3 * ARENA_BLOCK_SIZE + 1).is_none());
        assert!(c.range(3 * ARENA_BLOCK_SIZE, 1).is_none());
        c.release(3 * ARENA_BLOCK_SIZE);
    }

    /// A block that is not whole segments on a segment boundary is refused,
    /// so `os::os_free` goes on to the prim.
    #[test]
    fn ragged_blocks_are_refused() {
        let _g = lock();
        let ps = os::os_page_size();
        let b = os::os_alloc_aligned(SEGMENT_SIZE, SEGMENT_SIZE, true, false)
            .expect("test reservation");
        let (base, _) = b.into_raw_parts();
        // SAFETY: views of the test reservation, each handed back by the
        // refusal; the last one is the whole of it, released once.
        unsafe {
            let misaligned = Reservation::from_raw_parts(base.wrapping_add(ps), SEGMENT_SIZE - ps)
                .expect("misaligned view");
            assert!(adopt_os_block(misaligned).is_err());
            let half = Reservation::from_raw_parts(base, SEGMENT_SIZE / 2).expect("half view");
            assert!(adopt_os_block(half).is_err());
            let whole = Reservation::from_raw_parts(base, SEGMENT_SIZE).expect("whole");
            os::os_free(whole).expect("native free");
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::adopt_tests::{alloc, fill, release};
    use super::*;
    use crate::os::test_hooks::fail_next_commits;

    const B: usize = ARENA_BLOCK_SIZE;

    /// A purge pass claims the blocks it purges, in every arena, and a test
    /// below sets a `purge_delay` of 1 ms for the process: a test that
    /// counts on finding its arena's blocks free holds the lock those tests
    /// hold.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        adopt_tests::lock()
    }

    fn bit_of(id: ArenaId, p: *mut u8) -> (&'static Arena, BitmapIndex) {
        let arena = arena_from_index(arena_id_index(id)).expect("a live arena");
        let bit = (p.addr() - arena.start.addr()) / B;
        (arena, BitmapIndex::from_bit(bit))
    }

    fn is_committed(id: ArenaId, p: *mut u8) -> bool {
        let (arena, idx) = bit_of(id, p);
        bitmap::bitmap_is_claimed(arena.blocks_committed.expect("not pinned"), 1, idx)
    }

    fn is_scheduled(id: ArenaId, p: *mut u8) -> bool {
        let (arena, idx) = bit_of(id, p);
        bitmap::bitmap_is_claimed(arena.blocks_purge.expect("not pinned"), 1, idx)
    }

    #[test]
    fn ids_are_indices_plus_one() {
        assert_eq!(arena_id_index(ARENA_ID_NONE), MAX_ARENAS);
        assert_eq!(arena_id_index(-3), MAX_ARENAS);
        assert_eq!(arena_id_index(arena_id_create(7)), 7);
        assert!(arena_id_is_suitable(3, false, ARENA_ID_NONE));
        assert!(!arena_id_is_suitable(3, true, ARENA_ID_NONE));
        assert!(arena_id_is_suitable(3, true, 3));
        assert!(!arena_id_is_suitable(3, false, 4));
        let os = MemId::create(MemKind::Os {
            base: ptr::null_mut(),
            size: 0,
        });
        assert!(arena_memid_is_suitable(os, ARENA_ID_NONE));
        assert!(!arena_memid_is_suitable(os, 1));
        assert_eq!(arena_area(ARENA_ID_NONE), (ptr::null_mut(), 0));
        assert_eq!(arena_area(MAX_ARENAS as ArenaId + 1), (ptr::null_mut(), 0));
    }

    #[test]
    fn the_static_area_hands_out_zero_words_until_it_is_full() {
        assert!(arena_static_zalloc(0).is_none());
        assert!(arena_static_zalloc(ARENA_STATIC_WORDS + 1).is_none());
        if let Some(words) = arena_static_zalloc(3) {
            assert_eq!(words.len(), 3);
            assert!(words.iter().all(|w| w.load(Ordering::Relaxed) == 0));
        }
    }

    /// A reserve-only arena commits a block when it is claimed with
    /// `commit`, the block is usable end to end, and it comes back
    /// committed and no longer zero.
    #[test]
    fn a_reserve_only_arena_commits_on_claim() {
        let _g = serial();
        let id = reserve_os_memory_ex(2 * B, false, false, true).expect("reserve-only arena");
        let (base, size) = arena_area(id);
        assert_eq!(size, 2 * B);
        assert!(
            !is_committed(id, base),
            "a reserve-only arena started committed"
        );

        let (p, memid) = alloc(B, true, false, id).expect("first claim");
        assert_eq!(p, base);
        assert!(memid.initially_zero, "a never-used block is zero");
        assert!(memid.initially_committed);
        assert!(
            arena_memid_is_suitable(memid, id) && !arena_memid_is_suitable(memid, ARENA_ID_NONE)
        );
        assert!(is_committed(id, p), "the claim did not record the commit");
        fill(p, 0xA5, 1);
        fill(p.wrapping_add(B - 1), 0x5A, 1);
        release(p, B, B, memid);
        let (q, memid) = alloc(B, true, false, id).expect("second claim");
        assert_eq!(q, p, "the free block was not reused");
        assert!(!memid.initially_zero, "a reused block claimed to be zero");
        assert!(memid.initially_committed && is_committed(id, q));
        release(q, B, B, memid);

        // Not restricted to the arena: an exclusive arena is not used.
        let (r, memid) = alloc(B, true, false, ARENA_ID_NONE).expect("unrestricted");
        assert!(!(base.addr()..base.addr() + size).contains(&r.addr()));
        release(r, B, B, memid);
    }

    /// A refused commit hands the blocks out as not committed, and they are
    /// marked so; freed as such, the next claim commits them.
    #[test]
    fn a_refused_commit_is_not_initially_committed() {
        let _g = serial();
        let id = reserve_os_memory_ex(2 * B, false, false, true).expect("reserve-only arena");
        fail_next_commits(1);
        let (p, memid) = alloc(2 * B, true, false, id).expect("the claim itself succeeds");
        fail_next_commits(0);
        assert!(!memid.initially_committed, "committed without a commit");
        assert!(!is_committed(id, p) && !is_committed(id, p.wrapping_add(B)));
        release(p, 2 * B, 0, memid);
        let (q, memid) = alloc(2 * B, true, false, id).expect("the blocks are free again");
        assert_eq!(q, p);
        assert!(memid.initially_committed && is_committed(id, q));
        release(q, 2 * B, 2 * B, memid);
    }

    /// A refused commit of a partly committed range rolls the commit state
    /// of the whole range back: the block that was committed loses its bit,
    /// and the next claim commits both.
    #[test]
    fn a_refused_partial_commit_rolls_back_the_whole_range() {
        let _g = serial();
        let id = reserve_os_memory_ex(2 * B, false, false, true).expect("reserve-only arena");
        let (p, memid) = alloc(B, true, false, id).expect("first block");
        release(p, B, B, memid);
        assert!(is_committed(id, p) && !is_committed(id, p.wrapping_add(B)));
        fail_next_commits(1);
        let (q, memid) = alloc(2 * B, true, false, id).expect("the claim itself succeeds");
        fail_next_commits(0);
        assert_eq!(q, p);
        assert!(!memid.initially_committed, "committed without a commit");
        assert!(
            !is_committed(id, q) && !is_committed(id, q.wrapping_add(B)),
            "a refused commit left a bit set"
        );
        release(q, 2 * B, 0, memid);
        let (q, memid) = alloc(2 * B, true, false, id).expect("the blocks are free again");
        assert!(memid.initially_committed && is_committed(id, q.wrapping_add(B)));
        release(q, 2 * B, 2 * B, memid);
    }

    /// A claim without `commit` reports whether the whole range is
    /// committed, and a partly committed range is handed out as not
    /// committed at all.
    #[test]
    fn a_claim_without_commit_reports_the_commit_state() {
        let _g = serial();
        let id = reserve_os_memory_ex(2 * B, false, false, true).expect("reserve-only arena");
        let (p, memid) = alloc(B, false, false, id).expect("claim");
        assert!(!memid.initially_committed);
        release(p, B, 0, memid);
        // Commit the first block only.
        let (p, memid) = alloc(B, true, false, id).expect("claim");
        release(p, B, B, memid);
        assert!(is_committed(id, p) && !is_committed(id, p.wrapping_add(B)));
        let (q, memid) = alloc(2 * B, false, false, id).expect("both blocks");
        assert_eq!(q, p);
        assert!(!memid.initially_committed);
        assert!(!is_committed(id, q), "a partly committed range kept a bit");
        release(q, 2 * B, 0, memid);
        // All committed: reported as such.
        let (q, memid) = alloc(2 * B, true, false, id).expect("both blocks");
        release(q, 2 * B, 2 * B, memid);
        let (q, memid) = alloc(2 * B, false, false, id).expect("both blocks");
        assert!(memid.initially_committed);
        // A partly committed free marks all of it uncommitted.
        release(q, 2 * B, B, memid);
        assert!(!is_committed(id, q) && !is_committed(id, q.wrapping_add(B)));
    }

    /// A free that does not match the bitmaps changes nothing.
    #[test]
    fn a_mismatched_free_is_refused() {
        let _g = serial();
        let id = reserve_os_memory_ex(2 * B, true, false, true).expect("arena");
        let (p, memid) = alloc(B, true, false, id).expect("claim");
        let (arena, idx) = bit_of(id, p);
        let inuse = || bitmap::bitmap_is_claimed(arena.blocks_inuse, 1, idx);
        // None of these frees matches a live allocation other than the last,
        // and a refused free touches no memory.
        release(p, 0, 0, memid);
        release(ptr::null_mut(), B, B, memid);
        assert!(inuse());
        // More blocks than the arena has, and a block past its end.
        release(p, 3 * B, 3 * B, memid);
        release(p, usize::MAX, 0, memid);
        let mut past = memid;
        past.kind = MemKind::Arena {
            id,
            block_index: 2,
            is_exclusive: true,
        };
        release(p, B, B, past);
        let mut unknown = memid;
        unknown.kind = MemKind::Arena {
            id: MAX_ARENAS as ArenaId,
            block_index: 0,
            is_exclusive: true,
        };
        release(p, B, B, unknown);
        assert!(inuse());
        // Two blocks of which one is free.
        release(p, 2 * B, 2 * B, memid);
        assert!(inuse(), "a free of a partly free range released a block");
        release(p, B, B, memid);
        assert!(!inuse());
        // Freed twice.
        release(p, B, B, memid);
        let (q, memid) = alloc(2 * B, true, false, id).expect("both blocks, once");
        assert!(
            alloc(B, true, false, id).is_none(),
            "a block was freed twice"
        );
        release(q, 2 * B, 2 * B, memid);
    }

    /// A run of blocks may cross bitmap fields, and the blocks past the
    /// arena's end are never handed out.
    #[test]
    #[cfg_attr(miri, ignore)] // the mock prim backs the whole reservation
    fn a_run_crosses_bitmap_fields() {
        let _g = serial();
        let blocks = FIELD_BITS + 6;
        let Ok(id) = reserve_os_memory_ex(blocks * B, false, false, true) else {
            return; // no address space for it
        };
        let (base, size) = arena_area(id);
        assert_eq!(size, blocks * B);
        let (a, ma) = alloc((FIELD_BITS - 4) * B, false, false, id).expect("most of field 0");
        assert_eq!(a, base);
        let (b, mb) = alloc(10 * B, false, false, id).expect("a run across the fields");
        assert_eq!(b, base.wrapping_add((FIELD_BITS - 4) * B));
        assert!(alloc(B, false, false, id).is_none(), "a block past the end");
        release(a, (FIELD_BITS - 4) * B, 0, ma);
        release(b, 10 * B, 0, mb);
        let (all, m) = alloc(blocks * B, false, false, id).expect("the whole arena");
        assert_eq!(all, base);
        assert!(alloc(blocks * B + 1, false, false, id).is_none());
        release(all, blocks * B, 0, m);
    }

    /// Runs claimed from several threads never overlap.
    #[test]
    #[cfg_attr(miri, ignore)] // real threads; the mock prim backs the reservation
    fn concurrent_runs_are_disjoint() {
        use std::sync::Arc;
        let _g = serial();
        let blocks = 2 * FIELD_BITS;
        let Ok(id) = reserve_os_memory_ex(blocks * B, false, false, true) else {
            return;
        };
        let base = arena_area(id).0.addr();
        let owners: Arc<Vec<AtomicUsize>> =
            Arc::new((0..blocks).map(|_| AtomicUsize::new(0)).collect());
        #[allow(clippy::needless_collect, reason = "spawn them all before joining")]
        let threads: Vec<_> = (1..=4usize)
            .map(|t| {
                let owners = owners.clone();
                std::thread::spawn(move || {
                    for round in 0..300 {
                        let n = 1 + (round * 5 + t * 11) % (FIELD_BITS / 2 + 5);
                        let Some((p, memid)) = alloc(n * B, false, false, id) else {
                            continue;
                        };
                        let first = (p.addr() - base) / B;
                        for o in &owners[first..first + n] {
                            assert_eq!(o.swap(t, Ordering::AcqRel), 0);
                        }
                        for o in &owners[first..first + n] {
                            assert_eq!(o.swap(0, Ordering::AcqRel), t);
                        }
                        release(p, n * B, 0, memid);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("no overlap");
        }
        let (all, m) = alloc(blocks * B, false, false, id).expect("every block is free again");
        release(all, blocks * B, 0, m);
    }

    /// A freed block is scheduled, stays committed until `purge_delay *
    /// arena_purge_mult` has passed, and is purged at once by a forced
    /// collect. A claim unschedules it.
    #[test]
    #[cfg_attr(miri, ignore)] // real time: the mock prim's clock counts calls
    fn a_freed_block_is_purged_after_the_delay_or_when_forced() {
        // The tests that set the process-wide `purge_delay` share this lock.
        let _g = adopt_tests::lock();
        let id = reserve_os_memory_ex(B, true, false, true).expect("committed arena");
        let (delay, mult) = (
            crate::options::option_get(15),
            crate::options::option_get(24),
        );
        // Another thread's pass can hold the purge guard: try again.
        let collect_until = |force: bool, p: *mut u8| {
            for _ in 0..1000 {
                arenas_collect(force);
                if !is_scheduled(id, p) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            false
        };

        // Due: freed under a 1 ms delay, purged by an unforced collect. The
        // global expiry is what an earlier test with a long delay left.
        crate::options::option_set(15, 1);
        crate::options::option_set(24, 1);
        ARENAS_PURGE_EXPIRE.store(0, Ordering::Release);
        let (p, memid) = alloc(B, true, false, id).expect("claim");
        fill(p, 0x5A, 4096);
        release(p, B, B, memid);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(collect_until(false, p), "an expired block was not purged");

        crate::options::option_set(15, 6_000);
        crate::options::option_set(24, 10);
        assert_eq!(arena_purge_delay(), 60_000);
        let (q, memid) = alloc(B, true, false, id).expect("claim");
        assert_eq!(q, p);
        fill(q, 0x5A, 4096);
        release(q, B, B, memid);
        assert!(is_scheduled(id, p) && is_committed(id, p));
        arenas_collect(false);
        assert!(is_scheduled(id, p), "a block was purged before its delay");

        // A claim takes the block off the schedule.
        let (q, memid) = alloc(B, true, false, id).expect("claim");
        assert_eq!(q, p);
        assert!(!is_scheduled(id, q));
        release(q, B, B, memid);
        assert!(is_scheduled(id, p));

        // Forced: purged now.
        assert!(collect_until(true, p), "a forced collect did not purge");
        let (q, memid) = alloc(B, true, false, id).expect("claim after the purge");
        assert!(memid.initially_committed && is_committed(id, q));
        if crate::options::option_is_enabled(5) && cfg!(target_os = "linux") {
            // SAFETY: committed again by the claim if the purge decommitted it.
            let first = unsafe { q.read() };
            assert_eq!(first, 0, "a decommitted block kept its contents");
        }
        fill(q, 0xA5, 4096);

        // No purging at all under a negative delay.
        crate::options::option_set(15, -1);
        release(q, B, B, memid);
        assert!(!is_scheduled(id, q));

        // At once under a zero delay: nothing is left scheduled.
        crate::options::option_set(15, 0);
        let (q, memid) = alloc(B, true, false, id).expect("claim");
        release(q, B, B, memid);
        assert!(!is_scheduled(id, q));

        crate::options::option_set(15, delay);
        crate::options::option_set(24, mult);
    }

    /// Caller memory becomes an arena from its first segment boundary, and
    /// is committed on claim when it was not.
    #[test]
    fn managed_memory_is_used_in_whole_blocks() {
        let _g = serial();
        let b = os::os_alloc_aligned(3 * B, SEGMENT_SIZE, false, false).expect("test reservation");
        // Handed over to the arena for the rest of the process.
        let (b_ptr, _) = b.into_raw_parts();
        let ps = os::os_page_size();
        // SAFETY: `b` is this test's reservation, given up here.
        let id = unsafe {
            manage_os_memory_ex(
                b_ptr.wrapping_add(ps),
                3 * B - ps,
                false,
                false,
                true,
                -1,
                true,
            )
        }
        .expect("managed arena");
        assert_eq!(arena_area(id), (b_ptr.wrapping_add(B), 2 * B));
        let (p, memid) = alloc(2 * B, true, false, id).expect("both blocks");
        assert!(memid.initially_committed && memid.initially_zero);
        fill(p, 1, 1);
        release(p, 2 * B, 2 * B, memid);
        // Less than a block is refused.
        // SAFETY: refused on its size and its null base before the range is
        // read (no whole block; no memory).
        unsafe {
            assert!(manage_os_memory_ex(b_ptr, B - ps, true, false, false, -1, false).is_err());
            assert!(manage_os_memory(ptr::null_mut(), B, true, false, false, -1).is_err());
        }
    }

    #[test]
    fn zero_and_oversized_requests_fail() {
        assert!(alloc(0, true, false, ARENA_ID_NONE).is_none());
        assert!(reserve_os_memory(0, false, false).is_err());
        assert!(reserve_os_memory_ex(usize::MAX, false, false, false).is_err());
        assert!(reserve_os_memory_ex(MAX_ALLOC_SIZE, false, false, false).is_err());
        // A heap in an arena that does not exist gets nothing.
        assert!(alloc(B, true, false, MAX_ARENAS as ArenaId).is_none());
        assert!(alloc(B, true, false, -1).is_none());
        assert_eq!(
            reserve_huge_os_pages_at_ex(0, 0, 0, false),
            Ok(ARENA_ID_NONE)
        );
        assert_eq!(reserve_huge_os_pages_interleave(0, 0, 0), Ok(()));
        assert_eq!(reserve_huge_os_pages_at(usize::MAX, 0, 0), Err(ENOMEM));
    }

    /// A claim lends ranges of its own bytes only, from arena blocks or from
    /// an OS reservation, and its raw parts take it back.
    #[test]
    fn claim_ranges_stay_inside_the_claim() {
        let _g = serial();
        let ps = os::os_page_size();
        let id = reserve_os_memory_ex(3 * B, false, false, true).expect("reserve-only arena");
        let mut c = super::arena_alloc(2 * B, true, false, id).expect("two blocks");
        assert_eq!(c.size(), 2 * B);
        let p = c.ptr();
        assert_eq!(c.range(0, 2 * B).map(|r| r.span().ptr()), Some(p));
        assert_eq!(
            c.range(B, B).map(|r| r.span().ptr()),
            Some(p.wrapping_add(B))
        );
        // A length rounds up to whole OS pages, which must fit too.
        assert!(c.range(2 * B - ps, 1).is_some());
        assert!(c.range(2 * B - ps + 1, ps).is_none());
        assert!(c.range(B, B + 1).is_none());
        assert!(c.range(0, 0).is_none());
        assert!(c.range(usize::MAX, 1).is_none());
        assert!(c.range(1, usize::MAX).is_none());
        let (p, size, memid) = c.into_raw_parts();
        // SAFETY: the claim given up above, taken back once.
        let c = unsafe { Claim::from_raw_parts(p, size, memid) }.expect("the claim");
        c.release(2 * B);

        // An OS claim past an `align_offset` holds the rest of its
        // reservation.
        let mut c =
            super::arena_alloc_aligned(B, B, ps, true, false, ARENA_ID_NONE).expect("OS memory");
        assert!(matches!(c.memid().kind, MemKind::Os { .. }));
        assert_eq!(c.ptr().addr() % B, B - ps);
        let size = c.size();
        assert!(size >= B);
        assert!(c.range(0, size).is_some());
        assert!(c.range(0, size + 1).is_none());
        assert!(c.range(size, 1).is_none());
        c.release(size);
    }

    /// The bounds `proofs::arena_run_bytes_*` prove, at the edges.
    #[test]
    fn run_bytes_at_the_edges() {
        let (bs, ps) = (1usize << 22, 4096);
        // Two blocks at block 1 of four, at 0x1000_0000.
        let at = |offset, len| run_bytes(0x1000_0000, 4, bs, 1, 2, offset, len, ps);
        assert_eq!(at(0, 2 * bs), Some(0x1000_0000 + bs));
        assert_eq!(at(2 * bs - ps, 1), Some(0x1000_0000 + 3 * bs - ps));
        assert_eq!(at(2 * bs - ps + 1, ps), None);
        assert_eq!(at(0, 0), None);
        assert_eq!(at(usize::MAX, 1), None);
        assert_eq!(run_bytes(0, 4, bs, 3, 2, 0, 1, ps), None, "past the arena");
        assert_eq!(run_bytes(0, 4, bs, usize::MAX, 2, 0, 1, ps), None);
        assert_eq!(
            run_bytes(usize::MAX - bs, 4, bs, 0, 1, 0, 1, ps),
            None,
            "an arena end that does not fit a word"
        );
    }
}
