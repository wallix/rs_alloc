//! [`core::alloc::Allocator`] for the global handle and for first-class heaps.
//!
//! The trait is stable from Rust 1.100, so this module sits behind the
//! `allocator-api` feature and the crate's own minimum Rust version does not
//! move. With it, the standard collections that take an allocator can live in
//! this allocator directly:
//!
//! ```
//! use rs_alloc_api::{Heap, RsAlloc};
//!
//! // One collection on rs_alloc, whatever the program's global allocator is.
//! let mut v = Vec::new_in(RsAlloc);
//! v.extend([1u64, 2, 3]);
//!
//! // Collections inside a first-class heap. They borrow it, so none of them
//! // can outlive it, and dropping the heap releases whatever is left.
//! let heap = Heap::new_destroyable();
//! let mut names = Vec::new_in(&heap);
//! names.push(Box::new_in(7u32, &heap));
//! assert_eq!(**names.last().unwrap(), 7);
//! ```
//!
//! A collection in a heap is tied to the heap's thread, as the heap is:
//!
//! ```compile_fail,E0277
//! use rs_alloc_api::Heap;
//! fn must_be_send<T: Send>(_: T) {}
//! let heap = Heap::new();
//! must_be_send(Vec::<u8, &Heap>::new_in(&heap));
//! ```
//!
//! and it cannot outlive the heap it borrows:
//!
//! ```compile_fail,E0597
//! use rs_alloc_api::Heap;
//! let v = {
//!     let heap = Heap::new_destroyable();
//!     Vec::<u8, &Heap>::new_in(&heap)
//! };
//! drop(v);
//! ```
//!
//! # How each rule of the trait's contract is met
//!
//! * **Zero-sized layouts** never reach the allocator: `allocate` answers an
//!   aligned dangling pointer of length 0 and `deallocate` ignores it, the
//!   arrangement `std::alloc::Global` uses.
//! * **The length returned is the length asked for.** The trait allows a
//!   larger one, but `Vec` in 1.100 discards it, so reporting the size class
//!   would cost a lookup on every allocation and buy nothing. A layout
//!   therefore *fits* a block exactly when it is the layout that made it.
//! * **A block stays valid until it is deallocated, or its heap is dropped.**
//!   [`RsAlloc`] has no state, so its blocks live until they are freed.
//!   Dropping a [`Heap`] invalidates the blocks of a destroyable heap, which
//!   the contract allows of an allocator's destructor; a collection reaches a
//!   heap through `&Heap`, so the borrow checker rules that out in safe code.
//! * **Equivalence.** Every `RsAlloc` is equivalent to every other. A
//!   `Heap` is equivalent only to itself (and, as the standard library
//!   defines, to references to it). A block is never to be handed to a
//!   different heap or to `RsAlloc`, even where the allocator underneath
//!   would cope.
//! * **Nothing unwinds.** Allocation failure is `Err`, and the allocator's own
//!   failure paths abort the process. That leaves the panics the compiler
//!   puts in: the allocator indexes its own tables, and a release build of
//!   it has a bounds check the optimiser could not remove on some of the
//!   paths these methods reach (`tools/no-unwind-scan.sh` counts them from
//!   the machine code and holds the count to a baseline). None can fire
//!   while the allocator's state is intact, but "cannot fire" is not what
//!   the contract asks, so a method runs under a guard that turns an unwind
//!   into an abort, except in the one build shape the scan proves has no
//!   panic left to guard: x86-64 Linux, release, the default features
//!   (`rs_alloc::NO_UNWIND_PROVEN`). There the count is zero under fat LTO
//!   and under Cargo's default release profile, CI holds it there, and the
//!   methods run bare. Measured, callgrind, the collection work of
//!   `bench/rust-globalalloc/src/alloc_work.rs`: the guard costs 27.6
//!   instructions per step on `Vec::new_in(RsAlloc)` (2,507.89 to
//!   2,535.48, where the same work through `#[global_allocator]` is
//!   2,533.37) and 6.7 inside a `Heap`: a call in place of a jump.
//!   Everywhere else (debug builds, where a `debug_assert!` can fire, other
//!   targets, other features) the guard stays.
//! * **`grow` and `shrink` may change the alignment**, which
//!   `GlobalAlloc::realloc` cannot: an equal alignment goes to the in-place
//!   reallocation, a different one to the aligned reallocation, which keeps
//!   the block where it fits and is aligned and otherwise allocates, copies
//!   and frees.
//! * **A failed `grow` or `shrink` leaves the old block as it was**: the new
//!   block is allocated before the old one is touched.
//! * **One conversion per method.** A method that takes a block turns it
//!   into a `rs_alloc::api::LiveBlock` once, on the trait's word that it is
//!   live and handed over; the reallocation, the copy and the zeroing are
//!   safe operations on it, bounded by the block's usable size.

