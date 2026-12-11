//! Statistics, process accounting and the exported symbol set of rs_alloc
//! against upstream's, which the op-sequence harness cannot see.
//!
//! Upstream is built with `MI_DEBUG=0`, so at `MI_STAT` 0; rs_alloc is at
//! `rs_alloc::tooling::stats::MI_STAT`, 2 in a debug build. The statistics are
//! process-wide and the tests run in parallel, so they compare differences
//! and lower bounds.
#![cfg(target_os = "linux")]
#![allow(clippy::undocumented_unsafe_blocks)] // plain mi_* calls on local out-params

use core::ffi::{c_char, c_void};
use rs_alloc::tooling::stats::{MI_STAT, MiStats};
use rs_alloc_oracle::{Api, RS, UP};

/// `mi_process_info` as (elapsed_ms, rss, commit, peak_commit).
fn process_info(api: &Api) -> (usize, usize, usize, usize) {
    let (mut e, mut u, mut s, mut rss, mut prss, mut c, mut pc, mut f) = (0, 0, 0, 0, 0, 0, 0, 0);
    unsafe {
        (api.mi_process_info)(
            &mut e, &mut u, &mut s, &mut rss, &mut prss, &mut c, &mut pc, &mut f,
        );
    }
    (e, rss, c, pc)
}

/// The main statistics after merging the calling thread's.
fn stats(api: &Api) -> MiStats {
    let mut s = MiStats::new();
    unsafe {
        (api.mi_stats_merge)();
        assert!((api.mi_stats_get)(&mut s), "{}: mi_stats_get", api.label);
    }
    s
}

/// `elapsed_msecs` counts from the process initialisation; both allocators
/// were initialised at most a few seconds apart in this process.
#[test]
fn process_info_elapsed_is_since_process_start() {
    for api in [&RS, &UP] {
        let p = unsafe { (api.mi_malloc)(8) };
        unsafe { (api.mi_free)(p) };
    }
    let (rs, ..) = process_info(&RS);
    let (up, ..) = process_info(&UP);
    assert!(
        rs.abs_diff(up) < 60_000,
        "elapsed: rs_alloc {rs} ms, mimalloc {up} ms"
    );
}

/// The commit is the committed statistic, and on Linux the resident set
/// reads the same: a live, touched 64 MiB block is in all of them.
#[test]
fn process_info_reports_the_commit() {
    const SIZE: usize = 64 << 20;
    for api in [&RS, &UP] {
        let p = unsafe { (api.mi_malloc)(SIZE) };
        assert!(!p.is_null());
        unsafe { p.cast::<u8>().write_bytes(1, SIZE) };
        let (_, rss, commit, peak_commit) = process_info(api);
        let committed = stats(api).committed;
        unsafe { (api.mi_free)(p) };
        assert!(commit >= SIZE, "{}: commit_current = {commit}", api.label);
        assert!(peak_commit >= commit, "{}: peak {peak_commit}", api.label);
        assert_eq!(rss, commit, "{}: rss stands in for commit", api.label);
        assert!(
            committed.current >= SIZE as i64 && committed.peak >= committed.current,
            "{}: {committed:?}",
            api.label
        );
    }
}

/// `mi_stats_get` takes upstream's `mi_stats_t`: upstream accepts
/// rs_alloc's structure, so the size and version agree, and both refuse
/// another size or version.
#[test]
fn stats_get_takes_upstream_layout() {
    for api in [&RS, &UP] {
        let mut s = MiStats::new();
        unsafe {
            assert!((api.mi_stats_get)(&mut s), "{}", api.label);
            // Upstream returns `size` and `version` zeroed: `mi_stats_reset`
            // clears them in `_mi_stats_main` with everything else.
            if api.label == RS.label {
                assert_eq!(s.size, size_of::<MiStats>());
            }
            s = MiStats::new();
            s.version += 1;
            assert!(!(api.mi_stats_get)(&mut s), "{}: version", api.label);
            s = MiStats::new();
            s.size -= 8;
            assert!(!(api.mi_stats_get)(&mut s), "{}: size", api.label);
            assert!(!(api.mi_stats_get)(core::ptr::null_mut()), "{}", api.label);
        }
    }
}

/// Upstream counts single-block pages at every `MI_STAT`, and blocks up to
/// `MI_MEDIUM_OBJ_SIZE_MAX` from `MI_STAT` 1.
#[test]
fn allocations_are_counted_at_upstream_levels() {
    for (api, stat) in [(&RS, MI_STAT), (&UP, 0)] {
        std::thread::spawn(move || {
            let before = stats(api);
            let ps: Vec<_> = (0..1000).map(|_| unsafe { (api.mi_malloc)(32) }).collect();
            let huge = unsafe { (api.mi_malloc)(8 << 20) };
            let live = stats(api);
            for p in ps {
                unsafe { (api.mi_free)(p) };
            }
            unsafe { (api.mi_free)(huge) };
            let after = stats(api);

            let huge_count = live.malloc_huge_count.total - before.malloc_huge_count.total;
            let huge_bytes = live.malloc_huge.total - before.malloc_huge.total;
            assert!(huge_count >= 1, "{}: {huge_count} huge", api.label);
            assert!(huge_bytes >= 8 << 20, "{}: {huge_bytes} B", api.label);

            let normal = live.malloc_normal_count.total - before.malloc_normal_count.total;
            let requested = live.malloc_requested.total - before.malloc_requested.total;
            if stat == 0 {
                assert_eq!(live.malloc_normal_count.total, 0, "{}", api.label);
                assert_eq!(live.malloc_normal.total, 0, "{}", api.label);
                assert_eq!(live.pages.total, 0, "{}", api.label);
                // The free of a single-block page is counted from `MI_STAT` 1.
                assert!(
                    after.malloc_huge.current >= live.malloc_huge.current,
                    "{}",
                    api.label
                );
            } else {
                assert!(normal >= 1000, "{}: {normal} blocks", api.label);
                assert!(
                    live.malloc_normal.total - before.malloc_normal.total >= 32_000,
                    "{}",
                    api.label
                );
                assert!(
                    live.malloc_normal.current - after.malloc_normal.current >= 32_000,
                    "{}: frees are not counted",
                    api.label
                );
                assert!(live.pages.total > before.pages.total, "{}", api.label);
            }
            if stat > 1 {
                assert!(requested >= 32_000, "{}: {requested} B", api.label);
                let bins: i64 = live.malloc_bins.iter().map(|b| b.total).sum::<i64>()
                    - before.malloc_bins.iter().map(|b| b.total).sum::<i64>();
                assert!(bins >= 1000, "{}: {bins} in bins", api.label);
            } else {
                assert_eq!(live.malloc_requested.total, 0, "{}", api.label);
            }
        })
        .join()
        .unwrap();
    }
}

