//! The cross-thread side of a page and of a heap: the words a thread that
//! does not own a page may touch, and the publication of a block it frees
//! (`mi_free_block_delayed_mt`). `tests/loom_xthread.rs` models the
//! protocol; the orderings here are the model's.
//!
//! - [`ThreadFreeWord`] (`page->xthread_free`): one CAS word, the head of
//!   the page's thread-free chain with the 2-bit [`Delayed`] state.
//! - [`HeapLink`] (`page->xheap`): the owning heap's [`DelayedList`], or
//!   null.
//! - [`DelayedList`] (`heap->thread_delayed_free`): a Treiber stack of
//!   blocks freed by other threads, linked with the heap's keys.
//! - [`RemoteFree`]: a block being freed by a thread that does not own its
//!   page, and the right to publish it. Publishing consumes it: the block
//!   goes to the page's chain, or, when the CAS claimed `DelayedFreeing`,
//!   to the heap's list under a [`Publishing`] permission, which the reset
//!   of `DelayedFreeing` consumes in turn.
//!
//! What the types carry: a [`ThreadFreeWord`] chain holds only blocks of
//! its page pushed by their freers; a [`DelayedList`] holds only blocks of
//! pages of its heap pushed by [`RemoteFree`] or put back by
//! [`DelayedList::drain`], linked with the list's key. A link names a live
//! list or nothing: only [`PageRef::rehome`](super::page::PageRef::rehome)
//! changes it, and it waits out the readers of the list it replaces.

use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use super::block::FreeBlock;
use crate::free::double_free_abort;
use crate::page::{
    Block, Delayed, LINK_ALIGN_MASK, Page, PageKey, ThreadFree, corrupt_free_list_abort,
    link_decode, link_encode,
};
use crate::types::{KEYS, MI_ENCODE_FREELIST};

/// `page->xthread_free`, a [`ThreadFree`]: the head of the chain of blocks
/// other threads freed into the page, with the page's [`Delayed`] state in
/// the two low bits. Head and state change together, in one CAS.
///
/// The state operations are safe: none writes the chain, and every state
/// is sound for a remote freer, since a [`HeapLink`] names a live list or
/// nothing. Only this module and the owner's view in [`super::block`]
/// reach the word itself.
#[repr(transparent)]
pub struct ThreadFreeWord(AtomicUsize);

impl ThreadFreeWord {
    /// Empty, `UseDelayedFree`.
    pub(crate) const fn new() -> ThreadFreeWord {
        ThreadFreeWord(AtomicUsize::new(0))
    }

    /// The word.
    #[inline(always)]
    pub(crate) fn load(&self, order: Ordering) -> ThreadFree {
        ThreadFree(self.0.load(order))
    }

    /// Empty, `UseDelayedFree`: the word of a page that starts over. A chain
    /// still on it is dropped (its blocks stay counted, a leak). Release:
    /// pairs with the acquire of the next owner's first state change.
    #[inline]
    pub(crate) fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }

    /// The word, for the owner's collect ([`super::block`]) and the push.
    #[inline(always)]
    pub(super) fn word(&self) -> &AtomicUsize {
        &self.0
    }

    /// A read-modify-write that changes nothing (`page_set_heap`'s): a
    /// thread that claims `DelayedFreeing` after it reads the heap stored
    /// before it.
    #[inline]
    pub(crate) fn touch(&self) {
        self.0.fetch_or(0, Ordering::AcqRel);
    }

    /// `_mi_page_use_delayed_free`: set the state to `delay`, waiting out a
    /// `DelayedFreeing` in progress. `NeverDelayedFree` stays unless
    /// `override_never`.
    pub(crate) fn use_delayed_free(&self, delay: Delayed, override_never: bool) {
        while !self.try_use_delayed_free(delay, override_never) {
            core::hint::spin_loop();
        }
    }

    /// `_mi_page_try_use_delayed_free`: as [`use_delayed_free`](Self::use_delayed_free),
    /// giving up (false) after four tries that found `DelayedFreeing`.
    pub(crate) fn try_use_delayed_free(&self, delay: Delayed, override_never: bool) -> bool {
        let xtf = &self.0;
        let mut yield_count = 0;
        loop {
            // Acquire: the loop can end without a CAS.
            let tfree = ThreadFree(xtf.load(Ordering::Acquire));
            let old_delay = tfree.delayed();
            if old_delay == Delayed::DelayedFreeing {
                if yield_count >= 4 {
                    return false;
                }
                yield_count += 1;
                core::hint::spin_loop();
                continue;
            }
            if delay == old_delay || (!override_never && old_delay == Delayed::NeverDelayedFree) {
                return true;
            }
            if xtf
                .compare_exchange_weak(
                    tfree.0,
                    tfree.set_delayed(delay).0,
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return true;
            }
        }
    }
}

