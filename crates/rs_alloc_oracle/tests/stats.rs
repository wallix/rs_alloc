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
use rs_alloc::tooling::mimalloc::MiStats;
use rs_alloc::tooling::stats::MI_STAT;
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

/// `mi_stats_get` into `s`.
fn stats_get(api: &Api, s: *mut MiStats) -> bool {
    unsafe { (api.mi_stats_get)(s.cast()) }
}

/// The subprocess's statistics after merging the calling thread's theap's
/// into its heap.
fn stats(api: &Api) -> MiStats {
    let mut s = MiStats::new();
    unsafe { (api.mi_theap_stats_merge_to_heap)((api.mi_theap_get_default)()) };
    assert!(stats_get(api, &mut s), "{}: mi_stats_get", api.label);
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

/// The commit is the committed statistic, and a live, touched 64 MiB block
/// is in it and in the resident set.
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
        assert!(rss >= SIZE, "{}: rss {rss}", api.label);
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
        assert!(stats_get(api, &mut s), "{}", api.label);
        assert_eq!(s.size, size_of::<MiStats>(), "{}", api.label);
        s = MiStats::new();
        s.version += 1;
        assert!(!stats_get(api, &mut s), "{}: version", api.label);
        s = MiStats::new();
        s.size -= 8;
        assert!(!stats_get(api, &mut s), "{}: size", api.label);
        assert!(!stats_get(api, core::ptr::null_mut()), "{}", api.label);
    }
}

/// Upstream's release build (`MI_STATS` 1) counts every block a page
/// served, when the page's counts are merged. rs_alloc counts them only at
/// `MI_STAT` 1 and above (a debug build, or the `stats` feature): the
/// per-block count is an instruction on the allocation fast path. The page
/// counts are kept at every level.
#[test]
fn allocations_are_counted_at_upstream_levels() {
    for (api, stat) in [(&RS, MI_STAT), (&UP, 1)] {
        std::thread::spawn(move || {
            let before = stats(api);
            let ps: Vec<_> = (0..1000).map(|_| unsafe { (api.mi_malloc)(32) }).collect();
            let huge = unsafe { (api.mi_malloc)(8 << 20) };
            for p in ps {
                unsafe { (api.mi_free)(p) };
            }
            unsafe { (api.mi_free)(huge) };
            let after = stats(api);

            assert!(after.pages.total > before.pages.total, "{}", api.label);
            let huge_count = after.malloc_huge_count.total - before.malloc_huge_count.total;
            if stat == 0 {
                assert_eq!(after.malloc_huge_count.total, 0, "{}", api.label);
                assert_eq!(after.malloc_normal_count.total, 0, "{}", api.label);
            } else {
                // The small blocks' page stays in the theap, its counts not
                // merged yet; the huge page was freed and merged.
                assert!(huge_count >= 1, "{}: {huge_count} huge", api.label);
            }
            if stat > 1 {
                let requested = after.malloc_requested.total - before.malloc_requested.total;
                assert!(requested >= 32_000, "{}: {requested} B", api.label);
            }
        })
        .join()
        .unwrap();
    }
}

/// A thread's statistics reach the subprocess's when it ends.
#[test]
fn thread_statistics_merge_at_thread_done() {
    for api in [&RS, &UP] {
        let before = stats(api).pages.total;
        std::thread::spawn(move || {
            let p = unsafe { (api.mi_malloc)(8 << 20) };
            unsafe { (api.mi_free)(p) };
        })
        .join()
        .unwrap();
        // No merge on this thread: the count is in the subprocess's.
        let mut s = MiStats::new();
        assert!(stats_get(api, &mut s));
        assert!(s.pages.total > before, "{}", api.label);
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
    assert!(rs.contains("\"stat_version\": 6,"), "{rs}");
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
/// lines in upstream's format. The block and page lines come first, each
/// only when it counted something, which differs by `MI_STAT` (see
/// `allocations_are_counted_at_upstream_levels`) and by what the process
/// did; from the arena lines on, the reports have the same lines.
#[test]
fn stats_print_has_upstream_lines() {
    let report = |api: &Api| {
        let mut out = String::new();
        unsafe { (api.mi_stats_print_out)(Some(collect_output), (&raw mut out).cast()) };
        out
    };
    // A live block on each side: an arena exists, so the arena lines print.
    let held = unsafe { ((RS.mi_malloc)(1 << 20), (UP.mi_malloc)(1 << 20)) };
    let (rs, up) = (report(&RS), report(&UP));
    unsafe {
        (RS.mi_free)(held.0);
        (UP.mi_free)(held.1);
    }
    let from_pages = |report: &str| {
        let l = labels(report);
        let at = l
            .iter()
            .position(|l| l == "reserved")
            .unwrap_or_else(|| panic!("no `reserved` line:\n{report}"));
        l[at..].to_vec()
    };
    assert_eq!(from_pages(&rs), from_pages(&up), "{rs}\n{up}");
    // The header is byte for byte upstream's.
    assert_eq!(rs.lines().next(), up.lines().next());
    let line = |report: &str, label: &str| {
        report
            .lines()
            .find(|l| l.trim_start().starts_with(label))
            .map(str::to_owned)
            .unwrap_or_default()
    };
    assert!(line(&rs, "reserved").contains("iB"), "{rs}");

    let thread = |api: &Api| {
        let mut out = String::new();
        unsafe { (api.mi_thread_stats_print_out)(Some(collect_output), (&raw mut out).cast()) };
        out
    };
    let (rs, up) = (thread(&RS), thread(&UP));
    assert_eq!(rs.lines().next(), up.lines().next(), "{rs}\n{up}");
}

/// Declared by upstream's headers and not exported, as
/// `include/rs_mimalloc.h` says: memory the program commits itself
/// (`mi_manage_memory`), and `mi_collect_reduce`, which upstream's
/// `static.c` build does not define.
const NOT_EXPORTED: &[&str] = &["mi_manage_memory", "mi_collect_reduce"];

/// Every function upstream's public headers declare is exported by
/// rs_alloc-ffi (header-only macros and C++ templates excluded).
#[test]
fn every_upstream_function_is_exported() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let ffi = std::fs::read_to_string(root.join("crates/rs_alloc_ffi/src/lib.rs")).unwrap();
    let mut missing = Vec::new();
    for h in ["mimalloc.h", "mimalloc-stats.h"] {
        let text =
            std::fs::read_to_string(root.join("oracle/mimalloc-v3/include").join(h)).unwrap();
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
            if name.starts_with("mi_")
                && !name.starts_with("mi_decl_")
                && !NOT_EXPORTED.contains(&name.as_str())
                && !ffi.contains(&format!("fn {name}("))
            {
                missing.push(name);
            }
        }
    }
    missing.sort();
    missing.dedup();
    assert!(missing.is_empty(), "{missing:?}");
}
