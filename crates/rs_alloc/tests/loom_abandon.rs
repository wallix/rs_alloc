//! Loom models of the v3 page ownership protocol (`src/page.rs`,
//! `src/arena_abandon.rs`, `src/alloc.rs`'s `free_try_collect_mt`):
//! the owned bit of `xthread_free`, the abandoned map and a heap's page map
//! (the real `src/bitmap.rs`, compiled here over loom's atomics).
//!
//! A page's owner-only state (`used`, its lists, its heap) is one loom cell:
//! loom fails a model if two owners' accesses are not ordered, that is, if
//! the protocol ever lets two threads own the page at once. The thread-free
//! list is modelled by its length (`xthread_free = count << 1 | owned`); a
//! freed page is counted, and must be freed exactly once.
//!
//! Run: RUSTFLAGS="--cfg loom" cargo test -p rs_alloc --test loom_abandon --release

#![cfg(loom)]

mod loom_sync {
    pub use loom::sync::atomic::{AtomicUsize, Ordering, fence};
}

#[allow(dead_code)]
#[path = "../src/bitmap.rs"]
mod bitmap;

use bitmap::{BCHUNK_BITS, Bchunk, Bitmap};
use loom::cell::UnsafeCell;
use loom::sync::Arc;
use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::thread;

/// The owned bit.
const OWNED: usize = 1;
/// The page's first slice in the maps.
const SLICE: usize = 3;

/// The owner's view of a page.
#[derive(Clone, Copy, Default)]
struct State {
    /// Blocks in use.
    used: usize,
    /// Abandoned and in the abandoned map.
    mapped: bool,
    /// Freed (its memory handed back).
    freed: bool,
    /// Moved to another heap.
    moved: bool,
}

/// A page with its thread-free word, its maps and its heap.
struct Model {
    xthread_free: AtomicUsize,
    state: UnsafeCell<State>,
    abandoned_map: Bitmap<[Bchunk; 1]>,
    pages_map: Bitmap<[Bchunk; 1]>,
    /// Pages freed.
    frees: AtomicUsize,
    /// The heap's own data, read by a free of its page, freed by a delete.
    heap: UnsafeCell<usize>,
}

impl Model {
    /// A page with `used` blocks in use, owned (`owned`) or abandoned
    /// (and then mapped if `mapped`), registered in its heap's page map.
    fn new(used: usize, owned: bool, mapped: bool) -> Arc<Self> {
        let m = Self {
            xthread_free: AtomicUsize::new(if owned { OWNED } else { 0 }),
            state: UnsafeCell::new(State {
                used,
                mapped,
                ..State::default()
            }),
            abandoned_map: Bitmap::new(),
            pages_map: Bitmap::new(),
            frees: AtomicUsize::new(0),
            heap: UnsafeCell::new(1),
        };
        m.abandoned().init(BCHUNK_BITS, true);
        m.pages().init(BCHUNK_BITS, true);
        m.pages().set(SLICE);
        if mapped {
            m.abandoned().set(SLICE);
        }
        Arc::new(m)
    }

    /// The abandoned map of the page's bin.
    fn abandoned(&self) -> &Bitmap {
        &self.abandoned_map
    }

    /// The heap's page map.
    fn pages(&self) -> &Bitmap {
        &self.pages_map
    }

