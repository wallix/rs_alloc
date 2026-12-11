//! Fixed-region prim backend: memory is a range someone hands us, once.
//!
//! This is the backend for a target with no OS at all — a microcontroller,
//! where "memory" is a region the linker reserved and there is no `mmap`, no
//! `VirtualAlloc`, and nothing to give it back to. It is the second
//! implementation of the prim seam; the first is the four platform arms in
//! [`super`].
//!
//! It is **always compiled** so that it is type-checked and unit-tested on the
//! host, and **selected** only where no platform arm matches. No hosted build
//! uses it.
//!
//! Every consequence of "the region is all there is", and what each one costs:
//!
//! - **The backend cannot allocate.** It *is* the allocator's memory source, so
//!   its own bookkeeping must be a fixed static: [`MAX_EXTENTS`] free extents in
//!   two `AtomicUsize` arrays, guarded by a spin lock. That bound is a real
//!   limit — a fragmentation pattern needing more than [`MAX_EXTENTS`] holes
//!   fails the free rather than corrupting anything (see [`prim_free`]).
//! - **`free` genuinely frees**, unlike the wasm backend: an extent returns to
//!   the list and coalesces with its neighbours. So
//!   [`super::FREE_RETURNS_MEMORY`] is true here and the arena's adopt-on-free
//!   path folds away, as it does on every platform with a working `free`.
//! - **There is no MMU**, so [`prim_commit`] / [`prim_decommit`] / [`prim_reset`] are no-ops
//!   over memory that is always backed, and [`prim_protect`] returns an error rather
//!   than pretending. That is the same call the wasm backend makes and for the
//!   same reason: a guard page that cannot trap would let a `secure` build
//!   claim a hardening it does not have.
//! - **There is no clock and one thread**, so [`prim_clock_now`] is a monotonic
//!   counter (purge *ordering* survives; duration does not) and [`prim_thread_id`] is
//!   a non-zero constant. TLS is a fixed static table whose destructors never
//!   run, because there is no thread exit to run them at.
//! - **Memory is not known-zero.** A `.bss` region starts zeroed, but a range
//!   handed back by [`prim_free`] and re-served does not, and the backend cannot tell
//!   the two apart. [`prim_alloc`] therefore reports `is_zero: false` always, which
//!   is the conservative direction: a caller that needs zeros writes them.
//!
//! - **Segments stride from the region's base, not from address zero.** The
//!   allocator above recovers a block's segment by masking its address; on a
//!   hosted target the mask runs from zero, so every segment — and a region
//!   holding them — must be `SEGMENT_SIZE`-aligned. Here `ptr_segment` masks
//!   the offset from [`stride_base`] instead (`crate::REGION_STRIDES`), so
//!   [`prim_alloc`] measures every alignment from that base, a region needs only
//!   [`REGION_ALIGN`] (16 bytes), and the linker leaves no segment-sized gap
//!   in front of it.
//!
//! **The geometry is upstream's and has no knob:** a segment is 4 MiB on a
//! 32-bit target and 32 MiB on a 64-bit one (`crate::types`), so a region
//! below that cannot hold one and [`init_region`] refuses it with
//! [`FERR_GEOMETRY`].

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use super::{Alloc, MemConfig, Range, Reservation, Span, TlsDtor, align_up};

/// The error type every fallible entry point here returns, re-exported so the
/// whole fixed-region recipe is reachable from ONE path.
///
/// It is also public as [`crate::prim::PrimError`], but only from the parent
/// module; re-exported here, a seam re-exporting this API in one `pub use`
/// can name the type `Region`, `good_region_size`, `init_region` and the
/// `FERR_*` values fail with. Same type, one more path.
pub use super::PrimError;

/// Synthetic error code. The backends surface no errno, so any non-zero
/// sentinel does; this one is distinct from wasm's `0xBEEF` and the mock's.
const FERR: PrimError = 0xF13D;

/// The region is smaller than one [`FIXED_PAGE`].
pub const FERR_TOO_SMALL: PrimError = 0xF13E;

/// The region cannot hold a single `SEGMENT_SIZE` segment at the ACTIVE
/// geometry, so the allocator above this backend could never serve anything.
///
/// `SEGMENT_SIZE` is 4 MiB on a 32-bit target and 32 MiB on a 64-bit one.
pub const FERR_GEOMETRY: PrimError = 0xF13F;

/// A region is already registered; this backend takes one, once.
pub const FERR_REGISTERED: PrimError = 0xF140;

/// The region's BASE costs at least one whole segment: from this address the
/// region yields fewer segments than the same length would from a
/// [`REGION_ALIGN`]-aligned one.
///
/// This is the shape a caller who sized the region *exactly* — with
/// [`good_region_size`], `k * SEGMENT_SIZE`, the README — hits when the
/// container holding it has alignment 1, which is what a plain
/// `static [u8; N]` has: the region then serves one segment fewer than its
/// length says, and the first allocation past that reach fails.
/// `init_region` knows the exact answer, so it refuses instead.
///
/// Segments stride from the region's base rather than from zero, so the
/// boundary that matters is 16 bytes ([`REGION_ALIGN`]); losing even those
/// costs an EXACT length its last segment. The fix is [`Region`], which is
/// aligned by construction and carries no padding.
pub const FERR_MISALIGNED: PrimError = 0xF141;

/// The smallest region this backend will accept, for a [`REGION_ALIGN`]-aligned
/// base: one segment. The heap descriptor is not in it — on this backend the
/// first heap's descriptor lives in a static of its own ([`take_first_heap_box`]),
/// so a region is whole segments and nothing else.
///
/// Exposed so a firmware can settle its budget at COMPILE time rather than on
/// silicon:
///
/// ```ignore
/// const _: () = assert!(REGION_BYTES >= rs_alloc::fixed::MIN_REGION);
/// ```
///
/// A base off the 16-byte grid needs up to `REGION_ALIGN - 1` more, because
/// the first segment starts at the first [`REGION_ALIGN`]-aligned address;
/// [`init_region`] checks the real base and is therefore exact where this
/// constant is optimistic. [`Region`] is aligned, and the two agree.
pub const MIN_REGION: usize = crate::types::SEGMENT_SIZE;

/// Page granularity reported to the layers above. A chip has no paging
/// hardware, so this is a bookkeeping unit rather than a hardware fact; 4 KiB
/// matches the flash/RAM block size the ESP parts use and keeps `page_align_up`
/// rounding modest on a region measured in tens of kilobytes.
/// The backend's page: the granule of every request that is not a segment.
pub const FIXED_PAGE: usize = 4096;

/// The alignment a region's base needs: `MAX_ALIGN_SIZE`, 16 bytes.
///
/// Segments are carved at `SEGMENT_SIZE` strides from the region's first
/// `REGION_ALIGN`-aligned address, and `ptr_segment` resolves against that
/// address rather than masking from zero (`crate::REGION_STRIDES`). So the
/// base decides the alignment of every block — a page area is a whole number
/// of slices past a segment, a block a whole number of block sizes past a
/// page area — and 16 is exactly the natural alignment the allocator promises
/// (`MAX_ALIGN_SIZE`); coarser requests are placed by address, as they are
/// everywhere. A `SEGMENT_SIZE` alignment would cost the linker up to
/// `SEGMENT_SIZE - 1` bytes of gap in front of the region.
pub const REGION_ALIGN: usize = crate::types::MAX_ALIGN_SIZE;

// Every header carved at a stride from the base must be satisfied by it.
const _: () = assert!(
    core::mem::align_of::<crate::segment::Segment>() <= REGION_ALIGN
        && core::mem::align_of::<crate::init::HeapBox>() <= REGION_ALIGN,
    "a stride from a REGION_ALIGN-aligned base must satisfy every header"
);

/// Free extents tracked at once.
///
/// The bound exists because this backend cannot allocate its own bookkeeping.
/// 32 is far more than a chip needs — the layers above make a handful of large
/// reservations, not many small ones — and exceeding it is reported, never
/// papered over.
///
/// This is a real bound, not a hint: a [`prim_free`] that would need a slot the
/// table does not have is refused, and that range is lost to the allocator
/// until a neighbouring free coalesces over it. A free extent is bounded on
/// each side by a live block or the region's end, so the table can never need
/// more slots than there are live blocks plus one.
const MAX_EXTENTS: usize = 32;

/// The region, published once by [`init_region`]. Zero length means "no region
/// yet", which every entry point checks.
static REGION_BASE: AtomicUsize = AtomicUsize::new(0);
static REGION_LEN: AtomicUsize = AtomicUsize::new(0);

/// The free list: `EXT_BASE[i] .. EXT_BASE[i] + EXT_LEN[i]`, kept sorted by
/// base so that coalescing is a look at the two neighbours. Only ever touched
/// with [`LOCK`] held, so plain `Relaxed` access is correct.
static EXT_BASE: [AtomicUsize; MAX_EXTENTS] = [const { AtomicUsize::new(0) }; MAX_EXTENTS];
static EXT_LEN: [AtomicUsize; MAX_EXTENTS] = [const { AtomicUsize::new(0) }; MAX_EXTENTS];
static EXT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Spin lock over the free list. On the single-threaded target this backend is
/// for it never contends; it is here so the statics are sound under the
/// `Sync` the seam requires, not for throughput.
static LOCK: AtomicBool = AtomicBool::new(false);

/// Guards one named lock. Not reentrant — hold at most one at a time, and
/// never call out to something that takes the same one.
struct Guard(&'static AtomicBool);

impl Guard {
    fn acquire(lock: &'static AtomicBool) -> Self {
        while lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Under `rs_alloc_single_threaded` a genuinely contended acquire is not a
            // race, because there is no second thread to race with. It can only
            // be REENTRANCY: an interrupt handler that allocated while the main
            // context was inside the allocator. That wedges forever -- the
            // preempted context can never run to release the lock -- and
            // surfaces as a watchdog reset with a backtrace pointing into
            // `spin_loop`, which names nothing.
            //
            // The LOAD is not redundant. `compare_exchange_weak` may fail
            // SPURIOUSLY, so a failed CAS is not by itself proof of anything;
            // only a lock actually observed held is. Getting this wrong would
            // panic firmwares at random, which is worse than a hang.
            #[cfg(rs_alloc_single_threaded)]
            if lock.load(Ordering::Relaxed) {
                reentered();
            }
            core::hint::spin_loop();
        }
        Self(lock)
    }
}

