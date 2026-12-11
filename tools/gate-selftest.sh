#!/usr/bin/env bash
# Prove the load-bearing tests are not vacuous.
#
# A green test is not evidence until you have seen it go red for the right
# reason. A test can pass under the exact bug it exists to catch — a region
# shape that cannot tell two placement policies apart, an arena too large to
# starve, a threshold below both arms, an assertion that holds with no region
# registered at all — and look like coverage while being worth nothing.
#
# So: reintroduce each defect, run the test that owns it, and require it to
# FAIL. A mutation that leaves the suite green is a gate that is gone, and this
# script exits non-zero saying so.
#
# Sibling of `tools/semgrep-selftest.sh` (same idea, applied to lint rules) and
# `tools/unsafe-census.sh`. Add an entry here whenever you fix a defect that a
# test now guards; that is the cheapest moment, because the mutation is the diff
# you just reversed.
set -uo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

pass=0
fail=0
declare -a FAILED

# name | file | perl -0pe substitution | cargo test filter | extra RUSTFLAGS
#      | package arguments (default: the core crate)
#
# `GATE_ONLY=<regex>` runs only the cases whose name matches, for working on
# one gate. CI sets nothing and runs them all. `GATE_TIMEOUT` bounds each
# test run, in seconds (default 300: well above the slowest passing run).
GATE_TIMEOUT="${GATE_TIMEOUT:-300}"
run_case() {
  local name="$1" file="$2" subst="$3" filter="$4" flags="${5:-}" pkg="${6:--p rs_alloc}"
  if [[ -n "${GATE_ONLY:-}" && ! "$name" =~ $GATE_ONLY ]]; then return; fi
  local backup
  backup="$(mktemp)"
  cp "$file" "$backup"
  # shellcheck disable=SC2064
  trap "cp '$backup' '$file'; rm -f '$backup'" RETURN

  if ! perl -0pi -e "$subst" "$file"; then
    echo "  !! $name: mutation could not be applied (source moved?)"
    FAILED+=("$name (mutation did not apply)")
    fail=$((fail + 1))
    return
  fi
  if cmp -s "$backup" "$file"; then
    echo "  !! $name: mutation matched NOTHING — the anchor has moved"
    FAILED+=("$name (anchor moved)")
    fail=$((fail + 1))
    return
  fi

  local out rc
  # Build first, untimed: only the run is bounded.
  if ! out="$(RUSTFLAGS="$flags" cargo test $pkg --no-run $filter 2>&1)"; then
    echo "  !! $name: mutation did not COMPILE — rewrite it so it is a real defect"
    FAILED+=("$name (did not compile)")
    fail=$((fail + 1))
    return
  fi
  # A defect can turn an abort into a spin (a cyclic free list), and a test
  # that waits on a child has no deadline of its own. `timeout` signals its
  # whole process group, the test's children included. A run that does not
  # pass in time did not pass: the gate fired.
  out="$(RUSTFLAGS="$flags" timeout -k 10 "$GATE_TIMEOUT" cargo test $pkg $filter 2>&1)"
  rc=$?
  if [ "$rc" = 124 ] || [ "$rc" = 137 ]; then
    echo "  ok $name: gate fires (timed out after ${GATE_TIMEOUT}s)"
    pass=$((pass + 1))
  elif [ "$rc" = 0 ]; then
    echo "  !! $name: VACUOUS — the suite is GREEN with the defect present"
    FAILED+=("$name")
    fail=$((fail + 1))
  else
    # A compile error is not the gate firing; it means the mutation was invalid.
    # A test without the harness fails with a panic and no `test result`;
    # one that aborts (a nested token entry) dies on a signal.
    if grep -qE '^error(\[E[0-9]+\])?: ' <<<"$out" && ! grep -qE 'test result: FAILED|panicked at|\(signal: [0-9]+' <<<"$out"; then
      echo "  !! $name: mutation did not COMPILE — rewrite it so it is a real defect"
      FAILED+=("$name (did not compile)")
      fail=$((fail + 1))
    else
      echo "  ok $name: gate fires"
      pass=$((pass + 1))
    fi
  fi
}

# A ratchet script instead of a test: the mutation must make `cmd` exit
# non-zero with `expect` in its output.
run_script_case() {
  local name="$1" file="$2" subst="$3" cmd="$4" expect="$5"
  if [[ -n "${GATE_ONLY:-}" && ! "$name" =~ $GATE_ONLY ]]; then return; fi
  local backup
  backup="$(mktemp)"
  cp "$file" "$backup"
  # shellcheck disable=SC2064
  trap "cp '$backup' '$file'; rm -f '$backup'" RETURN
  perl -0pi -e "$subst" "$file"
  if cmp -s "$backup" "$file"; then
    echo "  !! $name: mutation matched NOTHING — the anchor has moved"
    FAILED+=("$name (anchor moved)")
    fail=$((fail + 1))
    return
  fi
  local out rc
  out="$(timeout -k 10 "$GATE_TIMEOUT" bash -c "$cmd" 2>&1)"
  rc=$?
  if [ "$rc" != 0 ] && grep -q "$expect" <<<"$out"; then
    echo "  ok $name: gate fires"
    pass=$((pass + 1))
  else
    echo "  !! $name: VACUOUS — exit $rc without '$expect'"
    FAILED+=("$name")
    fail=$((fail + 1))
  fi
}

echo "poisoning each load-bearing gate; every one must go red"
echo

# --- two-ended placement in the fixed-region backend ------------------------
# Bottom-up first-fit puts a page-sized block below the first segment boundary
# and costs a whole segment of reach.
run_case "prim::fixed two-ended placement" \
  "crates/rs_alloc/src/prim/fixed.rs" \
  's/let from_top = align == FIXED_PAGE;/let from_top = false;/' \
  "--lib prim::fixed"

