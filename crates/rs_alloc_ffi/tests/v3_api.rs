//! The entries v3.7.2 added or changed: heaps and theaps, subprocesses,
//! statistics of version 6, arena ids as pointers and the checked frees.
#![cfg(all(target_os = "linux", not(miri)))]

use core::ffi::{c_char, c_void};
use core::ptr;

use rs_alloc_ffi::*;

#[test]
fn heap_and_theap_handles() {
    // SAFETY: a fresh heap and this thread's theap of it; every block is
    // freed once, and the heap deleted last.
    unsafe {
        let h = mi_heap_new();
        assert!(!h.is_null());
        let t = mi_heap_get_theap(h);
        assert!(!t.is_null());
        assert_eq!(mi_heap_theap(h), t);
        assert_eq!(mi_theap_get_heap(t), h);
        let p = mi_theap_malloc(t, 40);
        let q = mi_heap_zalloc_aligned(h, 100, 64);
        assert!(!p.is_null() && !q.is_null() && q.addr().is_multiple_of(64));
        assert_eq!(mi_heap_of(p), h);
        assert!(mi_heap_contains(h, q));
        assert!(!mi_heap_contains(mi_heap_main(), q));
        assert!(mi_any_heap_contains(p));
        let r = mi_theap_rezalloc_sized(t, p, 40, 4000);
        assert!(!r.is_null());
        let s = mi_heap_strdup(h, c"theap".as_ptr());
        assert_eq!(core::ffi::CStr::from_ptr(s), c"theap");
        mi_free(s.cast());
        mi_free(r);
        mi_free(q);
        let prev = mi_theap_set_default(t);
        assert!(!prev.is_null());
        assert_eq!(mi_theap_get_default(), t);
        let d = mi_malloc(8);
        assert_eq!(mi_heap_of(d), h);
        mi_free(d);
        assert_eq!(mi_theap_set_default(ptr::null_mut()), t);
        mi_heap_delete(h);
    }
}

#[test]
fn heap_visit_counts_blocks() {
    unsafe extern "C" fn count(
        _h: *const MiHeap,
        _a: *const MiHeapArea,
        b: *mut c_void,
        _n: usize,
        arg: *mut c_void,
    ) -> bool {
        if !b.is_null() {
            // SAFETY: `arg` is the counter below.
            unsafe { *arg.cast::<usize>() += 1 };
        }
        true
    }
    // SAFETY: a fresh heap nobody else uses; its blocks die with it.
    unsafe {
        let h = mi_heap_new();
        for _ in 0..10 {
            assert!(!mi_heap_malloc(h, 24).is_null());
        }
        let mut n = 0usize;
        assert!(mi_heap_visit_blocks(
            h,
            true,
            Some(count),
            (&raw mut n).cast()
        ));
        assert_eq!(n, 10);
        mi_heap_destroy(h);
    }
}

#[test]
fn stats_version_6() {
    // SAFETY: a zeroed `mi_stats_t` with its header set, then JSON buffers
    // the calls own or the caller frees.
    unsafe {
        let mut st: MiStatsT = core::mem::zeroed();
        assert!(!mi_stats_get(&mut st), "no header");
        st.size = core::mem::size_of::<MiStatsT>();
        st.version = 6;
        assert!(mi_stats_get(&mut st));
        let j = mi_stats_as_json(&mut st, 0, ptr::null_mut());
        assert!(!j.is_null());
        assert!(core::ffi::CStr::from_ptr(j).to_bytes().starts_with(b"{"));
        mi_free(j.cast());
        let mut small = [0 as c_char; 8];
        assert!(mi_stats_get_json(small.len(), small.as_mut_ptr()).is_null());
        assert!(mi_heap_stats_get(mi_heap_main(), &mut st));
        assert!(mi_subproc_stats_get(mi_subproc_main(), &mut st));
        assert!(mi_stats_get_bin_size(1) > 0);
    }
}

#[test]
fn subprocess_ids() {
    unsafe extern "C" fn one(_h: *mut MiHeap, arg: *mut c_void) -> bool {
        // SAFETY: `arg` is the counter below.
        unsafe { *arg.cast::<usize>() += 1 };
        true
    }
    let main = mi_subproc_main();
    assert_eq!(mi_subproc_current(), main);
    let mut n = 0usize;
    // SAFETY: a counting visitor.
    assert!(unsafe { mi_subproc_visit_heaps(main, Some(one), (&raw mut n).cast()) });
    assert!(n >= 1);
    std::thread::spawn(|| {
        let s = mi_subproc_new();
        mi_subproc_add_current_thread(s);
        assert_eq!(mi_subproc_current(), s);
        let p = mi_malloc(64);
        assert!(!p.is_null());
        // SAFETY: our block; the thread is done before its subprocess goes.
        unsafe { mi_free(p) };
        mi_thread_done();
    })
    .join()
    .unwrap();
}

#[test]
fn arena_ids_are_pointers() {
    let mut id: MiArenaId = ptr::null_mut();
    // SAFETY: `id` is valid out-storage; the arena is exclusive and its heap
    // deleted before the test ends.
    unsafe {
        assert_eq!(
            mi_reserve_os_memory_ex(64 << 20, false, false, true, &mut id),
            0
        );
        assert!(!id.is_null());
        let mut size = 0;
        let start = mi_arena_area(id, &mut size);
        assert!(!start.is_null() && size >= 64 << 20);
        let h = mi_heap_new_in_arena(id);
        assert!(!h.is_null());
        let p = mi_heap_malloc(h, 1000);
        assert!(mi_arena_contains(id, p));
        mi_free(p);
        mi_heap_delete(h);
    }
    assert!(mi_arena_min_size() > 0 && mi_arena_min_alignment() > 0);
    assert!(mi_arena_max_object_size() > 0);
}

#[test]
fn checked_and_sized_frees() {
    // SAFETY: our blocks, each freed once; the other addresses are in no
    // page of this allocator.
    unsafe {
        let p = mi_malloc_small(32);
        mi_free_small(p);
        let p = mi_malloc(100);
        assert!(mi_allocated_size(p) >= mi_usable_size(p));
        assert_ne!(mi_thread_id_of(p), 0);
        assert!(mi_cfree(p));
        let mut x = 0u64;
        assert!(!mi_cfree((&raw mut x).cast()));
        assert!(!mi_cfree(ptr::null_mut()));
        let p = mi_malloc_aligned(100, 64);
        mi_free_aligned_sized(p, 64, 100);
        let p = mi_malloc(10);
        mi_free_sized(p, 10);
        let p = mi_wzalloc_small(4);
        assert_eq!(*p.cast::<[u64; 4]>(), [0; 4]);
        mi_free(p);
    }
}