/// The allocator was re-entered on a target that promised one context.
///
/// Separated and `#[cold]` so the happy path pays nothing: the CAS happens
/// anyway, and only its failure arm adds a load and a call that never
/// returns.
///
/// If the firmware's panic handler itself allocates it will re-enter here and
/// panic again, which aborts. That is a defined ending and a diagnosable one;
/// the alternative is an unbounded spin with no message at all.
#[cfg(rs_alloc_single_threaded)]
#[cold]
#[inline(never)]
fn reentered() -> ! {
    // A literal, not a format: `core::fmt` is not on this crate's `no_std`
    // budget, and this message must survive a build that has no formatter.
    panic!(
        "rs_alloc: the allocator was re-entered. On a target built with \
         --cfg rs_alloc_single_threaded nothing else can hold this lock, so this is \
         almost certainly an interrupt handler that allocated while the main \
         context was inside the allocator. prim::fixed's lock is NOT \
         reentrant: do not allocate in an ISR. Note that rs_alloc_single_threaded \
         means single CONTEXT, and an interrupt handler is a second context on \
         one core."
    )
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// How many bytes of `[base, base + len)` can ever back SEGMENTS.
///
/// A region of three segments and a bit yields three segments and strands
/// the bit, silently.
///
/// Segments are carved at `SEGMENT_SIZE` strides from the first
/// [`REGION_ALIGN`]-aligned address (16 bytes), so the answer is
/// `floor((end - first_aligned) / SEGMENT_SIZE) * SEGMENT_SIZE`: at most 15
/// leading bytes are unusable, and everything from there is whole segments.
/// Nothing is reserved for the heap
/// descriptor: on this backend the first heap's descriptor is a static
/// ([`take_first_heap_box`]), not a page of the region.
///
/// **This is not the same question as [`region_stats`]'s `free`.** That reports
/// bytes nobody has taken, and the stranded tail is genuinely available to
/// page-sized allocations — so it is free, and it is also useless for segments.
/// Reporting one number as if it answered both is how a clean number ends up
/// measuring nothing; they are separate on purpose.
///
/// `const fn`, so a seam crate can size its region at compile time:
///
/// ```ignore
/// const _: () = assert!(usable_bytes(0, REGION_BYTES) > 0);
/// ```
#[must_use]
pub const fn usable_bytes(base: usize, len: usize) -> usize {
    let seg = crate::types::SEGMENT_SIZE;
    let Some(end) = base.checked_add(len) else {
        return 0;
    };
    // The first REGION_ALIGN-aligned address at or above `base`, without
    // overflowing: the origin every segment strides from.
    let Some(run_up) = base.checked_add(REGION_ALIGN - 1) else {
        return 0;
    };
    let first = run_up & !(REGION_ALIGN - 1);
    if first >= end {
        return 0;
    }
    let avail = end - first;
    (avail / seg) * seg
}

/// The largest region no bigger than `budget` that strands NOTHING, for a
/// [`REGION_ALIGN`]-aligned base: `k * SEGMENT_SIZE`.
///
/// [`usable_bytes`] lets a firmware *observe* the granule's loss; this is
/// what lets it *avoid* the loss, and it is pure arithmetic. A region is
/// carved into whole segments, so any size that is not a multiple of
/// `SEGMENT_SIZE` leaves the remainder dead to them.
///
/// `const fn`, so the answer is settled where the region is declared — in
/// [`Region`], which is [`REGION_ALIGN`]-aligned by construction and, because
/// its size is whole segments, carries no padding:
///
/// ```ignore
/// use rs_alloc::fixed::{Region, good_region_size};
/// static HEAP: Region<{ good_region_size(10 << 20) }> = Region::new();
/// // On a 32-bit target, 8 MiB: two 4 MiB segments, nothing stranded, 2 MiB
/// // of the budget handed back to the firmware's own use.
/// ```
///
/// **Use [`Region`], not a container of your own.** A plain `static [u8; N]`
/// has alignment 1: fifteen times in sixteen the linker puts it off the
/// 16-byte grid, this exact size then yields one segment fewer than its name
/// says, and [`init_region`] refuses it with [`FERR_MISALIGNED`] rather than
/// serve two thirds of the heap. A segment-aligned container of your own
/// around a size that is not whole segments is worse: a type's size is
/// rounded up to its alignment, so `#[repr(align(4194304))]` around 6 MiB
/// occupies 8 MiB.
///
/// Rounds DOWN, because a budget is a ceiling: asking for the largest
/// zero-waste region that fits is the question a firmware with N bytes to
/// spare is asking. [`region_for`] is the other direction. Returns 0 when no
/// zero-waste region fits at all (`budget < MIN_REGION`), which [`Region`]'s
/// compile-time check turns into a build error.
#[must_use]
pub const fn good_region_size(budget: usize) -> usize {
    let seg = crate::types::SEGMENT_SIZE;
    (budget / seg) * seg
}

/// The smallest region that serves at least `usable` bytes of segments, for a
/// [`REGION_ALIGN`]-aligned base — [`good_region_size`] read from the other
/// end: a firmware that knows what it needs rather than what it can spare.
///
/// ```ignore
/// // "I need 7 MiB of heap": on a 32-bit target 8,388,608 bytes, two
/// // segments, and usable_bytes(0, 8_388_608) == 8_388_608 exactly.
/// use rs_alloc::fixed::{Region, region_for};
/// static HEAP: Region<{ region_for(7 << 20) }> = Region::new();
/// ```
///
/// Rounds UP to whole segments; `usable == 0` still costs one segment,
/// because a region that can serve nothing is refused by [`init_region`].
#[must_use]
pub const fn region_for(usable: usize) -> usize {
    let seg = crate::types::SEGMENT_SIZE;
    let segments = if usable == 0 { 1 } else { usable.div_ceil(seg) };
    // Unrepresentable `usable` is 0, matching [`region_for_allocs`]. A region
    // of 0 is refused by [`init_region`].
    match segments.checked_mul(seg) {
        Some(bytes) => bytes,
        None => 0,
    }
}

/// What one allocation of a given size costs, and which path serves it —
/// the compile-time answer to "why did that size behave differently?".
///
/// Every field is derived from the geometry, which follows the pointer
/// width, instead of being a second copy of the routing rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Shape {
    /// Bytes of page the request is served from: a small page, a medium page,
    /// its own span, or its own segments.
    pub page_bytes: usize,
    /// Whole segments this allocation reserves for ITSELF; `0` when it shares
    /// (see [`dedicated_segments`]).
    pub dedicated_segments: usize,
    /// Whether the request takes the `direct[]` fast-path route, i.e.
    /// `size <= SMALL_SIZE_MAX`.
    ///
    /// **This is the boundary that moves with POINTER WIDTH**, not with the
    /// profile: `SMALL_SIZE_MAX` is `128 * size_of::<usize>()`, so it is 1,024
    /// on a 64-bit host and **512 on a 32-bit chip**. A sweep that looks flat
    /// on a workstation can step on the device for that reason alone.
    pub direct_route: bool,
}

/// The [`Shape`] of an allocation of `size` bytes.
///
/// ```ignore
/// use rs_alloc::fixed::shape_of;
/// // On a 32-bit target this steps at 512; on a 64-bit one, at 1024.
/// const _: () = assert!(shape_of(512).direct_route);
/// ```
#[must_use]
pub const fn shape_of(size: usize) -> Shape {
    use crate::types::{
        LARGE_OBJ_SIZE_MAX, MEDIUM_OBJ_SIZE_MAX, MEDIUM_PAGE_SIZE, SEGMENT_SLICE_SIZE,
        SMALL_OBJ_SIZE_MAX, SMALL_PAGE_SIZE, SMALL_SIZE_MAX,
    };
    let dedicated = dedicated_segments(size);
    let page_bytes = if size <= SMALL_OBJ_SIZE_MAX {
        SMALL_PAGE_SIZE
    } else if size <= MEDIUM_OBJ_SIZE_MAX {
        MEDIUM_PAGE_SIZE
    } else if size <= LARGE_OBJ_SIZE_MAX {
        // Its own span of whole slices inside a shared segment.
        match size
            .div_ceil(SEGMENT_SLICE_SIZE)
            .checked_mul(SEGMENT_SLICE_SIZE)
        {
            Some(n) => n,
            None => 0,
        }
    } else {
        match dedicated.checked_mul(crate::types::SEGMENT_SIZE) {
            Some(n) => n,
            None => 0,
        }
    };
    Shape {
        page_bytes,
        dedicated_segments: dedicated,
        direct_route: size <= SMALL_SIZE_MAX,
    }
}

/// The largest allocation that can SHARE a segment with other allocations.
///
/// At or below this, a request is carved as a span of slices inside a segment
/// and several of them pack together. **Above it the cost jumps**: the request
/// gets a dedicated run of segments of its own (upstream's
/// `MI_LARGE_OBJ_SIZE_MAX`, `SEGMENT_SIZE / 2`).
///
/// 2 MiB on a 32-bit target, 16 MiB on a 64-bit one. **This is the number a
/// firmware with a large allocation unit must design against.**
pub const LARGEST_SHARED_ALLOC: usize = crate::types::LARGE_OBJ_SIZE_MAX;

/// Whole segments one allocation of `size` bytes reserves FOR ITSELF; `0` when
/// it shares a segment ([`LARGEST_SHARED_ALLOC`]).
///
/// A request of a whole segment answers **2**: its header slice does not fit
/// beside it.
#[must_use]
pub const fn dedicated_segments(size: usize) -> usize {
    if size <= LARGEST_SHARED_ALLOC {
        return 0;
    }
    // Mirrors `segment::segment_huge_page_alloc`: one slice of header, then
    // the payload, rounded up to whole segments because the reservation must
    // start on a segment stride. Its page-rounding cannot change this count,
    // since a segment is a whole number of pages.
    //
    // Overflow is `usize::MAX`, not 0: 0 already means "shares", and a
    // firmware `assert!(dedicated_segments(size) <= 1)` must fail closed on
    // an unrepresentable size.
    let slice = crate::types::SEGMENT_SLICE_SIZE;
    let seg = crate::types::SEGMENT_SIZE;
    match slice.checked_add(size) {
        Some(need) => need.div_ceil(seg),
        None => usize::MAX,
    }
}

