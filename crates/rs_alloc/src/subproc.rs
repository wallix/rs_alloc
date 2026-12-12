//! Subprocesses of the v3 core (upstream `src/heap/subproc.c`, the
//! subprocess part of `mi_subproc_t`).
//!
//! A subprocess has arenas, heaps and statistics of its own: its threads
//! allocate from its arenas only and reclaim only its pages. The main
//! subprocess is a static, its main heap too (`theap::heap_main`).
//! [`subproc_new`] makes another one with its main heap, in one block of
//! the main subprocess's arenas, which outlive every other subprocess (as
//! upstream's metadata). A thread joins a subprocess before its first
//! allocation ([`subproc_add_current_thread`]); a thread that allocates
//! first is in the main subprocess, until it is done. A heap made by a
//! thread is in the thread's subprocess. [`subproc_destroy`] frees a
//! subprocess, its heaps and every block in them, and gives its arenas
//! back.
//!
//! The subprocesses but the main one are listed (`SUBPROCS`), for their
//! ids to be checked and for the fork collect to visit their heaps.

use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use super::arena::{
    ARENA_MIN_OBJ_SIZE, Subproc, arenas_alloc, arenas_free, arenas_unsafe_destroy_all, subproc_main,
};
use super::arena_abandon::heap_move_pages;
use super::memid::MemId;
use super::theap::{Heap, Lock, heap_main, heaps_for_each, theap_main, thread_init_with_heap};
use crate::prim::EINVAL;
use crate::stats::stats_merge_into;

/// A subprocess made by [`subproc_new`] and its main heap, in one block of
/// the main subprocess's arenas. `#[repr(C)]`: the subprocess is at the
/// block's start, so that its address is the block's.
#[repr(C)]
struct SubprocMeta {
    subproc: Subproc,
    heap_main: Heap,
    /// The raw parts of the block's claim.
    mem: (*mut u8, usize, MemId),
}

/// `mi_subproc_id_t`: a subprocess's address. It is resolved through the
/// list of subprocesses, so an id of a destroyed subprocess names none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubprocId(usize);

impl SubprocId {
    /// `mi_subproc_main`.
    pub fn main() -> Self {
        subproc_main().id()
    }

    /// `mi_subproc_current`: the calling thread's subprocess (the main one
    /// before its first allocation).
    pub fn current() -> Self {
        subproc_current().id()
    }

    /// The id as the C ABI's `mi_subproc_id_t` holds it, an opaque pointer
    /// with no provenance.
    pub fn to_ptr(self) -> *mut core::ffi::c_void {
        ptr::without_provenance_mut(self.0)
    }

    /// The id a `mi_subproc_id_t` holds. Any value is accepted: an id that
    /// names no subprocess is refused where it is resolved
    /// ([`subproc_from_id`]).
    pub fn from_ptr(p: *const core::ffi::c_void) -> Self {
        Self(p.addr())
    }
}

/// `_mi_process.subprocs_lock`: guards `SUBPROCS` and the subprocesses'
/// `next`/`prev` links.
static SUBPROCS_LOCK: Lock = Lock::new();

/// `_mi_process.subprocs`: the subprocesses but the main one, newest first.
static SUBPROCS: AtomicPtr<Subproc> = AtomicPtr::new(ptr::null_mut());

/// `_mi_process.subprocs_created_count`.
static SUBPROCS_CREATED: AtomicUsize = AtomicUsize::new(0);

impl Subproc {
    /// `_mi_subproc_heap_main`: the subprocess's main heap.
    #[inline]
    pub fn heap_main(&self) -> &'static Heap {
        // Acquire: pairs with the `Release` store of `subproc_new`.
        let p = self.heap_main.load(Ordering::Acquire);
        // SAFETY: a non-null `heap_main` is the main heap that
        // `subproc_new` wrote beside the subprocess before it stored it; it
        // lives in the subprocess's block until `subproc_destroy`, whose
        // caller vouches that nothing of the subprocess is used afterwards.
        unsafe { p.as_ref() }.unwrap_or_else(heap_main)
    }

    /// The subprocess's id.
    #[inline]
    pub fn id(&self) -> SubprocId {
        SubprocId(ptr::from_ref(self).addr())
    }

    /// `subproc_seq`: 0 for the main subprocess, then in creation order.
    #[inline]
    pub fn seq(&self) -> usize {
        self.seq
    }

    /// `_mi_subproc_is_main`.
    #[inline]
    pub fn is_main(&self) -> bool {
        ptr::eq(self, subproc_main())
    }
}

/// `_mi_subproc`: the calling thread's subprocess.
#[inline]
pub fn subproc_current() -> &'static Subproc {
    theap_main().heap().subproc()
}

