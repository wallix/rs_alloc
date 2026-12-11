//! OS memory layer over [`crate::prim`] (mirrors upstream `src/os.c`).
//!
//! Adds to prim: cached configuration, page-size rounding, alignment
//! validation, and the purge policy (decommit vs reset — `mi_option_purge_decommits`).
//!
//! Free of `unsafe`: the OS calls take a [`Reservation`] or one of its
//! sub-ranges ([`Span`], [`Range`]), which carry the right to make them.

#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::prim::{self, PrimError, Range, Reservation, Span};

static PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);
static ALLOC_GRANULARITY: AtomicUsize = AtomicUsize::new(0);
static LARGE_PAGE_SIZE: AtomicUsize = AtomicUsize::new(usize::MAX); // MAX = uninit (0 is a valid value)
/// `os_has_overcommit`: 0 = uninit, 1 = no, 2 = yes.
static HAS_OVERCOMMIT: AtomicUsize = AtomicUsize::new(0);

/// Whether this build's segment slice can be served by an OS page of `page`
/// bytes. Where pages are committed, purged and protected
/// ([`crate::OS_PAGES`]) that happens a slice at a time, so a slice must be
/// a whole number of OS pages. Elsewhere any page will do: upstream runs its
/// 32 KiB slices over the 64 KiB wasm page the same way.
const fn slice_fits_os_page(page: usize) -> bool {
    page != 0 && (!crate::OS_PAGES || crate::types::SEGMENT_SLICE_SIZE.is_multiple_of(page))
}

fn os_init() {
    let cfg = prim::prim_mem_init();
    // The 64 KiB slice of a 64-bit target fits every OS page size in use;
    // the 32 KiB slice of a 32-bit one does not fit a 64 KiB page. Commit
    // and purge work in whole slices, so refuse before the first segment
    // exists.
    if !slice_fits_os_page(cfg.page_size) {
        crate::options::out_fmt(
            "rs_alloc: the OS page size does not divide this build's segment slice\n",
        );
        crate::abort();
    }
    // Benign race: idempotent stores of identical values.
    PAGE_SIZE.store(cfg.page_size, Ordering::Relaxed);
    ALLOC_GRANULARITY.store(cfg.alloc_granularity, Ordering::Relaxed);
    LARGE_PAGE_SIZE.store(cfg.os_large_page_size, Ordering::Relaxed);
    HAS_OVERCOMMIT.store(1 + usize::from(cfg.os_has_overcommit), Ordering::Relaxed);
}

/// Seed the page-size cache, so a proof reaches [`page_align_up`] without
/// [`os_init`], whose OS queries (`write`, C string literals) Kani does
/// not model.
#[cfg(kani)]
pub(crate) fn seed_page_size(ps: usize) {
    PAGE_SIZE.store(ps, Ordering::Relaxed);
}

/// OS page size (cached).
pub fn os_page_size() -> usize {
    let v = PAGE_SIZE.load(Ordering::Relaxed);
    if v != 0 {
        return v;
    }
    os_init();
    PAGE_SIZE.load(Ordering::Relaxed)
}

/// Reservation granularity (64 KiB on Windows, page size elsewhere; cached).
#[allow(
    dead_code,
    reason = "upstream's OS configuration query, kept beside its siblings"
)]
pub fn alloc_granularity() -> usize {
    let v = ALLOC_GRANULARITY.load(Ordering::Relaxed);
    if v != 0 {
        return v;
    }
    os_init();
    ALLOC_GRANULARITY.load(Ordering::Relaxed)
}

/// Large-page size, 0 when unavailable (cached).
#[allow(
    dead_code,
    reason = "upstream's OS configuration query, kept beside its siblings"
)]
pub fn os_large_page_size() -> usize {
    let v = LARGE_PAGE_SIZE.load(Ordering::Relaxed);
    if v != usize::MAX {
        return v;
    }
    os_init();
    LARGE_PAGE_SIZE.load(Ordering::Relaxed)
}

/// `_mi_os_has_overcommit`: the OS commits lazily, so committing a
/// reservation up front costs nothing until it is touched (cached).
pub fn os_has_overcommit() -> bool {
    let v = HAS_OVERCOMMIT.load(Ordering::Relaxed);
    if v != 0 {
        return v == 2;
    }
    os_init();
    HAS_OVERCOMMIT.load(Ordering::Relaxed) == 2
}

