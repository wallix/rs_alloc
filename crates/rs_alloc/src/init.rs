//! Thread and heap lifecycle (upstream `init.c`, with the heap list, delete
//! and destroy of `heap.c`).
//!
//! A thread's first allocation makes its backing heap and its thread-local
//! data ([`ThreadData`], `mi_thread_data_t`): one OS allocation from the prim
//! layer, never from the allocator itself. The thread's default heap is a
//! const-initialised `thread_local!` pointer with no destructor, and the
//! same pointer is the value of one TLS key (`_mi_heap_default_key`) whose
//! destructor is `_mi_thread_done`.
//!
//! A thread owns its segments (`tld->segments`): every heap of the thread
//! carves its pages from the thread's spans, so pages of different heaps
//! share a segment. When a thread ends, its other heaps are deleted into the
//! backing heap, and the backing heap is collected in `MI_ABANDON` order:
//! every page goes to `NeverDelayedFree`, the delayed list is freed, the
//! pages that still hold live blocks are abandoned, and with them the
//! segments, to the thread's subprocess. The main thread's heap
//! (`_mi_heap_main`) is never abandoned or freed.
//!
//! Every heap is a box of its own; upstream allocates a heap that is not a
//! backing heap in the backing heap.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

use crate::heap::Heap;
use crate::page::DelayedList;
use crate::raw::thread::{OwnedHeap, Owner, ThreadHeap};
use crate::segment;
use crate::stats::MiStats;
use crate::{os, prim};

/// Thread-local data (`mi_tld_t`), stored beside the thread's backing heap.
///
/// It is the one place that says what the thread owns: its heaps, and its
/// segments, whose `thread_id` is the thread's. Each heap reaches it through
/// `Heap::thread`.
pub struct Tld {
    /// The backing heap of the thread (`heap_backing`); it cannot be
    /// deleted.
    pub heap_backing: *mut HeapBox,
    /// Every heap of the thread, linked by [`HeapBox::next`] (`heaps`).
    pub heaps: *mut HeapBox,
    /// The segments of the thread (`segments`): the free spans every heap
    /// of the thread carves from, the segment counts, and the subprocess the
    /// thread abandons to and reclaims from.
    pub segments: segment::SegmentsTld,
    /// The statistics of the thread (`stats`): merged into the main
    /// statistics at a collect and when the thread ends.
    pub stats: MiStats,
}

/// A heap plus the cross-thread fields remote threads may touch. Remote
/// threads only ever dereference `delayed` (via page `xheap` addresses) —
/// never the heap itself — which is what makes `&mut` on the inner heap sound.
///
/// ```compile_fail,E0616
/// fn steal(hb: &rs_alloc::capi::init::HeapBox) -> usize {
///     hb.thread_id
/// }
/// ```
#[repr(C)]
pub struct HeapBox {
    /// Cross-thread delayed-free list (remote-reachable). MUST stay the first
    /// field: pages store `&delayed` in `xheap`, and owner routing recovers
    /// the box by container-of (delayed at offset 0 ⇒ the addresses coincide).
    pub(crate) delayed: DelayedList,
    /// The next heap of the thread (`heap->next`, the list of
    /// [`Tld::heaps`]). Read and written by the owning thread only.
    pub(crate) next: *mut HeapBox,
    /// Owning thread id (`heap->thread_id`): a heap allocates only on the
    /// thread that created it.
    pub(crate) thread_id: usize,
    /// The thread-local data of the owning thread (`heap->tld`). Null in
    /// the empty heap.
    pub(crate) tld: *mut Tld,
    /// Heap tag (`mi_heap_new_ex`; reported by the block visitor).
    pub(crate) tag: i32,
    /// Whether `mi_heap_destroy` may drop live blocks (else it delegates to
    /// delete semantics).
    pub(crate) allow_destroy: bool,
    /// An `rs_alloc_api::Heap` owns this box until `Drop`. On musl, a
    /// thread-local handle can outlive the allocator's exit hook, which
    /// deletes every heap of the thread but the backing heap. Such a box is
    /// not freed there: it is reset in place as the backing heap of a thread
    /// data of its own, never a default heap, so the handle can still
    /// allocate or drop. Upstream frees the heap, and a `mi_heap_t*` kept
    /// past the thread's end dangles.
    ///
    /// If the caller allocates from the reset box and then forgets the
    /// handle (`mem::forget`), its new pages leak: nothing abandons them.
    pub(crate) handle_owned: bool,
    /// The owner-only heap state.
    pub(crate) heap: UnsafeCell<Heap>,
}

const _: () = assert!(core::mem::offset_of!(HeapBox, delayed) == 0);

/// The owner-only heap inside the box at `hb`: address arithmetic only, so
/// any pointer may be passed. Only the box's owning thread may dereference
/// the result, and only while the box is live.
#[inline]
pub fn box_heap(hb: *mut HeapBox) -> *mut Heap {
    // `UnsafeCell<Heap>` has the layout of `Heap`.
    hb.wrapping_byte_add(core::mem::offset_of!(HeapBox, heap))
        .cast::<Heap>()
}

#[cfg(feature = "__testing")]
impl HeapBox {
    /// The owner-only heap state. Only the owning thread may dereference it.
    pub fn heap_ptr(&self) -> *mut Heap {
        self.heap.get()
    }

    /// The cross-thread delayed-free list.
    pub fn delayed_list(&self) -> &DelayedList {
        &self.delayed
    }
}

/// The storage of every heap (`mi_thread_data_t`): the heap, and the
/// thread-local data that is in use while the heap is a backing heap.
#[repr(C)]
pub struct ThreadData {
    /// The heap; first, so that a box's address is its thread data's.
    pub heap: HeapBox,
    /// The thread-local data of the thread whose backing heap this is.
    pub tld: Tld,
}

const _: () = assert!(core::mem::offset_of!(ThreadData, heap) == 0);

/// Wrapper so the empty sentinel box can be a `static`.
#[repr(transparent)]
pub struct EmptyHeapBox(HeapBox);

// SAFETY: the sentinel is never written and never escapes to remote threads:
// no page ever stores its `delayed` address in `xheap` (pages are re-homed
// only by REAL heaps), its `thread_id` of 0 matches no live thread, and every
// reader goes through raw-pointer READS — `prim_get_default_heap` documents that no
// `&mut` may ever be formed to it. It exists purely so the malloc fast path
// has a valid heap to read before this thread has created one.
unsafe impl Sync for EmptyHeapBox {}

