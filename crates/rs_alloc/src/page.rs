//! Pages of the v3 core (upstream `mi_page_t` and `mi_block_t` of `types.h`,
//! `include/mimalloc/alloc/page.h`, the free-list half of `src/alloc/page.c`
//! and the bins of `src/alloc/page-queue.c`).
//!
//! A page is a run of slices holding blocks of one size. Its metadata
//! ([`Page`], two cache lines) is either in front of its first block or, where
//! [`PAGE_META_IS_ALIGNED`], in the aligned metadata array of its arena area
//! (`arena_page.rs`). The owning thread allocates from `free` and frees to
//! `local_free`; other threads free to `xthread_free`.
//!
//! Ownership. A page has at most one owner at a time, and only the owner
//! touches its `Cell`s (but those fixed from its initialisation on:
//! `block_size`, `page_start`, `reserved`, the kind of its memory, `keys`,
//! which any thread holding a live block of the page may read). The owner is
//! either the thread whose id `xthread_id` holds (with the page in one of
//! its theaps' queues), or, for an abandoned page (`xthread_id` holding
//! [`THREAD_ID_ABANDONED`] or [`THREAD_ID_ABANDONED_MAPPED`]), the thread
//! that set the owned bit of `xthread_free` ([`Page::claim_ownership`], or
//! the free that pushes onto an unowned list, [`Page::push_thread_free`]).
//! Handing ownership on is a `Release` (`set_owner_thread`, the `Release`
//! CAS that clears the owned bit) and taking it an `Acquire` (the `AcqRel`
//! RMWs that set it): everything one owner wrote happens before the next
//! owner's accesses. A `&Page` is shared between the owner's queues, its
//! direct table and the free paths of any thread, so `Page` is not `Sync`
//! and the free path reaches it through the page map (`unsafe`).
//!
//! A page is reached as `&'static Page` while it is linked in a theap (its
//! queue, or the direct table) or held by its owner; it is unlinked before
//! it is freed, and no reference to it is used past that
//! (`pages::page_free`).
//!
//! Free lists hold [`Block`]s, the first word of a free block. Under
//! `secure` the links are encoded (`mi_ptr_encode`, 64-bit tagged offsets or
//! the 32-bit xorshift form); else a link is the next block's pointer.
//! `xthread_free` holds a block address and the owned bit; the block
//! pointer is rebuilt from the page's start, whose provenance covers every
//! block. Under `secure` every block ends in a padding (`mi_padding_t`)
//! whose canary a free checks, and fresh blocks join a free list in a
//! random order; freed blocks are zeroed, reused only once enough of the
//! page is free, and the latest few held back. `block_recip` is not ported.

use core::cell::Cell;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use super::geometry::{ARENA_SLICE_SIZE, SIZE_SIZE};
use super::memid::{MemId, MemKind};
use super::page_map::{PAGE_META_IS_ALIGNED, PAGE_META_SIZE};
use crate::stats::STATS;

/// Pages count their allocations (`alloc_count`): for the statistics
/// ([`STATS`]) or the sampling countdown ([`GUARDED`]'s feature). Without
/// either the count stays 0, so that the default fast path does not keep
/// it (upstream always does).
pub const COUNT_ALLOCS: bool = STATS || cfg!(feature = "guarded");
use super::theap::{Heap, Theap};

// ---------------------------------------------------------------------------
// Sizes (`config.h`, `types.h`)
// ---------------------------------------------------------------------------

/// `MI_MAX_ALIGN_SIZE`: `sizeof(max_align_t)`.
pub const MAX_ALIGN_SIZE: usize = 16;
/// `MI_SMALL_WSIZE_MAX`: 128, or 256 bytes in words on 8 KiB slices.
///
/// Every size up to `2 * SMALL_SIZE_MAX - 1` (an aligned allocation of
/// `alignment <= size <= SMALL_SIZE_MAX` rounded up) must get a small page,
/// whose blocks are naturally aligned ([`natural_alignment_of_size`], which
/// the aligned paths rely on): checked below, as upstream checks it in
/// `config.h`. With 8 KiB slices (the fixed geometry) `SMALL_MAX_OBJ_SIZE`
/// is 682 bytes, which upstream's 1 KiB (512 B on 32-bit) table breaks, and
/// upstream refuses the geometry; here the table is cut to 256 bytes.
pub const SMALL_WSIZE_MAX: usize = if SMALL_MAX_OBJ_SIZE > 2 * 128 * SIZE_SIZE - 1 {
    128
} else {
    256 / SIZE_SIZE
};
/// `MI_SMALL_SIZE_MAX`: the largest size served by the direct table.
pub const SMALL_SIZE_MAX: usize = SMALL_WSIZE_MAX * SIZE_SIZE;
/// `MI_PAGES_DIRECT`: a word size up to `SMALL_WSIZE_MAX` plus the padding.
pub const PAGES_DIRECT: usize = SMALL_WSIZE_MAX + PADDING_WSIZE + 1;
/// `MI_SMALL_PAGE_SIZE`: one slice.
pub const SMALL_PAGE_SIZE: usize = ARENA_SLICE_SIZE;
/// `MI_MEDIUM_PAGE_SIZE`.
pub const MEDIUM_PAGE_SIZE: usize = 8 * SMALL_PAGE_SIZE;
/// `MI_PAGE_MAX_START_BLOCK_ALIGN2`: power-of-two blocks up to this size are
/// naturally aligned.
pub const PAGE_MAX_START_BLOCK_ALIGN2: usize = 4096;
/// `MI_PAGE_OSPAGE_BLOCK_ALIGN2`.
pub const PAGE_OSPAGE_BLOCK_ALIGN2: usize = 4096;
/// `MI_PAGE_MAX_OVERALLOC_ALIGN`: larger alignments get an OS-aligned page.
pub const PAGE_MAX_OVERALLOC_ALIGN: usize = ARENA_SLICE_SIZE;
/// `MI_SMALL_MAX_OBJ_SIZE`.
pub const SMALL_MAX_OBJ_SIZE: usize = (SMALL_PAGE_SIZE - PAGE_OSPAGE_BLOCK_ALIGN2) / 6;
/// `MI_MEDIUM_MAX_OBJ_SIZE`.
pub const MEDIUM_MAX_OBJ_SIZE: usize = 5 * (MEDIUM_PAGE_SIZE / 32);
/// `MI_LARGE_MAX_OBJ_SIZE` (`MI_ENABLE_LARGE_PAGES` off).
pub const LARGE_MAX_OBJ_SIZE: usize = MEDIUM_MAX_OBJ_SIZE;
/// `MI_LARGE_MAX_OBJ_WSIZE`.
pub const LARGE_MAX_OBJ_WSIZE: usize = LARGE_MAX_OBJ_SIZE / SIZE_SIZE;
/// `MI_MAX_ALLOC_SIZE`.
pub const MAX_ALLOC_SIZE: usize = isize::MAX as usize;
/// `MI_PAGE_LARGE_CACHE_OFFSET_UNIT`.
pub const PAGE_LARGE_CACHE_OFFSET_UNIT: usize = 128;
/// `MI_PAGE_LARGE_CACHE_OFFSET_MAX`.
pub const PAGE_LARGE_CACHE_OFFSET_MAX: usize =
    PAGE_OSPAGE_BLOCK_ALIGN2 - PAGE_LARGE_CACHE_OFFSET_UNIT;
/// `MI_PAGE_SMALL_CACHE_OFFSET_UNIT`.
pub const PAGE_SMALL_CACHE_OFFSET_UNIT: usize = 64;
/// `MI_PAGE_SMALL_CACHE_OFFSET_MAX`.
pub const PAGE_SMALL_CACHE_OFFSET_MAX: usize = 7 * PAGE_SMALL_CACHE_OFFSET_UNIT;

/// `MI_BIN_HUGE`.
pub const BIN_HUGE: usize = 73;
/// `MI_BIN_FULL`.
pub const BIN_FULL: usize = BIN_HUGE + 1;
/// `MI_BIN_COUNT`.
pub const BIN_COUNT: usize = BIN_FULL + 1;
/// `MI_MAX_SINGLETON_BIN`.
pub const MAX_SINGLETON_BIN: usize = if LARGE_MAX_OBJ_WSIZE <= 8192 {
    48
} else if LARGE_MAX_OBJ_WSIZE <= 32768 {
    56
} else if LARGE_MAX_OBJ_WSIZE <= 65536 {
    60
} else {
    BIN_HUGE
};

const _: () = assert!(LARGE_MAX_OBJ_WSIZE < 655_360);
const _: () = assert!(SMALL_MAX_OBJ_SIZE > 2 * SMALL_SIZE_MAX - 1);
const _: () = assert!(bin(LARGE_MAX_OBJ_SIZE) <= MAX_SINGLETON_BIN);
const _: () = assert!(bin_size(bin(LARGE_MAX_OBJ_SIZE)) == LARGE_MAX_OBJ_SIZE);
const _: () = assert!(!PAGE_META_IS_ALIGNED || core::mem::size_of::<Page>() == PAGE_META_SIZE);
const _: () = assert!(core::mem::size_of::<Page>() <= PAGE_META_SIZE || !PAGE_META_IS_ALIGNED);
const _: () = assert!(!PAGE_META_IS_ALIGNED || core::mem::offset_of!(Page, self_page) == 0);

