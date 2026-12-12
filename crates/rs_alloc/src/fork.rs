//! Fork support of the v3 core (upstream `src/heap/subproc.c`, "Fork
//! support").
//!
//! In a forked child only the forking thread exists: the theaps of every
//! other thread are dead. Their pages still name their thread ids, and a
//! thread id is the address of a TLS slot, which a new thread of the child
//! can get again (its stack reuses a dead thread's): it would then take a
//! dead theap's pages for its own. The process counts forks (the epoch) and
//! each theap records the epoch it was made in; the child handler moves the
//! forking thread's theaps to the new epoch and marks a collect pending.
//! The collect ([`fork_child_try_collect`], at thread init and every 1000
//! generic allocations, off the fast paths) unlinks the theaps of other
//! epochs from every heap and abandons their pages; a lock that is busy
//! makes it retry later. The dead theaps' memory is not freed.
//!
//! As upstream, a child that keeps allocating should fork only while the
//! other threads are outside the allocator: a dead thread that held a heap
//! lock leaves that heap uncollected (its pages leaked), and one caught in
//! the middle of an operation leaves its pages inconsistent. A thread of
//! the child that reuses a dead thread's id and frees a block of that
//! thread's pages before its own first allocation (which collects) frees it
//! as the owner, into the dead theap.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// `_mi_process.fork.epoch`: forks this process descends from.
static FORK_EPOCH: AtomicUsize = AtomicUsize::new(0);

/// `_mi_process.fork.pending`: the dead theaps of a fork are not all
/// collected yet.
static FORK_PENDING: AtomicBool = AtomicBool::new(false);

/// `_mi_fork_epoch`.
#[inline]
pub fn fork_epoch() -> usize {
    // Relaxed: written only by the child handler while the child has one
    // thread; a thread made later is ordered after it by its creation.
    FORK_EPOCH.load(Ordering::Relaxed)
}

/// `_mi_fork_child_try_collect`: in a forked child, abandon the pages of
/// the dead theaps of every heap. Retried later if a lock is busy.
pub fn fork_child_try_collect() {
    // Relaxed: a hint; the swap decides.
    if FORK_PENDING.load(Ordering::Relaxed) {
        fork_child_collect();
    }
}

/// The rest of [`fork_child_try_collect`], out of line.
#[cold]
#[inline(never)]
fn fork_child_collect() {
    // AcqRel: one thread collects; pairs with the `Release` stores of the
    // child handler and of a retry.
    if !FORK_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let done = super::subproc::subprocs_try_for_each(|subproc| {
        super::theap::heaps_try_for_each(subproc, super::theap::Heap::fork_abandon_dead)
    });
    if !done {
        FORK_PENDING.store(true, Ordering::Release);
    }
}

/// `_mi_fork_child`: run in the child right after a fork.
#[cfg(all(unix, not(miri)))]
extern "C" fn fork_child() {
    let epoch = FORK_EPOCH.load(Ordering::Relaxed).wrapping_add(1);
    FORK_EPOCH.store(epoch, Ordering::Relaxed);
    super::theap::thread_fork_child(epoch);
    FORK_PENDING.store(true, Ordering::Release);
}

/// `_mi_fork_init`: register the fork child handler, once per process.
/// Called with the calling thread's theap in place: registering may
/// allocate.
pub fn fork_init() {
    #[cfg(all(unix, not(miri)))]
    {
        // The flag publishes no data. A stale relaxed load of `false`
        // reaches the swap, which selects the caller that registers.
        static DONE: AtomicBool = AtomicBool::new(false);
        if DONE.load(Ordering::Relaxed) || DONE.swap(true, Ordering::AcqRel) {
            return;
        }
        // SAFETY: `fork_child` has the C ABI and a static lifetime, and
        // runs in the child only. On failure (ENOMEM) the child handler is
        // absent: a child then never collects dead theaps, as upstream,
        // which warns.
        let rc = unsafe { libc::pthread_atfork(None, None, Some(fork_child)) };
        if rc != 0 {
            crate::options::warning_message("unable to register the pthread fork handler\n");
        }
    }
}