/// The "no heap yet" sentinel: every `direct` slot holds the empty PAGE
/// sentinel, so a fresh thread's first malloc falls through to the generic
/// path — which detects this box and performs the real thread init — without
/// the fast path ever testing for it. This is upstream's `_mi_heap_empty`
/// trick, and the exact design our own [`crate::page::EMPTY_PAGE`] already
/// uses one level down: replace a null-test on the hot path with a sentinel
/// whose data routes the miss to the slow path for free.
///
/// `export_name` (not mangled) because the x86-64 Linux TLS slot's `.tdata`
/// initializer below names it in assembly; `.hidden` there keeps it out of
/// the cdylib's export table.
///
/// **In flash on a one-region target.** The sentinel is read and never
/// written — `prim_get_default_heap` documents that contract, the fast path only
/// writes after a non-null pop and every `direct` slot here points at the
/// empty page whose free list is null, and no page ever carries its address
/// in `xheap`. Its type has interior mutability (a `DelayedList`, an
/// `AtomicPtr`, the `UnsafeCell<Heap>`), which is why rustc places it in
/// `.data` by default: 1,752 bytes paid once in flash for the image and once
/// more in RAM for the loader's copy, a large item on a small target such as
/// the ESP32-S3, and RAM the linker takes from the stack. Placing it
/// in `.rodata.*` keeps the flash copy and drops the RAM one. Any write
/// would fault loudly against the flash cache, which is the right way for
/// the contract to fail. Bare metal only — a hosted target may need to
/// relocate the pointers inside it at load, and has RAM to spare.
#[cfg_attr(
    all(
        rs_alloc_single_threaded,
        not(miri),
        not(windows),
        not(unix),
        not(target_arch = "wasm32")
    ),
    unsafe(link_section = ".rodata.rs_alloc_empty_heap_box")
)]
#[unsafe(export_name = "__rs_empty_heap_box")]
pub static EMPTY_HEAP_BOX: EmptyHeapBox = EmptyHeapBox(HeapBox {
    delayed: DelayedList::new(),
    next: ptr::null_mut(),
    thread_id: 0,
    tld: ptr::null_mut(),
    tag: 0,
    allow_destroy: false,
    handle_owned: false,
    heap: UnsafeCell::new(Heap::new()),
});

/// Pointer to the shared empty heap box.
#[inline]
pub const fn empty_heap_box_ptr() -> *mut HeapBox {
    (&raw const EMPTY_HEAP_BOX.0).cast_mut()
}

/// `mi_heap_is_initialized`: `hb` is a heap, not null or the empty one.
#[inline]
fn heap_is_initialized(hb: *mut HeapBox) -> bool {
    !hb.is_null() && hb != empty_heap_box_ptr()
}

/// Recover the owning HeapBox from a page's `xheap` value (the container-of
/// trick over the offset-0 delayed list): address arithmetic only, as
/// [`box_heap`]. The result is a box when `xheap` is a live HeapBox's
/// delayed list (non-null).
#[inline]
pub fn box_of_xheap(xheap: *const DelayedList) -> *mut HeapBox {
    debug_assert!(!xheap.is_null());
    // The list is at offset 0, and `Heap::delayed` was derived from the box
    // pointer: its provenance covers the box.
    xheap.cast_mut().cast::<HeapBox>()
}

/// The calling thread's default-heap pointer.
///
/// Const-initialised and `!Drop`: plain TLS access, no lazy-init branch, no
/// destructor and no allocation. It starts at the empty-heap sentinel (never
/// null) so the malloc fast path reads through it unconditionally; see
/// `EMPTY_HEAP_BOX` (upstream's `_mi_heap_empty` design).
mod heap_tls {
    use super::HeapBox;
    use core::cell::Cell;

    rs_thread_local! {
        static HEAP_PTR: Cell<*mut HeapBox> = const { Cell::new(super::empty_heap_box_ptr()) };
    }

    #[inline(always)]
    pub fn get() -> *mut HeapBox {
        HEAP_PTR.with(|c| c.get())
    }

    #[inline(always)]
    pub fn set(hb: *mut HeapBox) {
        HEAP_PTR.with(|c| c.set(hb));
    }

    /// Address of this thread's slot.
    #[inline(always)]
    pub fn addr() -> usize {
        HEAP_PTR.with(|c| core::ptr::from_ref(c).addr())
    }
}

/// The calling thread's id: the address of its default-heap TLS slot, as in
/// the generic `_mi_prim_thread_id` upstream.
///
/// The value is non-zero, stable for the life of the thread and unique among
/// live threads. It can be recycled after a thread dies. A dying thread
/// abandons its segments (`thread_id` stored as 0) before its TLS block can be
/// reused, so a recycled id never matches a stale segment.
#[inline(always)]
pub fn thread_id() -> usize {
    heap_tls::addr()
}

/// Get (or create) the calling thread's heap box. NULL when creation fails
/// (memory exhaustion) — callers translate that into their own failure value
/// (a null allocation, a no-op collect); the TLS slot keeps the sentinel so a
/// later call retries.
#[inline]
pub fn heap_get_default() -> *mut HeapBox {
    let hb = heap_tls::get();
    if hb == empty_heap_box_ptr() {
        thread_init()
    } else {
        hb
    }
}

/// This thread's heap box WITHOUT the created-yet test — may return the
/// shared empty sentinel. For the malloc fast path only.
///
/// # Safety (for callers)
/// The returned box may be [`EMPTY_HEAP_BOX`], which is shared between every
/// uninitialised thread: callers must perform RAW-POINTER READS ONLY and must
/// never form a `&mut` (or write) through it. Route any miss to
/// [`crate::raw::thread::TlsHeap::ensure`] before mutating anything.
#[inline]
pub fn prim_get_default_heap() -> *mut HeapBox {
    heap_tls::get()
}

/// Re-key the random context of every heap of the calling thread, the one
/// thread of a fork's child. A heap that outlived its thread's exit hook
/// (see [`HeapBox::handle_owned`]) is on no list and keeps its context.
#[cfg(all(unix, not(miri)))]
pub(crate) fn fork_child_reset_rngs() {
    let hb = heap_tls::get();
    if !heap_is_initialized(hb) {
        return;
    }
    // SAFETY: the default heap is a live heap of this thread; an atfork
    // handler is an allocator entry: no token of the thread is live unless
    // a hook the allocator runs forks.
    unsafe {
        ThreadHeap::from_raw(hb).enter(|mut o, h| {
            o.for_each_heap(h, |h| h.rng.init_in_fork_child());
        });
    }
}

