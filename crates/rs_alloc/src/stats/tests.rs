// The JSON block of the core is read and freed through its pointer.
#![allow(unsafe_code)]

use super::*;
use crate::page::bin_size;

/// A count adds up as upstream's: the peak follows the current count, a
/// merge moves everything and zeroes the source.
#[test]
fn counts_update_and_merge() {
    let a = Stats::new();
    a.pages.increase(3, true);
    a.pages.decrease(1, true);
    a.malloc_count.increase(5, true);
    assert_eq!(
        a.pages.get(),
        StatCount {
            total: 3,
            peak: 3,
            current: 2
        }
    );
    let b = Stats::new();
    b.pages.increase(1, false);
    stats_merge_into(&b, &a);
    // The peak: `b`'s current count plus `a`'s peak.
    assert_eq!(
        b.pages.get(),
        StatCount {
            total: 4,
            peak: 4,
            current: 3
        }
    );
    assert_eq!(b.malloc_count.get().total, 5);
    assert_eq!(a.pages.get(), StatCount::ZERO);
    assert_eq!(a.malloc_count.get().total, 0);
    // A merge into itself changes nothing.
    stats_merge_into(&b, &b);
    assert_eq!(b.pages.get().current, 3);
    // An adjust takes back the total and, at the peak, the peak.
    b.pages.adjust_decrease(1, false);
    assert_eq!(
        b.pages.get(),
        StatCount {
            total: 3,
            peak: 3,
            current: 2
        }
    );
    b.pages.adjust_decrease(1, true);
    assert_eq!(
        b.pages.get(),
        StatCount {
            total: 2,
            peak: 2,
            current: 1
        }
    );
}

/// The copy carries upstream's header.
#[test]
fn the_copy_has_the_version_6_header() {
    let s = Stats::new().get();
    assert_eq!(s.version, 6);
    assert_eq!(s.size, core::mem::size_of::<MiStats>());
    assert_eq!(s.malloc_bins.len(), BIN_HUGE + 1);
    assert_eq!(s.chunk_bins.len(), CBIN_COUNT);
}

/// `mi_stats_t` is 4480 bytes on 64-bit targets and 4472 on 32-bit ones,
/// as `mimalloc-stats.h` lays it out (the offsets are asserted at compile
/// time beside the type).
#[test]
fn the_layout_is_mimalloc_stats_h() {
    let expected = if usize::BITS == 64 { 4480 } else { 4472 };
    assert_eq!(core::mem::size_of::<MiStats>(), expected);
    assert_eq!(core::mem::align_of::<MiStats>(), 8);
}

/// `mi_stats_copy` copies only into a version 6 structure of this size,
/// from one of the same size.
#[test]
fn a_copy_needs_the_header() {
    let mut from = MiStats::new();
    from.pages.total = 7;
    let mut to = MiStats::new();
    to.size -= 8;
    assert!(!stats_copy(&mut to, &from));
    assert_eq!(to.pages.total, 0);
    to.header_init();
    to.version = STAT_VERSION - 1;
    assert!(!stats_copy(&mut to, &from));
    to.init();
    from.size += 8;
    assert!(!stats_copy(&mut to, &from));
    from.header_init();
    assert!(stats_copy(&mut to, &from));
    assert_eq!(to.pages.total, 7);
    assert!(to.has_header());
}

/// The bin sizes, and 0 past the huge bin.
#[test]
fn bin_sizes_stop_at_the_huge_bin() {
    assert_eq!(stats_get_bin_size(1), core::mem::size_of::<usize>());
    assert_eq!(stats_get_bin_size(BIN_HUGE), bin_size(BIN_HUGE));
    assert_eq!(stats_get_bin_size(BIN_HUGE + 1), 0);
}

/// The getters: an unknown subprocess has none, the empty theap none.
#[test]
fn getters_refuse_what_does_not_exist() {
    let p = crate::alloc::malloc(64);
    assert!(subproc_stats_get(SubprocId::main()).is_some());
    assert!(subproc_stats_get_exclusive(SubprocId::current()).is_some());
    let t = theap_default();
    assert!(theap_stats_get(t).is_some_and(|s| s.has_header()));
    assert!(theap_stats_get(crate::theap::theap_empty()).is_none());
    // SAFETY: `p` is a live block of `malloc`.
    unsafe { crate::alloc::free(p) };
    stats_merge();
    stats_reset();
}