/// Call `f` on every subprocess but the main one, newest first, with the
/// pointer it is listed by (that of its whole `SubprocMeta` block), until
/// `f` returns false; false then. The caller holds `SUBPROCS_LOCK`.
fn subprocs_walk(mut f: impl FnMut(*mut Subproc, &'static Subproc) -> bool) -> bool {
    let mut p = SUBPROCS.load(Ordering::Relaxed);
    // SAFETY: a listed subprocess is live: `subproc_destroy` unlinks it
    // under the lock, which the caller holds, before freeing it.
    while let Some(subproc) = unsafe { p.as_ref() } {
        if !f(p, subproc) {
            return false;
        }
        p = subproc.next.load(Ordering::Relaxed);
    }
    true
}

/// The listed subprocess `id` names (not the main one), by the pointer it
/// is listed by. The caller holds `SUBPROCS_LOCK`.
fn subproc_find(id: SubprocId) -> Option<*mut Subproc> {
    let mut found = None;
    subprocs_walk(|p, s| {
        if s.id() == id {
            found = Some(p);
        }
        found.is_none()
    });
    found
}

/// `_mi_subproc_from_id`: the subprocess `id` names, if it exists.
pub fn subproc_from_id(id: SubprocId) -> Option<&'static Subproc> {
    if id == SubprocId::main() {
        return Some(subproc_main());
    }
    let _g = SUBPROCS_LOCK.lock();
    // SAFETY: as in `subprocs_walk`: a listed subprocess is live (until a
    // `subproc_destroy`, whose caller vouches it is not used afterwards).
    subproc_find(id).and_then(|p| unsafe { p.as_ref() })
}

/// Call `f` on every subprocess, the main one first, while none is made or
/// destroyed. False if the list's lock is busy or `f` returned false for
/// some subprocess (the fork collect).
pub(crate) fn subprocs_try_for_each(mut f: impl FnMut(&'static Subproc) -> bool) -> bool {
    let Some(_g) = SUBPROCS_LOCK.try_lock() else {
        return false;
    };
    let mut ok = f(subproc_main());
    subprocs_walk(|_, s| {
        ok &= f(s);
        true
    });
    ok
}

/// `mi_subproc_new`: a new subprocess with its main heap. `None` when out
/// of memory.
pub fn subproc_new() -> Option<SubprocId> {
    let size = core::mem::size_of::<SubprocMeta>().next_multiple_of(ARENA_MIN_OBJ_SIZE);
    let claim = arenas_alloc(subproc_main(), size, true, false, None, 0)?;
    if claim.size() < core::mem::size_of::<SubprocMeta>()
        || !claim
            .ptr()
            .addr()
            .is_multiple_of(core::mem::align_of::<SubprocMeta>())
    {
        claim.release();
        return None;
    }
    let (p, size, memid) = claim.into_raw_parts();
    let meta = p.cast::<SubprocMeta>();
    let seq = SUBPROCS_CREATED.fetch_add(1, Ordering::Relaxed) + 1;
    // SAFETY: `meta` is the start of committed memory of the main
    // subprocess's arenas that this thread just claimed, large and aligned
    // enough for a `SubprocMeta` (checked), given back only by
    // `subproc_destroy`: writing its fields and lending the subprocess as
    // `&'static` aliases nothing (nothing else knows the block before it is
    // listed below), and the caller of `subproc_destroy` vouches that it is
    // not used past it.
    let subproc: &'static Subproc = unsafe {
        let sp = &raw mut (*meta).subproc;
        sp.write(Subproc::with_seq(seq));
        let subproc: &'static Subproc = &*sp;
        let heap = &raw mut (*meta).heap_main;
        heap.write(Heap::new(subproc, true, 0));
        (*heap).init_cookie();
        (&raw mut (*meta).mem).write((p, size, memid));
        // Release: the heap is written before a thread finds it.
        subproc.heap_main.store(heap, Ordering::Release);
        subproc
    };
    // Listed by the block's pointer, which `subproc_destroy` frees it by.
    let listed = meta.cast::<Subproc>();
    let _g = SUBPROCS_LOCK.lock();
    let head = SUBPROCS.load(Ordering::Relaxed);
    subproc.next.store(head, Ordering::Relaxed);
    // SAFETY: as in `subprocs_walk`: the listed head is live under the lock.
    if let Some(h) = unsafe { head.as_ref() } {
        h.prev.store(listed, Ordering::Relaxed);
    }
    SUBPROCS.store(listed, Ordering::Relaxed);
    Some(subproc.id())
}