/// The smallest region that can hold `count` simultaneously-live allocations
/// of `size` bytes each — the question a firmware actually has, answered
/// including the costs that are easy to forget.
///
/// Two of those are easy to miss. **`count` large allocations do not
/// cost `count * size`**: once each is over [`LARGEST_SHARED_ALLOC`] it takes
/// [`dedicated_segments`] of its own, so three segment-sized blocks cost six
/// segments, not three. And **the small allocations every
/// program makes need somewhere to live** — a `Vec`'s spine, a formatting
/// buffer — which is a whole extra segment when the large blocks took
/// dedicated ones, and one more slice when they are sharing.
///
/// ```ignore
/// use rs_alloc::fixed::{Region, region_for_allocs};
/// // three live 64 KiB tables, plus room for everything smaller
/// static HEAP: Region<{ region_for_allocs(64 * 1024, 3) }> = Region::new();
/// ```
///
/// Returns 0 if the arithmetic would overflow.
#[must_use]
pub const fn region_for_allocs(size: usize, count: usize) -> usize {
    let seg = crate::types::SEGMENT_SIZE;
    let usable_slices = crate::types::SLICES_PER_SEGMENT - 1;
    let dedicated = dedicated_segments(size);
    let segments = if dedicated == 0 {
        // Shares: every block is a span of slices, and the small allocations
        // take one more slice from the same segments rather than a segment of
        // their own. `+ 1` slice, not `+ 1` segment, which would ask a
        // firmware for a whole segment it does not need.
        let slices_each = if size == 0 {
            1
        } else {
            size.div_ceil(crate::types::SEGMENT_SLICE_SIZE)
        };
        let total = match slices_each.checked_mul(count) {
            Some(n) => match n.checked_add(1) {
                Some(n) => n,
                None => return 0,
            },
            None => return 0,
        };
        total.div_ceil(usable_slices)
    } else {
        // Dedicated: each block owns its segments, so the small allocations
        // have no carved segment to share and need one of their own.
        match dedicated.checked_mul(count) {
            Some(n) => match n.checked_add(1) {
                Some(n) => n,
                None => return 0,
            },
            None => return 0,
        }
    };
    let segments = if segments == 0 { 1 } else { segments };
    match segments.checked_mul(seg) {
        Some(bytes) => bytes,
        None => 0,
    }
}

/// Hand the backend the region it will serve from, once.
///
/// Takes `&'static mut [u8]` because that is exactly the claim being made: the
/// range lives forever and nobody else may touch it. On a chip this is the
/// linker-reserved heap symbol; in a test it is a `static mut` array or a
/// leaked box.
///
/// Returns `Err` if a region is already registered, or if this one is too small
/// to hold anything after alignment.
///
/// # Errors
/// - [`FERR_TOO_SMALL`] — below one [`FIXED_PAGE`].
/// - [`FERR_GEOMETRY`] — cannot hold one `SEGMENT_SIZE` segment at this
///   geometry, so the allocator above could never serve an allocation.
///   Accepting it would build clean and fail at the first allocation on the
///   board.
/// - [`FERR_MISALIGNED`] — the base costs a whole segment against what this
///   length would yield from an aligned base, so the caller's model of the
///   size is wrong for this address. Use [`Region`], or size from
///   [`usable_bytes`] on the real base.
/// - [`FERR_REGISTERED`] — a region is already registered.
pub fn init_region(region: &'static mut [u8]) -> Result<(), PrimError> {
    let len = region.len();
    if len < FIXED_PAGE {
        return Err(FERR_TOO_SMALL);
    }
    let base = region.as_mut_ptr().expose_provenance();

    // EXACT, not conservative. `MIN_REGION` assumes a REGION_ALIGN-aligned
    // base; the real base is in hand here, so ask the question that actually
    // matters -- does a segment fit past the first aligned address? A check
    // against `len` alone would accept a region whose base sits one byte past
    // the grid and still fail on the board.
    if usable_bytes(base, len) == 0 {
        return Err(FERR_GEOMETRY);
    }
    // The base can cost a whole segment, and this is the one place that holds
    // both numbers: `usable_bytes` on the real base is exact, and on base 0 it
    // is what this length promises from an aligned container. When they
    // differ, the caller believed a size that this address cannot deliver —
    // a three-segment `good_region_size` at a base 12 bytes off the 16-byte
    // grid serves two segments, not three — and serving the smaller heap
    // silently ends in `handle_alloc_error` short of the promised size. A
    // round length that strands as much at an aligned base as it loses here
    // passes: the numbers agree, and that caller made no claim of exactness.
    if usable_bytes(base, len) < usable_bytes(0, len) {
        return Err(FERR_MISALIGNED);
    }

    let _g = Guard::acquire(&LOCK);
    if REGION_LEN.load(Ordering::Relaxed) != 0 {
        return Err(FERR_REGISTERED);
    }
    install_region(base, len);
    Ok(())
}

/// The install half of [`init_region`], with no geometry check.
///
/// Split out for the unit tests, which exercise this backend as a plain extent
/// allocator -- first fit, coalescing, two-ended placement -- on a region far
/// smaller than a 32 MiB segment. That is a legitimate thing to test and NOT a
/// legitimate thing to ship: an allocator handed a region that cannot hold one
/// segment is dead on arrival, which is exactly what [`init_region`]
/// refuses. Private, so the refusal has no public bypass.
fn install_region(base: usize, len: usize) {
    // The origin every segment strides from is the first REGION_ALIGN-aligned
    // address; the bytes before it (at most 15) are not the region's. The
    // callers have established that a segment, or a page, fits past it.
    let origin = align_up(base, REGION_ALIGN);
    let len = (base + len).saturating_sub(origin);
    REGION_BASE.store(origin, Ordering::Relaxed);
    REGION_LEN.store(len, Ordering::Relaxed);
    EXT_BASE[0].store(origin, Ordering::Relaxed);
    EXT_LEN[0].store(len, Ordering::Relaxed);
    EXT_COUNT.store(1, Ordering::Relaxed);
}

/// Storage for the FIRST heap's descriptor, so the region needs no page.
///
/// Taking a `FIXED_PAGE` from the region for the descriptor would make a
/// firmware's region `k * SEGMENT_SIZE + FIXED_PAGE`, and an aligned
/// container of that size pads to the alignment. One heap lives for the life
/// of a firmware; its descriptor is this static, so the region is whole
/// segments. A second heap, should a firmware create one, takes a page from
/// the region and costs the segment that page breaks.
///
/// Bare metal only — a hosted target has an OS to allocate from, and pays
/// nothing for this.
#[cfg(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32")))]
struct FirstHeapBox(core::cell::UnsafeCell<core::mem::MaybeUninit<crate::init::ThreadData>>);

// SAFETY: handed out exactly once, by `take_first_heap_box`'s swap, on the
// one thread a bare-metal build has; nothing else names the cell.
#[cfg(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32")))]
unsafe impl Sync for FirstHeapBox {}

#[cfg(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32")))]
static FIRST_HEAP_BOX: FirstHeapBox =
    FirstHeapBox(core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()));
#[cfg(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32")))]
static FIRST_HEAP_BOX_TAKEN: AtomicBool = AtomicBool::new(false);

/// The first heap's descriptor storage, once; `None` afterwards and on every
/// hosted target. Uninitialised: the caller writes every field, as it does
/// for a fresh page.
#[must_use]
pub fn take_first_heap_box() -> Option<*mut crate::init::HeapBox> {
    #[cfg(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32")))]
    {
        if FIRST_HEAP_BOX_TAKEN.swap(true, Ordering::AcqRel) {
            None
        } else {
            Some(FIRST_HEAP_BOX.0.get().cast())
        }
    }
    #[cfg(not(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32"))))]
    {
        None
    }
}

/// Whether `hb` is the descriptor [`take_first_heap_box`] handed out, i.e.
/// storage that must never be returned to the region.
#[must_use]
pub fn is_first_heap_box(hb: *const crate::init::HeapBox) -> bool {
    #[cfg(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32")))]
    {
        core::ptr::eq(hb, FIRST_HEAP_BOX.0.get().cast_const().cast())
    }
    #[cfg(not(all(not(miri), not(windows), not(unix), not(target_arch = "wasm32"))))]
    {
        let _ = hb;
        false
    }
}

/// A firmware's heap region: `N` bytes of static storage, [`REGION_ALIGN`]-
/// aligned by construction, a whole number of segments so it carries no
/// padding, handed to the allocator once.
///
/// ```ignore
/// use rs_alloc::fixed::{Region, good_region_size};
///
/// static HEAP: Region<{ good_region_size(10 << 20) }> = Region::new();
///
/// fn main() {
///     let usable = HEAP.give().expect("the region is accepted, and given once");
///     // On a 32-bit target, usable == 8 MiB: two segments, nothing stranded.
/// }
/// ```
///
/// This exists because the alternatives both lose memory. The caller's own
/// `static [u8; N]` has alignment 1, and every sizing rule in this module
/// assumes a [`REGION_ALIGN`]-aligned base, so a region sized by
/// [`good_region_size`] but placed by the linker at an arbitrary address
/// yields one segment fewer than its name says fifteen times in sixteen.
/// And a caller's own segment-aligned container around a size that is not
/// whole segments is rounded up to the alignment: on a 32-bit target 6 MiB
/// become 8 MiB in `.bss`. This type is aligned AND a whole number of
/// segments, so `size_of::<Region<N>>() == N` and the region is the
/// segments it serves, exactly.
///
/// `const fn new()`, so it is a `static` and the bytes sit in the image's
/// `.bss` rather than on anybody's stack; `N` is checked at compile time to
/// be at least one segment and a multiple of `SEGMENT_SIZE`, so
/// `Region<{ good_region_size(x) }>` for a budget below the floor is a build
/// error rather than a board run.
///
/// **Its alignment is 16 bytes, not a segment, and that is the whole RAM
/// story.** Segments stride from the region's base rather than from address
/// zero (`crate::REGION_STRIDES`), so the linker owes this static no gap.
/// A segment-aligned type would leave up to a segment of gap in front of it,
/// charged to no section and invisible to `size -A`; at 16 bytes,
/// `.data + .bss + .stack` reconciles, and the section a region lives in is
/// the section it costs.
#[repr(C, align(16))]
pub struct Region<const N: usize> {
    bytes: core::cell::UnsafeCell<[u8; N]>,
}

