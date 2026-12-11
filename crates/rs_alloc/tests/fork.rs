//! Exercise allocator locks and heap random streams across a multithreaded
//! fork. Each test runs in a separate process so the harness can kill a test
//! that deadlocks.
#![cfg(all(target_os = "linux", not(miri)))]

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rs_alloc::testing::{alloc, free, heap, init, options};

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
            panic!("{name}: the test process hung (a deadlock in the atfork handlers?)");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "{name}: the test process failed: {status}"
    );
}

/// Wait for `pid` until `limit`; kill it and report false if it is still running.
fn reaped_within(pid: libc::pid_t, limit: Duration) -> bool {
    let t0 = Instant::now();
    let mut st = 0;
    loop {
        // SAFETY: plain syscall on our own child.
        let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
        if r == pid {
            return libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0;
        }
        if t0.elapsed() > limit {
            // SAFETY: as above.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut st, 0);
            }
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The child creates and deletes a heap, collects (abandoned segments) and
/// takes a huge block (a segment outside the arenas), then exits 0.
fn child_uses_every_lock() -> ! {
    let hb = init::create_heap(0, false, 0);
    // SAFETY: a heap this thread just created.
    unsafe { init::heap_delete(hb) };
    heap::collect(true);
    let p = alloc::malloc(70 << 20);
    // SAFETY: ours, freed once.
    unsafe { free::free(p) };
    // SAFETY: ends the child without running the parent's destructors.
    unsafe { libc::_exit(0) };
}

/// Fork while threads create and delete heaps, collect, and allocate huge blocks.
#[test]
fn a_child_forked_mid_allocation_never_hangs() {
    isolated("a_child_forked_mid_allocation_never_hangs", &[], || {
        static STOP: AtomicBool = AtomicBool::new(false);
        // Many threads with a heap, which the child does not have.
        let parked: Vec<_> = (0..200)
            .map(|_| {
                std::thread::spawn(|| {
                    let p = alloc::malloc(64);
                    while !STOP.load(Ordering::Relaxed) {
                        std::thread::park_timeout(Duration::from_millis(50));
                    }
                    // SAFETY: ours, freed once.
                    unsafe { free::free(p) };
                })
            })
            .collect();
        // Half the workers collect segments left by exiting threads. The
        // others create and delete heaps and take huge blocks.
        let churn: Vec<_> = (0..4)
            .map(|i| {
                std::thread::spawn(move || {
                    while !STOP.load(Ordering::Relaxed) {
                        if i % 2 == 0 {
                            let t = std::thread::spawn(|| {
                                let live = alloc::malloc(100);
                                std::hint::black_box(live);
                            });
                            let _ = t.join();
                            heap::collect(true);
                        } else {
                            let hb = init::create_heap(0, false, 0);
                            // SAFETY: a heap this thread just created.
                            unsafe { init::heap_delete(hb) };
                            let p = alloc::malloc(70 << 20);
                            // SAFETY: ours, freed once.
                            unsafe { free::free(p) };
                        }
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(100));

        let mut hung = 0;
        for _ in 0..300 {
            // SAFETY: the child calls only the allocator and `_exit`.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                child_uses_every_lock();
            }
            if !reaped_within(pid, Duration::from_secs(10)) {
                hung += 1;
            }
        }

        STOP.store(true, Ordering::Relaxed);
        for t in churn.into_iter().chain(parked) {
            t.thread().unpark();
            t.join().unwrap();
        }
        assert_eq!(hung, 0, "forked children that hung or failed");
    });
}

/// A visit holds `abandoned_os_visit_lock` while its callback runs. Forked
/// then, the child's forced collect waits on that lock, whose holder is
/// gone.
#[test]
fn a_child_forked_during_an_abandoned_visit_collects() {
    isolated(
        "a_child_forked_during_an_abandoned_visit_collects",
        &[],
        || {
            const DISALLOW_ARENA_ALLOC: usize = 27;
            const MAX_SEGMENT_RECLAIM: usize = 21;
            const VISIT_ABANDONED: usize = 29;
            static IN_VISIT: AtomicBool = AtomicBool::new(false);
            static FORKED: AtomicBool = AtomicBool::new(false);
            // Segments outside the arenas, so the abandoned one is on the
            // subprocess's list, which the visit walks under the lock.
            options::option_set(DISALLOW_ARENA_ALLOC, 1);
            options::option_set(VISIT_ABANDONED, 1);
            // The second thread does not reclaim the first one's segment.
            options::option_set(MAX_SEGMENT_RECLAIM, 0);
            // SAFETY: a block of ours, freed once.
            unsafe { free::free(alloc::malloc(64)) };
            // Two abandoned segments: one the visit holds, one the child's
            // collect looks for.
            let leaked: Vec<usize> = (0..2)
                .map(|_| {
                    std::thread::spawn(|| alloc::malloc(100) as usize)
                        .join()
                        .unwrap()
                })
                .collect();
            let visitor = std::thread::spawn(|| {
                init::abandoned_visit_blocks(0, -1, false, &mut |_, _, _| {
                    IN_VISIT.store(true, Ordering::Release);
                    let t0 = Instant::now();
                    while !FORKED.load(Ordering::Acquire) && t0.elapsed() < Duration::from_secs(5) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    true
                })
            });
            while !IN_VISIT.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            // SAFETY: the child calls only the allocator and `_exit`.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                heap::collect(true);
                // SAFETY: ends the child without running the parent's destructors.
                unsafe { libc::_exit(0) };
            }
            FORKED.store(true, Ordering::Release);
            assert!(visitor.join().unwrap());
            assert!(
                reaped_within(pid, Duration::from_secs(10)),
                "the child hung on the visit lock"
            );
            for p in leaked {
                // SAFETY: a dead thread's block, freed once.
                unsafe { free::free(p as *mut u8) };
            }
        },
    );
}

/// The child's first draws from the forking thread's heap stream differ from
/// the parent's next draws.
fn child_draws_a_different_stream() {
    let hb = init::heap_get_default();
    assert!(!hb.is_null());
    // SAFETY: this thread's own heap, used only from this thread.
    let rng = unsafe { (*(*hb).heap_ptr()).rng_mut() };
    // Fork with a seeded stream so continuing it would repeat the parent's draws.
    std::hint::black_box(rng.next_usize());

    let mut fds = [0; 2];
    // SAFETY: a two-int array, as `pipe` requires.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: the child draws, writes and exits.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let hb = init::heap_get_default();
        // SAFETY: the forking thread's heap, which the child inherited.
        let words: [usize; 8] =
            core::array::from_fn(|_| unsafe { (*(*hb).heap_ptr()).rng_mut().next_usize() });
        // SAFETY: writing our own buffer to the pipe; then exit.
        unsafe {
            libc::write(fds[1], words.as_ptr().cast(), size_of_val(&words));
            libc::_exit(0);
        }
    }
    let mine: [usize; 8] = core::array::from_fn(|_| rng.next_usize());
    let mut theirs = [0usize; 8];
    // SAFETY: reading into our own buffer.
    let n = unsafe { libc::read(fds[0], theirs.as_mut_ptr().cast(), size_of_val(&theirs)) };
    assert!(reaped_within(pid, Duration::from_secs(10)));
    assert_eq!(n, size_of_val(&theirs) as isize);
    assert_ne!(mine, theirs, "the child continued its parent's stream");
}

#[test]
fn a_child_draws_a_different_random_stream() {
    isolated(
        "a_child_draws_a_different_random_stream",
        &[],
        child_draws_a_different_stream,
    );
}

/// A guarded-sampling seed makes sampling reproducible. The independent heap
/// stream still reseeds in the child.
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
