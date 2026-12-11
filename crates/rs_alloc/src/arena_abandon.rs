//! Abandoned segments (`arena-abandon.c`), a child module of `arena` as the C
//! file is included from `arena.c`.
//!
//! A segment whose owner has ended still has live blocks. It is reclaimed
//! when a thread needs a segment, or when a thread frees one of its blocks
//! (`abandoned_reclaim_on_free`). A segment in arena memory is marked in its
//! arena's `blocks_abandoned` bitmap; any other segment goes on its
//! subprocess's `abandoned_os_list`, under `abandoned_os_lock`. Reclaiming
//! and visiting scan the bitmaps, then the list, with a [`FieldCursor`].
//!
//! Subprocesses are a fixed table of [`MAX_SUBPROCS`] entries indexed by id
//! (upstream allocates each `mi_subproc_t`); id 0 is the main one.

use super::{ARENA_ID_NONE, Arena, ArenaId, arena_from_index, arena_get_count, arena_id_index};
use crate::bitmap::{self, BitmapIndex, FIELD_BITS};
use crate::segment::{Segment, SegmentRef};
use crate::types::{MemId, MemKind};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

/// Subprocess ids `0..MAX_SUBPROCS`.
pub const MAX_SUBPROCS: usize = 64;

/// A spin lock (`mi_lock_t`). Held only around list surgery, or for a
/// visit of the abandoned segments.
pub struct Lock(AtomicBool);

impl Lock {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// `mi_lock_acquire`.
    pub fn acquire(&self) {
        while !self.try_acquire() {
            core::hint::spin_loop();
        }
    }

    /// `mi_lock_try_acquire`. Acquire pairs with the Release of
    /// [`release`](Self::release): the next holder sees the writes made
    /// under the lock.
    pub fn try_acquire(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// `mi_lock_release`.
    pub fn release(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The abandoned-segment state of a subprocess (`mi_subproc_t`).
pub struct Subproc {
    /// Abandoned segments of this subprocess, in arenas and in the list.
    pub abandoned_count: AtomicUsize,
    /// Abandoned segments in `abandoned_os_list`.
    abandoned_os_list_count: AtomicUsize,
    /// Guards the list and the `abandoned_os_next`/`prev` links of the
    /// segments on it.
    pub abandoned_os_lock: Lock,
    /// One visitor of the list at a time.
    abandoned_os_visit_lock: Lock,
    /// Doubly linked list of the abandoned segments outside the arenas.
    /// Atomic only to be `Sync`; read and written under `abandoned_os_lock`.
    abandoned_os_list: AtomicPtr<Segment>,
    /// Its tail: a mark pushes there, so that a visit popping from the head
    /// sees each entry once.
    abandoned_os_list_tail: AtomicPtr<Segment>,
    /// Handed out by `mi_subproc_new` (always for 0).
    pub in_use: AtomicBool,
}

impl Subproc {
    const fn new(in_use: bool) -> Self {
        Self {
            abandoned_count: AtomicUsize::new(0),
            abandoned_os_list_count: AtomicUsize::new(0),
            abandoned_os_lock: Lock::new(),
            abandoned_os_visit_lock: Lock::new(),
            abandoned_os_list: AtomicPtr::new(ptr::null_mut()),
            abandoned_os_list_tail: AtomicPtr::new(ptr::null_mut()),
            in_use: AtomicBool::new(in_use),
        }
    }

    /// Whether `abandoned_os_list` is empty, read under its lock.
    pub fn os_list_is_empty(&self) -> bool {
        self.abandoned_os_lock.acquire();
        let empty = self.abandoned_os_list.load(Ordering::Relaxed).is_null();
        self.abandoned_os_lock.release();
        empty
    }
}

/// The subprocesses; `SUBPROCS[0]` is `mi_subproc_default`.
pub static SUBPROCS: [Subproc; MAX_SUBPROCS] = {
    let mut t = [const { Subproc::new(false) }; MAX_SUBPROCS];
    t[0] = Subproc::new(true);
    t
};

/// `_mi_subproc_from_id`. An id out of range is the main subprocess; the
/// public entry points refuse such ids before they get here.
pub fn subproc_from_id(id: usize) -> &'static Subproc {
    match SUBPROCS.get(id) {
        Some(s) => s,
        None => &SUBPROCS[0],
    }
}

/// The fields of a segment header that the abandoned registry uses
/// (`subproc`, `abandoned_os_next`/`prev`, `abandoned_visits`). Atomics, so
/// that the registry reads them through a shared reference; the list links
/// change only under `abandoned_os_lock`, the rest only by the segment's
/// holder.
pub struct SegAbandon {
    /// The subprocess the segment is abandoned into, written by the owner
    /// before it marks the segment abandoned.
    pub subproc: AtomicUsize,
    /// Links of the subprocess's `abandoned_os_list`, for a segment outside
    /// the arenas; null off the list.
    os_next: AtomicPtr<Segment>,
    os_prev: AtomicPtr<Segment>,
    /// Reclaim attempts that left it abandoned: 1 when abandoned, 0 while
    /// owned.
    pub visits: AtomicUsize,
}

impl SegAbandon {
    /// Owned, on no list.
    pub const fn new() -> Self {
        Self {
            subproc: AtomicUsize::new(0),
            os_next: AtomicPtr::new(ptr::null_mut()),
            os_prev: AtomicPtr::new(ptr::null_mut()),
            visits: AtomicUsize::new(0),
        }
    }
}

impl Default for SegAbandon {
    fn default() -> Self {
        Self::new()
    }
}

/// A view of the header of a live segment.
#[derive(Clone, Copy)]
pub struct Header<'a> {
    seg: *mut Segment,
    thread_id: &'a AtomicUsize,
    ab: &'a SegAbandon,
    memid: MemId,
}

impl Header<'_> {
    /// `thread_id`: 0 while abandoned.
    pub fn thread_id(&self) -> usize {
        self.thread_id.load(Ordering::Relaxed)
    }

