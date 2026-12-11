//! `vec_direct`: the collection work of `alloc_work.rs` on `RsAlloc` as an
//! `Allocator`, called directly and not through the `__rust_alloc` shims.
//! The global allocator is rs_alloc too, so everything outside the
//! collections is the same program as `vec_global`. Argument: steps.
#[global_allocator]
static A: rs_alloc_api::RsAlloc = rs_alloc_api::RsAlloc;

#[path = "../alloc_work.rs"]
mod alloc_work;

fn main() {
    println!("{}", alloc_work::work(rs_alloc_api::RsAlloc, alloc_work::steps()));
}
