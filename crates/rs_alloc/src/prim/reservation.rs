//! Reservations and their sub-ranges: the one place that turns an address
//! range into a right to call the OS on it.
//!
//! A [`Reservation`] is a mapping the allocator owns: its base, its extent and
//! where it came from ([`Origin`]). It is not `Copy`: [`Reservation::release`]
//! consumes it, so a mapping is given back at most once through it. A
//! [`Span`] is a page-rounded sub-range that may be committed; a [`Range`] is
//! one whose contents its holder may also destroy (decommit, reset, protect).
//! The backends take these types, whose fields only this module can set, so
//! their memory calls are safe functions: the range is inside a live mapping
//! by construction, and checked against the reservation's extent when it is
//! cut from one.
//!
//! What stays with the caller, at the `unsafe` constructors: that raw parts
//! name a live reservation ([`Reservation::from_raw_parts`],
//! [`Range::from_raw_parts`]), and that a sub-range cut from a SHARED
//! reservation is the caller's alone ([`Reservation::range_shared`]). The
//! memory itself is reached only through raw pointers, whose dereferences
//! carry the obligation that the range is committed, unprotected and not
//! being purged.

use core::marker::PhantomData;
use core::ptr::NonNull;

use super::{PrimError, sys};

/// Where a reservation's memory comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Mapped by the OS for the allocator: [`Reservation::release`] unmaps it.
    Os,
    /// Handed over by the program (`mi_manage_os_memory`): the allocator
    /// commits and purges in it, and never unmaps it.
    External,
}

/// An address range the allocator owns (`mi_memid_t` with its base and size).
#[must_use = "a reservation that is dropped stays mapped; release it or record its raw parts"]
#[derive(Debug)]
pub struct Reservation {
    base: NonNull<u8>,
    size: usize,
    origin: Origin,
    is_large: bool,
    is_zero: bool,
}

impl Reservation {
    /// Reserve (and optionally commit) `size` bytes aligned to
    /// `try_alignment` (`_mi_prim_alloc`). `size` must be page-multiple and
    /// non-zero; `try_alignment` a power of two, else `Err(EINVAL)`.
    /// `allow_large` permits, never requires, large-page backing.
    pub fn reserve(
        size: usize,
        try_alignment: usize,
        commit: bool,
        allow_large: bool,
    ) -> Result<Reservation, PrimError> {
        // A non-power-of-two (or zero) alignment is Err, not `align_up`'s
        // `debug_assert!`.
        if !try_alignment.is_power_of_two() || size == 0 {
            return Err(22);
        }
        let a = sys::prim_alloc(size, try_alignment, commit, allow_large)?;
        let base = NonNull::new(a.ptr).ok_or(12u32)?;
        Ok(Reservation {
            base,
            size,
            origin: Origin::Os,
            is_large: a.is_large,
            is_zero: a.is_zero,
        })
    }

    /// Rebuild an OS reservation from the raw parts that
    /// [`into_raw_parts`](Self::into_raw_parts) gave out (a memid, a segment
    /// header). `None` for a null base or a zero size.
    ///
    /// # Safety
    /// `base` and `size` are exactly those of one [`reserve`](Self::reserve)
    /// result that is not released, and no other `Reservation` for it is
    /// used from now on.
    pub unsafe fn from_raw_parts(base: *mut u8, size: usize) -> Option<Reservation> {
        Self::make(base, size, Origin::Os)
    }

    /// Take memory the program hands over (`mi_manage_os_memory`) as a
    /// reservation that is never unmapped. `None` for a null base or a zero
    /// size.
    ///
    /// # Safety
    /// `[base, base + size)` is mapped memory that the caller gives up to the
    /// allocator for the rest of the process: nothing else reads or writes it.
    pub unsafe fn external(base: *mut u8, size: usize) -> Option<Reservation> {
        Self::make(base, size, Origin::External)
    }

    fn make(base: *mut u8, size: usize, origin: Origin) -> Option<Reservation> {
        if size == 0 {
            return None;
        }
        Some(Reservation {
            base: NonNull::new(base)?,
            size,
            origin,
            is_large: false,
            is_zero: false,
        })
    }

    /// Give up the reservation for its raw parts, to be recorded where a
    /// value cannot live (a memid, a header inside the mapping itself). The
    /// mapping stays; [`from_raw_parts`](Self::from_raw_parts) takes it back.
    pub fn into_raw_parts(self) -> (*mut u8, usize) {
        (self.base.as_ptr(), self.size)
    }

    /// Base address; for an OS reservation also the release handle.
    #[inline]
    pub fn base(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    /// Extent in bytes.
    #[inline]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Where the memory comes from.
    #[cfg(any(test, feature = "__testing"))]
    pub fn origin(&self) -> Origin {
        self.origin
    }

    /// Backed by large OS pages (cannot be partially decommitted).
    pub fn is_large(&self) -> bool {
        self.is_large
    }

    /// Fresh from the OS, so known zero.
    pub fn is_zero(&self) -> bool {
        self.is_zero
    }

    /// Whether `[p, p + extent)` lies inside this reservation.
    fn holds(&self, p: *mut u8, extent: usize) -> bool {
        let base = self.base.as_ptr().addr();
        p.addr()
            .checked_sub(base)
            .and_then(|off| off.checked_add(extent))
            .is_some_and(|end| end <= self.size)
    }

    /// A sub-range at address `p` of `len` bytes (rounded up to whole OS
    /// pages), with this reservation's provenance. `None` when it does not
    /// fit inside the reservation.
    fn cut(&self, p: *mut u8, len: usize) -> Option<Span<'_>> {
        if p.is_null() || len == 0 {
            return None;
        }
        let extent = crate::os::page_align_up(len);
        if extent < len || !self.holds(p, extent) {
            return None;
        }
        let ptr = self
            .base
            .as_ptr()
            .wrapping_add(p.addr() - self.base.as_ptr().addr());
        Some(Span {
            ptr,
            len,
            extent,
            _r: PhantomData,
        })
    }