/// A main heap is `heap_seq` 0; a new heap takes the next number.
#[test]
fn heaps_are_numbered_in_creation_order() {
    assert_eq!(crate::theap::heap_main().seq(), 0);
    let a = crate::heap::HeapHandle::new().expect("heap");
    let b = crate::heap::HeapHandle::new().expect("heap");
    assert!(a.heap().seq() > 0);
    assert!(b.heap().seq() > a.heap().seq());
    a.delete();
    b.delete();
}

/// The process clock runs, and each peak is at least its current value.
#[test]
fn process_info_is_consistent() {
    let p = process_info();
    assert!(p.peak_rss >= p.current_rss);
    assert!(p.peak_commit >= p.current_commit);
    assert!(process_info().elapsed_msecs >= p.elapsed_msecs);
}

/// What the printers emit, piece by piece.
struct Capture(std::vec::Vec<std::string::String>);

impl print::Out for Capture {
    fn put(&mut self, msg: &str) {
        self.0.push(msg.into());
    }
}

/// `mi_print_number`'s texts, as C's `printf` gives them.
#[test]
fn numbers_print_as_upstream() {
    let text = |n, as_bytes, base| {
        let mut c = Capture(std::vec::Vec::new());
        print::print_number(n, &mut c, false, as_bytes, base);
        c.0.concat()
    };
    assert_eq!(text(0, true, 1024), "0      ");
    assert_eq!(text(1, true, 1024), "");
    assert_eq!(text(1, false, 1000), "1      ");
    assert_eq!(text(1024, true, 1024), "1.0 KiB");
    assert_eq!(text(1500, false, 1000), "1.5 K  ");
    assert_eq!(text(3 << 20, true, 1024), "3.0 MiB");
    assert_eq!(text(-2048, true, 1024), "-2.0 KiB");
    assert_eq!(text(999, false, 1000), "999      ");
    assert_eq!(text(5 << 29, true, 1024), "2.5 GiB");
    assert_eq!(text(1_234_567, false, 1000), "1.2 M  ");
}

/// `_mi_stats_print`: whole lines, the sections present only when they
/// counted something, upstream's columns.
#[test]
fn statistics_print_in_upstream_format() {
    let mut s = MiStats::new();
    let mut c = Capture(std::vec::Vec::new());
    print::stats_print_to("subproc", 3, &s, &mut c);
    assert_eq!(
        c.0.first().map(std::string::String::as_str),
        Some("subproc 3\n")
    );
    assert!(c.0.iter().all(|l| l.ends_with('\n')));
    assert!(
        !c.0.iter()
            .any(|l| l.starts_with(" pages") || l.starts_with(" arenas"))
    );
    assert!(
        c.0.iter()
            .any(|l| l == " process           peak       total     current   \n")
    );
    assert!(c.0.iter().any(|l| l.starts_with("  threads     :")));
    assert!(c.0.iter().any(|l| l.starts_with("  numa nodes  :")));
    assert!(
        c.0.iter()
            .any(|l| l.starts_with("  elapsed     :") && l.ends_with(" s\n"))
    );
    assert!(c.0.iter().any(|l| l.starts_with("  process     : user: ")));
    assert_eq!(c.0.last().map(std::string::String::as_str), Some("\n"));

    s.pages = StatCount {
        total: 5,
        peak: 3,
        current: 2,
    };
    s.page_committed = StatCount {
        total: 1 << 20,
        peak: 65536,
        current: 1,
    };
    s.arena_count.total = 1;
    let mut c = Capture(std::vec::Vec::new());
    print::stats_print_to("heap", 0, &s, &mut c);
    let lines = &c.0;
    let at = |l: &str| lines.iter().position(|x| x == l);
    let pages = at(" pages             peak       total     current   \n").expect("pages");
    assert_eq!(
        lines.get(pages + 1).map(std::string::String::as_str),
        Some("  touched     :    64.0 KiB     1.0 MiB            \n")
    );
    assert_eq!(
        lines.get(pages + 2).map(std::string::String::as_str),
        Some("  pages       :     3           5           2      \n")
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("  stat avg    :     0.0 avg"))
    );
    let arenas = at(" arenas            peak       total     current   \n").expect("arenas");
    assert!(arenas > pages);
    assert!(lines.iter().any(|l| l.starts_with("  heap waits  :")));
}