impl Default for ThreadFreeWord {
    fn default() -> Self {
        Self::new()
    }
}

/// `page->xheap`: the owning heap's [`DelayedList`] (the address of its
/// `HeapBox`), null while the page has no heap.
///
/// A pointer and not an address, so that a remote freer reaches the list
/// with the provenance the owner stored and no integer round trip.
#[repr(transparent)]
pub struct HeapLink(AtomicPtr<DelayedList>);

impl HeapLink {
    /// No heap.
    pub(crate) const fn new() -> HeapLink {
        HeapLink(AtomicPtr::new(ptr::null_mut()))
    }

    /// The list named.
    #[inline(always)]
    pub(crate) fn load(&self, order: Ordering) -> *const DelayedList {
        self.0.load(order)
    }

    /// Name the delayed list of `heap`. Release: a thread that reads it
    /// sees the heap set up.
    ///
    /// A remote freer dereferences the list it reads here, so the list must
    /// outlive the link and every `DelayedFreeing` that read it. The one
    /// caller, [`PageRef::rehome`](super::page::PageRef::rehome), waits out
    /// every `DelayedFreeing` that read the list it replaces before it
    /// returns, and a box is freed only when no page names it
    /// (`init::heap_free`).
    #[inline(always)]
    pub(in crate::raw) fn set_heap(&self, heap: &crate::heap::Heap) {
        self.0.store(heap.delayed.cast_mut(), Ordering::Release);
    }

    /// Name no heap: [`PageRef::rehome`](super::page::PageRef::rehome) and
    /// a page's scrub.
    #[inline(always)]
    pub(in crate::raw) fn clear(&self) {
        self.0.store(ptr::null_mut(), Ordering::Release);
    }
}

impl Default for HeapLink {
    fn default() -> Self {
        Self::new()
    }
}

/// The encoding of a heap's delayed list: the list's address as null, and
/// `heap->keys`. Distinct from [`PageKey`], so that a delayed link is never
/// decoded with a page's keys.
#[derive(Clone, Copy)]
struct HeapKey {
    null: usize,
    keys: [usize; 2],
}

/// A heap's cross-thread delayed-free list. Lives inside the owner's
/// `HeapBox`; pages carry its address in `xheap` ([`HeapLink`]) so remote
/// threads can reach it without knowing the heap type. Treiber push, owner
/// swap-drain.
///
/// Under `MI_ENCODE_FREELIST` the links are encoded with the heap's own
/// keys, as upstream encodes `thread_delayed_free` with `heap->keys`
/// (`mi_block_set_nextx`, the list's address standing for the heap as the
/// encoded null); the head is plain. A link keeps its successor's
/// provenance: two consecutive blocks can belong to different reservations.
///
/// Every block on the list was pushed by a [`RemoteFree`] of a page whose
/// link named this list, or put back by [`drain`](Self::drain), and is
/// owned by the list.
pub struct DelayedList {
    /// Untagged head.
    head: AtomicPtr<Block>,
    /// `heap->keys`: set by [`reset`](Self::reset) when the heap box is
    /// written, then fixed. Atomics only because remote pushers read them.
    keys: [AtomicUsize; KEYS],
}

impl DelayedList {
    /// Const-init empty list.
    pub(crate) const fn new() -> DelayedList {
        DelayedList {
            head: AtomicPtr::new(ptr::null_mut()),
            keys: [const { AtomicUsize::new(0) }; KEYS],
        }
    }

    /// Empty the list, keyed with `keys` from now on. Blocks still listed
    /// are dropped (a leak): the keys of their links change.
    pub(crate) fn reset(&mut self, keys: [usize; KEYS]) {
        *self.head.get_mut() = ptr::null_mut();
        for (k, v) in self.keys.iter_mut().zip(keys) {
            *k.get_mut() = v;
        }
    }

    /// Drop every block listed (`mi_heap_destroy`, whose pages go with
    /// them). Release: publishes nothing; no other thread reads the list
    /// then.
    #[inline]
    pub(crate) fn forget(&self) {
        self.head.store(ptr::null_mut(), Ordering::Release);
    }

    /// The list's key: its address, and `heap->keys` (zero where the build
    /// has none).
    #[inline(always)]
    fn key(&self) -> HeapKey {
        let k = |i: usize| self.keys.get(i).map_or(0, |k| k.load(Ordering::Relaxed));
        HeapKey {
            null: ptr::from_ref(self).addr(),
            keys: [k(0), k(1)],
        }
    }