use core::alloc::{AllocError, Allocator, GlobalAlloc, Layout};
use core::ptr::NonNull;

use rs_alloc::api::LiveBlock;

use crate::{Heap, NATURAL_ALIGN, RsAlloc, WORD, alloc_tiered, realloc_tiered};

/// Armed for the length of one trait method. It is forgotten on the way out,
/// so its destructor runs only if the method is unwinding, and a panic raised
/// during an unwind aborts the process.
struct AbortOnUnwind;

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        panic!("rs_alloc: an Allocator method must not unwind; aborting");
    }
}

/// Run one trait method's body such that it cannot unwind into the caller.
///
/// The contract forbids it, and the standard library relies on that. What
/// could unwind is a `debug_assert!` in a debug build and, in any build, a
/// bounds check on one of the allocator's own tables (see the module docs).
/// Either firing is a bug in the allocator or its state already destroyed,
/// and it must stop the process, not unwind through a half-updated `Vec`.
/// With `panic = "abort"` nothing unwinds and this is the body alone, and so
/// it is where `rs_alloc::NO_UNWIND_PROVEN` says the scan found nothing
/// that could panic.
#[inline(always)]
fn no_unwind<R>(body: impl FnOnce() -> R) -> R {
    if rs_alloc::NO_UNWIND_PROVEN {
        return body();
    }
    guarded(body)
}

/// `body` under the guard, in every build.
#[inline(always)]
fn guarded<R>(body: impl FnOnce() -> R) -> R {
    let guard = AbortOnUnwind;
    let out = body();
    core::mem::forget(guard);
    out
}

/// What a zero-sized layout is given: aligned, dangling, length 0.
#[inline]
fn zero_sized(layout: Layout) -> NonNull<[u8]> {
    // An alignment is a power of two, so `NonZero::new` is `Some` and the
    // `None` arm folds away.
    let p = match core::num::NonZero::new(layout.align()) {
        Some(align) => NonNull::without_provenance(align),
        None => NonNull::dangling(),
    };
    NonNull::slice_from_raw_parts(p, 0)
}

/// A raw result as the trait wants it: null is the allocation failing.
#[inline]
fn block(p: *mut u8, size: usize) -> Result<NonNull<[u8]>, AllocError> {
    match NonNull::new(p) {
        Some(p) => Ok(NonNull::slice_from_raw_parts(p, size)),
        None => Err(AllocError),
    }
}

/// `grow` and `shrink` of a held block of the global handle, to a non-zero
/// `new` size. An unchanged alignment is `GlobalAlloc::realloc`'s; a
/// different one is `realloc_aligned`, which keeps the block where it is
/// when it fits and is aligned, and otherwise moves `min(usable, new size)`
/// bytes, at least the prefix either method must keep. Null on failure,
/// with the block left alone.
#[inline(always)]
fn global_resize(b: LiveBlock, old: Layout, new: Layout) -> *mut u8 {
    if old.align() == new.align() {
        realloc_tiered(|| Some(b), new.align(), new.size())
    } else {
        rs_alloc::api::realloc_aligned(Some(b), new.size(), new.align())
    }
}