/// The bits of `Page::memid_flags` that hold `is_huge` and
/// `free_is_zero`.
const MEMID_FLAG_HUGE: u8 = 4;
const MEMID_FLAG_FREE_IS_ZERO: u8 = 5;

/// `MI_MAX_EXTEND_SIZE`: a free list grows by at most this many bytes.
const MAX_EXTEND_SIZE: usize = 8 * 1024;

/// `mi_wsize_from_size`.
#[inline(always)]
pub const fn wsize_from_size(size: usize) -> usize {
    size.saturating_add(SIZE_SIZE - 1) / SIZE_SIZE
}

/// `MI_MIN_BLOCK_WSIZE`.
const MIN_BLOCK_WSIZE: usize = 1;

/// `mi_bin`: the size class of `size` bytes (`MI_ALIGN2W` on 64-bit,
/// `MI_ALIGN4W` on 32-bit, as `MI_MAX_ALIGN_SIZE` is 16).
#[inline]
pub const fn bin(size: usize) -> usize {
    let mut wsize = wsize_from_size(size);
    let small_round = if SIZE_SIZE == 8 { 8 } else { 4 };
    if wsize <= small_round {
        return if wsize <= MIN_BLOCK_WSIZE {
            MIN_BLOCK_WSIZE
        } else {
            (wsize + 1) & !1
        };
    }
    if wsize > LARGE_MAX_OBJ_WSIZE {
        return BIN_HUGE;
    }
    if SIZE_SIZE == 4 && wsize <= 16 {
        wsize = (wsize + 3) & !3;
    }
    wsize -= 1;
    let b = (usize::BITS - 1 - wsize.leading_zeros()) as usize;
    ((b << 2) + ((wsize >> (b - 2)) & 3)) - 3
}

/// `_mi_bin_size`: the block size of a bin (`_mi_theap_empty`'s queues).
#[inline]
pub const fn bin_size(bin: usize) -> usize {
    let wsize = if bin == 0 {
        1
    } else if bin <= 8 {
        bin
    } else if bin < BIN_HUGE {
        let hb = (bin + 3) >> 2;
        let q = (bin + 3) & 3;
        (5 + q) << (hb - 2)
    } else if bin == BIN_HUGE {
        LARGE_MAX_OBJ_WSIZE + 1
    } else {
        LARGE_MAX_OBJ_WSIZE + 2
    };
    wsize * SIZE_SIZE
}

/// `_mi_block_size_of`: the block size (padding included) an allocation of
/// `size` bytes gets.
pub fn block_size_of(size: usize) -> usize {
    if size <= LARGE_MAX_OBJ_SIZE - PADDING_SIZE {
        bin_size(bin(size + PADDING_SIZE))
    } else if size <= MAX_ALLOC_SIZE - PADDING_SIZE {
        crate::os::os_good_alloc_size(size + PADDING_SIZE)
    } else {
        size
    }
}

/// `mi_block_size_has_large_cache_offset`.
#[inline]
pub const fn block_size_has_large_cache_offset(bsize: usize) -> bool {
    bsize > SMALL_MAX_OBJ_SIZE
}

/// `mi_block_size_is_medium`.
#[inline]
pub const fn block_size_is_medium(bsize: usize) -> bool {
    bsize <= MEDIUM_MAX_OBJ_SIZE
}

/// `mi_natural_alignment_of_size`: the alignment every block of `bsize`
/// bytes has in any page (`arena_page.rs` places the first block so).
pub const fn natural_alignment_of_size(bsize: usize) -> usize {
    let lowbit = bsize & bsize.wrapping_neg();
    if bsize <= SMALL_SIZE_MAX {
        return lowbit;
    }
    if bsize.is_power_of_two() && bsize <= PAGE_MAX_START_BLOCK_ALIGN2 {
        return bsize;
    }
    if bsize & (PAGE_OSPAGE_BLOCK_ALIGN2 - 1) == 0 {
        return if block_size_has_large_cache_offset(bsize) {
            PAGE_LARGE_CACHE_OFFSET_UNIT
        } else {
            PAGE_OSPAGE_BLOCK_ALIGN2
        };
    }
    if lowbit < MAX_ALIGN_SIZE {
        lowbit
    } else {
        MAX_ALIGN_SIZE
    }
}

/// `mi_page_info_size`.
pub const PAGE_INFO_SIZE: usize = core::mem::size_of::<Page>().next_multiple_of(MAX_ALIGN_SIZE);

// ---------------------------------------------------------------------------
// Thread ids and flags (`mi_threadid_t`, `mi_page_flags_t`)
// ---------------------------------------------------------------------------

/// `MI_PAGE_IN_FULL_QUEUE`.
pub const PAGE_IN_FULL_QUEUE: usize = 1;
/// `MI_PAGE_HAS_INTERIOR_POINTERS`: an aligned allocation points inside a
/// block; free must align down.
pub const PAGE_HAS_INTERIOR_POINTERS: usize = 2;
/// `MI_PAGE_FLAG_BITS`.
pub const PAGE_FLAG_BITS: u32 = 2;
/// `MI_PAGE_FLAG_MASK`.
pub const PAGE_FLAG_MASK: usize = (1 << PAGE_FLAG_BITS) - 1;
/// `MI_THREAD_ID_ABANDONED`: the thread id of an abandoned page (in no
/// theap).
pub const THREAD_ID_ABANDONED: usize = 0;
/// `MI_THREAD_ID_ABANDONED_MAPPED`: abandoned, and in its heap's abandoned
/// map of its arena, where allocations find it.
pub const THREAD_ID_ABANDONED_MAPPED: usize = 1 << PAGE_FLAG_BITS;

/// The owned bit of `xthread_free` (`mi_tf_is_owned`).
const TF_OWNED: usize = 1;

// ---------------------------------------------------------------------------
// Blocks and their encoding
// ---------------------------------------------------------------------------

/// `mi_block_t`: the first word of a free block, its link. A pointer slot,
/// so that an unencoded link keeps the next block's provenance.
#[repr(transparent)]
pub struct Block {
    next: AtomicPtr<Block>,
}

#[cfg(feature = "guarded")]
impl Block {
    /// The first word as a tag (`MI_BLOCK_TAG_*`) of a block in use.
    #[inline]
    pub fn word(&self) -> usize {
        self.next.load(Ordering::Relaxed).addr()
    }

    /// Tag a block in use.
    #[inline]
    pub fn set_word(&self, tag: usize) {
        self.next
            .store(ptr::without_provenance_mut(tag), Ordering::Relaxed);
    }
}

/// `MI_SECURE >= 1`: `secure` builds are upstream's level 4.
pub const SECURE: bool = cfg!(feature = "secure");

/// `MI_GUARDED`: an allocation can be sampled into a block that ends in a
/// protected OS page (`sample.rs`). With the `guarded` feature, where a page
/// can be protected ([`crate::GUARD_PAGES`]).
pub const GUARDED: bool = cfg!(feature = "guarded") && crate::GUARD_PAGES;

/// `MI_ENCODE_FREELIST` (level 2 under `secure`, as `MI_SECURE=4`).
pub const ENCODE_FREELIST: bool = SECURE;

/// `MI_PADDING` (`MI_SECURE >= 4`): every block ends in a `mi_padding_t`,
/// a canary (the block address encoded with the page's keys) and the
/// distance back to the end of the requested size. A free checks both and
/// marks the canary freed, so that a second free of the block is seen.
pub const PADDING: bool = SECURE;
/// `MI_PADDING_SIZE`.
pub const PADDING_SIZE: usize = if PADDING { 8 } else { 0 };
/// `MI_PADDING_WSIZE`.
pub const PADDING_WSIZE: usize = PADDING_SIZE.div_ceil(SIZE_SIZE);

/// `MI_SECURE_SHUFFLE_FREELIST` (`MI_SECURE >= 2`): a page's fresh blocks
/// join its free list in a random order.
pub const SECURE_SHUFFLE_FREELIST: bool = SECURE;
/// `MI_SECURE_RANDOM_EXTEND` (`MI_SECURE >= 2`): a page with free blocks
/// is sometimes extended too, which mixes fresh blocks among them.
pub const SECURE_RANDOM_EXTEND: bool = SECURE;
/// `MI_MAX_SLICE_SHIFT`: at level 4, the fresh blocks are threaded
/// through up to 64 runs.
const MAX_SLICE_SHIFT: usize = 6;
/// `MI_MAX_SLICES`.
const MAX_SLICES: usize = 1 << MAX_SLICE_SHIFT;
/// `MI_MIN_SLICES`.
const MIN_SLICES: usize = 2;

