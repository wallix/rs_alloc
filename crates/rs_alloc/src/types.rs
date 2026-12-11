//! Core size constants, mirroring mimalloc v2.4.5 `include/mimalloc/types.h`.
//!
//! Only constants verified against the oracle header live here; the bin
//! geometry (`bin(size)`) is pinned by `mi_good_size` equality with the oracle.
#![forbid(unsafe_code)]

/// Word size in bytes (`MI_INTPTR_SIZE`).
pub const INTPTR_SIZE: usize = core::mem::size_of::<usize>();

/// `MI_INTPTR_SHIFT`: 3 on a 64-bit target, 2 on a 32-bit one.
pub const INTPTR_SHIFT: usize = INTPTR_SIZE.trailing_zeros() as usize;

const _: () = assert!(INTPTR_SIZE == 8 || INTPTR_SIZE == 4);

/// Maximum "small" allocation in machine words (`MI_SMALL_WSIZE_MAX`).
pub const SMALL_WSIZE_MAX: usize = 128;

/// Maximum "small" allocation in bytes (`MI_SMALL_SIZE_MAX`: 1 KiB on
/// 64-bit, 512 bytes on 32-bit). `mi_malloc_small` / `mi_zalloc_small`
/// require `size <= SMALL_SIZE_MAX`.
pub const SMALL_SIZE_MAX: usize = SMALL_WSIZE_MAX * INTPTR_SIZE;

/// `MI_SEGMENT_SLICE_SHIFT`: `13 + MI_INTPTR_SHIFT`.
pub const SEGMENT_SLICE_SHIFT: usize = 13 + INTPTR_SHIFT;

/// `MI_SEGMENT_SHIFT`: `9 + MI_SEGMENT_SLICE_SHIFT` on 64-bit and
/// `7 + MI_SEGMENT_SLICE_SHIFT` on 32-bit.
pub const SEGMENT_SHIFT: usize = if INTPTR_SIZE > 4 {
    9 + SEGMENT_SLICE_SHIFT
} else {
    7 + SEGMENT_SLICE_SHIFT
};

/// Segment slice size (`MI_SEGMENT_SLICE_SIZE`: 64 KiB on 64-bit, 32 KiB on
/// 32-bit): the granularity segments are carved in. A small page is one
/// slice.
pub const SEGMENT_SLICE_SIZE: usize = 1 << SEGMENT_SLICE_SHIFT;

/// Segment size (`MI_SEGMENT_SIZE`: 32 MiB on 64-bit, 4 MiB on 32-bit): the
/// unit of OS and arena allocation.
pub const SEGMENT_SIZE: usize = 1 << SEGMENT_SHIFT;

/// Slices per segment (`MI_SLICES_PER_SEGMENT`: 512 on 64-bit, 128 on
/// 32-bit).
pub const SLICES_PER_SEGMENT: usize = SEGMENT_SIZE / SEGMENT_SLICE_SIZE;

/// Index of the largest size bin (`MI_BIN_HUGE` = 73). Bins `1..=BIN_HUGE`
/// hold size-class page queues; `BIN_FULL` is the queue of full pages.
pub const BIN_HUGE: usize = 73;

/// The full-page queue index (`MI_BIN_FULL` = `BIN_HUGE + 1`).
pub const BIN_FULL: usize = BIN_HUGE + 1;

/// Guaranteed natural alignment of every allocation (`MI_MAX_ALIGN_SIZE` = 16):
/// `mi_malloc(n)` for `n >= 16` returns 16-byte-aligned memory, matching
/// `max_align_t` expectations of C callers.
pub const MAX_ALIGN_SIZE: usize = 16;

/// A small page is one slice (`MI_SMALL_PAGE_SIZE`).
pub const SMALL_PAGE_SIZE: usize = SEGMENT_SLICE_SIZE;

/// Slices of a medium page: `MI_MEDIUM_PAGE_SHIFT` is
/// `3 + MI_SMALL_PAGE_SHIFT`.
pub const MEDIUM_PAGE_SLICES: usize = 8;

