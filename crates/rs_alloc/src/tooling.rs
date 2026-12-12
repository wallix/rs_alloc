//! What the workspace's tooling reads: the differential oracle
//! (`rs_alloc_oracle`), the benchmark harness (`rs_alloc_bench`,
//! `bench/wasm-speed`) and the fuzz targets. Not a stable interface.

#![forbid(unsafe_code)]

/// Allocation entry points of the core, and its path counters.
pub mod alloc {
    pub use crate::alloc::{malloc, realloc, zalloc};

    /// What the statistics count of the allocation paths, process-wide
    /// (the calling thread's subprocess), for the benchmarks' deltas.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PathStats {
        /// Allocations (`malloc_count`). Counted with the statistics
        /// (debug builds and the `stats` feature; 0 otherwise), per page and
        /// lazily: a page's count arrives when it is collected, retired or
        /// abandoned.
        pub allocs: u64,
        /// Frees (`free_count`), counted as `allocs`.
        pub frees: u64,
        /// Pages allocated (`pages`).
        pub pages_fresh: u64,
        /// Free-list extensions (`pages_extended`).
        pub extends: u64,
        /// Pages kept by a retire (`pages_retire`).
        pub pages_retired: u64,
        /// Abandoned pages reclaimed, by an allocation or a free
        /// (`pages_reclaim_on_alloc` + `pages_reclaim_on_free`).
        pub reclaims: u64,
    }

    /// The path counters now. The calling thread's theap of its main heap
    /// is collected first (`mi_collect(false)`): its pages' lazy counts
    /// arrive and its statistics move into the heap's, so its own work is
    /// counted in full; its unused pages are given back on the way.
    pub fn stats() -> PathStats {
        crate::mimalloc::collect(false);
        let s = crate::stats::stats_get();
        let n = |v: i64| u64::try_from(v).unwrap_or(0);
        PathStats {
            allocs: n(s.malloc_count.total),
            frees: n(s.free_count.total),
            pages_fresh: n(s.pages.total),
            extends: n(s.pages_extended.total),
            pages_retired: n(s.pages_retire.total),
            reclaims: n(s.pages_reclaim_on_alloc.total)
                .saturating_add(n(s.pages_reclaim_on_free.total)),
        }
    }
}

/// The calling thread's collection.
pub mod heap {
    pub use crate::mimalloc::collect;
}

/// Free and usable size.
pub mod free {
    pub use crate::free::{free, usable_size};
}

/// Aligned allocation.
pub mod alloc_aligned {
    pub use crate::alloc_aligned::{malloc_aligned, zalloc_aligned};
}

/// Options.
pub mod options {
    pub use crate::options::{OutputFun, out_fmt};
}

/// The page bins and sizes, and the free-list link encoding.
pub mod page {
    pub use crate::page::{
        BIN_HUGE, LARGE_MAX_OBJ_SIZE, MEDIUM_MAX_OBJ_SIZE, PADDING_SIZE, SMALL_MAX_OBJ_SIZE,
        SMALL_SIZE_MAX, bin, bin_size, block_size_of, natural_alignment_of_size, ptr_decode,
        ptr_encode,
    };
}

/// The OS primitives: thread identity, TLS, `errno`, the memory calls.
pub mod prim {
    pub use crate::prim::*;
}

/// Statistics.
pub mod stats {
    pub use crate::stats::MI_STAT;
    pub use crate::stats::MiStats;
    #[cfg(feature = "std")]
    pub use crate::stats::os_rss;
}

/// Geometry constants.
pub mod types {
    /// The largest size served from a size bin (`MI_LARGE_MAX_OBJ_SIZE`):
    /// above it, `mi_good_size` is the size itself or a huge block.
    pub use crate::page::LARGE_MAX_OBJ_SIZE as BINNED_SIZE_MAX;
}

/// The chunked bitmaps.
pub mod bitmap {
    pub use crate::bitmap::*;
}

/// The `mimalloc.h` entry points of the core.
pub mod mimalloc {
    pub use crate::mimalloc::*;
}

/// The thread identity that owns pages.
pub mod theap {
    pub use crate::page::{PAGE_FLAG_MASK, THREAD_ID_ABANDONED_MAPPED};
    pub use crate::theap::thread_id;
}

/// The page map and the aligned page metadata lookup.
pub mod page_map {
    pub use crate::page_map::*;
}

/// The slice geometry.
pub mod geometry {
    pub use crate::geometry::*;
}

/// The slice arenas.
pub mod arena {
    pub use crate::arena::*;
}

/// The memory ids.
pub mod memid {
    pub use crate::memid::*;
}

/// The OS layer the core maps its memory with.
pub mod os {
    pub use crate::os::*;
}
