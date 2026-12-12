//! OS memory layer over [`crate::prim`] (mirrors upstream `src/prim/os.c`).
//!
//! Adds to prim: cached configuration, page-size rounding, alignment
//! validation, the purge policy (decommit vs reset — `mi_option_purge_decommits`)
//! and the secure guard pages.
//!
//! Free of `unsafe`: the OS calls take a [`Reservation`] or one of its
//! sub-ranges ([`Span`], [`Range`]), which carry the right to make them.

#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::memid::MemId;
use crate::prim::{self, PrimError, Range, Reservation, Span};

static PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);
static ALLOC_GRANULARITY: AtomicUsize = AtomicUsize::new(0);
static LARGE_PAGE_SIZE: AtomicUsize = AtomicUsize::new(usize::MAX); // MAX = uninit (0 is a valid value)
/// `os_has_overcommit`: 0 = uninit, 1 = no, 2 = yes.
static HAS_OVERCOMMIT: AtomicUsize = AtomicUsize::new(0);

/// Whether this build's arena slice can be served by an OS page of `page`
/// bytes. Where pages are committed, purged and protected
/// ([`crate::OS_PAGES`]) that happens a slice at a time, so a slice must be
/// a whole number of OS pages. Elsewhere any page will do: upstream runs its
/// 32 KiB slices over the 64 KiB wasm page the same way.
const fn slice_fits_os_page(page: usize) -> bool {
    page != 0 && (!crate::OS_PAGES || crate::geometry::ARENA_SLICE_SIZE.is_multiple_of(page))
}