/// `mi_heap_new_ex`: a new heap of the calling thread, on the thread's list
/// of heaps and not its default heap. NULL when the OS refuses the memory of
/// the heap, or of the thread's backing heap if it has none yet.
pub fn create_heap(tag: i32, allow_destroy: bool, arena_id: i32) -> *mut HeapBox {
    heap_new_ex(tag, allow_destroy, arena_id, false)
}

/// Like [`create_heap`], with a [`HeapBox::handle_owned`] box, which the
/// thread's exit hook resets instead of freeing. The Rust handle must
/// release it with [`heap_delete`] or [`heap_destroy`].
pub fn create_heap_for_handle(tag: i32, allow_destroy: bool, arena_id: i32) -> *mut HeapBox {
    heap_new_ex(tag, allow_destroy, arena_id, true)
}

fn heap_new_ex(tag: i32, allow_destroy: bool, arena_id: i32, handle_owned: bool) -> *mut HeapBox {
    let bheap = heap_get_backing();
    if bheap.is_null() {
        return ptr::null_mut();
    }
    let hb = thread_data_alloc();
    if hb.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `hb` is storage nothing else names, and the backing heap of
    // this thread is live, so its thread-local data is.
    unsafe { heap_init(hb, (*bheap).tld, tag, allow_destroy, arena_id, handle_owned) };
    hb
}

/// `TD_CACHE_SIZE`.
const TD_CACHE_SIZE: usize = 32;

/// `td_cache`: thread data that was freed, kept for the next heap. A program
/// that starts and ends many threads would otherwise map and unmap one for
/// each. A cached one is on no list and named by nothing else;
/// [`heap_init`] writes every field before the heap is used.
static TD_CACHE: [AtomicPtr<HeapBox>; TD_CACHE_SIZE] =
    [const { AtomicPtr::new(ptr::null_mut()) }; TD_CACHE_SIZE];

/// The size of the reservation that holds a thread data.
fn thread_data_size() -> usize {
    os::page_align_up(core::mem::size_of::<ThreadData>())
}

/// `mi_thread_data_zalloc`: storage for a heap and its thread-local data,
/// from the cache or else the OS. NULL when the OS refuses. It is not
/// zeroed: its user writes it in full.
///
/// On a one-region target the first is a static of the fixed backend's, so
/// that a firmware's region is whole segments and needs no page carved out
/// of it.
fn thread_data_alloc() -> *mut HeapBox {
    if crate::ONE_REGION
        && let Some(first) = prim::fixed::take_first_heap_box()
    {
        return first;
    }
    for slot in &TD_CACHE {
        // Relaxed: a peek. The swap takes the slot's thread data, and its
        // `Acquire` pairs with the `Release` that parked it.
        if !slot.load(Ordering::Relaxed).is_null() {
            let hb = slot.swap(ptr::null_mut(), Ordering::Acquire);
            if !hb.is_null() {
                return hb;
            }
        }
    }
    match os::os_alloc_aligned(
        core::mem::size_of::<ThreadData>(),
        os::os_page_size(),
        true,
        false,
    ) {
        // Recorded as the pointer itself; `thread_data_free` takes it back.
        Ok(block) => block.into_raw_parts().0.cast(),
        Err(_) => ptr::null_mut(),
    }
}

