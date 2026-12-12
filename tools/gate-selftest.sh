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
# Bottom-up first-fit puts a page-map sub map below the first arena and, on
# a region of whole arenas and a page, costs the last arena.
run_case "prim::fixed two-ended placement" \
  "crates/rs_alloc/src/prim/fixed.rs" \
  's/let from_top = align == FIXED_PAGE;/let from_top = false;/' \
  "--lib prim::fixed"

# --- options 64-bit atomics on a target without them -----------------------
# Forwarding the caller's Ordering to 32-bit halves aborts on AcqRel.
run_case "split64 normalises orderings" \
  "crates/rs_alloc/src/options.rs" \
  's/self\.lo\.load\(Ordering::Acquire\)/self.lo.load(_ord)/' \
  "--lib options::split64"

# Unlink must discard the cache entry before returning the theap to its arena.
run_case "theap delete clears the heap cache" \
  "crates/rs_alloc/src/theap.rs" \
  's/theap_tls::cache\(theap_empty\(\), 0\);/();/' \
  "--lib theap::tests::theap_delete_frees_or_abandons"

# --- good_region_size must find the best region within a budget -----------
# On 64-bit a region one slice short of completing an arena serves more than
# the one that completes it (an arena's info is two slices there). Drop that candidate and a budget just past an arena
# boundary gets a region that serves less than one inside the budget.
run_case "good_region_size takes the region short of an arena" \
  "crates/rs_alloc/src/prim/fixed.rs" \
  's/let short = \(pages \/ ARENA_SLICES\) \* ARENA_SLICES - 1;/let short = pages;/' \
  "--lib prim::fixed::tests::region_for_and_good_region_size" \
  "--cfg rs_alloc_single_threaded --cfg rs_alloc_v3_fixed"

# --- ONE_REGION must be FALSE on a hosted target ---------------------------
# It folds arenas, the page map and the option table to what one region
# needs. On a host with many OS ranges that is wrong. NOT the exclusive-arena
# test: that one skips when a reservation fails, so it stays green under this
# mutation. The broad heaps test `expect`s its arena reservation and asserts that `options::option_set`
# round-trips, and both go red.
run_case "ONE_REGION is false where arenas exist"   "crates/rs_alloc/src/lib.rs"   's/pub\(crate\) const ONE_REGION: bool = FIXED_REGION \&\& /pub(crate) const ONE_REGION: bool = true || FIXED_REGION \&\& /'   "--test heaps heaps_arenas_subprocs_options"

# --- the geometry folds on FIXED_REGION too ---------------------------------
# No case: forced true on a host, the fixed geometry disagrees with the
# `Region` alignment `prim/fixed.rs` asserts, and the build fails.

# --- init_region must refuse a slice-costing base --------------------------
# The refusal is one comparison; remove it and an exact-size region at a
# misaligned linker base is accepted and served a slice short of its size, a
# failed allocation on the board.
run_case "init_region refuses a misaligned exact region"   "crates/rs_alloc/src/prim/fixed.rs"   's/if usable_bytes\(base, len\) < usable_bytes\(0, len\) \{/if false {/'   "--lib prim::fixed::tests::a_misaligned_exact_region"   "--cfg rs_alloc_single_threaded"

# --- a singleton page holds its metadata beside the block ------------------
# Drop the metadata and cache offset from the price and a block of whole
# slices looks like it fits them. That is the arithmetic a firmware sizes its
# region with.
run_case "singleton_slices prices the page's metadata"   "crates/rs_alloc/src/prim/fixed.rs"   's/block\.checked_add\(PAGE_INFO_SIZE \+ PAGE_LARGE_CACHE_OFFSET_MAX \+ guard\)/block.checked_add(guard)/'   "--lib prim::fixed::tests::singleton_slices"   "--cfg rs_alloc_single_threaded --cfg rs_alloc_v3_fixed"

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

run_case "an in-place heap rezalloc zeroes past the old size" \
  "crates/rs_alloc/src/alloc.rs" \
  's/        if zero && newsize > oldsize \{\n/        if false {\n/' \
  "--test rezalloc" "" "-p rs_alloc-ffi"

# Suppress the weak-seed warning. The output hook must see one per heap init.
run_case "a weak seed is reported through the output hook" \
  "crates/rs_alloc/src/random.rs" \
  's/crate::options::warning_message\("unable to use secure randomness\\n"\);/let _ = "unable to use secure randomness";/' \
  "--lib random::tests::weak_seed::weak_seed_warns_at_heap_init_and_the_hook_may_allocate" \
  "" "-p rs_alloc --features secure"

# From the zero state every block is zero and `next_usize` never returns.
run_case "a draw keys an uninitialized random context" \
  "crates/rs_alloc/src/random.rs" \
  's/if !self\.is_initialized\(\) \{\n            self\.init_quiet\(\);/if false {\n            self.init_quiet();/' \
  "--lib random::tests::draw_from_an_uninitialized_context_keys_it"