fn os_init() {
    let cfg = prim::prim_mem_init();
    // The 64 KiB slice of a 64-bit target fits every OS page size in use;
    // the 32 KiB slice of a 32-bit one does not fit a 64 KiB page. Commit
    // and purge work in whole slices, so refuse before the first arena
    // exists.
    if !slice_fits_os_page(cfg.page_size) {
        crate::options::out_fmt(
            "rs_alloc: the OS page size does not divide this build's arena slice\n",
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

/// OS page size (cached). Never zero, as the compiler can see: a division
/// by it is not a panic path.
pub fn os_page_size() -> usize {
    let v = PAGE_SIZE.load(Ordering::Relaxed);
    if v != 0 {
        return v;
    }
    os_init();
    PAGE_SIZE.load(Ordering::Relaxed).max(1)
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
/// pages. This is what arenas and huge pages sit on. A non-power-of-two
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
    debug_assert!(
        r.base().addr() & alignment.wrapping_sub(1) == 0,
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

/// Toggle no-access protection on a page-aligned range (guard pages). The
/// holder must not touch a protected range.
#[cfg(feature = "guarded")]
pub fn os_protect(range: &Range<'_>, on: bool) -> Result<(), PrimError> {
    range.protect(on)
}

// ---------------------------------------------------------------------------
// Secure guard pages (`_mi_os_secure_guard_page_size`, `mi_os_secure_guard_page`,
// `_mi_os_secure_guard_page_set_at`, `_mi_os_secure_guard_page_reset_at`,
// `_mi_os_secure_guard_pages_set_around`, and `_mi_prim_guard`)
//
// A guard page is one OS page made inaccessible: a stray access faults.
// Under `secure`, where pages can be protected (not on wasm or a fixed
// region), they sit around an arena's info, around the metadata of a page
// allocated from the OS directly, after the block of a singleton page, and
// around each page map sub map. The caller cuts the `Range` of the page
// from the memory it holds (a claim, a reservation), so no access to the
// page can race the change of protection.
// ---------------------------------------------------------------------------

/// `_mi_os_secure_guard_page_size`: an OS page under `secure` where memory
/// can be protected, else 0 (no guard pages).
#[inline]
pub fn os_secure_guard_page_size() -> usize {
    if cfg!(feature = "secure") && crate::GUARD_PAGES {
        os_page_size()
    } else {
        0
    }
}

/// The addresses of the guard pages `_mi_os_secure_guard_pages_set_around`
/// puts around `[addr, addr + size)`: the OS page right before `addr`, and
/// the one at `addr + size` rounded up to an OS page.
pub fn os_secure_guard_pages_around(addr: *mut u8, size: usize) -> [*mut u8; 2] {
    let gsize = os_secure_guard_page_size();
    let ps = os_page_size();
    let end = addr.addr().wrapping_add(size);
    let after = end.wrapping_add(ps - 1) & !(ps - 1);
    [
        addr.wrapping_sub(gsize),
        addr.wrapping_add(after.wrapping_sub(addr.addr())),
    ]
}

/// `mi_os_secure_guard_page` with `_mi_prim_guard`: make the guard page
/// `range` inaccessible (`set`), or accessible again. `memid` is that of
/// the memory holding it: nothing changes for pinned memory, which cannot
/// be protected; `initially_committed` is the commit state the statistics
/// count for the page, the same at the set and the reset. A set on
/// committed memory drops the page's contents and protects it; on
/// uncommitted memory it decommits. A reset makes committed memory
/// accessible again and leaves uncommitted memory as it is, inaccessible
/// until committed. True when done, or when there is nothing to do; a
/// `None` range (outside the memory) is an error, as a refusal of the OS is.
fn os_secure_guard_page(range: Option<Range<'_>>, memid: MemId, set: bool) -> bool {
    if os_secure_guard_page_size() == 0 || memid.is_pinned {
        return true;
    }
    let ok = range.is_some_and(|r| {
        if memid.initially_committed {
            if set {
                let _ = r.reset(); // best effort: release the physical page
            }
            r.protect(set).is_ok()
        } else if set {
            r.decommit().is_ok()
        } else {
            true
        }
    });
    if !ok {
        crate::options::error_message(
            crate::prim::EINVAL,
            if set {
                "secure mode, but failed to set a guard page\n"
            } else {
                "secure mode, but failed to reset a guard page\n"
            },
        );
    }
    ok
}

/// `_mi_os_secure_guard_page_set_at`: make the guard page `range`
/// inaccessible (see [`os_secure_guard_page`]).
pub fn os_secure_guard_page_set_at(range: Option<Range<'_>>, memid: MemId) -> bool {
    os_secure_guard_page(range, memid, true)
}

/// `_mi_os_secure_guard_page_reset_at`: make the guard page `range`
/// accessible again, if it counts as committed.
pub fn os_secure_guard_page_reset_at(range: Option<Range<'_>>, memid: MemId) -> bool {
    os_secure_guard_page(range, memid, false)
}

/// The protection of the page holding `addr` in `/proc/self/maps` (`rw-p`
/// and the like), so that a test sees a guard page without touching it.
#[cfg(all(test, feature = "std", target_os = "linux", not(miri)))]
pub(crate) fn test_maps_perms(addr: usize) -> Option<std::string::String> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    maps.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (lo, hi) = fields.next()?.split_once('-')?;
        let lo = usize::from_str_radix(lo, 16).ok()?;
        let hi = usize::from_str_radix(hi, 16).ok()?;
        if lo <= addr && addr < hi {
            fields.next().map(std::string::ToString::to_string)
        } else {
            None
        }
    })
}

/// Is the page holding `addr` inaccessible (a guard page)?
#[cfg(all(test, feature = "std", target_os = "linux", not(miri)))]
pub(crate) fn test_is_guarded(addr: usize) -> bool {
    test_maps_perms(addr).is_some_and(|p| p.starts_with("---"))
}

/// Is the page holding `addr` readable and writable?
#[cfg(all(test, feature = "std", target_os = "linux", not(miri)))]
pub(crate) fn test_is_accessible(addr: usize) -> bool {
    test_maps_perms(addr).is_some_and(|p| p.starts_with("rw"))
}

#[cfg(test)]
mod slice_page_tests {
    use super::slice_fits_os_page;
    use crate::geometry::ARENA_SLICE_SIZE;

    #[test]
    fn the_running_os_page_fits() {
        assert!(slice_fits_os_page(super::os_page_size()));
    }

    /// The case the guard exists for: the 32 KiB slice of a 32-bit target
    /// on a 64 KiB-page kernel. The 64 KiB slice takes every page size.
    #[test]
    fn a_page_larger_than_the_slice_is_refused() {
        assert!(slice_fits_os_page(4096));
        assert!(slice_fits_os_page(ARENA_SLICE_SIZE));
        assert!(!slice_fits_os_page(ARENA_SLICE_SIZE * 2));
        assert!(!slice_fits_os_page(0));
        assert_eq!(slice_fits_os_page(16 * 1024), ARENA_SLICE_SIZE >= 16 * 1024);
        assert_eq!(slice_fits_os_page(64 * 1024), ARENA_SLICE_SIZE >= 64 * 1024);
    }
}
