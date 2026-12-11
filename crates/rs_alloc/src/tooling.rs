//! What the workspace's tooling reads: the differential oracle
//! (`rs_alloc_oracle`), the benchmark harness (`rs_alloc_bench`,
//! `bench/wasm-speed`) and the fuzz targets. Not a stable interface.

#![forbid(unsafe_code)]

/// Allocation entry points and the path counters.
pub mod alloc {
    pub use crate::alloc::{malloc, realloc, stats, zalloc};
}

/// Heaps.
pub mod heap {
    pub use crate::heap::collect;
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
    pub use crate::options::OutputFun;
}

/// Free-list link encoding.
pub mod page {
    pub use crate::page::{ptr_decode, ptr_encode};
}

/// Thread identity and TLS.
pub mod prim {
    pub use crate::prim::{TlsSlot, errno, prim_thread_id, set_errno};
}

/// Statistics.
pub mod stats {
    pub use crate::stats::{MI_STAT, MiStats};
}

/// Geometry constants.
pub mod types {
    pub use crate::types::MEDIUM_OBJ_SIZE_MAX;
}