# --- collect must reclaim a bin's last all-free page -----------------------
run_case "collect reclaims a bin's last page" \
  "crates/rs_alloc/src/heap.rs" \
  's/            if p\.lists\(\)\.all_free\(\) \{\n                freed\.push_back/            if p.lists().all_free() \&\& !(p.prev_ptr().is_null() \&\& p.next().is_none()) {\n                freed.push_back/' \
  "--test heaps collect_reclaims"

# --- The full and huge queues must not publish a page for size 0 -----------
run_case "queue_first_update skips the full and huge queues" \
  "crates/rs_alloc/src/page_queue.rs" \
  's/if bsize\.wrapping_sub\(1\) >= SMALL_SIZE_MAX \{/if bsize > SMALL_SIZE_MAX {/' \
  "--lib direct_tests"

# --- the periodic collect must actually be wired ---------------------------
run_case "generic_collect fires on its own" \
  "crates/rs_alloc/src/page.rs" \
  's/                self\.collect\(rel\.reborrow\(\), false\);/                {}/' \
  "--test heaps generic_collect_fires"

# --- the generic path must reclaim before reporting OOM --------------------
# The test fills an exclusive arena to the last slice.
run_case "generic path reclaims before null" \
  "crates/rs_alloc/src/page.rs" \
  's/        self\.collect\(rel\.reborrow\(\), true\);/        {}/' \
  "--test heaps generic_path_reclaims"

# --- options 64-bit atomics on a target without them -----------------------
# Forwarding the caller's Ordering to 32-bit halves aborts on AcqRel.
run_case "split64 normalises orderings" \
  "crates/rs_alloc/src/options.rs" \
  's/self\.lo\.load\(Ordering::Acquire\)/self.lo.load(_ord)/' \
  "--lib options::split64"

# --- ONE_THREAD must be FALSE on a hosted target ---------------------------
# The single-context predicate folds every free to local and every adopt to
# null. If it ever read true where threads exist, a dying thread's segment
# would be abandoned into an `unreachable!` and cross-thread frees would land
# on the wrong heap. The subproc half of this test exits a thread with a live
# block, which is exactly the path the predicate prunes.
run_case "ONE_THREAD is false where threads exist"   "crates/rs_alloc/src/lib.rs"   's/pub\(crate\) const ONE_THREAD: bool = cfg!\(any\(/pub(crate) const ONE_THREAD: bool = true || cfg!(any(/'   "--test heaps heaps_arenas_subprocs_options"

# --- good_region_size must do the arithmetic -------------------------------
# A const fn that returned a plausible number but got the granule wrong would
# strand memory on every board that trusted it.
run_case "good_region_size strands nothing" \
  "crates/rs_alloc/src/prim/fixed.rs" \
  's/\(budget \/ seg\) \* seg\n\}/budget\n}/' \
  "--lib prim::fixed::tests::good_region_size" \
  "--cfg rs_alloc_single_threaded"

# --- ONE_REGION must be FALSE on a hosted target ---------------------------
# It folds arenas, the segment map and the option table to what one region
# needs. On a host with many OS ranges that is wrong. NOT the exclusive-arena
# test: that one skips when a reservation fails, so it stays green under this
# mutation. The broad heaps test `expect`s its arena reservation and asserts that `options::option_set`
# round-trips, and both go red.
run_case "ONE_REGION is false where arenas exist"   "crates/rs_alloc/src/lib.rs"   's/pub\(crate\) const ONE_REGION: bool = FIXED_REGION \&\& /pub(crate) const ONE_REGION: bool = true || FIXED_REGION \&\& /'   "--test heaps heaps_arenas_subprocs_options"

# --- the arena layer folds on FIXED_REGION too -----------------------------
# Forced true on a host, `ptr_segment` still resolves (a base of 0 is the
# mask) but every arena entry point is refused, and the same test goes red.
run_case "FIXED_REGION is false where an OS exists"   "crates/rs_alloc/src/lib.rs"   's/pub\(crate\) const FIXED_REGION: bool = cfg!\(all\(/pub(crate) const FIXED_REGION: bool = true || cfg!(all(/'   "--test heaps heaps_arenas_subprocs_options"

# --- init_region must refuse a segment-costing base ------------------------
# The refusal is one comparison; remove it and an exact-size region at a
# misaligned linker base is accepted and served two thirds of its heap, a
# panic at startup.
run_case "init_region refuses a misaligned exact region"   "crates/rs_alloc/src/prim/fixed.rs"   's/if usable_bytes\(base, len\) < usable_bytes\(0, len\) \{/if false {/'   "--lib prim::fixed::tests::a_misaligned_exact_region"   "--cfg rs_alloc_single_threaded"

# --- a segment-sized request costs TWO segments ----------------------------
# Drop the header slice from the price and a 64 KiB request looks like it fits
# one segment. That is the arithmetic a firmware sizes its region with.
run_case "dedicated_segments prices the header slice"   "crates/rs_alloc/src/prim/fixed.rs"   's/slice\.checked_add\(size\)/size.checked_add(0)/'   "--lib prim::fixed::tests::dedicated_segments"   "--cfg rs_alloc_single_threaded"

# --- the `Allocator` impls, clause by clause --------------------------------
# Each is a rule of `core::alloc::Allocator`'s contract that the impls meet by
# a branch a careless edit could drop. The suite that owns them runs every
# check on the standard library's `System` as well, so none of these can be a
# test asserting something the contract does not say.
API="-p rs_alloc-api --features allocator-api"

# A zero-sized layout is answered with a dangling pointer and never reaches
# the allocator. (The first match is `RsAlloc::allocate`.)
run_case "Allocator: a zero-sized layout never reaches the allocator" \
  "crates/rs_alloc_api/src/allocator.rs" \
  's/if layout\.size\(\) == 0 \{/if false {/' \
  "--test allocator_conformance a_zero_sized_block_is_dangling" "" "$API"

