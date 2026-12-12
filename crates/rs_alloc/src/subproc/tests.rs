//! Subprocesses: their own arenas and heaps, and their destruction.

use super::*;
use crate::alloc::{free, malloc};
use crate::arena_abandon::page_arena;
use crate::heap::HeapHandle;

/// Under Miri, arenas of the smallest size (the mock maps them for real).
fn setup() {
    #[cfg(miri)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let kib = (crate::arena::ARENA_MIN_SIZE / 1024) as i64;
            crate::options::option_set(23, kib); // arena_reserve
        });
    }
}

/// The subprocess whose arenas hold the live block `p`.
fn arena_subproc_of(p: *mut u8) -> SubprocId {
    let page = crate::page_map::safe_ptr_page(p).expect("a page");
    // SAFETY: `p` is a live block, so its page is live for the test's use.
    let page = unsafe { page.as_ref() };
    let (arena, _) = page_arena(page).expect("an arena page");
    arena.subproc().id()
}

#[test]
fn a_thread_in_a_new_subproc_allocates_from_its_arenas() {
    setup();
    let id = subproc_new().expect("a subprocess");
    assert_ne!(id, SubprocId::main());
    assert!(subproc_from_id(id).is_some_and(|s| s.seq() > 0 && !s.is_main()));
    std::thread::spawn(move || {
        assert!(subproc_add_current_thread(id));
        assert!(subproc_add_current_thread(id)); // already in it
        assert_eq!(SubprocId::current(), id);
        let p = malloc(100);
        assert!(!p.is_null());
        assert_eq!(arena_subproc_of(p), id);
        // A heap made here is the subprocess's, and so are its blocks.
        let heap = HeapHandle::new().expect("a heap");
        let q = heap.malloc(5000);
        assert!(!q.is_null());
        assert_eq!(arena_subproc_of(q), id);
        // SAFETY: a live block of this thread, freed once.
        unsafe { free(p) };
        // The heap and a block left live go with the subprocess.
        let _ = heap;
        assert!(!malloc(300).is_null());
    })
    .join()
    .expect("thread");
    // A thread that allocated already cannot join.
    std::thread::spawn(move || {
        let p = malloc(8);
        assert_eq!(arena_subproc_of(p), SubprocId::main());
        assert!(!subproc_add_current_thread(id));
        assert_eq!(SubprocId::current(), SubprocId::main());
        // SAFETY: a live block of this thread, freed once.
        unsafe { free(p) };
    })
    .join()
    .expect("thread");
    let threads_before = subproc_main().stats.threads.get().total;
    // SAFETY: no thread is in the subprocess any more, and nothing of it is
    // used afterwards.
    assert!(unsafe { subproc_destroy(id) });
    assert!(subproc_from_id(id).is_none());
    // Its statistics are the main subprocess's now.
    assert!(subproc_main().stats.threads.get().total > threads_before);
    // SAFETY: names no subprocess: refused.
    assert!(!unsafe { subproc_destroy(id) });
    // SAFETY: the main subprocess: refused.
    assert!(!unsafe { subproc_destroy(SubprocId::main()) });
}

#[test]
fn a_subproc_in_use_is_not_destroyed() {
    setup();
    let id = subproc_new().expect("a subprocess");
    let (joined_tx, joined_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let t = std::thread::spawn(move || {
        assert!(subproc_add_current_thread(id));
        assert!(!malloc(8).is_null());
        joined_tx.send(()).expect("send");
        done_rx.recv().expect("recv");
    });
    joined_rx.recv().expect("recv");
    // SAFETY: refused, as a thread is in the subprocess.
    assert!(!unsafe { subproc_destroy(id) });
    done_tx.send(()).expect("send");
    t.join().expect("thread");
    // SAFETY: the thread is gone; nothing of the subprocess is used.
    assert!(unsafe { subproc_destroy(id) });
}