    /// The subprocess id the segment was last abandoned into.
    pub fn subproc_id(&self) -> usize {
        self.ab.subproc.load(Ordering::Relaxed)
    }

    /// `memid`.
    pub fn memid(&self) -> MemId {
        self.memid
    }

    /// The subprocess the segment was abandoned into. Relaxed: the owner
    /// wrote it before the Release that published the segment as abandoned
    /// (the bitmap, the list lock), which every reader has acquired.
    fn subproc(&self) -> &'static Subproc {
        subproc_from_id(self.ab.subproc.load(Ordering::Relaxed))
    }

    /// The arena block the segment starts, or `None` when it is outside the
    /// arenas. An arena segment always starts at its block
    /// (`_mi_arena_alloc_aligned` serves only offset-free alignments up to
    /// a block); one that would not is kept on the list, which works for
    /// any segment.
    fn arena_block(&self) -> Option<(&'static Arena, BitmapIndex)> {
        let MemKind::Arena {
            id, block_index, ..
        } = self.memid.kind
        else {
            return None;
        };
        let arena = arena_from_index(arena_id_index(id))?;
        let bitmap_idx = BitmapIndex::from_bit(block_index);
        (arena.block_start(bitmap_idx) == self.seg.cast::<u8>()).then_some((arena, bitmap_idx))
    }
}

impl<'a> Header<'a> {
    /// The header of a segment the calling thread owns or holds.
    fn of(seg: SegmentRef<'a>) -> Header<'a> {
        Header {
            seg: seg.as_ptr(),
            thread_id: seg.thread_id(),
            ab: seg.abandon(),
            memid: seg.memid(),
        }
    }
}

/// The header of `seg`.
///
/// # Safety
/// `seg` is a live segment header, and stays live while the view is used.
pub unsafe fn header<'a>(seg: *mut Segment) -> Header<'a> {
    // SAFETY: per contract. The references are to atomics, which other
    // threads only access atomically; `memid` is fixed for the segment's
    // life.
    unsafe {
        Header {
            seg,
            thread_id: &(*seg).thread_id,
            ab: &(*seg).abandon,
            memid: (*seg).memid,
        }
    }
}

/// An abandoned segment the calling thread holds: cleared by a cursor or
/// by [`arena_segment_clear_abandoned`], so no other thread reclaims or visits it,
/// and not marked again yet; or one the calling thread owns and abandons
/// ([`from_owned`](Self::from_owned)). It is consumed by a reclaim
/// ([`take`](Self::take)) or by [`remark`], the transfer to other threads.
pub struct Held(NonNull<Segment>);

impl Held {
    /// Hold `seg`, a segment the calling thread owns, all of whose live
    /// pages are abandoned (`used_pages == abandoned`: they have no owning
    /// heap, `NeverDelayedFree`, and are in no queue), to abandon it
    /// ([`remark`]). The abandon transfer: only `segment::segment_page_free` and
    /// `segment::segment_page_abandon`, which take the thread's
    /// [`Release`](crate::raw::page::Release).
    pub(crate) fn from_owned(seg: SegmentRef<'_>) -> Self {
        debug_assert!(seg.used_pages() > 0 && seg.used_pages() == seg.abandoned());
        Self(seg.as_non_null())
    }

