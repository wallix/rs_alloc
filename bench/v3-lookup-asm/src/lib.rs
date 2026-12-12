//! The v3 page lookups of `rs_alloc` as exported
//! symbols, for `bench/v3-lookup-asm.sh` to disassemble beside upstream's
//! (`probe.c`). Each probe is the lookup inlined at a call site, as the free
//! path will have it.

use core::ptr;
use rs_alloc::tooling::page_map;

/// `mi_ptr_page`: the lookup of a known-live block.
///
/// # Safety
/// `p` is null or points into a live page of the v3 core.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_v3_ptr_page(p: *const u8) -> *mut page_map::Page {
    // SAFETY: the caller's contract is `ptr_page`'s.
    unsafe { page_map::ptr_page(p) }.map_or(ptr::null_mut(), ptr::NonNull::as_ptr)
}

/// `mi_checked_ptr_page`: the page map lookup of any address.
#[unsafe(no_mangle)]
pub extern "C" fn rs_v3_checked_ptr_page(p: *const u8) -> *mut page_map::Page {
    page_map::safe_ptr_page(p).map_or(ptr::null_mut(), ptr::NonNull::as_ptr)
}
