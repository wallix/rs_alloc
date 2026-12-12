//! `mi_thread_done` on the main thread, as on any other (upstream v3 makes
//! no exception for it): the pages of each of its theaps are abandoned,
//! their live blocks valid, the theaps freed; the heaps stay, and the next
//! allocation starts the thread over. Without the test harness, whose tests
//! run off the main thread.
//!
//! Native only: under miri's mock backend a thread's exit hook never runs.

#[cfg(miri)]
fn main() {}

#[cfg(not(miri))]
fn main() {
    native::the_main_thread_is_done_as_any_other();
    println!("main_thread_done: ok");
}

#[cfg(not(miri))]
mod native {
    use rs_alloc::tooling::mimalloc as mi;
    use rs_alloc::tooling::page_map::safe_ptr_page;

    /// The owning thread id of the page of the live block `p`, and whether
    /// it is abandoned.
    fn page_owner(p: *mut u8) -> (usize, bool) {
        let page = safe_ptr_page(p).expect("a block of the allocator");
        // SAFETY: `p` is a live block, so its page is live.
        let page = unsafe { page.as_ref() };
        (page.thread_id(), page.is_abandoned())
    }

    pub fn the_main_thread_is_done_as_any_other() {
        let p = mi::malloc(100);
        assert!(!p.is_null());
        let tid = page_owner(p).0;
        let h = mi::Heap::new().expect("heap");
        let q = h.malloc(5000);
        assert!(!q.is_null());
        assert_eq!(page_owner(q), (tid, false));

        // Any other thread's end abandons its pages.
        let leaked = std::thread::spawn(|| mi::malloc(100) as usize)
            .join()
            .unwrap() as *mut u8;
        assert!(page_owner(leaked).1, "a thread's exit did not abandon");

        mi::thread_done();
        // No other thread runs: nothing reclaims the pages meanwhile.
        assert!(page_owner(p).1, "the main heap's page was not abandoned");
        assert!(page_owner(q).1, "the other heap's page was not abandoned");
        // Again, with nothing left: nothing to do.
        mi::thread_done();

        // The thread starts over at its next allocation, in each heap.
        let r = mi::malloc(100);
        let s = h.malloc(5000);
        assert!(!r.is_null() && !s.is_null());
        assert_eq!(page_owner(r), (tid, false));
        // SAFETY: each block is live and freed once.
        unsafe {
            mi::free(p);
            mi::free(q);
            mi::free(r);
            mi::free(s);
            mi::free(leaked);
        }
        h.delete();
    }
}
