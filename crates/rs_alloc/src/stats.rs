//! Statistics (upstream `include/mimalloc-stats.h`, version 6,
//! `include/mimalloc/util/stats.h` and `src/util/stats.c`).
//!
//! Each theap, heap and subprocess holds a [`Stats`] (`mi_stats_t`). A
//! theap counts into its own, as its thread alone writes it (the `local`
//! updates: a load and a store); a heap and a subprocess are counted into
//! from any thread (atomic read-modify-writes). A theap's statistics move
//! into its heap's when it is collected, freed or past
//! [`STATS_MERGE_THRESHOLD`] bytes of churn; a heap's move into the main
//! heap of its subprocess when it is freed, and a main heap's into its
//! subprocess. [`subproc_stats_get`] adds a subprocess's statistics and
//! those of each of its heaps into a [`MiStats`], the C layout.
//!
//! Blocks are counted per page, lazily (`mi_theap_page_update_stats`): an
//! allocation counts in its page ([`Page::pop_free`]), and the counts move
//! into the statistics when the page changes hands (collect, abandon,
//! free). Upstream counts so from `MI_STATS` 1, its release default; here
//! from [`STATS`], the `stats` feature (or a debug build), so that the
//! default fast path counts nothing. Everything else is counted always,
//! off the fast paths, as upstream at `MI_STATS` 0.
//!
//! The OS layer counts into process-wide counters ([`main`]), which every
//! subprocess's statistics show.
//!
//! [`Page::pop_free`]: crate::page::Page::pop_free

// `json.rs` alone views blocks of the core (`allow`s it).
#![deny(unsafe_code)]

use core::fmt;
use core::sync::atomic::Ordering;

use crate::arena::{Subproc, subproc_main};
use crate::bitmap::CBIN_COUNT;
use crate::page::{BIN_HUGE, bin_size};
use crate::subproc::{SubprocId, subproc_current, subproc_from_id};
use crate::theap::{
    Heap, Theap, heap_theap_peek, heaps_for_each, theap_default, theap_merge_stats,
};

mod json;
pub(crate) mod print;

pub use json::{
    heap_stats_get_json, stats_as_json, stats_get_json, stats_write_json, subproc_stats_get_json,
};
pub use print::{
    heap_stats_print_out, process_info_print, process_info_print_out, stats_print, stats_print_out,
    subproc_heap_stats_print_out, subproc_stats_print_out, thread_stats_print_out,
};

/// `MI_STAT`: 0 counts only what upstream counts unconditionally, 1 adds the
/// allocation and page counts, 2 the per-bin and requested-size counts. As
/// upstream, 2 in a debug build and 0 otherwise; the `stats` and
/// `stats_detailed` features raise a release build to 1 and 2.
pub const MI_STAT: u8 = if cfg!(any(debug_assertions, feature = "stats_detailed")) {
    2
} else if cfg!(feature = "stats") {
    1
} else {
    0
};

/// `mi_stat_count_t`: an amount over time.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct StatCount {
    /// Everything ever added.
    pub total: i64,
    /// Highest `current`.
    pub peak: i64,
    /// What is live now.
    pub current: i64,
}

impl StatCount {
    /// All zero.
    pub const ZERO: StatCount = StatCount {
        total: 0,
        peak: 0,
        current: 0,
    };

    /// `mi_stat_update`.
    #[inline]
    fn update(&mut self, amount: i64) {
        if amount == 0 {
            return;
        }
        self.current = self.current.wrapping_add(amount);
        if self.current > self.peak {
            self.peak = self.current;
        }
        if amount > 0 {
            self.total = self.total.wrapping_add(amount);
        }
    }

    /// `_mi_stat_increase`.
    #[inline]
    pub fn increase(&mut self, amount: usize) {
        self.update(amount as i64);
    }

    /// `_mi_stat_decrease`.
    #[inline]
    pub fn decrease(&mut self, amount: usize) {
        self.update((amount as i64).wrapping_neg());
    }

    /// `_mi_stat_adjust_decrease`: take `amount` back out of `current` and
    /// `total`, leaving the peak.
    #[inline]
    pub fn adjust_decrease(&mut self, amount: usize) {
        self.current = self.current.wrapping_sub(amount as i64);
        self.total = self.total.wrapping_sub(amount as i64);
    }

    /// `mi_stat_count_add_mt` into a thread-local count.
    pub(crate) fn add(&mut self, src: &StatCount) {
        self.total = self.total.wrapping_add(src.total);
        let prev = self.current;
        self.current = prev.wrapping_add(src.current);
        self.peak = self.peak.max(prev.wrapping_add(src.peak));
    }
}

/// `mi_stat_counter_t`: a count that only grows.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct StatCounter {
    /// The count.
    pub total: i64,
}

impl StatCounter {
    /// Zero.
    pub const ZERO: StatCounter = StatCounter { total: 0 };

