//! A page's local free lists (`page->free`, `page->local_free`) and the
//! link word they are made of: the first word of a free block holds the
//! next block, encoded with the page's [`PageKey`] under
//! `MI_ENCODE_FREELIST` (`mi_block_set_next`, `mi_block_next`).
//!
//! The encoding arithmetic is safe and lives in [`crate::page`]. What is
//! left here is what no type outside this module can carry: that a block is
//! owned ([`FreeBlock`]), and that a page's lists are chains of owned blocks
//! linked with that page's key ([`PageLists`]). Both are established once,
//! by an `unsafe` constructor; every list operation on them is safe.
//!
//! The heap's delayed list and the cross-thread push are in the sibling
//! [`super::remote`]: a remote freer writes a block's link through
//! [`FreeBlock::set_link`], and the owner takes the chain in
//! [`PageLists::collect`].

use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering;

use super::remote::ThreadFreeWord;
use crate::free::{double_free_abort, double_free_detected};
use crate::page::{Block, Page, PageKey, ThreadFree, corrupted_free_list, corrupted_local_free};
use crate::types::{KEYS, MI_ENCODE_FREELIST};

/// A block its holder owns: nothing else reads or writes it, and no list
/// holds it. Not `Copy`: linking it hands it to the list. Made outside this
/// module only by [`FreeBlock::from_raw`]; inside `raw`, from a block a
/// list gives up.
pub struct FreeBlock(pub(super) NonNull<Block>);

impl FreeBlock {
    /// Take ownership of the block at `b`.
    ///
    /// # Safety
    /// `b` is the start of a block of a live page, at least a word long and
    /// word-aligned, that the calling thread owns from now on: an allocated
    /// block it is freeing, which it no longer uses, or one a list hands
    /// over. No list holds it and nothing else accesses it while the token
    /// lives.
    #[inline(always)]
    pub unsafe fn from_raw(b: NonNull<Block>) -> FreeBlock {
        FreeBlock(b)
    }

    /// The block's address.
    #[inline(always)]
    pub fn as_ptr(&self) -> *mut Block {
        self.0.as_ptr()
    }

    /// The first word, as stored: a link, or the caller's data in a block
    /// being freed.
    #[inline(always)]
    pub fn word(&self) -> *mut Block {
        // SAFETY: the block is owned, mapped and word-aligned (`from_raw`).
        unsafe { (*self.0.as_ptr()).next }
    }

    /// Make the first word the link to `next`, encoded with `key`.
    #[inline(always)]
    pub fn set_link(&mut self, key: PageKey, next: *mut Block) {
        self.set_word(key.encode(next));
    }

    /// Store `w` as the first word.
    #[inline(always)]
    pub fn set_word(&mut self, w: *mut Block) {
        // SAFETY: as `word`; the block is ours to write.
        unsafe { (*self.0.as_ptr()).next = w };
    }

    /// Give the block up, as a raw pointer.
    #[inline(always)]
    pub fn into_raw(self) -> *mut Block {
        self.0.as_ptr()
    }
}

/// The owner's view of one page's local lists and the counters that go with
/// them. Every block on `free` and `local_free` is owned by the list, and
/// each link decodes with the page's key to the next block of the page or
/// to null; carving moves blocks from never-used capacity onto `free`.
///
/// One word, so that the out-of-line operations take it in a register; the
/// fields are reached through [`Fields`], field references and not a
/// `&mut Page`, since other threads may use the page's atomic fields
/// meanwhile.
pub struct PageLists<'a> {
    page: *mut Page,
    _fields: PhantomData<&'a mut Page>,
}

