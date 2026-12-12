//! `vec_global`: the collection work of `alloc_work.rs` on `std::alloc::Global`,
//! which reaches rs_alloc through `#[global_allocator]`. Argument: steps.
#[path = "../arm.rs"]
mod arm;
#[global_allocator]
static A: arm::Arm = arm::ARM;

#[path = "../alloc_work.rs"]
mod alloc_work;

fn main() {
    println!("{}", alloc_work::work(std::alloc::Global, alloc_work::steps()));
}