# `grow` may be handed a new alignment: resized at the old one, an 8-aligned
# block grown to a 64-byte alignment comes back wherever the size class put
# it.
run_case "Allocator: grow honours a changed alignment" \
  "crates/rs_alloc_api/src/allocator.rs" \
  's/realloc_aligned\(Some\(b\), new\.size\(\), new\.align\(\)\)/realloc_aligned(Some(b), new.size(), old.align())/' \
  "--test allocator_conformance global_handle::resizing" "" "$API"

# `grow_zeroed` over memory the test dirtied first.
run_case "Allocator: grow_zeroed zeroes the tail" \
  "crates/rs_alloc_api/src/allocator.rs" \
  's/grown\.zero\(old_layout\.size\(\), new_layout\.size\(\)\);/let _ = &mut grown;/' \
  "--test allocator_conformance global_handle::resizing" "" "$API"

# A heap has to move an over-aligned block through the aligned path; the
# plain one returns whatever alignment the size class has.
run_case "Allocator: a heap keeps an over-aligned block aligned when it moves" \
  "crates/rs_alloc_api/src/allocator.rs" \
  's/self\.h\.realloc_aligned\(b, size, align\)/self.h.realloc(b, size)/' \
  "--test allocator_conformance heap::resizing" "" "$API"

# `Heap::alloc`'s middle tier: a two-word alignment on a request shorter than
# two words is only met once the request is raised to two words (`align <= 8`
# would be wrong on every 32-bit target). Release:
# a debug build's padding already raises every request past two words.
run_case "Heap::alloc raises a short two-word-aligned request" \
  "crates/rs_alloc_api/src/lib.rs" \
  's/self\.h\.malloc\(layout\.size\(\)\.max\(NATURAL_ALIGN\)\)/self.h.malloc(layout.size())/' \
  "--release --test allocator_conformance short_blocks_keep_a_large_alignment" "" "$API"

# A debug build keeps the allocator's assertions, so the methods run under a
# guard that aborts on an unwind. Disarmed, the panic reaches the caller.
run_case "Allocator: a debug build aborts where a method would unwind" \
  "crates/rs_alloc_api/src/allocator.rs" \
  's/panic!\("rs_alloc: an Allocator method must not unwind; aborting"\);//' \
  "--lib allocator::tests" "" "$API"

# --- the heap route's reallocation allocates from ITS heap -------------------
# A moved block taken from the thread's own heap would survive the teardown
# of the destroyable heap it left. `realloc_in` has one moving arm.
run_case "heap realloc: a move allocates from the named heap" \
  "crates/rs_alloc/src/alloc.rs" \
  's/Target::Heap\(th\) => heap_malloc\(th, size\),/Target::Heap(_) => malloc(size),/' \
  "--test allocator_conformance a_block_that_moves_stays_in_its_heap" "" "$API"

# --- a heap that can be destroyed never adopts an abandoned segment ----------
# `heap_destroy` releases every segment the heap owns; a reclaimed one holds a
# dead thread's live blocks. (`--test-threads=1`: the tests share one
# subprocess, and the control test would take the orphans first.) A collect
# reclaims only into the main thread's backing heap, which is never
# destroyable. Both checks go: with the first alone, the reclaimed pages go
# to the backing heap (`reclaim_target`).
run_case "a destroyable heap does not adopt when it needs a span" \
  "crates/rs_alloc/src/abandon.rs" \
  's/if crate::ONE_THREAD \|\| self\.no_reclaim \{/if crate::ONE_THREAD {/; s/if tag == self\.tag \&\& !self\.no_reclaim \{/if tag == self.tag {/' \
  "--test destroy_no_adopt -- --test-threads=1"

# --- who reclaims an abandoned segment, and when ---------------------------
run_case "an allocation reclaims within max_segment_reclaim" \
  "crates/rs_alloc/src/abandon.rs" \
  's/    if perc == 0 \{\n        return 0;\n    \}\n//' \
  "--test abandoned_reclaim an_allocation_reclaims"

run_case "a free reclaims only under abandoned_reclaim_on_free" \
  "crates/rs_alloc/src/abandon.rs" \
  's/crate::options::option_get\(26\) != 0/true/' \
  "--test abandoned_reclaim a_free_reclaims"

run_case "a reclaimed page goes to the thread's heap of its tag" \
  "crates/rs_alloc/src/abandon.rs" \
  's/if let Some\(h\) = tld\.heap_by_tag\(tag\) \{/if let Some(h) = Some(tld.backing()) {/' \
  "--test abandoned_reclaim a_reclaimed_page_goes"

# Without the report, a page of another tag joins the asking heap silently.
run_case "a reclaimed page without a heap of its tag is reported" \
  "crates/rs_alloc/src/abandon.rs" \
  's/        if report \{\n/        if false \&\& report {\n/' \
  "--test abandoned_reclaim a_page_without_a_heap_of_its_tag"

# A free into a page its own thread abandoned (a deleted heap's) must give
# the page to a heap first: a heap-less page has no queue to retire into.
run_case "a free into a page of a deleted tagged heap gives it a heap" \
  "crates/rs_alloc/src/segment.rs" \
  's/    page\.flags\(\)\n        \.fetch_or\(crate::page::pflags::IN_FULL, Ordering::Relaxed\);\n    let seg = page\.segment\(\);/    let seg = page.segment();/' \
  "--test heap_tags"

run_case "only the main thread's forced collect reclaims" \
  "crates/rs_alloc/src/heap.rs" \
  's/if collect == Collect::Force \&\& crate::init::is_main_backing\(self\) \{/if collect == Collect::Force {/' \
  "--test collect_reclaim"

