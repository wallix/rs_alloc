//! Runs upstream `test-fork` (see the crate docs).

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
fn main() {
    rs_alloc_upstream_tests::run(rs_alloc_upstream_tests::up_test_fork_main)
}

#[cfg(not(target_os = "linux"))]
fn main() {}
