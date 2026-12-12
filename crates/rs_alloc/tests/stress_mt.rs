//! Many threads in one process, so that a race that would take many
//! whole-suite runs to show shows up in seconds.
//!
//! `abandon_reclaim_reuse_storm`: short-lived threads that exit with live
//! blocks (their pages abandoned), others allocating hard (reclaiming those
//! pages and reusing arena slices), cross-thread frees, huge blocks and
//! explicit collects, all at once and repeatedly.
//!
//! `test_stress_*`: upstream's `test/test-stress.c` and
//! `test/test-stress-heaps.c` against the Rust entry points: each iteration
//! runs fresh threads that allocate, retain, free, and swap blocks through
//! a shared transfer array (so blocks are freed by other threads and
//! outlive the thread that made them); the main thread frees half of the
//! transfers between iterations. The heaps variant allocates from a heap
//! made per iteration, shared by the threads, and deletes the one of four
//! iterations ago (its blocks living on in the main heap).
//!
//! `RS_V3_STRESS_ARGS="THREADS SCALE ITER"` overrides the default load
//! (8 10 10, 2 1 2 under Miri; upstream's is 32 50 50).
//!
//! Run: cargo test -p rs_alloc --test stress_mt --release -- --nocapture

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;

use rs_alloc::tooling::mimalloc as mi;

/// `TRANSFERS`.
const TRANSFERS: usize = 1000;
/// `MI_USE_HEAPS` of the heaps variant: heaps alive at once.
const USE_HEAPS: usize = 4;

#[cfg(target_pointer_width = "64")]
const COOKIE: usize = 0xbf58_476d_1ce4_e5b9;
#[cfg(not(target_pointer_width = "64"))]
const COOKIE: usize = 0x1ce4_e5b9;

