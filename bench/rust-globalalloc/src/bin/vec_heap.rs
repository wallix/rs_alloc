//! `vec_heap`: the collection work of `alloc_work.rs` inside a first-class
//! heap, borrowed by every collection. Argument: steps.
#[global_allocator]
static A: rs_alloc_api::RsAlloc = rs_alloc_api::RsAlloc;

#[path = "../alloc_work.rs"]
mod alloc_work;

fn main() {
    let heap = rs_alloc_api::Heap::new();
    println!("{}", alloc_work::work(&heap, alloc_work::steps()));
}