run_case "a subprocess with abandoned segments is not deleted" \
  "crates/rs_alloc/src/init.rs" \
  's/    if sp\.abandoned_count\.load\(Ordering::Acquire\) != 0 \|\| !sp\.os_list_is_empty\(\) \{\n        return;\n    \}\n//' \
  "--test abandoned_reclaim a_subproc_with_abandoned"

run_case "a visit needs visit_abandoned" \
  "crates/rs_alloc/src/arena_abandon.rs" \
  's/if !crate::options::option_is_enabled\(29\) \{/if false {/' \
  "--test abandoned_reclaim a_visit_needs"

# --- what a segment commits, and when it gives memory back -------------------
# A decommit the OS refuses must leave the span marked uncommitted, or it is
# reused as it is after a decommit that did happen in part.
run_case "a failed decommit leaves the span uncommitted" \
  "crates/rs_alloc/src/segment.rs" \
  's/if res\.unwrap_or\(decommits\) \{/if res.unwrap_or(false) {/' \
  "--lib span_tests::a_failed_decommit_is_committed_again_on_reuse"

# A freed span joins the segment's scheduled purges.
run_case "a freed span is scheduled for purge" \
  "crates/rs_alloc/src/segment.rs" \
  's/purge\.set\(&cmask\);/purge.set(&CommitMask::EMPTY);/' \
  "--lib span_tests::a_freed_span_is_scheduled_and_purged_when_forced"

# `abandoned_page_purge` forces the scheduled purges of an abandoned segment.
run_case "abandoned_page_purge forces an abandoned segment's purges" \
  "crates/rs_alloc/src/segment.rs" \
  's/ \|\| crate::options::option_is_enabled\(12\);/;/' \
  "--test abandon_purge"

# Once a page has been freed, the segment's free spans are no longer zero.
run_case "a span is not zero after a page was freed" \
  "crates/rs_alloc/src/segment.rs" \
  's/    seg\.set_free_is_zero\(false\);\n//' \
  "--lib span_tests::a_span_is_zero_until_a_page_is_freed"

# --- address -> segment -> page resolution -----------------------------------
# An entry computed from `addr - 1` misses the aligned huge block at
# `seg + SEGMENT_SIZE` and the first slot of every span.
run_case "the owner-table entry of an address" \
  "crates/rs_alloc/src/segment.rs" \
  's/addr\.wrapping_sub\(masked_base\(addr, seg_shift\)\) >> slice_shift/(addr.wrapping_sub(1) \& ((1 << seg_shift) - 1)) >> slice_shift/' \
  "--lib resolution_tests::entry_bounds_at_the_edges"

# --- the arena ---------------------------------------------------------------
# A claim that finds part of its blocks committed counts only the rest.
run_case "an arena claim counts only the blocks it commits" \
  "crates/rs_alloc/src/arena.rs" \
  's/os::os_commit_ex\(r\.span\(\), commit_size - already\)/os::os_commit_ex(r.span(), commit_size)/' \
  "--test arena_committed"

# A free of blocks that are not all in use is refused before it purges them.
run_case "an arena free of a free block is refused" \
  "crates/rs_alloc/src/arena.rs" \
  's/if !bitmap::bitmap_is_claimed_across\(arena\.blocks_inuse, blocks, index\)\.0 \{/if false {/' \
  "--lib arena::tests::a_mismatched_free_is_refused"

# A claim lends ranges of its own blocks only.
run_case "an arena claim's range stays inside its run" \
  "crates/rs_alloc/src/arena.rs" \
  's/    if offset\.checked_add\(extent\)\? > count\.checked_mul\(block_size\)\? \{/    if false {/' \
  "--lib arena::tests::claim_ranges_stay_inside_the_claim"

# A claim across fields that loses a race gives back the bits it took.
run_case "a lost claim across fields is rolled back" \
  "crates/rs_alloc/src/bitmap.rs" \
  's/        initial_field\.fetch_and\(!initial_mask, Ordering::AcqRel\);\n//' \
  "--test loom_bitmap --release" "--cfg loom"

# A moving realloc copies the whole of the smaller of the two sizes.
run_case "a moving realloc keeps every byte" \
  "crates/rs_alloc/src/alloc.rs" \
  's/ptr::copy_nonoverlapping\(p, np, keep\);/ptr::copy_nonoverlapping(p, np, keep.saturating_sub(1));/' \
  "--test alloc_core realloc_keeps_every_byte"

# --- an explicit thread_done followed by thread exit frees the box once ------
# `_mi_thread_heap_done` makes the empty heap the value of the TLS key, and
# `_mi_thread_done` returns on it. Leave the freed backing heap under the key
# and the thread's exit frees it a second time.
run_case "thread exit after an explicit thread_done releases the box once" \
  "crates/rs_alloc/src/init.rs" \
  's/        done_slot\(\)\.set\(hb\.cast::<c_void>\(\)\);/        if hb != empty_heap_box_ptr() {\n            done_slot().set(hb.cast::<c_void>());\n        }/' \
  "--test thread_done"

# --- thread and heap teardown in upstream's form -----------------------------
run_case "thread_done deletes the thread's other heaps" \
  "crates/rs_alloc/src/init.rs" \
  's/            if curr != backing \{\n                heap_delete_ex\(curr, true\);/            if false \&\& curr != backing {\n                heap_delete_ex(curr, true);/; s/        debug_assert!\(\(\*tld\)\.heaps == backing && \(\*backing\)\.next\.is_null\(\)\);\n//' \
  "--test teardown thread_done_deletes"

run_case "deleting the backing heap abandons its pages" \
  "crates/rs_alloc/src/init.rs" \
  's/        if !crate::ONE_THREAD \{\n            \/\/ The backing heap abandons its pages and stays\.\n/        if false {\n/' \
  "--test teardown deleting_the_backing"