    /// `_mi_stat_counter_increase`.
    #[inline]
    pub fn increase(&mut self, amount: usize) {
        self.total = self.total.wrapping_add(amount as i64);
    }

    // By reference, as `StatCount`'s: the field list calls either.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub(crate) fn add(&mut self, src: &StatCounter) {
        self.total = self.total.wrapping_add(src.total);
    }
}

/// The word of an atomic statistic: 64 bits wherever the target has such an
/// atomic, the pointer width elsewhere (32-bit RISC-V and Xtensa), where the
/// totals then wrap at 2 GiB.
#[cfg(target_has_atomic = "64")]
pub(crate) type AtomicStat = core::sync::atomic::AtomicI64;
#[cfg(target_has_atomic = "64")]
pub(crate) type StatWord = i64;
#[cfg(not(target_has_atomic = "64"))]
pub(crate) type AtomicStat = core::sync::atomic::AtomicIsize;
#[cfg(not(target_has_atomic = "64"))]
pub(crate) type StatWord = isize;

#[allow(clippy::unnecessary_cast)]
pub(crate) const fn narrow(v: i64) -> StatWord {
    v as StatWord
}

#[allow(clippy::unnecessary_cast)]
pub(crate) const fn wide(v: StatWord) -> i64 {
    v as i64
}

/// A [`StatCount`] of [`OsStats`]: updated atomically, as any thread counts
/// into it.
pub struct MainCount {
    total: AtomicStat,
    peak: AtomicStat,
    current: AtomicStat,
}

impl MainCount {
    const fn new() -> MainCount {
        MainCount {
            total: AtomicStat::new(0),
            peak: AtomicStat::new(0),
            current: AtomicStat::new(0),
        }
    }

    /// `mi_stat_update` on `_mi_stats_main`.
    fn update(&self, amount: i64) {
        if amount == 0 {
            return;
        }
        let amount = narrow(amount);
        let current = self.current.fetch_add(amount, Ordering::Relaxed);
        self.peak
            .fetch_max(current.wrapping_add(amount), Ordering::Relaxed);
        if amount > 0 {
            self.total.fetch_add(amount, Ordering::Relaxed);
        }
    }

    /// `_mi_stat_increase`.
    pub fn increase(&self, amount: usize) {
        self.update(amount as i64);
    }

    /// `_mi_stat_decrease`.
    pub fn decrease(&self, amount: usize) {
        self.update((amount as i64).wrapping_neg());
    }

    /// The count as it is now.
    pub fn get(&self) -> StatCount {
        StatCount {
            total: wide(self.total.load(Ordering::Relaxed)),
            peak: wide(self.peak.load(Ordering::Relaxed)),
            current: wide(self.current.load(Ordering::Relaxed)),
        }
    }
}

/// A [`StatCounter`] of [`OsStats`].
pub struct MainCounter {
    total: AtomicStat,
}

impl MainCounter {
    const fn new() -> MainCounter {
        MainCounter {
            total: AtomicStat::new(0),
        }
    }

    /// `_mi_stat_counter_increase`.
    pub fn increase(&self, amount: usize) {
        self.total
            .fetch_add(narrow(amount as i64), Ordering::Relaxed);
    }

    /// The counter as it is now.
    pub fn get(&self) -> StatCounter {
        StatCounter {
            total: wide(self.total.load(Ordering::Relaxed)),
        }
    }
}

/// The OS layer's counters (`os.rs`), process-wide. Upstream v3 counts
/// them in the subprocess an OS call is made for (`mi_os_stats`); the OS
/// layer here takes no subprocess, so every subprocess's statistics show
/// the process's ([`add_os_stats`]).
pub struct OsStats {
    /// `reserved`.
    pub reserved: MainCount,
    /// `committed`.
    pub committed: MainCount,
    /// `reset`.
    pub reset: MainCounter,
    /// `purged`.
    pub purged: MainCounter,
    /// `mmap_calls`.
    pub mmap_calls: MainCounter,
    /// `commit_calls`.
    pub commit_calls: MainCounter,
    /// `reset_calls`.
    pub reset_calls: MainCounter,
    /// `purge_calls`.
    pub purge_calls: MainCounter,
}

impl OsStats {
    const fn new() -> OsStats {
        OsStats {
            reserved: MainCount::new(),
            committed: MainCount::new(),
            reset: MainCounter::new(),
            purged: MainCounter::new(),
            mmap_calls: MainCounter::new(),
            commit_calls: MainCounter::new(),
            reset_calls: MainCounter::new(),
            purge_calls: MainCounter::new(),
        }
    }
}

static OS_STATS: OsStats = OsStats::new();

/// The OS layer's counters.
#[inline]
pub fn main() -> &'static OsStats {
    &OS_STATS
}