// SAFETY: the blocks come from the same paths as `GlobalAlloc for RsAlloc`,
// which satisfy the layout's size and alignment, are disjoint, and stay valid
// until freed: the handle has no state, so neither dropping it nor moving it
// touches a block, and every `RsAlloc` frees what any other allocated.
// Zero-sized layouts are answered here and never reach the allocator. No
// method unwinds: allocation failure is `Err`, and the allocator's own
// failure paths abort. See the module docs for the contract clause by clause.
unsafe impl Allocator for RsAlloc {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if layout.size() == 0 {
                return Ok(zero_sized(layout));
            }
            block(alloc_tiered(layout, false), layout.size())
        })
    }

    #[inline]
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if layout.size() == 0 {
                return Ok(zero_sized(layout));
            }
            block(alloc_tiered(layout, true), layout.size())
        })
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        no_unwind(|| {
            if layout.size() != 0 {
                // SAFETY: a block of a non-zero layout came from `allocate` and
                // friends, so it is a live block of this allocator, freed once.
                unsafe { GlobalAlloc::dealloc(self, ptr.as_ptr(), layout) }
            }
        })
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if old_layout.size() == 0 {
                return self.allocate(new_layout);
            }
            // SAFETY: a block of a non-zero layout is a live block of this
            // allocator, which the caller hands over for the call.
            let Some(b) = (unsafe { LiveBlock::from_raw(ptr.as_ptr()) }) else {
                return Err(AllocError);
            };
            block(global_resize(b, old_layout, new_layout), new_layout.size())
        })
    }

    #[inline]
    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if old_layout.size() == 0 {
                return self.allocate_zeroed(new_layout);
            }
            // SAFETY: `ptr` as in `grow`; what `global_resize` returns, when
            // not null, is a live block of this allocator, now the caller's.
            let grown = unsafe {
                LiveBlock::from_raw(ptr.as_ptr())
                    .and_then(|b| LiveBlock::from_raw(global_resize(b, old_layout, new_layout)))
            };
            let Some(mut grown) = grown else {
                return Err(AllocError);
            };
            grown.zero(old_layout.size(), new_layout.size());
            block(grown.into_raw(), new_layout.size())
        })
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if old_layout.size() == 0 {
                return Ok(zero_sized(new_layout));
            }
            // SAFETY: as `grow`.
            let Some(b) = (unsafe { LiveBlock::from_raw(ptr.as_ptr()) }) else {
                return Err(AllocError);
            };
            if new_layout.size() == 0 {
                b.free();
                return Ok(zero_sized(new_layout));
            }
            block(global_resize(b, old_layout, new_layout), new_layout.size())
        })
    }
}

impl Heap {
    /// `grow` and `shrink` of a held block of this heap, to a non-zero `new`
    /// size, as [`global_resize`]: up to `NATURAL_ALIGN` the size classes
    /// carry the alignment, provided a request above one word is at least
    /// two words long (the raise `Heap::alloc` applies); above it, or for a
    /// change of alignment, only the aligned path can make the block, and it
    /// keeps the block where it fits and is aligned.
    #[inline]
    fn resize(&self, b: LiveBlock, old: Layout, new: Layout) -> *mut u8 {
        let (align, size) = (new.align(), new.size());
        if old.align() == align && align <= NATURAL_ALIGN {
            let size = if align <= WORD {
                size
            } else {
                size.max(NATURAL_ALIGN)
            };
            return self.h.realloc(b, size);
        }
        self.h.realloc_aligned(b, size, align)
    }
}

