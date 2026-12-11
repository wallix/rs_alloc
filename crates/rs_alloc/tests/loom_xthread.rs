//! Loom model of the cross-thread free protocol of `page.rs` and `heap.rs`:
//! upstream's `mi_thread_free_t` word, `mi_free_block_delayed_mt`,
//! `_mi_page_try_use_delayed_free`, `_mi_page_thread_free_collect`,
//! `_mi_heap_delayed_free_partial`, the abandonment of a page, its reclaim
//! by a heap of the thread that still owns its segment, and the hand-over
//! of a page to another heap of the thread (`mi_heap_absorb`). It models
//! the PROTOCOL (one page word, a heap pointer and two heap delayed lists),
//! not the allocator. A separate
//! model covers the abandoned bit of an arena segment against reclaim and a
//! visit.
//!
//! The page's `xthread_free` word packs a block-list head with a 2-bit flag:
//! - `USE_DELAYED` (0): the next free from another thread goes to the owning
//!   heap's delayed list.
//! - `DELAYED_FREEING` (1): transient, a thread is dereferencing the heap
//!   pointer. The owner waits it out before the heap goes away or the page
//!   changes heap, and does not free a delayed block of the page meanwhile.
//! - `NO_DELAYED` (2): a block of the page is on the delayed list; frees go
//!   on the page's own list until the owner has freed that block.
//! - `NEVER_DELAYED` (3): abandoned, no owning heap; frees go on the page's
//!   own list.
//!
//! Run: RUSTFLAGS="--cfg loom" cargo test -p rs_alloc --test loom_xthread --release
//!
//! Blocks are modeled as small integers; "losing" one means the protocol lost
//! memory, pushing after heap death means use-after-free — both assert.

#![cfg(loom)]

use loom::cell::UnsafeCell;
use loom::sync::Arc;
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::thread;

const MASK: usize = 3;
const USE_DELAYED: usize = 0;
const DELAYED_FREEING: usize = 1;
const NO_DELAYED: usize = 2;
const NEVER_DELAYED: usize = 3;

/// The `xheap` of a page with no heap (null).
const NO_HEAP: usize = 2;

/// Blocks are ids shifted past the flag bits; 0 = empty list. A real block's
/// `next` is intrusive; the model keeps a tiny id→next table instead.
struct Model {
    /// Page word: (head_id << 8) | flag — id-encoding stands in for pointers.
    xthread: AtomicUsize,
    /// Which heap owns the page: an index into `delayed` and `alive`;
    /// `NO_HEAP` once the page is abandoned (`xheap` null).
    xheap: AtomicUsize,
    /// The heaps' delayed list heads (id-encoded, no flags).
    delayed: [AtomicUsize; 3],
    /// Heap storage validity — false once its owner "frees" it, and always
    /// for `NO_HEAP`, so that a push through a null `xheap` asserts too.
    alive: [AtomicBool; 3],
    /// next[] table standing in for intrusive block links (ids 1..=N).
    next: [AtomicUsize; 8],
    /// Blocks the owner has freed (bit = block id).
    freed: AtomicUsize,
}

impl Model {
    fn new(initial_flag: usize) -> Model {
        Model::with_heap(initial_flag, 0)
    }

    /// A page in state `initial_flag` whose `xheap` is `heap`.
    fn with_heap(initial_flag: usize, heap: usize) -> Model {
        Model {
            xthread: AtomicUsize::new(initial_flag),
            xheap: AtomicUsize::new(heap),
            delayed: Default::default(),
            alive: [
                AtomicBool::new(true),
                AtomicBool::new(true),
                AtomicBool::new(false),
            ],
            next: Default::default(),
            freed: AtomicUsize::new(0),
        }
    }

    fn flag(&self) -> usize {
        self.xthread.load(Ordering::Relaxed) & MASK
    }

    /// The owner frees block `id` (`mi_free_block_local`).
    fn free_local(&self, id: usize) {
        let was = self.freed.fetch_or(1 << id, Ordering::Relaxed);
        assert_eq!(was & (1 << id), 0, "block {id} freed twice");
    }

