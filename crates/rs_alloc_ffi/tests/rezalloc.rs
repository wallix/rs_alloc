//! The heap rezallocs zero from the old size: `mi_heap_rezalloc_sized` from
//! the size it is given, the deprecated unsized `mi_heap_rezalloc` from the
//! block's usable size.

use rs_alloc_ffi::{
    mi_free, mi_heap_main, mi_heap_rezalloc, mi_heap_rezalloc_sized, mi_usable_size,
};

/// The bytes `from..to` at `p` all hold `v`.
///
/// # Safety
/// `p` readable for `to` bytes.
unsafe fn all(p: *const u8, from: usize, to: usize, v: u8) -> bool {
    // SAFETY: the caller's contract.
    (from..to).all(|i| unsafe { p.add(i).read() } == v)
}

#[test]
fn heap_rezalloc_zeroes_from_the_old_size() {
    let h = mi_heap_main();
    // SAFETY: the main heap; each resize consumes the live block it is given
    // and only the final one is freed.
    unsafe {
        let p = mi_heap_rezalloc_sized(h, core::ptr::null_mut(), 0, 100).cast::<u8>();
        assert!(!p.is_null());
        let u = mi_usable_size(p.cast());
        core::ptr::write_bytes(p, 0xFF, u);
        let q = mi_heap_rezalloc_sized(h, p.cast(), 60, u).cast::<u8>();
        assert_eq!(q, p, "a resize to the usable size stays in place");
        assert!(all(q, 0, 60, 0xFF), "prefix lost");
        assert!(all(q, 60, u, 0), "tail past the old size not zero");
        core::ptr::write_bytes(q, 0xFF, u);
        let r = mi_heap_rezalloc(h, q.cast(), 4 * u).cast::<u8>();
        assert!(!r.is_null());
        assert!(all(r, 0, u, 0xFF), "prefix lost");
        assert!(all(r, u, mi_usable_size(r.cast()), 0), "tail not zero");
        mi_free(r.cast());
    }
}
