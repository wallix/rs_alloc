//! Allocator locks across `fork()` in a multithreaded process.
//!
//! Upstream registers no `pthread_atfork` handler: a child inherits a
//! `mi_lock_t` held where another thread held it. The handlers here take what
//! would make the child's allocator wait on a thread it does not have, and
//! the child fixes up what it inherits. Nothing is taken for the heaps: they
//! are on thread-local lists, and only the calling thread survives.
//!
//! The `prepare` handler takes, and `parent` and `child` release in reverse
//! order:
//!
//! 1. Each subprocess's `abandoned_os_lock`, held while its list of abandoned
//!    segments outside the arenas changes. It is a spin lock; any thread of
//!    the child that abandons or reclaims such a segment, which an
//!    allocation can do, would spin on it forever.
//! 2. The arena purge guard, held for a purge pass. A pass that finds it
//!    taken skips, so one left set in the child would end arena purging
//!    there. A pass also holds the blocks it purges claimed as in use, and
//!    the child of a fork in the middle of one would never get them back.
//!
//! The child also:
//! - re-keys the random context of each heap of its one thread (upstream
//!   does not). Otherwise prefork workers drawing from the same inherited
//!   stream position repeat free-list keys on new pages under `secure`.
//!   Existing pages keep the keys that encode their free lists;
//! - releases the visit locks (`abandoned_os_visit_lock`, an arena's
//!   `abandoned_visit_lock`), which `prepare` cannot take: a visit holds them
//!   while its callback runs, which may allocate or fork. Their holder did
//!   not survive, and a forced collect in the child waits on them; the
//!   segment it was visiting stays cleared, never reclaimed. A fork from
//!   inside a visit callback leaves the child's visit unguarded against a
//!   nested one.
//!
//! Not covered:
//! - an atfork `prepare` handler registered before ours that allocates through
//!   a slow path: prepare handlers run newest first, so it runs with our locks
//!   held;
//! - a remote free holding the page's `DelayedFreeing` flag at the fork: the
//!   flag stays set in the child, so the next remote free to that page and
//!   the segment's retirement spin on it;
//! - the other threads' heaps: their segments stay owned in the child, never
//!   abandoned, so their memory is leaked there (as upstream);
//! - one-time initialisation another thread was part-way through.

use core::sync::atomic::{AtomicBool, Ordering};

/// Attempt registration once per process, from `init::process_init` with the
/// main heap in place: `pthread_atfork` may allocate.
pub fn register_once() {
    // The flag publishes no data. A stale relaxed load of `false` reaches
    // the swap, which selects the caller that attempts registration.
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Relaxed) || DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: all three callbacks have the required C ABI and static lifetime.
    // On ENOMEM the handlers are absent and DONE prevents another attempt.
    unsafe {
        libc::pthread_atfork(Some(prepare), Some(parent), Some(child));
    }
}

extern "C" fn prepare() {
    crate::arena::abandoned_fork_lock();
    crate::arena::fork_lock();
}

/// Release in the reverse order of [`prepare`].
fn release() {
    crate::arena::fork_unlock();
    crate::arena::abandoned_fork_unlock();
}

extern "C" fn parent() {
    release();
}

extern "C" fn child() {
    crate::init::fork_child_reset_rngs();
    crate::arena::abandoned_fork_child_reset();
    release();
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// A child forked while another thread holds an `abandoned_os_lock`
    /// takes that lock: `prepare` waited for the holder. The lock is the
    /// last subprocess's, which nothing else in this process uses.
    #[test]
    fn a_child_forked_while_an_abandoned_os_lock_is_held_takes_it() {
        static HELD: AtomicBool = AtomicBool::new(false);
        static FORKED: AtomicBool = AtomicBool::new(false);
        // The process is initialised, so the handlers are registered.
        crate::init::process_init();
        let lock = &crate::arena::subproc_from_id(crate::arena::MAX_SUBPROCS - 1).abandoned_os_lock;
        // Hold the lock until fork returns or one second elapses.
        let holder = std::thread::spawn(move || {
            lock.acquire();
            HELD.store(true, Ordering::Release);
            let t0 = Instant::now();
            while !FORKED.load(Ordering::Acquire) && t0.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(1));
            }
            lock.release();
        });
        while !HELD.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        // SAFETY: the child takes and releases a spin lock and ends
        // without running the parent's destructors.
        let pid = unsafe {
            let pid = libc::fork();
            if pid == 0 {
                lock.acquire();
                lock.release();
                libc::_exit(0);
            }
            pid
        };
        assert!(pid >= 0, "fork failed");
        FORKED.store(true, Ordering::Release);
        holder.join().unwrap();
        let t0 = Instant::now();
        let mut status = 0;
        loop {
            // SAFETY: plain syscalls on our own child.
            unsafe {
                if libc::waitpid(pid, &raw mut status, libc::WNOHANG) == pid {
                    break;
                }
                if t0.elapsed() > Duration::from_secs(10) {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, &raw mut status, 0);
                    panic!("the child hung on a lock its parent's thread held");
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    }
}