/// Whether any [`Region`] has been given. ONE flag for every instance rather
/// than a field in each: a field — even one byte — beside the array pads the
/// type to its alignment, which is the padding this type exists to avoid.
/// One region can ever be registered per program, so one
/// flag is exact, and it is swapped BEFORE the `&mut` is formed so a second
/// `give` on the same instance never aliases the first.
static REGION_GIVEN: AtomicBool = AtomicBool::new(false);

// The literal in `repr(align)` cannot name a constant, so pin it to the
// alignment a region's base needs; and a whole-segment size at that
// alignment must not be padded, or the type has failed its purpose.
const _: () = assert!(
    core::mem::align_of::<Region<MIN_REGION>>() == REGION_ALIGN,
    "Region's alignment must equal REGION_ALIGN"
);
const _: () = assert!(
    core::mem::size_of::<Region<MIN_REGION>>() == MIN_REGION,
    "Region must carry no padding"
);

// SAFETY: the bytes are handed out exactly once. `give` swaps the
// module-wide `REGION_GIVEN` first and every later call, on any instance, is
// refused without touching `bytes`; nothing else in this module reads or
// writes `bytes`, so the one `&'static mut` that `give` produces is never
// aliased.
unsafe impl<const N: usize> Sync for Region<N> {}

impl<const N: usize> Region<N> {
    /// Bytes this region serves as segments: all of them, because the base
    /// is aligned and `N` is whole segments. Equal to `N`; spelled out so a
    /// firmware's `const` assertions read as what they mean.
    pub const USABLE: usize = usable_bytes(0, N);

    /// Reserve `N` bytes. A build error when `N` is not a whole number of
    /// segments, or cannot hold one.
    #[must_use]
    pub const fn new() -> Self {
        const {
            assert!(
                N >= MIN_REGION,
                "Region<N>: N cannot hold one segment (4 MiB on a 32-bit target, \
                 32 MiB on a 64-bit one)"
            );
            assert!(
                N.is_multiple_of(crate::types::SEGMENT_SIZE),
                "Region<N>: N must be a whole number of segments - size it with \
                 good_region_size(budget) or region_for(usable)"
            );
        }
        Region {
            bytes: core::cell::UnsafeCell::new([0; N]),
        }
    }

    /// Hand the region to the allocator. Call once, before the first
    /// allocation. Returns the bytes the allocator can serve from it, which
    /// for this type is [`Region::USABLE`].
    ///
    /// # Errors
    /// [`FERR_REGISTERED`] on a second call, on any `Region`, or when a
    /// region was registered through [`init_region`] directly;
    /// [`init_region`]'s other codes as documented there
    /// ([`FERR_MISALIGNED`] cannot occur — that is what this type is for).
    pub fn give(&'static self) -> Result<usize, PrimError> {
        if REGION_GIVEN.swap(true, Ordering::AcqRel) {
            return Err(FERR_REGISTERED);
        }
        // SAFETY: the swap above succeeded, so this is the first `give` on
        // any `Region` in the program; `self` is `'static`, so the bytes live
        // for the program; and no other code touches `bytes`, so this is the
        // only reference to them there will ever be.
        let bytes: &'static mut [u8] = unsafe { &mut *self.bytes.get() };
        let base = bytes.as_ptr().expose_provenance();
        init_region(bytes)?;
        Ok(usable_bytes(base, N))
    }

    /// Bytes the allocator can serve from this region at its real base.
    /// Equal to [`Region::USABLE`], because the base is aligned; exposed so a
    /// firmware can log what it measured rather than what it assumed.
    #[must_use]
    pub fn usable(&self) -> usize {
        usable_bytes(self.bytes.get().expose_provenance(), N)
    }

    /// The region's size in bytes.
    #[must_use]
    pub const fn len(&self) -> usize {
        N
    }

    /// Whether the region is empty; never, since `N >= MIN_REGION`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        N == 0
    }
}

impl<const N: usize> Default for Region<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether `addr` lies inside the registered region.
///
/// On a one-region target this IS the segment map: the allocator's memory is
/// exactly one range, whose bounds this backend already holds, so
/// `segment_map::contains` answers with two compares here instead of a
/// range table. Same best-effort
/// meaning as the map's: memory we own, not memory currently allocated.
/// `false` before a region is registered.
#[must_use]
pub fn region_contains(addr: usize) -> bool {
    let base = REGION_BASE.load(Ordering::Relaxed);
    let len = REGION_LEN.load(Ordering::Relaxed);
    len != 0 && addr >= base && addr - base < len
}

/// What alignment is measured from: the region's base, which segments
/// stride from. The one definition both [`prim_alloc`] and [`region_capacity`]
/// read, so a placement and a report cannot disagree.
#[inline]
fn stride_origin() -> usize {
    REGION_BASE.load(Ordering::Relaxed)
}

/// The origin segments stride from: the registered region's base, or 0 while
/// none is registered — when no pointer can be ours and the answer is the
/// hosted mask's. Crate-internal: `ptr_segment` and the free-list plausibility
/// check are its callers (`crate::REGION_STRIDES`).
#[inline]
pub(crate) fn stride_base() -> usize {
    REGION_BASE.load(Ordering::Relaxed)
}

/// The region's occupancy: `(used, free, total)` bytes.
///
/// A fixed-region allocator that cannot report how much of its region is out
/// is unmeasurable on exactly the deployment it exists for (compare
/// `esp_alloc::HEAP`'s `used()`/`free()`). `used` is derived (`total - free`) rather than counted, so it
/// cannot drift from the free list.
///
/// A snapshot: another thread could change it, though on the single-threaded
/// targets this backend serves there is no other thread.
#[must_use]
pub fn region_stats() -> (usize, usize, usize) {
    let _g = Guard::acquire(&LOCK);
    let total = REGION_LEN.load(Ordering::Relaxed);
    let free: usize = (0..EXT_COUNT.load(Ordering::Relaxed))
        .map(|i| EXT_LEN[i].load(Ordering::Relaxed))
        .sum();
    (total - free, free, total)
}

/// What the region can still SERVE, which is not what is merely free:
/// `(whole segments still placeable, largest single allocation in bytes)`.
///
/// [`region_stats`] answers "how many bytes are unclaimed" and that number
/// **hides the constraint that actually fails an allocation**: on a 32-bit
/// target a region can show 6 MiB free and fail a 4 MiB request. This
/// function answers `(1, 4_161_536)` there and names the reason — one whole
/// segment left, and its header slice keeps a segment-sized block out of
/// it.
///
/// The second value is the largest DEDICATED allocation placeable in a fresh
/// run of segments. A request at or below [`LARGEST_SHARED_ALLOC`] may still
/// succeed above this figure by sharing a segment that is already carved,
/// which this backend cannot see — so treat it as the floor of what will
/// work, not the ceiling.
///
/// A snapshot, as [`region_stats`] is.
#[must_use]
pub fn region_capacity() -> (usize, usize) {
    let _g = Guard::acquire(&LOCK);
    let seg = crate::types::SEGMENT_SIZE;
    let origin = stride_origin();
    let mut segments = 0usize;
    let mut largest = 0usize;
    for i in 0..EXT_COUNT.load(Ordering::Relaxed) {
        let base = EXT_BASE[i].load(Ordering::Relaxed);
        let len = EXT_LEN[i].load(Ordering::Relaxed);
        let end = base + len;
        // The first segment stride at or above this extent's base.
        let first = origin + (base - origin).next_multiple_of(seg);
        if first >= end {
            continue;
        }
        let run = end - first;
        segments += run / seg;
        if run > crate::types::SEGMENT_SLICE_SIZE {
            let placeable = run - crate::types::SEGMENT_SLICE_SIZE;
            if placeable > largest {
                largest = placeable;
            }
        }
    }
    (segments, largest)
}

/// Remove the extent at `idx`, shifting the tail down to keep the list sorted.
fn remove_at(idx: usize) {
    let n = EXT_COUNT.load(Ordering::Relaxed);
    for i in idx..n - 1 {
        EXT_BASE[i].store(EXT_BASE[i + 1].load(Ordering::Relaxed), Ordering::Relaxed);
        EXT_LEN[i].store(EXT_LEN[i + 1].load(Ordering::Relaxed), Ordering::Relaxed);
    }
    EXT_COUNT.store(n - 1, Ordering::Relaxed);
}

/// Insert `(base, len)` at `idx`, shifting the tail up. Caller has checked
/// there is room.
fn insert_at(idx: usize, base: usize, len: usize) {
    let n = EXT_COUNT.load(Ordering::Relaxed);
    let mut i = n;
    while i > idx {
        EXT_BASE[i].store(EXT_BASE[i - 1].load(Ordering::Relaxed), Ordering::Relaxed);
        EXT_LEN[i].store(EXT_LEN[i - 1].load(Ordering::Relaxed), Ordering::Relaxed);
        i -= 1;
    }
    EXT_BASE[idx].store(base, Ordering::Relaxed);
    EXT_LEN[idx].store(len, Ordering::Relaxed);
    EXT_COUNT.store(n + 1, Ordering::Relaxed);
}

/// A slice must be at least a page.
///
/// `page_queue::good_size` answers the large range with `os::page_align_up`, but the
/// large path allocates EXACT SLICES. `usable_size >= good_size` — an
/// ABI-visible promise, and a proptest — therefore holds only while a slice is
/// no smaller than a page. With a 2 KiB slice, `good_size(49_153)` would
/// promise 53,248 while the 25-slice span delivers 51,200.
const _: () = assert!(
    crate::types::SEGMENT_SLICE_SIZE >= FIXED_PAGE,
    "SEGMENT_SLICE_SIZE must be >= FIXED_PAGE or good_size over-promises"
);

pub(super) fn prim_mem_init() -> MemConfig {
    MemConfig {
        page_size: FIXED_PAGE,
        alloc_granularity: FIXED_PAGE,
        os_large_page_size: 0,
        os_has_overcommit: false,
        // A sub-range can be returned independently: `free` takes any extent.
        has_partial_free: true,
    }
}