/// `mi_subproc_add_current_thread`: the calling thread joins the
/// subprocess `id`; it must not have allocated yet (or be done since).
/// False, with a warning, if the thread is in another subprocess already
/// or `id` names none; false too when out of memory.
pub fn subproc_add_current_thread(id: SubprocId) -> bool {
    let Some(subproc) = subproc_from_id(id) else {
        crate::options::warning_message(
            "unable to add thread to a subprocess that does not exist\n",
        );
        return false;
    };
    let current = theap_main();
    if current.is_initialized() {
        if ptr::eq(current.heap().subproc(), subproc) {
            return true;
        }
        crate::options::warning_message(
            "unable to add thread to the subprocess as it was already in another subprocess\n",
        );
        return false;
    }
    thread_init_with_heap(subproc.heap_main()).is_some()
}

/// `mi_subproc_destroy`: free the subprocess `id` with its heaps and every
/// block in them, and give its arenas back; its statistics move into the
/// main subprocess's. False (`EINVAL`) if `id` names the main subprocess or
/// none, or if a thread still uses one of its heaps (each thread that
/// joined it must be done: exited, or `thread_done`).
///
/// # Safety
/// No thread joins the subprocess, or makes or uses a heap of it,
/// meanwhile; nothing allocated in it (a block, a heap) is used afterwards.
pub unsafe fn subproc_destroy(id: SubprocId) -> bool {
    let (listed, subproc) = {
        let _g = SUBPROCS_LOCK.lock();
        // SAFETY: as in `subprocs_walk`: a listed subprocess is live.
        let Some((listed, subproc)) =
            subproc_find(id).and_then(|p| unsafe { p.as_ref() }.map(|s| (p, s)))
        else {
            crate::options::error_message(EINVAL, "cannot destroy this subprocess\n");
            return false;
        };
        let mut busy = false;
        heaps_for_each(subproc, |h| busy |= h.has_theaps());
        if busy {
            crate::options::error_message(
                EINVAL,
                "cannot destroy a subprocess that a thread still uses\n",
            );
            return false;
        }
        // `mi_list_unlink`.
        let prev = subproc.prev.load(Ordering::Relaxed);
        let next = subproc.next.load(Ordering::Relaxed);
        // SAFETY: as in `subprocs_walk`: the neighbours are listed, so live.
        unsafe {
            if let Some(n) = next.as_ref() {
                n.prev.store(prev, Ordering::Relaxed);
            }
            match prev.as_ref() {
                Some(p) => p.next.store(next, Ordering::Relaxed),
                None => SUBPROCS.store(next, Ordering::Relaxed),
            }
        }
        (listed, subproc)
    };
    // The heaps, the main heap last: the others and their page maps are
    // blocks of its pages. Their pages are freed with their blocks (which
    // unregisters them from the page map) and their statistics kept.
    heaps_for_each(subproc, |heap| {
        if !heap.is_main() {
            heap.set_deleted();
            heap_move_pages(heap, None);
            stats_merge_into(&subproc.stats, heap.stats());
            subproc.stats.heaps.decrease(1, false);
        }
    });
    let main = subproc.heap_main();
    main.set_deleted();
    heap_move_pages(main, None);
    stats_merge_into(&subproc.stats, main.stats());
    stats_merge_into(&subproc_main().stats, &subproc.stats);
    // SAFETY: no thread uses the subprocess (none has a theap of its heaps,
    // and the caller vouches that none joins it), its pages are all freed,
    // and nothing in its arenas is used afterwards (the caller's contract).
    unsafe { arenas_unsafe_destroy_all(subproc) };
    let meta = listed.cast::<SubprocMeta>();
    // SAFETY: a listed subprocess other than the main one is listed by the
    // pointer to the `SubprocMeta` block `subproc_new` wrote
    // (`#[repr(C)]`, the subprocess first); its `mem` is read once, here,
    // and the block given back once: the subprocess is unlisted, so no
    // other destroy finds it.
    unsafe {
        let (p, size, memid) = (*meta).mem;
        arenas_free(subproc_main(), p, size, memid);
    }
    true
}

#[cfg(test)]
mod tests;

/// `_mi_subprocs_unsafe_destroy_all` (`destroy_on_exit`): give the memory
/// of every arena of every subprocess back, whatever still lies in it,
/// forget the page map, and leave the calling thread without a theap (its
/// theaps lay in that memory). The subprocesses, their heaps and the
/// other threads' theaps are not freed: their memory is gone with the
/// arenas or kept as it is.
///
/// # Safety
/// The process is shutting down: no block, heap, theap or subprocess is
/// used afterwards, and no other thread is in the allocator meanwhile.
pub unsafe fn subprocs_unsafe_destroy_all() {
    let _g = SUBPROCS_LOCK.lock();
    let destroy = |s: &'static Subproc| {
        // SAFETY: the caller's contract.
        unsafe { arenas_unsafe_destroy_all(s) };
        true
    };
    destroy(subproc_main());
    subprocs_walk(|_, s| destroy(s));
    super::page_map::page_map_unsafe_destroy();
    super::theap::thread_forget();
}
