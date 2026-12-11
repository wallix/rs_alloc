//! Statistics (`stats.c`, `mimalloc-stats.h`): [`MiStats`] is upstream's
//! `mi_stats_t`. Every heap counts into its own copy (`tld->stats`), which is
//! merged into the process-wide [`main`] statistics (`_mi_stats_main`) when
//! the heap or its thread ends and at a collect. The OS layer counts into the
//! main statistics directly.
//!
//! [`MI_STAT`] is upstream's level: the `_mi_stat_*` calls of the pin are
//! unconditional here too, its `mi_stat_*` macro calls go through the gated
//! helpers ([`stat_increase`] and friends) and count from level 1, and the
//! per-bin and requested-size counts need level 2.
//!
//! Two of upstream's pairs are not copied as they are: `pages` (with
//! `page_bins`) and `page_committed` are increased by a gated macro and
//! decreased by an unconditional call, so they run negative at level 0.
//! Here both sides are gated.

#![forbid(unsafe_code)]

use crate::options::OutputTo;
use crate::types::{BIN_HUGE, MEDIUM_OBJ_SIZE_MAX, PADDING_SIZE};
use core::fmt::{self, Write as _};
use core::sync::atomic::{AtomicUsize, Ordering};

/// Process-wide count of OS commits (or protection restores) that failed on a
/// path that would otherwise have handed out, or recycled, memory that is not
/// backed or not accessible. Unlike
/// the per-heap counters it is global: a failed commit is a property of the
/// machine (Windows has no overcommit and refuses `MEM_COMMIT` when the
/// system's commit is exhausted), and the number a crash report needs is the
/// process's. Non-zero after an access violation in the page layer says the
/// machine ran out of commit, not that a span skipped its re-commit.
static COMMIT_FAILURES: AtomicUsize = AtomicUsize::new(0);

/// Record one failed commit (cold: only reached when the OS said no).
#[cold]
pub(crate) fn commit_failed() {
    COMMIT_FAILURES.fetch_add(1, Ordering::Relaxed);
}

/// How many OS commits have failed in this process (see `COMMIT_FAILURES`).
#[cfg_attr(
    not(feature = "__testing"),
    allow(dead_code, reason = "the integration tests call it")
)]
pub fn commit_failures() -> usize {
    COMMIT_FAILURES.load(Ordering::Relaxed)
}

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

/// `MI_STAT_VERSION`.
pub const STAT_VERSION: usize = 4;

/// Bins of the size-segregated statistics (`MI_BIN_HUGE + 1`).
pub const STAT_BINS: usize = BIN_HUGE + 1;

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
    fn add(&mut self, src: &StatCount) {
        self.total = self.total.wrapping_add(src.total);
        let prev = self.current;
        self.current = prev.wrapping_add(src.current);
        self.peak = self.peak.max(prev.wrapping_add(src.peak));
    }

    fn write_json<W: fmt::Write>(&self, w: &mut W, name: &str) -> fmt::Result {
        writeln!(
            w,
            "  \"{name}\": {{ \"total\": {}, \"peak\": {}, \"current\": {} }},",
            self.total, self.peak, self.current
        )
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
    fn add(&mut self, src: &StatCounter) {
        self.total = self.total.wrapping_add(src.total);
    }

    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn write_json<W: fmt::Write>(&self, w: &mut W, name: &str) -> fmt::Result {
        writeln!(w, "  \"{name}\": {},", self.total)
    }
}

/// `mi_stat_increase`: counted from [`MI_STAT`] 1.
#[inline(always)]
pub fn stat_increase(stat: &mut StatCount, amount: usize) {
    if MI_STAT > 0 {
        stat.increase(amount);
    }
}

/// `mi_stat_counter_increase`: counted from [`MI_STAT`] 1.
#[inline(always)]
pub fn stat_counter_increase(stat: &mut StatCounter, amount: usize) {
    if MI_STAT > 0 {
        stat.increase(amount);
    }
}

/// The word of a main statistic: 64 bits wherever the target has such an
/// atomic, the pointer width elsewhere (32-bit RISC-V and Xtensa), where the
/// totals then wrap at 2 GiB.
#[cfg(target_has_atomic = "64")]
type AtomicStat = core::sync::atomic::AtomicI64;
#[cfg(target_has_atomic = "64")]
type StatWord = i64;
#[cfg(not(target_has_atomic = "64"))]
type AtomicStat = core::sync::atomic::AtomicIsize;
#[cfg(not(target_has_atomic = "64"))]
type StatWord = isize;

