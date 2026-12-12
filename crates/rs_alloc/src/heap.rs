//! First-class heaps of the v3 core (upstream `src/heap/heap.c`: new,
//! delete, destroy, release, queries).
//!
//! A [`HeapHandle`] names a heap that is not the main heap. Any thread may
//! allocate from it through a shared reference: each thread gets its own
//! theap of the heap on its first allocation there. A block of the heap is
//! freed with the ordinary `free`, from any thread.
//!
//! Deleting the heap ([`HeapHandle::delete`]) keeps its live blocks: its
//! pages move to the main heap. Destroying it ([`HeapHandle::destroy`])
//! frees its pages with their blocks. Either takes the handle. The pages of
//! the deleting thread's theap and the abandoned ones go at once; a theap
//! another thread still has keeps its pages until that thread frees it, on
//! its next theap creation or release, or when it is done (it never touches
//! another thread's theap). The last theap to go finishes the heap: moves
//! or frees the rest of its pages, then frees it. Until then the heap is
//! deleted: no theap attaches to it, and its handle is invalid.
//!
//! A C handle is a heap's address ([`HeapHandle::into_raw`]); it is checked
//! by the heap's cookie ([`heap_from_ptr`](super::theap::heap_from_ptr)).

use core::ptr::NonNull;

use super::alloc::{free, theap_malloc_zero, theap_malloc_zero_aligned_at};
use super::arena::Arena;
use super::arena_abandon::heap_move_pages;
use super::pages::theap_collect;
use super::subproc::subproc_current;
use super::theap::{
    Heap, HeapFinish, heap_from_ptr, heap_release_theap, heap_theap, heap_theap_peek, thread_init,
};
use crate::prim::ENOMEM;

/// A heap that is not the main heap (`mi_heap_t*` of `mi_heap_new`), until
/// it is deleted or destroyed.
pub struct HeapHandle(NonNull<Heap>);

// SAFETY: a `Heap` is atomics and locks only (`Heap: Sync`), shared by the
// threads that allocate from it; the handle is the right to delete it,
// which takes the handle by value.
unsafe impl Send for HeapHandle {}
// SAFETY: as above: `&HeapHandle` only allocates and collects, which any
// thread may do concurrently (each through its own theap).
unsafe impl Sync for HeapHandle {}

impl HeapHandle {
    /// `mi_heap_new`: a new heap. `None` when out of memory.
    pub fn new() -> Option<Self> {
        Self::new_in_arena(None)
    }

    /// `mi_heap_new_in_arena`: a new heap that allocates from
    /// `exclusive_arena` alone, if given (the arena is recorded in the
    /// heap, [`Heap::exclusive_arena`]; the page allocation that honours it
    /// comes with the arena API). `None` when out of memory.
    pub fn new_in_arena(exclusive_arena: Option<&'static Arena>) -> Option<Self> {
        let main = thread_init()?;
        let p = theap_malloc_zero_aligned_at(
            main,
            core::mem::size_of::<Heap>(),
            core::mem::align_of::<Heap>(),
            0,
            false,
        );
        let slot = NonNull::new(p.cast::<Heap>())?;
        let heap = Heap::new_in_arena(
            main.heap().subproc(),
            false,
            crate::options::option_get(crate::options::PAGE_RECLAIM_ON_FREE),
            exclusive_arena,
        );
        // SAFETY: `slot` is a fresh block of the main heap, large and
        // aligned enough for a `Heap`, this thread's alone: nothing else
        // reads it before the handle is returned.
        unsafe { slot.as_ptr().write(heap) };
        let handle = Self(slot);
        handle.heap().link();
        Some(handle)
    }

    /// The heap as a C handle (`mi_heap_t*`), which [`HeapHandle::from_raw`]
    /// takes back.
    pub fn into_raw(self) -> NonNull<Heap> {
        self.0
    }

    /// Take back the handle of a C heap handle, checked by its cookie
    /// (`EFAULT` reported if it does not match: a deleted heap, a stray
    /// pointer). `None` too for a main heap, with a warning: it cannot be
    /// deleted.
    ///
    /// # Safety
    /// `p` is as for [`heap_from_ptr`](super::theap::heap_from_ptr); a
    /// heap it names came from [`HeapHandle::into_raw`] and is taken back
    /// once: no other `HeapHandle` of it lives meanwhile.
    pub unsafe fn from_raw(p: *mut Heap) -> Option<Self> {
        // SAFETY: the caller's contract is `heap_from_ptr`'s.
        let heap = unsafe { heap_from_ptr(p) }?;
        if heap.is_main() {
            crate::options::warning_message("cannot delete or destroy the main heap\n");
            return None;
        }
        // `p`, not `heap`: the handle frees the heap's memory, which a
        // pointer derived from a shared reference may not.
        NonNull::new(p).map(Self)
    }