/// The load: threads, scale, iterations.
fn args() -> (usize, usize, usize) {
    let v: Vec<usize> = std::env::var("RS_V3_STRESS_ARGS")
        .ok()
        .map(|s| {
            s.split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    // Interpreted, a malloc/free pair costs milliseconds.
    let (threads, scale, iter) = if cfg!(miri) { (2, 1, 2) } else { (8, 10, 10) };
    (
        v.first().copied().unwrap_or(threads),
        v.get(1).copied().unwrap_or(scale),
        v.get(2).copied().unwrap_or(iter),
    )
}

/// `pick`: splitmix-style mixing.
fn pick(r: &mut usize) -> usize {
    let mut x = *r;
    #[cfg(target_pointer_width = "64")]
    {
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        x ^= x >> 16;
        x = x.wrapping_mul(0x7feb_352d);
        x ^= x >> 15;
        x = x.wrapping_mul(0x846c_a68b);
        x ^= x >> 16;
    }
    *r = x;
    x
}

fn chance(perc: usize, r: &mut usize) -> bool {
    pick(r) % 100 <= perc
}

/// Where the threads allocate: the main heap or a shared heap.
#[derive(Clone, Copy)]
enum Src<'a> {
    Main,
    Heap(&'a mi::Heap),
}

/// `alloc_items`: a zeroed block of `items` words, each set from the cookie.
fn alloc_items(src: Src<'_>, mut items: usize, r: &mut usize, large: bool) -> *mut usize {
    if chance(1, r) {
        if chance(1, r) && large {
            items *= 10_000;
        } else if chance(10, r) && large {
            items *= 1000;
        } else {
            items *= 100;
        }
    }
    if (32..=40).contains(&items) {
        items *= 2;
    }
    items = items.max(1);
    let n = items * size_of::<usize>();
    let p = match src {
        Src::Main => mi::zalloc(n),
        Src::Heap(h) => h.zalloc(n),
    }
    .cast::<usize>();
    assert!(!p.is_null(), "out of memory");
    for i in 0..items {
        // SAFETY: a fresh zeroed block of `items` words.
        unsafe {
            assert_eq!(p.add(i).read(), 0, "not zeroed");
            p.add(i).write((items - i) ^ COOKIE);
        }
    }
    p
}

/// `free_items`: check the words and free the block (null: nothing).
fn free_items(p: *mut usize) {
    if p.is_null() {
        return;
    }
    // SAFETY: a live block of `alloc_items`, its first word its length.
    let items = unsafe { p.read() } ^ COOKIE;
    for i in 0..items {
        // SAFETY: as above, `items` words long.
        let w = unsafe { p.add(i).read() };
        assert_eq!(w ^ COOKIE, items - i, "memory corruption at {p:p} word {i}");
    }
    // SAFETY: freed once (taken out of the thread's arrays or the transfer
    // array by a swap).
    unsafe { mi::free(p.cast()) };
}

/// `stress`: one thread's work.
fn stress(tid: usize, scale: usize, src: Src<'_>, transfers: &[AtomicPtr<usize>], large: bool) {
    let mut r = (tid + 1) * 43;
    let max_item_shift = 5;
    let max_item_retained_shift = max_item_shift + 2;
    let mut allocs = 100 * scale * (tid % 8 + 1);
    let mut retain = allocs / 2;
    let mut data: Vec<*mut usize> = Vec::new();
    let mut retained: Vec<*mut usize> = Vec::with_capacity(retain);
    while allocs > 0 || retain > 0 {
        if retain == 0 || (chance(50, &mut r) && allocs > 0) {
            allocs -= 1;
            let items = 1 << (pick(&mut r) % max_item_shift);
            data.push(alloc_items(src, items, &mut r, large));
        } else {
            let items = 1 << (pick(&mut r) % max_item_retained_shift);
            retained.push(alloc_items(src, items, &mut r, large));
            retain -= 1;
        }
        if chance(66, &mut r) && !data.is_empty() {
            let idx = pick(&mut r) % data.len();
            free_items(core::mem::replace(&mut data[idx], core::ptr::null_mut()));
        }
        if chance(25, &mut r) && !data.is_empty() {
            let idx = pick(&mut r) % data.len();
            let t = pick(&mut r) % TRANSFERS;
            data[idx] = transfers[t].swap(data[idx], Ordering::AcqRel);
        }
    }
    retained.into_iter().for_each(free_items);
    data.into_iter().for_each(free_items);
    if let Src::Heap(h) = src {
        // `mi_thread_heap_release`: so that the heap can be deleted while
        // this thread's exit is still running its TLS destructors.
        h.release();
    }
}

/// Delete a heap (threads still detaching from it finish it).
fn delete(h: mi::Heap) {
    h.delete();
}

/// `test_stress`, on the main heap or on rolling heaps.
fn test_stress(heaps: bool) {
    let (threads, scale, iter) = args();
    let large = heaps;
    let transfers: Vec<AtomicPtr<usize>> = (0..TRANSFERS)
        .map(|_| AtomicPtr::new(core::ptr::null_mut()))
        .collect();
    let mut prev: Vec<mi::Heap> = Vec::new();
    let mut r = 42usize;
    for n in 0..iter {
        let current = heaps.then(|| mi::Heap::new().expect("heap"));
        let src = current.as_ref().map_or(Src::Main, Src::Heap);
        thread::scope(|s| {
            for tid in 0..threads {
                let transfers = &transfers;
                s.spawn(move || stress(tid, scale, src, transfers, large));
            }
        });
        if let Some(h) = current {
            prev.insert(0, h);
            if prev.len() > USE_HEAPS {
                delete(prev.pop().expect("a heap"));
            }
        }
        for t in &transfers {
            if chance(50, &mut r) || n + 1 == iter {
                free_items(t.swap(core::ptr::null_mut(), Ordering::AcqRel));
            }
        }
    }
    prev.into_iter().for_each(delete);
    mi::collect(true);
}

#[test]
fn test_stress_main() {
    test_stress(false);
}

#[test]
fn test_stress_heaps() {
    test_stress(true);
}

// ---------------------------------------------------------------------------
// Abandon, reclaim, reuse
// ---------------------------------------------------------------------------

fn churn(seed: u64, ops: usize, sink: Option<&mpsc::Sender<usize>>) {
    let mut s = seed | 1;
    let mut rng = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut live: Vec<(*mut u8, usize)> = Vec::new();
    for i in 0..ops {
        let r = rng() % 100;
        if !live.is_empty() && (live.len() > 300 || r < 40) {
            let idx = (rng() as usize) % live.len();
            let (p, _) = live.swap_remove(idx);
            // SAFETY: tracked live block, freed exactly once (here or by the
            // receiving thread when bled).
            unsafe {
                assert_eq!(p.read(), 0x5A, "canary lost before free");
                if let Some(tx) = sink
                    && rng() % 4 == 0
                {
                    let _ = tx.send(p as usize); // bleed: freed remotely
                    continue;
                }
                mi::free(p);
            }
        } else {
            // Mix: small, medium, large, and huge.
            let size = match rng() % 1000 {
                0..=850 => 8 + (rng() as usize % 500),
                851..=960 => 1024 + (rng() as usize % 60_000),
                961..=995 => 100_000 + (rng() as usize % 2_000_000),
                _ => 17 * 1024 * 1024 + (rng() as usize % (8 * 1024 * 1024)),
            };
            let p = mi::malloc(size);
            assert!(!p.is_null(), "OOM at op {i}");
            // SAFETY: fresh block of >= size bytes; touch both ends so any
            // decommitted or aliased page faults HERE, next to its cause.
            unsafe {
                p.write(0x5A);
                p.add(size - 1).write(0xA5);
            }
            live.push((p, size));
        }
        if i % 5000 == 4999 {
            mi::collect(true);
        }
    }
    for (p, _) in live.drain(..) {
        // SAFETY: tracked live blocks.
        unsafe { mi::free(p) };
    }
}

#[test]
fn abandon_reclaim_reuse_storm() {
    // Interpreted: one round of shorter churns, a few minutes.
    let rounds = if cfg!(miri) { 1 } else { 40 };
    let (reclaimer_ops, dying_ops) = if cfg!(miri) { (600, 400) } else { (3000, 2000) };
    let stop = Arc::new(AtomicBool::new(false));
    let leaked = Arc::new(AtomicUsize::new(0));

    // Background reclaimers: allocate continuously so abandoned pages get
    // picked up (and arena slices recycled) while producers come and go.
    let reclaimers: Vec<_> = (0..3)
        .map(|k| {
            let stop = stop.clone();
            thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    churn(0xA0000 + k * 7 + n, reclaimer_ops, None);
                    n += 1;
                }
            })
        })
        .collect();

    for round in 0..rounds {
        // Threads that DIE holding live blocks: abandonment.
        let (tx, rx) = mpsc::channel::<usize>();
        let dying: Vec<_> = (0..4)
            .map(|t| {
                let tx = tx.clone();
                let leaked = leaked.clone();
                thread::spawn(move || {
                    churn(0xBEEF + round * 31 + t, dying_ops, Some(&tx));
                    // Keep a few blocks alive across thread death.
                    let mut kept = Vec::new();
                    for j in 0..8 {
                        let size = 1000 + j * 4096;
                        let p = mi::malloc(size);
                        assert!(!p.is_null());
                        // SAFETY: fresh block.
                        unsafe { core::ptr::write_bytes(p, 0x77, size) };
                        kept.push((p as usize, size));
                    }
                    leaked.fetch_add(kept.len(), Ordering::Relaxed);
                    kept
                })
            })
            .collect();
        drop(tx);

        // Free the bled blocks remotely while the producers still run.
        let mut bled = 0usize;
        for addr in rx.iter() {
            // SAFETY: sent by its allocating thread, freed once here.
            unsafe { mi::free(addr as *mut u8) };
            bled += 1;
        }

        // Free the survivors from THIS thread: blocks whose owner is dead,
        // in abandoned pages or pages another thread reclaimed.
        for h in dying {
            for (addr, size) in h.join().unwrap() {
                let p = addr as *mut u8;
                // SAFETY: block outlived its allocating thread by design.
                unsafe {
                    assert_eq!(p.read(), 0x77, "abandoned block corrupted");
                    assert_eq!(p.add(size - 1).read(), 0x77, "abandoned tail corrupted");
                    mi::free(p);
                }
            }
        }
        assert!(bled > 0, "round {round}: no cross-thread frees happened");
        mi::collect(true);
    }

    stop.store(true, Ordering::Relaxed);
    for a in reclaimers {
        a.join().unwrap();
    }
    let s = mi::stats_get();
    println!(
        "storm done: rounds={rounds} leaked-then-freed={} pages={} abandoned={} reclaims={}+{}",
        leaked.load(Ordering::Relaxed),
        s.pages.total,
        s.pages_abandoned.total,
        s.pages_reclaim_on_alloc.total,
        s.pages_reclaim_on_free.total
    );
}
