//! What `rs_alloc_api` calls. Not a stable interface.

use core::marker::PhantomData;

use crate::heap::HeapHandle as SharedHeap;
use crate::theap::{Theap, heap_theap_pin, theap_unpin_free};

pub use crate::alloc::{malloc, realloc, realloc_live, zalloc};
pub use crate::alloc_aligned::{malloc_aligned, realloc_aligned, zalloc_aligned};
pub use crate::free::{LiveBlock, free, usable_size};

/// A heap of its own, used from the thread that made it, released when the
/// handle drops.
///
/// The handle holds the heap and this thread's theap of it, pinned
/// ([`heap_theap_pin`]): every call allocates from that theap with no
/// lookup of the thread's theaps. The thread's teardown (`thread_done`)
/// abandons the theap's pages (their live blocks stay valid) but keeps the
/// theap, which allocates afterwards as before; the drop frees it, then
/// deletes or destroys the heap. Two facts make the safe methods sound,
/// and both hold by construction: the theap is live, because only `Drop`
/// unpins it; and every call runs on the thread that made it, because the
/// handle is neither `Send` nor `Sync`.
pub struct HeapHandle {
    heap: Option<SharedHeap>,
    theap: &'static Theap,
    destroy_on_drop: bool,
    /// `!Send` and `!Sync`: the theap is this thread's.
    _thread: PhantomData<*mut u8>,
}

impl HeapHandle {
    /// A new heap. Dropped with `destroy_on_drop`, it frees every block it
    /// holds at once (`mi_heap_destroy`); without, its blocks move to the
    /// main heap and stay valid (`mi_heap_delete`). `None` when the OS
    /// refuses the memory.
    pub fn new(destroy_on_drop: bool) -> Option<HeapHandle> {
        let heap = SharedHeap::new()?;
        let Some(theap) = heap_theap_pin(heap.heap()) else {
            heap.delete();
            return None;
        };
        Some(HeapHandle {
            heap: Some(heap),
            theap,
            destroy_on_drop,
            _thread: PhantomData,
        })
    }

    /// `size` bytes, word-aligned; null when out of memory.
    #[inline]
    pub fn malloc(&self, size: usize) -> *mut u8 {
        crate::alloc::theap_malloc(self.theap, size)
    }

    /// [`HeapHandle::malloc`], zeroed.
    #[inline]
    pub fn zalloc(&self, size: usize) -> *mut u8 {
        crate::alloc::theap_zalloc(self.theap, size)
    }

    /// `size` bytes aligned to `align`; null when out of memory or when
    /// `align` is not a power of two.
    #[inline]
    pub fn malloc_aligned(&self, size: usize, align: usize) -> *mut u8 {
        crate::alloc_aligned::theap_malloc_aligned(self.theap, size, align)
    }

    /// [`HeapHandle::malloc_aligned`], zeroed.
    #[inline]
    pub fn zalloc_aligned(&self, size: usize, align: usize) -> *mut u8 {
        crate::alloc_aligned::theap_zalloc_aligned(self.theap, size, align)
    }

    /// Resize `b` within this heap, moving it if it does not fit
    /// (`mi_theap_realloc`). Null when out of memory, with the block left
    /// alone.
    #[inline]
    pub fn realloc(&self, b: LiveBlock, size: usize) -> *mut u8 {
        crate::alloc::theap_realloc(self.theap, Some(b), size)
    }

    /// Resize `b` within this heap to `size` bytes aligned to `align`,
    /// moving it if it does not fit (`mi_theap_realloc_aligned`). Null when
    /// out of memory, with the block left alone.
    #[inline]
    pub fn realloc_aligned(&self, b: LiveBlock, size: usize, align: usize) -> *mut u8 {
        crate::alloc_aligned::theap_realloc_aligned(self.theap, Some(b), size, align)
    }

    /// Whether `p` lies in a page this handle's theap holds. Any address
    /// may be asked; the walk reads only the theap's own pages (pages its
    /// thread's teardown abandoned are not among them).
    pub fn contains(&self, p: *const u8) -> bool {
        crate::pages::theap_contains(self.theap, p)
    }

    /// Collect the frees of other threads and give the unused pages back
    /// (all of them with `force`; `mi_theap_collect`).
    pub fn collect(&self, force: bool) {
        crate::pages::theap_collect(self.theap, force);
    }
}

impl Drop for HeapHandle {
    fn drop(&mut self) {
        // SAFETY: the theap `new` pinned on this thread (the handle is
        // neither `Send` nor `Sync`), freed once, here; nothing uses it
        // afterwards.
        unsafe { theap_unpin_free(self.theap) };
        let Some(heap) = self.heap.take() else {
            return;
        };
        if self.destroy_on_drop {
            // SAFETY: a destroyable handle's blocks are not used after its
            // drop (`rs_alloc_api::Heap::new_destroyable`'s contract), and no
            // thread allocates from the heap: its one theap is gone.
            unsafe { heap.destroy() };
        } else {
            heap.delete();
        }
    }
}
