//! Guarded sampling of the v3 core (upstream `src/profile/sample-guarded.c`,
//! the sampling of `src/profile/sample-profile.c` without the profiler,
//! `include/mimalloc/profile/sample-guarded.h` and `sample-profile.h`):
//! `MI_GUARDED` with `MI_SAMPLE=1`, built with the `guarded` feature.
//!
//! A theap counts the bytes requested from it against `sample_countdown`.
//! The fast path does not count: a page counts its allocations
//! (`alloc_count`) and the generic path adds them to the countdown in
//! batches (`pages::page_update_sample_countdown`). When the countdown does
//! not cover a request that reaches the generic path, the allocation is a
//! sample: one in every `guarded_sample_rate` requested bytes whose size is
//! within `guarded_min`..`guarded_max` gets a block of whole OS pages whose
//! last page is protected, the object placed right in front of it
//! ([`theap_malloc_guarded`]). The first word of such a block is
//! [`BLOCK_TAG_GUARDED`] and its page has interior pointers; a free lifts the
//! protection ([`page_block_unguard`]) before the block joins a free list.

use core::ptr::{self, NonNull};

use super::page::{
    Block, GUARDED, MAX_ALIGN_SIZE, MAX_ALLOC_SIZE, PADDING_SIZE, PAGE_MAX_OVERALLOC_ALIGN, Page,
};
use super::pages::malloc_generic_no_sample;
use super::theap::Theap;
use crate::prim::{ENOMEM, EOVERFLOW};

/// `MI_SAMPLE_RATE_MAX`.
const SAMPLE_RATE_MAX: usize = usize::MAX / 4;
/// `MI_SAMPLE_COUNTDOWN_MAX`.
pub const SAMPLE_COUNTDOWN_MAX: usize = MAX_ALLOC_SIZE;
/// `MI_BLOCK_TAG_ALIGNED`: the first word of a block whose interior
/// pointer (an aligned allocation) is at least a word in.
pub const BLOCK_TAG_ALIGNED: usize = 0;
/// `MI_BLOCK_TAG_GUARDED`: the first word of a guarded block.
pub const BLOCK_TAG_GUARDED: usize = !BLOCK_TAG_ALIGNED;
/// `MI_UNSAFE_GUARDED_PRECISE`: a guarded object is rounded up to
/// `MAX_ALIGN_SIZE`, so its pointer stays aligned.
const UNSAFE_GUARDED_PRECISE: bool = false;

/// `x` rounded up to a multiple of `a`, a power of two.
#[inline]
const fn align_up(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}

// ---------------------------------------------------------------------------
// The sample countdown (`sample-profile.h`, `sample-profile.c`)
// ---------------------------------------------------------------------------

impl Theap {
    /// `mi_theap_sample_countdown_sub`: count `requested` bytes against the
    /// countdown; the bytes beyond it go to `sample_requested`.
    pub fn sample_countdown_sub(&self, requested: u64) {
        let countdown = self.sample_countdown.get();
        match usize::try_from(requested) {
            Ok(r) if r <= countdown => self.sample_countdown.set(countdown - r),
            _ => {
                let beyond = requested - countdown as u64;
                self.sample_requested
                    .set(self.sample_requested.get().saturating_add(beyond));
                self.sample_countdown.set(0);
            }
        }
    }

    /// `sample_rate`.
    #[inline]
    pub fn sample_rate(&self) -> usize {
        self.sample_rate.get()
    }

    /// `sample_countdown`.
    #[inline]
    pub fn sample_countdown(&self) -> usize {
        self.sample_countdown.get()
    }

    /// Set `sample_countdown`.
    #[inline]
    pub fn set_sample_countdown(&self, countdown: usize) {
        self.sample_countdown.set(countdown);
    }
}

/// `_mi_theap_update_sample_rate`: the sampling rate is the guarded one
/// (there is no profiler). The previous rate.
pub fn theap_update_sample_rate(theap: &Theap) -> usize {
    let old = theap.sample_rate.get();
    let rate = theap.guarded_sample_rate.get();
    theap.sample_rate.set(rate);
    if theap.sample_countdown.get() > rate {
        theap.sample_countdown.set(rate);
    }
    old
}