/// Medium page size in bytes (`MI_MEDIUM_PAGE_SIZE`: 512 KiB on 64-bit,
/// 256 KiB on 32-bit).
pub const MEDIUM_PAGE_SIZE: usize = MEDIUM_PAGE_SLICES * SEGMENT_SLICE_SIZE;

/// Largest object served from a small page (`MI_SMALL_OBJ_SIZE_MAX`: 8 KiB
/// on 64-bit, 4 KiB on 32-bit).
pub const SMALL_OBJ_SIZE_MAX: usize = SMALL_PAGE_SIZE / 8;

/// Largest binned object (`MI_MEDIUM_OBJ_SIZE_MAX`: 64 KiB on 64-bit,
/// 32 KiB on 32-bit, 8192 words on both). `mi_good_size` rounds to pages
/// above it.
pub const MEDIUM_OBJ_SIZE_MAX: usize = MEDIUM_PAGE_SIZE / 8;

/// Largest object served from an in-segment large span. Above this a
/// dedicated huge segment is used. Upstream's `MI_LARGE_OBJ_SIZE_MAX`.
pub const LARGE_OBJ_SIZE_MAX: usize = SEGMENT_SIZE / 2;

const _: () = assert!(MEDIUM_OBJ_SIZE_MAX <= LARGE_OBJ_SIZE_MAX);
// A binned page's start offset (`segment::page_start_offset`) is below its
// block size, or below four blocks of at most 512 bytes, and
// `segment::slice_index` needs it below a slice.
const _: () = assert!(MEDIUM_OBJ_SIZE_MAX <= SEGMENT_SLICE_SIZE && 4 * 512 <= SEGMENT_SLICE_SIZE);

/// Largest alignment served by over-allocating inside a block
/// (`MI_BLOCK_ALIGNMENT_MAX`).
pub const BLOCK_ALIGNMENT_MAX: usize = SEGMENT_SIZE / 2;

/// Largest request (`MI_MAX_ALLOC_SIZE`): a slice count has to fit 32 bits.
pub const MAX_ALLOC_SIZE: usize = if cfg!(target_pointer_width = "64") {
    (SEGMENT_SLICE_SIZE as u64 * (u32::MAX as u64 - 1)) as usize
} else {
    isize::MAX as usize
};

/// `MI_DEBUG`: 2 in a debug build and with the `debug_checks` feature, else
/// 0, as upstream's default follows `NDEBUG`.
pub const MI_DEBUG: i32 = if cfg!(any(debug_assertions, feature = "debug_checks")) {
    2
} else {
    0
};

/// `MI_SECURE`: 4 with the `secure` feature, else 0.
pub const MI_SECURE: i32 = if cfg!(feature = "secure") { 4 } else { 0 };

/// `MI_PADDING`: every block ends in a [`PADDING_SIZE`]-byte canary and
/// delta, which a free checks.
pub const MI_PADDING: bool = MI_SECURE >= 3 || MI_DEBUG >= 1;

/// `MI_PADDING_CHECK`: the bytes between the requested size and the padding
/// are filled and checked too.
pub const MI_PADDING_CHECK: bool = MI_PADDING && (MI_SECURE >= 3 || MI_DEBUG >= 1);

/// `MI_ENCODE_FREELIST`: free-list links are encoded with the page's keys.
pub const MI_ENCODE_FREELIST: bool = MI_SECURE >= 3 || MI_DEBUG >= 1;

/// `MI_CHECK_DOUBLE_FREE`.
pub const MI_CHECK_DOUBLE_FREE: bool = MI_ENCODE_FREELIST && (MI_SECURE >= 4 || MI_DEBUG != 0);

// The double-free prefilter reads the padding's canary.
const _: () = assert!(!MI_CHECK_DOUBLE_FREE || MI_PADDING);

