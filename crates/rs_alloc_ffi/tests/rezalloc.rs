//! The FFI crate implements heap-relative rezalloc separately from
//! `alloc_aligned::rezalloc_aligned_at`.

use rs_alloc_ffi::{mi_free, mi_heap_get_default, mi_heap_rezalloc, mi_usable_size};

/// Fill 100 bytes, shrink to 60 in place, then grow to 110. The first 60
/// bytes keep the fill. From offset 60 to the usable end, every byte is zero.
#[test]
fn heap_rezalloc_in_place_shrink_then_grow_reads_zero() {
    let h = mi_heap_get_default();
    // SAFETY: rezalloc starts with null. Each resize consumes the live
    // zero-initialized allocation, and only the final pointer is freed.
    unsafe {
        let p = mi_heap_rezalloc(h, core::ptr::null_mut(), 100).cast::<u8>();
        assert!(!p.is_null());
        core::ptr::write_bytes(p, 0xFF, 100);
        let q = mi_heap_rezalloc(h, p.cast(), 60).cast::<u8>();
        assert_eq!(q, p, "the shrink did not stay in place");
        let r = mi_heap_rezalloc(h, q.cast(), 110).cast::<u8>();
        assert!(!r.is_null());
        for i in 0..60 {
            assert_eq!(r.add(i).read(), 0xFF, "prefix lost at {i}");
        }
        for i in 60..mi_usable_size(r.cast()) {
            assert_eq!(r.add(i).read(), 0, "rezalloc tail not zero at {i}");
        }
        mi_free(r.cast());
    }
}
