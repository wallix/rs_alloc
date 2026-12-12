//! The os-layer logic runs under miri against the mock prim backend
//! (`cargo +nightly miri test --test prim_miri`). Native semantics (zeroing,
//! decommit faults, TLS destructors) are covered by `tests/prim.rs` instead —
//! the mock deliberately does not model them.

#![cfg(miri)]

use rs_alloc::tooling::arena::ARENA_ALIGNMENT;
use rs_alloc::tooling::os;

#[test]
fn aligned_alloc_free_under_miri() {
    let b = os::os_alloc_aligned(64 * 1024, ARENA_ALIGNMENT, true, false).unwrap();
    assert_eq!((b.base() as usize) % ARENA_ALIGNMENT, 0);
    // SAFETY: committed mock block; touch both ends so miri validates the range.
    unsafe {
        b.base().write(1);
        b.base().add(b.size() - 1).write(2);
    }
    os::os_free(b).unwrap();
}

#[test]
fn page_rounding() {
    assert_eq!(os::page_align_up(1), os::os_page_size());
    assert_eq!(os::page_align_up(os::os_page_size()), os::os_page_size());
    assert_eq!(
        os::page_align_up(os::os_page_size() + 1),
        2 * os::os_page_size()
    );
}
