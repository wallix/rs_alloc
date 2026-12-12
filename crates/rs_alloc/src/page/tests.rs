use super::*;

/// The bin sizes are upstream's `MI_BIN_*` table: exact up to 8 words,
/// then four classes per power of two.
#[test]
fn bin_sizes_are_upstreams_table() {
    let words: [usize; 17] = [1, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32];
    for (b, w) in words.iter().enumerate() {
        assert_eq!(bin_size(b), w * SIZE_SIZE, "bin {b}");
    }
    assert_eq!(bin_size(72), 524_288 * SIZE_SIZE);
    assert_eq!(bin_size(BIN_HUGE), (LARGE_MAX_OBJ_WSIZE + 1) * SIZE_SIZE);
    assert_eq!(bin_size(BIN_FULL), (LARGE_MAX_OBJ_WSIZE + 2) * SIZE_SIZE);
}

/// Every size up to the largest non-huge object fits its bin, the bin
/// below is too small, and bins grow with the size.
#[test]
fn bins_cover_every_size() {
    let step = if cfg!(miri) { 61 } else { 1 };
    let mut last = 0;
    for size in (1..=LARGE_MAX_OBJ_SIZE).step_by(step) {
        let b = bin(size);
        assert!(b < BIN_HUGE, "{size}");
        assert!(b >= last, "{size}");
        last = b;
        assert!(bin_size(b) >= size, "{size}");
        if b > 1 && size > 2 * SIZE_SIZE {
            assert!(
                bin_size(b - 1) < size || bin(bin_size(b - 1)) == b,
                "{size}"
            );
        }
        if size > 8 {
            assert_eq!(bin_size(b) % MAX_ALIGN_SIZE, 0, "{size}");
        }
    }
    assert_eq!(bin(0), 1);
    assert_eq!(bin(LARGE_MAX_OBJ_SIZE + 1), BIN_HUGE);
    assert_eq!(
        block_size_of(LARGE_MAX_OBJ_SIZE - PADDING_SIZE),
        LARGE_MAX_OBJ_SIZE
    );
    assert!(block_size_of(LARGE_MAX_OBJ_SIZE + 1) > LARGE_MAX_OBJ_SIZE);
}

/// `mi_natural_alignment_of_size` on each kind of size.
#[test]
fn natural_alignments() {
    assert_eq!(natural_alignment_of_size(48), 16);
    assert_eq!(natural_alignment_of_size(64), 64);
    assert_eq!(natural_alignment_of_size(SMALL_SIZE_MAX), SMALL_SIZE_MAX);
    assert_eq!(natural_alignment_of_size(4096), 4096);
    assert_eq!(
        natural_alignment_of_size(5 * 4096),
        PAGE_LARGE_CACHE_OFFSET_UNIT
    );
    assert_eq!(
        natural_alignment_of_size(SMALL_SIZE_MAX + 2 * SIZE_SIZE),
        MAX_ALIGN_SIZE.min(2 * SIZE_SIZE)
    );
}

/// The page is two cache lines where its metadata is aligned, and the
/// empty page has nothing to allocate.
#[test]
fn page_layout_and_empty_page() {
    assert_eq!(core::mem::align_of::<Page>(), 64);
    if PAGE_META_IS_ALIGNED {
        assert_eq!(core::mem::size_of::<Page>(), PAGE_META_SIZE);
    }
    let e = page_empty();
    assert!(!e.immediate_available());
    assert!(e.pop_free().is_none());
    assert_eq!(e.block_size(), 0);
    assert!(e.all_free());
}

