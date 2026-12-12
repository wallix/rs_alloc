//! The statistics as JSON (upstream `src/util/stats.c`:
//! `mi_stats_get_json_from` and its callers), in upstream's format.
//!
//! The text goes to a caller's buffer or to a block of the v3 core, grown
//! by doubling (`mi_json_buf_t`); the block is the caller's to free with
//! [`free`](crate::alloc::free).

#![allow(unsafe_code)]

use core::fmt;
use core::ptr::NonNull;

use super::StatCount;
use super::{MiStats, STAT_VERSION, StatField, heap_get_stats, process_info, subproc_stats_get};
use super::{stats_get, stats_get_bin_size};
use crate::alloc::{free, good_size, realloc, zalloc};
use crate::bitmap::{CBIN_COUNT, ChunkBin};
use crate::geometry::LARGE_PAGE_SIZE;
use crate::page::{
    BIN_HUGE, LARGE_MAX_OBJ_SIZE, MEDIUM_PAGE_SIZE, SMALL_MAX_OBJ_SIZE, SMALL_PAGE_SIZE,
    block_size_is_medium,
};
use crate::subproc::SubprocId;
use crate::theap::Heap;

/// The size of the first block (`mi_good_size(12*MI_KiB)`).
const JSON_FIRST_SIZE: usize = 12 * 1024;

/// `mi_json_buf_t`: the text so far, NUL-terminated, in the caller's
/// buffer or in a block of the v3 core.
struct JsonBuf<'a> {
    buf: &'a mut [u8],
    /// The block `buf` views, when it is one (`can_realloc`).
    block: Option<NonNull<u8>>,
    used: usize,
    /// Output was dropped.
    truncated: bool,
}

impl JsonBuf<'_> {
    /// `mi_json_buf_expand`: terminate the text at the end of the buffer,
    /// then grow the block (12 KiB first, then twice the size). False for
    /// a caller's buffer or when out of memory.
    fn expand(&mut self) -> bool {
        if let Some(last) = self.buf.last_mut() {
            *last = 0;
        }
        let Some(p) = self.block else {
            return false;
        };
        let size = self.buf.len();
        let Some(newsize) = size.checked_mul(2) else {
            return false;
        };
        // The view goes before the block moves.
        self.buf = &mut [];
        // SAFETY: `p` is the live block of `size` bytes this buffer
        // allocated and alone uses; nothing views it any more.
        let q = unsafe { realloc(p.as_ptr(), newsize) };
        let Some(q) = NonNull::new(q) else {
            self.buf = block_bytes(p, size);
            return false;
        };
        self.block = Some(q);
        self.buf = block_bytes(q, newsize);
        // `mi_rezalloc`: the new part is zero.
        if let Some(tail) = self.buf.get_mut(size..) {
            tail.fill(0);
        }
        true
    }
}

/// The `size` bytes of the block `p` of the v3 core.
fn block_bytes<'a>(p: NonNull<u8>, size: usize) -> &'a mut [u8] {
    // SAFETY: `p` is a live block of at least `size` bytes (`zalloc` or
    // `realloc` of that size), owned by the `JsonBuf` that takes this view
    // as its only one; the view is dropped before the block is reallocated
    // or freed, or the block handed to the caller.
    unsafe { core::slice::from_raw_parts_mut(p.as_ptr(), size) }
}

impl fmt::Write for JsonBuf<'_> {
    /// `mi_json_buf_print`: append `s`, keeping room for the NUL; stop at
    /// the first byte that does not fit.
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &c in s.as_bytes() {
            if self.used + 1 >= self.buf.len() && !self.expand() {
                self.truncated = true;
                return Ok(());
            }
            if let Some(slot) = self.buf.get_mut(self.used) {
                *slot = c;
                self.used += 1;
            }
        }
        if let Some(slot) = self.buf.get_mut(self.used) {
            *slot = 0;
        }
        Ok(())
    }
}

/// `mi_json_buf_print_count`.
fn print_count(w: &mut impl fmt::Write, stat: &StatCount) -> fmt::Result {
    writeln!(
        w,
        "{{ \"total\": {}, \"peak\": {}, \"current\": {} }},",
        stat.total, stat.peak, stat.current
    )
}

/// The size of the pages of a bin's blocks (0 for huge blocks).
fn bin_page_size(binsize: usize) -> usize {
    if binsize <= SMALL_MAX_OBJ_SIZE {
        SMALL_PAGE_SIZE
    } else if block_size_is_medium(binsize) {
        MEDIUM_PAGE_SIZE
    } else if binsize <= LARGE_MAX_OBJ_SIZE {
        LARGE_PAGE_SIZE
    } else {
        0
    }
}

/// The letter of a chunk bin.
fn chunk_bin_letter(bin: usize) -> &'static str {
    match bin {
        b if b == ChunkBin::Small as usize => "S",
        b if b == ChunkBin::Medium as usize => "M",
        b if b == ChunkBin::Large as usize => "L",
        b if b == ChunkBin::Huge as usize => "H",
        b if b == ChunkBin::Other as usize => "X",
        _ => " ",
    }
}