/// Whether blocks are filled with [`DEBUG_UNINIT`] and [`DEBUG_FREED`]
/// (`MI_DEBUG > 0` without a tracker or TSAN).
pub const MI_DEBUG_FILL: bool = MI_DEBUG > 0;

/// `MI_PADDING_SIZE`: `sizeof(mi_padding_t)`, 0 without [`MI_PADDING`].
pub const PADDING_SIZE: usize = if MI_PADDING { 8 } else { 0 };

/// `MI_PADDING_WSIZE`.
pub const PADDING_WSIZE: usize = PADDING_SIZE.div_ceil(INTPTR_SIZE);

/// Words in `page->keys` and `heap->keys`: present with
/// `MI_ENCODE_FREELIST || MI_PADDING` only.
pub const KEYS: usize = if MI_ENCODE_FREELIST || MI_PADDING {
    2
} else {
    0
};

/// `MI_GUARDED`: an allocation can be sampled into a block that ends in a
/// protected OS page. On with the `guarded` feature and at `MI_DEBUG` > 0,
/// as `types.h` turns it on, and only where a page can be protected
/// ([`crate::GUARD_PAGES`]): the fixed-region and wasm prims cannot.
pub const MI_GUARDED: bool = (cfg!(feature = "guarded") || MI_DEBUG > 0) && crate::GUARD_PAGES;

/// `MI_BLOCK_TAG_ALIGNED`: under [`MI_GUARDED`], the first word of a block
/// whose interior pointer is at least a word in.
pub const BLOCK_TAG_ALIGNED: usize = 0;

/// `MI_BLOCK_TAG_GUARDED`: the first word of a guarded block.
pub const BLOCK_TAG_GUARDED: usize = !BLOCK_TAG_ALIGNED;

/// The size `mi_heap_malloc_small_zero` allocates for a request of `size`:
/// with [`MI_PADDING`] or [`MI_GUARDED`] a zero-sized request gets a word,
/// so that its padding does not sit at the block's start.
#[inline(always)]
pub const fn small_request(size: usize) -> usize {
    if (MI_PADDING || MI_GUARDED) && size == 0 {
        INTPTR_SIZE
    } else {
        size
    }
}

/// `MI_DEBUG_UNINIT`: the fill of a fresh block.
pub const DEBUG_UNINIT: u8 = 0xD0;
/// `MI_DEBUG_FREED`: the fill of a freed block.
pub const DEBUG_FREED: u8 = 0xDF;
/// `MI_DEBUG_PADDING`: the fill between the requested size and the padding.
pub const DEBUG_PADDING: u8 = 0xDE;

/// Size in machine words, rounded up (`_mi_wsize_from_size`).
#[inline]
pub const fn wsize_from_size(size: usize) -> usize {
    size.div_ceil(INTPTR_SIZE)
}

/// An arena id (`mi_arena_id_t`): the arena's index plus one. 0 names no
/// arena.
pub type ArenaId = i32;

/// Where a range of memory came from (`mi_memkind_t`, with the fields of
/// `mi_memid_t::mem`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemKind {
    /// Not allocated (`MI_MEM_NONE`).
    None,
    /// Provided from outside, as `mi_manage_os_memory` does
    /// (`MI_MEM_EXTERNAL`).
    External,
    /// Allocated from the OS (`MI_MEM_OS`). `base` and `size` are the
    /// mapping's; the memory handed out starts past `base` when it was
    /// aligned at an offset.
    Os {
        /// Start of the mapping.
        base: *mut u8,
        /// Size of the mapping in bytes.
        size: usize,
    },
    /// Allocated in an arena (`MI_MEM_ARENA`).
    Arena {
        /// The arena.
        id: ArenaId,
        /// Index of the first block in the arena's bitmaps.
        block_index: usize,
        /// The arena serves only heaps created in it.
        is_exclusive: bool,
    },
}

