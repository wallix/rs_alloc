//! A free of a pointer this allocator never returned (residual risk R-001
//! of the threat model).
//!
//! Under `secure` (upstream's `MI_FREE_IS_CHECKED`) every free resolves its
//! pointer through the page map, which knows only the allocator's own
//! pages: a foreign pointer is reported (`EINVAL`, "invalid pointer") and
//! ignored, as upstream v3 does, before any metadata is derived from it.
//! Without `secure` a free trusts the metadata its pointer's area holds,
//! as upstream's release build: nothing to test there.
//!
//! The free runs in a child process, whose stderr carries the report, and
//! which survives it.
#![cfg(all(feature = "secure", not(miri)))]

use std::process::Command;

use rs_alloc::tooling::mimalloc as mi;

const MARKER: &str = "RS_ALLOC_FOREIGN_FREE_CHILD";
const SURVIVED: &str = "child survived";

/// The child: hand `free` an address the allocator never returned.
///
/// A static's address is a real, readable, mapped address (so the failure
/// mode under test is "wrong metadata", not "segfault on the lookup"), and
/// it never lies in a page of the allocator.
fn child_foreign_free() -> ! {
    static NOT_OURS: [u64; 64] = [0; 64];
    let foreign = (&raw const NOT_OURS).cast::<u8>().cast_mut();

    // Allocate first so the page map holds pages: an empty one would make
    // this pass for the wrong reason.
    let real = mi::malloc(128);
    assert!(!real.is_null(), "child: malloc failed");

    // SAFETY: deliberately violating free's contract, which is the point of
    // the test: the checked lookup refuses the pointer before anything is
    // read through it.
    unsafe { mi::free(foreign) };
    // The allocator still works, and the static is untouched.
    assert!(NOT_OURS.iter().all(|&w| w == 0));
    // SAFETY: a live block, freed once.
    unsafe { mi::free(real) };
    println!("{SURVIVED}");
    std::process::exit(0);
}

#[test]
fn a_foreign_pointer_is_reported_and_ignored() {
    if std::env::var(MARKER).is_ok() {
        child_foreign_free();
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .env(MARKER, "1")
        .env("MIMALLOC_SHOW_ERRORS", "1")
        .args(["--test-threads=1", "--nocapture"])
        .output()
        .expect("spawn child");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && combined.contains(SURVIVED),
        "the child died on a foreign free ({}):\n{combined}",
        out.status
    );
    assert!(
        combined.contains("invalid pointer"),
        "the foreign free was not reported:\n{combined}"
    );
}