/// The bins (with [`STATS`]) print each bin that allocated, the huge one
/// in bytes.
#[test]
fn the_bins_print_with_their_page_kind() {
    let mut s = MiStats::new();
    s.allocated.total = 1;
    s.malloc_bins[1].total = 2;
    s.malloc_bins[BIN_HUGE].total = 1;
    s.malloc_huge.total = 1 << 22;
    let mut c = Capture(std::vec::Vec::new());
    print::stats_print_to("heap", 0, &s, &mut c);
    let has = |p: &str| c.0.iter().any(|l| l.starts_with(p));
    assert_eq!(
        c.0.iter()
            .any(|l| l
                == " blocks            peak       total     current       block      total#   \n"),
        STATS
    );
    assert_eq!(has("  bin S    1  :"), STATS);
    assert_eq!(has("  bin H   73  :"), STATS);
    assert_eq!(has("  requested~  :"), STATS);
}

/// The whole of what each subprocess printer prints is whole lines that
/// start with a title.
#[test]
fn the_printers_title_their_statistics() {
    let p = crate::alloc::malloc(64);
    let heap = crate::heap::HeapHandle::new().expect("heap");
    let mut c = Capture(std::vec::Vec::new());
    print::subproc_heap_stats_print_to(SubprocId::main(), &mut c);
    let titles: std::vec::Vec<_> =
        c.0.iter()
            .filter(|l| l.starts_with("heap ") || l.starts_with("subproc "))
            .cloned()
            .collect();
    // Newest heap first, the main heap and the subprocess last. Other tests
    // make heaps concurrently: the order is checked, not the first title.
    let own = std::format!("heap {}\n", heap.heap().seq());
    assert!(titles.contains(&own));
    let seqs: std::vec::Vec<usize> = titles
        .iter()
        .filter_map(|l| l.strip_prefix("heap ")?.trim_end().parse().ok())
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] > w[1]));
    assert_eq!(
        titles.iter().rev().nth(1).map(std::string::String::as_str),
        Some("heap 0\n")
    );
    assert_eq!(
        titles.last().map(std::string::String::as_str),
        Some("subproc 0\n")
    );
    let mut c = Capture(std::vec::Vec::new());
    print::subproc_stats_print_to(SubprocId::main(), &mut c);
    assert_eq!(
        c.0.first().map(std::string::String::as_str),
        Some("subproc 0\n")
    );
    let mut c = Capture(std::vec::Vec::new());
    print::thread_stats_print_to(&mut c);
    assert_eq!(
        c.0.first().map(std::string::String::as_str),
        Some("heap 0\n")
    );
    heap.delete();
    // SAFETY: `p` is a live block of `malloc`.
    unsafe { crate::alloc::free(p) };
}

/// A JSON value: just enough of the grammar for `mi_stats_get_json`'s
/// text (objects, arrays, strings without escapes, integers).
fn json_value<'a>(
    s: &'a [u8],
    keys: &mut std::vec::Vec<&'a str>,
    depth: usize,
) -> Option<&'a [u8]> {
    let s = skip_ws(s);
    match s.first()? {
        b'{' => {
            let mut s = skip_ws(s.get(1..)?);
            if s.first() == Some(&b'}') {
                return s.get(1..);
            }
            loop {
                let (key, rest) = json_string(s)?;
                if depth == 0 {
                    keys.push(key);
                }
                let rest = skip_ws(rest);
                (rest.first() == Some(&b':')).then_some(())?;
                s = skip_ws(json_value(rest.get(1..)?, keys, depth + 1)?);
                match s.first()? {
                    b',' => s = skip_ws(s.get(1..)?),
                    b'}' => return s.get(1..),
                    _ => return None,
                }
            }
        }
        b'[' => {
            let mut s = skip_ws(s.get(1..)?);
            if s.first() == Some(&b']') {
                return s.get(1..);
            }
            loop {
                s = skip_ws(json_value(s, keys, depth + 1)?);
                match s.first()? {
                    b',' => s = s.get(1..)?,
                    b']' => return s.get(1..),
                    _ => return None,
                }
            }
        }
        b'"' => json_string(s).map(|(_, r)| r),
        _ => {
            let digits = s
                .iter()
                .enumerate()
                .take_while(|&(i, c)| c.is_ascii_digit() || (i == 0 && *c == b'-'))
                .count();
            (digits > 0).then(|| s.get(digits..))?
        }
    }
}

fn skip_ws(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|c| c.is_ascii_whitespace()).count();
    s.get(n..).unwrap_or_default()
}