/// `MI_SECURE >= 3`: a freed block is zeroed up to
/// [`ZERO_ON_FREE_MAX`] bytes (its padding stays, as it marks it freed).
pub const ZERO_ON_FREE: bool = SECURE;
/// `MI_ZERO_ON_FREE_MAX`.
pub const ZERO_ON_FREE_MAX: usize = 1024;
/// `MI_SECURE_REUSE_DELAY` (`MI_SECURE >= 2`): the blocks a page's owner
/// freed are reused once a `1/8` of its capacity is free (between
/// `MI_SECURE_REUSE_DELAY_MIN` and `_MAX` blocks).
pub const SECURE_REUSE_DELAY: usize = if SECURE { 8 } else { 0 };
const SECURE_REUSE_DELAY_MIN: usize = 8;
const SECURE_REUSE_DELAY_MAX: usize = 64;
/// `MI_SECURE_REUSE_DELAY_PAGES`: delayed pages passed over before one is
/// reused anyway.
pub const SECURE_REUSE_DELAY_PAGES: usize = 4;
/// `MI_SECURE_HOLD_BACK` (`MI_SECURE >= 2`): when freed blocks become
/// reusable, a random number of the latest (1 to 16) stay behind.
const SECURE_HOLD_BACK: usize = if SECURE { 16 } else { 0 };

/// `mi_ptr_encode_canary_freed`: the canary of a freed block; bit 9 is
/// set, which no encoded canary has.
const CANARY_FREED: u32 = 0x00DE_AD00;

/// `MI_BLOCK_OFS_BITS`, `_MASK`, `_NULL` (64-bit tagged offsets).
const BLOCK_OFS_MASK: usize = if SIZE_SIZE == 8 {
    (1usize << (SIZE_SIZE * 4)) - 1
} else {
    0
};

/// `mi_mul_xor64` / the 32-bit fold: the keyed MAC of `mi_keyed_mac`.
#[inline]
pub(crate) fn keyed_mac(value: usize, salt: usize) -> usize {
    let p = (value as u128).wrapping_mul(salt as u128);
    #[allow(clippy::cast_possible_truncation, reason = "folding the product")]
    let r = (p as u64) ^ ((p >> 64) as u64);
    #[allow(clippy::cast_possible_truncation, reason = "a word of the fold")]
    let r = r as usize;
    r
}

/// The codec of a page (`mi_page_codec_t`): its keys and start.
#[derive(Clone, Copy)]
struct Codec {
    keys: [usize; 2],
    page: usize,
    page_start: *mut u8,
}

impl Codec {
    /// `mi_ptr_mac`.
    #[inline]
    fn mac(&self, baddr: usize, d: usize) -> usize {
        keyed_mac(d ^ self.keys[0], baddr ^ self.keys[1])
    }

    /// `mi_ptr_ofs_key`.
    #[inline]
    fn ofs_key(&self) -> usize {
        self.keys[0].rotate_left(32)
    }

    /// `mi_xorshift_half`.
    #[inline]
    fn xorshift_half(y: usize) -> usize {
        y ^ (y << (usize::BITS / 2))
    }

    /// `mi_ptr_tweak`.
    #[inline]
    fn tweak(&self, baddr: usize) -> usize {
        Self::xorshift_half(baddr ^ self.keys[0]).wrapping_add(self.keys[1])
    }

    /// `mi_ptr_encode`: `next` (or null) as stored at `baddr`.
    #[inline]
    fn encode(&self, baddr: usize, next: *const Block) -> usize {
        if SIZE_SIZE == 8 {
            let d = if next.is_null() {
                BLOCK_OFS_MASK
            } else {
                next.addr().wrapping_sub(baddr) & BLOCK_OFS_MASK
            };
            self.ofs_key() ^ (d | (self.mac(baddr, d) & !BLOCK_OFS_MASK))
        } else {
            let a = if next.is_null() {
                self.page
            } else {
                next.addr()
            };
            #[allow(clippy::cast_possible_truncation, reason = "a rotation count")]
            let r = self.keys[0] as u32;
            Self::xorshift_half(a.wrapping_sub(self.tweak(baddr))).rotate_left(r)
        }
    }

    /// `mi_ptr_decode`: the link `x` stored at `block`, `Err` when it is
    /// not a valid encoding. The pointer is derived from `block` (64-bit,
    /// relative offsets) or the page start (32-bit).
    #[inline]
    fn decode(&self, block: NonNull<Block>, x: usize) -> Result<*mut Block, ()> {
        let baddr = block.as_ptr().addr();
        if SIZE_SIZE == 8 {
            let y = x ^ self.ofs_key();
            let d = y & BLOCK_OFS_MASK;
            if (y ^ self.mac(baddr, d)) & !BLOCK_OFS_MASK != 0 {
                return Err(());
            }
            if d == BLOCK_OFS_MASK {
                return Ok(ptr::null_mut());
            }
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_possible_wrap,
                reason = "a signed 32-bit offset"
            )]
            let off = d as u32 as i32 as isize;
            Ok(block.as_ptr().cast::<u8>().wrapping_offset(off).cast())
        } else {
            #[allow(clippy::cast_possible_truncation, reason = "a rotation count")]
            let r = self.keys[0] as u32;
            let a = Self::xorshift_half(x.rotate_right(r)).wrapping_add(self.tweak(baddr));
            if a == self.page {
                return Ok(ptr::null_mut());
            }
            Ok(self.page_start.with_addr(a).cast())
        }
    }
}

/// `mi_ptr_encode` of the link `next` (0 for the end of the list) stored at
/// `baddr` in the page at `page`, whose blocks start at `page_start`,
/// with `keys`: the free-list encoding apart from a page, for the fuzz
/// targets.
pub fn ptr_encode(
    keys: [usize; 2],
    page: usize,
    page_start: usize,
    baddr: usize,
    next: usize,
) -> usize {
    let codec = Codec {
        keys,
        page,
        page_start: ptr::without_provenance_mut(page_start),
    };
    codec.encode(baddr, ptr::without_provenance(next))
}