impl<'a> PageLists<'a> {
    /// The view of `page`'s lists.
    ///
    /// # Safety
    /// `page` is a live page, not the empty sentinel, and the calling thread
    /// may use its owner-only fields: it owns the page, or abandons,
    /// reclaims or visits it under the lock that excludes the owner. For
    /// `'a` those fields are used only through this view. The page's lists
    /// hold the list invariant: `free` and `local_free` are disjoint
    /// null-terminated chains of free blocks of the page, each link encoded
    /// with [`PageKey::of`] the page, and the blocks belong to the lists;
    /// the block part of `xthread_free` is null or such a chain, pushed by
    /// the blocks' freers and not written again below its head. Its first
    /// `reserved` blocks of `block_size` bytes from `area` are committed,
    /// `capacity <= reserved`, and no block from `capacity` on was handed
    /// out.
    #[inline(always)]
    pub unsafe fn of(page: *mut Page) -> PageLists<'a> {
        // A live page (contract).
        if let Some(p) = NonNull::new(page) {
            crate::page::debug_validate_page(
                crate::raw::page::PageRef::in_region(p),
                "PageLists::of",
            );
        }
        PageLists {
            page,
            _fields: PhantomData,
        }
    }

    /// A shorter-lived view of the same lists, which can be passed by value.
    #[inline(always)]
    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "the `&mut` keeps the two views from being used together"
    )]
    pub fn reborrow(&mut self) -> PageLists<'_> {
        PageLists {
            page: self.page,
            _fields: PhantomData,
        }
    }

    /// The fields, as references to each.
    #[inline(always)]
    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "the `&mut` makes the field references exclusive"
    )]
    fn fields(&mut self) -> Fields<'_> {
        let page = self.page;
        // SAFETY: the page is live and its owner-only fields are this view's
        // (`of`); `&mut self` makes the references exclusive among the
        // view's users. A field reference covers that field only, so the
        // atomic fields stay usable by other threads.
        unsafe {
            Fields {
                page,
                free: &mut (*page).free,
                local_free: &mut (*page).local_free,
                used: &mut (*page).used,
                capacity: &mut (*page).capacity,
                free_is_zero: &mut (*page).free_is_zero,
                xthread_free: &(*page).xthread_free,
                keys: &(*page).keys,
                area: &(*page).area,
                reserved: &(*page).reserved,
                block_size: &(*page).block_size,
            }
        }
    }

    /// Blocks of never-used capacity left.
    #[inline(always)]
    pub fn uncarved(&mut self) -> usize {
        let f = self.fields();
        (*f.reserved).saturating_sub(*f.capacity) as usize
    }

    /// Whether every block of the page is free, as the owner sees it:
    /// remote frees count only after a [`collect`](Self::collect).
    #[inline(always)]
    pub fn all_free(&mut self) -> bool {
        *self.fields().used == 0
    }

    /// The block size.
    #[inline(always)]
    pub fn block_size(&mut self) -> usize {
        *self.fields().block_size
    }

    /// Pop a block off `free`, counting it used (`_mi_page_malloc`'s pop).
    #[inline(always)]
    pub fn pop(&mut self) -> Option<FreeBlock> {
        let f = self.fields();
        let head = NonNull::new(*f.free)?;
        *f.free = f.next_of(head);
        *f.used += 1;
        // `head` was the list's and is off it now.
        Some(FreeBlock(head))
    }

    /// Push `b` on `local_free` and count it freed; `used` before the
    /// decrement, 0 on a double free the caller aborts on.
    #[inline(always)]
    pub fn push_local(&mut self, mut b: FreeBlock) -> u32 {
        let f = self.fields();
        b.set_link(f.key(), *f.local_free);
        *f.local_free = b.into_raw();
        let was = *f.used;
        *f.used = was.wrapping_sub(1);
        was
    }

    /// `mi_check_is_double_freex`: walk the page's three lists for `b`,
    /// and abort ([`double_free_detected`]) if one holds it.
    #[inline(always)]
    pub fn abort_if_listed(&mut self, b: &FreeBlock) {
        self.reborrow().abort_if_listed_at(b.as_ptr());
    }

    #[cold]
    #[inline(never)]
    fn abort_if_listed_at(mut self, b: *const Block) {
        let f = self.fields();
        if f.chain_holds(*f.free, b)
            || f.chain_holds(*f.local_free, b)
            || f.chain_holds(f.thread_free_head(), b)
        {
            double_free_detected();
        }
    }

    /// Set bit `i` of `map` (bit `i % 64` of word `i / 64`) for every
    /// block `i` of the page on one of its three lists, the thread-free one
    /// as of one snapshot of its head (a heap visit). A link that does not
    /// resolve to a block below `capacity` of this page (a corrupt list) or
    /// past `map` is skipped. Nothing else runs during the walk: no other
    /// view of the page can change a list under it.
    pub fn mark_free(&mut self, map: &mut [u64]) {
        let fl = self.fields();
        let area = fl.area.addr();
        let bsize = *fl.block_size;
        // The block size of a large or huge page is not a bin's, so
        // `exact_div_by_block_size` does not apply, but such a page holds
        // exactly one block, at offset 0.
        let single = *fl.reserved == 1;
        let cap = *fl.capacity as usize;
        for mut b in [*fl.free, *fl.local_free, fl.thread_free_head()] {
            while let Some(at) = NonNull::new(b) {
                let addr = at.as_ptr().addr();
                if addr >= area {
                    // A block START: the offset is an exact multiple of
                    // `bsize`, so the cheaper inverse applies; the bound
                    // below catches a corrupt link either way.
                    let off = if single {
                        0
                    } else {
                        crate::page_queue::exact_div_by_block_size(addr - area, bsize)
                    };
                    if off < cap
                        && let Some(w) = map.get_mut(off / 64)
                    {
                        *w |= 1 << (off % 64);
                    }
                }
                b = fl.next_of(at);
            }
        }
    }

    /// `_mi_page_free_collect`: collect the thread-free chain into
    /// `local_free`, and `local_free` into `free` when that is empty (or,
    /// under `force`, in front of it).
    ///
    /// The forced append walks `local_free` to its tail. A local double free
    /// that no check caught (a build without `MI_CHECK_DOUBLE_FREE`) leaves
    /// a cycle there, which upstream walks forever; here a walk longer than
    /// the page's `capacity` is reported as `EFAULT` and aborts.
    pub fn collect(&mut self, force: bool) {
        let mut f = self.fields();
        // Quick test to avoid an atomic operation.
        if force || f.xthread_free.load(Ordering::Relaxed).block() != 0 {
            f.thread_free_collect();
        }
        let Some(local) = NonNull::new(*f.local_free) else {
            return;
        };
        if f.free.is_null() {
            *f.free = local.as_ptr();
        } else if force {
            // Append: linear, only on shutdown. The list holds at most the
            // page's blocks, so a longer walk is on a cycle.
            let max_count = *f.capacity;
            let mut tail = local;
            let mut count = 1u32;
            while let Some(next) = NonNull::new(f.next_of(tail)) {
                if count >= max_count {
                    corrupted_local_free();
                }
                tail = next;
                count += 1;
            }
            // `tail` is the last block of `local_free`, which moves whole
            // onto `free` below.
            let mut tail = FreeBlock(tail);
            tail.set_link(f.key(), *f.free);
            *f.free = local.as_ptr();
        } else {
            return;
        }
        *f.local_free = ptr::null_mut();
        *f.free_is_zero = false;
    }

    /// `mi_page_free_list_extend`: carve `extend` blocks and prepend them
    /// to `free` in address order.
    #[inline(never)]
    pub fn extend_in_order(mut self, extend: usize) {
        let mut f = self.fields();
        let (start, extend) = f.carve(extend);
        if extend == 0 {
            return;
        }
        let bsize = *f.block_size;
        let key = f.key();
        // SAFETY: `carve` took `[start, start + extend * bsize)` off the
        // never-used capacity: committed blocks of the page, each linked
        // here once and owned by `free` from the store below.
        unsafe {
            let last = start.add((extend - 1) * bsize);
            let mut block = start;
            while block < last {
                let next = block.add(bsize);
                (*block.cast::<Block>()).next = key.encode(next.cast());
                block = next;
            }
            (*last.cast::<Block>()).next = key.encode(*f.free);
        }
        *f.free = start.cast();
    }

    /// `mi_page_free_list_extend_secure`: carve `extend` blocks, split
    /// them into up to 64 runs and thread `free` through them in an order
    /// drawn from `r`, so that the allocation order of a fresh page is not
    /// its address order. `extend` is at least 2.
    #[cold]
    #[inline(never)]
    pub fn extend_shuffled(mut self, extend: usize, r: usize) {
        const MAX_SLICE_SHIFT: usize = 6;
        const MAX_SLICES: usize = 1 << MAX_SLICE_SHIFT;
        let mut f = self.fields();
        let (first, extend) = f.carve(extend);
        if extend == 0 {
            return;
        }
        let bsize = *f.block_size;
        let key = f.key();
        let mut shift = MAX_SLICE_SHIFT;
        while extend >> shift == 0 {
            shift -= 1;
        }
        let slice_count = 1usize << shift;
        let slice_extend = extend >> shift;
        // SAFETY: `carve` took `[first, first + extend * bsize)` off the
        // never-used capacity; the runs partition it and each block leaves
        // its run once (`counts`), so each is linked once, and the chain is
        // owned by `free` from the store below.
        unsafe {
            let mut blocks = [ptr::null_mut::<u8>(); MAX_SLICES];
            let mut counts = [0usize; MAX_SLICES];
            for i in 0..slice_count {
                blocks[i] = first.add(i * slice_extend * bsize);
                counts[i] = slice_extend;
            }
            counts[slice_count - 1] += extend & (slice_count - 1);
            let mut current = r & (slice_count - 1);
            counts[current] -= 1;
            let free_start = blocks[current];
            let mut rnd = crate::random::random_shuffle(r | 1);
            for i in 1..extend {
                let round = i % size_of::<usize>();
                if round == 0 {
                    rnd = crate::random::random_shuffle(rnd);
                }
                let mut next = (rnd >> (8 * round)) & (slice_count - 1);
                while counts[next] == 0 {
                    next += 1;
                    if next == slice_count {
                        next = 0;
                    }
                }
                counts[next] -= 1;
                let block = blocks[current];
                blocks[current] = block.add(bsize);
                (*block.cast::<Block>()).next = key.encode(blocks[next].cast());
                current = next;
            }
            (*blocks[current].cast::<Block>()).next = key.encode(*f.free);
            *f.free = free_start.cast();
        }
    }
}