    /// A sub-range to commit, which any holder of the reservation may do:
    /// committing makes memory accessible and changes no committed byte.
    #[cfg(any(test, feature = "__testing"))]
    pub fn span(&self, p: *mut u8, len: usize) -> Option<Span<'_>> {
        self.cut(p, len)
    }

    /// A sub-range whose contents may be destroyed, of a reservation held
    /// exclusively.
    #[cfg_attr(
        all(target_arch = "wasm32", not(miri)),
        allow(
            dead_code,
            reason = "linear memory is never decommitted, reset or protected"
        )
    )]
    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "the `&mut` is the exclusive right to the contents"
    )]
    pub fn range(&mut self, p: *mut u8, len: usize) -> Option<Range<'_>> {
        self.cut(p, len).map(Range)
    }

    /// [`range`](Self::range) of a shared reservation (an arena).
    ///
    /// # Safety
    /// The caller holds the exclusive right to the sub-range (an arena's
    /// `blocks_inuse` claim, a segment's free span) while the `Range` lives:
    /// no one reads its contents before writing them again.
    pub unsafe fn range_shared(&self, p: *mut u8, len: usize) -> Option<Range<'_>> {
        self.cut(p, len).map(Range)
    }

    /// Give the mapping back (`_mi_prim_free`). An [`Origin::External`]
    /// reservation is not the allocator's to unmap: `Ok` and nothing done.
    pub fn release(self) -> Result<(), PrimError> {
        match self.origin {
            Origin::Os => sys::prim_free(self),
            Origin::External => Ok(()),
        }
    }
}

/// A page-rounded sub-range of a live reservation, which may be committed.
#[derive(Debug)]
#[cfg_attr(
    all(target_arch = "wasm32", not(miri)),
    allow(
        dead_code,
        reason = "linear memory is never decommitted, reset or protected"
    )
)]
pub struct Span<'r> {
    ptr: *mut u8,
    /// The bytes asked for; the statistics count these.
    len: usize,
    /// `len` rounded up to whole OS pages; the OS call covers these.
    extent: usize,
    _r: PhantomData<&'r Reservation>,
}

#[cfg_attr(
    all(target_arch = "wasm32", not(miri)),
    allow(
        dead_code,
        reason = "linear memory is never decommitted, reset or protected"
    )
)]
impl Span<'_> {
    /// Start of the range.
    #[inline]
    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// The length asked for.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Never empty: a zero length is refused when the range is cut.
    #[cfg(any(test, feature = "__testing"))]
    #[allow(clippy::unused_self, reason = "constant by construction")]
    #[inline]
    pub fn is_empty(&self) -> bool {
        false
    }

    /// The length the OS call covers: [`len`](Self::len) in whole OS pages.
    #[inline]
    pub fn extent(&self) -> usize {
        self.extent
    }

    /// Commit the range (`_mi_prim_commit`). `Ok(true)` when it is known
    /// zero.
    pub fn commit(&self) -> Result<bool, PrimError> {
        sys::prim_commit(self)
    }
}

/// A sub-range whose holder may destroy its contents: decommit, reset and
/// protect, and commit as any [`Span`].
#[derive(Debug)]
pub struct Range<'r>(Span<'r>);

impl<'r> Range<'r> {
    /// Rebuild a range from raw parts: a segment's slices, a huge block's
    /// pages, inside a reservation recorded elsewhere. `len` is rounded up
    /// to whole OS pages. `None` for a null `p` or a zero `len`.
    ///
    /// # Safety
    /// `[p, p + len rounded up to the OS page)` lies inside one live
    /// reservation for `'r`, and the caller holds the exclusive right to it,
    /// as for [`Reservation::range_shared`].
    pub unsafe fn from_raw_parts(p: *mut u8, len: usize) -> Option<Range<'r>> {
        if p.is_null() || len == 0 {
            return None;
        }
        let extent = crate::os::page_align_up(len);
        if extent < len {
            return None;
        }
        Some(Range(Span {
            ptr: p,
            len,
            extent,
            _r: PhantomData,
        }))
    }

    /// The range as a [`Span`].
    #[inline]
    pub fn span(&self) -> &Span<'r> {
        &self.0
    }

    /// Decommit (`_mi_prim_decommit`). `Ok(true)` when the range must be
    /// committed again before it is touched (Windows; unix under `secure`).
    pub fn decommit(&self) -> Result<bool, PrimError> {
        sys::prim_decommit(self)
    }

    /// Mark the contents dead, keeping the range committed (`MEM_RESET`,
    /// `MADV_FREE`).
    pub fn reset(&self) -> Result<(), PrimError> {
        sys::prim_reset(self)
    }

    /// Toggle no-access protection (guard pages).
    pub fn protect(&self, on: bool) -> Result<(), PrimError> {
        sys::prim_protect(self, on)
    }
}