/// `mi_thread_data_free`: park the thread data in the cache, or return it
/// to the OS when the cache is full.
///
/// # Safety
/// `hb` came from [`thread_data_alloc`], its heap is on no list and holds
/// no page, and nothing names it any more.
unsafe fn thread_data_free(hb: *mut HeapBox) {
    // The fixed backend's static is not a page of the region.
    if crate::ONE_REGION && prim::fixed::is_first_heap_box(hb) {
        return;
    }
    for slot in &TD_CACHE {
        if slot
            .compare_exchange(ptr::null_mut(), hb, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
    // A mapping the OS will not release stays mapped; nothing names it.
    // SAFETY: the whole mapping `thread_data_alloc` reserved, per contract
    // unused, and named by nothing else from now on.
    if let Some(block) = unsafe { prim::Reservation::from_raw_parts(hb.cast(), thread_data_size()) }
    {
        let _ = os::os_free(block);
    }
}

/// `_mi_thread_data_collect`: return the cached thread data to the OS.
pub(crate) fn thread_data_collect() {
    for slot in &TD_CACHE {
        if !slot.load(Ordering::Relaxed).is_null() {
            let hb = slot.swap(ptr::null_mut(), Ordering::Acquire);
            if !hb.is_null() {
                // As in `thread_data_free`.
                // SAFETY: a cached thread data is a whole mapping
                // `thread_data_alloc` reserved, unused and now off the cache.
                let block =
                    unsafe { prim::Reservation::from_raw_parts(hb.cast(), thread_data_size()) };
                if let Some(block) = block {
                    let _ = os::os_free(block);
                }
            }
        }
    }
}

/// `_mi_heap_init`: initialise every field of `hb` for an empty heap of the
/// calling thread and push it on the list of `tld`. With a null `tld` the
/// heap is the backing heap of the thread-local data stored beside it, which
/// is initialised first (`_mi_tld_init`).
///
/// # Safety
/// `hb` is storage from [`thread_data_alloc`] that the caller alone names;
/// a heap in it is on no list and holds no page. `tld`, unless null, is the
/// live thread-local data of the calling thread, and no borrow of its
/// backing heap is live.
unsafe fn heap_init(
    hb: *mut HeapBox,
    tld: *mut Tld,
    tag: i32,
    allow_destroy: bool,
    arena_id: i32,
    handle_owned: bool,
) {
    // SAFETY: the caller has exclusive access to `hb`, and `tld` is null or
    // the thread's live data. The writes initialise every field before the
    // heap is read; the box goes on the thread's list. The borrows made are
    // of disjoint fields of the box, and of the backing heap's context when
    // it is another heap of the thread, which no borrow names (contract).
    let (tld, h, delayed, delayed_ptr, backing_rng) = unsafe {
        let tld = if tld.is_null() {
            let own = &raw mut (*hb.cast::<ThreadData>()).tld;
            ptr::write(
                own,
                Tld {
                    heap_backing: hb,
                    heaps: ptr::null_mut(),
                    segments: segment::SegmentsTld::new(),
                    stats: MiStats::new(),
                },
            );
            own
        } else {
            tld
        };
        ptr::write(
            hb,
            HeapBox {
                delayed: DelayedList::new(),
                next: (*tld).heaps,
                thread_id: thread_id(),
                tld,
                tag,
                allow_destroy,
                handle_owned,
                heap: UnsafeCell::new(heap_template()),
            },
        );
        (*tld).heaps = hb;
        let backing = (*tld).heap_backing;
        let delayed_ptr = &raw mut (*hb).delayed;
        (
            tld,
            &mut *(*hb).heap.get(),
            &mut *delayed_ptr,
            delayed_ptr.cast_const(),
            (backing != hb).then(|| &mut (*(*backing).heap.get()).rng),
        )
    };
    h.thread = tld;
    h.arena_id = arena_id;
    h.tag = tag;
    // What may be destroyed must never adopt: see `Heap::no_reclaim`.
    h.no_reclaim = allow_destroy;
    // The thread's backing heap is keyed from the OS, every other heap is
    // split from the backing heap. The context is initialized in place: its
    // address is its nonce.
    match backing_rng {
        None => h.rng.init(),
        Some(rng) => rng.split(&mut h.rng),
    }
    // `heap->keys`, in upstream's order of draws. There is no
    // `heap->cookie` to draw first: nothing here checks one.
    let keys = core::array::from_fn(|_| h.random_next());
    delayed.reset(keys);
    h.delayed = delayed_ptr;
    // `_mi_heap_guarded_init`. `MI_GUARDED` first, so that without it the
    // option reads fold away with the sampler.
    if crate::types::MI_GUARDED {
        let clamp = |v: i64| v.clamp(0, isize::MAX as i64) as usize;
        let rate = clamp(crate::options::option_get(33)); // guarded_sample_rate
        let seed = crate::options::option_get(34).max(0) as usize; // guarded_sample_seed
        h.guarded_set_sample_rate(rate, seed);
        let min = clamp(crate::options::option_get(30)); // guarded_min
        let max = clamp(crate::options::option_get(31)); // guarded_max
        h.guarded_set_size_bound(min, max);
    }
}

/// The empty heap a new heap starts as. On a one-region target the copy is
/// taken from the sentinel itself, which already holds the whole template
/// in flash; materialising `Heap::new()` as well costs a second ~900-byte
/// `.rodata` blob for the bin table. Wasm takes the same copy: the constant
/// costs 1.6 KB gzipped on the wasm size gate. Other hosted builds keep the
/// constant, chosen there on measured instruction counts.
#[inline(always)]
fn heap_template() -> Heap {
    if crate::ONE_REGION || cfg!(target_family = "wasm") {
        // SAFETY: a raw, non-overlapping read of the never-written
        // sentinel's heap — the only access `prim_get_default_heap`'s contract
        // permits, and `Heap` owns nothing that a bitwise copy could
        // double-free.
        unsafe { ptr::read((*empty_heap_box_ptr()).heap.get()) }
    } else {
        Heap::new()
    }
}

/// `_mi_heap_main`: the backing heap of the main thread, null until
/// [`heap_main_init`] makes it. It is thread data from the OS like every
/// other, where upstream has a static, and it is never freed.
static MAIN_HEAP: AtomicPtr<HeapBox> = AtomicPtr::new(ptr::null_mut());

/// `_mi_heap_main.thread_id`: the main thread's id, 0 until
/// [`heap_main_init`] stamps it.
static MAIN_TID: AtomicUsize = AtomicUsize::new(0);

/// `thread_count`: the threads with a heap, the main thread included.
static THREAD_COUNT: AtomicUsize = AtomicUsize::new(1);

/// `_mi_current_thread_count`.
pub(crate) fn current_thread_count() -> usize {
    // Relaxed: a count read as a heuristic.
    THREAD_COUNT.load(Ordering::Relaxed)
}

/// `_mi_is_main_thread`. True as well while there is no main thread yet.
///
/// The main thread is the one that first runs [`process_init`]: the thread
/// that loads the allocator where the loader runs `_mi_auto_process_init`
/// (see `PROCESS_ATTACH`), else the first thread that needs a heap.
pub(crate) fn is_main_thread() -> bool {
    let main = MAIN_TID.load(Ordering::Acquire);
    main == 0 || main == thread_id()
}

/// `_mi_is_main_thread() && mi_heap_is_backing(heap)`: whether a forced
/// collect of `h` may reclaim every abandoned segment (`force_main` in
/// `mi_heap_collect_ex`). The main thread's backing heap is the main heap.
pub(crate) fn is_main_backing(h: *const crate::heap::Heap) -> bool {
    let main = MAIN_HEAP.load(Ordering::Acquire);
    // The address of the box's heap, computed without reading the box.
    let main_heap = main
        .cast::<u8>()
        .wrapping_add(core::mem::offset_of!(HeapBox, heap))
        .cast::<crate::heap::Heap>();
    !main.is_null() && ptr::eq(main_heap.cast_const(), h) && is_main_thread()
}

/// `mi_heap_main_init`: make the calling thread the main thread if there is
/// none, and initialise the main heap. Returns the main heap, or null when
/// the calling thread is not the main thread or the OS refuses the heap's
/// memory; a later call then tries again.
fn heap_main_init() -> *mut HeapBox {
    let tid = thread_id();
    // Of the threads that find no main thread, the one whose exchange
    // succeeds is it; `Acquire` on failure reads the winner's stamp.
    if let Err(main) = MAIN_TID.compare_exchange(0, tid, Ordering::AcqRel, Ordering::Acquire)
        && main != tid
    {
        return ptr::null_mut();
    }
    // Only the main thread stores the main heap; the orderings publish the
    // box's fields to `is_main_backing` and `process_done`.
    let main = MAIN_HEAP.load(Ordering::Acquire);
    if !main.is_null() {
        return main;
    }
    let hb = backing_heap_new();
    if !hb.is_null() {
        MAIN_HEAP.store(hb, Ordering::Release);
    }
    hb
}

/// A backing heap for the calling thread with its thread-local data
/// (`_mi_tld_init`, `_mi_heap_init`). NULL when the OS refuses the memory.
fn backing_heap_new() -> *mut HeapBox {
    let hb = thread_data_alloc();
    if !hb.is_null() {
        // SAFETY: fresh storage that nothing else names.
        unsafe {
            heap_init(
                hb,
                ptr::null_mut(),
                0,
                false,
                crate::arena::ARENA_ID_NONE,
                false,
            );
        }
    }
    hb
}

/// `_mi_thread_heap_init` for a thread whose default heap is the empty one:
/// give it its backing heap, the main heap on the main thread, as its
/// default heap. NULL when the OS refuses the memory; the thread keeps the
/// empty heap, and its next allocation tries again.
fn thread_heap_init() -> *mut HeapBox {
    let mut hb = if is_main_thread() {
        heap_main_init()
    } else {
        ptr::null_mut()
    };
    if hb.is_null() {
        // Not the main thread, or it could not get its heap.
        if is_main_thread() {
            return ptr::null_mut();
        }
        hb = backing_heap_new();
        if hb.is_null() {
            return ptr::null_mut();
        }
    }
    heap_set_default_direct(hb);
    hb
}

/// `mi_thread_init`: the calling thread's default heap, made if it has
/// none. NULL when that fails.
#[cold]
pub(crate) fn thread_init() -> *mut HeapBox {
    // Ensure the process has started; this gives the main thread its heap.
    process_init();
    let cur = heap_tls::get();
    if heap_is_initialized(cur) {
        return cur;
    }
    let hb = thread_heap_init();
    if hb.is_null() {
        return ptr::null_mut();
    }
    crate::stats::main().threads.increase(1);
    // Relaxed: a count.
    THREAD_COUNT.fetch_add(1, Ordering::Relaxed);
    hb
}

/// `mi_heap_get_backing`: the calling thread's backing heap, made if the
/// thread has no heap. NULL when that fails.
pub fn heap_get_backing() -> *mut HeapBox {
    let hb = heap_get_default();
    if hb.is_null() {
        return hb;
    }
    // SAFETY: the default heap is a live heap of this thread, and its
    // thread-local data lives as long as the thread's heaps.
    unsafe { (*(*hb).tld).heap_backing }
}

/// `_mi_heap_set_default_direct`: make `hb` the calling thread's default
/// heap, and the value the thread's exit hook runs with
/// (`_mi_prim_thread_associate_default_heap`).
fn heap_set_default_direct(hb: *mut HeapBox) {
    heap_tls::set(hb);
    // On a single-context build no thread ends, and the backend's TLS never
    // runs a destructor (`prim::fixed::tls_new` discards it).
    if !crate::ONE_THREAD {
        done_slot().set(hb.cast::<c_void>());
    }
}

/// `mi_heap_set_default`: install `hb` as this thread's default; returns the
/// previous default.
///
/// # Safety
/// `hb` must be a live heap owned by the calling thread.
pub unsafe fn heap_set_default(hb: *mut HeapBox) -> *mut HeapBox {
    let prev = heap_get_default();
    heap_set_default_direct(hb);
    prev
}

/// The process-wide TLS key that holds each thread's default heap
/// (`_mi_heap_default_key`); its destructor is `_mi_thread_done`. Made at
/// its first use, which is in [`process_init`]
/// (`_mi_prim_thread_init_auto_done`).
fn done_slot() -> prim::TlsSlot {
    static RAW: AtomicUsize = AtomicUsize::new(0);
    static INIT: AtomicBool = AtomicBool::new(false);
    let mut raw = RAW.load(Ordering::Acquire);
    if raw == 0 {
        if INIT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // A panic here would be wrong twice over. An allocator must not
            // unwind into its C callers (which is why the release profile is
            // panic=abort), AND the winner of this race is the only thread
            // that ever publishes RAW — so unwinding past the store below
            // would strand every other thread in the spin loop FOREVER,
            // turning a rare resource failure into a silent process-wide
            // hang. Fail loudly and deterministically instead, identically
            // in debug and release.
            // SAFETY: `thread_done_cb` takes the slot's value as a heap box
            // of the ending thread, or the empty sentinel, which is all
            // this module stores in it (`heap_set_default_direct`); the slot
            // does not leave the module.
            let Some(slot) = (unsafe { prim::TlsSlot::new(Some(thread_done_cb)) }) else {
                crate::abort();
            };
            RAW.store(slot.into_raw() + 1, Ordering::Release); // +1: 0 is the unset sentinel
        }
        loop {
            raw = RAW.load(Ordering::Acquire);
            if raw != 0 {
                break;
            }
            core::hint::spin_loop();
        }
    }
    // SAFETY: RAW holds an into_raw of the slot created above.
    unsafe { prim::TlsSlot::from_raw(raw - 1) }
}

#[cfg(all(windows, not(miri)))]
unsafe extern "system" fn thread_done_cb(v: *const c_void) {
    // Inside `ExitProcess` this runs on the exiting thread AFTER the kernel
    // has terminated every other thread wherever it stood — possibly inside
    // a spin-locked critical section (`abandoned_os_lock`) or with a page
    // held in `DelayedFreeing`. Teardown then waits on a thread that no
    // longer exists, forever, in a process `TerminateProcess` can no longer
    // end (`tests/exit_hang.rs`). Nothing will ever adopt what we would
    // abandon, and the address space is about to go, so there is nothing to
    // do.
    if prim::process_exiting() {
        return;
    }
    thread_done_heap(v.cast_mut().cast());
}

#[cfg(any(not(windows), miri))]
unsafe extern "C" fn thread_done_cb(v: *mut c_void) {
    thread_done_heap(v.cast());
}

/// `mi_thread_done`: end the calling thread's use of the allocator, as its
/// exit does. A later allocation gives the thread a heap again.
///
/// Every heap of the thread but its backing heap is deleted, and the
/// backing heap's box is freed unless it is the main heap. The thread's
/// live blocks stay valid: their pages are abandoned.
///
/// # Safety
/// No handle to a heap of the calling thread that was made before the call
/// is used after it: a [`ThreadHeap`] or a `TlsHeap` (they name a box this
/// frees), a heap from [`create_heap`] (deleted). A box made by
/// [`create_heap_for_handle`] outlives the call ([`HeapBox::handle_owned`]).
///
/// ```compile_fail,E0133
/// rs_alloc::capi::init::thread_done();
/// ```
pub unsafe fn thread_done() {
    thread_done_heap(heap_tls::get());
}

/// `_mi_thread_done` with the default heap of the thread that ends, and
/// `_mi_thread_heap_done`: delete every heap of the thread but the backing
/// heap, abandon the backing heap's pages, merge the thread's statistics and
/// free the thread data. On the main thread the backing heap, the main
/// heap, stays as it is and stays the default heap.
fn thread_done_heap(heap: *mut HeapBox) {
    // The empty heap is what the hook of a thread that is done holds: this
    // prevents re-entrancy through the `heap_set_default_direct` below.
    if !heap_is_initialized(heap) {
        return;
    }
    // Relaxed: a count. Not below zero: the main thread, which no
    // `mi_thread_init` counted, can be done more than once.
    let mut count = THREAD_COUNT.load(Ordering::Relaxed);
    while count > 0 {
        match THREAD_COUNT.compare_exchange_weak(
            count,
            count - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(now) => count = now,
        }
    }
    crate::stats::main().threads.decrease(1);
    // SAFETY: the key holds the default heap of the thread it was set on,
    // which is live: a heap stops being the default before it is freed. A
    // heap on the thread's list is live until it is deleted here, after its
    // successor was read. The hooks wait for the end: one called between
    // two heaps could delete the next, or allocate from a thread data that
    // is going.
    crate::options::hold_hooks(|| unsafe {
        // On Windows the callback can run on another thread than the heap's
        // (`DeleteFiber`, or the exiting thread at shutdown).
        if (*heap).thread_id != thread_id() {
            return;
        }
        // `_mi_thread_heap_done`. Reset the default heap.
        let main = MAIN_HEAP.load(Ordering::Acquire);
        heap_set_default_direct(if is_main_thread() && !main.is_null() {
            main
        } else {
            empty_heap_box_ptr()
        });
        // Switch to the backing heap.
        let tld = (*heap).tld;
        let backing = (*tld).heap_backing;
        // Delete all non-backing heaps of this thread.
        let mut curr = (*tld).heaps;
        while !curr.is_null() {
            let next = (*curr).next;
            if curr != backing {
                heap_delete_ex(curr, true);
            }
            curr = next;
        }
        debug_assert!((*tld).heaps == backing && (*backing).next.is_null());
        // Collect, if not the main thread: every segment of the thread is
        // abandoned or freed after it.
        if backing != main {
            ThreadHeap::from_raw(backing).enter(|mut o, h| {
                let (h, rel) = o.heap_rel(h);
                h.collect_abandon(rel);
            });
            debug_assert_eq!((*tld).segments.count, 0, "a segment outlived its thread");
        }
        // `_mi_stats_done`.
        crate::stats::stats_merge_from(&mut (*tld).stats);
        // Free, if not the main thread: the main heap is never freed.
        if backing != main {
            thread_data_free(backing);
        }
    });
}

/// `mi_heap_delete`: delete the heap without freeing its live blocks. Its
/// pages move to the thread's backing heap when the two are compatible
/// (`mi_heaps_are_compatible`: same tag and arena) and are abandoned
/// otherwise, so a tagged or exclusive-arena heap's blocks do not join the
/// backing heap. The backing heap itself abandons its pages and stays.
///
/// A single-context build has no other thread to reclaim what is abandoned:
/// there a heap is always absorbed, and deleting the backing heap does
/// nothing.
///
/// # Safety
/// `hb` must be a live heap owned by the calling thread. Unless it is the
/// thread's backing heap it is never used again.
pub unsafe fn heap_delete(hb: *mut HeapBox) {
    // SAFETY: forwarded contract.
    unsafe { heap_delete_ex(hb, false) }
}

/// [`heap_delete`]; with `thread_ends`, from the thread's exit hook, which
/// keeps a [`HeapBox::handle_owned`] box.
///
/// # Safety
/// As [`heap_delete`].
unsafe fn heap_delete_ex(hb: *mut HeapBox, thread_ends: bool) {
    // SAFETY: owner thread per contract. An API entry or the thread's exit
    // hook: no token of the thread is live.
    // The box is freed after the entry: a hook called as the entry ends
    // could end the thread, and free it first.
    crate::options::hold_hooks(|| unsafe {
        debug_assert_eq!((*hb).thread_id, thread_id());
        ThreadHeap::from_raw(hb).enter(heap_delete_pages);
        heap_free(hb, thread_ends);
    });
}

/// The pages of `h`, a heap being deleted: to the backing heap or
/// abandoned, as [`heap_delete`] says.
fn heap_delete_pages<'id>(mut o: Owner<'id>, h: OwnedHeap<'id>) {
    let backing = o.backing(h);
    // `None`: `h` is the backing heap.
    let Some((hm, bh, rel)) = o.heap_and_peer(h, backing) else {
        if !crate::ONE_THREAD {
            // The backing heap abandons its pages and stays.
            let (h, rel) = o.heap_rel(h);
            h.collect_abandon(rel);
            h.reset_pages();
        }
        return;
    };
    if crate::ONE_THREAD || (bh.tag == hm.tag && bh.arena_id == hm.arena_id) {
        // `mi_heap_absorb`: the pages move to the backing heap.
        let pages = hm.hand_over(rel, bh);
        let (backing, rel) = o.heap_rel(backing);
        backing.absorb(rel, pages);
    } else {
        hm.collect_abandon(rel);
    }
    // Fold the dying heap's counters into backing so the totals hold.
    let stats = o.heap(h).stats;
    merge_stats(&mut o.heap(backing).stats, &stats);
}

