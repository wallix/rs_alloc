//! The text output of the statistics and the process information
//! (upstream `src/util/stats.c`: `_mi_stats_print`, `mi_*_print_out`,
//! `mi_process_info_print_out`), in upstream v3's format.
//!
//! Every formatted piece is built on the stack (`_mi_fprintf`'s buffer) and
//! goes to the output function, or to the registered output when there is
//! none (`crate::options::fputs`); the statistics go through a line buffer
//! (`buffered_t`), so the output function sees whole lines.

#![forbid(unsafe_code)]

use core::fmt::{self, Write as _};

use super::{
    MiStats, STATS, heap_get_stats, heap_stats_get, process_info, subproc_stats_exclusive,
    subproc_stats_get,
};
use super::{StatCount, StatCounter};
use crate::options::OutputTo;
use crate::page::{
    BIN_HUGE, LARGE_MAX_OBJ_SIZE, SMALL_MAX_OBJ_SIZE, bin_size, block_size_is_medium,
};
use crate::subproc::{SubprocId, subproc_from_id};
use crate::theap::{Heap, heaps_for_each, theap_default};

/// A short formatted text on the stack; longer text is cut.
pub(crate) struct Text<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Text<N> {
    pub(crate) const fn new() -> Self {
        Self {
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

/// Where the printed text goes: an `mi_output_fun` and its argument.
pub(crate) trait Out {
    /// Emit `msg`.
    fn put(&mut self, msg: &str);

    /// `_mi_fprintf`: format into a stack buffer of upstream's size, then
    /// emit it whole.
    fn print(&mut self, args: fmt::Arguments<'_>) {
        let mut t = Text::<992>::new();
        // `Text` never fails; an overlong message is cut.
        let _ = t.write_fmt(args);
        self.put(t.as_str());
    }
}

impl<O: Out + ?Sized> Out for &mut O {
    fn put(&mut self, msg: &str) {
        (**self).put(msg);
    }
}

/// `out` itself (`_mi_fputs`).
pub(crate) struct Direct(pub(crate) Option<OutputTo>);

impl Out for Direct {
    fn put(&mut self, msg: &str) {
        crate::options::fputs(self.0, msg);
    }
}

/// `buffered_t`: line-buffered output to `out`, 255 bytes at most a piece.
pub(crate) struct Buffered<O: Out> {
    out: O,
    buf: [u8; 256],
    used: usize,
}

impl<O: Out> Buffered<O> {
    /// Bytes a piece holds (`count`).
    const COUNT: usize = 255;

    pub(crate) const fn new(out: O) -> Self {
        Self {
            out,
            buf: [0; 256],
            used: 0,
        }
    }

    /// `mi_buffered_flush`.
    fn flush(&mut self) {
        if let Some(line) = self.buf.get(..self.used)
            && let Ok(line) = core::str::from_utf8(line)
        {
            self.out.put(line);
        }
        self.used = 0;
    }
}

impl<O: Out> Out for Buffered<O> {
    /// `mi_buffered_out`.
    fn put(&mut self, msg: &str) {
        for &c in msg.as_bytes() {
            // The text is ASCII: a full buffer splits no character.
            if self.used >= Self::COUNT {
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
    }
}

/// `mi_print_number`: `n` scaled by `base` with a K, M or G unit (`i` for
/// 1024, `B` for bytes), right-aligned on 12 columns with `limitwidth`.
pub(crate) fn print_number(
    n: i64,
    out: &mut impl Out,
    limitwidth: bool,
    as_bytes: bool,
    base: i64,
) {
    let mut buf = Text::<32>::new();
    let pos = n.wrapping_abs();
    if pos < base {
        // 1 B is not printed: it is the unit column.
        if !(n == 1 && as_bytes) {
            let _ = write!(buf, "{n}   {:<3}", "");
        }
    } else {
        // `base` is 1000 or 1024: its cube does not overflow.
        let (divider, magnitude) = if pos >= base * base * base {
            (base * base * base, "G")
        } else if pos >= base * base {
            (base * base, "M")
        } else {
            (base, "K")
        };
        // `divider >= base > 0`: no division by zero or overflow.
        let tens = (n / divider) * 10 + ((n % divider) * 10) / divider;
        let whole = tens / 10;
        let frac1 = (tens % 10).abs();
        let mut unitdesc = Text::<8>::new();
        let _ = write!(
            unitdesc,
            "{magnitude}{}{}",
            if base == 1024 { "i" } else { "" },
            if as_bytes { "B" } else { "" }
        );
        let _ = write!(buf, "{whole}.{frac1} {:<3}", unitdesc.as_str());
    }
    if limitwidth {
        out.print(format_args!("{:>12}", buf.as_str()));
    } else {
        out.print(format_args!("{}", buf.as_str()));
    }
}

/// `mi_print_size_narrow`.
fn print_size_narrow(n: i64, out: &mut impl Out) {
    print_number(n, out, false, true, 1024);
}

/// `mi_print_size`.
fn print_size(n: i64, out: &mut impl Out) {
    print_number(n, out, true, true, 1024);
}

/// `mi_print_decimal`.
fn print_decimal(n: i64, out: &mut impl Out) {
    print_number(n, out, true, false, 1000);
}

/// `mi_print_label`.
fn print_label(label: &str, out: &mut impl Out) {
    out.print(format_args!("  {label:<12}:"));
}

/// `mi_print_newline`.
fn print_newline(out: &mut impl Out) {
    out.print(format_args!("\n"));
}

/// `mi_print_stat_decimal`.
fn print_stat_decimal(stat: &StatCount, msg: &str, out: &mut impl Out) {
    print_label(msg, out);
    print_decimal(stat.peak, out);
    print_decimal(stat.total, out);
    print_decimal(stat.current, out);
    print_newline(out);
}

/// `mi_print_stat_size`.
fn print_stat_size(stat: &StatCount, msg: &str, out: &mut impl Out) {
    print_label(msg, out);
    print_size(stat.peak, out);
    print_size(stat.total, out);
    print_size(stat.current, out);
    print_newline(out);
}

/// `mi_print_stat_counter`.
fn print_stat_counter(stat: StatCounter, msg: &str, out: &mut impl Out) {
    print_label(msg, out);
    print_decimal(stat.total, out);
    print_newline(out);
}

/// `mi_print_stat_counter_size`.
fn print_stat_counter_size(stat: StatCounter, msg: &str, out: &mut impl Out) {
    print_label(msg, out);
    print_size(stat.total, out);
    print_newline(out);
}

/// `mi_print_average`: `total / count` with one decimal.
fn print_average(count: i64, total: i64, msg: &str, out: &mut impl Out) {
    let avg_tens = total.wrapping_mul(10).checked_div(count).unwrap_or(0);
    print_label(msg, out);
    out.print(format_args!(
        " {:>5}.{} avg\n",
        avg_tens / 10,
        avg_tens % 10
    ));
}

/// `mi_print_header`.
fn print_header(name: &str, out: &mut impl Out) {
    out.print(format_args!(
        " {name:<13} {:>11} {:>11} {:>11}\n",
        "peak   ", "total   ", "current   "
    ));
}

/// `mi_print_stat_total_size`: no peak.
fn print_stat_total_size(stat: StatCounter, msg: &str, out: &mut impl Out) {
    print_label(msg, out);
    out.print(format_args!("{:>12}", " "));
    print_size(stat.total, out);
    print_newline(out);
}

/// `mi_print_check`.
fn print_check(stat: &StatCount, out: &mut impl Out) {
    let verdict = if stat.current == 0 {
        "ok"
    } else {
        "not all freed"
    };
    out.print(format_args!("  {verdict}\n"));
}

/// `mi_print_stat_bin`.
fn print_stat_bin(stat: &StatCount, msg: &str, blocksize: i64, total: i64, out: &mut impl Out) {
    print_label(msg, out);
    print_size(stat.peak.wrapping_mul(blocksize), out);
    print_size(stat.total.wrapping_mul(blocksize), out);
    print_size(stat.current.wrapping_mul(blocksize), out);
    print_size(blocksize, out);
    print_decimal(total, out);
    print_check(stat, out);
}

/// `mi_print_header_bins`.
fn print_header_bins(name: &str, out: &mut impl Out) {
    out.print(format_args!(
        " {name:<13} {:>11} {:>11} {:>11} {:>11} {:>11}\n",
        "peak   ", "total   ", "current   ", "block   ", "total#   "
    ));
}

/// The page kind of a bin's blocks: small, medium, large or huge.
fn page_kind(blocksize: usize) -> &'static str {
    if blocksize <= SMALL_MAX_OBJ_SIZE {
        "S"
    } else if block_size_is_medium(blocksize) {
        "M"
    } else if blocksize <= LARGE_MAX_OBJ_SIZE {
        "L"
    } else {
        "H"
    }
}

/// `mi_stats_print_bins`: each bin that allocated, the huge one in bytes
/// from `stat_huge`.
fn print_bins(bins: &[StatCount], stat_huge: &StatCount, out: &mut impl Out) -> bool {
    let mut found = false;
    for (i, bin) in bins.iter().enumerate().take(BIN_HUGE + 1) {
        if bin.total > 0 {
            found = true;
            let blocksize = bin_size(i);
            let mut label = Text::<64>::new();
            let _ = write!(label, "bin{:>2}  {i:>3}", page_kind(blocksize));
            if i == BIN_HUGE {
                print_stat_bin(stat_huge, label.as_str(), 1, bin.total, out);
            } else {
                print_stat_bin(bin, label.as_str(), blocksize as i64, bin.total, out);
            }
        }
    }
    if found {
        print_newline(out);
    }
    found
}

/// `mi_process_info_print_out`: the elapsed time and the process's user
/// and system time, page faults and peak resident set (and peak commit).
pub fn process_info_print_out(out: Option<OutputTo>) {
    process_info_print_to(&mut Direct(out));
}

/// `mi_process_info_print`: [`process_info_print_out`] to the registered
/// output.
pub fn process_info_print() {
    process_info_print_out(None);
}

pub(crate) fn process_info_print_to(out: &mut impl Out) {
    let p = process_info();
    out.print(format_args!(
        "  {:<12}: {:>5}.{:03} s\n",
        "elapsed",
        p.elapsed_msecs / 1000,
        p.elapsed_msecs % 1000
    ));
    out.print(format_args!(
        "  {:<12}: user: {}.{:03} s, system: {}.{:03} s, faults: {}, peak rss: ",
        "process",
        p.user_msecs / 1000,
        p.user_msecs % 1000,
        p.system_msecs / 1000,
        p.system_msecs % 1000,
        p.page_faults
    ));
    print_size_narrow(p.peak_rss as i64, out);
    if p.peak_commit > 0 {
        out.print(format_args!(", peak commit: "));
        print_size_narrow(p.peak_commit as i64, out);
    }
    print_newline(out);
}

/// `_mi_stats_print`: `stats` under the title `name id`, in upstream's
/// format: the blocks per bin and the allocated bytes (with [`STATS`], when
/// something was allocated), the pages (when there were any), the arenas
/// (when there are any) and the process.
pub fn stats_print(name: &str, id: usize, stats: &MiStats, out: Option<OutputTo>) {
    stats_print_to(name, id, stats, &mut Direct(out));
}

/// [`stats_print`] to `out`, through a line buffer.
pub(crate) fn stats_print_to(name: &str, id: usize, stats: &MiStats, out: &mut impl Out) {
    let out = &mut Buffered::new(out);
    out.print(format_args!("{name} {id}\n"));

    if stats.allocated.total != 0 && STATS {
        print_header_bins("blocks", out);
        print_bins(&stats.malloc_bins, &stats.malloc_huge, out);
        print_stat_size(&stats.allocated, "allocated", out);
        print_stat_total_size(stats.freed, "freed", out);
        // Upstream's `MI_STATS` 1 label: the usable size, not the request.
        print_stat_total_size(stats.malloc_requested, "requested~", out);
        print_newline(out);
    }

    if stats.pages.total != 0 {
        print_header("pages", out);
        print_stat_size(&stats.page_committed, "touched", out);
        print_stat_decimal(&stats.pages, "pages", out);
        print_stat_decimal(&stats.pages_abandoned, "abandoned", out);
        print_stat_decimal(&stats.pages_os_abandoned, "os abandoned", out);
        print_stat_decimal(&stats.pages_os_allocated, "os allocated", out);
        print_stat_counter(stats.pages_reclaim_on_alloc, "reclaima", out);
        print_stat_counter(stats.pages_reclaim_on_free, "reclaimf", out);
        print_stat_counter(stats.pages_reabandon_full, "reabandon", out);
        print_stat_counter(stats.pages_unabandon_busy_wait, "unabdn retry", out);
        print_stat_counter(stats.pages_unown_cas_retry, "unown retry", out);
        print_stat_counter(stats.pages_extended, "extended", out);
        print_stat_counter(stats.pages_retire, "retire", out);
        print_stat_counter(stats.pages_stat_updates, "stat updates", out);
        print_average(
            stats.pages_stat_updates.total,
            stats.pages_stat_update_count.total,
            "stat avg",
            out,
        );
        print_average(
            stats.page_searches_count.total,
            stats.page_searches.total,
            "searches",
            out,
        );
        print_stat_counter(stats.profile_samples, "prof samples", out);
        print_newline(out);
    }

    if stats.arena_count.total > 0 {
        print_header("arenas", out);
        print_stat_size(&stats.reserved, "reserved", out);
        print_stat_size(&stats.committed, "committed", out);
        print_stat_counter_size(stats.reset, "reset", out);
        print_stat_counter_size(stats.purged, "purged", out);
        print_stat_counter(stats.arena_count, "arenas", out);
        print_stat_counter(stats.arena_rollback_count, "rollback", out);
        print_stat_counter(stats.mmap_calls, "mmaps", out);
        print_stat_counter(stats.commit_calls, "commits", out);
        print_stat_counter(stats.reset_calls, "resets", out);
        print_stat_counter(stats.purge_calls, "purges", out);
        print_stat_counter(stats.malloc_guarded_count, "guarded", out);
        print_stat_decimal(&stats.theaps, "theaps", out);
        print_stat_decimal(&stats.heaps, "heaps", out);
        print_stat_counter(stats.heaps_delete_wait, "heap waits", out);
        print_newline(out);
    }

    print_header("process", out);
    print_stat_decimal(&stats.threads, "threads", out);
    let numa_count = StatCounter {
        total: crate::prim::prim_numa_node_count() as i64,
    };
    print_stat_counter(numa_count, "numa nodes", out);
    process_info_print_to(out);
    print_newline(out);
}

/// `mi_heap_stats_print_out`: print a heap's statistics (the calling
/// thread's theap of it moved in first) under `heap <heap_seq>`.
pub fn heap_stats_print_out(heap: &Heap, out: Option<OutputTo>) {
    stats_print_to("heap", heap.seq(), &heap_stats_get(heap), &mut Direct(out));
}

/// `mi_subproc_heap_stats_print_out`: print each heap of a subprocess,
/// newest first (its main heap last), then the subprocess's own
/// statistics. Nothing for an id that names no subprocess.
///
/// Upstream prints under the subprocess's list lock; here each heap's
/// statistics are copied under the lock and printed after it is released,
/// as the output function may allocate.
pub fn subproc_heap_stats_print_out(id: SubprocId, out: Option<OutputTo>) {
    subproc_heap_stats_print_to(id, &mut Direct(out));
}

/// [`subproc_heap_stats_print_out`] to `out`.
pub(crate) fn subproc_heap_stats_print_to(id: SubprocId, out: &mut impl Out) {
    let Some(subproc) = subproc_from_id(id) else {
        return;
    };
    let mut bound = usize::MAX;
    loop {
        // The heap with the highest `heap_seq` below the last one printed.
        let mut next: Option<(usize, MiStats)> = None;
        heaps_for_each(subproc, |heap| {
            let seq = heap.seq();
            if seq < bound && next.as_ref().is_none_or(|(s, _)| seq > *s) {
                next = Some((seq, heap_get_stats(heap).get()));
            }
        });
        let Some((seq, stats)) = next else {
            break;
        };
        stats_print_to("heap", seq, &stats, out);
        if seq == 0 {
            break;
        }
        bound = seq;
    }
    let own = subproc_stats_exclusive(subproc);
    stats_print_to("subproc", subproc.seq(), &own, out);
}

/// `mi_subproc_stats_print_out`: print the statistics of a subprocess and
/// its heaps, added up. Nothing for an id that names no subprocess.
pub fn subproc_stats_print_out(id: SubprocId, out: Option<OutputTo>) {
    subproc_stats_print_to(id, &mut Direct(out));
}

/// [`subproc_stats_print_out`] to `out`.
pub(crate) fn subproc_stats_print_to(id: SubprocId, out: &mut impl Out) {
    let Some(subproc) = subproc_from_id(id) else {
        return;
    };
    if let Some(stats) = subproc_stats_get(id) {
        stats_print_to("subproc", subproc.seq(), &stats, out);
    }
}

/// `mi_stats_print_out`: [`subproc_stats_print_out`] of the calling
/// thread's subprocess. `mi_stats_print` is this with no output function.
pub fn stats_print_out(out: Option<OutputTo>) {
    subproc_stats_print_out(SubprocId::current(), out);
}

/// `mi_thread_stats_print_out`: print the statistics of the calling
/// thread's theap of its main heap, under `heap <heap_seq>`, then move
/// them into the heap. Nothing before the thread's first allocation.
pub fn thread_stats_print_out(out: Option<OutputTo>) {
    thread_stats_print_to(&mut Direct(out));
}

/// [`thread_stats_print_out`] to `out`.
pub(crate) fn thread_stats_print_to(out: &mut impl Out) {
    let theap = theap_default();
    if !theap.is_initialized() {
        return;
    }
    let stats = theap.stats().get();
    stats_print_to("heap", theap.heap().seq(), &stats, out);
    super::theap_stats_merge_to_heap(theap);
}
