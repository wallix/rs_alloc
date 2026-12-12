//! `destroy_on_exit`: `mi_process_done` releases the memory of every arena
//! and forgets the page map (`_mi_arenas_unsafe_destroy_all`,
//! `_mi_page_map_unsafe_destroy`), live blocks of every heap included. In a
//! child process: nothing allocated before survives.
#![cfg(all(target_os = "linux", not(miri)))]

use rs_alloc::capi::alloc::malloc;
use rs_alloc::capi::heap::{HeapHandle, any_heap_contains};
use rs_alloc::capi::options;
use rs_alloc::capi::process::{process_done, set_destroy_on_exit};
use std::process::{Command, Stdio};

const MARKER: &str = "RS_ALLOC_DESTROY_ON_EXIT_CHILD";

/// Whether the page of `p` is mapped (`mincore` fails with `ENOMEM` on an
/// address range that is not).
fn is_mapped(p: usize) -> bool {
    let page = p & !4095;
    let mut vec = 0u8;
    // SAFETY: `mincore` only inspects the address range; `vec` has room for
    // the one page asked about.
    unsafe { libc::mincore(page as *mut libc::c_void, 4096, &raw mut vec) == 0 }
}

fn child() {
    // SAFETY: after `process_done` the child does not use the allocator
    // (no block, heap or handle; no allocation either: its heaps' memory is
    // gone), and it has no other thread in the allocator then.
    unsafe { set_destroy_on_exit(1, false) };
    let live = malloc(100) as usize;
    let h = HeapHandle::new().expect("a heap");
    let in_h = h.malloc(100_000) as usize;
    // A dead thread's block, in an abandoned page of an arena.
    let leaked = std::thread::spawn(|| malloc(100) as usize).join().unwrap();
    let blocks = [live, in_h, leaked];
    for p in blocks {
        assert!(p != 0 && is_mapped(p));
        assert!(any_heap_contains(p as *const u8));
    }

    // SAFETY: as above.
    unsafe { process_done() };
    for p in blocks {
        assert!(!is_mapped(p), "{p:#x} is still mapped");
        assert!(!any_heap_contains(p as *const u8));
    }
    // `h` names a heap in released memory: it is not used again.
}

/// A safe `options::option_set` does not arm the destructive exit: the option
/// stays off.
#[test]
fn destroy_on_exit_is_not_set_safely() {
    options::option_set(options::DESTROY_ON_EXIT, 1);
    options::option_set_default(options::DESTROY_ON_EXIT, 1);
    assert_eq!(options::option_get(options::DESTROY_ON_EXIT), 0);
}

#[test]
fn process_done_releases_heaps_and_arenas_under_destroy_on_exit() {
    if std::env::var_os(MARKER).is_some() {
        child();
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, "1")
        .args([
            "--exact",
            "process_done_releases_heaps_and_arenas_under_destroy_on_exit",
            "--test-threads=1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run child");
    assert!(
        out.status.success(),
        "the child failed: {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}