/// `mi_theap_sample_countdown_restart`: restart the countdown at the
/// guarded countdown, counted down from it in advance.
fn theap_sample_countdown_restart(theap: &Theap) {
    let mut countdown = theap.sample_rate.get();
    let guarded_rate = theap.guarded_sample_rate.get();
    if guarded_rate != 0 && theap.guarded_sample_countdown.get() < countdown {
        countdown = theap.guarded_sample_countdown.get();
    }
    if guarded_rate != 0 {
        theap
            .guarded_sample_countdown
            .set(theap.guarded_sample_countdown.get() - countdown);
    }
    theap.sample_countdown.set(countdown);
}

/// `mi_sample_carry`: the bytes counted in a batch beyond the countdown
/// before this allocation, at most `rate`.
fn sample_carry(excess: u64, req_size: usize, rate: usize) -> u64 {
    let carry = excess.saturating_sub(req_size as u64);
    carry.min(rate as u64)
}

/// `mi_sample_countdown_next`.
fn sample_countdown_next(rate: usize, carry: u64) -> usize {
    match usize::try_from(carry) {
        Ok(c) if c < rate => rate - c,
        _ => 0,
    }
}

/// `mi_theap_malloc_sampled_ex`: the countdown does not cover `req_size`
/// (without padding): a guarded allocation if one is due and the size is
/// in bounds, else a regular one.
fn theap_malloc_sampled_ex(
    theap: &'static Theap,
    req_size: usize,
    zero: bool,
) -> Option<(*mut u8, &'static Page)> {
    let size = req_size + PADDING_SIZE;
    if theap.sample_rate.get() == 0 {
        // Sampling is off: keep out of this path for a long time.
        theap.sample_countdown.set(SAMPLE_COUNTDOWN_MAX);
        return malloc_generic_no_sample(theap, size, zero);
    }
    // The bytes beyond the countdown, already counted down from the
    // guarded countdown at the restart.
    let requested =
        req_size.saturating_sub(theap.sample_countdown.get()) as u64 + theap.sample_requested.get();
    theap.sample_countdown.set(0);
    theap.sample_requested.set(0);

    let guarded_rate = theap.guarded_sample_rate.get();
    let mut guarded_excess = 0;
    if guarded_rate != 0 {
        let countdown = theap.guarded_sample_countdown.get();
        match usize::try_from(requested) {
            Ok(r) if r <= countdown => theap.guarded_sample_countdown.set(countdown - r),
            _ => guarded_excess = requested - countdown as u64,
        }
    }

    let r = if guarded_excess > 0 {
        if req_size >= theap.guarded_size_min.get() && req_size <= theap.guarded_size_max.get() {
            let r = theap_malloc_guarded(theap, size, zero);
            theap.guarded_sample_countdown.set(sample_countdown_next(
                guarded_rate,
                sample_carry(guarded_excess, req_size, guarded_rate),
            ));
            r
        } else {
            // Retry at the next allocation.
            theap.guarded_sample_countdown.set(0);
            malloc_generic_no_sample(theap, size, zero)
        }
    } else {
        malloc_generic_no_sample(theap, size, zero)
    };
    theap_sample_countdown_restart(theap);
    r
}

/// `_mi_theap_malloc_sampled`: `ENOMEM` when out of memory.
#[cold]
#[inline(never)]
pub fn theap_malloc_sampled(
    theap: &'static Theap,
    req_size: usize,
    zero: bool,
) -> Option<(*mut u8, &'static Page)> {
    let r = theap_malloc_sampled_ex(theap, req_size, zero);
    if r.is_none() {
        crate::prim::set_errno(ENOMEM);
    }
    r
}

// ---------------------------------------------------------------------------
// Rate and bounds (`sample-guarded.c`)
// ---------------------------------------------------------------------------

/// `mi_theap_guarded_set_sample_rate_ex`: guard about one object in every
/// `sample_rate` requested bytes (0: none); the first after `seed` modulo
/// the rate (a random one for a 0 seed).
fn theap_guarded_set_sample_rate_ex(theap: &Theap, sample_rate: usize, seed: usize) {
    let sample_rate = if GUARDED { sample_rate } else { 0 };
    let rate = sample_rate.min(SAMPLE_RATE_MAX);
    theap.guarded_sample_rate.set(rate);
    if rate > 1 {
        let seed = if seed == 0 { theap.random_next() } else { seed };
        theap.guarded_sample_countdown.set(seed % rate + 1);
    } else if theap.guarded_sample_countdown.get() > rate {
        theap.guarded_sample_countdown.set(rate);
    }
    theap_update_sample_rate(theap);
}