/// A [`PageLists`]' fields, borrowed for one operation.
struct Fields<'f> {
    /// The page, for its key and the provenance of the thread-free chain.
    page: *mut Page,
    free: &'f mut *mut Block,
    local_free: &'f mut *mut Block,
    used: &'f mut u32,
    capacity: &'f mut u32,
    free_is_zero: &'f mut bool,
    xthread_free: &'f ThreadFreeWord,
    keys: &'f [usize; KEYS],
    area: &'f *mut u8,
    reserved: &'f u32,
    block_size: &'f usize,
}

impl Fields<'_> {
    #[inline(always)]
    fn key(&self) -> PageKey {
        PageKey::of(self.page, *self.keys)
    }

    /// Whether `q` lies in the page's blocks (`mi_is_in_same_page`).
    #[inline(always)]
    fn in_page(&self, q: usize) -> bool {
        q.wrapping_sub(self.area.addr()) < (*self.reserved as usize).wrapping_mul(*self.block_size)
    }

    /// The successor of `b` on the list that holds it (`mi_block_next`).
    /// Under `MI_ENCODE_FREELIST` a link that decodes outside the page is
    /// reported as `EFAULT` and read as the end of the list.
    #[inline(always)]
    fn next_of(&self, b: NonNull<Block>) -> *mut Block {
        // SAFETY: every caller passes a block on `free`, `local_free` or
        // below a thread-free head: a free block of the page, mapped, whose
        // link is not written while the view lives (type invariant).
        let link = unsafe { (*b.as_ptr()).next };
        if !MI_ENCODE_FREELIST {
            return link;
        }
        let next = self.key().decode(link);
        if !next.is_null() && !self.in_page(next.addr()) {
            corrupted_free_list();
            return ptr::null_mut();
        }
        next
    }

    /// The head of the thread-free chain, with the page's provenance.
    #[inline(always)]
    fn thread_free_head(&self) -> *mut Block {
        let tf = self.xthread_free.load(Ordering::Acquire);
        crate::ptr_with_addr(self.page.cast::<Block>(), tf.block())
    }

    /// Whether `list`'s chain holds `b`, walking at most `capacity + 1`
    /// links: a double free can leave a cycle (`mi_list_contains`). A walk
    /// cut short is reported as `EFAULT`.
    fn chain_holds(&self, mut list: *mut Block, b: *const Block) -> bool {
        let max_count = *self.capacity as usize;
        let mut count = 0;
        while let Some(at) = NonNull::new(list)
            && count <= max_count
        {
            if ptr::eq(at.as_ptr(), b) {
                return true;
            }
            list = self.next_of(at);
            count += 1;
        }
        if count > max_count {
            crate::options::error_deferred(
                crate::prim::EFAULT,
                "corrupted free list (possibly due to a double free)\n",
            );
        }
        false
    }

    /// `_mi_page_thread_free_collect`: take the thread-free chain, flag
    /// kept, and put it in front of `local_free`. A chain longer than the
    /// blocks in use is a cross-thread double free (the chain is then
    /// cyclic) or corrupted metadata, and aborts.
    fn thread_free_collect(&mut self) {
        let xtf = self.xthread_free.word();
        let mut tfree = ThreadFree(xtf.load(Ordering::Relaxed));
        let head = loop {
            match xtf.compare_exchange_weak(
                tfree.0,
                tfree.set_block(0).0,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break crate::ptr_with_addr(self.page.cast::<Block>(), tfree.block()),
                Err(cur) => tfree = ThreadFree(cur),
            }
        };
        let Some(head) = NonNull::new(head) else {
            return;
        };
        // Find the tail, counting.
        let used = *self.used;
        let mut tail = head;
        let mut count = 1u32;
        loop {
            if count > used {
                double_free_abort();
            }
            let Some(next) = NonNull::new(self.next_of(tail)) else {
                break;
            };
            tail = next;
            count += 1;
        }
        // The exchange took the chain off the page: its blocks are the
        // owner's now, and `tail` is its last.
        let mut tail = FreeBlock(tail);
        tail.set_link(self.key(), *self.local_free);
        *self.local_free = head.as_ptr();
        *self.used = used - count;
    }

    /// The next `extend` blocks of never-used capacity, at most what is
    /// left, taken off it: their first address, and the count.
    #[inline(always)]
    fn carve(&mut self, extend: usize) -> (*mut u8, usize) {
        let extend = extend.min((*self.reserved).saturating_sub(*self.capacity) as usize);
        let cap = *self.capacity as usize;
        *self.capacity = (cap + extend) as u32;
        (self.area.wrapping_add(cap * *self.block_size), extend)
    }
}