fn json_string(s: &[u8]) -> Option<(&str, &[u8])> {
    (s.first() == Some(&b'"')).then_some(())?;
    let len = s.get(1..)?.iter().position(|&c| c == b'"')?;
    Some((
        core::str::from_utf8(s.get(1..=len)?).ok()?,
        s.get(len + 2..)?,
    ))
}

/// The top-level keys of a JSON object, `None` unless `text` is one.
fn json_keys(text: &str) -> Option<std::vec::Vec<&str>> {
    let mut keys = std::vec::Vec::new();
    let rest = json_value(text.as_bytes(), &mut keys, 0)?;
    skip_ws(rest).is_empty().then_some(keys)
}

/// `mi_stats_get_json`'s text parses, with upstream's members in order.
#[test]
fn the_json_text_parses_with_upstream_members() {
    let mut s = MiStats::new();
    s.malloc_bins[2].total = 9;
    s.chunk_bins[0].current = 1;
    let mut text = std::string::String::new();
    stats_write_json(&s, &mut text).expect("write");
    let keys = json_keys(&text).expect("JSON");
    let mut expected = std::vec!["stat_version", "mimalloc_version", "process"];
    s.visit_fields(|name, _| expected.push(name));
    expected.extend(["malloc_bins", "page_bins", "chunk_bins"]);
    assert_eq!(keys, expected);
    assert_eq!(keys.len(), 3 + 46 + 3);
    assert!(text.starts_with("{\n  \"stat_version\": 6,\n"));
    assert!(text.contains("\n  \"pages\": { \"total\": 0, \"peak\": 0, \"current\": 0 },\n"));
    assert!(text.contains("\n  \"reset\": 0,\n"));
    let bin2 = std::format!(
        "\n    {{ \"total\": 9, \"peak\": 0, \"current\": 0, \"block_size\": {}, \"page_size\": {} }},\n",
        stats_get_bin_size(2),
        crate::page::SMALL_PAGE_SIZE
    );
    assert!(text.contains(&bin2));
    assert!(text.contains("\"page_size\": 0 }\n  ],\n"));
    assert!(
        text.contains("\n    { \"total\": 0, \"peak\": 0, \"current\": 1, \"bin\": \"S\" },\n")
    );
    assert!(text.ends_with("\"bin\": \" \" }\n  ]\n}\n"));
}

/// `mi_stats_as_json` into a caller's buffer: the text NUL-terminated, or
/// nothing (and a NUL-terminated prefix) when it does not fit; nothing
/// without the version 6 header.
#[test]
fn json_into_a_buffer_fits_or_fails() {
    let s = MiStats::new();
    let mut big = std::vec![0xAAu8; 64 * 1024];
    let p = stats_as_json(&s, Some(&mut big)).expect("fits");
    assert_eq!(p.as_ptr(), big.as_mut_ptr());
    let len = big.iter().position(|&c| c == 0).expect("NUL");
    let text = core::str::from_utf8(big.get(..len).expect("text")).expect("UTF-8");
    assert!(json_keys(text).is_some());
    assert!(big.iter().skip(len).all(|&c| c == 0));

    let mut small = [0xAAu8; 64];
    assert!(stats_as_json(&s, Some(&mut small)).is_none());
    assert_eq!(small.last(), Some(&0));
    assert!(small.starts_with(b"{\n  \"stat_version\": 6,\n"));

    let mut bad = MiStats::new();
    bad.version = 5;
    assert!(stats_as_json(&bad, Some(&mut big)).is_none());
}

/// Without a buffer the text goes to a fresh block of the core, grown
/// past its first 12 KiB.
#[test]
fn json_without_a_buffer_is_a_block() {
    for p in [
        stats_as_json(&MiStats::new(), None),
        stats_as_json(&MiStats::new(), Some(&mut [])),
        stats_get_json(None),
        subproc_stats_get_json(SubprocId::main(), None),
        heap_stats_get_json(crate::theap::heap_main(), None),
    ] {
        let p = p.expect("block");
        // SAFETY: `p` is a NUL-terminated block of the core this call
        // made; it is freed once, after the copy.
        let text = unsafe { core::ffi::CStr::from_ptr(p.as_ptr().cast()) }
            .to_str()
            .expect("UTF-8")
            .to_owned();
        // SAFETY: as above.
        unsafe { crate::alloc::free(p.as_ptr()) };
        assert!(text.len() > 12 * 1024);
        assert!(json_keys(&text).is_some());
    }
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