# Without the store, a refused allocation returns null with `errno` as it was.
run_case "a refused allocation sets errno" \
  "crates/rs_alloc/src/prim/mod.rs" \
  's/\n    #\[cfg\(all\(unix, not\(miri\)\)\)\]\n    sys::set_errno\(code\);//' \
  "--test errno"

# This override's throwing new_impl aborts when its retry fails.
run_case "the override's nothrow new returns null" \
  "crates/rs_alloc_override/src/lib.rs" \
  's/        process::collect\(true\);\n        alloc::malloc\(size\)\n/        rs_alloc_ffi::new_impl(size).cast()\n/' \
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

# --- what an arena claim counts, and what destroy_on_exit releases ----------
# A claim that finds part of its slices committed counts only the rest.
run_case "an arena claim counts only the slices it commits" \
  "crates/rs_alloc/src/arena.rs" \
  's/os::os_commit_ex\(span, span\.len\(\)\.saturating_sub\(stat_already_committed\)\)/os::os_commit_ex(span, span.len())/' \
  "--test arena_committed"

run_case "destroy_on_exit releases the arenas" \
  "crates/rs_alloc/src/subproc.rs" \
  's/        unsafe \{ arenas_unsafe_destroy_all\(s\) \};\n//' \
  "--test destroy_on_exit"

run_case "destroy_on_exit forgets the page map" \
  "crates/rs_alloc/src/subproc.rs" \
  's/    super::page_map::page_map_unsafe_destroy\(\);\n//' \
  "--test destroy_on_exit"

# A thread's end abandons the pages that still hold blocks: kept, they stay
# owned by a dead thread.
run_case "a dying thread abandons its pages" \
  "crates/rs_alloc/src/theap.rs" \
  's/    released_clear\(main\);\n    super::pages::theap_abandon_owned_pages\(main\);\n/    released_clear(main);\n/' \
  "--test teardown_reclaim"

# An allocation claims an abandoned page of its bin before a fresh one.
run_case "an allocation reclaims an abandoned page" \
  "crates/rs_alloc/src/arena_page.rs" \
  's/    if let Some\(page\) = try_find_abandoned\(theap, block_size\) \{/    if let Some(page) = false.then(|| try_find_abandoned(theap, block_size)).flatten() {/' \
  "--test abandon_rss"

# Under `secure` a fresh page's free list is shuffled.
run_case "secure shuffles a fresh page's free list" \
  "crates/rs_alloc/src/page.rs" \
  's/pub const SECURE_SHUFFLE_FREELIST: bool = SECURE;/pub const SECURE_SHUFFLE_FREELIST: bool = false;/' \
  "--features secure --test secure_extend"

# A deferred-free hook that ends the thread would free the theap the entry
# that fired it goes on with.
run_case "a thread's end is refused within the deferred-free hook" \
  "crates/rs_alloc/src/visit.rs" \
  's/if VISITS\.with\(Cell::get\) == 0 \&\& !crate::options::in_deferred_free\(\) \{/if VISITS.with(Cell::get) == 0 {/' \
  "--test deferred_teardown"

# --- a guarded object starts MAX_ALIGN_SIZE-aligned -------------------------
# Placed a byte short of its guard, malloc(13) returns an odd address.
run_case "a guarded object is aligned against its guard" \
  "crates/rs_alloc/src/sample.rs" \
  's/\(block_size - ps - obj_size\)\.min\(PAGE_MAX_OVERALLOC_ALIGN\)/(block_size - ps - obj_size - 1).min(PAGE_MAX_OVERALLOC_ALIGN)/' \
  "--test guarded a_guarded_object_is_aligned_bounded_and_zeroed" "" \
  "-p rs_alloc --features guarded"

# --- a free lifts a guarded block's guard ------------------------------------
# Left protected, the next tenant of the block faults on the old guard page.
run_case "a free lifts the guard of a guarded block" \
  "crates/rs_alloc/src/sample.rs" \
  's/    if page\.memid\(\)\.is_pinned \{\n        \/\/ No guard page was set/    if true {\n        \/\/ No guard page was set/' \
  "--test guarded freed_guarded_blocks_are_writable_again" "" \
  "-p rs_alloc --features guarded"

# --- MI_SECURE guard pages ---------------------------------------------------
# Without the protect call, a write past a huge block lands.
run_case "secure sets the guard page after a singleton's block" \
  "crates/rs_alloc/src/arena_page.rs" \
  's/os_secure_guard_page_set_at\(claim\.range\(offset, guards\.end\), memid\);/let _ = (claim.range(offset, guards.end), memid);/' \
  "--test secure a_write_past_a_huge_block_faults" "" "-p rs_alloc --features secure"