/// The provenance of a range of memory (`mi_memid_t`): what freeing it and
/// committing in it need to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemId {
    /// Where the memory came from.
    pub kind: MemKind,
    /// The memory cannot be decommitted or reset (large OS pages, or a
    /// platform without either operation).
    pub is_pinned: bool,
    /// The memory was committed when it was handed out.
    pub initially_committed: bool,
    /// The memory was zero when it was handed out.
    pub initially_zero: bool,
}

impl MemId {
    /// `_mi_memid_create`.
    pub const fn create(kind: MemKind) -> Self {
        Self {
            kind,
            is_pinned: false,
            initially_committed: false,
            initially_zero: false,
        }
    }

    /// `_mi_memid_none`.
    pub const fn none() -> Self {
        Self::create(MemKind::None)
    }

    /// The memory is an arena's (`memkind == MI_MEM_ARENA`).
    pub const fn is_arena(&self) -> bool {
        matches!(self.kind, MemKind::Arena { .. })
    }
}

/// Is `x` a multiple of `align`, without a `div`?
///
/// `usize::is_multiple_of` on a RUNTIME divisor is a modulo, and a modulo is a
/// `div` — 20-40 cycles, not pipelined. Alignment is a power of two by the C
/// contract, and the aligned-allocation path already relies on that a few lines
/// away (`& !(align - 1)` appears twice in `malloc_zero_aligned_at_generic`), so the
/// test is a mask.
///
/// The power-of-two check is kept rather than assumed, and it makes the
/// function total: a caller that passes a non-power-of-two gets `false`, which
/// is the CONSERVATIVE answer at every call site — each one falls back to the
/// general path rather than taking an in-place or same-bin shortcut. A mask
/// alone would be unsound there (`4 & (3-1) == 0` says "aligned to 3").
///
/// `align == 0` is not a power of two, so this returns `false`. Do **not**
/// lift zero to 1 first: that would make every address report as
/// aligned-to-zero while `malloc_aligned(_, 0)` returns null.
#[inline(always)]
pub fn is_aligned_to(x: usize, align: usize) -> bool {
    // The power-of-two test is spelled out rather than `is_power_of_two()`:
    // that is a popcount, and without `popcnt` in the target features LLVM
    // emits it as a 20-instruction SWAR bit count inside
    // `realloc_aligned_at`. `align & (align - 1) == 0` is the same predicate
    // in three instructions, and `align != 0` keeps zero out — `0 & MAX == 0`
    // would otherwise admit it.
    let m = align.wrapping_sub(1);
    align != 0 && align & m == 0 && x & m == 0
}

/// `(addr + offset)` is aligned to `align`. Overflow of the add is `false`,
/// not a debug panic.
#[inline]
pub fn is_aligned_at(addr: usize, offset: usize, align: usize) -> bool {
    match addr.checked_add(offset) {
        Some(s) => is_aligned_to(s, align),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `types.h` at the pin, for both word sizes.
    #[test]
    fn constants_match_upstream() {
        let (slice, segment) = if cfg!(target_pointer_width = "64") {
            (64 << 10, 32 << 20)
        } else {
            (32 << 10, 4 << 20)
        };
        assert_eq!(SMALL_SIZE_MAX, 128 * INTPTR_SIZE);
        assert_eq!(SEGMENT_SLICE_SIZE, slice);
        assert_eq!(SEGMENT_SIZE, segment);
        assert_eq!(SLICES_PER_SEGMENT, segment / slice);
        assert_eq!(SMALL_OBJ_SIZE_MAX, slice / 8);
        assert_eq!(MEDIUM_PAGE_SIZE, 8 * slice);
        assert_eq!(MEDIUM_OBJ_SIZE_MAX, slice);
        assert_eq!(MEDIUM_OBJ_SIZE_MAX / INTPTR_SIZE, 8192);
        assert_eq!(LARGE_OBJ_SIZE_MAX, segment / 2);
        assert_eq!(BLOCK_ALIGNMENT_MAX, segment / 2);
        assert_eq!(BIN_FULL, 74);
    }
}