/// `mi_ptr_decode`, the inverse of [`ptr_encode`]: the link (0 for the end
/// of the list), `None` when `x` is no valid encoding at `baddr` (or
/// `baddr` is 0).
pub fn ptr_decode(
    keys: [usize; 2],
    page: usize,
    page_start: usize,
    baddr: usize,
    x: usize,
) -> Option<usize> {
    let codec = Codec {
        keys,
        page,
        page_start: ptr::without_provenance_mut(page_start),
    };
    let block = NonNull::new(ptr::without_provenance_mut::<Block>(baddr))?;
    codec.decode(block, x).ok().map(|p| p.addr())
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// `mi_page_t`: two cache lines, the first what the allocation and local
/// free paths touch. `#[repr(C)]`: `self_page` is the first field, the one
/// the aligned metadata lookup reads (`page_map::aligned_ptr_page`).
#[repr(C, align(64))]
#[allow(clippy::struct_field_names, reason = "upstream's field names")]
pub struct Page {
    /// `self`: in an aligned metadata entry, the page of that slice.
    pub(crate) self_page: AtomicPtr<Page>,
    /// `xthread_id`: the owning thread's id with the `PAGE_*` flags.
    xthread_id: AtomicUsize,
    /// `free`: blocks to allocate.
    free: Cell<*mut Block>,
    /// `local_free`: blocks the owner freed.
    local_free: Cell<*mut Block>,
    /// `block_size`.
    block_size: Cell<usize>,
    /// `page_start`: the first block; all blocks derive from it.
    page_start: Cell<*mut u8>,
    /// `capacity`: blocks initialised (in a free list or in use).
    capacity: Cell<u16>,
    /// `reserved`: blocks the page area holds.
    reserved: Cell<u16>,
    /// `xused` (used part): blocks in use, by the owner's count.
    used: Cell<u16>,
    /// `xlast_used`: `used` at the last reset (statistics). Between `used`
    /// and `alloc_count`, which the allocation path increments together:
    /// adjacent, they would be added as a vector.
    last_used: Cell<u16>,
    /// `xused` (alloc part): blocks allocated since the last reset, for
    /// the statistics and the sampling countdown (counted with
    /// [`COUNT_ALLOCS`] only).
    alloc_count: Cell<u16>,
    /// `xlast_alloc`: `alloc_count` when the sampling countdown last took
    /// it.
    last_alloc: Cell<u16>,
    /// `slice_pcommitted`: OS pages committed on demand (0: all).
    slice_pcommitted: Cell<u16>,
    /// `retire_expire`: cycles left before a retired page is freed.
    retire_expire: Cell<u8>,
    /// The flags of `memid` (`is_pinned`, `initially_committed`,
    /// `initially_zero`, `guard_end`), then `memid.is_huge` (a singleton of
    /// the huge queue) and `free_is_zero` (`free`'s blocks read as zero but
    /// their link): one byte, so that the first line holds every counter
    /// of `xused` and the memory kind fits the second.
    memid_flags: Cell<u8>,

    /// `xthread_free`: the address of the last block other threads freed
    /// (null: none), with the owned bit.
    xthread_free: AtomicUsize,
    /// `theap`: the owning theap; kept when the page is abandoned, as the
    /// theap it came from.
    theap: Cell<*const Theap>,
    /// `heap`: the heap whose page it is. Atomic: `realloc` compares it
    /// from any thread holding a block of the page, while the page's owner
    /// may move it (`heap_delete`).
    heap: AtomicPtr<Heap>,
    /// `next`, `prev`: the page queue links.
    next: Cell<Option<&'static Page>>,
    prev: Cell<Option<&'static Page>>,
    /// `memid` (its kind): where the page's memory comes from.
    memkind: Cell<MemKind>,
    /// `keys`: the free-list encoding keys.
    #[cfg(feature = "secure")]
    keys: [Cell<usize>; 2],
}

/// The fields of a fresh page (`mi_arenas_page_init_meta`).
pub struct PageInit {
    pub page_start: *mut u8,
    pub block_size: usize,
    pub reserved: usize,
    pub memid: MemId,
    pub is_huge: bool,
    pub slice_pcommitted: usize,
    pub theap: *const Theap,
    pub heap: *const Heap,
    pub thread_id: usize,
}

impl Page {
    /// `_mi_page_empty`: no blocks, no free list. What the direct table of
    /// an empty theap points at.
    pub const fn empty() -> Self {
        Self {
            self_page: AtomicPtr::new(ptr::null_mut()),
            xthread_id: AtomicUsize::new(0),
            free: Cell::new(ptr::null_mut()),
            local_free: Cell::new(ptr::null_mut()),
            block_size: Cell::new(0),
            page_start: Cell::new(ptr::null_mut()),
            capacity: Cell::new(0),
            reserved: Cell::new(0),
            used: Cell::new(0),
            alloc_count: Cell::new(0),
            last_used: Cell::new(0),
            last_alloc: Cell::new(0),
            slice_pcommitted: Cell::new(0),
            retire_expire: Cell::new(0),
            memid_flags: Cell::new(0),
            xthread_free: AtomicUsize::new(0),
            theap: Cell::new(ptr::null()),
            heap: AtomicPtr::new(ptr::null_mut()),
            next: Cell::new(None),
            prev: Cell::new(None),
            memkind: Cell::new(MemKind::None),
            #[cfg(feature = "secure")]
            keys: [Cell::new(0), Cell::new(0)],
        }
    }

    /// A fresh page owned by `init.thread_id`, before `_mi_page_init`.
    pub fn new(init: &PageInit) -> Self {
        let p = Self::empty();
        p.page_start.set(init.page_start);
        p.block_size.set(init.block_size);
        p.reserved
            .set(u16::try_from(init.reserved).unwrap_or(u16::MAX));
        p.memkind.set(init.memid.kind);
        p.memid_flags.set(
            u8::from(init.memid.is_pinned)
                | (u8::from(init.memid.initially_committed) << 1)
                | (u8::from(init.memid.initially_zero) << 2)
                | (u8::from(init.memid.guard_end) << 3)
                | (u8::from(init.is_huge) << MEMID_FLAG_HUGE)
                | (u8::from(init.memid.initially_zero) << MEMID_FLAG_FREE_IS_ZERO),
        );
        p.slice_pcommitted
            .set(u16::try_from(init.slice_pcommitted).unwrap_or(0));
        p.theap.set(init.theap);
        p.heap.store(init.heap.cast_mut(), Ordering::Relaxed);
        p.xthread_id.store(init.thread_id, Ordering::Relaxed);
        // A fresh page is its allocating thread's (`mi_arenas_page_register`
        // claims it).
        p.xthread_free.store(TF_OWNED, Ordering::Relaxed);
        p
    }

    // -- fields ------------------------------------------------------------

    /// `mi_page_block_size`.
    #[inline(always)]
    pub fn block_size(&self) -> usize {
        self.block_size.get()
    }

    /// `mi_page_start`.
    #[inline(always)]
    pub fn page_start(&self) -> *mut u8 {
        self.page_start.get()
    }

    /// `mi_page_used`.
    #[inline(always)]
    pub fn used(&self) -> usize {
        usize::from(self.used.get())
    }

    /// `capacity`.
    #[inline]
    pub fn capacity(&self) -> usize {
        usize::from(self.capacity.get())
    }

    /// `reserved`.
    #[inline]
    pub fn reserved(&self) -> usize {
        usize::from(self.reserved.get())
    }

    /// `memid`.
    #[inline]
    pub fn memid(&self) -> MemId {
        let f = self.memid_flags.get();
        let mut m = MemId::create(self.memkind.get());
        m.is_pinned = f & 1 != 0;
        m.initially_committed = f & 2 != 0;
        m.initially_zero = f & 4 != 0;
        m.guard_end = f & 8 != 0;
        m
    }

    /// `mi_page_guard_end_offset`: the end of the blocks from the page's
    /// slice start, rounded up to an OS page; where the end guard page is
    /// when `memid().guard_end`.
    #[inline]
    pub fn guard_end_offset(&self) -> usize {
        let end = (self.page_start().addr() - self.slice_start().addr()) + self.area_size();
        end.next_multiple_of(crate::os::os_page_size())
    }

    /// `mi_page_is_huge`.
    #[inline]
    pub fn is_huge(&self) -> bool {
        self.memid_flags.get() & (1 << MEMID_FLAG_HUGE) != 0
    }

    /// `mi_page_is_singleton`.
    #[inline]
    pub fn is_singleton(&self) -> bool {
        self.reserved.get() == 1
    }

    /// `mi_page_is_small`.
    #[inline]
    pub fn is_small(&self) -> bool {
        self.block_size() <= SMALL_MAX_OBJ_SIZE
    }

    /// `slice_pcommitted` in bytes (`mi_page_slice_committed`).
    #[inline]
    pub fn slice_committed(&self) -> usize {
        usize::from(self.slice_pcommitted.get()).saturating_mul(crate::os::os_page_size())
    }

    /// `free_is_zero`.
    #[inline]
    pub fn free_is_zero(&self) -> bool {
        self.memid_flags.get() & (1 << MEMID_FLAG_FREE_IS_ZERO) != 0
    }

    /// Set `free_is_zero`.
    #[inline]
    fn set_free_is_zero(&self, zero: bool) {
        let f = self.memid_flags.get() & !(1 << MEMID_FLAG_FREE_IS_ZERO);
        self.memid_flags
            .set(f | (u8::from(zero) << MEMID_FLAG_FREE_IS_ZERO));
    }

    /// `retire_expire`.
    #[inline]
    pub fn retire_expire(&self) -> u8 {
        self.retire_expire.get()
    }

    /// Set `retire_expire`.
    #[inline]
    pub fn set_retire_expire(&self, v: u8) {
        self.retire_expire.set(v);
    }

    /// `mi_page_theap`.
    #[inline]
    pub fn theap(&self) -> *const Theap {
        self.theap.get()
    }

    /// Set the `theap` field (the thread id is [`Page::set_owner_thread`]'s).
    #[inline]
    pub fn set_theap(&self, theap: *const Theap) {
        self.theap.set(theap);
    }

    /// `mi_page_heap`.
    #[inline]
    pub fn heap(&self) -> *const Heap {
        // Relaxed: the owner reads its own writes; another thread only
        // compares the pointer.
        self.heap.load(Ordering::Relaxed)
    }

    /// Move the page to `heap` (`mi_heap_move_page`).
    #[inline]
    pub fn set_heap(&self, heap: *const Heap) {
        // Relaxed: the owner's; ownership hand-over orders it.
        self.heap.store(heap.cast_mut(), Ordering::Relaxed);
    }

    /// The thread id part of `mi_page_set_theap`: `tid` (a thread's id, or
    /// [`THREAD_ID_ABANDONED`]) with the flags kept. `Release`: the owner
    /// hands its writes to the page on (to the thread it names, or, for an
    /// abandoned page, through the owned bit after it).
    pub fn set_owner_thread(&self, tid: usize) {
        if tid == THREAD_ID_ABANDONED {
            self.xthread_id.fetch_and(PAGE_FLAG_MASK, Ordering::Release);
            return;
        }
        let mut old = self.xthread_id.load(Ordering::Relaxed);
        loop {
            let new = tid | (old & PAGE_FLAG_MASK);
            match self.xthread_id.compare_exchange_weak(
                old,
                new,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(o) => old = o,
            }
        }
    }

    /// `mi_page_thread_id`.
    #[inline]
    pub fn thread_id(&self) -> usize {
        self.xthread_id() & !PAGE_FLAG_MASK
    }

    /// `mi_page_is_abandoned`: in no theap.
    #[inline]
    pub fn is_abandoned(&self) -> bool {
        self.thread_id() <= THREAD_ID_ABANDONED_MAPPED
    }

    /// `mi_page_is_abandoned_mapped`: abandoned and in its heap's abandoned
    /// map.
    #[inline]
    pub fn is_abandoned_mapped(&self) -> bool {
        self.thread_id() == THREAD_ID_ABANDONED_MAPPED
    }

    /// `mi_page_set_abandoned_mapped`, by the owner of an abandoned page.
    #[inline]
    pub fn set_abandoned_mapped(&self) {
        // Relaxed: the owner's; the owned bit's release publishes it.
        self.xthread_id
            .fetch_or(THREAD_ID_ABANDONED_MAPPED, Ordering::Relaxed);
    }

    /// `mi_page_clear_abandoned_mapped`, by the owner of an abandoned page.
    #[inline]
    pub fn clear_abandoned_mapped(&self) {
        // Relaxed: as `set_abandoned_mapped`.
        self.xthread_id.fetch_and(PAGE_FLAG_MASK, Ordering::Relaxed);
    }

    // -- the thread-free list and the owned bit -----------------------------

    /// The block at address `addr` of this page (null for 0), with the
    /// provenance of the page's start.
    #[inline]
    fn block_at_addr(&self, addr: usize) -> *mut Block {
        if addr == 0 {
            ptr::null_mut()
        } else {
            self.page_start().with_addr(addr).cast()
        }
    }

    /// `mi_page_is_owned`.
    #[inline]
    pub fn is_owned(&self) -> bool {
        self.xthread_free.load(Ordering::Relaxed) & TF_OWNED != 0
    }

    /// `mi_page_thread_free`: the head of the thread-free list (a snapshot).
    #[inline]
    pub fn thread_free(&self) -> *mut Block {
        self.block_at_addr(self.xthread_free.load(Ordering::Relaxed) & !TF_OWNED)
    }

    /// `mi_page_claim_ownership`: set the owned bit; true when it was clear
    /// (the caller owns the page now). `AcqRel`: takes the writes of the
    /// previous owner, which cleared the bit with a release.
    #[inline]
    pub fn claim_ownership(&self) -> bool {
        self.xthread_free.fetch_or(TF_OWNED, Ordering::AcqRel) & TF_OWNED == 0
    }

    /// The push of `mi_free_block_mt`: put `block` on the thread-free list
    /// and set the owned bit. True when the bit was clear: the page was
    /// abandoned and unowned, and the caller owns it now. When false the
    /// caller does not touch the page again: its owner may free it as soon
    /// as the block is on the list.
    ///
    /// # Safety
    /// `block` is the start of a live block of this page (handed out and not
    /// freed since) that the caller gives up.
    #[inline]
    pub unsafe fn push_thread_free(&self, block: NonNull<Block>) -> bool {
        let addr = block.as_ptr().addr();
        let mut old = self.xthread_free.load(Ordering::Relaxed);
        loop {
            self.block_set_next(block, self.block_at_addr(old & !TF_OWNED));
            // Release: publishes the link (and the caller's last writes to
            // the block) to the owner's acquiring collect. Acquire: when
            // this takes ownership, the previous owner's writes.
            match self.xthread_free.compare_exchange_weak(
                old,
                addr | TF_OWNED,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return old & TF_OWNED == 0,
                Err(o) => old = o,
            }
        }
    }

    /// The release CAS of `mi_abandoned_page_unown_from_free`: clear the
    /// owned bit if the list still starts at `head` (which a partial
    /// collect left on it). `Err` with the current word otherwise.
    #[inline]
    pub fn try_unown_at(&self, head: *mut Block) -> Result<(), usize> {
        let expect = head.addr() | TF_OWNED;
        self.xthread_free
            .compare_exchange(expect, head.addr(), Ordering::Release, Ordering::Relaxed)
            .map(|_| ())
    }

    /// The release CAS of `_mi_abandoned_page_unown`: clear the owned bit
    /// if the list is empty. `Err` with the current word otherwise.
    #[inline]
    pub fn try_unown_empty(&self) -> Result<(), usize> {
        self.xthread_free
            .compare_exchange(TF_OWNED, 0, Ordering::Release, Ordering::Relaxed)
            .map(|_| ())
    }

    /// The `xthread_free` word. `Acquire`: the blocks pushed so far.
    #[inline]
    pub fn xthread_free_word(&self) -> usize {
        self.xthread_free.load(Ordering::Acquire)
    }

    /// The block address in an `xthread_free` word.
    #[inline]
    pub const fn tf_block_addr(tf: usize) -> usize {
        tf & !TF_OWNED
    }

    /// `mi_page_thread_collect_to_local`: move the list at `head` (taken off
    /// `xthread_free`) to `local_free` and lower `used`. A list longer than
    /// the capacity or the blocks in use, or a link out of the page, is
    /// reported and its blocks are leaked.
    fn thread_collect_to_local(&self, head: *mut Block) {
        let Some(head) = NonNull::new(head) else {
            return;
        };
        let max_count = self.capacity();
        let capacity_size = max_count.saturating_mul(self.block_size());
        let mut count = 0;
        let mut last = head;
        loop {
            count += 1;
            let Some(next) = self.block_next(last) else {
                return;
            };
            let Some(next) = NonNull::new(next) else {
                break;
            };
            if !ENCODE_FREELIST {
                let ofs = next.as_ptr().addr().wrapping_sub(self.page_start().addr());
                if ofs >= capacity_size || !ofs.is_multiple_of(SIZE_SIZE) {
                    crate::options::error_message(
                        crate::prim::EFAULT,
                        "corrupted thread-free list (a link out of its page)\n",
                    );
                    return;
                }
            }
            if count > max_count {
                break;
            }
            last = next;
        }
        if count > max_count {
            crate::options::error_message(
                crate::prim::EFAULT,
                "corrupted thread-free list (possibly due to a cross-thread double free)\n",
            );
            return;
        }
        if count > self.used() {
            crate::options::error_message(
                crate::prim::EFAULT,
                "corrupted meta-data in a thread-free list\n",
            );
            return;
        }
        self.block_set_next(last, self.local_free.get());
        self.local_free.set(head.as_ptr());
        #[allow(clippy::cast_possible_truncation, reason = "count <= used, a u16")]
        self.used.set(self.used.get() - count as u16);
    }

    /// `mi_page_thread_free_collect`: take the thread-free list, keeping
    /// the owned bit, onto `local_free`. True when it was not empty.
    fn thread_free_collect(&self) -> bool {
        if self.xthread_free.load(Ordering::Relaxed) & !TF_OWNED == 0 {
            return false;
        }
        // Acquire: the links and the blocks the pushers released.
        let tf = self.xthread_free.fetch_and(TF_OWNED, Ordering::Acquire);
        let head = self.block_at_addr(tf & !TF_OWNED);
        if head.is_null() {
            return false;
        }
        self.thread_collect_to_local(head);
        true
    }

    /// `_mi_page_free_collect_partly`: collect the blocks after `head`, the
    /// block the caller pushed onto the thread-free list (which may still
    /// start at it), without touching `xthread_free`. Returns `head` while
    /// it stays uncollected, null once all is collected (`used` reached the
    /// block itself, which is then collected too).
    pub fn free_collect_partly(&self, head: *mut Block) -> *mut Block {
        let Some(h) = NonNull::new(head) else {
            return head;
        };
        let next = self.block_next(h).unwrap_or(ptr::null_mut());
        if !next.is_null() {
            self.block_set_next(h, ptr::null_mut());
            self.thread_collect_to_local(next);
            if !self.local_free.get().is_null() && self.free.get().is_null() {
                // Not delayed: other threads freed these.
                self.local_free_to_free_now();
                super::pages::page_update_sample_countdown(self);
            }
        }
        if self.used() == 1 {
            // Only `head` is in use: it is the whole thread-free list.
            self.free_collect(false);
            ptr::null_mut()
        } else {
            head
        }
    }

    /// `mi_page_used_reset` (a destroyed heap's pages).
    #[inline]
    pub fn used_reset(&self) {
        self.used.set(0);
    }

    /// `mi_page_alloc_count`: blocks allocated since the last reset, for
    /// the statistics and the sampling countdown ([`COUNT_ALLOCS`]).
    #[inline]
    pub fn alloc_count(&self) -> usize {
        usize::from(self.alloc_count.get())
    }

    /// `mi_page_last_used`: `used` at the last reset.
    #[inline]
    pub fn last_used(&self) -> usize {
        usize::from(self.last_used.get())
    }

    /// `mi_page_last_alloc`: `alloc_count` when the sampling countdown last
    /// took it.
    #[inline]
    pub fn last_alloc(&self) -> usize {
        usize::from(self.last_alloc.get())
    }

    /// Set `last_alloc` to the current `alloc_count` (the end of
    /// `_mi_page_update_sample_countdown`).
    #[inline]
    pub fn set_last_alloc(&self) {
        self.last_alloc.set(self.alloc_count.get());
    }

    /// `mi_page_reset_alloc_count`: `alloc_count` and `last_alloc` back to
    /// 0, `last_used` to `used`.
    #[inline]
    pub fn reset_alloc_count(&self) {
        self.alloc_count.set(0);
        self.last_used.set(self.used.get());
        self.last_alloc.set(0);
    }

    /// Queue links.
    #[inline]
    pub fn next(&self) -> Option<&'static Page> {
        self.next.get()
    }

    /// Queue links.
    #[inline]
    pub fn prev(&self) -> Option<&'static Page> {
        self.prev.get()
    }

    /// Set the queue links.
    #[inline]
    pub fn set_next(&self, p: Option<&'static Page>) {
        self.next.set(p);
    }

    /// Set the queue links.
    #[inline]
    pub fn set_prev(&self, p: Option<&'static Page>) {
        self.prev.set(p);
    }

    /// The free list head, for tests and the aligned allocation peek.
    #[inline(always)]
    pub fn free_head(&self) -> *mut Block {
        self.free.get()
    }

    /// `block` is the head of `local_free` (`mi_free_block_local`'s
    /// immediate double-free check).
    #[inline(always)]
    pub fn is_local_free_head(&self, block: NonNull<Block>) -> bool {
        self.local_free.get() == block.as_ptr()
    }

    /// `local_free` is not empty.
    #[inline]
    pub fn has_local_free(&self) -> bool {
        !self.local_free.get().is_null()
    }

    /// `xthread_id`, with its flags.
    #[inline(always)]
    pub fn xthread_id(&self) -> usize {
        // Relaxed: a thread compares it with its own id. Only the owner
        // writes the id, and a thread reads back at least its own last
        // write: it sees its id while it owns the page, and never after it
        // gave the page up (or before it took it with an acquire).
        self.xthread_id.load(Ordering::Relaxed)
    }

    /// `mi_page_is_in_full`.
    #[inline]
    pub fn is_in_full(&self) -> bool {
        self.xthread_id() & PAGE_IN_FULL_QUEUE != 0
    }

    /// `mi_page_set_in_full`.
    #[inline]
    pub fn set_in_full(&self, in_full: bool) {
        // Relaxed: a flag of the owner's; no data is published with it.
        if in_full {
            self.xthread_id
                .fetch_or(PAGE_IN_FULL_QUEUE, Ordering::Relaxed);
        } else {
            self.xthread_id
                .fetch_and(!PAGE_IN_FULL_QUEUE, Ordering::Relaxed);
        }
    }

    /// `mi_page_has_interior_pointers`.
    #[inline]
    pub fn has_interior_pointers(&self) -> bool {
        self.xthread_id() & PAGE_HAS_INTERIOR_POINTERS != 0
    }

    /// `mi_page_set_has_interior_pointers`.
    #[inline]
    pub fn set_has_interior_pointers(&self, has: bool) {
        if has == self.has_interior_pointers() {
            return;
        }
        // Relaxed: as `set_in_full`.
        if has {
            self.xthread_id
                .fetch_or(PAGE_HAS_INTERIOR_POINTERS, Ordering::Relaxed);
        } else {
            self.xthread_id
                .fetch_and(!PAGE_HAS_INTERIOR_POINTERS, Ordering::Relaxed);
        }
    }

    /// `mi_page_immediate_available`.
    #[inline(always)]
    pub fn immediate_available(&self) -> bool {
        !self.free.get().is_null()
    }

    /// `mi_page_is_expandable`.
    #[inline]
    pub fn is_expandable(&self) -> bool {
        self.capacity.get() < self.reserved.get()
    }

    /// `mi_page_all_free`.
    #[inline]
    pub fn all_free(&self) -> bool {
        self.used.get() == 0
    }

    /// `mi_page_is_full`: no block left to allocate.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.used() == self.reserved()
    }

    /// `mi_page_is_mostly_used`: at most an eighth free.
    #[inline]
    pub fn is_mostly_used(&self) -> bool {
        self.is_used_at_frac(8)
    }

    /// `mi_page_is_used_at_frac`: at most a `n`th free.
    #[inline]
    pub fn is_used_at_frac(&self, n: usize) -> bool {
        let reserved = self.reserved();
        reserved.saturating_sub(self.used()) <= reserved / n.max(1)
    }

    /// `mi_page_area` size: the bytes of its blocks.
    #[inline]
    pub fn area_size(&self) -> usize {
        self.reserved().saturating_mul(self.block_size())
    }

    /// `mi_page_contains_address` (within the reserved blocks).
    #[inline]
    pub fn contains(&self, p: *const u8) -> bool {
        p.addr().wrapping_sub(self.page_start().addr()) < self.area_size()
    }

    /// `mi_page_slice_start`: the page start aligned down to its slice.
    #[inline]
    pub fn slice_start(&self) -> *mut u8 {
        let s = self.page_start();
        s.wrapping_sub(s.addr() & (ARENA_SLICE_SIZE - 1))
    }

    /// `mi_page_block_at`.
    #[inline]
    fn block_at(&self, i: usize) -> *mut Block {
        self.page_start()
            .wrapping_add(i.wrapping_mul(self.block_size()))
            .cast()
    }

    /// `_mi_page_ptr_unalign`: the block holding `p`, a pointer into the
    /// page area.
    pub fn ptr_unalign(&self, p: *mut u8) -> *mut u8 {
        let diff = p.addr().wrapping_sub(self.page_start().addr());
        let bsize = self.block_size();
        // As in _mi_page_ptr_unalign, avoid division for power-of-two
        // classes. The offset is relative to the page's first block.
        let adjust = if bsize.is_power_of_two() {
            diff & (bsize - 1)
        } else {
            diff.checked_rem(bsize).unwrap_or(0)
        };
        p.wrapping_sub(adjust)
    }

    /// `mi_page_usable_block_size`: a block's bytes but its padding.
    #[inline(always)]
    pub fn usable_block_size(&self) -> usize {
        self.block_size().wrapping_sub(PADDING_SIZE)
    }

    /// `_mi_page_usable_size`: the bytes usable from `p` to the end of its
    /// block; with [`PADDING`], to the end of the size asked for (0 when the
    /// padding is corrupt).
    ///
    /// # Safety
    /// `p` points into a live block of this page (handed out and not freed).
    #[inline]
    pub unsafe fn usable_size_of(&self, p: *mut u8) -> usize {
        // Unaligned even without interior pointers, as a pointer into a
        // block may still reach a reallocation.
        // SAFETY: the caller's contract; `ptr_unalign` gives the block that
        // holds `p`.
        unsafe { self.usable_size_in(self.ptr_unalign(p), p) }
    }

    /// [`Page::usable_size_of`] of a block just handed out from this page,
    /// without the division of the unalignment.
    ///
    /// # Safety
    /// `p` is the start of a live block of this page.
    #[inline(always)]
    pub unsafe fn usable_size_of_fresh(&self, p: *mut u8) -> usize {
        let block = if self.has_interior_pointers() {
            self.ptr_unalign(p)
        } else {
            p
        };
        // SAFETY: the caller's contract; a page with interior pointers
        // hands out pointers into its blocks, which `ptr_unalign` maps back.
        unsafe { self.usable_size_in(block, p) }
    }

    /// The usable bytes from `p` to the end of `block`.
    ///
    /// # Safety
    /// `block` is a live block of this page and `p` points into it.
    #[inline(always)]
    unsafe fn usable_size_in(&self, block: *mut u8, p: *mut u8) -> usize {
        // SAFETY: by the contract, `block` is a live block of the page and
        // `p` points into it.
        #[cfg(feature = "guarded")]
        if unsafe { super::sample::block_ptr_is_guarded(block, p) } {
            // `mi_page_usable_size_of` of a guarded block: up to its guard
            // page.
            return super::sample::guarded_usable_size(self)
                .saturating_sub(p.addr().wrapping_sub(block.addr()));
        }
        let size = if PADDING {
            // SAFETY: by the contract, `block` is a live block of the page.
            match unsafe { self.decode_padding(block) } {
                Some((bsize, delta)) => bsize - delta,
                None => 0,
            }
        } else {
            self.block_size()
        };
        size.saturating_sub(p.addr().wrapping_sub(block.addr()))
    }

    // -- padding -------------------------------------------------------------

    /// `mi_ptr_encode_canary`: the null link encoded at the odd address
    /// `block | 1`, folded to 32 bits, its lowest byte and bit 9 clear.
    #[inline]
    fn encode_canary(&self, block: *const u8) -> u32 {
        let e = self.codec().encode(block.addr() | 1, ptr::null());
        #[allow(clippy::cast_possible_truncation, reason = "folding to 32 bits")]
        let x = (e ^ (e >> (usize::BITS / 2))) as u32;
        if cfg!(target_endian = "big") {
            x & 0x00FF_FEFF
        } else {
            x & 0xFFFF_FE00
        }
    }

    /// The padding of `block`: its canary and its delta.
    #[inline(always)]
    fn padding_at(&self, block: *mut u8) -> *mut u32 {
        block.wrapping_add(self.usable_block_size()).cast::<u32>()
    }

    /// `mi_page_block_setup_padding`: the canary of `block` and the distance
    /// from the end of `size - PADDING_SIZE` bytes to the padding.
    ///
    /// # Safety
    /// `block` is a block of this page that the caller was just handed, and
    /// `size - PADDING_SIZE` is at most its usable size.
    #[inline]
    pub unsafe fn setup_padding(&self, block: *mut u8, size: usize) {
        let delta = self.usable_block_size() - (size - PADDING_SIZE);
        let canary = self.encode_canary(block);
        let pad = self.padding_at(block);
        #[allow(clippy::cast_possible_truncation, reason = "a delta below a block")]
        let delta = delta as u32;
        // SAFETY: the padding is the last `PADDING_SIZE` bytes of the block,
        // committed, 4-aligned (blocks are word multiples) and the caller's.
        unsafe {
            pad.write(canary);
            pad.add(1).write(delta);
        }
    }

    /// `mi_page_decode_padding`: the usable block size and the delta of a
    /// live block, `None` when its canary does not match or its delta is
    /// out of the block.
    ///
    /// # Safety
    /// `block` is a block of this page's committed capacity.
    #[inline]
    unsafe fn decode_padding(&self, block: *mut u8) -> Option<(usize, usize)> {
        let bsize = self.usable_block_size();
        let pad = self.padding_at(block);
        // SAFETY: the last `PADDING_SIZE` bytes of a committed block of
        // the page (see `setup_padding`); `u32`s, valid for every bit
        // pattern.
        let (canary, delta) = unsafe { (pad.read(), pad.add(1).read()) };
        let delta = delta as usize;
        (canary == self.encode_canary(block) && delta <= bsize).then_some((bsize, delta))
    }

    /// `mi_check_padding_on_free`: check the padding of a block being freed
    /// and mark it freed. False (reported) for a block whose padding was
    /// overwritten, or that was freed already.
    ///
    /// # Safety
    /// `block` is the start of a block of this page's committed capacity,
    /// which the caller gives up.
    #[inline(always)]
    pub unsafe fn check_padding_on_free(&self, block: *mut u8) -> bool {
        if !PADDING {
            return true;
        }
        // SAFETY: by the contract, the padding of a committed block of the
        // page that the caller gives up.
        let freed = unsafe {
            if self.decode_padding(block).is_some() {
                self.padding_at(block).write(CANARY_FREED);
                return true;
            }
            self.padding_at(block).read() == CANARY_FREED
        };
        padding_error(freed);
        false
    }

    /// `_mi_padding_shrink`: lower the delta of a live block so that at
    /// least `min_size` bytes are usable (an aligned block whose pointer
    /// moved into it).
    ///
    /// # Safety
    /// `block` is a live block of this page that the caller holds.
    pub unsafe fn padding_shrink(&self, block: *mut u8, min_size: usize) {
        if !PADDING {
            return;
        }
        // A guarded block's padding is in its guard page.
        // SAFETY: by the contract, a live block of the page.
        #[cfg(feature = "guarded")]
        if unsafe { super::sample::block_ptr_is_guarded(block, block.wrapping_add(SIZE_SIZE)) } {
            return;
        }
        // SAFETY: by the contract.
        let Some((bsize, delta)) = (unsafe { self.decode_padding(block) }) else {
            return;
        };
        if bsize - delta >= min_size || bsize < min_size {
            return;
        }
        #[allow(clippy::cast_possible_truncation, reason = "a delta below a block")]
        let new_delta = (bsize - min_size) as u32;
        // SAFETY: the delta word of the caller's block.
        unsafe { self.padding_at(block).add(1).write(new_delta) };
    }

    // -- encoding ----------------------------------------------------------

    #[inline(always)]
    fn codec(&self) -> Codec {
        #[cfg(feature = "secure")]
        let keys = [self.keys[0].get(), self.keys[1].get()];
        #[cfg(not(feature = "secure"))]
        let keys = [0, 0];
        Codec {
            keys,
            page: ptr::from_ref(self).addr(),
            page_start: self.page_start(),
        }
    }

    /// Set the encoding keys (`_mi_page_init`).
    pub fn set_keys(&self, k0: usize, k1: usize) {
        #[cfg(feature = "secure")]
        {
            self.keys[0].set(k0);
            self.keys[1].set(k1);
        }
        #[cfg(not(feature = "secure"))]
        let _ = (k0, k1);
    }

    /// `mi_block_next`: the link of `block`, a block of a free list of this
    /// page; `None` when the encoded link is corrupt (reported).
    #[inline(always)]
    fn block_next(&self, block: NonNull<Block>) -> Option<*mut Block> {
        // SAFETY: `block` is on one of this page's free lists, so it is a
        // block of the page's committed capacity that nobody else uses:
        // its first word is the link (`Block`, an atomic, valid for every
        // bit pattern).
        let x = unsafe { block.as_ref() }.next.load(Ordering::Relaxed);
        if ENCODE_FREELIST {
            match self.codec().decode(block, x.addr()) {
                // A 32-bit link carries no MAC: it is valid when it lies in
                // the page (`mi_page_contains_address`).
                Ok(next) if SIZE_SIZE == 8 || next.is_null() || self.contains(next.cast()) => {
                    Some(next)
                }
                _ => {
                    crate::options::error_message(
                        crate::prim::EFAULT,
                        "corrupted free list entry\n",
                    );
                    None
                }
            }
        } else {
            Some(x)
        }
    }

    /// `mi_block_set_next`: link `block` to `next`.
    #[inline(always)]
    fn block_set_next(&self, block: NonNull<Block>, next: *mut Block) {
        let x = if ENCODE_FREELIST {
            ptr::without_provenance_mut(
                self.codec()
                    .encode(block.as_ptr().addr(), next.cast_const()),
            )
        } else {
            next
        };
        // SAFETY: `block` is a block of this page's committed capacity that
        // is free or being freed: the caller holds it and nobody else uses
        // its first word.
        unsafe { block.as_ref() }.next.store(x, Ordering::Relaxed);
    }

    // -- allocation ----------------------------------------------------------

    /// The allocation half of `mi_page_malloc_zero`: pop a block off `free`.
    /// `None` when `free` is empty (or its head's link is corrupt: the list
    /// is then cut there).
    #[inline(always)]
    pub fn pop_free(&self) -> Option<NonNull<Block>> {
        let block = NonNull::new(self.free.get())?;
        let Some(next) = self.block_next(block) else {
            // `_mi_page_malloc_corrupted`: drop the rest of the list.
            self.free.set(ptr::null_mut());
            self.block_set_next(block, ptr::null_mut());
            self.used.set(self.used.get().wrapping_add(1));
            self.count_alloc();
            return Some(block);
        };
        self.free.set(next);
        self.used.set(self.used.get().wrapping_add(1));
        self.count_alloc();
        Some(block)
    }

    /// Count an allocation for the statistics and the sampling countdown
    /// (`xused.used_alloc += 0x10001`'s alloc part): nothing unless
    /// [`COUNT_ALLOCS`].
    #[inline(always)]
    fn count_alloc(&self) {
        if COUNT_ALLOCS {
            self.alloc_count.set(self.alloc_count.get().wrapping_add(1));
        }
    }

    /// The local half of `mi_free_block_local`: push `block` on
    /// `local_free`. True when the page is now unused.
    ///
    /// # Safety
    /// `block` is the start of a block of this page that is in use (handed
    /// out and not freed since) and that the caller gives up.
    #[inline(always)]
    pub unsafe fn push_local_free(&self, block: NonNull<Block>) -> bool {
        self.block_set_next(block, self.local_free.get());
        self.local_free.set(block.as_ptr());
        let used = self.used.get().wrapping_sub(1);
        self.used.set(used);
        used == 0
    }

    /// `_mi_page_free_collect`: take the thread-free list, then move
    /// `local_free` to `free` if that is empty; with `force`, append it.
    /// True when the thread-free list had blocks.
    pub fn free_collect(&self, force: bool) -> bool {
        let collected = self.thread_free_collect();
        self.local_free_collect(force, collected);
        collected
    }

    /// The local half of `_mi_page_free_collect`; blocks collected from
    /// other threads (`collected`) were delayed on their list already.
    fn local_free_collect(&self, force: bool, collected: bool) {
        if self.local_free.get().is_null() {
            return;
        }
        if self.free.get().is_null() {
            if collected {
                self.local_free_to_free_now();
            } else {
                self.local_free_to_free();
            }
        }
        let local = self.local_free.get();
        if force && !local.is_null() {
            let max_count = self.capacity();
            let mut count = 0;
            let mut tail = None;
            let mut next = local;
            while let Some(b) = NonNull::new(next) {
                if count > max_count {
                    crate::options::error_message(
                        crate::prim::EFAULT,
                        "corrupted local-free list (possibly due to a double free)\n",
                    );
                    break;
                }
                count += 1;
                tail = Some(b);
                next = self.block_next(b).unwrap_or(ptr::null_mut());
            }
            if let Some(tail) = tail {
                self.block_set_next(tail, self.free.get());
                self.free.set(local);
                self.set_free_is_zero(false);
            }
            self.local_free.set(ptr::null_mut());
        }
        super::pages::page_update_sample_countdown(self);
    }

    /// `mi_page_free_quick_collect`: true when `free` has a block, after
    /// moving `local_free` there if it was empty.
    #[inline]
    pub fn free_quick_collect(&self) -> bool {
        if !self.free.get().is_null() {
            return true;
        }
        if self.local_free.get().is_null() {
            return false;
        }
        if !self.local_free_to_free() {
            return false;
        }
        super::pages::page_update_sample_countdown(self);
        true
    }

    /// `mi_page_is_zero_on_free`: freed blocks of this page are zero (but
    /// for their link).
    #[inline]
    fn is_zero_on_free(&self) -> bool {
        ZERO_ON_FREE && self.block_size() <= ZERO_ON_FREE_MAX
    }

    /// `mi_page_reuse_is_delayed`: too few blocks are free for the ones
    /// the owner freed to be reused.
    #[inline]
    pub fn reuse_is_delayed(&self) -> bool {
        if SECURE_REUSE_DELAY == 0 {
            return false;
        }
        let capacity = self.capacity();
        let delay = (capacity / SECURE_REUSE_DELAY)
            .max((capacity / 2).min(SECURE_REUSE_DELAY_MIN))
            .min(SECURE_REUSE_DELAY_MAX);
        capacity.saturating_sub(self.used()) < delay
    }

    /// `mi_page_local_free_to_free`: move `local_free` to the empty `free`,
    /// unless reuse is delayed. True when moved.
    #[inline]
    fn local_free_to_free(&self) -> bool {
        if self.reuse_is_delayed() {
            return false;
        }
        self.local_free_to_free_now();
        true
    }

    /// `mi_page_local_free_to_free_now`: move `local_free` to the empty
    /// `free` (holding some back under `secure`).
    pub fn local_free_to_free_now(&self) {
        if SECURE_HOLD_BACK != 0 {
            self.free.set(self.local_free_hold_back());
        } else {
            self.free.set(self.local_free.get());
            self.local_free.set(ptr::null_mut());
        }
        self.set_free_is_zero(self.is_zero_on_free());
    }

    /// `mi_page_local_free_hold_back`: keep the latest 1 to
    /// `MI_SECURE_HOLD_BACK` blocks of `local_free` there and return the
    /// rest; all of it if the list is that short.
    fn local_free_hold_back(&self) -> *mut Block {
        let head = self.local_free.get();
        let Some(mut last) = NonNull::new(head) else {
            return head;
        };
        let rnd = crate::random::random_shuffle(self.codec().keys[1] ^ head.addr() ^ self.used());
        let mut n = 1 + rnd.checked_rem(SECURE_HOLD_BACK).unwrap_or(0);
        let mut next = self.block_next(last).unwrap_or(ptr::null_mut());
        while let Some(nb) = NonNull::new(next) {
            n -= 1;
            if n == 0 {
                break;
            }
            last = nb;
            next = self.block_next(last).unwrap_or(ptr::null_mut());
        }
        if next.is_null() {
            self.local_free.set(ptr::null_mut());
            return head;
        }
        self.block_set_next(last, ptr::null_mut());
        next
    }

    /// The head of the free list `list`; the thread-free list's is read
    /// `Acquire`, with the links of the blocks pushed so far.
    pub fn free_list_head(&self, list: FreeList) -> *mut Block {
        match list {
            FreeList::Free => self.free.get(),
            FreeList::LocalFree => self.local_free.get(),
            FreeList::ThreadFree => {
                self.block_at_addr(Self::tf_block_addr(self.xthread_free_word()))
            }
        }
    }

    /// Walk the free list `list` from its head up to `upto` (not included),
    /// calling `f` on each block until it returns false. The blocks walked,
    /// or `None` when `upto` was not reached: the list ended (`upto` is not
    /// on it), a link is corrupt, it holds `reserved` blocks before, or `f`
    /// stopped. For the page's owner, or a caller whose accesses the owner's
    /// are ordered with: the thread-free list's blocks keep their links
    /// until the owner collects them.
    pub fn walk_free_list(
        &self,
        list: FreeList,
        upto: *mut Block,
        mut f: impl FnMut(*mut Block) -> bool,
    ) -> Option<usize> {
        let mut count = 0;
        let mut b = self.free_list_head(list);
        while b != upto {
            let block = NonNull::new(b)?;
            if count >= self.reserved() || !f(b) {
                return None;
            }
            count += 1;
            b = self.block_next(block)?;
        }
        Some(count)
    }

    /// `_mi_page_check_free_lists` (`MI_SECURE >= 1`): the free lists of an
    /// unused page hold each of its blocks once; a cycle or a block on them
    /// that was allocated again (`EFAULT`, which aborts) is a double free.
    pub fn check_free_lists(&self) {
        if !SECURE {
            return;
        }
        let capacity = self.capacity();
        let mut count = 0;
        for head in [self.free.get(), self.local_free.get()] {
            let mut b = head;
            while let Some(bb) = NonNull::new(b)
                && count <= capacity
            {
                count += 1;
                b = self.block_next(bb).unwrap_or(ptr::null_mut());
            }
        }
        if count != capacity {
            crate::options::error_message(
                crate::prim::EFAULT,
                "corrupted free list in an empty page (possibly due to a double free)\n",
            );
        }
    }

    /// `_mi_page_extend_free`: initialise up to `MI_MAX_EXTEND_SIZE` more
    /// blocks (at least [`min_extend`]) in front of `free`, in a random
    /// order under `secure`, drawn from `random` (`_mi_theap_random_next`).
    /// The page's memory is committed in full (pages are not committed on
    /// demand: `page_commit_on_demand` is 0).
    pub fn extend_free(&self, random: impl FnOnce() -> usize) {
        if !SECURE_RANDOM_EXTEND && !self.free.get().is_null() {
            return;
        }
        let capacity = self.capacity();
        let reserved = self.reserved();
        if capacity >= reserved {
            return;
        }
        let bsize = self.block_size();
        let min = min_extend(bsize);
        let max = if bsize < MAX_EXTEND_SIZE {
            // Up to an aligned 8 KiB boundary, not to touch another OS page.
            let start = self.block_at(capacity).addr();
            let end = (start + MAX_EXTEND_SIZE) & !(MAX_EXTEND_SIZE - 1);
            // A block size is never zero; `checked_div` says so without a
            // panic path.
            (end - start).checked_div(bsize).map_or(min, |n| n.max(min))
        } else {
            min
        };
        let extend = (reserved - capacity).min(max);
        if !self.memid().initially_zero {
            self.set_free_is_zero(false);
        }
        if SECURE_SHUFFLE_FREELIST && extend >= MIN_SLICES {
            self.free_list_extend_secure(random(), bsize, extend);
        } else {
            self.free_list_extend(bsize, extend);
        }
        self.capacity
            .set(u16::try_from(capacity + extend).unwrap_or(u16::MAX));
    }

    /// `mi_page_free_list_extend`: blocks `capacity..capacity + extend` in
    /// order, in front of `free`.
    fn free_list_extend(&self, bsize: usize, extend: usize) {
        let first = self.block_at(self.capacity());
        let mut block = first;
        for _ in 1..extend {
            let next = block.cast::<u8>().wrapping_add(bsize).cast::<Block>();
            if let Some(b) = NonNull::new(block) {
                self.block_set_next(b, next);
            }
            block = next;
        }
        if let Some(last) = NonNull::new(block) {
            self.block_set_next(last, self.free.get());
        }
        self.free.set(first);
    }

    /// `mi_page_free_list_extend_secure`: blocks `capacity..capacity +
    /// extend` in front of `free`, threaded at random through up to
    /// `MI_MAX_SLICES` runs of them, so that the next block is not
    /// predictable from the last.
    fn free_list_extend_secure(&self, r: usize, bsize: usize, extend: usize) {
        let mut shift = MAX_SLICE_SHIFT;
        while extend >> shift == 0 {
            shift -= 1;
        }
        let slice_count = 1 << shift;
        let slice_extend = extend / slice_count;
        let capacity = self.capacity();
        let mut blocks = [ptr::null_mut::<Block>(); MAX_SLICES];
        let mut counts = [0usize; MAX_SLICES];
        for i in 0..slice_count {
            blocks[i] = self.block_at(capacity + i * slice_extend);
            counts[i] = slice_extend;
        }
        counts[slice_count - 1] += extend % slice_count;
        let mut current = r % slice_count;
        counts[current] -= 1;
        let free_start = blocks[current];
        let mut rnd = crate::random::random_shuffle(r | 1);
        for i in 1..extend {
            let round = i % SIZE_SIZE;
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
            blocks[current] = block.cast::<u8>().wrapping_add(bsize).cast();
            if let Some(b) = NonNull::new(block) {
                self.block_set_next(b, blocks[next]);
            }
            current = next;
        }
        if let Some(last) = NonNull::new(blocks[current]) {
            self.block_set_next(last, self.free.get());
        }
        self.free.set(free_start);
    }
}

