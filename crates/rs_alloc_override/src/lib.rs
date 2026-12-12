//! `malloc`/`free`/`operator new` interposition (mirrors upstream
//! `alloc-override.c`) on the v3 core. This crate is how the 1:1 corpus loads us unmodified:
//! `LD_PRELOAD=librs_alloc_override.so <benchmark>`.
//!
//! Unix-only by design: on Windows these exports would hijack every process
//! that links the workspace (upstream's redirection DLL is not ported), so the Windows build of
//! this crate exports nothing.

#![deny(missing_docs)]

pub use rs_alloc_ffi::mi_version;

#[cfg(unix)]
mod unix_override {
    use core::ffi::{c_char, c_int, c_void};
    use rs_alloc::capi::alloc;
    use rs_alloc::capi::free;
    use rs_alloc::capi::process;

    // The allocating exports below are `unsafe extern "C"` although none of
    // them has a precondition. A definition of a symbol the standard library
    // itself links against is compared with that symbol's libc declaration
    // (`suspicious_runtime_symbol_definitions`, Rust 1.99), and those are
    // `unsafe extern "C"`. The qualifier is part of the function's Rust type
    // only: the calling convention and the code generated are the same.

    /// `malloc`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
        alloc::malloc(size).cast()
    }

    /// `calloc`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
        alloc::calloc(count, size).cast()
    }

    /// `realloc`.
    ///
    /// # Safety
    /// libc contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
        // SAFETY: forwarded libc contract.
        unsafe { alloc::realloc(p.cast(), newsize).cast() }
    }

    /// `free`.
    ///
    /// # Safety
    /// libc contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn free(p: *mut c_void) {
        // SAFETY: forwarded libc contract.
        unsafe { free::free(p.cast()) }
    }

    /// `posix_memalign`.
    ///
    /// # Safety
    /// libc contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn posix_memalign(
        out: *mut *mut c_void,
        align: usize,
        size: usize,
    ) -> c_int {
        // SAFETY: forwarded libc contract. `posix_memalign_impl` so this
        // export is the body instead of a cross-crate `extern "C"` call.
        unsafe { rs_alloc_ffi::posix_memalign_impl(out, align, size) }
    }

    /// `memalign`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn memalign(align: usize, size: usize) -> *mut c_void {
        alloc::malloc_aligned(size, align).cast()
    }

    /// `aligned_alloc`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn aligned_alloc(align: usize, size: usize) -> *mut c_void {
        alloc::malloc_aligned(size, align).cast()
    }

    /// `valloc`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn valloc(size: usize) -> *mut c_void {
        alloc::malloc_aligned(size, rs_alloc::capi::os::os_page_size()).cast()
    }

    /// `pvalloc`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn pvalloc(size: usize) -> *mut c_void {
        rs_alloc_ffi::pvalloc_impl(size)
    }

    /// `malloc_usable_size`.
    ///
    /// # Safety
    /// libc contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn malloc_usable_size(p: *mut c_void) -> usize {
        // SAFETY: forwarded libc contract.
        unsafe { free::usable_size(p.cast()) }
    }

    /// `reallocarray`.
    ///
    /// # Safety
    /// libc contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn reallocarray(
        p: *mut c_void,
        count: usize,
        size: usize,
    ) -> *mut c_void {
        // SAFETY: forwarded libc contract.
        unsafe { rs_alloc_ffi::mi_reallocarray(p, count, size) }
    }

    /// `strdup`.
    ///
    /// # Safety
    /// libc contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn strdup(s: *const c_char) -> *mut c_char {
        // SAFETY: forwarded libc contract.
        unsafe { rs_alloc_ffi::mi_strdup(s) }
    }

    /// `strndup`.
    ///
    /// # Safety
    /// libc contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn strndup(s: *const c_char, n: usize) -> *mut c_char {
        // SAFETY: forwarded libc contract.
        unsafe { rs_alloc_ffi::mi_strndup(s, n) }
    }

    // C++ operator new/delete (Itanium-mangled export names — what a C++
    // benchmark's calls resolve to under LD_PRELOAD).

    /// `operator new(size_t)`.
    #[unsafe(export_name = "_Znwm")]
    pub extern "C" fn cpp_new(size: usize) -> *mut c_void {
        // `new_impl` so this export IS the body, not a cross-crate call.
        rs_alloc_ffi::new_impl(size)
    }

    /// `operator new[](size_t)`.
    #[unsafe(export_name = "_Znam")]
    pub extern "C" fn cpp_new_arr(size: usize) -> *mut c_void {
        // `new_impl` so this export IS the body, not a cross-crate call.
        rs_alloc_ffi::new_impl(size)
    }

    // libstdc++ implements nothrow new by catching exceptions from throwing
    // new. Our throwing new aborts on OOM, so the nothrow overloads need
    // their own handlers. Upstream's `mi_new_nothrow` and
    // `mi_new_aligned_nothrow` use the `std::get_new_handler` loop. These
    // exports skip that loop and ignore the reference to the empty tag type.

    /// Like the throwing form's `new_oom`, collect once and retry.
    /// Return null if the retry fails.
    #[cold]
    #[inline(never)]
    fn new_nothrow_oom(size: usize) -> *mut u8 {
        process::collect(true);
        alloc::malloc(size)
    }

    /// A retry cannot satisfy a non-power-of-two alignment. Otherwise,
    /// collect once and retry. The throwing aligned form aborts without
    /// collecting.
    #[cold]
    #[inline(never)]
    fn new_aligned_nothrow_oom(size: usize, align: usize) -> *mut u8 {
        if !align.is_power_of_two() {
            return core::ptr::null_mut();
        }
        process::collect(true);
        alloc::malloc_aligned(size, align)
    }

    #[inline]
    fn new_nothrow(size: usize) -> *mut c_void {
        let p = alloc::malloc(size);
        if p.is_null() {
            new_nothrow_oom(size)
        } else {
            p
        }
        .cast()
    }

    /// Aligned nothrow calls are rare enough to skip `new_aligned_impl`'s
    /// power-of-two fast path.
    #[inline]
    fn new_aligned_nothrow(size: usize, align: usize) -> *mut c_void {
        let p = alloc::malloc_aligned(size, align);
        if p.is_null() {
            return new_aligned_nothrow_oom(size, align).cast();
        }
        p.cast()
    }

    /// `operator new(size_t, const std::nothrow_t&)`.
    #[unsafe(export_name = "_ZnwmRKSt9nothrow_t")]
    pub extern "C" fn cpp_new_nothrow(size: usize, _tag: *const c_void) -> *mut c_void {
        new_nothrow(size)
    }

    /// `operator new[](size_t, const std::nothrow_t&)`.
    #[unsafe(export_name = "_ZnamRKSt9nothrow_t")]
    pub extern "C" fn cpp_new_arr_nothrow(size: usize, _tag: *const c_void) -> *mut c_void {
        new_nothrow(size)
    }

    /// `operator new(size_t, align_val_t, const std::nothrow_t&)`.
    #[unsafe(export_name = "_ZnwmSt11align_val_tRKSt9nothrow_t")]
    pub extern "C" fn cpp_new_aligned_nothrow(
        size: usize,
        align: usize,
        _tag: *const c_void,
    ) -> *mut c_void {
        new_aligned_nothrow(size, align)
    }

    /// `operator new[](size_t, align_val_t, const std::nothrow_t&)`.
    #[unsafe(export_name = "_ZnamSt11align_val_tRKSt9nothrow_t")]
    pub extern "C" fn cpp_new_arr_aligned_nothrow(
        size: usize,
        align: usize,
        _tag: *const c_void,
    ) -> *mut c_void {
        new_aligned_nothrow(size, align)
    }

    /// `operator delete(void*)`.
    ///
    /// # Safety
    /// C++ contract.
    #[unsafe(export_name = "_ZdlPv")]
    pub unsafe extern "C" fn cpp_delete(p: *mut c_void) {
        // SAFETY: forwarded contract.
        unsafe { free::free(p.cast()) }
    }

    /// `operator delete[](void*)`.
    ///
    /// # Safety
    /// C++ contract.
    #[unsafe(export_name = "_ZdaPv")]
    pub unsafe extern "C" fn cpp_delete_arr(p: *mut c_void) {
        // SAFETY: forwarded contract.
        unsafe { free::free(p.cast()) }
    }

    /// sized `operator delete(void*, size_t)`.
    ///
    /// # Safety
    /// C++ contract.
    #[unsafe(export_name = "_ZdlPvm")]
    pub unsafe extern "C" fn cpp_delete_sized(p: *mut c_void, size: usize) {
        // SAFETY: forwarded contract.
        unsafe { free::free_sized(p.cast(), size) }
    }

    /// sized `operator delete[](void*, size_t)`.
    ///
    /// # Safety
    /// C++ contract.
    #[unsafe(export_name = "_ZdaPvm")]
    pub unsafe extern "C" fn cpp_delete_arr_sized(p: *mut c_void, size: usize) {
        // SAFETY: forwarded contract.
        unsafe { free::free_sized(p.cast(), size) }
    }

    /// aligned `operator new(size_t, align_val_t)`.
    #[unsafe(export_name = "_ZnwmSt11align_val_t")]
    pub extern "C" fn cpp_new_aligned(size: usize, align: usize) -> *mut c_void {
        // `new_aligned_impl`, for the reason the unaligned `new` uses `new_impl`.
        rs_alloc_ffi::new_aligned_impl(size, align)
    }

    /// aligned `operator new[](size_t, align_val_t)`.
    #[unsafe(export_name = "_ZnamSt11align_val_t")]
    pub extern "C" fn cpp_new_arr_aligned(size: usize, align: usize) -> *mut c_void {
        // `new_aligned_impl`, for the reason the unaligned `new` uses `new_impl`.
        rs_alloc_ffi::new_aligned_impl(size, align)
    }

    /// aligned `operator delete(void*, align_val_t)`.
    ///
    /// # Safety
    /// C++ contract.
    #[unsafe(export_name = "_ZdlPvSt11align_val_t")]
    pub unsafe extern "C" fn cpp_delete_aligned(p: *mut c_void, _align: usize) {
        // SAFETY: forwarded contract.
        unsafe { free::free(p.cast()) }
    }

    /// aligned `operator delete[](void*, align_val_t)`.
    ///
    /// # Safety
    /// C++ contract.
    #[unsafe(export_name = "_ZdaPvSt11align_val_t")]
    pub unsafe extern "C" fn cpp_delete_arr_aligned(p: *mut c_void, _align: usize) {
        // SAFETY: forwarded contract.
        unsafe { free::free(p.cast()) }
    }

    /// Allocation aliases from mimalloc's `alloc-override.c`. Programs and
    /// hooks can call `__libc_*` directly to bypass an interposer. Forwarding
    /// those calls keeps allocations on the same heap as the override's
    /// `free`. Calls bound inside glibc stay there.
    ///
    /// The override omits `__libc_cfree`. glibc 2.26 removed the public
    /// `cfree` interface.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    mod glibc {
        use super::{alloc, c_int, c_void, free};

        /// `__libc_malloc`.
        #[unsafe(no_mangle)]
        pub extern "C" fn __libc_malloc(size: usize) -> *mut c_void {
            alloc::malloc(size).cast()
        }

        /// `__libc_calloc`.
        #[unsafe(no_mangle)]
        pub extern "C" fn __libc_calloc(count: usize, size: usize) -> *mut c_void {
            alloc::calloc(count, size).cast()
        }

        /// `__libc_realloc`.
        ///
        /// # Safety
        /// libc contract.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn __libc_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
            // SAFETY: forwarded libc contract.
            unsafe { alloc::realloc(p.cast(), newsize).cast() }
        }

        /// `__libc_free`.
        ///
        /// # Safety
        /// libc contract.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn __libc_free(p: *mut c_void) {
            // SAFETY: forwarded libc contract.
            unsafe { free::free(p.cast()) }
        }

        /// `__libc_memalign`.
        #[unsafe(no_mangle)]
        pub extern "C" fn __libc_memalign(align: usize, size: usize) -> *mut c_void {
            alloc::malloc_aligned(size, align).cast()
        }

        /// `__libc_valloc`.
        #[unsafe(no_mangle)]
        pub extern "C" fn __libc_valloc(size: usize) -> *mut c_void {
            alloc::malloc_aligned(size, rs_alloc::capi::os::os_page_size()).cast()
        }

        /// `__libc_pvalloc`.
        #[unsafe(no_mangle)]
        pub extern "C" fn __libc_pvalloc(size: usize) -> *mut c_void {
            rs_alloc_ffi::pvalloc_impl(size)
        }

        /// mimalloc exports this spelling for `posix_memalign`. glibc
        /// exports only the public spelling.
        ///
        /// # Safety
        /// libc contract.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn __posix_memalign(
            out: *mut *mut c_void,
            align: usize,
            size: usize,
        ) -> c_int {
            // SAFETY: forwarded libc contract.
            unsafe { rs_alloc_ffi::posix_memalign_impl(out, align, size) }
        }
    }
}
