//! `destroy_on_exit`: `mi_process_done` releases the memory of the calling
//! thread's heaps and of the arenas (`_mi_heap_unsafe_destroy_all`,
//! `_mi_arena_unsafe_destroy_all`, `_mi_segment_map_unsafe_destroy`), live
//! blocks included. In a child process: nothing allocated before survives.
#![cfg(all(target_os = "linux", not(miri)))]

use rs_alloc::testing::{alloc, free, init, options};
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
    // SAFETY: the child uses no block allocated before `process_done`
    // after it, and has no other thread in the allocator then.
    unsafe { init::set_destroy_on_exit(1, false) };
    let live = alloc::malloc(100) as usize;
    let h = init::create_heap(0, true, 0);
    let plain = init::create_heap(3, false, 0);
    // SAFETY: live heaps of this thread.
    let (in_h, in_plain) = unsafe {
        (
            alloc::heap_malloc(alloc::heap_of(h), 100_000) as usize,
            alloc::heap_malloc(alloc::heap_of(plain), 5000) as usize,
        )
    };
    // A dead thread's block, in an abandoned segment of an arena.
    let leaked = std::thread::spawn(|| alloc::malloc(100) as usize)
        .join()
        .unwrap();
    let blocks = [live, in_h, in_plain, leaked];
    for p in blocks {
        assert!(p != 0 && is_mapped(p));
        assert!(alloc::is_in_heap_region(p as *const u8));
    }

    // SAFETY: as above.
    unsafe { init::process_done() };
    for p in blocks {
        assert!(!is_mapped(p), "{p:#x} is still mapped");
        assert!(!alloc::is_in_heap_region(p as *const u8));
    }
    // The backing heap is empty, not gone.
    let again = alloc::malloc(100);
    assert!(!again.is_null());
    // SAFETY: live, freed once.
    unsafe { free::free(again) };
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
