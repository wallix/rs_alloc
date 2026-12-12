//! The slice geometry of the v3 core (upstream `MI_ARENA_SLICE_SHIFT` and
//! the sizes derived from it in `config.h` and `types.h`), shared by the
//! arenas and the page map.
//!
//! Upstream's slices are 64 KiB on 64-bit and on wasm (at least its 64 KiB
//! OS page), 32 KiB on 32-bit. A fixed region (64-512 KiB of RAM, 4 KiB
//! pages) takes upstream's smallest, 8 KiB, so that an arena of a few slices
//! fits it. wasm and a fixed region also cut arenas of a few slices rather
//! than whole bitmap chunks ([`Geometry::small`]).

#![forbid(unsafe_code)]

use super::bitmap::BCHUNK_BITS;

/// `MI_SIZE_SIZE`.
pub const SIZE_SIZE: usize = core::mem::size_of::<usize>();

/// The slice size of a target and how its arenas are cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// `MI_ARENA_SLICE_SHIFT`.
    pub slice_shift: usize,
    /// Arenas need not be a whole number of bitmap chunks, and may be as
    /// small as [`SMALL_ARENA_MIN_SLICES`].
    pub small: bool,
}

/// Slices of the smallest arena of a small geometry.
pub const SMALL_ARENA_MIN_SLICES: usize = 4;

/// Upstream's 64-bit geometry: 64 KiB slices.
pub const GEOMETRY_64: Geometry = Geometry {
    slice_shift: 16,
    small: false,
};
/// Upstream's 32-bit geometry: 32 KiB slices.
pub const GEOMETRY_32: Geometry = Geometry {
    slice_shift: 15,
    small: false,
};
/// wasm: upstream's 64 KiB slices (one wasm page), in small arenas, as
/// reserving linear memory commits it.
pub const GEOMETRY_WASM: Geometry = Geometry {
    slice_shift: 16,
    small: true,
};
/// A fixed region of 64-512 KiB: 8 KiB slices (upstream's smallest).
pub const GEOMETRY_FIXED: Geometry = Geometry {
    slice_shift: 13,
    small: true,
};

/// The v3 core takes [`GEOMETRY_FIXED`] and frees through the page map: on
/// a fixed region, and on a hosted target under `--cfg rs_alloc_v3_fixed`.
///
/// The cfg runs a fixed region's core where the unit and stress tests run:
/// the slice size and all that derives from it (page and object sizes,
/// bins, the direct table, small arenas, the page map's shape, the page-map
/// free), over the OS backend. A fixed-region build also swaps that backend
/// for `prim::fixed` (one region, no commit or purge, one thread), which
/// cannot serve a test process: it spawns threads and shares the process
/// with the shipping core. `prim::fixed` has its own tests, under `--cfg
/// rs_alloc_single_threaded`.
pub const FIXED_GEOMETRY: bool = crate::FIXED_REGION || cfg!(rs_alloc_v3_fixed);

/// This target's geometry.
pub const GEOMETRY: Geometry = if FIXED_GEOMETRY {
    GEOMETRY_FIXED
} else if cfg!(target_arch = "wasm32") {
    GEOMETRY_WASM
} else if SIZE_SIZE == 8 {
    GEOMETRY_64
} else {
    GEOMETRY_32
};

/// `MI_ARENA_SLICE_SHIFT`.
pub const ARENA_SLICE_SHIFT: usize = GEOMETRY.slice_shift;
/// `MI_ARENA_SLICE_SIZE`.
pub const ARENA_SLICE_SIZE: usize = 1 << ARENA_SLICE_SHIFT;
/// `MI_ARENA_SLICE_ALIGN`.
pub const ARENA_SLICE_ALIGN: usize = ARENA_SLICE_SIZE;

/// `MI_LARGE_PAGE_SIZE`: 4 MiB on 64-bit, 1 MiB on 32-bit (256 KiB on a
/// fixed region). A page map registration covers at most this much of a
/// page (`page_map_get_idx`).
pub const LARGE_PAGE_SIZE: usize = SIZE_SIZE * 8 * ARENA_SLICE_SIZE;

// `MI_ARENA_SLICE_SHIFT < 13` is an error upstream.
const _: () = assert!(ARENA_SLICE_SHIFT >= 13);

impl Geometry {
    /// `MI_ARENA_SLICE_SIZE`.
    #[inline]
    pub const fn slice_size(self) -> usize {
        1 << self.slice_shift
    }

    /// The slices an arena is a multiple of: a bitmap chunk, or one slice
    /// on a small geometry.
    #[inline]
    pub const fn slice_count_align(self) -> usize {
        if self.small { 1 } else { BCHUNK_BITS }
    }

    /// Slices of the smallest arena (`MI_ARENA_MIN_SIZE`).
    #[inline]
    pub const fn min_slices(self) -> usize {
        if self.small {
            SMALL_ARENA_MIN_SLICES
        } else {
            BCHUNK_BITS
        }
    }

    /// The slices an arena of `size` bytes uses: whole slices, rounded down
    /// to [`slice_count_align`](Self::slice_count_align).
    #[inline]
    pub const fn usable_slices(self, size: usize) -> usize {
        let n = size >> self.slice_shift;
        n - (n & (self.slice_count_align() - 1))
    }
}
