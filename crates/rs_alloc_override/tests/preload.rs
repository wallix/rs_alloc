//! Run this test in a child with the override in `LD_PRELOAD` and check
//! which library supplies each symbol through the dynamic linker.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use core::ffi::{CStr, c_void};
use std::process::Command;

mod common;
use common::override_so;

const CHILD: &str = "RS_PRELOAD_TEST_CHILD";
/// The preloaded cdylib's path, passed to the child for the `dladdr` check.
const SO: &str = "RS_PRELOAD_TEST_SO";

/// Resolve a required symbol in the process's global scope.
fn resolve(name: &CStr) -> *mut c_void {
    // SAFETY: a NUL-terminated name; RTLD_DEFAULT searches the global scope.
    let f = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    assert!(!f.is_null(), "{name:?} not found");
    f
}

/// Resolve a symbol and check that the preloaded cdylib supplies it.
fn ours(name: &CStr) -> *mut c_void {
    let f = resolve(name);
    // SAFETY: all-zero is a valid `Dl_info` (null pointers).
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    // SAFETY: `f` is a symbol address; `info` is ours to fill.
    let found = unsafe { libc::dladdr(f, &mut info) };
    assert_ne!(found, 0);
    // SAFETY: `dladdr` succeeded, so `dli_fname` is a C string.
    let file = unsafe { CStr::from_ptr(info.dli_fname) }.to_string_lossy();
    let so = std::env::var(SO).unwrap();
    assert_eq!(file, so, "{name:?} resolves to {file}");
    f
}

type New = extern "C" fn(usize, *const c_void) -> *mut c_void;
type NewAligned = extern "C" fn(usize, usize, *const c_void) -> *mut c_void;

fn child_checks() {
    let free: unsafe extern "C" fn(*mut c_void) =
        // SAFETY: `free`'s signature.
        unsafe { core::mem::transmute(ours(c"free")) };
    // Make libstdc++'s nothrow overloads visible when available. They call
    // our throwing new, so an oversized request detects a missing override.
    // SAFETY: a NUL-terminated name; loading libstdc++ runs its initialisers.
    let cxx = unsafe {
        libc::dlopen(
            c"libstdc++.so.6".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_GLOBAL,
        )
    };
    if cxx.is_null() {
        println!("could not load libstdc++.so.6; checking nothrow new without it");
    }
    let tag = core::ptr::null::<c_void>();
    for name in [c"_ZnwmRKSt9nothrow_t", c"_ZnamRKSt9nothrow_t"] {
        // SAFETY: the export's signature.
        let new: New = unsafe { core::mem::transmute(resolve(name)) };
        assert!(new(1 << 62, tag).is_null(), "{name:?} must return null");
        ours(name);
        let p = new(64, tag);
        assert!(!p.is_null());
        // SAFETY: ours, freed once.
        unsafe { free(p) };
    }
    for name in [
        c"_ZnwmSt11align_val_tRKSt9nothrow_t",
        c"_ZnamSt11align_val_tRKSt9nothrow_t",
    ] {
        // SAFETY: the export's signature.
        let new: NewAligned = unsafe { core::mem::transmute(resolve(name)) };
        assert!(new(1 << 62, 64, tag).is_null(), "{name:?} must return null");
        ours(name);
        let p = new(100, 256, tag);
        assert!(!p.is_null() && p.addr().is_multiple_of(256));
        // SAFETY: ours, freed once.
        unsafe { free(p) };
    }
    for name in [
        c"__libc_malloc",
        c"__libc_calloc",
        c"__libc_realloc",
        c"__libc_free",
        c"__libc_memalign",
        c"__libc_valloc",
        c"__libc_pvalloc",
        c"__posix_memalign",
    ] {
        ours(name);
    }
    let malloc: unsafe extern "C" fn(usize) -> *mut c_void =
        // SAFETY: `__libc_malloc`'s signature.
        unsafe { core::mem::transmute(ours(c"__libc_malloc")) };
    let libc_free: unsafe extern "C" fn(*mut c_void) =
        // SAFETY: `__libc_free`'s signature.
        unsafe { core::mem::transmute(ours(c"__libc_free")) };
    // SAFETY: both free functions use the same heap as malloc. Each
    // allocation is freed once, and libc_free also accepts null.
    unsafe {
        let p = malloc(40);
        assert!(!p.is_null());
        free(p);
        let q = malloc(40);
        libc_free(q);
    }
}

#[test]
fn preloaded_exports() {
    if std::env::var_os(CHILD).is_some() {
        child_checks();
        return;
    }
    let so = override_so();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "preloaded_exports",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env(SO, &so)
        .env("LD_PRELOAD", &so)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "preloaded child failed: {:?}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
