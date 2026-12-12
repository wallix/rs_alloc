//! Runs upstream `test-api` (see the crate docs).

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
fn main() {
    rs_alloc_upstream_tests::run(rs_alloc_upstream_tests::up_test_api_main)
}

#[cfg(not(target_os = "linux"))]
fn main() {}
