//! Upstream mimalloc v3 test programs (`oracle/mimalloc-v3/test`), compiled
//! verbatim by `build.rs` and linked against the `mi_*` ABI of
//! `rs_alloc-ffi`. Each program runs as its own bin (`src/bin`) so a crash
//! takes down a child, not the test harness; `tests/upstream.rs` runs them and
//! checks the per-case results against `expected_failures.txt`.

#![cfg(target_os = "linux")]

use core::ffi::{c_char, c_int};
use std::ffi::CString;

// Link the mi_* symbols the C archives reference.
use rs_alloc_ffi as _;

/// A renamed upstream `main`.
pub type CMain = unsafe extern "C" fn(c_int, *mut *mut c_char) -> c_int;

unsafe extern "C" {
    /// test-api.c
    pub fn up_test_api_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
    /// test-api-fill.c, with MI_DEBUG=2 under `debug_checks`
    pub fn up_test_api_fill_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
    /// test-stress.c with NDEBUG
    pub fn up_test_stress_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
    /// test-stress.c without NDEBUG
    pub fn up_test_stress_debug_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
    /// test-stress-heaps.c with NDEBUG
    pub fn up_test_stress_heaps_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
    /// test-stress-subprocs.c with NDEBUG
    pub fn up_test_stress_subprocs_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
    /// test-fork.c
    pub fn up_test_fork_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
}

/// Call `main` with this process's arguments and exit with its status.
pub fn run(main: CMain) -> ! {
    let owned: Vec<CString> = std::env::args_os()
        .map(|a| CString::new(std::os::unix::ffi::OsStrExt::as_bytes(a.as_os_str())).unwrap())
        .collect();
    let mut argv: Vec<*mut c_char> = owned.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(core::ptr::null_mut());
    let count = c_int::try_from(owned.len()).unwrap();
    // SAFETY: `argv` is a NULL-terminated array of `count` C strings that
    // outlive the call, which is what a C `main` expects.
    let code = unsafe { main(count, argv.as_mut_ptr()) };
    std::process::exit(code)
}