# The same for the guard page that ends an arena's info.
run_case "secure sets the guard pages around an arena's info" \
  "crates/rs_alloc/src/arena.rs" \
  's/os_secure_guard_page_set_at\(area\.range\(guard, guard_size\), memid\);/let _ = (area.range(guard, guard_size), memid);/' \
  "--test secure a_write_to_an_arena_guard_faults" "" "-p rs_alloc --features secure"

# --- a double free is seen by its padding ---------------------------------
# Without the freed mark, the second free passes the padding check and the
# block goes on a free list twice: two later allocations share it.
run_case "secure refuses a double free by the padding's freed mark" \
  "crates/rs_alloc/src/page.rs" \
  's/                self\.padding_at\(block\)\.write\(CANARY_FREED\);\n//' \
  "--test double_free a_double_free_is_reported_and_dropped" "" \
  "-p rs_alloc --features secure"

# Without the bound, the forced collect walks a cyclic `local_free` forever;
# the test gives its child 30 seconds.
run_case "a forced collect aborts on a cyclic local_free" \
  "crates/rs_alloc/src/page.rs" \
  's/if count > max_count \{\n(\s*)crate::options::error_message\(\n(\s*)crate::prim::EFAULT,\n(\s*)"corrupted local-free list/if false {\n$1crate::options::error_message(\n$2crate::prim::EFAULT,\n$3"corrupted local-free list/' \
  "--test double_free local_free_cycle_aborts_a_forced_collect"

# A retained link leaks to the caller.
run_case "secure clears a popped block's link" \
  "crates/rs_alloc/src/alloc.rs" \
  's/\} else if super::page::SECURE \{\n        \/\/ Do not leak the encoded link\./} else if false {\n        \/\/ Do not leak the encoded link./' \
  "--test secure popped_block_keeps_no_link" "" \
  "-p rs_alloc --features secure"

# Without the padding check a free accepts an overflowed block.
run_case "a free checks the block's padding" \
  "crates/rs_alloc/src/page.rs" \
  's/if self\.decode_padding\(block\)\.is_some\(\) \{\n                self\.padding_at/if true || self.decode_padding(block).is_some() {\n                self.padding_at/' \
  "--test secure an_overflow_aborts" "" \
  "-p rs_alloc --features secure"

# Without the MAC check the allocator follows a forged link, of a free list
# or of a thread-free list the owner collects.
run_case "a link whose MAC does not match is refused" \
  "crates/rs_alloc/src/page.rs" \
  's/if \(y \^ self\.mac\(baddr, d\)\) & !BLOCK_OFS_MASK != 0 \{/if false \&\& (y ^ self.mac(baddr, d)) \& !BLOCK_OFS_MASK != 0 {/' \
  "--test corruption" "" \
  "-p rs_alloc --features secure"

# Without the arena check, the unused slices of an arena are accepted as
# caller memory by manage_os_memory_ex.
run_case "manage_os_memory refuses a range inside an arena" \
  "crates/rs_alloc/src/arena.rs" \
  's/if meets_an_arena \|\| /if false \&\& meets_an_arena || /' \
  "--test fail_closed manage_os_memory_arena_window_is_err"

# --- collect must reclaim a bin's last all-free page -----------------------
run_case "collect reclaims a bin's last page" \
  "crates/rs_alloc/src/pages.rs" \
  's/            if p\.all_free\(\) \{\n                page_free\(theap, p, pq\)/            if p.all_free() \&\& (p.prev().is_some() || p.next().is_some()) {\n                page_free(theap, p, pq)/' \
  "--test heaps collect_reclaims"

# --- the periodic collect must actually be wired ---------------------------
run_case "generic_collect fires on its own" \
  "crates/rs_alloc/src/pages.rs" \
  's/        if collect \{\n            theap_collect\(theap, false\);/        if false \&\& collect {\n            theap_collect(theap, false);/' \
  "--test heaps generic_collect_fires"

# --- the generic path must reclaim before reporting OOM --------------------
# The test fills an exclusive arena to the last slice.
run_case "generic path reclaims before null" \
  "crates/rs_alloc/src/pages.rs" \
  's/        \/\/ Out of memory: collect and try once more\.\n        theap_collect\(theap, true\);\n/        \/\/ Out of memory: collect and try once more.\n/' \
  "--test heaps generic_path_reclaims"

# A moving realloc copies the whole of the smaller of the two sizes.
run_case "a moving realloc keeps every byte" \
  "crates/rs_alloc/src/alloc.rs" \
  's/ptr::copy_nonoverlapping\(b\.as_ptr\(\), newp, copy\)/ptr::copy_nonoverlapping(b.as_ptr(), newp, copy.saturating_sub(1))/' \
  "--test alloc_core realloc_keeps_every_byte"