#[allow(clippy::unnecessary_cast)]
const fn narrow(v: i64) -> StatWord {
    v as StatWord
}

#[allow(clippy::unnecessary_cast)]
const fn wide(v: StatWord) -> i64 {
    v as i64
}

/// A [`StatCount`] of the main statistics: updated atomically, as any thread
/// counts into it.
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

    /// `mi_stat_count_add_mt`: the global current plus the thread's peak
    /// approximates the new global peak.
    fn add(&self, src: &StatCount) {
        self.total.fetch_add(narrow(src.total), Ordering::Relaxed);
        let prev = self
            .current
            .fetch_add(narrow(src.current), Ordering::Relaxed);
        self.peak
            .fetch_max(prev.wrapping_add(narrow(src.peak)), Ordering::Relaxed);
    }

    /// The count as it is now.
    pub fn get(&self) -> StatCount {
        StatCount {
            total: wide(self.total.load(Ordering::Relaxed)),
            peak: wide(self.peak.load(Ordering::Relaxed)),
            current: wide(self.current.load(Ordering::Relaxed)),
        }
    }

    fn reset(&self) {
        self.total.store(0, Ordering::Relaxed);
        self.peak.store(0, Ordering::Relaxed);
        self.current.store(0, Ordering::Relaxed);
    }
}

/// A [`StatCounter`] of the main statistics.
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

    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn add(&self, src: &StatCounter) {
        self.total.fetch_add(narrow(src.total), Ordering::Relaxed);
    }

    /// The counter as it is now.
    pub fn get(&self) -> StatCounter {
        StatCounter {
            total: wide(self.total.load(Ordering::Relaxed)),
        }
    }

    fn reset(&self) {
        self.total.store(0, Ordering::Relaxed);
    }
}

macro_rules! local_ty {
    (count) => {
        StatCount
    };
    (counter) => {
        StatCounter
    };
}
macro_rules! main_ty {
    (count) => {
        MainCount
    };
    (counter) => {
        MainCounter
    };
}

