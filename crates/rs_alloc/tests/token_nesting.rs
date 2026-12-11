//! An allocator entry made while the thread's owner token is held is
//! refused: the process aborts, in every build, rather than run the entry
//! with a second token. In a child process.
#![cfg(all(unix, not(miri)))]

use rs_alloc::testing::thread::ThreadHeap;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

const MARKER: &str = "RS_ALLOC_TOKEN_NESTING_CHILD";

fn child() {
    let th = ThreadHeap::current().unwrap();
    // SAFETY: the inner entry takes the token: it aborts, in every build.
    unsafe {
        th.enter_unsealed(|_, _| {
            th.enter_unsealed(|_, _| std::process::exit(0));
        });
    }
}

#[test]
fn nested_entry_aborts() {
    if std::env::var_os(MARKER).is_some() {
        child();
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, "1")
        .args(["--exact", "nested_entry_aborts", "--test-threads=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run child");
    assert_eq!(
        out.status.signal(),
        Some(libc::SIGABRT),
        "the nested entry ran: {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}
