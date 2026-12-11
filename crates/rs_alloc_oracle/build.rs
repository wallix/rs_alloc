//! Compile upstream mimalloc (`oracle/mimalloc/src/static.c`, its unity
//! translation unit) with every defined global symbol renamed `up_<name>`, so
//! upstream's `mi_*` sit beside rs_alloc-ffi's in one binary. The rename is
//! done on the object with `objcopy --redefine-syms`, which also rewrites the
//! object's own references, so internal `_mi_*` calls stay inside upstream.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let up = manifest.join("../../oracle/mimalloc");
    let src = up.join("src/static.c");
    assert!(
        src.is_file(),
        "{} is missing: run `git submodule update --init oracle/mimalloc`",
        src.display()
    );
    println!("cargo:rerun-if-changed={}", src.display());
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let obj = out.join("static.o");
    let secure = if std::env::var_os("CARGO_FEATURE_SECURE").is_some() {
        "4"
    } else {
        "0"
    };
    let mut cc = c_compiler();
    cc.arg("-O2")
        .arg("-I")
        .arg(up.join("include"))
        .args(["-DMI_DEBUG=0", "-DNDEBUG"])
        .arg(format!("-DMI_SECURE={secure}"))
        .arg(&src)
        .arg("-o")
        .arg(&obj);
    run(cc);
    let objs = [obj];
    let objcopy = std::env::var("OBJCOPY").unwrap_or_else(|_| "objcopy".to_owned());
    let mut renamed = Vec::new();
    for (i, obj) in objs.iter().enumerate() {
        let nm = Command::new("nm")
            .args(["--defined-only", "-g", "--format=posix"])
            .arg(obj)
            .output()
            .expect("nm");
        assert!(nm.status.success(), "nm failed on {}", obj.display());
        let mut map = String::new();
        for line in String::from_utf8(nm.stdout).unwrap().lines() {
            let sym = line.split_whitespace().next().unwrap();
            writeln!(map, "{sym} up_{sym}").unwrap();
        }
        let map_file = out.join(format!("rename{i}.txt"));
        std::fs::write(&map_file, map).unwrap();
        let dst = out.join(format!("up_mimalloc{i}.o"));
        let st = Command::new(&objcopy)
            .arg(format!("--redefine-syms={}", map_file.display()))
            .arg(obj)
            .arg(&dst)
            .status()
            .expect("objcopy");
        assert!(st.success(), "objcopy failed on {}", obj.display());
        renamed.push(dst);
    }
    archive(&out, "up_mimalloc", &renamed);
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