/// `mi_heap_free`: take the heap off its thread's list and free its box.
/// The backing heap is not freed.
///
/// With `thread_ends` a [`HeapBox::handle_owned`] box is reset instead, as
/// the backing heap of a thread data of its own; deleting or destroying that
/// one frees it.
///
/// # Safety
/// `hb` is a live heap of the calling thread that holds no page.
unsafe fn heap_free(hb: *mut HeapBox, thread_ends: bool) {
    // SAFETY: per contract; the heaps on the thread's list are live.
    unsafe {
        let tld = (*hb).tld;
        let backing = (*tld).heap_backing;
        if hb == backing {
            if (*hb).handle_owned {
                // `_mi_stats_done`: its thread data ends with it.
                crate::stats::stats_merge_from(&mut (*tld).stats);
                thread_data_free(hb);
            }
            return;
        }
        // Reset the default heap.
        if heap_tls::get() == hb {
            heap_set_default_direct(backing);
        }
        // Remove the heap from the thread's list. A linear search: a thread
        // has few heaps.
        let mut prev: *mut HeapBox = ptr::null_mut();
        let mut curr = (*tld).heaps;
        while curr != hb && !curr.is_null() {
            prev = curr;
            curr = (*curr).next;
        }
        if curr == hb {
            if prev.is_null() {
                (*tld).heaps = (*hb).next;
            } else {
                (*prev).next = (*hb).next;
            }
        }
        if thread_ends && (*hb).handle_owned {
            let (tag, allow_destroy) = ((*hb).tag, (*hb).allow_destroy);
            let arena_id = (*(*hb).heap.get()).arena_id;
            let subproc = (*tld).segments.subproc;
            heap_init(hb, ptr::null_mut(), tag, allow_destroy, arena_id, true);
            (*(*hb).tld).segments.subproc = subproc;
            return;
        }
        thread_data_free(hb);
    }
}