/// A short formatted text on the stack (`char buf[32]`); longer text is cut.
pub(crate) struct Text<const N: usize = 32> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Text<N> {
    pub(crate) const fn new() -> Text<N> {
        Text {
            buf: [0; N],
            len: 0,
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        self.buf
            .get(..self.len)
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

impl<const N: usize> fmt::Write for Text<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &c in s.as_bytes() {
            if let Some(slot) = self.buf.get_mut(self.len) {
                *slot = c;
                self.len += 1;
            }
        }
        Ok(())
    }
}

/// `MI_STATS > 0`: blocks are counted (per page, lazily). The `stats` and
/// `stats_detailed` features and debug builds ([`MI_STAT`]).
pub const STATS: bool = MI_STAT > 0;

/// `MI_STAT_VERSION`.
pub const STAT_VERSION: usize = 6;

/// Bins of the size-segregated statistics (`MI_BIN_HUGE + 1`).
pub const STAT_BINS: usize = BIN_HUGE + 1;

/// `MI_DEFAULT_STATS_MERGE_THRESHOLD` (`stats_merge_threshold`, a v3-only
/// option): a theap's statistics move into its heap's once this many bytes
/// were allocated and freed.
pub const STATS_MERGE_THRESHOLD: i64 = 4 * 1024 * 1024;

/// A `mi_stat_count_t` of a theap, heap or subprocess.
pub struct Count {
    total: AtomicStat,
    peak: AtomicStat,
    current: AtomicStat,
}

impl Count {
    const fn new() -> Self {
        Self {
            total: AtomicStat::new(0),
            peak: AtomicStat::new(0),
            current: AtomicStat::new(0),
        }
    }

    /// `mi_stat_update` (`local`: the owner's theap) or `mi_stat_update_mt`.
    fn update(&self, amount: i64, local: bool) {
        if amount == 0 {
            return;
        }
        let amount = narrow(amount);
        // Relaxed throughout: statistics publish nothing.
        if local {
            let current = self.current.load(Ordering::Relaxed).wrapping_add(amount);
            self.current.store(current, Ordering::Relaxed);
            if current > self.peak.load(Ordering::Relaxed) {
                self.peak.store(current, Ordering::Relaxed);
            }
            if amount > 0 {
                let total = self.total.load(Ordering::Relaxed).wrapping_add(amount);
                self.total.store(total, Ordering::Relaxed);
            }
        } else {
            let current = self.current.fetch_add(amount, Ordering::Relaxed);
            self.peak
                .fetch_max(current.wrapping_add(amount), Ordering::Relaxed);
            if amount > 0 {
                self.total.fetch_add(amount, Ordering::Relaxed);
            }
        }
    }

    /// `__mi_stat_increase` (`_mt` unless `local`).
    pub fn increase(&self, amount: usize, local: bool) {
        self.update(amount as i64, local);
    }

    /// `__mi_stat_decrease` (`_mt` unless `local`).
    pub fn decrease(&self, amount: usize, local: bool) {
        self.update((amount as i64).wrapping_neg(), local);
    }

    /// `__mi_stat_adjust_decrease` (`_mt` unless `local`): take `amount`
    /// back out of `current` and `total`, and out of `peak` if the total
    /// was the peak.
    pub fn adjust_decrease(&self, amount: usize, local: bool) {
        let amount = narrow((amount as i64).wrapping_neg());
        if amount == 0 {
            return;
        }
        if local {
            self.current.store(
                self.current.load(Ordering::Relaxed).wrapping_add(amount),
                Ordering::Relaxed,
            );
            let total = self.total.load(Ordering::Relaxed);
            if total == self.peak.load(Ordering::Relaxed) {
                self.peak
                    .store(total.wrapping_add(amount), Ordering::Relaxed);
            }
            self.total
                .store(total.wrapping_add(amount), Ordering::Relaxed);
        } else {
            let peak = self.peak.load(Ordering::Relaxed);
            self.current.fetch_add(amount, Ordering::Relaxed);
            if self.total.fetch_add(amount, Ordering::Relaxed) == peak {
                self.peak.fetch_add(amount, Ordering::Relaxed);
            }
        }
    }

    /// `mi_stat_count_add_mt`: add `src` (zeroing it with `take`). The
    /// current count here plus `src`'s peak approximates the new peak.
    fn add_from(&self, src: &Count, take: bool) {
        if core::ptr::eq(self, src) {
            return;
        }
        let total = load_take(&src.total, take);
        if total != 0 {
            self.total.fetch_add(total, Ordering::Relaxed);
        }
        let peak = load_take(&src.peak, take);
        let current = load_take(&src.current, take);
        if current == 0 && peak == 0 {
            return;
        }
        let prev = if current == 0 {
            self.current.load(Ordering::Relaxed)
        } else {
            self.current.fetch_add(current, Ordering::Relaxed)
        };
        self.peak
            .fetch_max(prev.wrapping_add(peak), Ordering::Relaxed);
    }