/// A page over a local buffer: extend, pop every block, free them back,
/// collect, and pop them again.
#[test]
fn free_lists_round_trip() {
    // Aligned as the extension boundary (8 KiB), so one extension covers it.
    #[repr(C, align(8192))]
    struct Area([u8; 4096]);
    let mut area = Box::new(Area([0; 4096]));
    let start = area.0.as_mut_ptr();
    let page = Page::new(&PageInit {
        page_start: start,
        block_size: 64,
        reserved: 64,
        memid: MemId::none(),
        is_huge: false,
        slice_pcommitted: 0,
        theap: ptr::null(),
        heap: ptr::null(),
        thread_id: 8,
    });
    page.set_keys(0x1234_5678, 0x9abc_def0);
    page.extend_free(|| 42);
    assert_eq!(page.capacity(), 64);
    let mut blocks = Vec::new();
    while let Some(b) = page.pop_free() {
        blocks.push(b);
    }
    assert_eq!(blocks.len(), 64);
    assert!(page.is_full());
    assert!(page.contains(blocks[3].as_ptr().cast()));
    assert_eq!(
        page.ptr_unalign(start.wrapping_add(64 * 5 + 9)),
        start.wrapping_add(64 * 5)
    );
    for (i, b) in blocks.iter().enumerate() {
        // SAFETY: blocks of this page, in use, given back once.
        let unused = unsafe { page.push_local_free(*b) };
        assert_eq!(unused, i == blocks.len() - 1);
    }
    assert!(!page.immediate_available());
    assert!(page.free_quick_collect());
    let mut again = 0;
    while page.pop_free().is_some() {
        again += 1;
    }
    // Under `secure` the latest 1 to 16 stay behind on `local_free`.
    let held = 64 - again;
    assert!(if SECURE {
        (1..=16).contains(&held)
    } else {
        held == 0
    });
    // SAFETY: as above.
    unsafe {
        page.push_local_free(blocks[0]);
        page.push_local_free(blocks[1]);
    }
    page.free_collect(true);
    let mut last = 0;
    while page.pop_free().is_some() {
        last += 1;
    }
    assert_eq!(last, held + 2);
    drop(area);
}

/// Encoded links decode to what was encoded, and a flipped bit is caught.
#[test]
fn encoded_links_round_trip() {
    let mut buf = [0usize; 64];
    let base = buf.as_mut_ptr().cast::<u8>();
    let codec = Codec {
        keys: [
            0x0123_4567_89ab_cdef_u64 as usize,
            0x0fed_cba9_8765_4321_u64 as usize,
        ],
        page: base.addr().wrapping_sub(128),
        page_start: base,
    };
    let block = NonNull::new(base.wrapping_add(8 * SIZE_SIZE).cast::<Block>()).expect("block");
    for next in [
        ptr::null_mut(),
        base.wrapping_add(16 * SIZE_SIZE).cast::<Block>(),
        base.cast(),
    ] {
        let x = codec.encode(block.as_ptr().addr(), next);
        assert_eq!(codec.decode(block, x), Ok(next));
        if SIZE_SIZE == 8 {
            assert!(codec.decode(block, x ^ (1 << 40)).is_err());
        }
    }
}

/// A fresh page hands out each of its blocks once; under `secure` not in
/// address order (`mi_page_free_list_extend_secure`).
#[test]
fn fresh_blocks_are_handed_out_once() {
    #[repr(C, align(8192))]
    struct Area([u8; 8192]);
    let mut area = Box::new(Area([0; 8192]));
    let start = area.0.as_mut_ptr();
    let page = Page::new(&PageInit {
        page_start: start,
        block_size: 64,
        reserved: 128,
        memid: MemId::none(),
        is_huge: false,
        slice_pcommitted: 0,
        theap: ptr::null(),
        heap: ptr::null(),
        thread_id: 8,
    });
    page.set_keys(0x1234_5678, 0x9abc_def0);
    page.extend_free(|| 0x5eed_1234);
    let mut seen = Vec::new();
    while let Some(b) = page.pop_free() {
        seen.push(b.as_ptr().addr() - start.addr());
    }
    assert_eq!(seen.len(), 128);
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, (0..128).map(|i| i * 64).collect::<Vec<_>>());
    assert_eq!(seen == sorted, !SECURE_SHUFFLE_FREELIST);
    drop(area);
}
