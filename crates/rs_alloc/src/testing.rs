//! The internals the integration tests under `tests/` reach. Compiled only
//! with the `__testing` feature, which the crate's own dev-dependency on
//! itself enables. Not a stable interface.

#![forbid(unsafe_code)]

/// See `crate::alloc`.
pub mod alloc {
    pub use crate::alloc::*;
}

/// See `crate::free`.
pub mod free {
    pub use crate::free::*;
}

/// See `crate::alloc_aligned`.
pub mod alloc_aligned {
    pub use crate::alloc_aligned::*;
}
/// See `crate::arena`.
pub mod arena {
    pub use crate::arena::*;
}
/// See `crate::heap`.
pub mod heap {
    pub use crate::heap::*;
}
/// See `crate::init`.
pub mod init {
    pub use crate::init::*;
}
/// See `crate::options`.
pub mod options {
    pub use crate::options::*;
}
/// See `crate::os`.
pub mod os {
    pub use crate::os::*;
}
/// See `crate::page`.
pub mod page {
    pub use crate::page::*;
}
/// See `crate::page_queue`.
pub mod page_queue {
    pub use crate::page_queue::*;
}
/// See `crate::prim`.
pub mod prim {
    pub use crate::prim::*;
}
/// See `crate::random`.
pub mod random {
    pub use crate::random::*;
}
/// See `crate::segment`.
pub mod segment {
    pub use crate::segment::*;
}
/// See `crate::segment_map`.
pub mod segment_map {
    pub use crate::segment_map::*;
}
/// See `crate::stats`.
pub mod stats {
    pub use crate::stats::*;
}
/// See `crate::raw::thread`.
pub mod thread {
    pub use crate::raw::thread::*;
}
/// See `crate::types`.
pub mod types {
    pub use crate::types::*;
}