/// The text of `mi_stats_get_json`: the version, the process information,
/// every field of `stats` and its bins, as upstream writes them.
pub fn stats_write_json(stats: &MiStats, w: &mut impl fmt::Write) -> fmt::Result {
    w.write_str("{\n")?;
    writeln!(w, "  \"stat_version\": {STAT_VERSION},")?;
    writeln!(w, "  \"mimalloc_version\": {},", crate::version())?;
    let p = process_info();
    w.write_str("  \"process\": {\n")?;
    writeln!(w, "    \"elapsed_msecs\": {},", p.elapsed_msecs)?;
    writeln!(w, "    \"user_msecs\": {},", p.user_msecs)?;
    writeln!(w, "    \"system_msecs\": {},", p.system_msecs)?;
    writeln!(w, "    \"page_faults\": {},", p.page_faults)?;
    writeln!(w, "    \"rss_current\": {},", p.current_rss)?;
    writeln!(w, "    \"rss_peak\": {},", p.peak_rss)?;
    writeln!(w, "    \"commit_current\": {},", p.current_commit)?;
    writeln!(w, "    \"commit_peak\": {}", p.peak_commit)?;
    w.write_str("  },\n")?;

    let mut r = Ok(());
    stats.visit_fields(|name, field| {
        r = r.and_then(|()| match field {
            StatField::Count(c) => {
                write!(w, "  \"{name}\": ")?;
                print_count(w, c)
            }
            StatField::Counter(c) => writeln!(w, "  \"{name}\": {},", c.total),
        });
    });
    r?;

    for (name, bins) in [
        ("malloc_bins", &stats.malloc_bins),
        ("page_bins", &stats.page_bins),
    ] {
        writeln!(w, "  \"{name}\": [")?;
        for (i, stat) in bins.iter().enumerate() {
            let binsize = stats_get_bin_size(i);
            writeln!(
                w,
                "    {{ \"total\": {}, \"peak\": {}, \"current\": {}, \"block_size\": {binsize}, \"page_size\": {} }}{}",
                stat.total,
                stat.peak,
                stat.current,
                bin_page_size(binsize),
                if i == BIN_HUGE { "" } else { "," }
            )?;
        }
        w.write_str("  ],\n")?;
    }
    w.write_str("  \"chunk_bins\": [\n")?;
    for (i, stat) in stats.chunk_bins.iter().enumerate() {
        writeln!(
            w,
            "    {{ \"total\": {}, \"peak\": {}, \"current\": {}, \"bin\": \"{}\" }}{}",
            stat.total,
            stat.peak,
            stat.current,
            chunk_bin_letter(i),
            if i == CBIN_COUNT - 1 { "" } else { "," }
        )?;
    }
    w.write_str("  ]\n")?;
    w.write_str("}\n")
}

/// `mi_stats_as_json` (`mi_stats_get_json_from`): [`stats_write_json`] of
/// `stats`, NUL-terminated, into `buf` (zeroed first) when it is not
/// empty, else into a fresh block of the v3 core, which the caller frees
/// with [`free`](crate::alloc::free). The text's start; `None` when
/// `stats` lacks the version 6 header, when out of memory or when the text
/// does not fit in `buf` (which then holds a NUL-terminated prefix).
pub fn stats_as_json(stats: &MiStats, buf: Option<&mut [u8]>) -> Option<NonNull<u8>> {
    if !stats.has_header() {
        return None;
    }
    let mut hbuf = match buf {
        Some(b) if !b.is_empty() => {
            b.fill(0);
            JsonBuf {
                buf: b,
                block: None,
                used: 0,
                truncated: false,
            }
        }
        _ => {
            let size = good_size(JSON_FIRST_SIZE);
            let p = NonNull::new(zalloc(size))?;
            JsonBuf {
                buf: block_bytes(p, size),
                block: Some(p),
                used: 0,
                truncated: false,
            }
        }
    };
    // `JsonBuf` never fails: a text that does not fit sets `truncated`.
    let _ = stats_write_json(stats, &mut hbuf);
    let JsonBuf {
        buf,
        block,
        truncated,
        ..
    } = hbuf;
    let start = NonNull::new(buf.as_mut_ptr());
    if !truncated {
        return block.or(start);
    }
    if let Some(p) = block {
        // SAFETY: `p` is the block this call allocated; its view `buf` is
        // not used any more and the block is not returned.
        unsafe { free(p.as_ptr()) };
    }
    None
}

/// `mi_stats_get_json`: [`stats_as_json`] of the statistics of the calling
/// thread's subprocess and its heaps.
pub fn stats_get_json(buf: Option<&mut [u8]>) -> Option<NonNull<u8>> {
    stats_as_json(&stats_get(), buf)
}

/// `mi_heap_stats_get_json`: [`stats_as_json`] of a heap's statistics (the
/// calling thread's theap of it moved in first).
pub fn heap_stats_get_json(heap: &Heap, buf: Option<&mut [u8]>) -> Option<NonNull<u8>> {
    stats_as_json(&heap_get_stats(heap).get(), buf)
}

/// `mi_subproc_stats_get_json`: [`stats_as_json`] of the statistics of a
/// subprocess and its heaps; `None` for an id that names no subprocess.
pub fn subproc_stats_get_json(id: SubprocId, buf: Option<&mut [u8]>) -> Option<NonNull<u8>> {
    stats_as_json(&subproc_stats_get(id)?, buf)
}