run_case "the main heap is not abandoned by thread_done" \
  "crates/rs_alloc/src/init.rs" \
  's/        if backing != main \{\n            ThreadHeap::from_raw\(backing\)/        if true {\n            ThreadHeap::from_raw(backing)/' \
  "--test main_thread_done"

run_case "a thread moves to a subprocess with every heap it has" \
  "crates/rs_alloc/src/init.rs" \
  's/        \(\*tld\)\.segments\.subproc = id;\n//' \
  "--test teardown a_thread_moves"

run_case "destroy_on_exit releases the arenas" \
  "crates/rs_alloc/src/init.rs" \
  's/            crate::arena::arena_unsafe_destroy_all\(\);\n//' \
  "--test destroy_on_exit"

run_case "destroy_on_exit destroys the thread's heaps" \
  "crates/rs_alloc/src/init.rs" \
  's/ *if \(\*curr\)\.allow_destroy \{\n *heap_destroy\(curr\);\n *\} else \{\n *ThreadHeap::from_raw\(curr\)\.enter\(\|mut o, h\| \{\n *let \(h, rel\) = o\.heap_rel\(h\);\n *h\.destroy_pages\(rel\);\n *\}\);\n *\}\n//' \
  "--test destroy_on_exit"

# --- thread teardown resets a handle-owned box instead of releasing it ------
# Freed at teardown, the box is cached while the `Heap` still holds it, and
# its thread data is the next backing heap's: the handle allocates from the
# thread's segments through freed thread data.
run_case "thread teardown keeps a handle-owned heap box alive" \
  "crates/rs_alloc/src/init.rs" \
  's/if thread_ends && \(\*hb\)\.handle_owned \{/if false \&\& thread_ends {/' \
  "--test teardown a_handle_owned_heap_has_segments_of_its_own"

# --- heap_delete drains the old delayed list after moving every page -------
# A free from another thread can push to the old list until its page names
# the backing heap. Skip the final drain and its page stays carved.
run_case "heap_delete drains delayed frees that raced the absorb" \
  "crates/rs_alloc/src/heap.rs" \
  's/while !unsafe \{ self\.delayed_free_from\(rel\.reborrow\(\), from\.delayed\) \} \{/while false {/' \
  "--test heap_delete_race"

# --- a forked child releases the visit locks --------------------------------
run_case "a child forked during an abandoned visit collects" \
  "crates/rs_alloc/src/fork.rs" \
  's/    crate::arena::abandoned_fork_child_reset\(\);\n//' \
  "--test fork during_an_abandoned"

# --- a panicking abandoned-block visitor marks the segment abandoned again --
# Skipping the guard on unwind leaves the visited segment out of the
# registry, where no thread reclaims it.
run_case "a panicking abandoned-block visitor marks the segment again" \
  "crates/rs_alloc/src/arena_abandon.rs" \
  's/let remark = Remark\(Some\(held\)\);/let remark = core::mem::ManuallyDrop::new(Remark(Some(held)));/; s/drop\(remark\);/drop(core::mem::ManuallyDrop::into_inner(remark));/' \
  "--test abandoned_visit panicking_visitor"

# The over-allocated block is zeroed whole, before the aligned position is
# chosen in it. Left out, a block that was used before comes back dirty.
run_case "zalloc_aligned_at zeroes the over-allocated block" \
  "crates/rs_alloc/src/alloc_aligned.rs" \
  's/self\.malloc_zero_no_guarded\(rel, oversize, ZERO\)/self.malloc_zero_no_guarded(rel, oversize, false)/' \
  "--test alloc_core zalloc_aligned_at_short_tail"

# --- heap_check_owned area bound ---------------------------------------------
# Only `[area, area + capacity * block_size)` is owned: without the bound an
# uncarved tail of a page is claimed.
run_case "heap_check_owned rejects uncarved blocks" \
  "crates/rs_alloc/src/heap.rs" \
  's/ < pg\.capacity\(\) as usize \* pg\.block_size\(\)/ < usize::MAX + 0 * pg.capacity() as usize * pg.block_size()/' \
  "--test alloc_core check_owned"

# --- owned_page_of header slices ---------------------------------------------
# The Huge shortcut would claim its header: `heap_contains_block` has no area
# bound behind the slice range (`heap_check_owned` does).
run_case "heap_check_owned rejects header and uncarved slices" \
  "crates/rs_alloc/src/heap.rs" \
  's/segment::HEADER_SLICES\.\.end\n/0..end\n/' \
  "--test alloc_core heap_check_owned"

# --- owned_page_of uses the page's slice range ------------------------------
# A free span's interior owner-table entries are stale: one can name a live
# page that now starts the span. Without the range, its address is claimed.
run_case "heap_contains_block ignores a stale owner entry" \
  "crates/rs_alloc/src/heap.rs" \
  's/first\.\.first \+ pg\.slice_count\(\)/first..end/' \
  "--test alloc_core heap_contains_block_ignores_a_stale_owner_entry"

# --- a guarded object starts MAX_ALIGN_SIZE-aligned -------------------------
# Placed a byte short of its guard, malloc(13) returns an odd address.
run_case "a guarded object is aligned against its guard" \
  "crates/rs_alloc/src/alloc.rs" \
  's/\(block_size - ps - obj_size\)\.min\(BLOCK_ALIGNMENT_MAX\)/(block_size - ps - obj_size - 1).min(BLOCK_ALIGNMENT_MAX)/' \
  "--test secure guarded_objects_are_aligned_bounded_and_zeroed"

# --- a free lifts a guarded block's guard ------------------------------------
# Left protected, the next tenant of the block faults on the old guard page.
run_case "a free lifts the guard of a guarded block" \
  "crates/rs_alloc/src/free.rs" \
  's/if !block_ptr_is_guarded\(b\) \|\| /if true || /' \
  "--test guarded freed_guarded_blocks_are_writable_again"

