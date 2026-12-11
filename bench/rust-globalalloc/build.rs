// `--features upstream` links the oracle's mimalloc as a static archive that
// bench/rust-globalalloc.sh builds into $UP_STATIC_DIR/libmimalloc.a.
fn main() {
    println!("cargo::rerun-if-env-changed=UP_STATIC_DIR");
    if std::env::var_os("CARGO_FEATURE_UPSTREAM").is_some() {
        let d = std::env::var("UP_STATIC_DIR").expect("UP_STATIC_DIR: directory of libmimalloc.a");
        println!("cargo::rustc-link-search=native={d}");
        println!("cargo::rustc-link-lib=static=mimalloc");
        println!("cargo::rerun-if-changed={d}/libmimalloc.a");
    }
}