    /// The segment's header, for as long as the hold is borrowed.
    pub fn seg(&self) -> SegmentRef<'_> {
        // SAFETY: a held segment is live (its blocks or the registry keep
        // it mapped, and only its holder releases it) and its header
        // initialised; the calling thread holds it alone until the hold is
        // consumed, which the borrow outlives no `SegmentRef` of.
        unsafe { SegmentRef::new(self.0) }
    }

    fn header(&self) -> Header<'_> {
        Header::of(self.seg())
    }

    /// `memid`.
    pub fn memid(&self) -> MemId {
        self.seg().memid()
    }

    /// `used_pages`: the live pages; none when the segment can be freed.
    pub fn used_pages(&self) -> u32 {
        self.seg().used_pages()
    }

    /// Count a reclaim attempt; returns the attempts so far.
    pub fn visit(&self) -> usize {
        self.seg().abandon().visits.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Hand the segment to a reclaim by the calling thread: `thread_id`
    /// becomes the caller's and the visits are reset.
    pub fn take(self) -> Taken {
        let seg = self.seg();
        seg.abandon().visits.store(0, Ordering::Relaxed);
        seg.thread_id()
            .store(crate::init::thread_id(), Ordering::Release);
        Taken(self)
    }
}

/// A segment the calling thread reclaims ([`Held::take`]): its own now,
/// and the right to walk its pages into the thread's heaps and to release
/// it empty (`segment::taken_free_if_empty`). Not `Copy`.
pub struct Taken(Held);

/// A segment the calling thread holds alone, whose views borrow the hold:
/// the operations that clear its pages or merge its spans take the hold
/// mutably, so no view lives across them.
pub trait Hold {
    /// The segment's header, for as long as the hold is borrowed.
    fn seg(&self) -> SegmentRef<'_>;
}

impl Hold for Held {
    fn seg(&self) -> SegmentRef<'_> {
        Held::seg(self)
    }
}

impl Hold for Taken {
    fn seg(&self) -> SegmentRef<'_> {
        // The segment is the thread's now, still held alone and released
        // only by consuming the hold.
        self.0.seg()
    }
}

/// `mi_arena_segment_os_clear_abandoned`: take the segment off its
/// subprocess's list; true when it was on it. With `take_lock` the lock is
/// only tried (a free that finds it taken gives up); without it the caller
/// holds it.
fn arena_segment_os_clear_abandoned(h: Header<'_>, take_lock: bool) -> bool {
    let sp = h.subproc();
    if take_lock && !sp.abandoned_os_lock.try_acquire() {
        return false;
    }
    let mut reclaimed = false;
    let next = h.ab.os_next.load(Ordering::Relaxed);
    let prev = h.ab.os_prev.load(Ordering::Relaxed);
    if !next.is_null() || !prev.is_null() || sp.abandoned_os_list.load(Ordering::Relaxed) == h.seg {
        // SAFETY: the neighbours are on the list, so live, and the lock
        // guards their links.
        unsafe {
            if prev.is_null() {
                sp.abandoned_os_list.store(next, Ordering::Relaxed);
            } else {
                header(prev).ab.os_next.store(next, Ordering::Relaxed);
            }
            if next.is_null() {
                sp.abandoned_os_list_tail.store(prev, Ordering::Relaxed);
            } else {
                header(next).ab.os_prev.store(prev, Ordering::Relaxed);
            }
        }
        h.ab.os_next.store(ptr::null_mut(), Ordering::Relaxed);
        h.ab.os_prev.store(ptr::null_mut(), Ordering::Relaxed);
        sp.abandoned_count.fetch_sub(1, Ordering::Relaxed);
        sp.abandoned_os_list_count.fetch_sub(1, Ordering::Relaxed);
        reclaimed = true;
    }
    if take_lock {
        sp.abandoned_os_lock.release();
    }
    reclaimed
}

