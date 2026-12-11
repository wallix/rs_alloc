//! Both allocators link and serve memory side by side.
#![cfg(target_os = "linux")]

use rs_alloc_oracle::{RS, UP};

#[test]
fn both_allocators_serve_and_own_their_blocks() {
    // SAFETY: plain allocation calls; each block is freed by its owner.
    unsafe {
        assert_eq!((UP.mi_version)(), 20405);
        let a = (RS.mi_malloc)(100);
        let b = (UP.mi_malloc)(100);
        assert!(!a.is_null() && !b.is_null());
        assert!((RS.mi_is_in_heap_region)(a));
        assert!((UP.mi_is_in_heap_region)(b));
        assert!(!(UP.mi_is_in_heap_region)(a));
        (RS.mi_free)(a);
        (UP.mi_free)(b);
    }
}
