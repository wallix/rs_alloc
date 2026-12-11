//! Global segment map (upstream `segment-map.c`): one bit per `SEGMENT_SIZE`
//! address window, answering "does this pointer lie in memory we own?" for
//! `mi_is_in_heap_region` and the foreign-free check.
//!
//! 64-bit: 48 bits of user address space in 32 MiB windows, 2^23 bits = 1 MiB
//! of BSS, touched sparsely. An address above 2^48 (LA57) is reported as not
//! ours. 32-bit: the whole address space in 4 MiB windows, 1024 bits.

#![forbid(unsafe_code)]

// Two representations:
//   wasm      -> the `base_table` (segments are not SEGMENT_SIZE-aligned
//                there, so `ptr_segment` cannot mask)
//   otherwise -> the window bitmap
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
use core::sync::atomic::{AtomicU32, Ordering};

use crate::segment::Segment;
use crate::types::SEGMENT_SIZE;

/// Addressable bits the map spans: 48 on 64-bit (the x86-64 / aarch64 user
/// address space), the whole address space on 32-bit
/// (`MI_SEGMENT_MAP_MAX_ADDRESS`).
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
const ADDR_BITS: usize = if usize::BITS == 64 {
    48
} else {
    usize::BITS as usize
};

/// `log2(SEGMENT_SIZE)`.
const WINDOW_SHIFT: usize = SEGMENT_SIZE.trailing_zeros() as usize;
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
const MAP_BITS: usize = 1 << (ADDR_BITS - WINDOW_SHIFT);
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
const MAP_WORDS: usize = MAP_BITS / WORD_BITS;

const _: () = assert!(1 << WINDOW_SHIFT == SEGMENT_SIZE);

/// Bits per map word. `u32`, not `u64`: the width is a free choice for a
/// bitmap and 32-bit RISC-V / Xtensa have no 64-bit atomic.
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
const WORD_BITS: usize = u32::BITS as usize;

#[cfg(not(all(target_arch = "wasm32", not(miri))))]
static MAP_STORE: [AtomicU32; MAP_WORDS] = [const { AtomicU32::new(0) }; MAP_WORDS];

/// The map, reached through a constant reference so that an access retags
/// one word under Miri. Naming `MAP_STORE` itself makes a reference to the
/// whole 1 MiB array, which both borrow models retag cell by cell: ~0.4 s
/// interpreted per `contains`, all of a `free`'s cost there. The reference
/// read out of this static is a deref temporary, which is not retagged. A
/// constant: native code indexes the array directly.
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
static MAP: &[AtomicU32; MAP_WORDS] = &MAP_STORE;

/// wasm: a base table instead of the window bitmap.
///
/// On wasm, segments are aligned to a wasm page rather than to
/// `SEGMENT_SIZE`: requiring segment-aligned bases on a platform whose memory
/// can never be returned would strand the tail of every ragged reservation
/// for good. `ptr_segment` cannot mask there; it asks this table instead. One entry per 64 KiB wasm page of the
/// 4 GiB address space (256 KiB of BSS, wasm-only), holding
/// `(base >> 16) + 1` so zero stays "no segment". Every reservation there
/// starts on a wasm page and is a whole number of them
/// (`arena::os_alloc_aligned`), so a page belongs to one segment. Two
/// segments may share a `SEGMENT_SIZE` window, which is also why the window
/// bitmap above is not maintained on wasm.
#[cfg(all(target_arch = "wasm32", not(miri)))]
mod base_table {
    use core::sync::atomic::{AtomicU32, Ordering};

    const SLICE_SHIFT: usize = crate::slice_pool::UNIT.trailing_zeros() as usize;
    const SLOTS: usize = 1 << (32 - SLICE_SHIFT);
    static BASE: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];

    fn slots(base: usize, size: usize) -> core::ops::Range<usize> {
        let start = base >> SLICE_SHIFT;
        let end = base
            .saturating_add(size.max(1))
            .div_ceil(1 << SLICE_SHIFT)
            .min(SLOTS);
        start.min(SLOTS)..end
    }

    pub(super) fn set(base: usize, size: usize) {
        let entry = ((base >> SLICE_SHIFT) + 1) as u32;
        for i in slots(base, size) {
            BASE[i].store(entry, Ordering::Relaxed);
        }
    }

    pub(super) fn clear(base: usize, size: usize) {
        for i in slots(base, size) {
            BASE[i].store(0, Ordering::Relaxed);
        }
    }

    pub(super) fn get(addr: usize) -> usize {
        let i = addr >> SLICE_SHIFT;
        if i >= SLOTS {
            return 0;
        }
        match BASE[i].load(Ordering::Relaxed) {
            0 => 0,
            e => ((e - 1) as usize) << SLICE_SHIFT,
        }
    }
}