/// `_mi_arena_segment_clear_abandoned`: take the segment out of the
/// registry if it is abandoned. `thread_id` stays 0 until the holder
/// reclaims it ([`Held::take`]).
pub fn arena_segment_clear_abandoned(h: Header<'_>) -> Option<Held> {
    let cleared = match h.arena_block() {
        Some((arena, bitmap_idx)) => {
            let was_marked = bitmap::bitmap_unclaim(arena.blocks_abandoned, 1, bitmap_idx);
            if was_marked {
                h.subproc().abandoned_count.fetch_sub(1, Ordering::Relaxed);
            }
            was_marked
        }
        None => arena_segment_os_clear_abandoned(h, true),
    };
    NonNull::new(h.seg).filter(|_| cleared).map(Held)
}

/// `_mi_arena_segment_mark_abandoned`: publish the segment as abandoned in
/// the subprocess its `abandon.subproc` names, and clear its `thread_id`.
/// Another thread may reclaim it at once.
#[allow(
    clippy::needless_pass_by_value,
    reason = "takes the hold: the caller may not use the segment afterwards"
)]
pub fn remark(held: Held) {
    arena_segment_mark_abandoned(held.header());
}

fn arena_segment_mark_abandoned(h: Header<'_>) {
    // Release: a free that reads 0 acquires the abandoned state.
    h.thread_id.store(0, Ordering::Release);
    let sp = h.subproc();
    let Some((arena, bitmap_idx)) = h.arena_block() else {
        arena_segment_os_mark_abandoned(h, sp);
        return;
    };
    // The bit's Release (AcqRel) publishes the segment to the reclaimer
    // that clears it; the header is not read past this point.
    let (was_unmarked, _) = bitmap::bitmap_claim(arena.blocks_abandoned, 1, bitmap_idx);
    if was_unmarked {
        sp.abandoned_count.fetch_add(1, Ordering::Relaxed);
    }
    debug_assert!(was_unmarked, "segment abandoned twice");
}

/// `mi_arena_segment_os_mark_abandoned`: push the segment on the tail of
/// the list.
fn arena_segment_os_mark_abandoned(h: Header<'_>, sp: &'static Subproc) {
    sp.abandoned_os_lock.acquire();
    let prev = sp.abandoned_os_list_tail.load(Ordering::Relaxed);
    debug_assert!(h.ab.os_prev.load(Ordering::Relaxed).is_null());
    debug_assert!(h.ab.os_next.load(Ordering::Relaxed).is_null());
    if prev.is_null() {
        sp.abandoned_os_list.store(h.seg, Ordering::Relaxed);
    } else {
        // SAFETY: the tail is on the list, so live, and the lock guards its
        // links.
        unsafe { header(prev) }
            .ab
            .os_next
            .store(h.seg, Ordering::Relaxed);
    }
    sp.abandoned_os_list_tail.store(h.seg, Ordering::Relaxed);
    h.ab.os_prev.store(prev, Ordering::Relaxed);
    h.ab.os_next.store(ptr::null_mut(), Ordering::Relaxed);
    sp.abandoned_os_list_count.fetch_add(1, Ordering::Relaxed);
    sp.abandoned_count.fetch_add(1, Ordering::Relaxed);
    sp.abandoned_os_lock.release();
}

/// `mi_arena_field_cursor_t`: an iteration over the abandoned segments of
/// a subprocess. Dropping it is `_mi_arena_field_cursor_done`.
pub struct FieldCursor {
    /// Arena index to visit next; may run past the arena count, and wraps.
    start: usize,
    end: usize,
    /// Field and bit to resume at in arena `start`.
    field_idx: usize,
    bit_idx: usize,
    /// Entries of the list still to visit.
    os_list_count: usize,
    subproc: &'static Subproc,
    /// Blocking: every abandoned segment is seen (a visit).
    visit_all: bool,
    /// `abandoned_os_visit_lock` is held.
    hold_visit_lock: bool,
}

