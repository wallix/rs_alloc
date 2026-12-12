//! The allocator across a multithreaded `fork()`. Each test runs in a
//! process of its own, so that no other thread of the harness is in the
//! allocator at the fork (the v3 contract: the other threads are outside
//! it), and so that the harness can kill a child that hangs.
#![cfg(all(target_os = "linux", not(miri)))]

use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rs_alloc::tooling::mimalloc as mi;
use rs_alloc::tooling::page_map::safe_ptr_page;

const MARKER: &str = "RS_ALLOC_FORK_TEST_CHILD";

/// Run `body` in a fresh process of this binary, running only the test
/// `name`, with `env` set; require it to pass within 60 s.
fn isolated(name: &str, env: &[(&str, &str)], body: fn()) {
    if std::env::var_os(MARKER).is_some() {
        body();
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let mut c = Command::new(exe)
        .env(MARKER, "1")
        .envs(env.iter().copied())
        .args(["--exact", name, "--test-threads=1"])
        // Not inherited: a hung child would hold the harness's pipes open.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(s) = c.try_wait().expect("wait child") {
            break s;
        }
        if Instant::now() > deadline {
            let _ = c.kill(); // already dead is fine: the test fails either way
            let _ = c.wait();
            panic!("{name}: the test process hung");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "{name}: the test process failed: {status}"
    );
}

