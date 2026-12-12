//! Upstream mimalloc's dynamic-override programs (`oracle/mimalloc-v3/test/
//! main-override.c` and `.cpp`), compiled verbatim with the system C/C++
//! compiler, linked against the override cdylib for their `mi_*` calls (as
//! upstream links them against `libmimalloc.so`) and run with it in
//! `LD_PRELOAD`. main-override.c frees across the APIs (`malloc` ->
//! `mi_free`, `mi_malloc` -> `free`), so both must reach one allocator.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

mod common;
use common::override_so;

fn upstream_test_dir() -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../oracle/mimalloc-v3");
    assert!(
        d.join("test/main-override.c").is_file(),
        "{} is missing: run `git submodule update --init oracle/mimalloc-v3`",
        d.display()
    );
    d
}

/// Compile `src` with `compiler` (`$CC`/`$CXX` override it) into an
/// executable linked against the override .so.
fn build(compiler_env: &str, default: &str, src: &str, extra: &[&str], so: &Path) -> PathBuf {
    let up = upstream_test_dir();
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(src.replace('.', "_"));
    let cc = std::env::var(compiler_env).unwrap_or_else(|_| default.to_owned());
    let so_dir = so.parent().unwrap();
    let st = Command::new(&cc)
        .arg("-O1")
        .arg("-I")
        .arg(up.join("include"))
        .args(extra)
        .arg(up.join("test").join(src))
        .arg("-o")
        .arg(&out)
        .arg(so)
        .arg(format!("-Wl,-rpath,{}", so_dir.display()))
        .arg("-pthread")
        .status()
        .unwrap_or_else(|e| panic!("{cc}: {e}"));
    assert!(st.success(), "{cc} failed on {src}");
    out
}

/// Run `exe` with the override preloaded, under a watchdog.
fn run_preloaded(exe: &Path, so: &Path, limit: Duration) {
    let mut child = Command::new(exe)
        .env("LD_PRELOAD", so)
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", exe.display()));
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if start.elapsed() > limit {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("{} did not finish within {limit:?}", exe.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{} exited with {status}", exe.display());
}

#[test]
fn main_override_c() {
    let so = override_so();
    // `_expand` is the MSVC CRT name main-override.c calls; upstream's
    // mimalloc-override.h maps it to `mi_expand`, which is what we do here.
    let exe = build("CC", "cc", "main-override.c", &["-D_expand=mi_expand"], &so);
    run_preloaded(&exe, &so, Duration::from_secs(60));
}

/// Runs `test_perf5`, the only case upstream's `main` enables: 100 threads
/// x 500k `mi_malloc`, a quarter leaked (about 6.5 GiB of RSS, ~35 s).
#[test]
#[ignore = "soak: ~6.5 GiB RSS; run with --ignored"]
fn main_override_cpp() {
    let so = override_so();
    let exe = build("CXX", "c++", "main-override.cpp", &[], &so);
    run_preloaded(&exe, &so, Duration::from_secs(600));
}