/// A thread's statistics reach the main ones when it ends.
#[test]
fn thread_statistics_merge_at_thread_done() {
    for api in [&RS, &UP] {
        let before = stats(api).malloc_huge_count.total;
        std::thread::spawn(move || {
            let p = unsafe { (api.mi_malloc)(8 << 20) };
            unsafe { (api.mi_free)(p) };
        })
        .join()
        .unwrap();
        // No merge on this thread: the count is in the main statistics.
        let mut s = MiStats::new();
        assert!(unsafe { (api.mi_stats_get)(&mut s) });
        assert!(s.malloc_huge_count.total > before, "{}", api.label);
    }
}

/// The member names of a JSON text, in order.
fn json_keys(text: &str) -> Vec<String> {
    text.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// `mi_stats_get_json` has upstream's members in upstream's order.
#[test]
fn stats_json_has_upstream_members() {
    let text = |api: &Api| unsafe {
        let p = (api.mi_stats_get_json)(0, core::ptr::null_mut());
        assert!(!p.is_null(), "{}", api.label);
        let s = std::ffi::CStr::from_ptr(p).to_str().unwrap().to_owned();
        (api.mi_free)(p.cast());
        s
    };
    let (rs, up) = (text(&RS), text(&UP));
    assert_eq!(json_keys(&rs), json_keys(&up));
    assert_eq!(rs.lines().count(), up.lines().count());
    assert!(rs.contains("\"stat_version\": 4,"), "{rs}");
}

unsafe extern "C" fn collect_output(msg: *const c_char, arg: *mut c_void) {
    let out = unsafe { &mut *arg.cast::<String>() };
    out.push_str(unsafe { std::ffi::CStr::from_ptr(msg) }.to_str().unwrap());
}

/// The labels of the lines of a statistics report.
fn labels(report: &str) -> Vec<String> {
    report
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(label, _)| label.trim().to_owned())
        .collect()
}

/// `mi_stats_print_out` writes to the function it is given, with upstream's
/// lines in upstream's format. At `MI_STAT` 0 the reports have the same
/// lines; above, rs_alloc adds the allocation lines upstream adds there.
#[test]
fn stats_print_has_upstream_lines() {
    let report = |api: &Api| {
        let mut out = String::new();
        unsafe { (api.mi_stats_print_out)(Some(collect_output), (&raw mut out).cast()) };
        out
    };
    let (rs, up) = (report(&RS), report(&UP));
    let (rs_labels, up_labels) = (labels(&rs), labels(&up));
    if MI_STAT == 0 {
        assert_eq!(rs_labels, up_labels, "{rs}\n{up}");
    } else {
        let mut rest = rs_labels.iter();
        for label in &up_labels {
            assert!(rest.any(|l| l == label), "no `{label}` line:\n{rs}\n{up}");
        }
        for label in ["binned", "huge", "total"] {
            assert!(rs_labels.iter().any(|l| l == label), "{rs}");
        }
    }
    // The header and a counter line are byte for byte upstream's.
    assert_eq!(rs.lines().next(), up.lines().next());
    let line = |report: &str, label: &str| {
        report
            .lines()
            .find(|l| l.trim_start().starts_with(label))
            .map(str::to_owned)
            .unwrap_or_default()
    };
    assert_eq!(line(&rs, "-cached:"), line(&up, "-cached:"), "{rs}\n{up}");
    assert!(line(&rs, "reserved:").contains("iB"), "{rs}");

    let mut thread = String::new();
    unsafe { (RS.mi_thread_stats_print_out)(Some(collect_output), (&raw mut thread).cast()) };
    assert_eq!(thread.lines().next(), up.lines().next());
}

/// Every function upstream's public headers declare is exported by
/// rs_alloc-ffi (header-only macros and C++ templates excluded).
#[test]
fn every_upstream_function_is_exported() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let ffi = std::fs::read_to_string(root.join("crates/rs_alloc_ffi/src/lib.rs")).unwrap();
    let mut missing = Vec::new();
    for h in ["mimalloc.h", "mimalloc-stats.h"] {
        let text = std::fs::read_to_string(root.join("oracle/mimalloc/include").join(h)).unwrap();
        for line in text
            .lines()
            .filter(|l| l.trim_start().starts_with("mi_decl_"))
        {
            // The function name is the identifier right before the first `(`.
            let Some(open) = line.find('(') else {
                continue;
            };
            let name: String = line[..open]
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if name.starts_with("mi_") && !ffi.contains(&format!("fn {name}(")) {
                missing.push(name);
            }
        }
    }
    missing.sort();
    missing.dedup();
    assert!(missing.is_empty(), "{missing:?}");
}