impl FieldCursor {
    /// `_mi_arena_field_cursor_init`. `heap` is the reclaiming heap's arena
    /// restriction and a random word; `None` for a visit.
    pub fn new(heap: Option<(ArenaId, usize)>, subproc_id: usize, visit_all: bool) -> Self {
        let sp = subproc_from_id(subproc_id);
        let mut c = Self {
            start: 0,
            end: 0,
            field_idx: 0,
            bit_idx: 0,
            os_list_count: 0,
            subproc: sp,
            visit_all,
            hold_visit_lock: false,
        };
        let abandoned_count = sp.abandoned_count.load(Ordering::Relaxed);
        let abandoned_list_count = sp.abandoned_os_list_count.load(Ordering::Relaxed);
        let max_arena = arena_get_count();
        match heap {
            Some((arena_id, _)) if arena_id != ARENA_ID_NONE => {
                // A heap bound to one arena only visits that arena.
                let idx = arena_id_index(arena_id);
                if idx < max_arena {
                    c.start = idx;
                    c.end = idx + 1;
                }
            }
            _ => {
                // Otherwise all of them, from a random one.
                if abandoned_count > abandoned_list_count && max_arena > 0 {
                    c.start = match heap {
                        // `random % max_arena`, as a multiply-high.
                        Some((_, r)) => ((u128::from(r as u64) * max_arena as u128) >> 64) as usize,
                        None => 0,
                    };
                    c.end = c.start + max_arena;
                }
                c.os_list_count = abandoned_list_count;
            }
        }
        c
    }

    /// `_mi_arena_segment_clear_abandoned_next`: the next abandoned segment,
    /// cleared (no longer abandoned) but with `thread_id` still 0. The
    /// caller reclaims it or marks it abandoned again.
    #[allow(
        clippy::should_implement_trait,
        reason = "the upstream name; the cursor's locks make it no plain iterator"
    )]
    pub fn next(&mut self) -> Option<Held> {
        if self.start < self.end
            && let Some(seg) = NonNull::new(self.next_field())
        {
            return Some(Held(seg));
        }
        NonNull::new(self.next_list()).map(Held)
    }

    /// `mi_arena_segment_clear_abandoned_next_field`.
    fn next_field(&mut self) -> *mut Segment {
        let max_arena = arena_get_count();
        let visit_lock = crate::options::option_is_enabled(29); // visit_abandoned
        while self.start < self.end {
            let arena_idx = if self.start >= max_arena {
                self.start - max_arena
            } else {
                self.start
            };
            if let Some(arena) = arena_from_index(arena_idx) {
                let mut has_lock = false;
                'fields: while self.field_idx < arena.field_count {
                    let field = arena
                        .blocks_abandoned
                        .get(self.field_idx)
                        .map_or(0, |f| f.load(Ordering::Relaxed));
                    if field != 0 {
                        // Lock only when there is something to visit.
                        if !has_lock && visit_lock {
                            has_lock = if self.visit_all {
                                arena.abandoned_visit_lock.acquire();
                                true
                            } else {
                                arena.abandoned_visit_lock.try_acquire()
                            };
                            if !has_lock {
                                // Skip to the next arena.
                                break 'fields;
                            }
                        }
                        while self.bit_idx < FIELD_BITS {
                            let mask = 1usize << self.bit_idx;
                            if field & mask != 0 {
                                let idx = BitmapIndex::create(self.field_idx, self.bit_idx);
                                let seg =
                                    arena_segment_clear_abandoned_at(arena, self.subproc, idx);
                                self.bit_idx += 1;
                                if !seg.is_null() {
                                    if has_lock {
                                        arena.abandoned_visit_lock.release();
                                    }
                                    return seg;
                                }
                            } else {
                                self.bit_idx += 1;
                            }
                        }
                    }
                    self.field_idx += 1;
                    self.bit_idx = 0;
                }
                if has_lock {
                    arena.abandoned_visit_lock.release();
                }
            }
            self.start += 1;
            self.field_idx = 0;
            self.bit_idx = 0;
        }
        ptr::null_mut()
    }

    /// `mi_arena_segment_clear_abandoned_next_list`: pop from the head of the
    /// list; a segment marked again goes to the tail, so `os_list_count`
    /// pops see each entry once.
    fn next_list(&mut self) -> *mut Segment {
        if !self.hold_visit_lock {
            self.hold_visit_lock = if self.visit_all {
                self.subproc.abandoned_os_visit_lock.acquire();
                true
            } else {
                self.subproc.abandoned_os_visit_lock.try_acquire()
            };
            if !self.hold_visit_lock {
                return ptr::null_mut();
            }
        }
        while self.os_list_count > 0 {
            self.os_list_count -= 1;
            let sp = self.subproc;
            sp.abandoned_os_lock.acquire();
            let seg = sp.abandoned_os_list.load(Ordering::Relaxed);
            // SAFETY: the head of the list is a live abandoned segment, and
            // the list lock is held.
            if seg.is_null() || arena_segment_os_clear_abandoned(unsafe { header(seg) }, false) {
                sp.abandoned_os_lock.release();
                return seg;
            }
            sp.abandoned_os_lock.release();
        }
        ptr::null_mut()
    }
}

