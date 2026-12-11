//! The fast paths take no token: `malloc`'s pop reads the heap's direct
//! table and a free that empties a page writes the heap's retired range,
//! under the `&mut Heap` a token entry may hold. No code of the crate
//! makes an allocator entry under the token; a debug build checks it on
//! every fast-path entry (`options::debug_no_token`) and aborts. In a
//! child process.
#![cfg(all(unix, not(miri), debug_assertions))]

use rs_alloc::testing::alloc;

use rs_alloc::testing::free;
use rs_alloc::testing::thread::ThreadHeap;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

const MARKER: &str = "RS_ALLOC_TOKEN_FAST_PATH_CHILD";

fn child(what: &str) {
    // A page with a free block, so that both calls stay on the fast path.
    let keep = alloc::malloc(48);
    let p = alloc::malloc(48);
    let th = ThreadHeap::current().unwrap();
    // SAFETY: a debug build (the file's `cfg`), which aborts on the
    // fast-path entry; `p` is a live block, freed once.
    unsafe {
        th.enter_unsealed(|_, _| {
            if what == "free" {
                free::free(p);
            } else {
                let _ = alloc::malloc(48);
            }
        });
    }
    // Not reached: the entry aborted. Exit past the token, so that the
    // exit hook's own entry is not what aborts.
    // SAFETY: a live block, freed once.
    unsafe { free::free(keep) };
    std::process::exit(0);
}

fn aborts(test: &str, what: &str) {
    if let Some(v) = std::env::var_os(MARKER) {
        if v == what {
            child(what);
        }
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, what)
        .args(["--exact", test, "--test-threads=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run child");
    assert_eq!(
        out.status.signal(),
        Some(libc::SIGABRT),
        "the {what} ran under the token: {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_fast_free_under_the_token_aborts() {
    aborts("a_fast_free_under_the_token_aborts", "free");
}

#[test]
fn a_fast_malloc_under_the_token_aborts() {
    aborts("a_fast_malloc_under_the_token_aborts", "malloc");
}