# --- a sampling seed stays off the key CSPRNG --------------------------------
# Reseeding `rng` repeats the free-list key stream across heaps with the same seed.
run_case "guarded sampling seed leaves the key CSPRNG alone" \
  "crates/rs_alloc/src/heap.rs" \
  's/let seed = if seed == 0 \{ self\.random_next\(\) \} else \{ seed \};/let seed = if seed == 0 { self.random_next() } else { self.rng.chacha_init(&[seed as u8; 32], seed as u64); seed };/' \
  "--test secure guarded_sample_seed_leaves_the_key_stream_alone"

# --- an in-place rezalloc shrink keeps the block zero past newsize ----------
# Without the zeroing, a later grow exposes bytes written before the shrink.
run_case "an in-place rezalloc shrink zeroes past the new size" \
  "crates/rs_alloc/src/alloc.rs" \
  's/            unsafe \{ ptr::write_bytes\(p\.add\(newsize\), 0, usable - newsize\) \};\n//' \
  "--test alloc_core rezalloc_in_place_shrink"

run_case "an in-place heap rezalloc shrink zeroes past the new size" \
  "crates/rs_alloc_ffi/src/lib.rs" \
  's/            core::ptr::write_bytes\(p\.cast::<u8>\(\)\.add\(newsize\), 0, usable - newsize\);\n//' \
  "--test rezalloc" "" "-p rs_alloc-ffi"

# --- MI_SECURE segment guard pages -------------------------------------------
# Without the protect call, a write past the last page of a segment lands.
run_case "secure sets a segment's guard pages" \
  "crates/rs_alloc/src/segment.rs" \
  's/(mask\.all_set\(&last\) \{\n)        segment_guards\(s, true\);/$1        let _ = segment_guards(s, false);/' \
  "--test secure segment_guard_pages_fault" "" "-p rs_alloc --features secure"

# The same for a huge segment.
run_case "secure sets a huge segment's guard pages" \
  "crates/rs_alloc/src/segment.rs" \
  's/(\/\/ them\.\n    if GUARD_SLICES != 0 \{\n)        segment_guards\(s, true\);/$1        let _ = segment_guards(s, false);/' \
  "--test secure segment_guard_pages_fault" "" "-p rs_alloc --features secure"

# Without the lift, the next tenant of the memory faults on the old guard.
run_case "secure lifts a huge segment's guard pages before reuse" \
  "crates/rs_alloc/src/segment.rs" \
  's/let unguarded = GUARD_SLICES == 0 \|\| segment_guards\(seg, false\);/let unguarded = true;/' \
  "--test secure segment_guard_pages_fault" "" "-p rs_alloc --features secure"

# --- segment_page_clear aborts on a pending free from another thread --------
# Without the check, the local free returns while the block is still on the
# heap's delayed list. Release: a debug build's double-free scan finds the
# block first.
run_case "segment page_clear remote-then-local chain" \
  "crates/rs_alloc/src/segment.rs" \
  's/crate::page::Delayed::DelayedFreeing \| crate::page::Delayed::NoDelayedFree/crate::page::Delayed::DelayedFreeing/' \
  "--release --test double_free remote_then_local_double_free_aborts"

# A live neighbour prevents `used` from underflowing. Without the secure
# check the child's second free fails the padding check on the spent
# canary, an abort the test refuses: it wants the scan's double free report.
run_case "secure aborts a local double free with live neighbours" \
  "crates/rs_alloc/src/raw/live.rs" \
  's/                lists\.abort_if_listed\(&b\);\n/                let _ = &b;\n/' \
  "--test double_free double_free_with_live_neighbour_aborts" "" \
  "-p rs_alloc --features secure"

# Without the bound, the forced collect walks a cyclic `local_free` forever;
# the test gives its child 30 seconds.
run_case "a forced collect aborts on a cyclic local_free" \
  "crates/rs_alloc/src/raw/block.rs" \
  's/if count >= max_count \{\n                    corrupted_local_free\(\);/if count == u32::MAX {\n                    corrupted_local_free();/' \
  "--test double_free local_free_cycle_aborts_a_forced_collect"

# Without the cross-thread scan, the owner's free returns after a remote free.
run_case "secure aborts a local free of a block on the cross-thread chain" \
  "crates/rs_alloc/src/raw/block.rs" \
  's/\n\s*\|\| f\.chain_holds\(f\.thread_free_head\(\), b\)//' \
  "--test double_free double_free_with_live_neighbour_aborts" "" \
  "-p rs_alloc --features secure"

# Suppress the weak-seed warning. The output hook must see one per heap init.
run_case "a weak seed is reported through the output hook" \
  "crates/rs_alloc/src/random.rs" \
  's/crate::options::warning_message\("unable to use secure randomness\\n"\);/let _ = "unable to use secure randomness";/' \
  "--lib random::tests::weak_seed::weak_seed_warns_at_heap_init_and_the_hook_may_allocate"

# From the zero state every block is zero and `next_usize` never returns.
run_case "a draw keys an uninitialized random context" \
  "crates/rs_alloc/src/random.rs" \
  's/if !self\.is_initialized\(\) \{\n            self\.init_quiet\(\);/if false {\n            self.init_quiet();/' \
  "--lib random::tests::draw_from_an_uninitialized_context_keys_it"

# A retained link leaks to the caller. A debug build fills the block
# instead, hence the release profile.
run_case "secure clears a popped block's link" \
  "crates/rs_alloc/src/raw/page.rs" \
  's/                \/\/ Do not leak the link\.\n                block\.cast::<usize>\(\)\.write\(0\);/                let _ = block;/' \
  "--test secure popped_block_keeps_no_link" "" \
  "-p rs_alloc --features secure --release"

