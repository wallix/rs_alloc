//! What `rs_alloc_api` calls. Not a stable interface.

use crate::raw::thread::ThreadHeap;

pub use crate::alloc::{LiveBlock, malloc, realloc, realloc_live, zalloc};
pub use crate::alloc_aligned::{malloc_aligned, realloc_aligned, zalloc_aligned};
pub use crate::free::{free, free_inline, usable_size};

/// A heap of the calling thread, owned by this handle and released when it
/// drops.
///
/// Two facts make its safe methods sound, and both hold by construction:
/// the box is live, because only [`HeapHandle::new`] makes a handle and only
/// `Drop` releases the box (a box made for a handle is reset, not freed, by
/// the thread's exit hook); and every call runs on the thread that made it,
/// because the handle is neither `Send` nor `Sync`.
pub struct HeapHandle {
    /// `!Send` and `!Sync`: a heap allocates only on its own thread.
    th: ThreadHeap,
    destroy_on_drop: bool,
}

impl HeapHandle {
    /// A new heap. Dropped with `destroy_on_drop`, it frees every block it
    /// holds at once (`mi_heap_destroy`); without, its blocks move to the
    /// thread's backing heap and stay valid (`mi_heap_delete`). `None` when
    /// the OS refuses the memory.
    pub fn new(destroy_on_drop: bool) -> Option<HeapHandle> {
        let hb = crate::init::create_heap_for_handle(0, destroy_on_drop, 0);
        if hb.is_null() {
            return None;
        }
        Some(HeapHandle {
            // SAFETY: a new heap box of the calling thread, live until the
            // handle drops; the handle is its only owner.
            th: unsafe { ThreadHeap::from_raw(hb) },
            destroy_on_drop,
        })
    }

    /// `size` bytes, word-aligned; null when out of memory.
    #[inline]
    pub fn malloc(&self, size: usize) -> *mut u8 {
        crate::alloc::heap_malloc_fast(self.th, size)
    }

    /// [`HeapHandle::malloc`], zeroed.
    #[inline]
    pub fn zalloc(&self, size: usize) -> *mut u8 {
        crate::alloc::heap_zalloc_fast(self.th, size)
    }

    /// `size` bytes aligned to `align`; null when out of memory or when
    /// `align` is not a power of two.
    #[inline]
    pub fn malloc_aligned(&self, size: usize, align: usize) -> *mut u8 {
        crate::alloc_aligned::heap_malloc_aligned_at(self.th, size, align, 0)
    }

    /// [`HeapHandle::malloc_aligned`], zeroed.
    #[inline]
    pub fn zalloc_aligned(&self, size: usize, align: usize) -> *mut u8 {
        crate::alloc_aligned::heap_zalloc_aligned_at(self.th, size, align, 0)
    }

    /// Resize `b` within this heap, moving it if it does not fit
    /// (`mi_heap_realloc`). Null when out of memory, with the block left
    /// alone.
    #[inline]
    pub fn realloc(&self, b: LiveBlock, size: usize) -> *mut u8 {
        crate::alloc::heap_realloc_fast(self.th, b, size)
    }

    /// Resize `b` within this heap to `size` bytes aligned to `align`,
    /// moving it if it does not fit (`mi_heap_realloc_aligned`). Null when
    /// out of memory, with the block left alone.
    #[inline]
    pub fn realloc_aligned(&self, b: LiveBlock, size: usize, align: usize) -> *mut u8 {
        crate::alloc_aligned::heap_realloc_aligned(self.th, Some(b), size, align)
    }

    /// Whether `p` lies in a page of this heap (`mi_heap_contains_block`).
    /// Any address may be asked; the walk dereferences only the heap's own
    /// pages.
    pub fn contains(&self, p: *const u8) -> bool {
        crate::heap::heap_contains_block(self.th, p)
    }

    /// Drain the cross-thread frees and retire empty pages
    /// (`mi_heap_collect`).
    pub fn collect(&self, force: bool) {
        crate::heap::heap_collect(self.th, force);
    }
}

impl Drop for HeapHandle {
    fn drop(&mut self) {
        // SAFETY: the box is live and this thread's; this is its one release,
        // and nothing reaches it afterwards.
        unsafe {
            if self.destroy_on_drop {
                crate::init::heap_destroy(self.th.as_ptr());
            } else {
                crate::init::heap_delete(self.th.as_ptr());
            }
        }
    }
}
