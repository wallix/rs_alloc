//! Registry-backed mock prim for miri: the layers above (os, page,
//! segment logic) run under miri against this backend because real FFI cannot.
//!
//! Fidelity notes (what the mock does and does not model):
//! - alloc/free with real alignment via over-aligned `std::alloc` layouts;
//!   double/invalid frees are caught by the registry.
//! - commit/decommit/reset are bookkeeping no-ops (decommit reports
//!   `needs_recommit = false`, contents preserved — weaker than any real OS;
//!   zeroing invariants are therefore NOT provable under the mock and belong
//!   to the native integration tests).
//! - TLS destructors run at thread exit, when the thread's value map drops,
//!   once per slot with a non-null value.

use core::ffi::c_void;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::{Alloc, MemConfig, PrimError, Range, Reservation, Span, TlsDtor};

const MOCK_PAGE: usize = 4096;
/// Synthetic error code for mock failures.
const MERR: PrimError = 0xDEAD;

fn registry() -> &'static Mutex<HashMap<usize, std::alloc::Layout>> {
    static REG: std::sync::OnceLock<Mutex<HashMap<usize, std::alloc::Layout>>> =
        std::sync::OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn prim_mem_init() -> MemConfig {
    MemConfig {
        page_size: MOCK_PAGE,
        alloc_granularity: MOCK_PAGE,
        os_large_page_size: 0,
        os_has_overcommit: false,
        has_partial_free: false,
    }
}

pub(super) fn prim_alloc(
    size: usize,
    try_alignment: usize,
    _commit: bool,
    _allow_large: bool,
) -> Result<Alloc, PrimError> {
    let align = try_alignment.max(MOCK_PAGE);
    let layout = std::alloc::Layout::from_size_align(size, align).map_err(|_| MERR)?;
    // SAFETY: layout has non-zero size per the prim contract (size > 0).
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    if p.is_null() {
        return Err(MERR);
    }
    registry().lock().unwrap().insert(p as usize, layout);
    Ok(Alloc {
        ptr: p,
        is_large: false,
        is_zero: true,
    })
}

pub(super) fn prim_free(res: Reservation) -> Result<(), PrimError> {
    let (ptr_, _) = res.into_raw_parts();
    let layout = registry()
        .lock()
        .unwrap()
        .remove(&(ptr_ as usize))
        .ok_or(MERR)?;
    // SAFETY: the registry held this ptr/layout pair from `alloc_zeroed`;
    // removing it makes this the one free.
    unsafe { std::alloc::dealloc(ptr_, layout) };
    Ok(())
}

pub(super) fn prim_commit(_span: &Span<'_>) -> Result<bool, PrimError> {
    Ok(false)
}

pub(super) fn prim_decommit(_range: &Range<'_>) -> Result<bool, PrimError> {
    Ok(false)
}

pub(super) fn prim_reset(_range: &Range<'_>) -> Result<(), PrimError> {
    Ok(())
}

pub(super) fn prim_protect(_range: &Range<'_>, _on: bool) -> Result<(), PrimError> {
    Ok(())
}

pub(super) fn range_is_reserved(ptr: *const u8, size: usize) -> bool {
    let start = ptr as usize;
    let Some(end) = start.checked_add(size) else {
        return false;
    };
    let Ok(reg) = registry().lock() else {
        return false;
    };
    let mut a = start;
    while a < end {
        let Some((&base, layout)) = reg.iter().find(|&(&b, l)| a >= b && a - b < l.size()) else {
            return false;
        };
        a = base.saturating_add(layout.size());
        if a <= start {
            return false;
        }
    }
    true
}

pub(super) fn prim_numa_node_count() -> usize {
    1
}

pub(super) fn prim_thread_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    std::thread_local! {
        static ID: usize = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    ID.with(|id| *id)
}

pub(super) fn prim_clock_now() -> u64 {
    // Deterministic monotonic stand-in (miri forbids real clocks by default).
    static TICKS: AtomicU64 = AtomicU64::new(0);
    TICKS.fetch_add(1, Ordering::Relaxed)
}

pub(super) struct TlsSlotImpl(usize);

/// The destructor of each slot that has one.
fn tls_dtors() -> &'static Mutex<HashMap<usize, TlsDtor>> {
    static DTORS: std::sync::OnceLock<Mutex<HashMap<usize, TlsDtor>>> = std::sync::OnceLock::new();
    DTORS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn tls_new(dtor: Option<TlsDtor>) -> Option<TlsSlotImpl> {
    static NEXT_SLOT: AtomicUsize = AtomicUsize::new(1);
    let slot = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
    if let Some(dtor) = dtor {
        tls_dtors().lock().unwrap().insert(slot, dtor);
    }
    Some(TlsSlotImpl(slot))
}

/// A thread's slot values. Its drop at thread exit runs the destructor of
/// each slot with a non-null value, as `pthread_key_create` has it.
struct TlsValues(std::cell::RefCell<HashMap<usize, usize>>);

impl Drop for TlsValues {
    fn drop(&mut self) {
        for (slot, value) in self.0.get_mut().drain() {
            let dtor = tls_dtors().lock().unwrap().get(&slot).copied();
            if let Some(dtor) = dtor
                && value != 0
            {
                // SAFETY: the slot's own destructor, with the value its
                // thread set, once: the value left the map.
                unsafe { dtor(value as *mut c_void) };
            }
        }
    }
}

std::thread_local! {
    static TLS: TlsValues = TlsValues(std::cell::RefCell::new(HashMap::new()));
}

/// Null once the thread's values are being dropped.
pub(super) fn tls_get(slot: &TlsSlotImpl) -> *mut c_void {
    TLS.try_with(|m| *m.0.borrow().get(&slot.0).unwrap_or(&0))
        .unwrap_or(0) as *mut c_void
}

/// Nothing once the thread's values are being dropped: no destructor would
/// run for the value.
pub(super) fn tls_set(slot: &TlsSlotImpl, value: *mut c_void) {
    let _ = TLS.try_with(|m| m.0.borrow_mut().insert(slot.0, value as usize));
}

pub(super) fn tls_raw(slot: &TlsSlotImpl) -> usize {
    slot.0
}

pub(super) fn tls_from_raw(raw: usize) -> TlsSlotImpl {
    TlsSlotImpl(raw)
}