    /// The count as it is now.
    pub fn get(&self) -> StatCount {
        StatCount {
            total: wide(self.total.load(Ordering::Relaxed)),
            peak: wide(self.peak.load(Ordering::Relaxed)),
            current: wide(self.current.load(Ordering::Relaxed)),
        }
    }
}

/// A `mi_stat_counter_t` of a theap, heap or subprocess.
pub struct Counter {
    total: AtomicStat,
}

impl Counter {
    const fn new() -> Self {
        Self {
            total: AtomicStat::new(0),
        }
    }

    /// `__mi_stat_counter_increase` (`_mt` unless `local`).
    pub fn increase(&self, amount: usize, local: bool) {
        let amount = narrow(amount as i64);
        if local {
            self.total.store(
                self.total.load(Ordering::Relaxed).wrapping_add(amount),
                Ordering::Relaxed,
            );
        } else {
            self.total.fetch_add(amount, Ordering::Relaxed);
        }
    }

    /// `mi_stat_counter_add_mt`.
    fn add_from(&self, src: &Counter, take: bool) {
        if core::ptr::eq(self, src) {
            return;
        }
        let total = load_take(&src.total, take);
        if total != 0 {
            self.total.fetch_add(total, Ordering::Relaxed);
        }
    }

    /// The counter as it is now.
    pub fn get(&self) -> StatCounter {
        StatCounter {
            total: wide(self.total.load(Ordering::Relaxed)),
        }
    }
}

/// `mi_stat_load_take`: the value, swapped out for zero with `take` (a
/// reader racing the move undercounts, never counts twice).
fn load_take(src: &AtomicStat, take: bool) -> StatWord {
    let x = src.load(Ordering::Relaxed);
    if take && x != 0 {
        src.swap(0, Ordering::Relaxed)
    } else {
        x
    }
}

macro_rules! snap_ty {
    (count) => {
        StatCount
    };
    (counter) => {
        StatCounter
    };
}
macro_rules! field_ref {
    (count, $e:expr) => {
        StatField::Count($e)
    };
    (counter, $e:expr) => {
        StatField::Counter(*$e)
    };
}
macro_rules! live_ty {
    (count) => {
        Count
    };
    (counter) => {
        Counter
    };
}

/// `MI_STAT_FIELDS` of version 6, in its order: the layout of `mi_stats_t`.
macro_rules! stat_fields {
    ($(#[$doc:meta] $kind:ident $name:ident,)*) => {
        /// `mi_stats_t` (version 6), with upstream's layout and field names:
        /// what [`subproc_stats_get`] returns.
        #[allow(clippy::pub_underscore_fields)]
        #[repr(C, align(8))]
        #[derive(Clone, Copy, Debug)]
        pub struct MiStats {
            /// `sizeof(mi_stats_t)`.
            pub size: usize,
            /// [`STAT_VERSION`].
            pub version: usize,
            $(#[$doc] pub $name: snap_ty!($kind),)*
            /// Future extension.
            pub _stat_reserved: [StatCount; 4],
            /// Future extension.
            pub _stat_counter_reserved: [StatCounter; 4],
            /// Blocks per size bin ([`STATS`]).
            pub malloc_bins: [StatCount; STAT_BINS],
            /// Pages per size bin.
            pub page_bins: [StatCount; STAT_BINS],
            /// Chunks per chunk bin (not counted).
            pub chunk_bins: [StatCount; CBIN_COUNT],
        }

        impl MiStats {
            /// Zero statistics with `size` and `version` set (`mi_stats_t_decl`).
            pub const fn new() -> Self {
                Self {
                    size: core::mem::size_of::<MiStats>(),
                    version: STAT_VERSION,
                    $($name: <snap_ty!($kind)>::ZERO,)*
                    _stat_reserved: [StatCount::ZERO; 4],
                    _stat_counter_reserved: [StatCounter::ZERO; 4],
                    malloc_bins: [StatCount::ZERO; STAT_BINS],
                    page_bins: [StatCount::ZERO; STAT_BINS],
                    chunk_bins: [StatCount::ZERO; CBIN_COUNT],
                }
            }

            /// Call `f` on each field of `MI_STAT_FIELDS`, in order, with
            /// its name.
            pub fn visit_fields(&self, mut f: impl FnMut(&'static str, StatField<'_>)) {
                $(f(stringify!($name), field_ref!($kind, &self.$name));)*
            }
        }

        /// `mi_stats_t` in a theap, heap or subprocess.
        #[allow(clippy::pub_underscore_fields)]
        pub struct Stats {
            $(#[$doc] pub $name: live_ty!($kind),)*
            /// Blocks per size bin ([`STATS`]).
            pub malloc_bins: [Count; STAT_BINS],
            /// Pages per size bin.
            pub page_bins: [Count; STAT_BINS],
        }

        impl Stats {
            /// All zero (`mi_stats_header_init` on zeroed memory).
            pub const fn new() -> Self {
                Self {
                    $($name: <live_ty!($kind)>::new(),)*
                    malloc_bins: [const { Count::new() }; STAT_BINS],
                    page_bins: [const { Count::new() }; STAT_BINS],
                }
            }

            /// `mi_stats_add_into` (or `mi_stats_add_clear` with `take`):
            /// add `src` into these statistics.
            fn add_from(&self, src: &Stats, take: bool) {
                $(self.$name.add_from(&src.$name, take);)*
                for (d, s) in self.malloc_bins.iter().zip(&src.malloc_bins) {
                    if STATS {
                        d.add_from(s, take);
                    }
                }
                for (d, s) in self.page_bins.iter().zip(&src.page_bins) {
                    d.add_from(s, take);
                }
            }

            /// `mi_stats_add_into` a copy.
            pub fn add_to(&self, dst: &mut MiStats) {
                $(dst.$name.add(&self.$name.get());)*
                for (d, s) in dst.malloc_bins.iter_mut().zip(&self.malloc_bins) {
                    if STATS {
                        d.add(&s.get());
                    }
                }
                for (d, s) in dst.page_bins.iter_mut().zip(&self.page_bins) {
                    d.add(&s.get());
                }
            }

            /// `mi_stats_copy`: the statistics as they are now.
            pub fn get(&self) -> MiStats {
                let mut s = MiStats::new();
                $(s.$name = self.$name.get();)*
                for (d, m) in s.malloc_bins.iter_mut().zip(&self.malloc_bins) {
                    *d = m.get();
                }
                for (d, m) in s.page_bins.iter_mut().zip(&self.page_bins) {
                    *d = m.get();
                }
                s
            }
        }
    };
}

stat_fields! {
    /// Pages.
    count pages,
    /// Reserved bytes.
    count reserved,
    /// Committed bytes.
    count committed,
    /// Reset bytes.
    counter reset,
    /// Purged bytes.
    counter purged,
    /// Committed bytes inside pages.
    count page_committed,
    /// Abandoned pages.
    count pages_abandoned,
    /// Threads.
    count threads,
    /// Allocated bytes ([`STATS`]).
    count allocated,
    /// Allocations ([`STATS`]).
    counter malloc_count,
    /// Frees ([`STATS`]).
    counter free_count,
    /// Freed bytes ([`STATS`]).
    counter freed,
    /// Requested bytes ([`STATS`]: the usable size).
    counter malloc_requested,
    /// OS allocation calls.
    counter mmap_calls,
    /// OS commit calls.
    counter commit_calls,
    /// OS reset calls.
    counter reset_calls,
    /// OS purge calls.
    counter purge_calls,
    /// Arenas.
    counter arena_count,
    /// Guarded allocations.
    counter malloc_guarded_count,
    /// Arena claims rolled back.
    counter arena_rollback_count,
    /// Arena purges.
    counter arena_purges,
    /// Page free-list extensions.
    counter pages_extended,
    /// Pages kept by a retire.
    counter pages_retire,
    /// Pages searched for a fresh page.
    counter page_searches,
    /// Searches for a fresh page.
    counter page_searches_count,
    /// Reserved for ABI compatibility.
    count segments,
    /// Reserved for ABI compatibility.
    count segments_abandoned,
    /// Reserved for ABI compatibility.
    count segments_cache,
    /// Reserved for ABI compatibility.
    count _segments_reserved,
    /// Heaps.
    count heaps,
    /// Theaps.
    count theaps,
    /// Pages in a heap's list of abandoned OS pages.
    count pages_os_abandoned,
    /// Pages allocated outside the arenas.
    count pages_os_allocated,
    /// Abandoned pages reclaimed by an allocation.
    counter pages_reclaim_on_alloc,
    /// Abandoned pages reclaimed by a free.
    counter pages_reclaim_on_free,
    /// Reclaimed pages abandoned again, full.
    counter pages_reabandon_full,
    /// Waits for a search to set an abandoned bit back.
    counter pages_unabandon_busy_wait,
    /// Retries of the unown compare-exchange.
    counter pages_unown_cas_retry,
    /// Waits of a heap delete for other threads.
    counter heaps_delete_wait,
    /// Page statistics updates ([`STATS`]).
    counter pages_stat_updates,
    /// Allocations and frees those updates counted ([`STATS`]).
    counter pages_stat_update_count,
    /// Profiled allocations.
    counter profile_samples,
    /// Deprecated: bytes in blocks of the bins but the huge one.
    count malloc_normal,
    /// Deprecated: bytes in huge blocks.
    count malloc_huge,
    /// Deprecated: blocks of the bins but the huge one.
    counter malloc_normal_count,
    /// Deprecated: huge blocks.
    counter malloc_huge_count,
}

/// A field of [`MiStats`], as [`MiStats::visit_fields`] gives it.
#[derive(Clone, Copy, Debug)]
pub enum StatField<'a> {
    /// A `mi_stat_count_t`.
    Count(&'a StatCount),
    /// A `mi_stat_counter_t`.
    Counter(StatCounter),
}

impl MiStats {
    /// `mi_stats_header_init`: set `size` and `version`.
    pub fn header_init(&mut self) {
        self.size = core::mem::size_of::<MiStats>();
        self.version = STAT_VERSION;
    }

    /// `mi_stats_init`: zero, with the header set.
    pub fn init(&mut self) {
        *self = Self::new();
    }

    /// The header [`stats_copy`] requires: this structure's `size` and
    /// [`STAT_VERSION`].
    pub fn has_header(&self) -> bool {
        self.size == core::mem::size_of::<MiStats>() && self.version == STAT_VERSION
    }
}

/// `mi_stats_t`'s layout, from `mimalloc-stats.h`: two words, then (at 8
/// bytes alignment) 17 counts of 24 bytes and 29 counters of 8 in
/// `MI_STAT_FIELDS` order, the reserved 4 counts and 4 counters, 74 + 74
/// bin counts and 6 chunk bin counts. 4480 bytes on 64-bit targets, 4472
/// on 32-bit ones.
const _: () = {
    use core::mem::{align_of, offset_of, size_of};
    const H: usize = 2 * size_of::<usize>();
    assert!(size_of::<StatCount>() == 24 && size_of::<StatCounter>() == 8);
    assert!(STAT_BINS == 74 && CBIN_COUNT == 6);
    assert!(offset_of!(MiStats, size) == 0);
    assert!(offset_of!(MiStats, version) == size_of::<usize>());
    assert!(offset_of!(MiStats, pages) == H);
    assert!(offset_of!(MiStats, reset) == H + 72);
    assert!(offset_of!(MiStats, page_committed) == H + 88);
    assert!(offset_of!(MiStats, malloc_count) == H + 184);
    assert!(offset_of!(MiStats, mmap_calls) == H + 216);
    assert!(offset_of!(MiStats, segments) == H + 312);
    assert!(offset_of!(MiStats, heaps) == H + 408);
    assert!(offset_of!(MiStats, pages_reclaim_on_alloc) == H + 504);
    assert!(offset_of!(MiStats, malloc_normal) == H + 576);
    assert!(offset_of!(MiStats, malloc_huge_count) == H + 632);
    assert!(offset_of!(MiStats, _stat_reserved) == H + 640);
    assert!(offset_of!(MiStats, _stat_counter_reserved) == H + 736);
    assert!(offset_of!(MiStats, malloc_bins) == H + 768);
    assert!(offset_of!(MiStats, page_bins) == H + 768 + 74 * 24);
    assert!(offset_of!(MiStats, chunk_bins) == H + 768 + 2 * 74 * 24);
    assert!(size_of::<MiStats>() == H + 4464);
    assert!(align_of::<MiStats>() == 8);
};

impl Default for MiStats {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

/// `_mi_stats_merge_into`: move `from` into `to`, zeroing `from`.
pub fn stats_merge_into(to: &Stats, from: &Stats) {
    to.add_from(from, true);
}

/// `mi_theap_page_merge_stats`: `alloc_count` allocations and `free_count`
/// frees of blocks of `bsize` usable bytes in bin `bin` (the huge bin for a
/// huge page), counted into `stats` (a theap's with `local`).
pub fn page_merge_stats(
    stats: &Stats,
    local: bool,
    bsize: usize,
    bin: usize,
    alloc_count: usize,
    free_count: usize,
) {
    stats.pages_stat_updates.increase(1, local);
    stats
        .pages_stat_update_count
        .increase(alloc_count.saturating_add(free_count), local);
    let allocated = alloc_count.saturating_mul(bsize);
    let freed = free_count.saturating_mul(bsize);
    if alloc_count > 0 {
        stats.malloc_count.increase(alloc_count, local);
        stats.allocated.increase(allocated, local);
        if let Some(b) = stats.malloc_bins.get(bin) {
            b.increase(alloc_count, local);
        }
        // The usable size: upstream's coarse `malloc_requested` (`MI_STATS` 1).
        stats.malloc_requested.increase(allocated, local);
        if bin == BIN_HUGE {
            stats.malloc_huge.increase(allocated, local);
            stats.malloc_huge_count.increase(alloc_count, local);
        } else {
            stats.malloc_normal_count.increase(alloc_count, local);
            stats.malloc_normal.increase(allocated, local);
        }
    }
    if free_count > 0 {
        stats.free_count.increase(free_count, local);
        stats.freed.increase(freed, local);
        stats.allocated.decrease(freed, local);
        if let Some(b) = stats.malloc_bins.get(bin) {
            b.decrease(free_count, local);
        }
        if bin == BIN_HUGE {
            stats.malloc_huge.decrease(freed, local);
        } else {
            stats.malloc_normal.decrease(freed, local);
        }
    }
}

/// The churn of a theap's statistics since they last moved into its heap:
/// bytes allocated and freed.
pub fn churn(stats: &Stats) -> i64 {
    stats
        .allocated
        .get()
        .total
        .wrapping_add(stats.freed.get().total)
}

/// Fold the OS layer's counters ([`main`]), process-wide,
/// into `dst`.
pub fn add_os_stats(dst: &mut MiStats) {
    let os = main();
    dst.reserved.add(&os.reserved.get());
    dst.committed.add(&os.committed.get());
    dst.reset.add(&os.reset.get());
    dst.purged.add(&os.purged.get());
    dst.mmap_calls.add(&os.mmap_calls.get());
    dst.commit_calls.add(&os.commit_calls.get());
    dst.reset_calls.add(&os.reset_calls.get());
    dst.purge_calls.add(&os.purge_calls.get());
}

/// `mi_stats_copy`: copy `from` into `to` when `to` has the version 6
/// header ([`MiStats::has_header`]) and `from` its size.
pub fn stats_copy(to: &mut MiStats, from: &MiStats) -> bool {
    if !to.has_header() || from.size != to.size {
        return false;
    }
    *to = *from;
    true
}

/// `mi_stats_get_bin_size`: the block size of bin `bin`, 0 past the huge
/// bin.
pub fn stats_get_bin_size(bin: usize) -> usize {
    if bin > BIN_HUGE { 0 } else { bin_size(bin) }
}

/// `mi_heap_get_stats`: a heap's statistics, with the calling thread's
/// theap of the heap moved in first.
fn heap_get_stats(heap: &Heap) -> &Stats {
    if let Some(t) = heap_theap_peek(heap) {
        theap_merge_stats(t);
    }
    heap.stats()
}

/// `mi_heap_stats_get`: a copy of a heap's statistics, with the calling
/// thread's theap of the heap moved in first.
pub fn heap_stats_get(heap: &Heap) -> MiStats {
    heap_get_stats(heap).get()
}

/// `mi_theap_stats_get`: a copy of a theap's statistics; `None` for the
/// empty theap.
pub fn theap_stats_get(theap: &Theap) -> Option<MiStats> {
    theap.is_initialized().then(|| theap.stats().get())
}

/// `mi_subproc_stats_get_exclusive`: a copy of a subprocess's own
/// statistics, without its heaps'; for the main subprocess, with the
/// process-wide OS counters. `None` for an id that names no subprocess.
pub fn subproc_stats_get_exclusive(id: SubprocId) -> Option<MiStats> {
    let subproc = subproc_from_id(id)?;
    Some(subproc_stats_exclusive(subproc))
}

fn subproc_stats_exclusive(subproc: &Subproc) -> MiStats {
    let mut stats = subproc.stats.get();
    if core::ptr::eq(subproc, subproc_main()) {
        add_os_stats(&mut stats);
    }
    stats
}

/// `mi_subproc_stats_get`: a subprocess's statistics with those of each
/// of its heaps added (the calling thread's theaps of them moved in
/// first); for the main subprocess, the process-wide OS counters too.
/// `None` for an id that names no subprocess.
pub fn subproc_stats_get(id: SubprocId) -> Option<MiStats> {
    let subproc = subproc_from_id(id)?;
    let mut stats = subproc_stats_exclusive(subproc);
    heaps_for_each(subproc, |heap| heap_get_stats(heap).add_to(&mut stats));
    Some(stats)
}

/// `mi_stats_get`: the statistics of the calling thread's subprocess and
/// its heaps.
pub fn stats_get() -> MiStats {
    let subproc = subproc_current();
    let mut stats = subproc_stats_exclusive(subproc);
    heaps_for_each(subproc, |heap| heap_get_stats(heap).add_to(&mut stats));
    stats
}

/// `mi_theap_stats_merge_to_heap`: move a theap's statistics into its
/// heap's (nothing for the empty theap).
pub fn theap_stats_merge_to_heap(theap: &Theap) {
    theap_merge_stats(theap);
}

/// `mi_heap_stats_merge_to_subproc`: move a heap's statistics into its
/// subprocess's.
pub fn heap_stats_merge_to_subproc(heap: &Heap) {
    stats_merge_into(&heap.subproc().stats, heap.stats());
}

/// `mi_stats_merge`: move the statistics of the calling thread's theap of
/// its main heap into the heap. Upstream v3.7.2 declares it and defines
/// none.
pub fn stats_merge() {
    theap_stats_merge_to_heap(theap_default());
}

/// `mi_stats_reset`: move the statistics of the main heap of the calling
/// thread's subprocess (with the thread's theap of it) into the
/// subprocess. Nothing before the thread's first allocation.
pub fn stats_reset() {
    if !theap_default().is_initialized() {
        return;
    }
    let heap_main = subproc_current().heap_main();
    heap_get_stats(heap_main);
    heap_stats_merge_to_subproc(heap_main);
}

// ---------------------------------------------------------------------------
// Process information
// ---------------------------------------------------------------------------

/// What `mi_process_info` reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Milliseconds since [`stats_init`].
    pub elapsed_msecs: usize,
    /// User CPU time.
    pub user_msecs: usize,
    /// System CPU time.
    pub system_msecs: usize,
    /// The resident set (the commit where the OS reports none).
    pub current_rss: usize,
    /// The peak resident set.
    pub peak_rss: usize,
    /// Committed bytes.
    pub current_commit: usize,
    /// The peak of the committed bytes.
    pub peak_commit: usize,
    /// Major page faults.
    pub page_faults: usize,
}

/// `clock_process_start`: [`clock_now`] at [`stats_init`], 0 before.
static CLOCK_PROCESS_START: AtomicStat = AtomicStat::new(0);

/// `clock_overhead`: the cost of a [`clock_now`].
static CLOCK_OVERHEAD: AtomicStat = AtomicStat::new(0);

/// `_mi_clock_now`: milliseconds.
fn clock_now() -> i64 {
    (crate::prim::prim_clock_now() / 1_000_000) as i64
}

/// `_mi_stats_init` (process initialisation): start the process clock,
/// and measure its overhead. The first call sets them.
pub fn stats_init() {
    let t0 = clock_now();
    let overhead = clock_now().wrapping_sub(t0);
    let start = clock_now().max(1);
    // Relaxed: the clock publishes nothing; a racing reader sees the start
    // or 0, and sets one itself.
    if CLOCK_PROCESS_START
        .compare_exchange(0, narrow(start), Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        CLOCK_OVERHEAD.store(narrow(overhead), Ordering::Relaxed);
    }
}

/// A count as a `size_t`: 0 below zero, at most `PTRDIFF_MAX`.
fn clamp_size(v: i64) -> usize {
    usize::try_from(v.clamp(0, isize::MAX as i64)).unwrap_or(0)
}

/// `mi_process_info`: the elapsed time since [`stats_init`] (started here
/// on the first call if nothing did before), the CPU times and page faults
/// the OS reports, the resident set and the commit (the process-wide OS
/// counters; the resident set is the commit where the OS reports none),
/// each peak at least its current value.
pub fn process_info() -> ProcessInfo {
    if CLOCK_PROCESS_START.load(Ordering::Relaxed) == 0 {
        stats_init();
    }
    let elapsed = clock_now()
        .wrapping_sub(wide(CLOCK_PROCESS_START.load(Ordering::Relaxed)))
        .wrapping_sub(wide(CLOCK_OVERHEAD.load(Ordering::Relaxed)));
    let committed = main().committed.get();
    let current_commit = clamp_size(committed.current);
    let peak_commit = clamp_size(committed.peak);
    let mut info = ProcessInfo {
        elapsed_msecs: clamp_size(elapsed),
        user_msecs: 0,
        system_msecs: 0,
        current_rss: current_commit,
        peak_rss: peak_commit,
        current_commit,
        peak_commit,
        page_faults: 0,
    };
    crate::prim::prim_process_info(&mut info);
    info.peak_rss = info.peak_rss.max(info.current_rss);
    info.peak_commit = info.peak_commit.max(info.current_commit);
    info
}

/// The resident set size the OS reports for the process, 0 when unknown.
/// Not part of `mi_process_info` on Linux, where upstream reports the commit
/// in its place; the tests that watch memory return to the OS read it here.
#[doc(hidden)]
#[cfg(feature = "std")]
pub fn os_rss() -> usize {
    #[cfg(all(unix, not(miri), not(target_vendor = "apple")))]
    {
        // `smaps_rollup` is summed by a walk of the page tables, so it is
        // exact. `statm` reads the mm's RSS counters, which since Linux 6.2
        // are per-CPU and approximate: it stays the fallback where
        // `smaps_rollup` is missing (before 4.14) or unreadable.
        let rollup = std::fs::read_to_string("/proc/self/smaps_rollup")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("Rss:"))
                    .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<usize>().ok())
            })
            .map(|kib| kib * 1024);
        rollup.unwrap_or_else(|| {
            std::fs::read_to_string("/proc/self/statm")
                .ok()
                .and_then(|s| {
                    s.split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse::<usize>().ok())
                })
                .map_or(0, |pages| pages * crate::os::os_page_size())
        })
    }
    #[cfg(not(all(unix, not(miri), not(target_vendor = "apple"))))]
    {
        crate::stats::process_info().current_rss
    }
}

#[cfg(test)]
mod tests;