    /// `next` encoded as a link of this list, for tests that forge one.
    #[cfg(feature = "__testing")]
    pub fn encode(&self, next: *mut Block) -> *mut Block {
        let key = self.key();
        link_encode(key.null, next, key.keys)
    }

    /// [`drain`](Self::drain), for tests.
    #[cfg(feature = "__testing")]
    pub fn drain_for_test(&self, free: impl FnMut(FreeBlock) -> Result<(), FreeBlock>) -> bool {
        self.drain(free)
    }

    /// Push `b`. Under `check`, a block that is already the head is being
    /// freed a second time and aborts (an rs_alloc check upstream does not
    /// make).
    #[inline(always)]
    fn push(&self, mut b: FreeBlock, check: bool) {
        let block = b.as_ptr();
        let mut dfree = self.head.load(Ordering::Relaxed);
        loop {
            if check && dfree == block {
                double_free_abort();
            }
            let key = self.key();
            b.set_word(link_encode(key.null, dfree, key.keys));
            // Release: the link written above is the drainer's to read.
            match self.head.compare_exchange_weak(
                dfree,
                block,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => dfree = cur,
            }
        }
    }

    /// The successor of `b` on this list, null at the tail. Under
    /// `MI_ENCODE_FREELIST` a decoded link that is misaligned or outside
    /// every segment aborts: an overwritten link decodes to noise.
    #[inline]
    fn next_of(&self, b: &FreeBlock) -> *mut Block {
        let key = self.key();
        let next = link_decode(key.null, b.word(), key.keys);
        if MI_ENCODE_FREELIST
            && !next.is_null()
            && (next.addr() & LINK_ALIGN_MASK != 0
                || !crate::segment_map::contains(next.cast_const().cast()))
        {
            corrupt_free_list_abort();
        }
        next
    }

    /// `_mi_heap_delayed_free_partial`'s walk: take the whole list, and
    /// hand each block to `free`; a block it gives back goes back on the
    /// list. False when one was given back.
    #[inline(always)]
    pub(crate) fn drain(&self, mut free: impl FnMut(FreeBlock) -> Result<(), FreeBlock>) -> bool {
        // Take over the list (no atomic exchange since it is often empty).
        // Acquire: pairs with the pushes' release, for their links.
        let mut head = self.head.load(Ordering::Relaxed);
        while !head.is_null() {
            match self.head.compare_exchange_weak(
                head,
                ptr::null_mut(),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => head = cur,
            }
        }
        let mut all_freed = true;
        let mut block = head;
        while let Some(at) = NonNull::new(block) {
            // The exchange took the chain off the list: its blocks are ours.
            let b = FreeBlock(at);
            // Read before `free`, which may reuse the block.
            block = self.next_of(&b);
            if let Err(b) = free(b) {
                all_freed = false;
                self.push(b, false);
            }
        }
        all_freed
    }
}

impl Default for DelayedList {
    fn default() -> Self {
        Self::new()
    }
}

/// The page of a [`RemoteFree`] or a [`Publishing`]: live while either
/// exists. Reached only through the fields a thread that does not own the
/// page may use: the two atomic words, and the keys, fixed while the page
/// has a live block.
struct RemotePage(*mut Page);

/// [`RemotePage`]'s fields, as references to each.
struct Shared<'a> {
    page: *const Page,
    xthread_free: &'a ThreadFreeWord,
    xheap: &'a HeapLink,
    keys: &'a [usize; KEYS],
}

impl RemotePage {
    #[inline(always)]
    fn shared(&self) -> Shared<'_> {
        let page = self.0;
        // SAFETY: the page is live while its holder exists ([`RemoteFree::new`],
        // [`Publishing`]). The references cover the atomic words and the
        // keys only, which the owner does not write while the page has a
        // live block; its other fields stay the owner's.
        unsafe {
            Shared {
                page,
                xthread_free: &(*page).xthread_free,
                xheap: &(*page).xheap,
                keys: &(*page).keys,
            }
        }
    }
}

impl Shared<'_> {
    #[inline(always)]
    fn key(&self) -> PageKey {
        PageKey::of(self.page, *self.keys)
    }
}

/// A block being freed by a thread that does not own its page, and the
/// right to publish it to the owner (`mi_free_block_mt`'s tail). The block
/// stays counted in its page's `used` until the owner collects it, so the
/// page lives while this does.
pub struct RemoteFree {
    page: RemotePage,
    block: FreeBlock,
}

