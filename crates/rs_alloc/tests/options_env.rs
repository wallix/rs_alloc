//! The environment pass, which owns no memory, READS the environment
//! (`options::env`).
//!
//! The pass runs once per process, on the first option read, so the only way
//! to test it end to end is a CHILD with the variables set before it starts —
//! the same shape `foreign_free.rs` and `double_free.rs` use. The parent sets
//! both prefixes, both value grammars and a precedence conflict; the child
//! reads them back through the public `options::option_get`.

use std::process::Command;

use rs_alloc::capi::options::{option_get, option_get_size, option_is_enabled};
use rs_alloc::tooling::mimalloc as mi;

const MARKER: &str = "RS_ALLOC_OPTIONS_ENV_CHILD";

// ABI indices of mimalloc v3.7.2 (see `options::OPTION_NAMES`).
const MAX_ERRORS: usize = 19;
const MAX_WARNINGS: usize = 20;
const PURGE_DELAY: usize = 15;
const SHOW_STATS: usize = 1;
const ARENA_RESERVE: usize = 23;
const OS_TAG: usize = 18;
const MAX_SEGMENT_RECLAIM: usize = 21;
const RESERVE_OS_MEMORY: usize = 9;
#[cfg(target_os = "linux")]
const USE_NUMA_NODES: usize = 16;
const DISALLOW_OS_ALLOC: usize = 17;

fn child() -> ! {
    // Touch the allocator first, as any real process does: the pass has run
    // by the time `get` is called, whichever order the harness chose. The
    // allocation may fail: `disallow_os_alloc` is set and no arena is
    // reserved for it.
    let v = mi::malloc(64);
    // SAFETY: a live block or null, freed once.
    unsafe { mi::free(v) };

    assert_eq!(option_get(MAX_ERRORS), 7, "RS_ALLOC_MAX_ERRORS");
    assert_eq!(
        option_get(MAX_WARNINGS),
        11,
        "MIMALLOC_MAX_WARNINGS (compat prefix)"
    );
    assert_eq!(option_get(PURGE_DELAY), 5, "RS_ALLOC_ wins over MIMALLOC_");
    assert!(
        option_is_enabled(SHOW_STATS),
        "MIMALLOC_SHOW_STATS=YES (any case)"
    );
    // `mi_option_init`: a size option takes a unit suffix, or plain bytes
    // rounded up to KiB; it is stored in KiB.
    assert_eq!(
        option_get_size(ARENA_RESERVE),
        4096 * 1024,
        "RS_ALLOC_ARENA_RESERVE=4MiB"
    );
    assert_eq!(
        option_get(RESERVE_OS_MEMORY),
        1024,
        "1048576 bytes is 1024 KiB"
    );
    // Upstream's legacy name, read when the current one is unset.
    assert_eq!(option_get(DISALLOW_OS_ALLOC), 1, "MIMALLOC_LIMIT_OS_ALLOC");
    // Upstream matches environment names in any case.
    #[cfg(target_os = "linux")]
    assert_eq!(option_get(USE_NUMA_NODES), 2, "mimalloc_use_numa_nodes");
    // The one-walk pass (Linux) must keep `getenv`'s semantics exactly.
    assert_eq!(
        option_get(OS_TAG),
        3,
        "a RS_ALLOC_ value too long to be an option reads as unset: MIMALLOC_ applies"
    );
    assert_eq!(
        option_get(MAX_SEGMENT_RECLAIM),
        10,
        "a present but unparsable RS_ALLOC_ value keeps the default; MIMALLOC_ is not read"
    );
    assert_eq!(
        option_get(MAX_ERRORS),
        7,
        "a longer look-alike key does not match"
    );
    // The exit CODE is the signal: libtest captures a test's stdout and never
    // flushes it through `process::exit`, and a plain 0 is also what a
    // harness that never reached this function would return.
    std::process::exit(CHILD_OK);
}

const CHILD_OK: i32 = 42;

#[test]
#[cfg_attr(miri, ignore)] // spawns a child process
fn environment_variables_reach_the_options_table() {
    if std::env::var(MARKER).is_ok() {
        child();
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, "1")
        .env("RS_ALLOC_MAX_ERRORS", "7")
        .env("MIMALLOC_MAX_WARNINGS", " 11")
        .env("RS_ALLOC_PURGE_DELAY", "5")
        .env("MIMALLOC_PURGE_DELAY", "9")
        .env("MIMALLOC_SHOW_STATS", "YES")
        .env("RS_ALLOC_ARENA_RESERVE", "4MiB")
        .env("MIMALLOC_RESERVE_OS_MEMORY", "1048576")
        .env("MIMALLOC_LIMIT_OS_ALLOC", "1")
        .env("mimalloc_use_numa_nodes", "2")
        .env("RS_ALLOC_OS_TAG", "1".repeat(70))
        .env("MIMALLOC_OS_TAG", "3")
        .env("RS_ALLOC_DEPRECATED_MAX_SEGMENT_RECLAIM", "abc")
        .env("MIMALLOC_DEPRECATED_MAX_SEGMENT_RECLAIM", "4")
        .env("RS_ALLOC_MAX_ERRORSX", "99")
        .arg("--test-threads=1")
        .output()
        .expect("spawn child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(CHILD_OK),
        "child did not read its environment back\nstatus: {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
}