/// `MI_MIN_EXTEND`: under `secure`, extend by 32 blocks, but by at most
/// `2 * MI_MAX_EXTEND_SIZE` bytes (and by at least 4 blocks).
const fn min_extend(bsize: usize) -> usize {
    if !SECURE_SHUFFLE_FREELIST {
        1
    } else if bsize <= (2 * MAX_EXTEND_SIZE) / 32 {
        32
    } else if bsize >= (2 * MAX_EXTEND_SIZE) / 4 {
        4
    } else {
        (2 * MAX_EXTEND_SIZE) / bsize
    }
}

/// Report a padding found wrong on a free: a double free (`EAGAIN`), or a
/// write past the requested size (`EFAULT`, which aborts).
#[cold]
#[inline(never)]
fn padding_error(freed: bool) {
    if freed {
        crate::options::error_message(crate::prim::EAGAIN, "double free detected\n");
    } else {
        crate::options::error_message(crate::prim::EFAULT, "buffer overflow in heap block\n");
    }
}

/// The empty page, as a static: `Page` holds `Cell`s, so it is not `Sync`.
pub struct EmptyPage(pub(crate) Page);

// SAFETY: the empty page is never written: it is reached only through the
// direct table and the queues of theaps, and every write path first checks
// for a page with blocks (`free` non-null, a page of a queue), which the
// empty page never is. Its atomics are read-only too.
unsafe impl Sync for EmptyPage {}

/// `_mi_page_empty`.
pub static PAGE_EMPTY: EmptyPage = EmptyPage(Page::empty());

/// A free list of a page ([`Page::walk_free_list`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreeList {
    /// `free`: the blocks to allocate.
    Free,
    /// `local_free`: the blocks the owner freed.
    LocalFree,
    /// The thread-free list: the blocks other threads freed.
    ThreadFree,
}

/// The empty page.
#[inline(always)]
pub fn page_empty() -> &'static Page {
    &PAGE_EMPTY.0
}

#[cfg(test)]
mod tests;
