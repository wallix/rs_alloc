//! Memory ids of the v3 core (upstream `src/util/memid.c`,
//! `include/mimalloc/util/memid.h` and `mi_memid_t` of `types.h`): where a
//! memory area comes from (the OS, an arena, a static area, the program)
//! and its state when it was handed out.

#![forbid(unsafe_code)]

use super::arena::size_of_slices;

/// Where a memory area comes from (`mi_memkind_t` with the matching member
/// of `mi_memid_t::mem`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemKind {
    /// Not allocated (`MI_MEM_NONE`).
    None,
    /// Provided by the program (`mi_manage_os_memory`), never freed here
    /// (`MI_MEM_EXTERNAL`).
    External {
        /// Start of the memory as given.
        base: *mut u8,
        /// Its size as given.
        size: usize,
    },
    /// A static area, never freed (`MI_MEM_STATIC`).
    Static {
        /// Start of the area.
        base: *mut u8,
        /// Its size.
        size: usize,
    },
    /// Mapped from the OS (`MI_MEM_OS`).
    Os {
        /// Base of the mapping, before any alignment offset.
        base: *mut u8,
        /// Size of the whole mapping.
        size: usize,
        /// The part of it the statistics count as committed, in
        /// [`COMMIT_UNIT`]s (a word less in a page's metadata, which holds
        /// the kind: `page.rs`).
        committed: u32,
    },
    /// Slices of an arena (`MI_MEM_ARENA`).
    Arena {
        /// Index of the arena in its subprocess's table.
        arena_idx: u32,
        /// First slice.
        slice_index: u32,
        /// Number of slices.
        slice_count: u32,
    },
}

impl MemKind {
    /// `mi_memkind_is_os`.
    #[inline]
    pub const fn is_os(&self) -> bool {
        matches!(self, Self::Os { .. })
    }

    /// `mi_memkind_needs_no_free`: nothing to give back.
    #[inline]
    pub const fn needs_no_free(&self) -> bool {
        matches!(
            self,
            Self::None | Self::External { .. } | Self::Static { .. }
        )
    }
}

/// The unit of [`MemKind::Os`]'s committed count: the smallest OS page.
pub const COMMIT_UNIT: usize = 4096;

/// `bytes` in [`COMMIT_UNIT`]s, rounded up and saturated.
const fn commit_units(bytes: usize) -> u32 {
    let units = bytes.div_ceil(COMMIT_UNIT);
    if units > u32::MAX as usize {
        u32::MAX
    } else {
        units as u32
    }
}

/// A memory id (`mi_memid_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "the flags of mi_memid_t")]
pub struct MemId {
    /// Where the memory comes from.
    pub kind: MemKind,
    /// Cannot be decommitted, reset or protected (large OS pages).
    pub is_pinned: bool,
    /// Committed when handed out.
    pub initially_committed: bool,
    /// Zero when handed out.
    pub initially_zero: bool,
    /// `guard_end`: a page with a guard page right after its blocks
    /// (`arena_page.rs`). There is no `guard_front`: only upstream's meta
    /// theaps, which are not ported, put one in front.
    pub guard_end: bool,
}

impl MemId {
    /// `_mi_memid_create`: all flags clear.
    #[inline]
    pub const fn create(kind: MemKind) -> Self {
        Self {
            kind,
            is_pinned: false,
            initially_committed: false,
            initially_zero: false,
            guard_end: false,
        }
    }

    /// `_mi_memid_none`.
    #[inline]
    pub const fn none() -> Self {
        Self::create(MemKind::None)
    }

    /// `_mi_memid_create_os`: a mapping of `size` bytes at `base`, of which
    /// `commit_size` are committed.
    pub const fn create_os(
        base: *mut u8,
        size: usize,
        commit_size: usize,
        is_zero: bool,
        is_large: bool,
    ) -> Self {
        let mut memid = Self::create(MemKind::Os {
            base,
            size,
            committed: commit_units(commit_size),
        });
        memid.initially_committed = commit_size > 0;
        memid.initially_zero = is_zero;
        memid.is_pinned = is_large;
        memid
    }

    /// `_mi_memid_create_static`.
    pub const fn create_static(base: *mut u8, size: usize) -> Self {
        let mut memid = Self::create(MemKind::Static { base, size });
        memid.initially_committed = true;
        memid.is_pinned = true;
        memid
    }

    /// `mi_memid_is_os`.
    #[inline]
    pub const fn is_os(&self) -> bool {
        self.kind.is_os()
    }

    /// `mi_memid_needs_no_free`.
    #[inline]
    pub const fn needs_no_free(&self) -> bool {
        self.kind.needs_no_free()
    }

    /// `mi_memid_os_size`: 0 for memory that is not the OS's.
    #[inline]
    pub const fn os_size(&self) -> usize {
        match self.kind {
            MemKind::Os { size, .. } => size,
            _ => 0,
        }
    }

    /// `mi_memid_os_committed`: 0 for memory that is not the OS's.
    #[inline]
    pub const fn os_committed(&self) -> usize {
        match self.kind {
            MemKind::Os {
                size, committed, ..
            } => {
                let c = committed as usize * COMMIT_UNIT;
                if c < size { c } else { size }
            }
            _ => 0,
        }
    }

    /// `mi_memid_os_set_committed`: capped at the mapping's size; nothing
    /// for memory that is not the OS's.
    #[inline]
    pub const fn os_set_committed(&mut self, commit_size: usize) {
        if let MemKind::Os {
            size,
            ref mut committed,
            ..
        } = self.kind
        {
            *committed = commit_units(if commit_size < size {
                commit_size
            } else {
                size
            });
        }
    }

    /// `_mi_memid_size`: the bytes the memory spans; 0 for memory that
    /// needs no free.
    pub const fn size(&self) -> usize {
        match self.kind {
            MemKind::Os { size, .. } => size,
            MemKind::Arena { slice_count, .. } => size_of_slices(slice_count as usize),
            MemKind::None | MemKind::External { .. } | MemKind::Static { .. } => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::ARENA_SLICE_SIZE;

    #[test]
    fn os_memids_record_the_commit() {
        let base = core::ptr::without_provenance_mut::<u8>(0x10_0000);
        let m = MemId::create_os(base, 8192, 4096, true, false);
        assert!(m.is_os() && !m.needs_no_free());
        assert!(m.initially_committed && m.initially_zero && !m.is_pinned);
        assert_eq!(
            (m.size(), m.os_size(), m.os_committed()),
            (8192, 8192, 4096)
        );
        let mut m2 = m;
        m2.os_set_committed(1 << 20);
        assert_eq!(m2.os_committed(), 8192, "capped at the mapping");
        let r = MemId::create_os(base, 8192, 0, false, true);
        assert!(!r.initially_committed && r.is_pinned);
    }

    #[test]
    fn kinds_that_need_no_free() {
        let p = core::ptr::without_provenance_mut::<u8>(0x1000);
        assert!(MemId::none().needs_no_free());
        assert!(MemId::create(MemKind::External { base: p, size: 1 }).needs_no_free());
        let s = MemId::create_static(p, 64);
        assert!(s.needs_no_free() && s.is_pinned && s.initially_committed);
        assert_eq!(s.size(), 0);
        let a = MemId::create(MemKind::Arena {
            arena_idx: 0,
            slice_index: 3,
            slice_count: 2,
        });
        assert!(!a.needs_no_free() && !a.is_os());
        assert_eq!(a.size(), 2 * ARENA_SLICE_SIZE);
        assert_eq!((a.os_size(), a.os_committed()), (0, 0));
    }
}