# Without the padding check a free accepts an overflowed block.
run_case "a free checks the block's padding" \
  "crates/rs_alloc/src/free.rs" \
  's/if !ok \|\| !b\.fill_holds/if false \&\& !b.fill_holds/' \
  "--test corruption overflow" "" \
  "-p rs_alloc --features secure"

# Only the fill bytes tell a one-byte overflow from none: the canary and
# the delta are intact.
run_case "the padding check reads the fill bytes" \
  "crates/rs_alloc/src/raw/bytes.rs" \
  's/if b != byte \{/if b != b {/' \
  "--test corruption one_byte_overflow_aborts_the_free" "" \
  "-p rs_alloc --features secure"

# Without the same-page check the allocator follows a forged link.
run_case "a link that decodes outside its page is refused" \
  "crates/rs_alloc/src/raw/block.rs" \
  's/if !next\.is_null\(\) && !self\.in_page\(next\.addr\(\)\)/if false \&\& !self.in_page(next.addr())/' \
  "--test corruption aligned_out_of_segment_link_aborts" "" \
  "-p rs_alloc --features secure --release"

# The form of the encoding is upstream's.
run_case "free-list links are encoded as rotl(p ^ k1, k0) + k0" \
  "crates/rs_alloc/src/page.rs" \
  's/pub fn ptr_encode\(null: usize, p: usize, keys: \[usize; 2\]\) -> usize \{\n/pub fn ptr_encode(null: usize, p: usize, keys: [usize; 2]) -> usize {\n    let keys = [keys[1], keys[0]];\n/' \
  "--lib page::encode_tests::encode_is_upstreams_form"

# A debug build marks a fresh block 0xD0 and a freed one 0xDF.
run_case "a debug build fills a fresh block" \
  "crates/rs_alloc/src/raw/page.rs" \
  's/ptr::write_bytes\(block, DEBUG_UNINIT, bsize\);/let _ = DEBUG_UNINIT;/' \
  "--test alloc_core debug_fill_marks_fresh_blocks"

run_case "a debug build fills a freed block" \
  "crates/rs_alloc/src/free.rs" \
  's/b\.fill\(0, n\.min\(1 << 20\), DEBUG_FREED\);/let _ = (n, DEBUG_FREED);/' \
  "--test alloc_core debug_fill_marks_freed_blocks"

# Without the unalign, the free checks the padding of an odd interior
# pointer and the debug build aborts the child.
run_case "remote free of a single-block page pushes its area" \
  "crates/rs_alloc/src/free.rs" \
  's/    let block = b\.start\(\);\n    \/\/ SAFETY: `block` is the start of the held block `b`, in the live page\n/    let block = b.as_ptr();\n    \/\/ SAFETY: `block` is the start of the held block `b`, in the live page\n/' \
  "--test alloc_core huge_aligned_at_interior_pointer_frees_across_threads"

# Without the check, the drain follows a forged link into free_local. A
# debug build stops on the garbage block by other checks, hence the release
# profile.
run_case "secure checks each decoded delayed-list link" \
  "crates/rs_alloc/src/raw/remote.rs" \
  's/if MI_ENCODE_FREELIST\n(\s*)&& !next\.is_null\(\)/if false\n$1\&\& !next.is_null()/' \
  "--test secure corrupted_delayed_link_aborts" "" \
  "-p rs_alloc --features secure --release"

# Without the store, a refused allocation returns null with `errno` as it was.
run_case "a refused allocation sets errno" \
  "crates/rs_alloc/src/prim/mod.rs" \
  's/\n    #\[cfg\(all\(unix, not\(miri\)\)\)\]\n    sys::set_errno\(code\);//' \
  "--test errno"

# This override's throwing new_impl aborts when its retry fails.
run_case "the override's nothrow new returns null" \
  "crates/rs_alloc_override/src/lib.rs" \
  's/        heap::collect\(true\);\n        alloc::malloc\(size\)\n/        rs_alloc_ffi::new_impl(size).cast()\n/' \
  "--test preload" "" "-p rs_alloc-override"

# Hiding the export lets libstdc++'s nothrow new call our throwing new.
run_case "the override exports nothrow new over libstdc++'s" \
  "crates/rs_alloc_override/src/lib.rs" \
  's/export_name = "_ZnwmRKSt9nothrow_t"/export_name = "_ZnwmRKSt9nothrow_t_gone"/' \
  "--test preload" "" "-p rs_alloc-override"

# Without the aliases, libc.so.6 supplies __libc_malloc.
run_case "the override exports glibc's __libc_* aliases" \
  "crates/rs_alloc_override/src/lib.rs" \
  's/#\[cfg\(all\(target_os = "linux", target_env = "gnu"\)\)\]\n    mod glibc/#[cfg(any())]\n    mod glibc/' \
  "--test preload" "" "-p rs_alloc-override"

# Without the atfork handlers, the child copies an `abandoned_os_lock` held
# by a thread it does not have and spins on it.
run_case "a forked child inherits no held allocator lock" \
  "crates/rs_alloc/src/init.rs" \
  's/\n        crate::fork::register_once\(\);//' \
  "--lib fork::tests"

# Without the reset, a forked child continues its parent's CSPRNG stream.
run_case "a forked child reseeds each heap's CSPRNG" \
  "crates/rs_alloc/src/fork.rs" \
  's/\n    crate::init::fork_child_reset_rngs\(\);//' \
  "--test fork a_child_draws"

# Without the arena check, the unused blocks of an arena are accepted as
# caller memory by manage_os_memory_ex.
run_case "manage_os_memory refuses a range inside an arena" \
  "crates/rs_alloc/src/arena.rs" \
  's/if overlaps_arena\(lo, hi\)\n/if false\n/' \
  "--test fail_closed manage_os_memory_arena_window_is_err"