/// `mi_theap_guarded_set_size_bound_ex`.
fn theap_guarded_set_size_bound_ex(theap: &Theap, min: usize, max: usize) {
    theap.guarded_size_min.set(min);
    theap.guarded_size_max.set(min.max(max));
}

/// `mi_theap_guarded_set_sample_rate`.
pub fn theap_guarded_set_sample_rate(theap: &Theap, sample_rate: usize, seed: usize) {
    if theap.is_initialized() {
        theap_guarded_set_sample_rate_ex(theap, sample_rate, seed);
    }
}

/// `mi_theap_guarded_set_size_bound`.
pub fn theap_guarded_set_size_bound(theap: &Theap, min: usize, max: usize) {
    if theap.is_initialized() {
        theap_guarded_set_size_bound_ex(theap, min, max);
    }
}

/// An option clamped to `0..=LONG_MAX`, as a size.
fn option_size(option: usize) -> usize {
    let long_max = if cfg!(windows) {
        i64::from(i32::MAX)
    } else {
        isize::MAX as i64
    };
    usize::try_from(crate::options::option_get_clamp(option, 0, long_max)).unwrap_or(usize::MAX)
}

/// `_mi_theap_guarded_init`: the rate and bounds of the options. Needs the
/// theap's `random`.
pub fn theap_guarded_init(theap: &Theap) {
    let seed = crate::options::option_get(crate::options::GUARDED_SAMPLE_SEED);
    #[allow(clippy::cast_sign_loss, reason = "upstream's (size_t) cast")]
    theap_guarded_set_sample_rate_ex(
        theap,
        option_size(crate::options::GUARDED_SAMPLE_RATE),
        seed as usize,
    );
    theap_guarded_set_size_bound_ex(
        theap,
        option_size(crate::options::GUARDED_MIN),
        option_size(crate::options::GUARDED_MAX),
    );
}

// ---------------------------------------------------------------------------
// Guarded blocks (`sample-guarded.c`)
// ---------------------------------------------------------------------------

/// `mi_block_ptr_is_guarded`: `p`, a pointer into `block`, is a guarded
/// object (at least a word in, the block tagged).
///
/// # Safety
/// `block` is a live block of a page (handed out and not freed), `p` a
/// pointer into it.
#[inline]
pub unsafe fn block_ptr_is_guarded(block: *mut u8, p: *const u8) -> bool {
    if p.addr().wrapping_sub(block.addr()) < core::mem::size_of::<Block>()
        || p.addr() < block.addr()
    {
        return false;
    }
    // SAFETY: by the contract, the first word of a live block (word
    // aligned), which its holder alone uses.
    unsafe { &*block.cast::<Block>() }.word() == BLOCK_TAG_GUARDED
}

/// `mi_page_usable_size_of` of a guarded block: the bytes in front of its
/// guard page.
#[inline]
pub fn guarded_usable_size(page: &Page) -> usize {
    page.block_size().saturating_sub(crate::os::os_page_size())
}

/// `mi_block_ptr_set_guarded`: tag `block` of `page` (at least `obj_size`
/// bytes, an OS page and a word), protect its last OS page and place the
/// object of `obj_size` bytes right in front of it. Null if the block is
/// too small (it is freed).
fn block_ptr_set_guarded(page: &Page, block: NonNull<u8>, obj_size: usize) -> *mut u8 {
    let block = block.as_ptr();
    page.set_has_interior_pointers(true);
    // SAFETY: `block` was just handed out from `page` to this thread: its
    // first word is the caller's.
    unsafe { &*block.cast::<Block>() }.set_word(BLOCK_TAG_GUARDED);
    let block_size = page.block_size();
    let ps = crate::os::os_page_size();
    if block_size < obj_size + ps + core::mem::size_of::<Block>() {
        // Not reached: the size class of the request holds the guard page.
        // SAFETY: the block just allocated, not used elsewhere; at offset 0
        // it is no guarded object.
        unsafe { super::alloc::free(block) };
        return ptr::null_mut();
    }
    // Blocks of whole OS pages start OS-page aligned
    // (`arena_page::in_front_block_start`).
    let guard_page = block.wrapping_add(block_size - ps);
    if !page.memid().is_pinned && guard_page.addr().is_multiple_of(ps) {
        // SAFETY: the last OS page of a block this thread was just handed,
        // committed arena or OS memory of its page, which lives while the
        // block does; nothing else uses that page until the block is freed,
        // when `page_block_unguard` lifts the protection.
        let r = unsafe { crate::prim::Range::from_raw_parts(guard_page, ps) };
        if r.is_none_or(|r| crate::os::os_protect(&r, true).is_err()) {
            crate::options::warning_message("failed to set a guard page behind an object\n");
        }
    } else {
        crate::options::warning_message(
            "unable to set a guard page behind an object due to pinned memory (large OS pages?)\n",
        );
    }
    let offset = (block_size - ps - obj_size).min(PAGE_MAX_OVERALLOC_ALIGN);
    block.wrapping_add(offset)
}