    /// The heap, for as long as the handle lives (borrowed as `'static`
    /// by the theaps of the heap, which go before it).
    #[inline]
    pub(crate) fn heap(&self) -> &'static Heap {
        // SAFETY: the handle names a heap written by `new` and freed only by
        // `heap_free`, after `delete`/`destroy` took the handle and every
        // theap of the heap (which borrow it) was freed.
        unsafe { self.0.as_ref() }
    }

    /// The heap, for the queries of [`crate::mimalloc`].
    #[inline]
    pub fn as_heap(&self) -> &Heap {
        self.heap()
    }

    /// `mi_heap_malloc`: `size` bytes from the heap, null when out of
    /// memory (or when this thread released the heap).
    pub fn malloc(&self, size: usize) -> *mut u8 {
        match heap_theap(self.heap()) {
            Some(t) => theap_malloc_zero(t, size, false),
            None => no_theap(),
        }
    }

    /// `mi_heap_zalloc`.
    pub fn zalloc(&self, size: usize) -> *mut u8 {
        match heap_theap(self.heap()) {
            Some(t) => theap_malloc_zero(t, size, true),
            None => no_theap(),
        }
    }

    /// `mi_heap_malloc_aligned`.
    pub fn malloc_aligned(&self, size: usize, alignment: usize) -> *mut u8 {
        match heap_theap(self.heap()) {
            Some(t) => theap_malloc_zero_aligned_at(t, size, alignment, 0, false),
            None => no_theap(),
        }
    }

    /// `mi_heap_collect`: give the unused pages of this thread's theap of
    /// the heap back.
    pub fn collect(&self, force: bool) {
        heap_collect(self.heap(), force);
    }

    /// `mi_thread_heap_release`: this thread abandons the pages of its
    /// theap of the heap and frees the theap, and allocates from the heap
    /// no more ([`thread_heap_release`](super::theap::thread_heap_release)).
    pub fn release(&self) {
        super::theap::thread_heap_release(self.heap());
    }

    /// Theaps the heap made.
    pub fn theap_count(&self) -> usize {
        self.heap().theap_count()
    }

    /// `mi_heap_stats_get`: the heap's statistics, with this thread's theap
    /// of the heap moved in first.
    pub fn stats_get(&self) -> crate::stats::MiStats {
        crate::stats::heap_stats_get(self.heap())
    }

    /// `mi_heap_delete`: free the heap; its live blocks stay valid, their
    /// pages now the main heap's. The pages of theaps other threads still
    /// have move when those threads free them (module docs).
    pub fn delete(self) {
        heap_delete_ex(self.into_raw(), HeapFinish::Delete);
    }

    /// `mi_heap_destroy`: free the heap and every block in it (those of
    /// theaps other threads still have when those threads free them).
    ///
    /// # Safety
    /// No block allocated from the heap is used or freed afterwards, and
    /// no thread allocates from it afterwards through a default theap of
    /// it ([`theap_set_default`](super::theap::theap_set_default)).
    pub unsafe fn destroy(self) {
        heap_delete_ex(self.into_raw(), HeapFinish::Destroy);
    }
}

/// An allocation without a theap: out of memory, or a released heap.
#[cold]
fn no_theap() -> *mut u8 {
    crate::prim::set_errno(ENOMEM);
    core::ptr::null_mut()
}

/// `mi_heap_collect`: give the unused pages of this thread's theap of
/// `heap` back, if it has one.
pub fn heap_collect(heap: &Heap, force: bool) {
    if let Some(t) = heap_theap_peek(heap) {
        theap_collect(t, force);
    }
}

/// `mi_heap_main`: the main heap of the calling thread's subprocess.
pub fn heap_main() -> &'static Heap {
    subproc_current().heap_main()
}