/// `mi_heap_destroy`: free the heap and every block in it at once. A heap
/// that was not created with `allow_destroy` may hold reclaimed pages: it is
/// deleted instead, with a warning.
///
/// # Safety
/// As [`heap_delete`], and additionally no block of this heap may be used
/// afterwards (the C contract).
pub unsafe fn heap_destroy(hb: *mut HeapBox) {
    // SAFETY: owner thread per contract.
    unsafe {
        // A live guarded block keeps its guard page protected until it is
        // freed, so its page must not be reused: upstream deletes every heap
        // instead under `MI_GUARDED`, here only one that handed out a
        // guarded object.
        if crate::types::MI_GUARDED && (*(*hb).heap.get()).stats.guarded != 0 {
            heap_delete(hb);
            return;
        }
        if !(*hb).allow_destroy {
            crate::options::warning_message(
                "rs_alloc: warning: 'mi_heap_destroy' called but ignored as the heap was not created with 'allow_destroy'\n",
            );
            heap_delete(hb);
            return;
        }
        debug_assert_eq!((*hb).thread_id, thread_id());
        // As `heap_delete_ex`: the box is freed after the entry.
        crate::options::hold_hooks(|| {
            ThreadHeap::from_raw(hb).enter(|mut o, h| {
                let (h, rel) = o.heap_rel(h);
                h.destroy_pages(rel);
            });
            heap_free(hb, false);
        });
    }
}

