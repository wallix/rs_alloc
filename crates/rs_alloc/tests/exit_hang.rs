//! A process must EXIT even when another thread died holding an allocator lock.
//!
//! `ExitProcess` terminates every other thread wherever it stands, THEN runs
//! the FLS callbacks of the exiting thread, and `thread_done_cb` is one of
//! them. A thread killed inside a critical section still holds its lock, and
//! an exiting thread that waited on it would spin forever, at 100% of a core,
//! in a process that `TerminateProcess` cannot end because it is already
//! terminating. `thread_done_cb` therefore does nothing once the process is
//! exiting.
//!
//! The test parks a thread inside the callback of an abandoned-block visit,
//! which holds the subprocess's visit lock, and the test thread, whose heap
//! arms its exit hook, exits the process. On unix `exit` runs no thread-key
//! destructors, so `_mi_thread_done` never runs there.
//!
//! ⚠ If this breaks, the child hangs and CANNOT be killed: `TerminateProcess`
//! refuses a terminating process. The test fails at the timeout and names the
//! pid; end the child by terminating its one remaining thread (`TerminateThread`).

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MARKER: &str = "RS_ALLOC_EXIT_HANG_CHILD";
const EXIT_CODE: i32 = 41;
const VISIT_ABANDONED: usize = 29;

fn child() -> ! {
    static HELD: AtomicBool = AtomicBool::new(false);
    // Arm this thread's FLS callback: its first allocation creates its heap
    // and stores it under the TLS key.
    let p = rs_alloc::testing::alloc::malloc(64);
    assert!(!p.is_null(), "child: malloc failed");

    // A segment for the visit: a thread that ends with a live block.
    rs_alloc::testing::options::option_set(VISIT_ABANDONED, 1);
    let leaked = std::thread::spawn(|| rs_alloc::testing::alloc::malloc(100) as usize)
        .join()
        .unwrap();
    assert!(leaked != 0, "child: malloc failed");
    std::thread::spawn(|| {
        rs_alloc::testing::init::abandoned_visit_blocks(0, -1, true, &mut |_, _, _| {
            HELD.store(true, Ordering::Release);
            loop {
                std::thread::park();
            }
        })
    });
    while !HELD.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    // The visit lock is held by a thread `exit` is about to kill.
    std::process::exit(EXIT_CODE);
}

// Miri cannot spawn a child process.
#[cfg_attr(miri, ignore)]
#[test]
fn exit_with_a_lock_held_by_a_killed_thread_does_not_hang() {
    if std::env::var(MARKER).is_ok() {
        child();
    }

    let exe = std::env::current_exe().expect("current_exe");
    let mut c = Command::new(exe)
        .env(MARKER, "1")
        .args([
            "--exact",
            "exit_with_a_lock_held_by_a_killed_thread_does_not_hang",
        ])
        // Not inherited: a hung child would hold the harness's pipes open and
        // stall `cargo test` long after this test has failed.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = c.try_wait().expect("wait child") {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "child {} did not exit in 30 s: it is spinning in thread teardown on a lock \
             held by a thread ExitProcess killed (it cannot be ended with TerminateProcess)",
            c.id()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(EXIT_CODE), "child exited abnormally");
}