/// `mi_heap_get_theap`: this thread's theap of `heap`, created on first
/// use; `None` when out of memory or when the thread released the heap.
pub fn heap_get_theap(heap: &'static Heap) -> Option<&'static super::theap::Theap> {
    if !heap.handle_is_valid() {
        return None;
    }
    heap_theap(heap)
}

/// `mi_heap_set_numa_affinity`: the NUMA node the heap prefers (negative:
/// none; taken modulo the node count).
pub fn heap_set_numa_affinity(heap: &Heap, numa_node: i32) {
    if !heap.handle_is_valid() {
        return;
    }
    let node = match usize::try_from(numa_node) {
        Ok(n) => isize::try_from(rem(n, numa_node_count())).unwrap_or(-1),
        Err(_) => -1,
    };
    heap.set_numa_node(node);
}

/// `_mi_os_numa_node_count`: the nodes the OS reports, at most
/// `use_numa_nodes` if set; at least one.
fn numa_node_count() -> usize {
    let count = crate::prim::prim_numa_node_count();
    match usize::try_from(crate::options::option_get(crate::options::USE_NUMA_NODES)) {
        Ok(n) if n > 0 => count.min(n),
        _ => count,
    }
    .max(1)
}

/// `n % d` for `d > 0`, without a division instruction (shift and
/// subtract): the allocator ships none.
fn rem(n: usize, d: usize) -> usize {
    if d == 0 {
        return 0;
    }
    let mut r = n;
    let mut m = d;
    while m <= r >> 1 {
        m <<= 1;
    }
    while r >= d {
        if r >= m {
            r -= m;
        }
        m >>= 1;
    }
    r
}

/// `mi_heap_of`: the heap of the page `p` is in, if `p` is in a page of
/// this allocator.
///
/// # Safety
/// `p` is null, outside the allocator's pages, or in a page that stays live
/// during the call (as a live block's).
pub unsafe fn heap_of(p: *const u8) -> Option<NonNull<Heap>> {
    let page = super::page_map::safe_ptr_page(p)?;
    // SAFETY: a registered page, live during the call by the contract.
    let heap = super::arena_abandon::page_heap(unsafe { page.as_ref() });
    Some(NonNull::from(heap))
}

/// `mi_heap_contains`: `p` is in a page of `heap`.
///
/// # Safety
/// As [`heap_of`].
pub unsafe fn heap_contains(heap: &Heap, p: *const u8) -> bool {
    // SAFETY: the caller's contract is `heap_of`'s.
    heap.handle_is_valid() && unsafe { heap_of(p) }.is_some_and(|h| core::ptr::eq(h.as_ptr(), heap))
}

/// `mi_any_heap_contains`: `p` is in a page of this allocator. A query of
/// the page map alone: a racing free of the page can flip the answer.
pub fn any_heap_contains(p: *const u8) -> bool {
    super::page_map::safe_ptr_page(p).is_some()
}

/// `mi_unsafe_heap_page_is_under_utilized`: the page of `p` belongs to
/// `heap` (any heap for `None`), is not at the head of its queue, is fully
/// extended and has at most `perc_threshold` percent of its capacity in use.
///
/// # Safety
/// `p` is null, outside the allocator's pages, or in a page that only the
/// calling thread accesses during the call.
pub unsafe fn unsafe_heap_page_is_under_utilized(
    heap: Option<&Heap>,
    p: *const u8,
    perc_threshold: usize,
) -> bool {
    let Some(page) = super::page_map::safe_ptr_page(p) else {
        return false;
    };
    // SAFETY: a registered page, which only this thread accesses during the
    // call by the contract.
    let page = unsafe { page.as_ref() };
    let (used, capacity) = (page.used(), page.capacity());
    if used == capacity || capacity < page.reserved() || page.prev().is_none() {
        return false;
    }
    let page_heap = page.heap();
    if page_heap.is_null() || heap.is_some_and(|h| !core::ptr::eq(page_heap, h)) {
        return false;
    }
    if capacity == 0 {
        return false;
    }
    perc_threshold >= 100 || perc_threshold >= (100 * used) / capacity
}

/// `mi_heap_delete` and `mi_heap_destroy`: free the calling thread's theap
/// of the heap, then mark it deleted; finish it if no theap is left, or
/// leave that to the last theap to go (`theap::theap_free`).
///
/// Refused within a visit or a deferred-free hook (`EINVAL`): the heap stays,
/// its blocks valid.
fn heap_delete_ex(p: NonNull<Heap>, finish: HeapFinish) {
    if super::visit::refuse_in_callback() {
        return;
    }
    let now = {
        // SAFETY: the heap of a consumed handle: live until it is finished,
        // which is after this borrow.
        let heap = unsafe { p.as_ref() };
        // In a forked child, dead theaps leave first.
        super::fork::fork_child_try_collect();
        heap_release_theap(heap);
        heap.mark_deleted(p, finish)
    };
    if now {
        heap_finish(p, finish);
    }
}

/// `mi_heap_delete` / `_mi_heap_force_destroy` past `mi_heap_free_theaps`:
/// move the pages of a deleted heap with no theap left to the main heap
/// ([`HeapFinish::Delete`]) or free them, then free the heap.
pub(crate) fn heap_finish(p: NonNull<Heap>, finish: HeapFinish) {
    {
        // SAFETY: a deleted heap with no theap: live until `heap_free`, after
        // this borrow; only its finisher (one thread) reaches here.
        let heap = unsafe { p.as_ref() };
        let target = match finish {
            HeapFinish::Destroy => None,
            HeapFinish::Delete => Some(heap.subproc().heap_main()),
        };
        heap_move_pages(heap, target);
    }
    heap_free(p);
}

/// `mi_heap_free`: free the page maps of a heap with no page and no theap
/// left, then the heap.
fn heap_free(p: NonNull<Heap>) {
    {
        // SAFETY: the heap is live until the free below; a short borrow.
        let heap = unsafe { p.as_ref() };
        heap.unlink();
        for ap in heap.take_arena_pages() {
            // SAFETY: a block `arena_pages_alloc` allocated for the heap's
            // maps, no longer named by the heap, and with no page of the
            // heap left nothing reads it.
            unsafe { free(ap.cast()) };
        }
    }
    // SAFETY: the block `HeapHandle::new` allocated, freed once: the handle
    // was consumed, and the heap has no theap and no page left to name it.
    unsafe { free(p.as_ptr().cast()) };
}

#[cfg(test)]
mod tests;
