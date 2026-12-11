//! The C hooks a program registers (`mi_register_output`, `_error`,
//! `_deferred_free`): their signatures, the published (function, context)
//! pairs, and the one place each is called.
//!
//! A sibling of `options`, which holds the policy around the calls (the
//! re-entry guards, the heartbeat, the stderr fallback) under
//! `forbid(unsafe_code)`. The contract kept here: a pair is published as two
//! atomics, the context before the function (`Release`), and read function
//! first (`Acquire`), so a reader that sees a function sees at least the
//! context stored with it. A re-registration racing a call can pair the old
//! function with the new context, as upstream's two globals can; a program
//! that re-registers while hooks run must make either context valid for
//! either function.

use core::ffi::{c_char, c_void};
use core::sync::atomic::{AtomicPtr, Ordering};

/// C output hook signature.
pub type OutputFun = unsafe extern "C" fn(msg: *const c_char, arg: *mut c_void);
/// C error hook signature.
pub type ErrorFun = unsafe extern "C" fn(err: i32, arg: *mut c_void);
/// C deferred-free hook signature.
pub type DeferredFreeFun = unsafe extern "C" fn(force: bool, heartbeat: u64, arg: *mut c_void);

/// A (function, context) pair as two atomics. The function slot holds only
/// null or a function of the slot's hook type, stored by its `register_*`.
struct HookPair {
    f: AtomicPtr<c_void>,
    a: AtomicPtr<c_void>,
}

impl HookPair {
    const fn new() -> Self {
        HookPair {
            f: AtomicPtr::new(core::ptr::null_mut()),
            a: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    fn set(&self, f: *mut c_void, a: *mut c_void) {
        self.a.store(a, Ordering::Release);
        self.f.store(f, Ordering::Release);
    }

    /// Whether a function is registered: the function slot alone, for a
    /// caller that should not pay for the context it is not going to use.
    #[inline]
    fn is_set(&self) -> bool {
        !self.f.load(Ordering::Acquire).is_null()
    }

    /// The pair, `None` when no function is registered.
    fn load(&self) -> Option<(*mut c_void, *mut c_void)> {
        let f = self.f.load(Ordering::Acquire);
        if f.is_null() {
            return None;
        }
        Some((f, self.a.load(Ordering::Acquire)))
    }
}

static OUTPUT: HookPair = HookPair::new();
static ERROR: HookPair = HookPair::new();
static DEFERRED: HookPair = HookPair::new();

/// `mi_register_output`.
///
/// # Safety
/// `f`, if any, may be called with `arg` and a NUL-terminated message, from
/// any thread, until a later registration replaces it and every call that
/// read the old pair has returned (see the module docs for a racing
/// re-registration).
pub unsafe fn register_output(f: Option<OutputFun>, arg: *mut c_void) {
    OUTPUT.set(f.map_or(core::ptr::null_mut(), |f| f as *mut c_void), arg);
}

/// `mi_register_error`.
///
/// # Safety
/// As [`register_output`], `f` called with `arg` and an errno code.
pub unsafe fn register_error(f: Option<ErrorFun>, arg: *mut c_void) {
    ERROR.set(f.map_or(core::ptr::null_mut(), |f| f as *mut c_void), arg);
}

/// `mi_register_deferred_free`.
///
/// # Safety
/// As [`register_output`], `f` called with `arg`, a `force` flag and the
/// calling thread's heartbeat.
pub unsafe fn register_deferred_free(f: Option<DeferredFreeFun>, arg: *mut c_void) {
    DEFERRED.set(f.map_or(core::ptr::null_mut(), |f| f as *mut c_void), arg);
}

/// An output function and the context it is called with, as
/// `mi_stats_print_out` takes them: the pair [`OutputTo::new`] vouches for.
#[derive(Clone, Copy)]
pub struct OutputTo {
    f: OutputFun,
    arg: *mut c_void,
}

impl OutputTo {
    /// # Safety
    /// `f` may be called with `arg` and a NUL-terminated message, on this
    /// thread, for as long as the value or a copy is used.
    pub unsafe fn new(f: OutputFun, arg: *mut c_void) -> OutputTo {
        OutputTo { f, arg }
    }

    /// Call it with `msg`.
    pub(crate) fn call(self, msg: &str) {
        call_output_raw(self.f as *mut c_void, self.arg, msg);
    }
}

/// The registered output hook, read once.
pub(crate) struct Output(*mut c_void, *mut c_void);

impl Output {
    /// The registered pair, `None` when there is none.
    pub(crate) fn registered() -> Option<Output> {
        OUTPUT.load().map(|(f, a)| Output(f, a))
    }

    /// Call it with `msg`.
    pub(crate) fn call(&self, msg: &str) {
        call_output_raw(self.0, self.1, msg);
    }
}

/// Call `f`, an [`OutputFun`], with `msg` NUL-terminated on the stack
/// (truncated to 511 bytes).
fn call_output_raw(f: *mut c_void, a: *mut c_void, msg: &str) {
    crate::options::hook_entry();
    let bytes = msg.as_bytes();
    let mut buf = [0u8; 512];
    let n = bytes.len().min(511);
    buf[..n].copy_from_slice(&bytes[..n]);
    // SAFETY: `f` is an `OutputFun` that may be called with `a` and a
    // NUL-terminated message: the pair was registered through
    // `register_output` or made by `OutputTo::new`, both on that contract.
    // `buf` is such a message.
    unsafe {
        let fun = core::mem::transmute::<*mut c_void, OutputFun>(f);
        fun(buf.as_ptr().cast(), a);
    }
}

/// The registered error hook, read once.
pub(crate) struct Error(*mut c_void, *mut c_void);

impl Error {
    /// The registered pair, `None` when there is none.
    pub(crate) fn registered() -> Option<Error> {
        ERROR.load().map(|(f, a)| Error(f, a))
    }

    /// Call it with `err`.
    pub(crate) fn call(&self, err: i32) {
        crate::options::hook_entry();
        // SAFETY: the function slot of `ERROR` holds only `ErrorFun`s, each
        // callable with the context `register_error` stored with it (its
        // contract).
        unsafe {
            let fun = core::mem::transmute::<*mut c_void, ErrorFun>(self.0);
            fun(err, self.1);
        }
    }
}

/// Whether a deferred-free hook is registered (the function slot alone).
#[inline]
pub(crate) fn deferred_registered() -> bool {
    DEFERRED.is_set()
}

/// The registered deferred-free hook, read once.
pub(crate) struct Deferred(*mut c_void, *mut c_void);

impl Deferred {
    /// The registered pair, `None` when there is none.
    pub(crate) fn registered() -> Option<Deferred> {
        DEFERRED.load().map(|(f, a)| Deferred(f, a))
    }

    /// Call it with `force` and the thread's `heartbeat`.
    pub(crate) fn call(&self, force: bool, heartbeat: u64) {
        crate::options::hook_entry();
        // SAFETY: the function slot of `DEFERRED` holds only
        // `DeferredFreeFun`s, each callable with the context
        // `register_deferred_free` stored with it (its contract).
        unsafe {
            let fun = core::mem::transmute::<*mut c_void, DeferredFreeFun>(self.0);
            fun(force, heartbeat, self.1);
        }
    }
}
