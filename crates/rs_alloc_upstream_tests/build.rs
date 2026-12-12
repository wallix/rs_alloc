//! Compile upstream mimalloc v3's test programs from
//! `oracle/mimalloc-v3/test` (pinned submodule) against upstream's own headers, one static archive per
//! program with `main` renamed so a Rust bin can call it. The `mi_*` symbols
//! they reference resolve to `rs_alloc-ffi`. Linux only: the expected
//! results in `expected_failures.txt` were recorded there.

use std::path::{Path, PathBuf};
use std::process::Command;

/// (archive name, source file, renamed `main`, extra defines).
type Program = (
    &'static str,
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

/// test-api-fill's `MI_DEBUG`: 2 enables its debug-fill half (0xD0/0xDF),
/// which holds against an rs_alloc at `MI_DEBUG` 2, the `debug_checks`
/// feature. MI_GUARDED follows the `guarded` feature: types.h turns it on
/// under MI_DEBUG, and then the fill checks return true without reading, as
/// they must where a sampled block is not filled.
const FILL_DEBUG: &[(&str, &str)] = if cfg!(all(feature = "debug_checks", feature = "guarded")) {
    &[("MI_DEBUG", "2"), ("MI_GUARDED", "1")]
} else if cfg!(feature = "debug_checks") {
    &[("MI_DEBUG", "2"), ("MI_GUARDED", "0")]
} else {
    &[("MI_DEBUG", "0")]
};

const PROGRAMS: &[Program] = &[
    // test-api's `assert`s stay live (no NDEBUG), as in upstream's debug CI.
    ("up_test_api", "test-api.c", "up_test_api_main", &[]),
    (
        "up_test_api_fill",
        "test-api-fill.c",
        "up_test_api_fill_main",
        FILL_DEBUG,
    ),
    // test-stress, release shape: no heap walk, no stats teardown.
    (
        "up_test_stress",
        "test-stress.c",
        "up_test_stress_main",
        &[("NDEBUG", "1")],
    ),
    // test-stress, debug shape: the heap visits, the statistics as JSON
    // and the arena dump at the end.
    (
        "up_test_stress_debug",
        "test-stress.c",
        "up_test_stress_debug_main",
        &[],
    ),
    // test-stress over four first-class heaps, with large objects.
    (
        "up_test_stress_heaps",
        "test-stress-heaps.c",
        "up_test_stress_heaps_main",
        &[("NDEBUG", "1")],
    ),
    // test-stress over two subprocesses besides the main one.
    (
        "up_test_stress_subprocs",
        "test-stress-subprocs.c",
        "up_test_stress_subprocs_main",
        &[("NDEBUG", "1")],
    ),
    // Forks while other threads allocate; the children free blocks of
    // threads that do not exist in them.
    ("up_test_fork", "test-fork.c", "up_test_fork_main", &[]),
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let up = manifest.join("../../oracle/mimalloc-v3");
    let test_dir = up.join("test");
    assert!(
        test_dir.join("test-api.c").is_file(),
        "{} is missing: run `git submodule update --init oracle/mimalloc-v3`",
        test_dir.display()
    );
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for (lib, src, main, defines) in PROGRAMS {
        let file = test_dir.join(src);
        println!("cargo:rerun-if-changed={}", file.display());
        let obj = out.join(format!("{lib}.o"));
        let mut cc = c_compiler();
        cc.arg("-O1")
            .arg("-I")
            .arg(up.join("include"))
            .arg(format!("-Dmain={main}"))
            // Each program defines this helper (testhelper.h); keep the
            // archives linkable side by side.
            .arg(format!("-Dmi_run_on_thread={main}_run_on_thread"));
        for (k, v) in *defines {
            cc.arg(format!("-D{k}={v}"));
        }
        cc.arg(&file).arg("-o").arg(&obj);
        run(cc);
        archive(&out, lib, &[obj]);
    }
    println!("cargo:rustc-link-lib=pthread");
}

/// The C compiler (`CC`, default `cc`) with `CFLAGS`, for the host: this
/// crate is built on Linux only and never cross-compiled. Invoked directly,
/// so the workspace takes no build dependency for it.
fn c_compiler() -> Command {
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=CFLAGS");
    let mut c = Command::new(std::env::var("CC").unwrap_or_else(|_| "cc".to_owned()));
    c.args(["-c", "-w", "-g", "-fPIC", "-fno-omit-frame-pointer"]);
    c.args(["-ffunction-sections", "-fdata-sections"]);
    if let Ok(flags) = std::env::var("CFLAGS") {
        c.args(flags.split_whitespace());
    }
    c
}

fn run(mut cmd: Command) {
    let st = cmd
        .status()
        .unwrap_or_else(|e| panic!("cannot run {cmd:?}: {e}"));
    assert!(st.success(), "{cmd:?} failed: {st}");
}

/// `lib<name>.a` of `objs` in `out`, linked into the crate.
fn archive(out: &Path, name: &str, objs: &[PathBuf]) {
    println!("cargo:rerun-if-env-changed=AR");
    let lib = out.join(format!("lib{name}.a"));
    // `ar` appends to an archive that exists.
    let _ = std::fs::remove_file(&lib);
    let mut ar = Command::new(std::env::var("AR").unwrap_or_else(|_| "ar".to_owned()));
    ar.arg("crs").arg(&lib).args(objs);
    run(ar);
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static={name}");
}