// SAFETY: the blocks come from `Heap::alloc`, which satisfies the layout, and
// stay valid until they are freed or the heap is dropped; dropping is the
// allocator's destructor running, which the contract lets invalidate. `Heap`
// has no `&mut` API and is not `Clone`, so nothing else invalidates a block,
// and a block is only ever returned to the heap that made it. `Heap` is
// neither `Send` nor `Sync`, which keeps every call on the owning thread.
// Zero-sized layouts never reach the heap, and no method unwinds. See the
// module docs for the contract clause by clause.
unsafe impl Allocator for Heap {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if layout.size() == 0 {
                return Ok(zero_sized(layout));
            }
            match self.alloc(layout) {
                Some(p) => Ok(NonNull::slice_from_raw_parts(p, layout.size())),
                None => Err(AllocError),
            }
        })
    }

    #[inline]
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if layout.size() == 0 {
                return Ok(zero_sized(layout));
            }
            match self.alloc_zeroed(layout) {
                Some(p) => Ok(NonNull::slice_from_raw_parts(p, layout.size())),
                None => Err(AllocError),
            }
        })
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        no_unwind(|| {
            if layout.size() != 0 {
                // SAFETY: a block of a non-zero layout is a live block of this
                // heap, freed once.
                unsafe { self.dealloc(ptr) }
            }
        })
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if old_layout.size() == 0 {
                return self.allocate(new_layout);
            }
            // SAFETY: a block of a non-zero layout is a live block of this
            // heap, which the caller hands over for the call.
            let Some(b) = (unsafe { LiveBlock::from_raw(ptr.as_ptr()) }) else {
                return Err(AllocError);
            };
            block(self.resize(b, old_layout, new_layout), new_layout.size())
        })
    }

    #[inline]
    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if old_layout.size() == 0 {
                return self.allocate_zeroed(new_layout);
            }
            // SAFETY: `ptr` as in `grow`; what `resize` returns, when not
            // null, is a live block of this heap, now the caller's.
            let grown = unsafe {
                LiveBlock::from_raw(ptr.as_ptr())
                    .and_then(|b| LiveBlock::from_raw(self.resize(b, old_layout, new_layout)))
            };
            let Some(mut grown) = grown else {
                return Err(AllocError);
            };
            grown.zero(old_layout.size(), new_layout.size());
            block(grown.into_raw(), new_layout.size())
        })
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            if old_layout.size() == 0 {
                return Ok(zero_sized(new_layout));
            }
            // SAFETY: as `grow`.
            let Some(b) = (unsafe { LiveBlock::from_raw(ptr.as_ptr()) }) else {
                return Err(AllocError);
            };
            if new_layout.size() == 0 {
                b.free();
                return Ok(zero_sized(new_layout));
            }
            block(self.resize(b, old_layout, new_layout), new_layout.size())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::guarded;

    /// A panic inside a guarded body ends the process; it does not unwind to
    /// the caller. Run in a child, since the point is that it does not return.
    #[test]
    #[cfg_attr(miri, ignore = "spawns a process")]
    fn an_unwind_out_of_a_method_aborts() {
        const CHILD: &str = "RS_NO_UNWIND_CHILD";
        if std::env::var_os(CHILD).is_some() {
            guarded(|| panic!("deliberate: the guard must abort on this"));
        }
        let exe = std::env::current_exe().expect("the test binary's own path");
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "allocator::tests::an_unwind_out_of_a_method_aborts",
            ])
            .env(CHILD, "1")
            .output()
            .expect("spawn the child");
        assert!(
            !out.status.success(),
            "the child survived a panic in a guarded body"
        );
        // 101 is the test harness reporting a caught panic: the unwind got out.
        assert_ne!(
            out.status.code(),
            Some(101),
            "the panic unwound to the harness instead of aborting"
        );
    }

    /// A debug build keeps the guard: there a `debug_assert!` can panic, and
    /// the scan proves only release builds. Checked when the tests compile.
    const _: () = assert!(!(cfg!(debug_assertions) && rs_alloc::NO_UNWIND_PROVEN));
}