fn merge_stats(into: &mut crate::heap::Stats, from: &crate::heap::Stats) {
    into.allocs += from.allocs;
    into.frees += from.frees;
    into.generic += from.generic;
    into.pages_fresh += from.pages_fresh;
    into.segments += from.segments;
    into.huge_allocs += from.huge_allocs;
    into.extends += from.extends;
    into.large_allocs += from.large_allocs;
    into.pages_retired += from.pages_retired;
    into.segments_freed += from.segments_freed;
    into.realloc_in_place += from.realloc_in_place;
    into.realloc_moved += from.realloc_moved;
    into.delayed_frees += from.delayed_frees;
    into.reclaims += from.reclaims;
}

// ---------------------------------------------------------------------------
// Process lifecycle (`mi_process_init`, `mi_process_done`).
// ---------------------------------------------------------------------------

/// `_mi_process_is_initialized`.
static PROCESS_INIT: AtomicBool = AtomicBool::new(false);
/// `mi_process_done_once`'s `process_done`.
static PROCESS_DONE: AtomicBool = AtomicBool::new(false);

/// `mi_process_init`: initialise the process, once. The calling thread
/// becomes the main thread unless there is one. The loader runs it where
/// `PROCESS_ATTACH` is linked in; else the first thread that needs a heap
/// does.
pub fn process_init() {
    // The one call that finds the flag clear initialises.
    if !PROCESS_INIT.swap(true, Ordering::AcqRel) {
        process_init_once();
    }
}

/// `mi_process_init_once`.
fn process_init_once() {
    // `mi_stats_reset`'s process clock: nothing is counted before it here.
    crate::stats::process_start();
    // `mi_heap_main_init` and the main thread's `mi_thread_init`, which
    // `mi_thread_init` does not count as a thread; whatever allocates below
    // finds the heap. The key is made by the first `heap_set_default_direct`
    // (`mi_process_setup_auto_thread_done`).
    let main = thread_heap_init();
    // When the allocator is linked statically the FLS callbacks run too
    // early for the main thread, which still executes: it gets no callback
    // (upstream issue #508).
    #[cfg(all(windows, not(miri)))]
    if !main.is_null() {
        done_slot().set(ptr::null_mut());
    }
    #[cfg(not(all(windows, not(miri))))]
    let _ = main;
    #[cfg(all(unix, not(miri)))]
    if !crate::ONE_THREAD {
        crate::fork::register_once();
    }
    // `_mi_options_init`.
    crate::options::guarded_init();
    if crate::options::option_is_enabled(2) {
        crate::options::verbose_message(format_args!("process init: 0x{:x}\n", thread_id()));
        crate::options::options_print();
    }
    // SAFETY: `auto_process_done` is a plain function, safe to call at exit.
    #[cfg(all(unix, feature = "std", not(miri)))]
    let _ = unsafe { libc::atexit(auto_process_done) };
    // The `reserve_huge_os_pages` (as 1 GiB each of ordinary reserved
    // memory, like `mi_reserve_huge_os_pages_at`) and `reserve_os_memory`
    // options. A reservation that fails has warned; the process goes on
    // without it.
    let pages = crate::options::option_get(7).clamp(0, 128 * 1024) as usize;
    if pages > 0 {
        let reserve_at = crate::options::option_get(8); // reserve_huge_os_pages_at
        let timeout = pages.saturating_mul(500);
        let _ = if reserve_at == -1 {
            crate::arena::reserve_huge_os_pages_interleave(pages, 0, timeout)
        } else {
            let node = reserve_at.clamp(-1, i64::from(i32::MAX)) as i32;
            crate::arena::reserve_huge_os_pages_at(pages, node, timeout)
        };
    }
    let size = crate::options::option_get_size(9);
    if size > 0 {
        let _ = crate::arena::reserve_os_memory(size, true, true);
    }
}

