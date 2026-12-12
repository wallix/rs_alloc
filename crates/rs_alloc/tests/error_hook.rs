//! The registered error hook: its own process, since a hook replaces the
//! default handler for every thread.
#![cfg(all(target_os = "linux", not(miri)))]

use libc::EINVAL;
use rs_alloc::capi::alloc;
use rs_alloc::capi::alloc as alloc_aligned;

/// Clear `errno`, call `f`, and return its null status and resulting `errno`.
fn errno_of(f: impl FnOnce() -> *mut u8) -> (bool, i32) {
    // SAFETY: `__errno_location` returns this thread's errno slot.
    unsafe { *libc::__errno_location() = 0 };
    let p = f();
    // SAFETY: as above.
    let e = unsafe { *libc::__errno_location() };
    (p.is_null(), e)
}

/// `_mi_error_message` hands every allocation error to a registered error
/// hook instead of the default handler. The failed allocation sets `errno`
/// itself, as upstream v3: `EINVAL` for a bad alignment, `ENOMEM` for a
/// count overflow, whose hook is told `EOVERFLOW`.
#[test]
fn allocation_errors_reach_the_error_hook() {
    use core::sync::atomic::{AtomicI32, Ordering};
    static SEEN: AtomicI32 = AtomicI32::new(0);
    unsafe extern "C" fn hook(err: i32, _arg: *mut core::ffi::c_void) {
        SEEN.store(err, Ordering::Relaxed);
    }
    // SAFETY: `hook` ignores its context and may be called from any thread.
    unsafe { rs_alloc::capi::options::register_error(Some(hook), core::ptr::null_mut()) };
    assert_eq!(
        errno_of(|| alloc_aligned::malloc_aligned(100, 3)),
        (true, EINVAL)
    );
    let invalid = SEEN.swap(0, Ordering::Relaxed);
    assert_eq!(
        errno_of(|| alloc::calloc(usize::MAX / 2, 4)),
        (true, libc::ENOMEM)
    );
    let overflow = SEEN.swap(0, Ordering::Relaxed);
    // SAFETY: no function is registered.
    unsafe { rs_alloc::capi::options::register_error(None, core::ptr::null_mut()) };
    assert_eq!(invalid, EINVAL);
    assert_eq!(overflow, libc::EOVERFLOW);
}
