//! Run this test in a child with the override in `LD_PRELOAD` and check
//! which library supplies each symbol through the dynamic linker.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use core::ffi::{CStr, c_void};
use std::process::Command;

const CHILD: &str = "RA_PRELOAD_TEST_CHILD";
/// The preloaded cdylib's path, passed to the child for the `dladdr` check.
const SO: &str = "RA_PRELOAD_TEST_SO";

/// Find the newest `librs_alloc_override.so` under the binary's nearest
/// ancestor containing `build`. This works across profile names and the
/// directory layout change in Cargo 1.100.
///
/// Cargo builds the cdylib before running its tests, but exposes
/// `CARGO_CDYLIB_FILE_*` only for artifact dependencies. Modification time
/// is a best guess if a later build used different features.
fn override_so() -> std::path::PathBuf {
    fn walk(dir: &std::path::Path, best: &mut Option<(std::time::SystemTime, std::path::PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, best);
            } else if p
                .file_name()
                .is_some_and(|n| n == "librs_alloc_override.so")
            {
                let t = e.metadata().and_then(|m| m.modified()).unwrap();
                if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                    *best = Some((t, p));
                }
            }
        }
    }
    let exe = std::env::current_exe().unwrap();
    let profile = exe
        .ancestors()
        .skip(1)
        .find(|a| a.join("build").is_dir())
        .expect("test binary outside a profile directory");
    let mut best = None;
    walk(profile, &mut best);
    best.expect("librs_alloc_override.so not built").1
}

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