# --- an explicit thread_done followed by thread exit frees the theap once ----
# `mi_thread_done` leaves the empty theap as the thread's main theap. Left
# pointing at the freed one, the thread's next allocation and its exit use
# freed memory.
run_case "thread exit after an explicit thread_done releases the theap once" \
  "crates/rs_alloc/src/theap.rs" \
  's/    theap_tls::set\(theap_empty\(\)\);\n    theap_tls::set_main\(theap_empty\(\)\);\n    theap_take_memory\(main\)/    theap_tls::set(theap_empty());\n    theap_take_memory(main)/' \
  "--test thread_done"

# --- thread and heap teardown in upstream's form -----------------------------
run_case "thread_done abandons the main theap's pages" \
  "crates/rs_alloc/src/theap.rs" \
  's/    released_clear\(main\);\n    super::pages::theap_abandon_owned_pages\(main\);\n/    released_clear(main);\n/' \
  "--test teardown thread_done_abandons"

run_case "a freed theap abandons its pages" \
  "crates/rs_alloc/src/theap.rs" \
  's/        super::pages::theap_abandon_owned_pages\(theap\);\n        thread_unlink\(theap\);/        thread_unlink(theap);/' \
  "--test teardown thread_done_abandons"

run_case "the main heap has no handle to delete" \
  "crates/rs_alloc/src/heap.rs" \
  's/        if heap\.is_main\(\) \{\n            crate::options::warning_message/        if false \&\& heap.is_main() {\n            crate::options::warning_message/' \
  "--test teardown the_main_heap_is_never_deleted"

run_case "thread_done on the main thread abandons its pages" \
  "crates/rs_alloc/src/theap.rs" \
  's/    released_clear\(main\);\n    super::pages::theap_abandon_owned_pages\(main\);\n/    released_clear(main);\n/' \
  "--test main_thread_done"

run_case "a thread joins a subprocess at its first allocation" \
  "crates/rs_alloc/src/subproc.rs" \
  's/    thread_init_with_heap\(subproc\.heap_main\(\)\)\.is_some\(\)/    thread_init_with_heap(subproc_main().heap_main()).is_some()/' \
  "--test teardown a_thread_joins"

# --- thread teardown keeps a handle's pinned theap ---------------------------
# Freed at teardown, the theap of a Rust heap handle is used afterwards by
# the handle: freed memory.
run_case "thread teardown keeps a handle's pinned theap" \
  "crates/rs_alloc/src/theap.rs" \
  's/        if t\.pinned\.get\(\) \{\n            super::pages::theap_abandon_owned_pages\(t\);/        if false \&\& t.pinned.get() {\n            super::pages::theap_abandon_owned_pages(t);/' \
  "--test teardown a_handle_theap_outlives_the_teardown"

# The over-allocated block is zeroed whole, before the aligned position is
# chosen in it. Left out, a block that was used before comes back dirty.
run_case "zalloc_aligned_at zeroes the over-allocated block" \
  "crates/rs_alloc/src/alloc_aligned.rs" \
  's/match theap_malloc_zero_page\(theap, oversize, zero, 0\)/match theap_malloc_zero_page(theap, oversize, false, 0)/' \
  "--test alloc_core zalloc_aligned_at_short_tail"

# --- mi_heap_contains names the heap ------------------------------------------
# Any page of the allocator would do without the heap's comparison.
run_case "heap_contains is the heap's own pages" \
  "crates/rs_alloc/src/heap.rs" \
  's/\.is_some_and\(\|h\| core::ptr::eq\(h\.as_ptr\(\), heap\)\)/.is_some_and(|h| !h.as_ptr().is_null())/' \
  "--test alloc_core heap_contains_follows_upstream"

# Without the reseed, a forked child continues its parent's key stream.
run_case "a forked child reseeds each theap's CSPRNG" \
  "crates/rs_alloc/src/theap.rs" \
  's/\n            r\.init_in_fork_child\(\);//' \
  "--test fork a_child_draws" "" "-p rs_alloc --features secure"

# A visitor may free and collect: the walk must not read the page it saved
# as next once the visitor freed it.
run_case "a block visitor may release the next page" \
  "crates/rs_alloc/src/visit.rs" \
  's/page = next\.and_then\(\|n\| n\.live_page\(\)\);/page = next.map(|n| unsafe { \&*n.page });/' \
  "--test visitor_frees"

# A production `unsafe fn` turned into an `unsafe {}` block keeps the line
# total; the per-(file, form) ratchet must still see the new block.
run_script_case "the unsafe census holds each file and form" \
  "crates/rs_alloc/src/free.rs" \
  's/^pub unsafe fn ufree\(/pub fn ufree(/m; s/\z/const _: () = unsafe { () };\n/' \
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
