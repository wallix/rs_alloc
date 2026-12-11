//! The bytes of an allocated block: its padding (`mi_padding_t`, the
//! canary then the delta, in the last [`PADDING_SIZE`] bytes of the block),
//! the padding-check fill before it and the debug fills.
//!
//! What the padding check reads and the fills write is decided in
//! [`crate::page`]; here is only what no type outside this module can carry:
//! that the block's bytes are the holder's, how far they reach and which of
//! them are written ([`BlockBytes`]), or, for a reader that does not hold the
//! block, that its padding is written and stays so while it lives
//! ([`PaddingView`]). Every access through a view is bounded by the block
//! size, and none forms a reference to the block's bytes: a view reads and
//! writes in place.

use core::ptr::{self, NonNull};

use crate::page::{Page, key_pair, ptr_encode_canary};
use crate::segment::{SegmentKind, ptr_segment};
use crate::types::{MAX_ALIGN_SIZE, MI_DEBUG_FILL, MI_PADDING, MI_PADDING_CHECK, PADDING_SIZE};

/// The padding of a live block, read by a thread that has its pointer but
/// does not hold it (`mi_usable_size`): any number of such views may read
/// it at once. The block's start, its size and the canary its page's keys
/// give it. Not `Copy`, not `Send`.
pub struct PaddingView {
    block: NonNull<u8>,
    size: usize,
    canary: u32,
}

impl PaddingView {
    /// The view of the padding of the block at `block`.
    ///
    /// # Safety
    /// `block` is the start of a block of the live page `page`, handed out by
    /// [`crate::raw::page::DirectView::malloc_zero`] and not freed while the view lives.
    /// Its padding is written (under [`MI_PADDING`]), and only the block's
    /// holder writes it, by a resize or a free, which the caller does not
    /// race with.
    #[inline(always)]
    pub unsafe fn of(page: *const Page, block: *mut u8) -> PaddingView {
        // SAFETY: per contract; a page's block size and keys are fixed while
        // a block of it lives.
        unsafe {
            PaddingView {
                block: NonNull::new_unchecked(block),
                size: (*page).block_size,
                canary: if MI_PADDING {
                    ptr_encode_canary(page.addr(), block.addr(), key_pair((*page).keys))
                } else {
                    0
                },
            }
        }
    }

    /// `mi_page_usable_block_size`: the bytes before the padding.
    #[inline(always)]
    pub fn usable(&self) -> usize {
        self.size - PADDING_SIZE
    }

    /// The canary the block's padding holds when intact
    /// (`mi_ptr_encode_canary` of its address); 0 without [`MI_PADDING`].
    #[inline(always)]
    pub fn canary(&self) -> u32 {
        self.canary
    }

    /// The padding, canary then delta, read in place; `None` without
    /// [`MI_PADDING`].
    #[inline(always)]
    pub fn padding(&self) -> Option<[u32; 2]> {
        if !MI_PADDING {
            return None;
        }
        // SAFETY: the last `PADDING_SIZE` bytes of a live block, written and
        // not written meanwhile (`of`), and `u32`-aligned: block sizes and
        // blocks are word-aligned. A read in place, with no reference formed:
        // other views may read at once.
        Some(unsafe {
            self.block
                .as_ptr()
                .add(self.usable())
                .cast::<[u32; 2]>()
                .read()
        })
    }
}

/// The holder's view of an allocated block: its `block_size` bytes, the
/// canary its page's keys give it, and whether the page is huge (its content
/// may be decommitted). Not `Copy`, not `Send`: made for one access by the
/// thread that holds the block.
pub struct BlockBytes {
    view: PaddingView,
    huge: bool,
}