/// `_mi_theap_malloc_guarded`: an object of `size` bytes (with padding)
/// that ends right in front of a protected OS page.
pub fn theap_malloc_guarded(
    theap: &'static Theap,
    size: usize,
    zero: bool,
) -> Option<(*mut u8, &'static Page)> {
    if size >= MAX_ALLOC_SIZE - PADDING_SIZE {
        crate::options::error_message(EOVERFLOW, "(guarded) allocation request is too large\n");
        return None;
    }
    let ps = crate::os::os_page_size();
    let obj_size = if UNSAFE_GUARDED_PRECISE {
        size
    } else {
        align_up(size, MAX_ALIGN_SIZE)
    };
    let bsize = align_up(
        align_up(obj_size, MAX_ALIGN_SIZE) + core::mem::size_of::<Block>(),
        MAX_ALIGN_SIZE,
    );
    let req_size = align_up(bsize + ps, ps);
    let (block, page) = malloc_generic_no_sample(theap, req_size, false)?;
    let p = block_ptr_set_guarded(page, NonNull::new(block)?, obj_size);
    if p.is_null() {
        return None;
    }
    if zero {
        // SAFETY: `[p, p + obj_size)` lies in the block just allocated, in
        // front of its guard page; the padding fill may lie in it, so it is
        // zeroed after the placement.
        unsafe { ptr::write_bytes(p, 0, obj_size) };
    }
    // The theap the generic path allocated from: the thread's default one
    // when `theap` was the empty theap.
    let theap = if theap.is_initialized() {
        theap
    } else {
        super::theap::theap_default()
    };
    theap.stats().malloc_guarded_count.increase(1, true);
    Some((p, page))
}

/// `_mi_page_block_unguard`: lift the protection of the guard page of a
/// guarded `block` of `page` being freed. False when the OS refuses: the
/// block then stays out of use, as its next tenant would fault.
pub fn page_block_unguard(page: &Page, block: *mut u8) -> bool {
    if page.memid().is_pinned {
        // No guard page was set (`block_ptr_set_guarded`).
        return true;
    }
    let ps = crate::os::os_page_size();
    let guard_page = block.wrapping_add(page.block_size().wrapping_sub(ps));
    if !guard_page.addr().is_multiple_of(ps) {
        return true;
    }
    // SAFETY: the last OS page of a guarded block of `page` that the caller
    // frees, which `block_ptr_set_guarded` protected: committed memory of
    // the page, which lives while the block does.
    let r = unsafe { crate::prim::Range::from_raw_parts(guard_page, ps) };
    r.is_some_and(|r| crate::os::os_protect(&r, false).is_ok())
}

/// `_mi_page_unguard_all`: lift every guard page of a page whose blocks
/// are destroyed (`mi_heap_destroy`); which blocks are guarded is not
/// known, so the whole area is unprotected.
pub fn page_unguard_all(page: &Page) {
    if !page.has_interior_pointers() || page.memid().is_pinned {
        return;
    }
    let ps = crate::os::os_page_size();
    let start = page.page_start();
    let first = align_up(start.addr(), ps);
    let end = (start.addr() + page.area_size()) & !(ps - 1);
    if end <= first {
        return;
    }
    // SAFETY: whole OS pages of the block area of `page`, committed memory
    // the page holds; its blocks are being destroyed by the caller, which
    // owns the page, and nothing reads them any more.
    let r = unsafe {
        crate::prim::Range::from_raw_parts(start.wrapping_add(first - start.addr()), end - first)
    };
    if r.is_none_or(|r| crate::os::os_protect(&r, false).is_err()) {
        crate::options::warning_message(
            "failed to unprotect the guard pages of a destroyed page\n",
        );
    }
}

#[cfg(test)]
mod tests;