/// The segment base covering `addr`, or 0. wasm-only: this is what
/// `ptr_segment` resolves through instead of the pointer mask.
#[cfg(all(target_arch = "wasm32", not(miri)))]
#[inline]
pub fn base_of(addr: usize) -> usize {
    base_table::get(addr)
}

#[cfg(not(all(target_arch = "wasm32", not(miri))))]
#[inline]
fn segment_map_index_of(addr: usize) -> Option<(usize, u32)> {
    let idx = addr >> WINDOW_SHIFT;
    if idx >= MAP_BITS {
        return None;
    }
    Some((idx / WORD_BITS, 1u32 << (idx % WORD_BITS)))
}

/// Register a segment's windows (Normal: one; Huge: every window the
/// reservation spans).
pub fn segment_map_allocated_at(seg: *mut Segment) {
    register_range(seg.addr(), SEGMENT_SIZE);
}

/// Walk every representable window of `[base, base+size)`. Stops at the
/// first address the bitmap cannot name (above `ADDR_BITS`) and on
/// `checked_add` overflow: a range ending within one window of the top of
/// the address space would otherwise wrap `a` back to 0 and walk the whole
/// map. Reachable from a caller-supplied `manage_os_memory`
/// range, so bounded here as well as there.
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
///
/// Not coalesced: one `op` call per bitmap word (one locked RMW per word
/// instead of per window) measures +15 Ir on a 64 MiB malloc/free pair
/// (824 -> 839), because tracking the pending word costs more instructions
/// than the two RMWs it removes. It may still win on cycles (a locked RMW is
/// ~20), which callgrind cannot show.
fn walk_windows(base: usize, size: usize, mut op: impl FnMut(usize, u32)) {
    let mut a = base;
    let end = base.saturating_add(size.max(1));
    while a < end {
        match segment_map_index_of(a) {
            Some((w, bit)) => op(w, bit),
            None => break,
        }
        match a.checked_add(SEGMENT_SIZE) {
            Some(n) => a = n,
            None => break,
        }
    }
}

/// Register every 32 MiB window overlapped by `[base, base+size)`
/// (on wasm: every 64 KiB page, in the base table).
pub fn register_range(base: usize, size: usize) {
    // One region: membership is the region's own bounds
    // (`prim::fixed::region_contains`), so there is nothing to record.
    if crate::ONE_REGION {
        return;
    }
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    {
        base_table::set(base, size);
    }
    #[cfg(not(all(target_arch = "wasm32", not(miri))))]
    {
        walk_windows(base, size, |w, bit| {
            MAP[w].fetch_or(bit, Ordering::Release);
        });
    }
}

/// Unregister a segment's single window.
pub fn segment_map_freed_at(seg: *mut Segment) {
    unregister_range(seg.addr(), SEGMENT_SIZE);
}

/// Unregister every window of `[base, base+size)`.
pub fn unregister_range(base: usize, size: usize) {
    if crate::ONE_REGION {
        return;
    }
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    {
        base_table::clear(base, size);
    }
    #[cfg(not(all(target_arch = "wasm32", not(miri))))]
    {
        walk_windows(base, size, |w, bit| {
            MAP[w].fetch_and(!bit, Ordering::Release);
        });
    }
}

/// `_mi_segment_map_unsafe_destroy`: forget every segment, for
/// `destroy_on_exit`. The map is static, so there is no memory to free as
/// upstream frees its map parts; what it says is the same, nothing. On wasm
/// no memory is returned and the base table stays.
pub(crate) fn segment_map_unsafe_destroy() {
    #[cfg(not(all(target_arch = "wasm32", not(miri))))]
    for word in MAP {
        // Relaxed: a peek, so that the untouched pages of the map stay so.
        if word.load(Ordering::Relaxed) != 0 {
            word.store(0, Ordering::Release);
        }
    }
}

/// Whether `p` lies inside a registered window (`mi_is_in_heap_region`).
/// Best-effort by design: a racing segment release can flip the answer, so
/// this is a diagnostic, not a safety oracle.
pub fn contains(p: *const u8) -> bool {
    if crate::ONE_REGION {
        return crate::prim::fixed::region_contains(p.addr());
    }
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    {
        base_table::get(p.addr()) != 0
    }
    #[cfg(not(all(target_arch = "wasm32", not(miri))))]
    {
        match segment_map_index_of(p.addr()) {
            Some((w, bit)) => MAP[w].load(Ordering::Acquire) & bit != 0,
            None => false,
        }
    }
}