    /// The owner reads or writes its state (loom checks the exclusion).
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        // SAFETY: the caller owns the page; loom fails the model when two
        // owners' accesses race, which is what it checks.
        self.state.with_mut(|p| f(unsafe { &mut *p }))
    }

    /// `Page::claim_ownership`.
    fn claim(&self) -> bool {
        self.xthread_free.fetch_or(OWNED, Ordering::AcqRel) & OWNED == 0
    }

    /// `Page::push_thread_free`: true when it took the page over.
    fn push(&self) -> bool {
        let mut old = self.xthread_free.load(Ordering::Relaxed);
        loop {
            match self.xthread_free.compare_exchange_weak(
                old,
                (old & !OWNED) + 2 | OWNED,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return old & OWNED == 0,
                Err(o) => old = o,
            }
        }
    }

    /// `Page::free_collect`'s thread-free part, by the owner.
    fn collect(&self) {
        let tf = self.xthread_free.fetch_and(OWNED, Ordering::Acquire);
        let n = tf >> 1;
        self.with(|s| s.used -= n);
    }

    /// `page_free_prim` and the release, by the owner: out of the heap's
    /// page map (waiting for a heap move holding the bit), then freed.
    fn free_page(&self) {
        if !self.with(|s| s.moved) {
            // SAFETY: the heap's data, which a delete frees only once the
            // page left it.
            self.heap
                .with(|p| assert_eq!(unsafe { *p }, 1, "heap freed under a page"));
        }
        self.pages().clear_once_set(SLICE, thread::yield_now);
        self.with(|s| {
            assert!(!s.freed, "freed twice");
            s.freed = true;
        });
        self.frees.fetch_add(1, Ordering::Relaxed);
    }

    /// `page_unabandon`.
    fn unabandon(&self) {
        if self.with(|s| s.mapped) {
            self.abandoned().clear_once_set(SLICE, thread::yield_now);
            self.with(|s| s.mapped = false);
        }
    }

    /// `abandoned_page_unown`: give the page up, or free it once unused.
    fn unown(&self) {
        loop {
            while self.xthread_free.load(Ordering::Relaxed) >> 1 != 0 {
                self.collect();
                if self.with(|s| s.used) == 0 {
                    self.unabandon();
                    self.free_page();
                    return;
                }
            }
            if self
                .xthread_free
                .compare_exchange(OWNED, 0, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    /// `page_abandon` of a page with free blocks: mapped, then given up.
    fn abandon_mapped(&self) {
        self.with(|s| s.mapped = true);
        self.abandoned().set(SLICE);
        self.unown();
    }

    /// `free_try_collect_mt` after a push that took the page over:
    /// collect, free if unused, else map it again and give it up.
    fn try_collect_mt(&self) {
        self.collect();
        if self.with(|s| s.used) == 0 {
            self.unabandon();
            self.free_page();
        } else if !self.with(|s| s.mapped) {
            self.abandon_mapped();
        } else {
            self.unown();
        }
    }

    /// A free from a thread that does not own the page.
    fn free_mt(&self) {
        if self.push() {
            self.try_collect_mt();
        }
    }
}

/// The owner frees a block locally and abandons the page (its thread is
/// done) while another thread frees the page's last other block: the page
/// is freed once, by whichever saw it unused, and nobody touches it after.
#[test]
fn last_remote_free_races_abandon() {
    loom::model(|| {
        let m = Model::new(2, true, false);
        let r = {
            let m = m.clone();
            thread::spawn(move || m.free_mt())
        };
        // The owner: a local free, then `theap_abandon_owned_pages`.
        m.with(|s| s.used -= 1);
        m.collect();
        if m.with(|s| s.used) == 0 {
            m.free_page();
        } else {
            m.abandon_mapped();
        }
        r.join().unwrap();
        assert_eq!(m.frees.load(Ordering::Relaxed), 1);
    });
}

/// An allocation claims a mapped abandoned page from the map while a free
/// takes it over by pushing a block: one of them owns it at a time, and the
/// free's unabandon waits for the search to give the map bit back.
#[test]
fn reclaim_races_a_free() {
    loom::model(|| {
        let m = Model::new(2, false, true);
        let f = {
            let m = m.clone();
            thread::spawn(move || m.free_mt())
        };
        // `try_find_abandoned` then the reclaim, then the owner frees its
        // block and gives the page back (`page_abandon`).
        let claimed = m.abandoned().try_find_and_claim(0, |_, keep| {
            *keep = !m.claim();
            !*keep
        });
        if claimed.is_some() {
            m.with(|s| s.mapped = false);
            m.collect();
            if m.with(|s| s.used) == 0 {
                m.free_page();
            } else {
                m.with(|s| s.used -= 1);
                m.collect();
                if m.with(|s| s.used) == 0 {
                    m.free_page();
                } else {
                    m.abandon_mapped();
                }
            }
        }
        f.join().unwrap();
        if claimed.is_some() {
            assert_eq!(m.frees.load(Ordering::Relaxed), 1);
        }
    });
}

/// A heap delete moves an abandoned page (clear its page bit, claim, set
/// the bit back, retry while a free owns it) while a free of its last
/// block takes it over and frees it: the delete frees the heap only once
/// the page left it.
#[test]
fn heap_delete_races_the_last_free() {
    // The delete's retry and the free's wait for the page bit spin: bound
    // the preemptions so that each wait ends.
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.max_branches = 100_000;
    model.check(|| {
        let m = Model::new(1, false, false);
        let f = {
            let m = m.clone();
            thread::spawn(move || m.free_mt())
        };
        // `heap_move_pages`. A schedule may starve the free forever (the
        // delete clearing the bit each time before the free sees it set):
        // the model stops after a few rounds, its property checked on the
        // paths that ended.
        let mut rounds = 0;
        loop {
            let mut retry = false;
            m.pages().forall_set(|idx, _| {
                if !m.pages().clear(idx) {
                    return true;
                }
                let claimed = m.claim();
                m.pages().set(idx);
                if claimed {
                    // `move_page`: collect; free it if unused, else move it.
                    m.collect();
                    if m.with(|s| s.used) == 0 {
                        m.free_page();
                    } else {
                        // Its bit now stands for the target heap's.
                        m.with(|s| s.moved = true);
                        m.unown();
                    }
                } else {
                    retry = true;
                }
                true
            });
            if !retry {
                break;
            }
            rounds += 1;
            if rounds == 3 {
                f.join().unwrap();
                return;
            }
            thread::yield_now();
        }
        // `heap_free`.
        // SAFETY: the heap's data; loom checks no free still reads it.
        m.heap.with_mut(|p| unsafe { *p = 0 });
        f.join().unwrap();
    });
}

/// The last theap merges its statistics before detaching. If the deleter
/// sees an empty registry it may free the heap as soon as it drops the lock.
/// Otherwise the last theap takes the handle and does the free itself.
#[test]
fn heap_delete_races_last_detach() {
    loom::model(|| {
        let registry = Arc::new(loom::sync::Mutex::new((true, false)));
        let heap = Arc::new(AtomicUsize::new(0));
        let other = registry.clone();
        let stats = heap.clone();
        let owner = thread::spawn(move || {
            // Relaxed so only the registry lock orders the merge and free.
            assert_eq!(stats.fetch_add(1, Ordering::Relaxed), 0);
            let finish = {
                let mut state = other.lock().unwrap();
                state.0 = false;
                state.1
            };
            if finish {
                assert_eq!(stats.swap(2, Ordering::Relaxed), 1);
            }
        });
        let finish = {
            let mut state = registry.lock().unwrap();
            state.1 = true;
            !state.0
        };
        if finish {
            assert_eq!(heap.swap(2, Ordering::Relaxed), 1);
        }
        owner.join().unwrap();
        assert_eq!(heap.load(Ordering::Relaxed), 2);
    });
}