impl BlockBytes {
    /// The view of the block at `block`.
    ///
    /// # Safety
    /// `block` is the start of a block of the live page `page`, handed out by
    /// [`crate::raw::page::DirectView::malloc_zero`] and not freed since, and the calling
    /// thread holds it: nothing else accesses its bytes while the view lives
    /// (the owner of a page does not touch an allocated block, and a thread
    /// freeing a block holds it). Then, under [`MI_PADDING`], its padding is
    /// written and, under [`MI_PADDING_CHECK`] outside a huge page, so are the
    /// fill bytes before it, up to `MAX_ALIGN_SIZE` of them.
    #[inline(always)]
    pub unsafe fn of(page: *const Page, block: *mut u8) -> BlockBytes {
        // SAFETY: per contract; a page's block size and keys, and its
        // segment's kind, are fixed while a block of it lives.
        unsafe {
            BlockBytes {
                view: PaddingView {
                    block: NonNull::new_unchecked(block),
                    size: (*page).block_size,
                    canary: if MI_PADDING {
                        ptr_encode_canary(page.addr(), block.addr(), key_pair((*page).keys))
                    } else {
                        0
                    },
                },
                huge: (MI_DEBUG_FILL || MI_PADDING_CHECK)
                    && (*ptr_segment(page.cast_mut().cast())).kind == SegmentKind::Huge,
            }
        }
    }

    /// `mi_page_block_size`: the block size, padding included.
    #[inline(always)]
    pub fn size(&self) -> usize {
        self.view.size
    }

    /// The read-only view of the padding.
    #[inline(always)]
    pub fn view(&self) -> &PaddingView {
        &self.view
    }

    /// `mi_page_usable_block_size`: the bytes before the padding.
    #[inline(always)]
    pub fn usable(&self) -> usize {
        self.view.usable()
    }

    /// The canary the block's padding holds when intact
    /// (`mi_ptr_encode_canary` of its address); 0 without [`MI_PADDING`].
    #[inline(always)]
    pub fn canary(&self) -> u32 {
        self.view.canary
    }

    /// `mi_page_is_huge`, under [`MI_DEBUG_FILL`] or [`MI_PADDING_CHECK`],
    /// which are all that ask; false otherwise.
    #[inline(always)]
    pub fn huge(&self) -> bool {
        self.huge
    }

    /// The padding, canary then delta; `None` without [`MI_PADDING`].
    #[inline(always)]
    pub fn padding(&self) -> Option<[u32; 2]> {
        self.view.padding()
    }

    /// Store `v` as word `i` of the padding (0 the canary, else the delta);
    /// nothing without [`MI_PADDING`].
    #[inline(always)]
    pub fn set_padding(&mut self, i: usize, v: u32) {
        if !MI_PADDING {
            return;
        }
        // SAFETY: as `PaddingView::padding`, at word 0 or 1; the block is the
        // holder's to write.
        unsafe {
            (self.view.block.as_ptr().add(self.usable()).cast::<u32>())
                .add(i.min(1))
                .write(v);
        };
    }

    /// Whether the padding-check fill, the first `min(delta, MAX_ALIGN_SIZE)`
    /// bytes from `delta` before the padding, all hold `byte`
    /// (`mi_verify_padding`); false when the padding's delta does not fit the
    /// block. True without [`MI_PADDING_CHECK`] or on a huge page, which is
    /// not filled.
    #[inline(always)]
    pub fn fill_holds(&mut self, byte: u8) -> bool {
        if !MI_PADDING_CHECK || self.huge {
            return true;
        }
        let usable = self.usable();
        let Some([_, delta]) = self.padding() else {
            return true;
        };
        let delta = delta as usize;
        if delta > usable {
            return false;
        }
        // SAFETY: `[usable - delta, usable - delta + min(delta, 16))` is in
        // the block, and written (`of`).
        let fill = unsafe {
            core::slice::from_raw_parts(
                self.view.block.as_ptr().add(usable - delta),
                delta.min(MAX_ALIGN_SIZE),
            )
        };
        // Without an early exit, as `mi_verify_padding`: a loop of fixed
        // length, which is vectorised.
        let mut ok = true;
        for &b in fill {
            if b != byte {
                ok = false;
            }
        }
        ok
    }

    /// Write `byte` over `[at, at + n)`, cut at the block's end.
    #[inline(always)]
    pub fn fill(&mut self, at: usize, n: usize, byte: u8) {
        let size = self.size();
        let at = at.min(size);
        let n = n.min(size - at);
        // SAFETY: in the held block; writing needs no initialised bytes.
        unsafe { ptr::write_bytes(self.view.block.as_ptr().add(at), byte, n) };
    }
}