/// Where inside `[base, base + len)` a `size`-byte `align`-aligned block goes:
/// the HIGHEST such address when `from_top`, the lowest otherwise. `None` when
/// it does not fit. `align` is a power of two (it comes from a `Layout` or from
/// [`FIXED_PAGE`]), so the top-down case is a mask.
fn place(
    base: usize,
    len: usize,
    size: usize,
    align: usize,
    from_top: bool,
    origin: usize,
) -> Option<usize> {
    if size > len {
        return None;
    }
    debug_assert!(base >= origin, "an extent lies inside the region");
    // Alignment is measured from `origin` — the region's base — not from
    // address zero: segments stride from it and `ptr_segment` resolves against
    // it (`crate::REGION_STRIDES`). `origin` is REGION_ALIGN-aligned, so a
    // request aligned no coarser than that is aligned in absolute terms too.
    let at = if from_top {
        origin + ((base + len - size - origin) & !(align - 1))
    } else {
        origin + align_up(base - origin, align)
    };
    // Top-down can mask below `base`; bottom-up can align past the end. Compare
    // on the sum, not a subtraction that would wrap.
    if at < base || at.saturating_add(size) > base + len {
        return None;
    }
    Some(at)
}

/// Two-ended first-fit over the free list, honouring `try_alignment`.
///
/// **Coarsely-aligned requests take the bottom; merely page-aligned ones take
/// the top.** That split is the whole point on a chip-sized region. A
/// `SEGMENT_SIZE` reservation can only start on a `SEGMENT_SIZE` stride from
/// the region's base, so every byte handed out below one pushes it to the next — a single 4 KiB heap
/// block placed at the bottom of the region costs an entire segment of reach,
/// leaving free-list bytes no segment request can use. Requests that do NOT care about coarse alignment are
/// the ones that can move, so they are the ones that move.
///
/// Alignment slack around the chosen placement is not lost: head and tail stay
/// on the list as their own extents, which is what makes repeated aligned
/// requests on a small region survivable at all.
///
/// # Errors
/// [`FERR`] when no region is registered, when no extent can hold
/// `size` at `try_alignment` — which is what a `SEGMENT_SIZE` request on a
/// chip-sized region does — or when splitting would need more than
/// [`MAX_EXTENTS`] entries.
pub(super) fn prim_alloc(
    size: usize,
    try_alignment: usize,
    _commit: bool,
    _allow_large: bool,
) -> Result<Alloc, PrimError> {
    if size == 0 {
        return Err(FERR);
    }
    let align = try_alignment.max(FIXED_PAGE);
    let size = align_up(size, FIXED_PAGE);

    let _g = Guard::acquire(&LOCK);
    if REGION_LEN.load(Ordering::Relaxed) == 0 {
        return Err(FERR);
    }
    let origin = stride_origin();

    // Page-aligned requests search from the HIGHEST extent down and settle at
    // its top; coarsely-aligned ones search from the lowest up.
    let from_top = align == FIXED_PAGE;
    let n = EXT_COUNT.load(Ordering::Relaxed);
    for k in 0..n {
        let i = if from_top { n - 1 - k } else { k };
        let base = EXT_BASE[i].load(Ordering::Relaxed);
        let len = EXT_LEN[i].load(Ordering::Relaxed);
        let Some(aligned) = place(base, len, size, align, from_top, origin) else {
            continue;
        };
        let head = aligned - base;
        let tail = (base + len) - (aligned + size);

        // Splitting an extent into head + tail costs one extra entry; growing
        // the list by one must stay inside the bound, or nothing moves.
        if head > 0 && tail > 0 && n + 1 > MAX_EXTENTS {
            return Err(FERR);
        }

        remove_at(i);
        let mut at = i;
        if head > 0 {
            insert_at(at, base, head);
            at += 1;
        }
        if tail > 0 {
            insert_at(at, aligned + size, tail);
        }
        return Ok(Alloc {
            ptr: core::ptr::with_exposed_provenance_mut(aligned),
            is_large: false,
            // Conservative: a recycled extent holds whatever its last tenant
            // left. See the module doc.
            is_zero: false,
        });
    }
    Err(FERR)
}

/// Return an extent to the free list, coalescing with either neighbour.
///
/// # Errors
/// [`FERR`] if the range is not inside the registered region, or if the list is
/// full and the range touches neither neighbour. The latter is the
/// [`MAX_EXTENTS`] bound biting; it refuses rather than dropping the range.
pub(super) fn prim_free(res: Reservation) -> Result<(), PrimError> {
    let (ptr, size) = res.into_raw_parts();
    let base = ptr.expose_provenance();
    let size = align_up(size, FIXED_PAGE);

    let _g = Guard::acquire(&LOCK);
    let rbase = REGION_BASE.load(Ordering::Relaxed);
    let rlen = REGION_LEN.load(Ordering::Relaxed);
    if rlen == 0 || base < rbase || base + size > rbase + rlen {
        return Err(FERR);
    }

    let n = EXT_COUNT.load(Ordering::Relaxed);
    // Sorted insertion point: the first extent starting above `base`.
    let idx = EXT_BASE[..n]
        .iter()
        .position(|e| e.load(Ordering::Relaxed) > base)
        .unwrap_or(n);

    let prev_touches = idx > 0 && {
        let pb = EXT_BASE[idx - 1].load(Ordering::Relaxed);
        pb + EXT_LEN[idx - 1].load(Ordering::Relaxed) == base
    };
    let next_touches = idx < n && EXT_BASE[idx].load(Ordering::Relaxed) == base + size;

    match (prev_touches, next_touches) {
        // Bridges two extents: absorb both into the earlier one.
        (true, true) => {
            let grown = EXT_LEN[idx - 1].load(Ordering::Relaxed)
                + size
                + EXT_LEN[idx].load(Ordering::Relaxed);
            EXT_LEN[idx - 1].store(grown, Ordering::Relaxed);
            remove_at(idx);
        }
        (true, false) => {
            let grown = EXT_LEN[idx - 1].load(Ordering::Relaxed) + size;
            EXT_LEN[idx - 1].store(grown, Ordering::Relaxed);
        }
        (false, true) => {
            EXT_BASE[idx].store(base, Ordering::Relaxed);
            let grown = EXT_LEN[idx].load(Ordering::Relaxed) + size;
            EXT_LEN[idx].store(grown, Ordering::Relaxed);
        }
        (false, false) => {
            if n >= MAX_EXTENTS {
                return Err(FERR);
            }
            insert_at(idx, base, size);
        }
    }
    Ok(())
}

/// Always backed; reports NOT-known-zero, because [`prim_decommit`] preserves
/// contents here.
#[allow(
    clippy::unnecessary_wraps,
    reason = "the prim backends share one signature; a no-op backend still returns the contract's Result"
)]
pub(super) fn prim_commit(_span: &Span<'_>) -> Result<bool, PrimError> {
    Ok(false)
}

/// No-op. `false` = no re-commit needed, contents preserved.
#[allow(
    clippy::unnecessary_wraps,
    reason = "the prim backends share one signature; a no-op backend still returns the contract's Result"
)]
pub(super) fn prim_decommit(_range: &Range<'_>) -> Result<bool, PrimError> {
    Ok(false)
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "the prim backends share one signature; a no-op backend still returns the contract's Result"
)]
pub(super) fn prim_reset(_range: &Range<'_>) -> Result<(), PrimError> {
    Ok(())
}

/// No MMU. Fail loudly rather than pretend — same reasoning as the wasm arm.
pub(super) fn prim_protect(_range: &Range<'_>, _on: bool) -> Result<(), PrimError> {
    Err(FERR)
}

pub(super) fn range_is_reserved(ptr: *const u8, size: usize) -> bool {
    let start = ptr as usize;
    let Some(last) = start.checked_add(size.saturating_sub(1)) else {
        return false;
    };
    region_contains(start) && region_contains(last)
}

pub(super) fn prim_numa_node_count() -> usize {
    1
}

/// One thread, so one id. Must be non-zero: zero is the allocator's "segment is
/// abandoned" sentinel.
#[inline]
pub(super) fn prim_thread_id() -> usize {
    1
}

/// No clock. A monotonic counter preserves purge ORDERING, which is all the
/// purge policy reads; duration does not survive.
///
/// **Two 32-bit words, not one `AtomicU64`.** The seam's return type is `u64`,
/// but this backend's whole reason to exist is a target without 64-bit
/// atomics, where an `AtomicU64` cannot be used. Widening two `AtomicU32`s under their own lock keeps the full
/// range without one, and a 32-bit counter alone would wrap and invert purge
/// ordering, which is exactly the property this function exists to provide.
///
/// The lock is separate from [`LOCK`] on purpose: [`Guard`] is not reentrant,
/// and a shared lock would deadlock the moment an allocation path wanted a
/// timestamp.
static CLOCK_LOCK: AtomicBool = AtomicBool::new(false);
static TICK_LO: AtomicU32 = AtomicU32::new(0);
static TICK_HI: AtomicU32 = AtomicU32::new(0);

pub(super) fn prim_clock_now() -> u64 {
    let _g = Guard::acquire(&CLOCK_LOCK);
    let (lo, carry) = TICK_LO.load(Ordering::Relaxed).overflowing_add(1);
    TICK_LO.store(lo, Ordering::Relaxed);
    let hi = if carry {
        let h = TICK_HI.load(Ordering::Relaxed).wrapping_add(1);
        TICK_HI.store(h, Ordering::Relaxed);
        h
    } else {
        TICK_HI.load(Ordering::Relaxed)
    };
    (u64::from(hi) << 32) | u64::from(lo)
}

/// TLS for a single-threaded world: a fixed static table. Destructors are
/// accepted and never run — there is no thread exit.
const MAX_TLS: usize = 8;
static TLS_VALUES: [AtomicUsize; MAX_TLS] = [const { AtomicUsize::new(0) }; MAX_TLS];
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);

pub(super) struct TlsSlotImpl(usize);

pub(super) fn tls_new(_dtor: Option<TlsDtor>) -> Option<TlsSlotImpl> {
    let idx = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
    if idx < MAX_TLS {
        Some(TlsSlotImpl(idx))
    } else {
        None
    }
}

pub(super) fn tls_get(slot: &TlsSlotImpl) -> *mut c_void {
    core::ptr::with_exposed_provenance_mut(TLS_VALUES[slot.0].load(Ordering::Relaxed))
}

pub(super) fn tls_set(slot: &TlsSlotImpl, value: *mut c_void) {
    TLS_VALUES[slot.0].store(value.expose_provenance(), Ordering::Relaxed);
}