/// The block size of a large or huge object (`_mi_os_good_alloc_size`):
/// `size` rounded up to a granule that grows with it, an OS page below
/// 512 KiB and 4 MiB from 32 MiB. A size the rounding would overflow is
/// returned as is.
pub fn os_good_alloc_size(size: usize) -> usize {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;
    let align = if size < 512 * KIB {
        os_page_size()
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

/// Round `size` up to a whole number of OS pages (never 0).
pub fn page_align_up(size: usize) -> usize {
    let ps = os_page_size();
    // `div_ceil(ps) * ps` is a division by a RUNTIME value — a real `div` in
    // every caller this is inlined into (`purge`, `alloc_aligned`, the
    // reservation paths). Rounding up to a power of two is an add and a mask
    // instead.
    //
    // The mask is built from the page size's TRAILING ZEROS rather than from
    // `ps - 1` directly, which makes the power-of-two property structural
    // instead of assumed. `ps` is read from an atomic cache of an OS value, so
    // nothing in the type system says it is a power of two — asserting it
    // does not satisfy Kani, because `ps - 1` underflows at `ps == 0` and the mask is only a round-up for a
    // power of two. `1 << (tz & 63)` is a power of two for EVERY input,
    // including 0 (`trailing_zeros` is 64 there, masked to 0, giving mask 0 and
    // a returned `size.max(1)`), so the function is total and
    // `good_size_never_shrinks_a_request` verifies.
    //
    // On any real platform `1 << ps.trailing_zeros() == ps`, so this is the
    // plain round-up, for one `tzcnt` and one `shl`.
    let mask = (1usize << (ps.trailing_zeros() & 63)) - 1;
    let base = size.max(1);
    // Checked add: wrapping here is a silent shrink.
    // `usize::MAX + 4095` wraps to a small page-aligned value in release, so
    // `good_size(usize::MAX)` would promise 0. Unrepresentable round-up keeps
    // `base` — never shrinks, never panics. "Never 0": `size == 0` uses base 1.
    match base.checked_add(mask) {
        Some(s) => s & !mask,
        None => base,
    }
}

/// Reserve (and optionally commit) an aligned block of OS memory.
///
/// `alignment` must be a power of two ≥ page size; `size` is rounded up to
/// pages. This is what segments and arenas sit on. A non-power-of-two
/// (or zero) alignment is `Err`, not `assert!`.
pub fn os_alloc_aligned(
    size: usize,
    alignment: usize,
    commit: bool,
    allow_large: bool,
) -> Result<Reservation, PrimError> {
    // EINVAL: hostile / mistaken callers hit the `Result`, not a panic.
    if !alignment.is_power_of_two() {
        return Err(22);
    }
    let alignment = alignment.max(os_page_size());
    let size = page_align_up(size);
    // Unrepresentable `size + alignment` is Err, not `size + try_alignment`
    // debug overflow in the prim aligned-reserve dance.
    if size.checked_add(alignment).is_none() {
        return Err(12);
    }
    // On a platform whose `free` cannot return memory (wasm), a freed block's
    // only afterlife is adoption as SEGMENT_SIZE arena chunks (see [`free`]).
    // A segment-aligned block with a ragged size would leave a sub-chunk tail
    // with no such afterlife — up to SEGMENT_SIZE-page_size lost per HUGE
    // alloc/free cycle, which is an unbounded leak, not an overhead. Rounding
    // the size up makes every adoptable block exactly chunk-granular: the
    // overshoot is committed linear memory (wasm has no lazy commit), but it
    // is bounded by one chunk per LIVE huge block and fully recycled on free.
    // `alignment >= SEGMENT_SIZE` is precisely the segment/huge reservation
    // paths; descriptor-sized allocations keep their page granularity.
    let size = if !prim::FREE_RETURNS_MEMORY && alignment >= crate::types::SEGMENT_SIZE {
        size.checked_next_multiple_of(crate::types::SEGMENT_SIZE)
            .ok_or(12u32)?
    } else {
        size
    };
    let r = Reservation::reserve(size, alignment, commit, allow_large);
    let stats = crate::stats::main();
    stats.mmap_calls.increase(1);
    let r = r?;
    stats.reserved.increase(size);
    if commit {
        stats.committed.increase(size);
    }
    // `% alignment` by a RUNTIME divisor is a real `div`. Debug-only, but
    // `debug_checks` runs the whole datasweep corpus, so it is worth the mask
    // — as the release sites do.
    // On a fixed region alignment is measured from the region's base, which
    // is where its segments stride from (`crate::REGION_STRIDES`). Computed
    // outside the assert so the check has no side effect to be skipped.
    let from_origin = if crate::REGION_STRIDES {
        r.base()
            .addr()
            .wrapping_sub(crate::prim::fixed::stride_base())
    } else {
        r.base().addr()
    };
    debug_assert!(
        crate::types::is_aligned_to(from_origin, alignment),
        "prim returned misaligned block"
    );
    Ok(r)
}

/// Whether `[ptr, ptr+size)` is reserved or committed by the OS.
pub fn range_is_reserved(ptr: *const u8, size: usize) -> bool {
    prim::range_is_reserved(ptr, size)
}

/// Release a block from [`os_alloc_aligned`] (`_mi_os_free`).
pub fn os_free(block: Reservation) -> Result<(), PrimError> {
    // Where the prim cannot return memory to the host (wasm: linear memory
    // never shrinks), dropping the block would leave it mapped but
    // unreachable — the allocator would simply forget it. Adopt it as arena
    // chunks instead, which makes the arena the free list the no-op prim
    // `free` relies on. Compiled out entirely where `free` works.
    let block = if prim::FREE_RETURNS_MEMORY {
        block
    } else {
        match crate::arena::adopt_os_block(block) {
            Ok(_) => return Ok(()),
            Err(block) => block,
        }
    };
    // Page-granular fallback: blocks adoption cannot take (heap
    // descriptors) recycle through the page pool instead of hitting the
    // no-op prim free.
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    if crate::slice_pool::free_range(block.base().expose_provenance(), block.size()) {
        // The pool names the memory now.
        let _ = block.into_raw_parts();
        return Ok(());
    }
    // `mi_os_prim_free` with the block still committed: a caller that frees
    // a partly committed block first adds the uncommitted part back to
    // `committed`, as `_mi_arena_free` does.
    let stats = crate::stats::main();
    stats.committed.decrease(block.size());
    stats.reserved.decrease(block.size());
    block.release()
}

/// Commit a page-aligned sub-range of a reservation. Returns known-zero.
pub fn os_commit(span: &Span<'_>) -> Result<bool, PrimError> {
    os_commit_ex(span, span.len())
}

/// `_mi_os_commit_ex`: [`os_commit`], counting `stat_size` bytes as newly
/// committed, for a range part of which is committed and counted already.
pub fn os_commit_ex(span: &Span<'_>, stat_size: usize) -> Result<bool, PrimError> {
    #[cfg(all(test, feature = "std"))]
    if test_hooks::take_commit_failure() {
        return Err(test_hooks::INJECTED);
    }
    let stats = crate::stats::main();
    stats.commit_calls.increase(1);
    let r = span.commit();
    if r.is_ok() {
        // The caller's size, not the page-rounded one, so that a commit and
        // its decommit count the same.
        stats.committed.increase(stat_size);
    }
    #[cfg(all(test, feature = "std"))]
    if r.is_ok() {
        test_hooks::count_commit(span.extent());
    }
    r
}

/// Test-only fault injection: make this thread's next `n` commits fail, the
/// way `VirtualAlloc(MEM_COMMIT)` fails on Windows once the system's commit is
/// exhausted. Thread-local, so a parallel test's commits are never taken.
#[cfg(all(test, feature = "std"))]
pub(crate) mod test_hooks {
    use core::cell::Cell;

    /// The synthetic error an injected failure returns.
    pub const INJECTED: super::PrimError = 0xFA11;

    std::thread_local! {
        static FAIL_COMMITS: Cell<usize> = const { Cell::new(0) };
        static COMMITTED: Cell<usize> = const { Cell::new(0) };
        static FAIL_PURGES: Cell<usize> = const { Cell::new(0) };
    }

    /// Bytes this thread has committed through [`super::commit`], ever.
    pub fn committed_bytes() -> usize {
        COMMITTED.with(Cell::get)
    }

    pub(super) fn count_commit(bytes: usize) {
        COMMITTED.with(|c| c.set(c.get() + bytes));
    }

    /// Fail this thread's next `n` purges.
    pub fn fail_next_purges(n: usize) {
        FAIL_PURGES.with(|c| c.set(n));
    }

    pub(super) fn take_purge_failure() -> bool {
        FAIL_PURGES.with(|c| {
            let n = c.get();
            if n > 0 {
                c.set(n - 1);
            }
            n > 0
        })
    }

    /// Fail this thread's next `n` commits.
    pub fn fail_next_commits(n: usize) {
        FAIL_COMMITS.with(|c| c.set(n));
    }

    pub(super) fn take_commit_failure() -> bool {
        FAIL_COMMITS.with(|c| {
            let n = c.get();
            if n > 0 {
                c.set(n - 1);
            }
            n > 0
        })
    }
}

/// Decommit a page-aligned sub-range. Returns whether recommit is required.
/// Contents are lost.
pub fn os_decommit(range: &Range<'_>) -> Result<bool, PrimError> {
    let r = range.decommit();
    // `_mi_os_decommit_ex`: counted when the range needs a recommit.
    if r == Ok(true) {
        crate::stats::main().committed.decrease(range.span().len());
    }
    r
}

/// `_mi_os_purge_ex`: decommit the range under `purge_decommits`, else reset
/// it when `allow_reset` (a range that is not committed in full must not be
/// reset). Nothing happens under a negative `purge_delay`. `stat_size` is
/// how much of the range `committed` counts. Returns whether the range needs
/// a recommit before it is used again; a purge the OS refuses leaves it
/// committed. Contents are lost.
pub fn os_purge_ex(range: &Range<'_>, allow_reset: bool, stat_size: usize) -> bool {
    if crate::options::option_get(15) < 0 {
        return false; // purge_delay: no purging at all
    }
    #[cfg(all(test, feature = "std"))]
    if test_hooks::take_purge_failure() {
        return false;
    }
    let size = range.span().len();
    let stats = crate::stats::main();
    stats.purge_calls.increase(1);
    stats.purged.increase(size);
    if crate::options::option_is_enabled(5) {
        // `mi_os_decommit_ex`: `stat_size` is counted when the range needs
        // a recommit.
        let needs_recommit = range.decommit() == Ok(true);
        if needs_recommit {
            stats.committed.decrease(stat_size);
        }
        needs_recommit
    } else {
        if allow_reset {
            stats.reset.increase(size);
            stats.reset_calls.increase(1);
            // A refused reset leaves the memory as it was, which is committed.
            let _ = range.reset();
        }
        false
    }
}

/// Purge a range per policy: `purge_decommits` → decommit (returns whether
/// recommit is needed); otherwise reset (stays committed, contents
/// undefined). Contents are lost either way.
pub fn os_purge(range: &Range<'_>, purge_decommits: bool) -> Result<bool, PrimError> {
    #[cfg(all(test, feature = "std"))]
    if test_hooks::take_purge_failure() {
        return Err(test_hooks::INJECTED);
    }
    // `_mi_os_purge_ex`.
    let size = range.span().len();
    let stats = crate::stats::main();
    stats.purge_calls.increase(1);
    stats.purged.increase(size);
    if purge_decommits {
        os_decommit(range)
    } else {
        // `_mi_os_reset`.
        stats.reset.increase(size);
        stats.reset_calls.increase(1);
        range.reset()?;
        Ok(false)
    }
}

/// Toggle no-access protection on a page-aligned range (guard pages). The
/// holder must not touch a protected range.
pub fn os_protect(range: &Range<'_>, on: bool) -> Result<(), PrimError> {
    range.protect(on)
}

#[cfg(test)]
mod slice_page_tests {
    use super::slice_fits_os_page;
    use crate::types::SEGMENT_SLICE_SIZE;

    #[test]
    fn the_running_os_page_fits() {
        assert!(slice_fits_os_page(super::os_page_size()));
    }

    /// The case the guard exists for: the 32 KiB slice of a 32-bit target
    /// on a 64 KiB-page kernel. The 64 KiB slice takes every page size.
    #[test]
    fn a_page_larger_than_the_slice_is_refused() {
        assert!(slice_fits_os_page(4096));
        assert!(slice_fits_os_page(SEGMENT_SLICE_SIZE));
        assert!(!slice_fits_os_page(SEGMENT_SLICE_SIZE * 2));
        assert!(!slice_fits_os_page(0));
        assert_eq!(
            slice_fits_os_page(16 * 1024),
            SEGMENT_SLICE_SIZE >= 16 * 1024
        );
        assert_eq!(
            slice_fits_os_page(64 * 1024),
            SEGMENT_SLICE_SIZE >= 64 * 1024
        );
    }
}