impl RemoteFree {
    /// Take the block at `block`, of `page`, for publication.
    ///
    /// # Safety
    /// `page` is a live page other than the empty sentinel, owned by another
    /// thread or by none; `block` the start of an allocated block of it, at
    /// least a word long, that the caller frees and no longer uses (the
    /// contract of [`FreeBlock::from_raw`]).
    #[inline(always)]
    pub(crate) unsafe fn new(page: *mut Page, block: NonNull<Block>) -> RemoteFree {
        RemoteFree {
            page: RemotePage(page),
            block: FreeBlock(block),
        }
    }

    /// `mi_free_block_delayed_mt`: push the block on its page's thread-free
    /// chain, or on the owning heap's delayed list when this is the first
    /// such free into the page. The owner collects it in
    /// `Heap::free_delayed_block`.
    ///
    /// A block that is already the head of the list it joins is being freed
    /// a second time and aborts (an rs_alloc check upstream does not make).
    #[inline(always)]
    pub(crate) fn publish(self) {
        // Unreachable on a single-context build (`free::free` folds every
        // free to local there); if it runs anyway, the single-thread
        // assertion the target made was false.
        if crate::ONE_THREAD {
            unreachable!("a cross-thread free on a build that asserted a single thread");
        }
        if let Some(p) = self.push() {
            p.finish();
        }
    }

    /// The CAS of `mi_free_block_delayed_mt`: push on the page's chain, or
    /// claim `DelayedFreeing`, which returns the permission to publish on
    /// the heap's list.
    #[inline(always)]
    fn push(self) -> Option<Publishing> {
        let RemoteFree { page, mut block } = self;
        let s = page.shared();
        let xtf = s.xthread_free.word();
        let mut tfree = ThreadFree(xtf.load(Ordering::Relaxed));
        loop {
            let use_delayed = tfree.delayed() == Delayed::UseDelayedFree;
            let tfreex = if use_delayed {
                tfree.set_delayed(Delayed::DelayedFreeing)
            } else {
                let at = block.as_ptr();
                if tfree.block() == at.addr() {
                    double_free_abort();
                }
                // The old head is a block of the same page, so of the same
                // reservation: `at`'s provenance covers it.
                block.set_link(s.key(), crate::ptr_with_addr(at, tfree.block()));
                tfree.set_block(at.addr())
            };
            // Acquire as well as upstream's release: a claim of
            // `DelayedFreeing` must see the heap the owner set before its
            // last write to this word (`page_set_heap`). Release: the
            // link written above is the collector's to read.
            match xtf.compare_exchange_weak(tfree.0, tfreex.0, Ordering::AcqRel, Ordering::Relaxed)
            {
                // The block is the chain's now, or the claim's.
                Ok(_) => return use_delayed.then_some(Publishing { page, block }),
                Err(cur) => tfree = ThreadFree(cur),
            }
        }
    }
}

/// The page is in `DelayedFreeing`, claimed by this thread, for this block:
/// the owner waits it out before its heap goes away and before the page is
/// freed, so both stay live until [`finish`](Self::finish) resets it.
#[must_use = "the page stays in `DelayedFreeing`, and its owner waits on it"]
struct Publishing {
    page: RemotePage,
    block: FreeBlock,
}

impl Publishing {
    /// Push the block on the owning heap's delayed list, then reset
    /// `DelayedFreeing` to `NoDelayedFree`, which ends the permission.
    #[inline(always)]
    fn finish(self) {
        let Publishing { page, block } = self;
        let s = page.shared();
        // Acquire: pairs with `HeapLink::set_heap`.
        let dl = s.xheap.load(Ordering::Acquire);
        debug_assert!(!dl.is_null(), "delayed free into a page without a heap");
        // SAFETY: the link names a live list or nothing (`HeapLink::set_heap`),
        // read racily, which is sound while `DelayedFreeing` is set: the
        // owner waits it out before the heap goes away (heap delete and
        // abandonment).
        if let Some(dl) = unsafe { dl.as_ref() } {
            dl.push(block, true);
        }
        // Reset the `DelayedFreeing` state. Release: the push above happens
        // before the owner's next state change, which acquires.
        let xtf = s.xthread_free.word();
        let mut tfree = ThreadFree(xtf.load(Ordering::Relaxed));
        loop {
            debug_assert_eq!(tfree.delayed(), Delayed::DelayedFreeing);
            let tfreex = tfree.set_delayed(Delayed::NoDelayedFree);
            match xtf.compare_exchange_weak(tfree.0, tfreex.0, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(cur) => tfree = ThreadFree(cur),
            }
        }
    }
}