    fn push_delayed(&self, h: usize, id: usize) {
        loop {
            let d = self.delayed[h].load(Ordering::Relaxed);
            self.next[id].store(d, Ordering::Relaxed);
            if self.delayed[h]
                .compare_exchange(d, id << 8, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    /// `raw::remote::RemoteFree::publish`.
    fn free_block_delayed_mt(&self, id: usize) {
        let use_delayed = loop {
            let x = self.xthread.load(Ordering::Relaxed);
            let use_delayed = x & MASK == USE_DELAYED;
            let y = if use_delayed {
                (x & !MASK) | DELAYED_FREEING
            } else {
                self.next[id].store(x & !MASK, Ordering::Relaxed);
                (id << 8) | (x & MASK)
            };
            if self
                .xthread
                .compare_exchange(x, y, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                break use_delayed;
            }
        };
        if !use_delayed {
            return;
        }
        let h = self.xheap.load(Ordering::Acquire);
        // THE invariant: while `DELAYED_FREEING` is held the heap read from
        // the page is alive.
        assert!(
            self.alive[h].load(Ordering::Acquire),
            "UAF: delayed push into a dead heap"
        );
        self.push_delayed(h, id);
        assert!(
            self.alive[h].load(Ordering::Acquire),
            "UAF: delayed push into a dead heap"
        );
        loop {
            let x = self.xthread.load(Ordering::Relaxed);
            assert_eq!(x & MASK, DELAYED_FREEING);
            if self
                .xthread
                .compare_exchange(
                    x,
                    (x & !MASK) | NO_DELAYED,
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return;
            }
        }
    }

    /// `raw::remote::ThreadFreeWord::try_use_delayed_free`, giving up after
    /// one try that found `DELAYED_FREEING` (four in the allocator; the
    /// count is not part of the protocol).
    fn try_use_delayed_free(&self, delay: usize, override_never: bool) -> bool {
        loop {
            let x = self.xthread.load(Ordering::Acquire);
            let old = x & MASK;
            if old == DELAYED_FREEING {
                return false;
            }
            if delay == old || (!override_never && old == NEVER_DELAYED) {
                return true;
            }
            if self
                .xthread
                .compare_exchange(x, (x & !MASK) | delay, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                return true;
            }
        }
    }

    /// `raw::remote::ThreadFreeWord::use_delayed_free`.
    fn use_delayed_free(&self, delay: usize, override_never: bool) {
        while !self.try_use_delayed_free(delay, override_never) {
            loom::thread::yield_now();
        }
    }

    /// `_mi_page_thread_free_collect`: take the page list, flag kept, and free
    /// its blocks. Returns how many.
    fn thread_free_collect(&self) -> usize {
        let head = loop {
            let x = self.xthread.load(Ordering::Relaxed);
            if self
                .xthread
                .compare_exchange(x, x & MASK, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                break x >> 8;
            }
        };
        let mut n = 0;
        let mut id = head;
        while id != 0 {
            self.free_local(id);
            n += 1;
            id = self.next[id].load(Ordering::Relaxed) >> 8;
        }
        n
    }

    /// `Heap::delayed_free_partial` on heap `h`'s list: free its
    /// blocks (`free_delayed_block`), putting back the ones whose page is
    /// still in `DELAYED_FREEING`. Returns (blocks freed, all freed).
    fn delayed_free_partial(&self, h: usize) -> (usize, bool) {
        let mut d = self.delayed[h].load(Ordering::Relaxed);
        while d != 0 {
            match self.delayed[h].compare_exchange(d, 0, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => break,
                Err(cur) => d = cur,
            }
        }
        let (mut n, mut all) = (0, true);
        let mut id = d >> 8;
        while id != 0 {
            let next = self.next[id].load(Ordering::Relaxed) >> 8;
            if self.try_use_delayed_free(USE_DELAYED, false) {
                n += self.thread_free_collect();
                self.free_local(id);
                n += 1;
            } else {
                all = false;
                self.push_delayed(h, id);
            }
            id = next;
        }
        (n, all)
    }

    /// `Heap::delayed_free_all` on heap `h`'s list.
    fn delayed_free_all(&self, h: usize) -> usize {
        let mut n = 0;
        loop {
            let (freed, all) = self.delayed_free_partial(h);
            n += freed;
            if all {
                return n;
            }
            loom::thread::yield_now();
        }
    }

    /// `raw::page::PageRef::rehome`: the heap link is stored, a
    /// read-modify-write of the page word that changes nothing publishes it
    /// to the next remote free, then the delayed mode is set, waiting out a
    /// `DELAYED_FREEING` in progress: one operation.
    fn rehome(&self, h: usize, delay: usize, override_never: bool) {
        self.xheap.store(h, Ordering::Release);
        self.xthread.fetch_or(0, Ordering::AcqRel);
        self.use_delayed_free(delay, override_never);
    }

    /// `Heap::collect_ex(Collect::Abandon)` (thread exit, or the delete of
    /// a heap the backing heap cannot absorb): the page goes
    /// `NEVER_DELAYED` (waiting out `DELAYED_FREEING`), THEN the delayed
    /// list is freed, THEN the page is collected and abandoned (no heap),
    /// THEN the heap dies. Returns the blocks freed.
    fn abandon(&self) -> usize {
        self.use_delayed_free(NEVER_DELAYED, false);
        let n = self.delayed_free_all(0) + self.thread_free_collect();
        assert_eq!(
            self.delayed[0].load(Ordering::Acquire),
            0,
            "a block is left on the dying heap's list"
        );
        // `segment::segment_page_abandon`.
        self.rehome(NO_HEAP, NEVER_DELAYED, false);
        self.alive[0].store(false, Ordering::Release);
        n
    }

    /// `Heap::absorb` then `init::heap_free`: heap 1 takes the page over
    /// from heap 0, frees what is left on heap 0's list, and heap 0 dies.
    /// Returns the blocks freed.
    fn absorb(&self) -> usize {
        // Reduce the delayed frees first.
        let mut n = self.delayed_free_partial(0).0;
        // `_mi_page_queue_append`'s loop.
        self.rehome(1, USE_DELAYED, false);
        // The blocks pushed to heap 0's list before the page moved.
        n += self.delayed_free_all(0);
        self.alive[0].store(false, Ordering::Release);
        n
    }

    /// `Heap::reclaim_abandoned_page` (`Heap::page_reclaim`): heap 1 of the
    /// thread that still owns the segment takes in an abandoned page:
    /// names it, overrides `NEVER_DELAYED`, and collects it. Returns the
    /// blocks freed.
    fn reclaim_abandoned_page(&self) -> usize {
        self.rehome(1, USE_DELAYED, true);
        self.thread_free_collect()
    }

    /// Blocks on the page's own list.
    fn on_page(&self) -> usize {
        let mut n = 0;
        let mut id = self.xthread.load(Ordering::Relaxed) >> 8;
        while id != 0 {
            n += 1;
            id = self.next[id].load(Ordering::Relaxed) >> 8;
        }
        n
    }

    /// At rest: `NO_DELAYED` only with a block on the owning heap's delayed
    /// list, so the owner will come back to the page.
    fn assert_no_stranded_blocks(&self) {
        if self.flag() == NO_DELAYED {
            let h = self.xheap.load(Ordering::Relaxed);
            assert_ne!(
                self.delayed[h].load(Ordering::Relaxed),
                0,
                "NO_DELAYED with nothing on the heap's delayed list"
            );
        }
    }
}

/// ONE thread races a delayed free against the abandoner — the minimal model
/// of the use-after-free `DELAYED_FREEING` exists to prevent. The block is
/// freed at the abandonment or is left on the abandoned page's own list.
#[test]
fn delayed_free_vs_abandon() {
    loom::model(|| {
        let m = Arc::new(Model::new(USE_DELAYED));
        let m1 = m.clone();
        let t1 = thread::spawn(move || m1.free_block_delayed_mt(1));
        let ma = m.clone();
        let ta = thread::spawn(move || ma.abandon());
        t1.join().unwrap();
        let freed = ta.join().unwrap();
        assert_eq!(freed + m.on_page(), 1, "protocol lost the block");
        assert_eq!(m.delayed[0].load(Ordering::Relaxed), 0);
        assert_eq!(m.flag(), NEVER_DELAYED);
    });
}

/// Extended soak (set LOOM_EXTENDED=1): two threads vs the abandoner under a
/// preemption bound — the wide-space variant. No CI workflow runs it; it is
/// run by hand.
#[test]
fn delayed_free_vs_abandon_two_remotes_extended() {
    if std::env::var_os("LOOM_EXTENDED").is_none() {
        eprintln!("skipped (set LOOM_EXTENDED=1): 2-remote abandon soak");
        return;
    }
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(2);
    b.max_branches = 100_000;
    b.check(|| {
        let m = Arc::new(Model::new(USE_DELAYED));
        let m1 = m.clone();
        let m2 = m.clone();
        let t1 = thread::spawn(move || m1.free_block_delayed_mt(1));
        let t2 = thread::spawn(move || m2.free_block_delayed_mt(2));
        let ma = m.clone();
        let ta = thread::spawn(move || ma.abandon());
        t1.join().unwrap();
        t2.join().unwrap();
        let freed = ta.join().unwrap();
        assert_eq!(freed + m.on_page(), 2, "protocol lost a block");
        assert_eq!(m.delayed[0].load(Ordering::Relaxed), 0);
    });
}

/// A page receives TWO frees from another thread while the owner frees its
/// delayed list: the first goes to the delayed list, the second to the page
/// list or, once the owner has freed the first, to the delayed list again.
/// Every block is freed exactly once, and none is left where the owner
/// would not find it.
#[test]
fn two_frees_vs_owner() {
    loom::model(|| {
        let m = Arc::new(Model::new(USE_DELAYED));
        let m1 = m.clone();
        let t1 = thread::spawn(move || {
            m1.free_block_delayed_mt(1);
            m1.free_block_delayed_mt(2);
        });
        let mo = m.clone();
        let to = thread::spawn(move || mo.delayed_free_partial(0).0);
        t1.join().unwrap();
        let during = to.join().unwrap();
        m.assert_no_stranded_blocks();
        let after = m.delayed_free_all(0);
        assert_eq!(during + after, 2, "a block was lost or freed twice");
        assert_eq!(m.on_page(), 0);
        assert_eq!(m.flag(), USE_DELAYED);
    });
}

/// Frees onto the page's own list race the owner's collect; nothing may be
/// lost.
#[test]
fn page_list_push_vs_collect() {
    loom::model(|| {
        let m = Arc::new(Model::new(NO_DELAYED));
        let m1 = m.clone();
        let m2 = m.clone();
        let t1 = thread::spawn(move || m1.free_block_delayed_mt(1));
        let t2 = thread::spawn(move || m2.free_block_delayed_mt(2));
        let mo = m.clone();
        let to = thread::spawn(move || mo.thread_free_collect());
        let c1 = to.join().unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        let c2 = m.thread_free_collect();
        assert_eq!(c1 + c2, 2, "collect lost a block");
        assert_eq!(m.flag(), NO_DELAYED);
    });
}

/// A free racing with the hand-over of its page to another heap of the
/// thread (`mi_heap_absorb`) finishes any push to the old heap before that
/// heap is released, and the block is freed exactly once.
#[test]
fn delayed_free_vs_heap_delete_rehome() {
    loom::model(|| {
        let m = Arc::new(Model::new(USE_DELAYED));
        let m1 = m.clone();
        let t1 = thread::spawn(move || m1.free_block_delayed_mt(1));
        let md = m.clone();
        let td = thread::spawn(move || md.absorb());
        t1.join().unwrap();
        let taken = td.join().unwrap();
        assert_eq!(
            m.delayed[0].load(Ordering::Relaxed),
            0,
            "a free reached the deleted heap's list"
        );
        m.assert_no_stranded_blocks();
        let after = m.delayed_free_all(1);
        assert_eq!(taken + after, 1, "re-homing lost the block");
        assert_eq!(m.on_page(), 0);
    });
}

/// Two frees from another thread race the absorb: the second can find the
/// page `NO_DELAYED` and go on its own list, where the new heap's owner
/// collects it. Nothing reaches the old heap after it is released, and
/// every block is freed exactly once.
#[test]
fn two_frees_vs_absorb() {
    loom::model(|| {
        let m = Arc::new(Model::new(USE_DELAYED));
        let m1 = m.clone();
        let t1 = thread::spawn(move || {
            m1.free_block_delayed_mt(1);
            m1.free_block_delayed_mt(2);
        });
        let md = m.clone();
        let td = thread::spawn(move || md.absorb());
        t1.join().unwrap();
        let taken = td.join().unwrap();
        assert_eq!(
            m.delayed[0].load(Ordering::Relaxed),
            0,
            "a free reached the deleted heap's list"
        );
        m.assert_no_stranded_blocks();
        let after = m.delayed_free_all(1) + m.thread_free_collect();
        assert_eq!(
            taken + after,
            2,
            "re-homing lost a block or freed one twice"
        );
    });
}

/// A page abandoned with its heap (`_mi_page_abandon`: `NEVER_DELAYED`, no
/// heap) in a segment its thread still owns receives two frees from
/// another thread while a local free gives it to a heap of the thread
/// (`reclaim_abandoned_page`). No free reads the null heap, and every
/// block is freed exactly once: at the reclaim's collect, from the new
/// heap's delayed list, or from the page's own list.
#[test]
fn remote_frees_vs_reclaim_abandoned_page() {
    loom::model(|| {
        let m = Arc::new(Model::with_heap(NEVER_DELAYED, NO_HEAP));
        let m1 = m.clone();
        let t1 = thread::spawn(move || {
            m1.free_block_delayed_mt(1);
            m1.free_block_delayed_mt(2);
        });
        let mr = m.clone();
        let tr = thread::spawn(move || mr.reclaim_abandoned_page());
        t1.join().unwrap();
        let taken = tr.join().unwrap();
        m.assert_no_stranded_blocks();
        let after = m.delayed_free_all(1) + m.thread_free_collect();
        assert_eq!(
            taken + after,
            2,
            "the reclaim lost a block or freed one twice"
        );
        assert_eq!(
            m.flag(),
            USE_DELAYED,
            "the reclaimed page takes delayed frees"
        );
    });
}

/// `has_aligned` against `_mi_page_retire`, which clears it on an empty
/// page (`page_retire`) while other threads may free into the page. A free
/// from another thread reads the flag (to find the start of an interior
/// pointer) before it publishes its block, and the owner counts the block
/// as used until it takes it from the page's list or its heap's delayed
/// list: so the clear, which waits for `used == 0`, comes after every such
/// read, and no free reads it cleared. Block 1 is the other thread's
/// interior block; block 2 the owner's.
fn aligned_retire(initial_flag: usize) {
    const HAS_ALIGNED: usize = 1;
    loom::model(move || {
        let m = Arc::new(Model::new(initial_flag));
        let flags = Arc::new(AtomicUsize::new(HAS_ALIGNED));
        let (m1, f1) = (m.clone(), flags.clone());
        let t1 = thread::spawn(move || {
            assert_ne!(
                f1.load(Ordering::Relaxed) & HAS_ALIGNED,
                0,
                "a free read has_aligned cleared on a page holding its block"
            );
            m1.free_block_delayed_mt(1);
        });
        let mut used = 2;
        // The owner's own free, then two collects of both lists.
        m.free_local(2);
        used -= 1;
        let mut retired = false;
        for _ in 0..2 {
            used -= m.thread_free_collect() + m.delayed_free_partial(0).0;
            if used == 0 && !retired {
                flags.fetch_and(!HAS_ALIGNED, Ordering::Relaxed);
                retired = true;
            }
        }
        t1.join().unwrap();
        used -= m.thread_free_collect() + m.delayed_free_all(0);
        assert_eq!(used, 0, "a block was lost or freed twice");
    });
}

#[test]
fn aligned_retire_vs_page_list_free() {
    aligned_retire(NO_DELAYED);
}

#[test]
fn aligned_retire_vs_delayed_free() {
    aligned_retire(USE_DELAYED);
}

/// Models the `blocks_abandoned` bit of one arena segment
/// (`arena-abandon.c`). The owner writes the header and then marks the bit;
/// a reclaimer (a cursor or a free) owns the segment once its clear finds
/// the bit set; a visitor clears it, reads the header and marks it again.
/// Loom checks the header accesses for races.
struct AbandonedBit {
    /// The arena's `blocks_abandoned` field; bit 0 is the segment.
    field: AtomicUsize,
    /// `thread_id`: 0 while abandoned.
    thread_id: AtomicUsize,
    /// The header fields the owner writes (`subproc`, page state).
    header: UnsafeCell<usize>,
}

const SUBPROC: usize = 7;

impl AbandonedBit {
    /// Owned by thread 1, not abandoned.
    fn new() -> AbandonedBit {
        AbandonedBit {
            field: AtomicUsize::new(0),
            thread_id: AtomicUsize::new(1),
            header: UnsafeCell::new(0),
        }
    }

    /// `mi_segment_abandon` + `_mi_arena_segment_mark_abandoned`.
    fn abandon(&self) {
        // SAFETY: loom checks every access to the cell for races.
        self.header.with_mut(|p| unsafe { *p = SUBPROC });
        self.thread_id.store(0, Ordering::Release);
        let was = self.field.fetch_or(1, Ordering::AcqRel);
        assert_eq!(was & 1, 0, "segment abandoned twice");
    }

    /// `_mi_bitmap_unclaim` of the segment's bit: true when this caller
    /// cleared it and so holds the segment.
    fn clear(&self) -> bool {
        self.field.load(Ordering::Relaxed) & 1 != 0
            && self.field.fetch_and(!1, Ordering::AcqRel) & 1 != 0
    }

    /// `mi_segment_reclaim` by thread `tid`.
    fn try_reclaim(&self, tid: usize) -> bool {
        if !self.clear() {
            return false;
        }
        // SAFETY: as in `abandon`.
        let sp = self.header.with(|p| unsafe { *p });
        assert_eq!(sp, SUBPROC, "a reclaim read a stale header");
        self.thread_id.store(tid, Ordering::Release);
        // SAFETY: as in `abandon`.
        self.header.with_mut(|p| unsafe { *p = tid });
        true
    }

    /// `mi_abandoned_visit_blocks` for this segment: true when visited.
    fn visit(&self) -> bool {
        if !self.clear() {
            return false;
        }
        // SAFETY: as in `abandon`.
        let sp = self.header.with(|p| unsafe { *p });
        assert_eq!(sp, SUBPROC, "a visit read a stale header");
        self.thread_id.store(0, Ordering::Release);
        let was = self.field.fetch_or(1, Ordering::AcqRel);
        assert_eq!(was & 1, 0, "a visit marked a segment it did not hold");
        true
    }
}

/// Checks the end state: reclaimed by exactly one of the `winners`, or
/// still marked abandoned.
fn check_abandoned_end(m: &AbandonedBit, won: &[(usize, bool)]) {
    let winners: Vec<usize> = won.iter().filter(|w| w.1).map(|w| w.0).collect();
    assert!(winners.len() <= 1, "two threads reclaimed one segment");
    let marked = m.field.load(Ordering::Relaxed) & 1 != 0;
    let tid = m.thread_id.load(Ordering::Relaxed);
    match winners.first() {
        Some(&w) => {
            assert!(!marked, "a reclaimed segment is still marked");
            assert_eq!(tid, w);
        }
        None => {
            assert!(marked, "the abandoned segment was lost");
            assert_eq!(tid, 0);
        }
    }
}

/// Two reclaimers race the publish: at most one gets the segment, and it
/// reads the header the owner wrote.
#[test]
fn abandoned_bit_two_reclaims() {
    loom::model(|| {
        let m = Arc::new(AbandonedBit::new());
        let (ma, m2) = (m.clone(), m.clone());
        let ta = thread::spawn(move || ma.abandon());
        let t2 = thread::spawn(move || m2.try_reclaim(2));
        let w3 = m.try_reclaim(3);
        ta.join().unwrap();
        let w2 = t2.join().unwrap();
        check_abandoned_end(&m, &[(2, w2), (3, w3)]);
    });
}

/// A visit races a reclaim: the visit never loses the segment, and only
/// the holder reads the header.
#[test]
fn abandoned_bit_reclaim_vs_visit() {
    loom::model(|| {
        let m = Arc::new(AbandonedBit::new());
        let (ma, mv) = (m.clone(), m.clone());
        let ta = thread::spawn(move || ma.abandon());
        let tv = thread::spawn(move || mv.visit());
        let w2 = m.try_reclaim(2);
        ta.join().unwrap();
        tv.join().unwrap();
        check_abandoned_end(&m, &[(2, w2)]);
    });
}