# Without the deferral, an error hook that allocates runs under the owner
# token and re-enters the heap: a nested entry, which aborts.
run_case "the error hook runs after the token is gone" \
  "crates/rs_alloc/src/options.rs" \
  's/if defer \|\| hooks_wait\(\) \{\n        pend/if defer {\n        pend/' \
  "--test token_reentrancy"

# Without it, an error found on the malloc fast path or in a free calls the
# hook while the page's view lives; the hook that pops from the same page
# then re-pops the block being taken.
run_case "an error found under a view reaches the hook after the view" \
  "crates/rs_alloc/src/options.rs" \
  's/if defer \|\| hooks_wait\(\) \{\n        pend/if hooks_wait() {\n        pend/' \
  "--test view_reentrancy"

# Without the deferral, an output hook that allocates runs under the owner
# token and re-enters the heap: a nested entry, which aborts.
run_case "the output hook runs after the token is gone" \
  "crates/rs_alloc/src/options.rs" \
  's/if defer \|\| hooks_wait\(\) \{\n        defer_output/if defer {\n        defer_output/' \
  "--test token_output_hook output_hook"

# The heartbeat only marks the deferred-free hook due: fired there, a hook
# that ends the thread (or allocates on the generic path) runs under the
# owner token, a nested entry, which aborts.
run_case "the deferred-free hook runs after the token is gone" \
  "crates/rs_alloc/src/page.rs" \
  's/crate::options::mark_deferred\(\);/crate::options::deferred_free(false);/' \
  "--test deferred_teardown"

# A visitor may free and collect: the walk must not read the page it saved
# as next once the heap has freed a page.
run_case "a block visitor may release the next page" \
  "crates/rs_alloc/src/heap.rs" \
  's/p = if now == freed \{/p = if now == freed || true {/' \
  "--test visitor_frees"

# A report made under a page view with no token (the malloc fast path's
# pop) keeps its line for the output hook, as it keeps the error.
run_case "the output hook runs after the view that reports" \
  "crates/rs_alloc/src/options.rs" \
  's/if defer \|\| hooks_wait\(\) \{\n        defer_output/if hooks_wait() {\n        defer_output/' \
  "--test hook_exits an_output_hook"

# A heap deletion frees its box after its token entry: without the hold, a
# hook called as the entry ends frees it first.
run_case "the hooks wait for the end of a heap deletion" \
  "crates/rs_alloc/src/options.rs" \
  's/c\.set\(t \| TOKEN_HOLD\);/c.set(t);/' \
  "--test hook_exits an_error_hook"

# The fast paths take no token, so a release build cannot refuse one made
# under it; a debug build does, which is what keeps the crate's own code
# from making one unseen.
run_case "a fast-path entry under the token aborts in a debug build" \
  "crates/rs_alloc/src/options.rs" \
  's/(pub\(crate\) fn debug_no_token\(\) \{\n\s*#\[cfg\(any\(debug_assertions, feature = "debug_checks"\)\)\]\n\s*if )token_held\(\)/$1false/' \
  "--test token_fast_path"

# Queue removal proves membership: without the check, a page its queue does
# not hold is "unlinked" through whatever its links name, and the right to it
# (`Unlinked`) is issued twice.
run_case "a queue removes only a page it holds" \
  "crates/rs_alloc/src/raw/page.rs" \
  's/(=> p\.set_next\(next\),\n\s*)_ => Self::not_held\(\),/$1_ => {}/; s/(=> n\.set_prev\(prev\),\n\s*)_ => Self::not_held\(\),/$1_ => {}/' \
  "--lib raw::page::membership_tests"

# A heap takes out of its queues only a page that names it, unless the page
# is the queue's front: the links of a page in the middle of another heap's
# queue are consistent, and pass the queue's own check.
run_case "a heap unlinks only a page it owns" \
  "crates/rs_alloc/src/page_queue.rs" \
  's/if q\.first\(\) != pg\.as_ptr\(\) && !ptr::eq\(pg\.xheap\(\)\.load\(Ordering::Relaxed\), own\) \{/if q.first() != pg.as_ptr() \&\& !ptr::eq(own, own) {/' \
  "--lib heap::foreign_page_tests"

# A production `unsafe fn` turned into an `unsafe {}` block keeps the line
# total; the per-(file, form) ratchet must still see the new block.
run_script_case "the unsafe census holds each file and form" \
  "crates/rs_alloc/src/segment.rs" \
  's/^unsafe fn scrub_recycled\(/fn scrub_recycled(/m; s/^use core::ptr;$/use core::ptr; const _: () = unsafe { () };/m' \
  "LC_ALL=C.UTF-8 bash tools/unsafe-census.sh" \
  "FORM RATCHET FAILED"

# The preload build's initial-exec TLS comes from compiler flags; an asm!
# TLS slot would be a second implementation.
run_script_case "no handwritten asm in the allocator" \
  "crates/rs_alloc/src/lib.rs" \
  's/^#!\[deny\(missing_docs\)\]$/#![deny(missing_docs)]\nfn _tp() -> usize { let r; unsafe { core::arch::asm!("mov {}, fs:0", out(reg) r) }; r }/m' \
  "bash tools/no-asm.sh" \
  "NO-ASM FAILED"

echo
if ((fail > 0)); then
  echo "GATE SELFTEST FAILED: $fail of $((pass + fail)) gates did not fire."
  for f in "${FAILED[@]}"; do echo "  - $f"; done
  echo
  echo "A gate that stays green with its defect reintroduced is not protecting"
  echo "anything. Either the test needs to be able to fail, or the mutation no"
  echo "longer describes the defect and this script needs updating."
  exit 1
fi
echo "GATE SELFTEST OK: all $pass gates fire."
