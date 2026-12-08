//! Allocator lock order across `fork()` in a multithreaded process.
//!
//! Only the calling thread survives in the child. If another thread held a
//! spin lock, the child's next allocation needing that lock would spin forever.
//! The `pthread_atfork` prepare handler takes the following locks before the
//! fork. The parent and child handlers release them in reverse order.
//!
//! 1. Shared light heap (`--cfg ra_shared_light_heap`). Allocation under this
//!    lock can take locks below. A light allocation uses bounded spins
//!    (`lock_briefly`), collection tries once (`try_lock`), and shared-block
//!    frees use the remote-free path. The diagnostic `used_pages` waits.
//! 2. Heap registry. `for_each_heap` holds the lock while its caller's closure
//!    runs and may allocate. Other users inspect or update registry entries.
//! 3. Abandoned-segment list, held while updating links.
//! 4. Default arena reserve flag, held across OS reservation and arena
//!    registration. Neither operation waits on the other locks in this list.
//! 5. Multi-chunk arena lock, held across the bitmap scan and memory commit.
//! 6. Range table (`--cfg ra_small_profile`), held while scanning for updates.
//!
//! The child resets each registered heap's CSPRNG so its next draw reseeds
//! it. Otherwise prefork workers drawing from the same inherited stream
//! position can repeat free-list keys on new pages under `secure`. Existing
//! pages keep the keys that encode their free lists.
//!
//! Not covered:
//! - a fork from inside a `for_each_heap` closure: the forking thread already
//!   holds the registry lock, so its own `prepare` waits on itself;
//! - an atfork `prepare` handler registered before ours that allocates through
//!   a slow path: prepare handlers run newest first, so it runs with our locks
//!   held;
//! - a remote free holding the page's FREEING flag at the fork: the flag
//!   stays set in the child, so the next remote free to that page and the
//!   segment's retirement spin on it;
//! - the other threads' heaps: they stay registered in the child and their
//!   segments owned, never abandoned, so their memory is leaked there;
//! - segments a concurrent `abandoned_visit_blocks` had detached: the visit
//!   never ends in the child, so they never return to the abandoned list;
//! - one-time initialisation another thread was part-way through;
//! - `shared_light::used_pages` (diagnostic only) called inside a
//!   `for_each_heap` closure: it waits on the shared lock with the registry
//!   held, against a `prepare` holding the shared lock and waiting on the
//!   registry;
//! - glibc's own fork locks (`_IO_list_lock`), taken after our `prepare`: a
//!   thread freeing under one (exit-time `_IO_unbuffer_all`) that retires a
//!   segment while `prepare` holds the range table (`ra_small_profile`) can
//!   deadlock. A deliberate trade-off; jemalloc has the same exposure.

use core::sync::atomic::{AtomicBool, Ordering};

/// Attempt registration once per process, with a heap available and allocator
/// locks released. `pthread_atfork` may allocate. Older glibc implementations
/// also hold the registration lock while `prepare` waits for allocator locks.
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
    #[cfg(ra_shared_light_heap)]
    crate::shared_light::fork_lock();
    crate::init::heaps_lock();
    crate::init::abandoned_lock();
    crate::arena::fork_lock();
    crate::segment_map::fork_lock();
}

/// Release in the reverse order of [`prepare`].
fn release() {
    crate::segment_map::fork_unlock();
    crate::arena::fork_unlock();
    crate::init::abandoned_unlock();
    crate::init::heaps_unlock();
    #[cfg(ra_shared_light_heap)]
    crate::shared_light::fork_unlock();
}

extern "C" fn parent() {
    release();
}

extern "C" fn child() {
    // The heap walk requires the registry lock.
    crate::init::fork_child_reset_rngs();
    release();
}
