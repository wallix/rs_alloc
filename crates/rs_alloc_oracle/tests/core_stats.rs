//! Differential of the v3 statistics (`rs_alloc`'s `mimalloc`, the
//! `mimalloc-stats.h` part) against upstream v3.7.2: the layout of
//! `mi_stats_t`, the bin sizes, and the text `_mi_stats_print` and
//! `mi_stats_as_json` make of the same statistics.
//!
//! Each side reads one `mi_stats_t` filled with a distinct value per word,
//! by its own layout: a field at another offset prints another value.
//!
//! Run: cargo test -p rs_alloc-oracle --test core_stats
#![cfg(target_os = "linux")]
#![allow(clippy::undocumented_unsafe_blocks)] // plain mi_* calls on local buffers

use core::ffi::{CStr, c_char, c_void};

use rs_alloc::capi::options::OutputTo;
use rs_alloc::tooling::mimalloc as rs;
use rs_alloc_oracle::v3 as c;

/// Statistics with the version 6 header and, in each 64-bit word after
/// it, a distinct value of a few magnitudes (bytes to GiB).
fn patterned() -> rs::MiStats {
    let mut s = rs::MiStats::new();
    let words = (size_of::<rs::MiStats>() - 2 * size_of::<usize>()) / 8;
    let base = (&raw mut s.pages).cast::<i64>();
    for i in 0..words {
        let v = (i as i64 * 7_919 + 13).pow(2) % 5_000_000_000 + i as i64;
        // In bounds: `words` 64-bit words follow the header.
        unsafe { base.add(i).write(v) };
    }
    s
}

/// The pieces an output function received.
unsafe extern "C" fn capture(msg: *const c_char, arg: *mut c_void) {
    let v = unsafe { &mut *arg.cast::<Vec<String>>() };
    v.push(
        unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned(),
    );
}

/// The lines that depend on the moment or on the allocator's own process
/// accounting.
fn steady(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .filter(|l| !l.starts_with("  elapsed") && !l.starts_with("  process     :"))
        .collect()
}

/// Upstream takes rs_alloc's `mi_stats_t`, and refuses it a word short.
#[test]
fn the_layouts_agree() {
    unsafe { c::mi_free(c::mi_malloc(8)) };
    let mut s = rs::MiStats::new();
    assert!(unsafe { c::mi_stats_get((&raw mut s).cast()) });
    assert_eq!(s.size, size_of::<rs::MiStats>());
    s.size -= size_of::<usize>();
    assert!(!unsafe { c::mi_stats_get((&raw mut s).cast()) });
}

#[test]
fn the_bin_sizes_agree() {
    for bin in 0..rs::MiStats::new().malloc_bins.len() + 2 {
        assert_eq!(
            rs::stats_get_bin_size(bin),
            unsafe { c::mi_stats_get_bin_size(bin) },
            "bin {bin}"
        );
    }
}

/// `_mi_stats_print` of the same statistics: the same pieces (whole
/// lines), but for the time and the process line. Upstream counts blocks
/// (`MI_STATS` 1); without [`rs::STATS`] rs_alloc prints no blocks, so
/// both are given statistics that allocated nothing then.
#[test]
fn the_text_agrees() {
    let mut s = patterned();
    if !rs::STATS {
        s.allocated.total = 0;
    }
    let mut up: Vec<String> = Vec::new();
    unsafe {
        c::_mi_stats_print(
            c"subproc".as_ptr(),
            7,
            (&raw const s).cast(),
            Some(capture),
            (&raw mut up).cast(),
        );
    }
    let mut ours: Vec<String> = Vec::new();
    let out = unsafe { OutputTo::new(capture, (&raw mut ours).cast()) };
    rs::stats_print("subproc", 7, &s, Some(out));
    assert!(up.len() > 40, "{up:?}");
    assert_eq!(steady(ours), steady(up));
}

/// `mi_stats_as_json` of the same statistics: the same text, but for the
/// process information.
#[test]
fn the_json_agrees() {
    let mut s = patterned();
    let p = unsafe { c::mi_stats_as_json((&raw mut s).cast(), 0, core::ptr::null_mut()) };
    assert!(!p.is_null());
    let up = unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_owned();
    unsafe { c::mi_free(p.cast()) };
    let mut ours = String::new();
    rs::stats_write_json(&s, &mut ours).unwrap();
    let steady = |t: &str| -> Vec<String> {
        let (head, rest) = t.split_once("  \"process\": {\n").unwrap();
        let (_, fields) = rest.split_once("  },\n").unwrap();
        head.lines()
            .chain(fields.lines())
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(steady(&ours), steady(&up));
}
