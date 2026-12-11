//! Raw primitives the algorithms reach memory through, kept apart so the
//! algorithm modules can close to `unsafe` (`forbid` reaches descendants, so
//! these are their siblings, not their children).
//!
//! Each primitive states the one precondition its type cannot carry.

pub mod block;
pub mod bytes;
pub mod live;
pub mod page;
pub mod remote;
pub mod segment;
pub mod thread;
