//! Both allocators link and serve memory side by side.
#![cfg(target_os = "linux")]

use rs_alloc_oracle::{RS, UP};

#[test]
fn both_allocators_serve_and_own_their_blocks() {
    // SAFETY: plain allocation calls; each block is freed by its owner, the
    // heap blocks before their heaps are deleted.
    unsafe {
        assert_eq!((UP.mi_version)(), 30702);
        assert_eq!((RS.mi_version)(), 30702);
        let a = (RS.mi_malloc)(100);
        let b = (UP.mi_malloc)(100);
        assert!(!a.is_null() && !b.is_null());
        assert!((RS.mi_is_in_heap_region)(a));
        assert!((UP.mi_is_in_heap_region)(b));
        assert!(!(UP.mi_is_in_heap_region)(a));
        assert!(!(RS.mi_is_in_heap_region)(b));
        for api in [&RS, &UP] {
            let h = (api.mi_heap_new)();
            let c = (api.mi_heap_malloc)(h, 64);
            assert!(!c.is_null(), "{}", api.label);
            assert!((api.mi_heap_contains)(h, c), "{}", api.label);
            (api.mi_free)(c);
            (api.mi_heap_delete)(h);
        }
        (RS.mi_free)(a);
        (UP.mi_free)(b);
    }
}