impl Drop for FieldCursor {
    fn drop(&mut self) {
        if self.hold_visit_lock {
            self.subproc.abandoned_os_visit_lock.release();
            self.hold_visit_lock = false;
        }
    }
}

/// Take every subprocess's `abandoned_os_lock` for `fork` (see `fork.rs`).
#[cfg(all(unix, not(miri)))]
pub fn abandoned_fork_lock() {
    for sp in &SUBPROCS {
        sp.abandoned_os_lock.acquire();
    }
}

/// Release what [`abandoned_fork_lock`] took.
#[cfg(all(unix, not(miri)))]
pub fn abandoned_fork_unlock() {
    for sp in SUBPROCS.iter().rev() {
        sp.abandoned_os_lock.release();
    }
}

/// In a child after `fork`, release the visit locks (each subprocess's
/// `abandoned_os_visit_lock`, each arena's `abandoned_visit_lock`): the thread
/// that held one is gone, and a forced collect there waits on them (see
/// `fork.rs`).
#[cfg(all(unix, not(miri)))]
pub fn abandoned_fork_child_reset() {
    for sp in &SUBPROCS {
        sp.abandoned_os_visit_lock.release();
    }
    for i in 0..arena_get_count() {
        if let Some(arena) = arena_from_index(i) {
            arena.abandoned_visit_lock.release();
        }
    }
}

/// `EFAULT`, the same on every supported target.
const EFAULT: i32 = 14;

/// `mi_arena_segment_clear_abandoned_at`: clear the bit at `bitmap_idx` and
/// return its segment if it belongs to `sp`; one of another subprocess is
/// marked again.
fn arena_segment_clear_abandoned_at(
    arena: &Arena,
    sp: &'static Subproc,
    bitmap_idx: BitmapIndex,
) -> *mut Segment {
    if !bitmap::bitmap_unclaim(arena.blocks_abandoned, 1, bitmap_idx) {
        return ptr::null_mut();
    }
    let seg: *mut Segment = arena.block_start(bitmap_idx).cast();
    // SAFETY: a set bit marks a live abandoned segment at its block, and
    // clearing it (AcqRel, after the marker's Release) made it ours.
    let owner = unsafe { header(seg) }.subproc();
    if !ptr::eq(owner, sp) {
        let (was_zero, _) = bitmap::bitmap_claim(arena.blocks_abandoned, 1, bitmap_idx);
        debug_assert!(was_zero);
        return ptr::null_mut();
    }
    sp.abandoned_count.fetch_sub(1, Ordering::Relaxed);
    seg
}

/// `mi_abandoned_visit_blocks`: visit the abandoned pages, and with
/// `visit_blocks` their blocks, of subprocess `subproc_id`. Needs the
/// `visit_abandoned` option from the start, so that reclaim takes the visit
/// locks.
pub fn abandoned_visit_blocks(
    subproc_id: usize,
    heap_tag: i32,
    visit_blocks: bool,
    f: &mut dyn FnMut(&crate::heap::HeapArea, *mut u8, usize) -> bool,
) -> bool {
    if !crate::options::option_is_enabled(29) {
        // visit_abandoned
        crate::options::error_message(
            EFAULT,
            "internal error: can only visit abandoned blocks when MIMALLOC_VISIT_ABANDONED=ON",
        );
        return false;
    }
    if subproc_id >= MAX_SUBPROCS {
        return false;
    }
    let mut cursor = FieldCursor::new(None, subproc_id, true);
    let mut ok = true;
    while ok {
        let Some(held) = cursor.next() else {
            break;
        };
        // Marks the segment abandoned again, also when `f` unwinds.
        let remark = Remark(Some(held));
        ok = remark
            .0
            .as_ref()
            .is_none_or(|h| crate::heap::segment_visit_blocks(h.seg(), heap_tag, visit_blocks, f));
        drop(remark);
    }
    ok
}

/// Marks a held segment abandoned again on drop.
struct Remark(Option<Held>);

impl Drop for Remark {
    fn drop(&mut self) {
        if let Some(held) = self.0.take() {
            remark(held);
        }
    }
}