/// `_mi_auto_process_init`: [`process_init`] on the thread that loads the
/// allocator, which makes it the main thread, then a new key for the main
/// heap's random context if the OS had no randomness for it.
#[cfg(all(any(unix, windows), feature = "std"))]
extern "C" fn auto_process_init() {
    process_init();
    let main = MAIN_HEAP.load(Ordering::Acquire);
    if !main.is_null() && is_main_thread() {
        // SAFETY: the main heap is never freed, this is its thread, and no
        // borrow of it is live while the loader runs constructors.
        unsafe { (*(*main).heap.get()).rng.reinit_if_weak() };
    }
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
/// calling thread's default heap; under `destroy_on_exit` releases all
/// memory of the calling thread's heaps and of the arenas, whoever still
/// uses it; then prints the statistics under `show_stats` or `verbose`.
///
/// The TLS key is kept (`_mi_prim_thread_done_auto_done` deletes it): the
/// allocator stays usable, and a thread that ends later still runs its hook.
///
/// Collection and statistics alone are [`crate::heap::collect`] and
/// [`crate::stats::stats_print_out`], which are safe.
///
/// # Safety
/// Under `destroy_on_exit`, the process is shutting down: no block of this
/// allocator, no heap of any thread and no heap handle
/// ([`crate::api::HeapHandle`]) is used, freed or dropped afterwards, and
/// no other thread is in the allocator meanwhile. Without the option there
/// is nothing to vouch for.
///
/// ```compile_fail,E0133
/// rs_alloc::capi::init::process_done();
/// ```
pub unsafe fn process_done() {
    if !PROCESS_INIT.load(Ordering::Acquire) || PROCESS_DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    // The default heap, without creating one.
    let heap = heap_tls::get();
    if heap_is_initialized(heap) {
        crate::heap::collect(true);
        if crate::options::option_is_enabled(crate::options::DESTROY_ON_EXIT) {
            crate::heap::collect(true);
            // `_mi_heap_unsafe_destroy_all`: destroy every heap of this
            // thread. A heap that may be destroyed is freed too; of the
            // others, the backing heap among them, only the pages are.
            // SAFETY: the default heap is a live heap of this thread, and so
            // are the heaps on its thread's list; a heap's successor is read
            // before it is freed. No block or heap is used any more, and no
            // other thread is in the allocator (contract).
            unsafe {
                let mut curr = (*(*heap).tld).heaps;
                while !curr.is_null() {
                    let next = (*curr).next;
                    if (*curr).allow_destroy {
                        heap_destroy(curr);
                    } else {
                        ThreadHeap::from_raw(curr).enter(|mut o, h| {
                            let (h, rel) = o.heap_rel(h);
                            h.destroy_pages(rel);
                        });
                    }
                    curr = next;
                }
            }
            crate::arena::arena_unsafe_destroy_all();
            crate::segment_map::segment_map_unsafe_destroy();
        }
    }
    if crate::options::option_is_enabled(1) || crate::options::option_is_enabled(2) {
        crate::stats::stats_print_out(None);
    }
    crate::options::verbose_message(format_args!(
        "process done: 0x{:x}\n",
        MAIN_TID.load(Ordering::Acquire)
    ));
}

/// `_mi_auto_process_done`: [`process_done`] at exit, unless
/// `destroy_on_exit` is above 1.
#[cfg(all(unix, feature = "std", not(miri)))]
extern "C" fn auto_process_done() {
    if crate::options::option_get(crate::options::DESTROY_ON_EXIT) > 1 {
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
        crate::options::set_default_raw(crate::options::DESTROY_ON_EXIT, value);
    } else {
        crate::options::set_raw(crate::options::DESTROY_ON_EXIT, value);
    }
}

// ---------------------------------------------------------------------------
// Subprocesses (`mi_subproc_*`); their abandoned segments are in
// `arena::abandon`.
// ---------------------------------------------------------------------------

use crate::arena::{MAX_SUBPROCS, SUBPROCS};

/// `mi_subproc_main` → 0.
pub fn subproc_main() -> usize {
    0
}

/// `mi_subproc_new`: a subprocess id no other subprocess has; the id of a
/// deleted one is given out again. `MAX_SUBPROCS` when all are in use
/// (upstream returns NULL when it cannot allocate one).
pub fn subproc_new() -> usize {
    SUBPROCS
        .iter()
        .position(|sp| {
            sp.in_use
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })
        .unwrap_or(MAX_SUBPROCS)
}

/// `mi_subproc_delete`: release the id of a subprocess with no abandoned
/// segment left; one that still has some is kept, as upstream keeps a
/// subprocess whose `abandoned_os_list` is not empty. Upstream does not look
/// at the segments in arenas, whose `subproc` would then dangle.
pub fn subproc_delete(id: usize) {
    if id == 0 {
        return;
    }
    let Some(sp) = SUBPROCS.get(id) else {
        return;
    };
    if sp.abandoned_count.load(Ordering::Acquire) != 0 || !sp.os_list_is_empty() {
        return;
    }
    sp.in_use.store(false, Ordering::Release);
}

/// `mi_subproc_add_current_thread`: move the calling thread from the main
/// subprocess to subprocess `id`, with every heap it has. A thread already
/// moved, or an id not handed out, is left as it is. The thread gets a heap
/// if it has none (`mi_heap_get_default`).
pub fn subproc_add_current_thread(id: usize) {
    let Some(sp) = SUBPROCS.get(id) else {
        return;
    };
    if !sp.in_use.load(Ordering::Acquire) {
        return;
    }
    let hb = heap_get_default();
    if hb.is_null() {
        return;
    }
    // SAFETY: the default heap, its thread-local data and the heaps on the
    // thread's list are live and this thread's own, and no borrow of a heap
    // is live at an API entry.
    unsafe {
        let tld = (*hb).tld;
        if (*tld).segments.subproc != 0 {
            return;
        }
        (*tld).segments.subproc = id;
    }
}

/// The abandoned segments of subprocess `id` (`abandoned_count`).
#[cfg_attr(
    not(feature = "__testing"),
    allow(dead_code, reason = "the integration tests call it")
)]
pub fn abandoned_count(id: usize) -> usize {
    SUBPROCS
        .get(id)
        .map_or(0, |sp| sp.abandoned_count.load(Ordering::Relaxed))
}

/// `mi_abandoned_visit_blocks`.
pub use crate::arena::abandoned_visit_blocks;