pub(super) fn tls_raw(slot: &TlsSlotImpl) -> usize {
    slot.0
}

pub(super) fn tls_from_raw(raw: usize) -> TlsSlotImpl {
    TlsSlotImpl(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SEGMENT_SIZE;

    /// Unlike the wasm backend, `free` here really frees — so the arena's
    /// adopt-on-free path folds away, exactly as on every platform whose free
    /// works. A `const` assertion because it is a compile-time fact.
    const _: () = assert!(super::super::FREE_RETURNS_MEMORY);

    /// [`prim_free`] of the raw parts of a block [`prim_alloc`] served.
    ///
    /// # Safety
    /// `p` and `n` are one unfreed block of [`prim_alloc`]'s.
    unsafe fn free_raw(p: *mut u8, n: usize) -> Result<(), PrimError> {
        // SAFETY: per contract.
        prim_free(unsafe { Reservation::from_raw_parts(p, n) }.ok_or(FERR)?)
    }

    /// The whole free list, as `(base_offset, len)` against the region base.
    fn extents() -> Vec<(usize, usize)> {
        let _g = Guard::acquire(&LOCK);
        let rbase = REGION_BASE.load(Ordering::Relaxed);
        (0..EXT_COUNT.load(Ordering::Relaxed))
            .map(|i| {
                (
                    EXT_BASE[i].load(Ordering::Relaxed) - rbase,
                    EXT_LEN[i].load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    fn free_total() -> usize {
        extents().iter().map(|e| e.1).sum()
    }

    /// A static region of two segments plus ONE page, served and recycled.
    ///
    /// One `#[test]` rather than several, because the free list is process-wide
    /// state that `init_region` deliberately refuses to re-initialise — so the
    /// ordering has to be explicit rather than left to the harness.
    /// `static mut` rather than a leak so the test needs no allocator of its
    /// own — the one under test is the allocator.
    ///
    /// The odd page is what makes the two-ended placement test's half two
    /// able to fail. A region that is an exact multiple of `SEGMENT_SIZE`
    /// cannot tell the two placement policies apart — a page off either end
    /// costs a segment — so at whole segments the assertion would pass under
    /// the bug it exists to catch. `K * SEGMENT_SIZE + FIXED_PAGE` on an aligned
    /// base is the shape the board actually has, and the shape that
    /// discriminates.
    ///
    /// The base is carved at RUNTIME from an oversized backing array, and
    /// carved DELIBERATELY OFF every segment boundary: `RAGGED` bytes past a
    /// 64 KiB line, on the 16-byte grid. Segments stride from the base
    /// (`crate::REGION_STRIDES`), so a region at such an address must serve
    /// exactly what an aligned one does. Carving the window also
    /// matches how a linker script hands a chip its heap.
    const GRID: usize = 64 * 1024;
    const RAGGED: usize = 0x1f0;
    const SLACK: usize = GRID + RAGGED;
    /// Two segments and a page, so that a segment is served from it.
    const N: usize = 2 * SEGMENT_SIZE + FIXED_PAGE;
    static mut BACKING: [u8; N + SLACK] = [0; N + SLACK];
    static mut OTHER: [u8; FIXED_PAGE] = [0; FIXED_PAGE];

    #[test]
    fn serves_and_recycles_a_static_region() {
        // The window inside BACKING: `RAGGED` past a 64 KiB line, so the
        // base is off the segment grid on purpose. `add`
        // keeps the array's provenance, so the slice below is a real borrow
        // of it.
        let bp = (&raw mut BACKING).cast::<u8>();
        let skip = align_up(bp.expose_provenance(), GRID) - bp.expose_provenance() + RAGGED;
        // SAFETY: `skip < GRID + RAGGED == SLACK`, so `skip + N` is inside BACKING.
        let rp = unsafe { bp.add(skip) };
        assert_eq!(
            rp.expose_provenance() % REGION_ALIGN,
            0,
            "on the grid the base needs"
        );
        assert_eq!(
            rp.expose_provenance() % GRID,
            RAGGED,
            "and where the test put it"
        );
        // SAFETY: the only reference ever taken to REGION, handed straight to
        // init_region which requires (and consumes) exactly that exclusivity.
        let region: &'static mut [u8] = unsafe { core::slice::from_raw_parts_mut(rp, N) };

        // The negative cases FIRST: each must be refused without consuming the
        // one registration this backend accepts.
        let tiny: &'static mut [u8] = &mut [];
        assert_eq!(
            init_region(tiny),
            Err(FERR_TOO_SMALL),
            "a region below one page is refused, and says which"
        );

        init_region(region).expect("two segments fit in N");
        assert_eq!(free_total(), N, "the whole region starts free");
        assert_eq!(extents().len(), 1, "as one extent");

        // A second registration is refused, and says so distinctly.
        let op = &raw mut OTHER;
        // SAFETY: as above; the call is expected to fail before it stores it.
        let other: &'static mut [u8] =
            unsafe { core::slice::from_raw_parts_mut(op.cast::<u8>(), FIXED_PAGE) };
        let second = init_region(other);
        assert!(second.is_err(), "no second region");

        // Serve three page-aligned blocks.
        let (a, b, c) = (
            prim_alloc(64 * 1024, FIXED_PAGE, true, false).expect("a"),
            prim_alloc(128 * 1024, FIXED_PAGE, true, false).expect("b"),
            prim_alloc(64 * 1024, FIXED_PAGE, true, false).expect("c"),
        );
        assert_eq!(free_total(), N - 256 * 1024, "three blocks are out");
        assert!(!a.is_zero, "recycled memory is never claimed zero");

        // Blocks are distinct, in the region, and do not overlap.
        let base = REGION_BASE.load(Ordering::Relaxed);
        for (p, len) in [(a.ptr, 64 * 1024), (b.ptr, 128 * 1024), (c.ptr, 64 * 1024)] {
            let off = p.expose_provenance() - base;
            assert!(off + len <= N, "block lies inside the region");
        }
        assert_ne!(a.ptr, b.ptr);
        assert_ne!(b.ptr, c.ptr);

        // Write a pattern through each and read it back: the region is real
        // memory, not just bookkeeping.
        for (p, len, tag) in [(a.ptr, 64 * 1024, 0xA5u8), (b.ptr, 128 * 1024, 0x5Au8)] {
            // SAFETY: `p` is a live block of `len` bytes from `alloc` above.
            unsafe {
                core::ptr::write_bytes(p, tag, len);
                assert_eq!(*p, tag);
                assert_eq!(*p.add(len - 1), tag);
            }
        }

        // Free the middle block: it becomes its own extent, no coalescing.
        let holes = extents().len();
        // SAFETY: `b` came from `alloc` and is unfreed.
        unsafe { free_raw(b.ptr, 128 * 1024).expect("free b") };
        assert_eq!(free_total(), N - 128 * 1024);
        assert_eq!(extents().len(), holes + 1, "an isolated hole");

        // Free its neighbours: everything coalesces back to one extent.
        // SAFETY: both came from `alloc` and are unfreed.
        unsafe {
            free_raw(a.ptr, 64 * 1024).expect("free a");
            free_raw(c.ptr, 64 * 1024).expect("free c");
        }
        assert_eq!(free_total(), N, "the whole region is back");
        assert_eq!(extents().len(), 1, "coalesced into one extent");

        // The region is reusable: the same 256 KiB can be served again.
        let d = prim_alloc(256 * 1024, FIXED_PAGE, true, false).expect("d");
        assert_eq!(free_total(), N - 256 * 1024);
        // SAFETY: `d` is live and unfreed.
        unsafe { free_raw(d.ptr, 256 * 1024).expect("free d") };
        assert_eq!(free_total(), N);

        // ---- segment strides from the base, both sides ----
        //
        // This lives HERE, and not in a test of its own, because the free list
        // is process-wide and the harness orders tests arbitrarily: standalone,
        // it would pass while NO region is registered, i.e. for the trivial
        // reason rather than the interesting one.
        //
        // A whole segment is served on a stride from the base, and a
        // segment-aligned page at the base itself.
        assert_eq!(free_total(), N, "the whole region is free before this");
        let base = REGION_BASE.load(Ordering::Relaxed);
        let al = prim_alloc(FIXED_PAGE, SEGMENT_SIZE, true, false)
            .expect("the region's base is its first segment stride");
        assert_eq!(
            al.ptr.expose_provenance(),
            base,
            "served AT the base: stride 0, whatever the address"
        );
        // SAFETY: `al` is live and unfreed.
        unsafe { free_raw(al.ptr, FIXED_PAGE).expect("free the aligned page") };
        let a = prim_alloc(SEGMENT_SIZE, SEGMENT_SIZE, true, false)
            .expect("a segment fits in a region of two");
        assert_eq!(
            a.ptr.expose_provenance(),
            base,
            "the first stride is the base itself"
        );
        assert_ne!(
            a.ptr.expose_provenance() % SEGMENT_SIZE,
            0,
            "and it is NOT segment-aligned in absolute terms: the region was carved ragged on purpose"
        );
        assert_eq!(free_total(), N - SEGMENT_SIZE);
        // SAFETY: `a` is live and unfreed.
        unsafe { free_raw(a.ptr, SEGMENT_SIZE).expect("free the segment") };
        assert_eq!(free_total(), N);

        // ---- the two-ended placement, both halves ----
        //
        // Also here rather than standalone, for the same process-wide-state
        // reason as above.
        //
        // HALF ONE, the mechanism: a merely page-aligned request goes to the
        // TOP, leaving the low end of the region contiguous. Under a
        // bottom-only first-fit this offset would be 0 and the surviving extent
        // would start at FIXED_PAGE, so a 4 KiB heap block would cost a whole
        // segment of reach.
        let top = prim_alloc(FIXED_PAGE, FIXED_PAGE, true, false).expect("top");
        assert_eq!(
            top.ptr.expose_provenance() - REGION_BASE.load(Ordering::Relaxed),
            N - FIXED_PAGE,
            "a page-aligned request is placed at the top of the region"
        );
        assert_eq!(
            extents(),
            vec![(0, N - FIXED_PAGE)],
            "and leaves the low end as ONE contiguous extent"
        );
        // SAFETY: `top` is live and unfreed.
        unsafe { free_raw(top.ptr, FIXED_PAGE).expect("free top") };
        assert_eq!(free_total(), N);

        // HALF TWO, the consequence: taking that
        // page must not cost a single SEGMENT_SIZE-aligned segment. Counted
        // both ways rather than asserted, so the test states the property
        // itself: the page costs no segment of reach.
        let clean = greedy_segments();
        assert_eq!(free_total(), N, "counting segments leaves the region whole");
        let hdr = prim_alloc(FIXED_PAGE, FIXED_PAGE, true, false).expect("hdr");
        let with_hdr = greedy_segments();
        assert_eq!(
            with_hdr, clean,
            "a page-sized block must not cost a whole segment of reach"
        );
        // SAFETY: `hdr` is live and unfreed.
        unsafe { free_raw(hdr.ptr, FIXED_PAGE).expect("free hdr") };
        assert_eq!(free_total(), N, "and the region ends whole");

        // ---- the large-allocation ceiling ----
        //
        // A segment-sized request reserves two segments (its header slice
        // does not fit beside it). Here against the real extent allocator,
        // and pinned to what `dedicated_segments` predicts so the sizing API
        // and the backend cannot drift.
        //
        // Also here rather than standalone, for the same process-wide-state
        // reason as above.
        assert_eq!(free_total(), N, "the region is whole before this");
        let seg_count = N / SEGMENT_SIZE;
        if seg_count >= 2 {
            // A request of exactly SEGMENT_SIZE is the shape that fails.
            let size = SEGMENT_SIZE;
            let cost = dedicated_segments(size);
            // The whole finding in one assertion: an allocation the size of a
            // segment can NEVER share one, because the header owns slice 0.
            if size > LARGEST_SHARED_ALLOC {
                assert!(
                    cost >= 2,
                    "a SEGMENT_SIZE request cannot fit one segment: the header owns slice 0"
                );
            }
            let served = greedy_dedicated(size);
            assert_eq!(free_total(), N, "counting leaves the region whole");
            assert!(served >= 1, "a region of {seg_count} segments serves none");

            // THE SYMPTOM, as a property rather than a placement
            // count: the region is left with far more free bytes than the
            // payload it managed to serve. At a geometry where a
            // segment-sized request is DEDICATED, utilisation cannot reach
            // half, because every block drags a header into a second segment.
            if cost >= 2 {
                assert!(
                    served * size * 2 <= N + SEGMENT_SIZE,
                    "dedicated blocks cannot use half the region: served {served} x {size} of {N}"
                );
            }

            // And the hidden half: the FIRST small
            // allocation claims a WHOLE segment (a normal segment is a
            // SEGMENT_SIZE reservation), so it costs a large consumer reach.
            // This is why a region serves 1 where the arithmetic on free
            // bytes alone suggests more.
            let seg_taken = prim_alloc(SEGMENT_SIZE, SEGMENT_SIZE, true, false).expect("a segment");
            let after_small = greedy_dedicated(size);
            // SAFETY: `seg_taken` is live and unfreed.
            unsafe { free_raw(seg_taken.ptr, SEGMENT_SIZE).expect("free the segment") };
            assert_eq!(free_total(), N, "and the region ends whole");
            assert!(
                after_small <= served,
                "taking a segment cannot increase the large-allocation reach"
            );

            // `region_for_allocs` must not promise a region that would fail:
            // whatever this region actually served, the API's answer for one
            // MORE block has to be bigger than this region.
            let promised = region_for_allocs(size, served + 1);
            assert!(
                promised > N,
                "region_for_allocs({size}, {}) = {promised} must exceed the {N} that served {served}",
                served + 1
            );
        }
    }

    /// Serve as many DEDICATED reservations of `size` as the region will take,
    /// then hand them all back. The request shape is a huge segment's:
    /// one slice of header, the payload, page-rounded, at `SEGMENT_SIZE`
    /// alignment - which is exactly why it cannot share a segment.
    fn greedy_dedicated(size: usize) -> usize {
        let want = align_up(crate::types::SEGMENT_SLICE_SIZE + size, FIXED_PAGE);
        let mut held = Vec::new();
        while let Ok(a) = prim_alloc(want, SEGMENT_SIZE, true, false) {
            held.push(a.ptr);
        }
        let n = held.len();
        for p in held {
            // SAFETY: each `p` came from the `alloc` above and is unfreed.
            unsafe { free_raw(p, want).expect("free a counted reservation") };
        }
        n
    }

    /// Serve `SEGMENT_SIZE`-aligned segments until the region refuses, then
    /// hand them all back. Returns how many it managed — the region's segment
    /// *reach*, which is the quantity the two-ended placement protects.
    fn greedy_segments() -> usize {
        let mut held = Vec::new();
        while let Ok(a) = prim_alloc(SEGMENT_SIZE, SEGMENT_SIZE, true, false) {
            held.push(a.ptr);
        }
        let n = held.len();
        for p in held {
            // SAFETY: each `p` came from the `alloc` above and is unfreed.
            unsafe { free_raw(p, SEGMENT_SIZE).expect("free a counted segment") };
        }
        n
    }

    /// `usable_bytes` is pure arithmetic, so it gets its own test with no
    /// global state. A budget rounds DOWN to the largest zero-waste region,
    /// a need rounds UP to the smallest sufficient one, and both agree with
    /// `usable_bytes` to the byte. Whole segments: the heap descriptor is a
    /// static, so no page is added.
    #[test]
    fn good_region_size_strands_nothing() {
        use crate::types::SEGMENT_SIZE as SEG;
        // A round budget of three segments and a bit strands the bit; the
        // good size strands nothing.
        let budget = 3 * SEG + 28_672;
        let good = good_region_size(budget);
        assert_eq!(good, 3 * SEG, "whole segments");
        assert_eq!(usable_bytes(0, good), good, "every byte is a segment");
        assert_eq!(
            usable_bytes(0, budget),
            usable_bytes(0, good),
            "the good size serves as much as the budget did"
        );
        assert_eq!(budget - good, 28_672, "what the budget was stranding");

        // Below the floor there is no zero-waste region at all.
        assert_eq!(good_region_size(0), 0);
        assert_eq!(good_region_size(MIN_REGION - 1), 0);
        assert_eq!(good_region_size(MIN_REGION), MIN_REGION);

        // A stride coprime to the segment size, so that every residue gets
        // visited; a coarser one under Miri, 5 000 sizes a sweep.
        let stride = if cfg!(miri) { 262_143 } else { 4093 };

        // Every budget: the answer fits, strands nothing, and is the LARGEST
        // such size — one more segment would not fit.
        let mut b = MIN_REGION;
        while b < 40 * SEG {
            let g = good_region_size(b);
            assert!(g <= b && g >= MIN_REGION);
            assert_eq!(g % SEG, 0, "k * SEGMENT_SIZE");
            assert_eq!(usable_bytes(0, g), g);
            assert!(g + SEG > b, "not the largest: {g} for budget {b}");
            b += stride;
        }

        // The other direction: the smallest region that serves what is asked.
        // "I need two segments and a bit": three.
        let need: usize = 2 * SEG + 192 * 1024;
        let k = need.div_ceil(SEG);
        assert_eq!(region_for(need), k * SEG);
        assert_eq!(usable_bytes(0, region_for(need)), k * SEG);
        assert_eq!(region_for(1), SEG, "one byte still costs a segment");
        assert_eq!(
            region_for(0),
            MIN_REGION,
            "and so does zero — a region must serve something"
        );
        assert_eq!(region_for(SEG + 1), 2 * SEG, "a byte over rounds up");
        let mut u = 1;
        while u < 40 * SEG {
            let r = region_for(u);
            assert!(
                usable_bytes(0, r) >= u,
                "region_for({u}) = {r} serves too little"
            );
            assert!(
                usable_bytes(0, r - SEG) < u || r - SEG < MIN_REGION,
                "region_for({u}) = {r} is not the smallest"
            );
            assert_eq!(
                good_region_size(r),
                r,
                "a region_for answer is already a good size"
            );
            u += stride;
        }
    }

    /// The sizing API a firmware plans with, and the cliff it exists to make
    /// visible.
    #[test]
    fn dedicated_segments_names_the_large_allocation_cliff() {
        use crate::types::{SEGMENT_SIZE as SEG, SEGMENT_SLICE_SIZE as SLICE};

        // Below the cliff nothing is dedicated: the request is a span that
        // packs with its neighbours.
        assert_eq!(dedicated_segments(0), 0);
        assert_eq!(dedicated_segments(1), 0);
        assert_eq!(dedicated_segments(LARGEST_SHARED_ALLOC), 0);
        assert_eq!(LARGEST_SHARED_ALLOC, SEG / 2);

        // One byte over, and the request owns segments outright; a full
        // segment's payload takes TWO, as the header cannot share it.
        assert!(dedicated_segments(LARGEST_SHARED_ALLOC + 1) >= 1);
        assert_eq!(dedicated_segments(SEG), 2);
        assert_eq!(dedicated_segments(2 * SEG), 3);

        // Monotone, and never less than the payload needs.
        let mut prev = 0;
        let mut size = 0;
        while size < 5 * SEG {
            let d = dedicated_segments(size);
            assert!(d >= prev, "cost cannot fall as the request grows");
            if d > 0 {
                assert!(d * SEG >= size + SLICE, "must hold header plus payload");
            }
            prev = d;
            size += SLICE / 2 + 1;
        }

        // The region a firmware must declare, including the segment the small
        // allocations take when the large ones are dedicated.
        let three = region_for_allocs(SEG, 3);
        assert_eq!(three % SEG, 0, "whole segments");
        assert_eq!(good_region_size(three), three, "already a good size");
        if dedicated_segments(SEG) == 0 {
            // A sharing geometry: three spans plus a slice for the smalls.
            assert!(three <= 2 * SEG, "sharing should not need a segment each");
        } else {
            assert_eq!(
                three,
                (3 * dedicated_segments(SEG) + 1) * SEG,
                "three dedicated runs, plus one segment for everything smaller"
            );
        }
        // A segment-sized block takes two segments, so three of them plus
        // the segment of the small allocations take seven.
        assert_eq!(dedicated_segments(SEG), 2);
        assert_eq!(region_for_allocs(SEG, 3), 7 * SEG);
    }

    /// For any base, a region sized by `good_region_size` either delivers the
    /// segments its name implies, or the caller is told it did not.
    #[test]
    fn a_misaligned_exact_region_is_refused_not_served_short() {
        use crate::types::SEGMENT_SIZE as SEG;
        // Three segments at 0x3fc8a1e4:
        // 0x1e4 is 4-aligned, not 16-aligned, so the base is 12 bytes off
        // the grid, and against an EXACT length 12 bytes is a segment.
        let base = 0x3fc8_a1e4usize;
        let n = good_region_size(3 * SEG + 28_672);
        assert_eq!(n, 3 * SEG);
        assert_eq!(usable_bytes(base, n), 2 * SEG, "two segments, not three");
        assert_eq!(usable_bytes(0, n), n, "what the name promised");
        assert_eq!(
            usable_bytes(base + 12, n),
            n,
            "the same region on the grid is the three it says"
        );
        assert_eq!(
            usable_bytes(base, n + 4096),
            n,
            "4 KiB of slack absorbs the 12 bytes"
        );

        // The predicate `init_region` refuses on, at any geometry: the
        // base costs a segment against the aligned promise. One segment from
        // a base one byte past a boundary yields nothing (GEOMETRY, checked
        // first); two segments yield one.
        let two = 2 * SEG;
        assert!(usable_bytes(SEG + 1, two) < usable_bytes(0, two));
        assert_eq!(usable_bytes(SEG + 1, two), SEG);

        // And `init_region` says so, before it touches any state -- so this
        // probe neither needs nor consumes the process-wide registration.
        // Not under Miri: the backing static is three segments.
        #[cfg(not(miri))]
        {
            // Two segments EXACTLY, so the base's run-up costs the last one
            // (one segment would be refused as GEOMETRY before MISALIGNED
            // could fire).
            const M: usize = 2 * crate::types::SEGMENT_SIZE;
            const SLACK: usize = crate::types::SEGMENT_SIZE + 0x1e4;
            static mut MIS: [u8; M + SLACK] = [0; M + SLACK];
            let bp = (&raw mut MIS).cast::<u8>().expose_provenance();
            // Put the base 0x1e4 past a boundary:
            // 12 bytes off the 16-byte grid.
            let want = (bp & !(SEG - 1)) + SEG + 0x1e4;
            let skip = want - bp;
            assert!(skip <= SLACK);
            // SAFETY: `skip + M <= M + SLACK` by the bound just asserted, and
            // this slice is refused before anything retains it.
            let region: &'static mut [u8] = unsafe {
                core::slice::from_raw_parts_mut((&raw mut MIS).cast::<u8>().add(skip), M)
            };
            assert_eq!(
                init_region(region),
                Err(FERR_MISALIGNED),
                "an exact size at a base that costs a segment must be refused, not served short"
            );
        }
    }

    /// The container that makes the refusal unreachable: aligned by
    /// construction, whole segments so it is not padded, handed over once.
    #[test]
    fn region_type_is_aligned_and_unpadded() {
        use crate::types::SEGMENT_SIZE as SEG;
        assert_eq!(
            core::mem::align_of::<Region<MIN_REGION>>(),
            REGION_ALIGN,
            "16 bytes: segments stride from the base, so the type owes the linker no gap"
        );
        assert_eq!(
            core::mem::size_of::<Region<MIN_REGION>>(),
            MIN_REGION,
            "a whole-segment region carries no padding"
        );
        assert_eq!(Region::<MIN_REGION>::USABLE, SEG);
        // Not under Miri: the static is a segment.
        #[cfg(not(miri))]
        {
            // A plain `static`, exactly as a firmware declares it.
            static R: Region<MIN_REGION> = Region::new();
            let r: &'static Region<MIN_REGION> = &R;
            assert_eq!(r.usable(), Region::<MIN_REGION>::USABLE);
            assert_eq!(r.len(), MIN_REGION);
            assert!(!r.is_empty());
            // NOT given here: the process-wide registration belongs to the
            // region test above, and a second registration is refused.
            // `give` itself is exercised in `tests/region.rs`, its own process.
        }
    }

    /// A step at 512 on a 32-bit device does not reproduce on a 64-bit host:
    /// the `direct[]` route's top is a function of POINTER WIDTH, so it lands
    /// on a different size on the two machines and a host sweep cannot see
    /// the device's boundary.
    #[test]
    fn the_direct_route_boundary_moves_with_pointer_width() {
        use crate::types::{SMALL_OBJ_SIZE_MAX, SMALL_SIZE_MAX, SMALL_WSIZE_MAX};
        assert_eq!(
            SMALL_SIZE_MAX,
            SMALL_WSIZE_MAX * core::mem::size_of::<usize>()
        );
        assert!(shape_of(SMALL_SIZE_MAX).direct_route);
        assert!(!shape_of(SMALL_SIZE_MAX + 1).direct_route);
        // The route top is 1024 on 64-bit and 512 on 32-bit.
        assert_eq!(SMALL_SIZE_MAX, 128 * core::mem::size_of::<usize>());
        // The small-page top is 8 KiB on 64-bit and 4 KiB on 32-bit: the two
        // boundaries never coincide.
        assert_eq!(SMALL_OBJ_SIZE_MAX, crate::types::SEGMENT_SLICE_SIZE / 8);
        assert_ne!(SMALL_SIZE_MAX, SMALL_OBJ_SIZE_MAX);
        // The page kinds a firmware observes through `shape_of`.
        assert!(shape_of(16).page_bytes <= shape_of(SMALL_OBJ_SIZE_MAX).page_bytes);
        assert!(
            shape_of(SMALL_OBJ_SIZE_MAX + 1).page_bytes > shape_of(SMALL_OBJ_SIZE_MAX).page_bytes
        );
        assert_eq!(shape_of(16).dedicated_segments, 0);
        assert!(shape_of(LARGEST_SHARED_ALLOC + 1).dedicated_segments >= 1);
    }

    #[test]
    fn usable_bytes_answers_the_question_a_firmware_asks() {
        let seg = SEGMENT_SIZE;

        // Aligned base: MIN_REGION is exactly enough for one segment, and one
        // byte less is not.
        assert_eq!(
            usable_bytes(0, MIN_REGION),
            seg,
            "MIN_REGION buys a segment"
        );
        assert_eq!(
            usable_bytes(0, MIN_REGION - 1),
            0,
            "one byte short buys none"
        );

        // No page is reserved: a region of exactly one segment serves one
        // segment, because the first heap's descriptor is a static, not a
        // page of the region.
        assert_eq!(usable_bytes(0, seg), seg, "a bare segment is a segment");

        // A base ANYWHERE on the 16-byte grid loses nothing: segments stride
        // from it, so a page-aligned base off every segment boundary serves
        // exactly what an aligned one does.
        assert_eq!(
            usable_bytes(FIXED_PAGE, MIN_REGION),
            seg,
            "a base off the segment grid serves the segment, because strides start at the base"
        );
        assert_eq!(usable_bytes(REGION_ALIGN, MIN_REGION), seg);
        assert_eq!(usable_bytes(3 * seg + 5 * REGION_ALIGN, MIN_REGION), seg);
        // A base OFF the 16-byte grid loses the run-up to it -- at most 15
        // bytes, and against an exact length that is still a whole segment.
        // This is why `init_region` checks the real base rather than comparing
        // `len` against `MIN_REGION`: this region is >= MIN_REGION and still
        // yields nothing.
        assert_eq!(
            usable_bytes(REGION_ALIGN + 1, MIN_REGION),
            0,
            "a base off the grid eats the segment"
        );
        assert_eq!(
            usable_bytes(REGION_ALIGN + 1, MIN_REGION + REGION_ALIGN),
            seg,
            "sixteen bytes of slack absorb it"
        );

        // The stranded tail.
        // Sized in segments so it says the same thing at either geometry.
        let three_and_a_bit = 3 * seg + seg / 2;
        assert_eq!(
            usable_bytes(0, three_and_a_bit),
            3 * seg,
            "a ragged region yields whole segments and strands the remainder"
        );
        let stranded = three_and_a_bit - usable_bytes(0, three_and_a_bit);
        assert_eq!(
            stranded,
            seg / 2,
            "and the strand is exactly the ragged part"
        );
    }

    /// The reentrancy detector, watched firing: a failure mode nobody has
    /// watched fire is a claim, not a defence. Only compiled where the
    /// detector is: run it with
    /// `RUSTFLAGS="--cfg rs_alloc_single_threaded" cargo test -p rs_alloc --lib prim::fixed`,
    /// which CI does.
    ///
    /// Deliberately NOT in `tools/gate-selftest.sh`: poisoning this gate
    /// removes the detector, and the test then HANGS instead of failing --
    /// which is the whole point of the defect, and useless in a CI job. The
    /// evidence that it fires is this test passing where the detector exists
    /// and the code not compiling it where it does not.
    #[cfg(rs_alloc_single_threaded)]
    #[test]
    #[should_panic(expected = "re-entered")]
    fn a_reentrant_acquire_is_diagnosed_not_hung() {
        static LOCK2: AtomicBool = AtomicBool::new(false);
        let _outer = Guard::acquire(&LOCK2);
        // Exactly what an allocating ISR does: acquire while the outer context
        // still holds it. Without the detector this line never returns.
        let _inner = Guard::acquire(&LOCK2);
    }

    /// The no-MMU decisions, pinned so a future edit has to mean it.
    #[test]
    fn no_mmu_semantics_are_explicit() {
        let cfg = prim_mem_init();
        assert_eq!(cfg.page_size, FIXED_PAGE);
        assert_eq!(cfg.os_large_page_size, 0, "no large pages without an MMU");
        assert!(!cfg.os_has_overcommit, "nothing to overcommit");
        assert!(cfg.has_partial_free, "any extent can be returned");
        assert_ne!(
            prim_thread_id(),
            0,
            "zero is the abandoned-segment sentinel"
        );
        assert_eq!(prim_numa_node_count(), 1);
        // A monotonic counter, not a clock.
        assert!(prim_clock_now() < prim_clock_now());
        // SAFETY: `protect` on this backend inspects nothing and always fails;
        // it never touches the range, so a dangling one is in contract.
        let range = unsafe {
            super::super::Range::from_raw_parts(core::ptr::NonNull::dangling().as_ptr(), FIXED_PAGE)
        }
        .expect("a page");
        let p = prim_protect(&range, true);
        assert!(
            p.is_err(),
            "a guard page that cannot trap must not report success"
        );
    }
}