/// Wait for `pid` until `limit`; kill it and report false if it is still
/// running or did not exit 0.
fn reaped_ok_within(pid: libc::pid_t, limit: Duration) -> bool {
    let t0 = Instant::now();
    let mut st = 0;
    loop {
        // SAFETY: plain syscall on our own child.
        let r = unsafe { libc::waitpid(pid, &raw mut st, libc::WNOHANG) };
        if r == pid {
            return libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0;
        }
        if t0.elapsed() > limit {
            // SAFETY: as above.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &raw mut st, 0);
            }
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

// ---------------------------------------------------------------------------
// The theaps of the threads a child does not have
// ---------------------------------------------------------------------------

/// Blocks the dead thread leaves in the main heap and in the shared heap.
const BLOCKS: usize = 300;

/// The owning thread id of the page of `p`, and whether it is abandoned.
fn page_owner(p: usize) -> (usize, bool) {
    let page = safe_ptr_page(p as *const u8).expect("a block of the allocator");
    // SAFETY: `p` is a live block, so its page is live.
    let page = unsafe { page.as_ref() };
    (page.thread_id(), page.is_abandoned())
}

/// What the child checks; panics on a failure.
fn child(heap_raw: *mut mi::Heap, dead: &[usize], dead_heap: &[usize], mine: &[usize]) {
    // SAFETY: the parent's boxed heap, freed only below.
    let heap: &'static mi::Heap = unsafe { &*heap_raw };
    let dead_tid = page_owner(dead[0]).0;
    let my_tid = page_owner(mine[0]).0;
    // A new thread: its first allocation (thread init) collects the dead
    // theaps. It takes a size the dead thread never used, so that it
    // reclaims none of the dead pages first.
    let t = std::thread::spawn({
        let dead = dead.to_vec();
        let dead_heap = dead_heap.to_vec();
        move || {
            let first = mi::malloc(1000) as usize;
            assert_ne!(first, 0);
            let tid = page_owner(first).0;
            if tid == dead_tid {
                eprintln!("the new thread has the dead thread's id");
            }
            for &p in dead.iter().chain(&dead_heap) {
                let (owner, abandoned) = page_owner(p);
                assert!(
                    abandoned,
                    "a dead thread's page is still owned (by {owner:#x}, new thread {tid:#x})"
                );
            }
            // Free the dead thread's blocks, then reuse their size classes.
            for &p in dead.iter().chain(&dead_heap) {
                // SAFETY: live blocks of the parent's dead thread, freed once.
                unsafe { mi::free(p as *mut u8) };
            }
            let again: Vec<usize> = (0..BLOCKS)
                .map(|_| {
                    let p = mi::malloc(64);
                    assert!(!p.is_null());
                    // SAFETY: 64 bytes we own.
                    unsafe { p.write_bytes(0xa5, 64) };
                    p as usize
                })
                .chain((0..BLOCKS).map(|_| {
                    let p = heap.malloc(128);
                    assert!(!p.is_null());
                    // SAFETY: 128 bytes we own.
                    unsafe { p.write_bytes(0x5a, 128) };
                    p as usize
                }))
                .collect();
            for p in again.into_iter().chain([first]) {
                // SAFETY: allocated above, freed once.
                unsafe { mi::free(p as *mut u8) };
            }
            heap.release();
        }
    });
    t.join().expect("the child's new thread");
    // The forking thread survives: its pages stay its own.
    for &p in mine {
        assert_eq!(
            page_owner(p),
            (my_tid, false),
            "the forking thread lost a page"
        );
    }
    for &p in mine {
        // SAFETY: ours, freed once.
        unsafe { mi::free(p as *mut u8) };
    }
    // No live theap of the heap is left: the dead one was collected, so
    // the delete frees the heap at once.
    // SAFETY: the parent's boxed heap, taken back once; not used after.
    let handle = unsafe { Box::from_raw(heap_raw) };
    let heaps = mi::stats_get().heaps.current;
    handle.delete();
    assert_eq!(
        mi::stats_get().heaps.current,
        heaps - 1,
        "the dead thread's theap still holds the heap"
    );
    for i in 0..10_000usize {
        let p = mi::malloc(16 + (i % 64) * 24);
        assert!(!p.is_null());
        // SAFETY: allocated above, freed once.
        unsafe { mi::free(p) };
    }
}

/// In the child, the theaps of the threads that did not survive are dead.
/// A new thread of the child collects them on its first allocation: their
/// pages are abandoned (not owned by a thread id that the new thread may
/// have again), the forking thread keeps its own, and a heap a dead thread
/// used can be deleted.
#[test]
fn a_forked_child_abandons_the_pages_of_dead_threads() {
    isolated(
        "a_forked_child_abandons_the_pages_of_dead_threads",
        &[],
        forked_child_abandons_the_pages_of_dead_threads,
    );
}

fn forked_child_abandons_the_pages_of_dead_threads() {
    let heap_raw = Box::into_raw(Box::new(mi::Heap::new().expect("heap")));
    // SAFETY: boxed above, freed only at the end of the test.
    let heap: &'static mi::Heap = unsafe { &*heap_raw };
    let mine: Vec<usize> = (0..BLOCKS).map(|_| mi::malloc(32) as usize).collect();
    let (to_main, from_dead) = mpsc::channel();
    let (to_dead, from_main) = mpsc::channel::<()>();
    // A thread that owns pages in both heaps across the fork.
    let dead = std::thread::spawn(move || {
        let blocks: Vec<usize> = (0..BLOCKS).map(|_| mi::malloc(64) as usize).collect();
        let heap_blocks: Vec<usize> = (0..BLOCKS).map(|_| heap.malloc(128) as usize).collect();
        to_main.send((blocks.clone(), heap_blocks.clone())).unwrap();
        from_main.recv().unwrap();
        for p in blocks.into_iter().chain(heap_blocks) {
            // SAFETY: allocated above, freed once.
            unsafe { mi::free(p as *mut u8) };
        }
        heap.release();
    });
    let (blocks, heap_blocks) = from_dead.recv().unwrap();
    assert!(blocks.iter().chain(&heap_blocks).all(|&p| p != 0));
    // SAFETY: the child runs `child` and ends with `_exit`.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let ok = std::panic::catch_unwind(|| child(heap_raw, &blocks, &heap_blocks, &mine)).is_ok();
        // SAFETY: ends the child without running the parent's destructors.
        unsafe { libc::_exit(i32::from(!ok)) };
    }
    assert!(pid > 0, "fork failed");
    to_dead.send(()).unwrap();
    dead.join().unwrap();
    assert!(
        reaped_ok_within(pid, Duration::from_secs(60)),
        "the forked child failed or hung"
    );
    for p in mine {
        // SAFETY: allocated above, freed once.
        unsafe { mi::free(p as *mut u8) };
    }
    // SAFETY: boxed above, taken back once; not used after.
    let handle = unsafe { Box::from_raw(heap_raw) };
    handle.delete();
}

// ---------------------------------------------------------------------------
// The key stream of the forking thread's theaps
// ---------------------------------------------------------------------------

/// The next draw of the calling thread's default theap's random context.
#[cfg(feature = "secure")]
fn draw() -> usize {
    let theap = mi::theap_get_default().expect("a theap");
    // SAFETY: the calling thread's default theap, live while the thread
    // runs and used from it alone.
    unsafe { theap.as_ref() }.random_next()
}

/// The child's first draws from the forking thread's theap stream differ
/// from the parent's next draws: the child handler draws the page keys
/// anew (`secure`, where they encode the free lists).
#[cfg(feature = "secure")]
fn child_draws_a_different_stream() {
    // SAFETY: a block of ours, freed once; the thread has its theap.
    unsafe { mi::free(mi::malloc(64)) };
    // Fork with a seeded stream so continuing it would repeat the parent's draws.
    std::hint::black_box(draw());

    let mut fds = [0; 2];
    // SAFETY: a two-int array, as `pipe` requires.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: the child draws, writes and exits.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let words: [usize; 8] = core::array::from_fn(|_| draw());
        // SAFETY: writing our own buffer to the pipe; then exit.
        unsafe {
            libc::write(fds[1], words.as_ptr().cast(), size_of_val(&words));
            libc::_exit(0);
        }
    }
    let mine: [usize; 8] = core::array::from_fn(|_| draw());
    let mut theirs = [0usize; 8];
    // SAFETY: reading into our own buffer.
    let n = unsafe { libc::read(fds[0], theirs.as_mut_ptr().cast(), size_of_val(&theirs)) };
    assert!(reaped_ok_within(pid, Duration::from_secs(10)));
    assert_eq!(n, size_of_val(&theirs) as isize);
    assert_ne!(mine, theirs, "the child continued its parent's stream");
}

#[cfg(feature = "secure")]
#[test]
fn a_child_draws_a_different_random_stream() {
    isolated(
        "a_child_draws_a_different_random_stream",
        &[],
        child_draws_a_different_stream,
    );
}

/// A guarded-sampling seed makes sampling reproducible. The key stream
/// still is drawn anew in the child.
#[cfg(feature = "secure")]
#[test]
fn a_child_draws_a_different_random_stream_with_a_sampling_seed() {
    isolated(
        "a_child_draws_a_different_random_stream_with_a_sampling_seed",
        &[
            ("MIMALLOC_GUARDED_SAMPLE_SEED", "7"),
            ("MIMALLOC_GUARDED_MAX", "4096"),
        ],
        child_draws_a_different_stream,
    );
}