/// `MI_STAT_FIELDS`, in the order of the pin: the field order is the layout
/// of the exported `mi_stats_t` and the member order of the JSON.
macro_rules! stat_fields {
    ($(#[$doc:meta] $kind:ident $name:ident,)*) => {
        /// `mi_stats_t`, with upstream's layout and field names.
        #[allow(clippy::pub_underscore_fields)]
        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub struct MiStats {
            /// `sizeof(mi_stats_t)`.
            pub size: usize,
            /// [`STAT_VERSION`].
            pub version: usize,
            $(#[$doc] pub $name: local_ty!($kind),)*
            /// Future extension.
            pub _stat_reserved: [StatCount; 4],
            /// Future extension.
            pub _stat_counter_reserved: [StatCounter; 4],
            /// Live blocks per size bin ([`MI_STAT`] 2).
            pub malloc_bins: [StatCount; STAT_BINS],
            /// Pages per size bin.
            pub page_bins: [StatCount; STAT_BINS],
        }

        impl MiStats {
            /// Zero statistics with `size` and `version` set (`mi_stats_t_decl`).
            pub const fn new() -> MiStats {
                MiStats {
                    size: core::mem::size_of::<MiStats>(),
                    version: STAT_VERSION,
                    $($name: <local_ty!($kind)>::ZERO,)*
                    _stat_reserved: [StatCount::ZERO; 4],
                    _stat_counter_reserved: [StatCounter::ZERO; 4],
                    malloc_bins: [StatCount::ZERO; STAT_BINS],
                    page_bins: [StatCount::ZERO; STAT_BINS],
                }
            }

            /// `mi_stats_add` into thread-local statistics.
            pub fn add(&mut self, src: &MiStats) {
                $(self.$name.add(&src.$name);)*
                for (d, s) in self.malloc_bins.iter_mut().zip(&src.malloc_bins) {
                    d.add(s);
                }
                for (d, s) in self.page_bins.iter_mut().zip(&src.page_bins) {
                    d.add(s);
                }
            }

            fn write_json_fields<W: fmt::Write>(&self, w: &mut W) -> fmt::Result {
                $(self.$name.write_json(w, stringify!($name))?;)*
                Ok(())
            }
        }

        /// `_mi_stats_main`: the process-wide statistics.
        #[allow(clippy::pub_underscore_fields)]
        pub struct MainStats {
            $(#[$doc] pub $name: main_ty!($kind),)*
            malloc_bins: [MainCount; STAT_BINS],
            page_bins: [MainCount; STAT_BINS],
        }

        impl MainStats {
            const fn new() -> MainStats {
                MainStats {
                    $($name: <main_ty!($kind)>::new(),)*
                    malloc_bins: [const { MainCount::new() }; STAT_BINS],
                    page_bins: [const { MainCount::new() }; STAT_BINS],
                }
            }

            /// `mi_stats_add`.
            fn add(&self, src: &MiStats) {
                $(self.$name.add(&src.$name);)*
                // Only `MI_STAT` 2 counts these, as upstream merges them.
                if MI_STAT > 1 {
                    for (d, s) in self.malloc_bins.iter().zip(&src.malloc_bins) {
                        d.add(s);
                    }
                }
                for (d, s) in self.page_bins.iter().zip(&src.page_bins) {
                    d.add(s);
                }
            }

            /// A copy of the statistics as they are now.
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

            fn reset(&self) {
                $(self.$name.reset();)*
                for m in self.malloc_bins.iter().chain(&self.page_bins) {
                    m.reset();
                }
            }
        }
    };
}

stat_fields! {
    /// Count of pages.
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
    /// Allocated bytes in blocks up to `MEDIUM_OBJ_SIZE_MAX`.
    count malloc_normal,
    /// Allocated bytes in larger blocks.
    count malloc_huge,
    /// Requested bytes.
    count malloc_requested,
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
    /// Blocks up to `MEDIUM_OBJ_SIZE_MAX`.
    counter malloc_normal_count,
    /// Larger blocks.
    counter malloc_huge_count,
    /// Guarded allocations (`MI_GUARDED`).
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
    /// Segments.
    count segments,
    /// Abandoned segments.
    count segments_abandoned,
    /// Cached segments (unused at the pin).
    count segments_cache,
    /// Reserved segments (unused at the pin).
    count _segments_reserved,
    /// v3 only.
    counter pages_reclaim_on_alloc,
    /// v3 only.
    counter pages_reclaim_on_free,
    /// v3 only.
    counter pages_reabandon_full,
    /// v3 only.
    counter pages_unabandon_busy_wait,
}

impl Default for MiStats {
    fn default() -> Self {
        MiStats::new()
    }
}

impl MiStats {
    /// The allocation of a block of `bsize` usable bytes
    /// (`_mi_page_malloc_zero`). A larger block is counted where its page is
    /// allocated ([`stat_malloc_huge`](Self::stat_malloc_huge)).
    #[inline(always)]
    pub fn stat_malloc(&mut self, bsize: usize) {
        if MI_STAT > 0 && bsize <= MEDIUM_OBJ_SIZE_MAX {
            self.malloc_normal.increase(bsize);
            self.malloc_normal_count.increase(1);
            if MI_STAT > 1
                && let Some(bin) = self.malloc_bins.get_mut(crate::page_queue::bin(bsize))
            {
                bin.increase(1);
            }
        }
    }

    /// The requested size of an allocation counted by
    /// [`stat_malloc`](Self::stat_malloc).
    #[inline(always)]
    pub fn stat_requested(&mut self, size: usize) {
        if MI_STAT > 1 && size <= MEDIUM_OBJ_SIZE_MAX {
            self.malloc_requested.increase(size);
        }
    }

    /// The free of a block of `bsize` usable bytes (`mi_stat_free`).
    #[inline(always)]
    pub fn stat_free(&mut self, bsize: usize) {
        if MI_STAT > 0 {
            if bsize <= MEDIUM_OBJ_SIZE_MAX {
                self.malloc_normal.decrease(bsize);
                if MI_STAT > 1
                    && let Some(bin) = self.malloc_bins.get_mut(crate::page_queue::bin(bsize))
                {
                    bin.decrease(1);
                }
            } else {
                self.malloc_huge.decrease(bsize);
            }
        }
    }

    /// The allocation of a single-block page of `bsize` bytes
    /// (`mi_large_huge_page_alloc`).
    pub fn stat_malloc_huge(&mut self, bsize: usize) {
        self.malloc_huge.increase(bsize);
        self.malloc_huge_count.increase(1);
    }

    /// A page of blocks of `bsize` bytes was allocated (`mi_page_fresh_alloc`).
    pub fn stat_page_alloc(&mut self, bsize: usize) {
        if MI_STAT > 0 {
            self.pages.increase(1);
            if let Some(bin) = self.page_bins.get_mut(crate::page_queue::bin(bsize)) {
                bin.increase(1);
            }
        }
    }

    /// A page of blocks of `bsize` bytes, `touched` bytes of them extended
    /// into, was freed (`mi_segment_page_clear`).
    pub fn stat_page_free(&mut self, bsize: usize, touched: usize) {
        if MI_STAT > 0 {
            self.page_committed.decrease(touched);
            self.pages.decrease(1);
            if let Some(bin) = self.page_bins.get_mut(crate::page_queue::bin(bsize)) {
                bin.decrease(1);
            }
        }
    }

    /// A page of blocks of `bsize` bytes with `inuse` blocks live is
    /// destroyed with its heap (`_mi_heap_page_destroy`); the page itself is
    /// then freed ([`MiStats::stat_page_free`]).
    pub fn stat_page_destroy(&mut self, bsize: usize, inuse: usize) {
        if MI_STAT > 0 {
            // The blocks were counted without their padding.
            let ubsize = bsize - PADDING_SIZE;
            if ubsize > MEDIUM_OBJ_SIZE_MAX {
                self.malloc_huge.decrease(ubsize.saturating_mul(inuse));
            } else {
                self.malloc_normal.decrease(ubsize.saturating_mul(inuse));
                if MI_STAT > 1
                    && let Some(bin) = self.malloc_bins.get_mut(crate::page_queue::bin(ubsize))
                {
                    bin.decrease(inuse);
                }
            }
        }
    }

    /// A guarded object of `size` bytes was served by a block requested
    /// as `counted` bytes (`_mi_heap_malloc_guarded`): `malloc_requested`
    /// counts the object, not its guard page. What [`stat_requested`]
    /// counted is taken back; upstream takes back the request with its
    /// padding, whether it was counted or not.
    ///
    /// [`stat_requested`]: Self::stat_requested
    pub fn stat_requested_guarded(&mut self, counted: usize, size: usize) {
        if MI_STAT > 1 && counted <= MEDIUM_OBJ_SIZE_MAX {
            self.malloc_requested.adjust_decrease(counted);
        }
        self.stat_requested(size);
    }
}

static STATS_MAIN: MainStats = MainStats::new();

/// `_mi_stats_main`.
#[inline]
pub fn main() -> &'static MainStats {
    &STATS_MAIN
}

/// `mi_stats_merge_from` (`_mi_stats_merge_thread`, `_mi_stats_done`): add
/// `stats` to the main statistics and zero it.
pub fn stats_merge_from(stats: &mut MiStats) {
    STATS_MAIN.add(stats);
    *stats = MiStats::new();
}

/// Run `f` on the default heap's statistics (`mi_stats_get_default`),
/// creating the heap if the thread has none; nothing runs if that fails.
fn with_default(f: impl FnOnce(&mut MiStats)) {
    let _ = crate::alloc::with_heap(|h| f(h.tstats()));
}

/// The clock, in milliseconds, when the process was initialised
/// (`mi_process_start`); 0 before.
static PROCESS_START: AtomicUsize = AtomicUsize::new(0);

fn clock_now() -> usize {
    (crate::prim::prim_clock_now() / 1_000_000) as usize
}

/// Start the process clock unless it runs (`mi_stats_reset`'s
/// `mi_process_start`).
pub(crate) fn process_start() {
    if PROCESS_START.load(Ordering::Relaxed) == 0 {
        PROCESS_START.store(clock_now().max(1), Ordering::Relaxed);
    }
}

/// `mi_stats_reset`: zero the default heap's statistics and the main ones.
pub fn stats_reset() {
    with_default(|s| *s = MiStats::new());
    STATS_MAIN.reset();
    process_start();
}

/// `mi_stats_merge`: merge the default heap's statistics into the main ones.
pub fn stats_merge() {
    with_default(stats_merge_from);
}

/// `mi_stats_get`: the main statistics. False unless `stats` carries this
/// structure's `size` and `version`.
pub fn stats_get(stats: &mut MiStats) -> bool {
    if stats.size != core::mem::size_of::<MiStats>() || stats.version != STAT_VERSION {
        return false;
    }
    *stats = STATS_MAIN.get();
    true
}

/// `mi_stats_print_out` (`mi_stats_print` with no `out`): merge the default
/// heap's statistics and print the main ones to `out`, or to the registered
/// output when `out` is `None`.
pub fn stats_print_out(out: Option<OutputTo>) {
    stats_merge();
    stats_print(&STATS_MAIN.get(), out);
}

/// `mi_thread_stats_print_out`: print the default heap's statistics.
pub fn thread_stats_print_out(out: Option<OutputTo>) {
    // A copy: `out` may allocate, which needs the heap.
    let mut stats = MiStats::new();
    with_default(|s| stats = *s);
    stats_print(&stats, out);
}

/// `buffered_t`: line-buffered output to `out`.
struct Buffered {
    out: Option<OutputTo>,
    buf: [u8; 256],
    used: usize,
}

impl Buffered {
    /// `mi_buffered_flush`.
    fn flush(&mut self) {
        if let Some(line) = self.buf.get(..self.used)
            && let Ok(line) = core::str::from_utf8(line)
        {
            crate::options::fputs(self.out, line);
        }
        self.used = 0;
    }
}

impl fmt::Write for Buffered {
    /// `mi_buffered_out`.
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &c in s.as_bytes() {
            // A line holds 255 bytes; the statistics are ASCII, so a full
            // buffer splits no character.
            if self.used >= self.buf.len() - 1 {
                self.flush();
            }
            if let Some(slot) = self.buf.get_mut(self.used) {
                *slot = c;
                self.used += 1;
            }
            if c == b'\n' {
                self.flush();
            }
        }
        Ok(())
    }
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

/// `mi_printf_amount`'s text. `unit > 0`: a size in binary bytes;
/// `unit == 0`: a decimal count; `unit < 0`: a binary count.
fn printf_amount(n: i64, unit: i64) -> Text {
    let mut a: Text = Text::new();
    let suffix = if unit <= 0 { " " } else { "B" };
    let base: i64 = if unit == 0 { 1000 } else { 1024 };
    let n = if unit > 0 { n.wrapping_mul(unit) } else { n };
    let pos = n.wrapping_abs();
    if pos < base {
        // 1 B is not printed: it is the unit column of a byte count.
        if n != 1 || suffix != "B" {
            let _ = write!(a, "{n}   {:<3}", if n == 0 { "" } else { suffix });
        }
    } else {
        let (divider, magnitude) = if pos >= base * base * base {
            (base * base * base, "G")
        } else if pos >= base * base {
            (base * base, "M")
        } else {
            (base, "K")
        };
        let tens = n.checked_div(divider / 10).unwrap_or(0);
        let (whole, frac1) = (tens / 10, (tens % 10).abs());
        let mut unitdesc: Text = Text::new();
        let _ = write!(
            unitdesc,
            "{magnitude}{}{suffix}",
            if base == 1024 { "i" } else { "" }
        );
        let _ = write!(a, "{whole}.{frac1} {:<3}", unitdesc.as_str());
    }
    a
}

/// `mi_print_amount`.
fn print_amount(n: i64, unit: i64, w: &mut Buffered) {
    let _ = write!(w, "{:>12}", printf_amount(n, unit).as_str());
}

/// `mi_print_count`.
fn print_count(n: i64, unit: i64, w: &mut Buffered) {
    if unit == 1 {
        let _ = write!(w, "{:>12}", " ");
    } else {
        print_amount(n, 0, w);
    }
}

/// `mi_stat_print_ex`.
fn stat_print_ex(stat: &StatCount, msg: &str, unit: i64, w: &mut Buffered, notok: Option<&str>) {
    let _ = write!(w, "{msg:>10}:");
    if unit != 0 {
        if unit > 0 {
            print_amount(stat.peak, unit, w);
            print_amount(stat.total, unit, w);
            print_amount(stat.current, unit, w);
            print_amount(unit, 1, w);
            print_count(stat.total, unit, w);
        } else {
            print_amount(stat.peak, -1, w);
            print_amount(stat.total, -1, w);
            print_amount(stat.current, -1, w);
            if unit == -1 {
                let _ = write!(w, "{:>24}", "");
            } else {
                print_amount(-unit, 1, w);
                print_count(stat.total.checked_div(-unit).unwrap_or(0), 0, w);
            }
        }
        if stat.current != 0 {
            let _ = writeln!(w, "  {}", notok.unwrap_or("not all freed"));
        } else {
            let _ = writeln!(w, "  ok");
        }
    } else {
        print_amount(stat.peak, 0, w);
        print_amount(stat.total, 0, w);
        print_amount(stat.current, 0, w);
        let _ = writeln!(w);
    }
}

/// `mi_stat_print`.
fn stat_print(stat: &StatCount, msg: &str, unit: i64, w: &mut Buffered) {
    stat_print_ex(stat, msg, unit, w, None);
}

/// `mi_stat_counter_print`.
fn stat_counter_print(stat: StatCounter, msg: &str, w: &mut Buffered) {
    let _ = write!(w, "{msg:>10}:");
    print_amount(stat.total, 0, w);
    let _ = writeln!(w);
}

/// `mi_stat_counter_print_size`.
fn stat_counter_print_size(stat: StatCounter, msg: &str, w: &mut Buffered) {
    let _ = write!(w, "{msg:>10}:");
    print_amount(stat.total, 1, w);
    let _ = writeln!(w);
}

/// `mi_print_header`.
fn print_header(w: &mut Buffered) {
    let _ = writeln!(
        w,
        "{:>10}: {:>11} {:>11} {:>11} {:>11} {:>11}",
        "heap stats", "peak   ", "total   ", "current   ", "block   ", "total#   "
    );
}

/// `mi_stats_print_bins`.
fn stats_print_bins(bins: &[StatCount; STAT_BINS], w: &mut Buffered) {
    let mut found = false;
    for (i, bin) in bins.iter().enumerate() {
        if bin.total > 0 {
            found = true;
            let mut label: Text = Text::new();
            let _ = write!(label, "bin {i:>3}");
            stat_print(
                bin,
                label.as_str(),
                crate::page_queue::bin_size(i) as i64,
                w,
            );
        }
    }
    if found {
        let _ = writeln!(w);
        print_header(w);
    }
}

/// `_mi_stats_print`.
fn stats_print(stats: &MiStats, out: Option<OutputTo>) {
    let mut buffered = Buffered {
        out,
        buf: [0; 256],
        used: 0,
    };
    let w = &mut buffered;
    print_header(w);
    if MI_STAT > 1 {
        stats_print_bins(&stats.malloc_bins, w);
    }
    if MI_STAT > 0 {
        let unit = |count: &StatCounter| if count.total == 0 { -1 } else { 1 };
        stat_print(
            &stats.malloc_normal,
            "binned",
            unit(&stats.malloc_normal_count),
            w,
        );
        stat_print(
            &stats.malloc_huge,
            "huge",
            unit(&stats.malloc_huge_count),
            w,
        );
        let mut total = StatCount::ZERO;
        total.add(&stats.malloc_normal);
        total.add(&stats.malloc_huge);
        stat_print_ex(&total, "total", 1, w, Some(""));
    }
    if MI_STAT > 1 {
        // `mi_stat_total_print`: no peak.
        let _ = write!(w, "{:>10}:{:>12}", "malloc req", " ");
        print_amount(stats.malloc_requested.total, 1, w);
        let _ = writeln!(w);
        let _ = writeln!(w);
    }
    stat_print_ex(&stats.reserved, "reserved", 1, w, Some(""));
    stat_print_ex(&stats.committed, "committed", 1, w, Some(""));
    stat_counter_print_size(stats.reset, "reset", w);
    stat_counter_print_size(stats.purged, "purged", w);
    stat_print_ex(&stats.page_committed, "touched", 1, w, Some(""));
    stat_print(&stats.segments, "segments", 0, w);
    stat_print(&stats.segments_abandoned, "-abandoned", 0, w);
    stat_print(&stats.segments_cache, "-cached", 0, w);
    stat_print(&stats.pages, "pages", 0, w);
    stat_print(&stats.pages_abandoned, "-abandoned", 0, w);
    stat_counter_print(stats.pages_extended, "-extended", w);
    stat_counter_print(stats.pages_retire, "-retire", w);
    stat_counter_print(stats.arena_count, "arenas", w);
    stat_counter_print(stats.arena_rollback_count, "-rollback", w);
    stat_counter_print(stats.mmap_calls, "mmaps", w);
    stat_counter_print(stats.commit_calls, "commits", w);
    stat_counter_print(stats.reset_calls, "resets", w);
    stat_counter_print(stats.purge_calls, "purges", w);
    stat_counter_print(stats.malloc_guarded_count, "guarded", w);
    stat_print(&stats.threads, "threads", 0, w);
    // `mi_stat_average_print`.
    let (count, total) = (stats.page_searches_count.total, stats.page_searches.total);
    let avg_tens = total.wrapping_mul(10).checked_div(count).unwrap_or(0);
    let _ = writeln!(
        w,
        "{:>10}: {:>5}.{} avg",
        "searches",
        avg_tens / 10,
        avg_tens % 10
    );
    let _ = writeln!(
        w,
        "{:>10}: {:>5}",
        "numa nodes",
        crate::prim::prim_numa_node_count()
    );

    let (elapsed, user, sys, _, peak_rss, _, peak_commit, faults) = process_info();
    let _ = writeln!(
        w,
        "{:>10}: {:>5}.{:03} s",
        "elapsed",
        elapsed / 1000,
        elapsed % 1000
    );
    let _ = write!(
        w,
        "{:>10}: user: {}.{:03} s, system: {}.{:03} s, faults: {faults}, peak rss: {}",
        "process",
        user / 1000,
        user % 1000,
        sys / 1000,
        sys % 1000,
        printf_amount(peak_rss as i64, 1).as_str()
    );
    if peak_commit > 0 {
        let _ = write!(
            w,
            ", peak commit: {}",
            printf_amount(peak_commit as i64, 1).as_str()
        );
    }
    let _ = writeln!(w);
}

/// `mi_stats_get_json`'s text: the process information and the main
/// statistics as a JSON object.
pub fn write_json<W: fmt::Write>(w: &mut W) -> fmt::Result {
    use crate::types::{MEDIUM_PAGE_SIZE, SMALL_OBJ_SIZE_MAX, SMALL_PAGE_SIZE};
    writeln!(w, "{{")?;
    writeln!(w, "  \"stat_version\": {STAT_VERSION},")?;
    writeln!(w, "  \"mimalloc_version\": {},", crate::version())?;
    let (elapsed, user, sys, rss, peak_rss, commit, peak_commit, faults) = process_info();
    writeln!(w, "  \"process\": {{")?;
    writeln!(w, "    \"elapsed_msecs\": {elapsed},")?;
    writeln!(w, "    \"user_msecs\": {user},")?;
    writeln!(w, "    \"system_msecs\": {sys},")?;
    writeln!(w, "    \"page_faults\": {faults},")?;
    writeln!(w, "    \"rss_current\": {rss},")?;
    writeln!(w, "    \"rss_peak\": {peak_rss},")?;
    writeln!(w, "    \"commit_current\": {commit},")?;
    writeln!(w, "    \"commit_peak\": {peak_commit}")?;
    writeln!(w, "  }},")?;
    let stats = STATS_MAIN.get();
    stats.write_json_fields(w)?;
    for (name, bins, last) in [
        ("malloc_bins", &stats.malloc_bins, false),
        ("page_bins", &stats.page_bins, true),
    ] {
        writeln!(w, "  \"{name}\": [")?;
        for (i, bin) in bins.iter().enumerate() {
            let bsize = crate::page_queue::bin_size(i);
            // No page size above `MEDIUM_OBJ_SIZE_MAX`: the pin has no
            // `MI_LARGE_PAGE_SIZE`.
            let psize = if bsize <= SMALL_OBJ_SIZE_MAX {
                SMALL_PAGE_SIZE
            } else if bsize <= MEDIUM_OBJ_SIZE_MAX {
                MEDIUM_PAGE_SIZE
            } else {
                0
            };
            writeln!(
                w,
                "    {{ \"total\": {}, \"peak\": {}, \"current\": {}, \"block_size\": {bsize}, \"page_size\": {psize} }}{}",
                bin.total,
                bin.peak,
                bin.current,
                if i == BIN_HUGE { "" } else { "," }
            )?;
        }
        writeln!(w, "  ]{}", if last { "" } else { "," })?;
    }
    writeln!(w, "}}")
}

/// `mi_process_info`: (elapsed_ms, user_ms, system_ms, current_rss, peak_rss,
/// current_commit, peak_commit, page_faults).
///
/// The elapsed time runs from the process initialisation. The commit is the
/// main statistics' `committed`, and stands in for the resident set where the
/// platform reports none (`_mi_prim_process_info` leaves the defaults).
pub fn process_info() -> ProcessInfo {
    let elapsed = clock_now().saturating_sub(PROCESS_START.load(Ordering::Relaxed));
    let committed = STATS_MAIN.committed.get();
    let commit = committed.current as usize;
    let peak_commit = committed.peak as usize;
    #[allow(unused_mut)]
    let mut info = (elapsed, 0, 0, commit, peak_commit, commit, peak_commit, 0);
    crate::prim::prim_process_info(&mut info);
    info
}

/// The tuple of [`process_info`].
pub type ProcessInfo = (usize, usize, usize, usize, usize, usize, usize, usize);

/// The resident set size the OS reports for the process, 0 when unknown.
/// Not part of `mi_process_info` on Linux, where upstream reports the commit
/// in its place; the tests that watch memory return to the OS read it here.
#[doc(hidden)]
#[cfg(feature = "std")]
#[cfg_attr(
    not(feature = "__testing"),
    allow(dead_code, reason = "the integration tests call it")
)]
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
        process_info().3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texts of `mi_printf_amount` for each unit kind and magnitude.
    #[test]
    fn amounts_print_as_upstream() {
        assert_eq!(printf_amount(0, 1).as_str(), "0      ");
        assert_eq!(printf_amount(1, 1).as_str(), "");
        assert_eq!(printf_amount(512, 1).as_str(), "512   B  ");
        assert_eq!(printf_amount(1024, 1).as_str(), "1.0 KiB");
        assert_eq!(printf_amount(3 << 20, 1).as_str(), "3.0 MiB");
        assert_eq!(printf_amount(5 << 29, 1).as_str(), "2.5 GiB");
        assert_eq!(printf_amount(4, 16).as_str(), "64   B  ");
        assert_eq!(printf_amount(999, 0).as_str(), "999      ");
        assert_eq!(printf_amount(1500, 0).as_str(), "1.5 K  ");
        assert_eq!(printf_amount(2048, -1).as_str(), "2.0 Ki ");
        assert_eq!(printf_amount(-2048, 1).as_str(), "-2.0 KiB");
    }

    #[test]
    fn a_count_tracks_peak_and_total() {
        let mut c = StatCount::ZERO;
        c.increase(10);
        c.decrease(4);
        c.increase(2);
        assert_eq!((c.total, c.peak, c.current), (12, 10, 8));
        c.adjust_decrease(2);
        assert_eq!((c.total, c.peak, c.current), (10, 10, 6));
    }

    /// Merging adds totals and currents; the peak is the global current
    /// before the merge plus the thread's peak.
    #[test]
    fn merge_adds_and_zeroes() {
        let main = MainStats::new();
        main.committed.increase(100);
        let mut t = MiStats::new();
        t.committed.increase(50);
        t.committed.decrease(20);
        t.pages_extended.increase(3);
        t.page_bins[7].increase(1);
        main.add(&t);
        let m = main.get();
        assert_eq!(
            (m.committed.total, m.committed.peak, m.committed.current),
            (150, 150, 130)
        );
        assert_eq!(m.pages_extended.total, 3);
        assert_eq!(m.page_bins[7].current, 1);
        assert_eq!(m.size, core::mem::size_of::<MiStats>());
        main.reset();
        assert_eq!(main.get().committed, StatCount::ZERO);
    }

    #[test]
    fn get_checks_size_and_version() {
        let mut s = MiStats::new();
        assert!(stats_get(&mut s));
        s.version = STAT_VERSION + 1;
        assert!(!stats_get(&mut s));
        s = MiStats::new();
        s.size -= 8;
        assert!(!stats_get(&mut s));
    }
}
