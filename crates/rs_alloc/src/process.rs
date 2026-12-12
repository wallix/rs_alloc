//! The process lifecycle of the v3 core (upstream `src/heap/process.c`):
//! `mi_process_init` when the image loads, `mi_process_done` at exit,
//! `mi_thread_set_in_threadpool`.

use core::sync::atomic::{AtomicBool, Ordering};

use super::arena::subproc_main;
use super::subproc::{SubprocId, subproc_current};
use super::theap::{theap_default, thread_id};
use crate::options::{DESTROY_ON_EXIT, option_get_clamp, option_is_enabled};
use crate::options::{
    RESERVE_HUGE_OS_PAGES, RESERVE_HUGE_OS_PAGES_AT, RESERVE_OS_MEMORY, SHOW_STATS, VERBOSE,
};

/// `_mi_process.process_is_initialized`.
static PROCESS_INIT: AtomicBool = AtomicBool::new(false);
/// `_mi_process.process_done_is_called`.
static PROCESS_DONE: AtomicBool = AtomicBool::new(false);

/// `mi_process_init`: initialise the process, once: the options, the
/// process clock, the calling thread's main theap, the exit hook, and the
/// reservations the options ask for. The loader runs it where
/// `PROCESS_ATTACH` is linked in.
pub fn process_init() {
    if !PROCESS_INIT.swap(true, Ordering::AcqRel) {
        process_init_once();
    }
}

/// `mi_process_init_once`.
fn process_init_once() {
    crate::options::verbose_message(format_args!("process init: 0x{:x}\n", thread_id()));
    // `_mi_options_init`.
    crate::options::guarded_init();
    if option_is_enabled(VERBOSE) {
        crate::options::options_print();
    }
    crate::stats::stats_init();
    // `mi_thread_init`; registers the fork handlers. Out of memory, a
    // later allocation retries.
    let _ = super::theap::thread_init();
    // SAFETY: `auto_process_done` is a plain function, safe to call at exit.
    #[cfg(all(unix, feature = "std", not(miri)))]
    let _ = unsafe { libc::atexit(auto_process_done) };
    // A reservation that fails has warned; the process goes on without it.
    let pages = option_get_clamp(RESERVE_HUGE_OS_PAGES, 0, 128 * 1024) as usize;
    if pages > 0 {
        let reserve_at = option_get_clamp(RESERVE_HUGE_OS_PAGES_AT, -1, i64::from(i32::MAX)) as i32;
        let timeout = pages.saturating_mul(500);
        let subproc = subproc_current();
        let _ = if reserve_at == -1 {
            super::arena::reserve_huge_os_pages_interleave(subproc, pages, 0, timeout)
        } else {
            super::arena::reserve_huge_os_pages_at(subproc, pages, reserve_at, timeout)
        };
    }
    let size = crate::options::option_get_size(RESERVE_OS_MEMORY);
    if size > 0 {
        let _ = super::arena::reserve_os_memory(subproc_current(), size, true, true);
    }
}

/// `_mi_auto_process_init`: [`process_init`] on the thread that loads the
/// allocator, then a new key for its theap's random context if the OS had
/// no randomness for it.
#[cfg(all(any(unix, windows), feature = "std"))]
extern "C" fn auto_process_init() {
    process_init();
    theap_default().random_reinit_if_weak();
}

/// Has the loader run [`auto_process_init`] (`mi_process_attach`, the
/// constructor of upstream's `prim.c`): a function pointer in the section
/// of the image's initialisers.
#[cfg(all(any(unix, windows), feature = "std"))]
#[used]
#[cfg_attr(
    any(target_os = "macos", target_os = "ios"),
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(windows, unsafe(link_section = ".CRT$XCU"))]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "ios", windows)),
    unsafe(link_section = ".init_array")
)]
static PROCESS_ATTACH: extern "C" fn() = auto_process_init;

/// `mi_process_done`: once, and only after [`process_init`]. Collects the
/// calling thread's default theap; under `destroy_on_exit` gives the memory
/// of every arena back and forgets the page map, else prints the main
/// subprocess's statistics under `show_stats` or `verbose`.
///
/// # Safety
/// Under `destroy_on_exit`, the process is shutting down: no block of this
/// allocator, no heap or theap and no heap handle is used, freed or dropped
/// afterwards, and no other thread is in the allocator meanwhile. Without
/// the option there is nothing to vouch for.
pub unsafe fn process_done() {
    if !PROCESS_INIT.load(Ordering::Acquire) || PROCESS_DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    let theap = theap_default();
    if theap.is_initialized() && theap.handle_is_valid() {
        super::pages::theap_collect(theap, true);
    }
    if option_is_enabled(DESTROY_ON_EXIT) {
        // SAFETY: the caller's contract.
        unsafe { super::subproc::subprocs_unsafe_destroy_all() };
    } else if option_is_enabled(SHOW_STATS) || option_is_enabled(VERBOSE) {
        if theap.is_initialized() && theap.handle_is_valid() {
            crate::stats::theap_stats_merge_to_heap(theap);
        }
        crate::stats::heap_stats_merge_to_subproc(subproc_main().heap_main());
        crate::stats::subproc_stats_print_out(SubprocId::main(), None);
    }
    crate::options::verbose_message(format_args!("process done\n"));
}

/// `_mi_auto_process_done`: [`process_done`] at exit, unless
/// `destroy_on_exit` is above 1.
#[cfg(all(unix, feature = "std", not(miri)))]
extern "C" fn auto_process_done() {
    if crate::options::option_get(DESTROY_ON_EXIT) > 1 {
        return;
    }
    // SAFETY: the process is exiting. `destroy_on_exit` was set by the
    // environment (`MIMALLOC_DESTROY_ON_EXIT`, the operator's word) or by
    // `set_destroy_on_exit`, whose caller vouched for `process_done`'s
    // contract at exit.
    unsafe { process_done() };
}

/// `mi_option_set(mi_option_destroy_on_exit, value)`, or with `default`
/// `mi_option_set_default`: the one way to set `destroy_on_exit`, which
/// [`crate::options::option_set`] refuses.
///
/// # Safety
/// For a value of 1 or more, the caller vouches for the contract of
/// [`process_done`] at every point it may run from now on: its explicit
/// calls, and for a value of 1 the exit hook, when other threads must have
/// left the allocator and nothing may use a block afterwards.
pub unsafe fn set_destroy_on_exit(value: i64, default: bool) {
    if default {
        crate::options::set_default_raw(DESTROY_ON_EXIT, value);
    } else {
        crate::options::set_raw(DESTROY_ON_EXIT, value);
    }
}

/// `mi_thread_init`: initialise the calling thread (its main theap), as
/// its first allocation would.
pub fn thread_init() {
    // Out of memory, a later allocation retries.
    let _ = super::theap::thread_init();
}

/// `mi_thread_set_in_threadpool`: the calling thread is a pool worker. A
/// free there does not reclaim pages of other threads, and its theaps made
/// from now on retain a quarter of the full pages.
pub fn thread_set_in_threadpool() {
    thread_init();
    super::theap::set_in_threadpool();
}
