# Instructions per operation: rs_alloc, mimalloc 2.4.5 and v3.7.2

The phase 1 baseline of `docs/v3-migration.md`: what the v3 core is measured
against. `bench/opscan.sh` under callgrind, `Ir(2N) - Ir(N)` over `N`, so
startup and warmup cancel; one binary (`bench/opscan.c`), only
`LD_PRELOAD` differs. rs_alloc is `rs_alloc-override` (`--features
rs_alloc-ffi/secure` for `secure`); the C arms are `oracle/build.sh`'s
`mi`, `smi`, `mi3` and `smi3`, all `-O2`, initial-exec TLS, no
`-march`, v3 with `MI_PROFILE=OFF`. x86-64 Linux, glibc.

Each op is one allocation and its free (`realloc`: a grow chain; `usable`:
`malloc_usable_size` alone).

### Default

| op | rs_alloc | 2.4.5 C | v3.7.2 C | rs / v3 |
|---|---:|---:|---:|---:|
| small | 116.3 | 108.4 | 54.3 | 2.14 |
| small_touch | 122.3 | 114.4 | 60.3 | 2.03 |
| med | 122.4 | 120.4 | 59.2 | 2.07 |
| big | 211.0 | 225.0 | 196.1 | 1.08 |
| large | 211.0 | 224.9 | 290.0 | 0.73 |
| huge | 52048.5 | 53114.6 | 7674.1 | 6.78 |
| calloc | 156.6 | 156.4 | 100.1 | 1.56 |
| batch_lifo | 88.1 | 58.8 | 59.5 | 1.48 |
| batch_fifo | 87.1 | 57.8 | 58.5 | 1.49 |
| realloc | 469.5 | 487.5 | 390.3 | 1.20 |
| aligned | 161.4 | 183.9 | 96.5 | 1.67 |
| usable | 20.0 | 25.0 | 60.0 | 0.33 |
| mixed | 170.2 | 158.4 | 125.3 | 1.36 |

### `secure` (C: `MI_SECURE=ON`, level 4)

| op | rs_alloc | 2.4.5 C | v3.7.2 C | rs / v3 |
|---|---:|---:|---:|---:|
| small | 271.0 | 344.0 | 206.3 | 1.31 |
| small_touch | 277.1 | 340.0 | 214.3 | 1.29 |
| med | 242.6 | 401.3 | 258.6 | 0.94 |
| big | 364.7 | 526.4 | 504.4 | 0.72 |
| large | 62766.0 | 62228.2 | 625.7 | 100.31 |
| huge | 62599.2 | 62370.2 | 8961.6 | 6.99 |
| calloc | 287.6 | 467.3 | 299.6 | 0.96 |
| batch_lifo | 241.9 | 296.2 | 220.6 | 1.10 |
| batch_fifo | 240.9 | 295.2 | 221.0 | 1.09 |
| realloc | 888.7 | 1451.9 | 1166.3 | 0.76 |
| aligned | 266.5 | 483.7 | 300.2 | 0.89 |
| usable | 35.0 | 68.0 | 107.0 | 0.33 |
| mixed | 315.7 | 446.2 | 415.3 | 0.76 |

## Reading

- v3 halves the small-object round trip (`small`, `med`: about 55
  instructions against 110-120). The fast-path budget of the migration is
  therefore v3 C, not the current Rust core.
- `huge`, and `large` under `secure`: tens of thousands of instructions per
  round trip in 2.4.5 and rs_alloc, which reach the OS each time; v3 stays
  in user space (7x and 100x cheaper).
- `usable` is the one operation where v3 C costs more than 2.4.5: v3's
  `mi_usable_size` resolves the page through its metadata lookup.
- `batch_*` (a burst of allocations freed together): v3 equals 2.4.5;
  rs_alloc is 1.5x behind both.

## Phase 4: the v3 core's small round trip

`bench/v3-roundtrip.sh`: `malloc(size)` then `free`, in a loop, through
`rs_alloc::tooling::mimalloc` and through upstream
v3.7.2 built in (`src/static.c`, `-O2`); both static executables
(local-exec TLS), callgrind, `Ir(2N) - Ir(N)` over `N`. Unlike the table
above, no `LD_PRELOAD` and no `malloc` symbol layer.

| size | rs_alloc v3 | v3.7.2 C | rs / C |
|---|---:|---:|---:|
| 32 | 48.7 | 50.6 | 0.96 |
| 512 | 59.8 | 59.9 | 1.00 |
| 32, `secure` (C: `MI_SECURE=4`) | 117.7 | 233.7 | 0.50 |

- At or below C: the direct-table pop and the local push inline into the
  call sites; the free's thread test is one load and one xor
  (`thread_id() ^ xthread_id`), as upstream.
- A page emptied again while retired is not re-retired: without that test
  the round trip, which empties its page each time, cost 60.6.
- `secure`: rs_alloc does not yet pad blocks, check the padding, or hold
  freed blocks back (phase 6); the C arm does all three.

## Phase 5: remote free and abandonment

The same round trip once the free dispatches frees from other threads and
abandoned pages (`free_block_mt`) and pages carry their heap:

| size | rs_alloc v3 | v3.7.2 C | rs / C |
|---|---:|---:|---:|
| 32 | 48.5 | 50.6 | 0.96 |
| 512 | 57.2 | 59.9 | 0.95 |
| 32, `secure` (C: `MI_SECURE=4`) | 118.5 | 232.4 | 0.51 |

- The local free is unchanged: the new paths sit behind the same
  `thread_id() ^ xthread_id` test, out of line.
- `theap_malloc_zero` keeps its fast path apart from the generic path's
  `Option<(*mut u8, &Page)>`: through it, the pop tested the page for
  null again (50.5 at size 32).
- No remote-free count yet: a cross-thread round trip under callgrind
  measures the scheduler as much as the free.

## Phase 6a: feature parity

The same round trip with the v3 core complete (`secure` at `MI_SECURE=4`,
guarded sampling, statistics, subprocesses):

| size | rs_alloc v3 | v3.7.2 C | rs / C |
|---|---:|---:|---:|
| 32 | 48.5 | 50.7 | 0.96 |
| 512 | 57.0 | 59.9 | 0.95 |
| 32, `secure` (C: `MI_SECURE=4`) | 171.5 | 233.5 | 0.73 |
| 512, `secure` (C: `MI_SECURE=4`) | 207.9 | 342.7 | 0.61 |
| 32, `guarded` (C: `MI_GUARDED=1`) | 51.7 | 50.7 | 1.02 |
| 512, `guarded` (C: `MI_GUARDED=1`) | 62.6 | 61.2 | 1.02 |

- `secure` now pads and checks every block, zeroes it on free, delays its
  reuse and holds some back, as the C arm does; both arms vary by a few
  instructions from run to run (randomized extension and hold-back).
- 512 drops by 0.2: the generic fallback is out of line
  (`mi_malloc_generic_fallback`).
- `guarded` counts allocations per page for its sample countdown (as
  upstream's `xused`), at a rate of 0: no block is sampled. The budget
  does not cover it.

## Phase 6b Switch

### C ABI and preload

Measured on Linux x86-64 (Intel Xeon, glibc). `bench/opscan.sh` uses
Callgrind’s two-point estimator above. The Rust arm uses the initial-exec
artifact from `task build:preload` and the same build with
`--features rs_alloc-ffi/secure`. Set `RS_OVERRIDE_LIB` to the artifact
and `MI_ORACLE_LIB` to the matching v3.7.2 `mi` or `smi` library from
`oracle/build.sh`. This replaces the two-pin comparison for future runs.

The `mi_*` rows call the exports by address, resolved once outside the
loop. The heap rows create a heap once. Each allocation includes its
`mi_free`. The resize chain grows 64 → 128 → 512 bytes. The size query
runs on a live block. Other rows go through the interposed libc symbols.
Compare across a row, since the calling sequences differ.

| Ir/op | Rust | C | Rust secure | C secure |
|---|---:|---:|---:|---:|
| `mi_malloc` | 50.29 | 52.31 | 183.80 | 207.25 |
| `mi_zalloc` | 65.30 | 70.35 | 199.34 | 210.57 |
| `mi_heap_malloc` | 56.37 | 57.35 | 189.21 | 210.63 |
| `mi_heap_zalloc` | 72.39 | 74.29 | 204.80 | 216.02 |
| `mi_calloc` | 72.21 | 82.46 | 211.89 | 224.61 |
| `mi_realloc` | 270.26 | 386.47 | 770.22 | 1144.77 |
| `mi_usable_size` | 31.00 | 32.00 | 69.00 | 79.00 |
| `small` | 52.29 | 54.31 | 186.27 | 208.85 |
| `small_touch` | 58.29 | 60.34 | 189.73 | 213.72 |
| `med` | 56.97 | 59.09 | 211.34 | 260.05 |
| `big` | 196.69 | 196.07 | 451.10 | 500.70 |
| `large` | 268.65 | 289.98 | 507.71 | 627.62 |
| `huge` | 3405.08 | 7674.10 | 4662.08 | 8961.60 |
| `calloc` | 92.23 | 100.09 | 246.52 | 277.79 |
| `batch_lifo` | 57.32 | 59.50 | 200.85 | 220.90 |
| `batch_fifo` | 56.30 | 58.48 | 201.29 | 221.00 |
| `realloc` | 274.26 | 390.49 | 784.50 | 1158.00 |
| `aligned` | 118.00 | 96.75 | 284.42 | 304.75 |
| `usable` | 33.00 | 60.00 | 71.00 | 107.00 |
| `mixed` | 116.79 | 125.30 | 352.29 | 413.41 |

The default C entries and the sampled heap entries fit the C budget.
The generic allocation returns a pointer to its direct caller. Local
free defers page-release bookkeeping to an out-of-line path. Explicit
heap allocations reuse a thread-local theap after matching both the
heap address and its cookie. Unalignment uses a mask for power-of-two
size classes. The other preload workloads still show a small excess at
4 KiB and a larger one for `aligned`. Both are outside the named
default fast paths.

### Rust entry

`bench/v3-roundtrip.sh` measures the core. Add `--global` for
`std::alloc` with `RsAlloc` as the global allocator. The caller validates
a nonzero size and word alignment once outside the loop. Each iteration
obscures the size and pointer from the optimizer, checks allocation
success and frees the block. `--zeroed` requests zeroed memory and
`--grow` doubles the size once. The static C twin uses the corresponding
`mi_*` entry. The compiler can inline the Rust entry points.

| Static round trip | Core | GlobalAlloc | C |
|---|---:|---:|---:|
| 32 B, no LTO | 42.6 | 45.6 | 50.6–50.7 |
| 512 B, no LTO | 52.3 | 55.3 | 59.9 |
| 32 B zeroed, no LTO | 60.6 | 61.6 | 68.6–68.7 |
| 32 → 64 B, no LTO | 144.8 | 157.8 | 201.8–201.9 |
| 32 B, fat LTO | 42.6 | 40.5 | 50.6–50.7 |
| 512 B, fat LTO | 52.0 | 49.9 | 59.9 |
| 32 B secure, fat LTO | 158.0 | 187.6 | 233.0–234.0 |
| 512 B secure, fat LTO | 214.8 | 224.8 | 310.7–326.2 |
| 32 B, ThinLTO | 42.6 | 40.6 | 50.7 |
| 512 B, ThinLTO | 52.3 | 50.2 | 59.9 |
| 32 B zeroed, ThinLTO | 60.6 | 58.6 | 68.6–68.7 |
| 32 → 64 B, ThinLTO | 144.8 | 144.8 | 201.9–202.0 |
| 32 B secure, ThinLTO | 159.9 | 190.6 | 231.6–233.2 |

The workspace release profile uses ThinLTO. Reproduce it in the standalone
benchmark with `CARGO_PROFILE_RELEASE_LTO=thin`. Use `fat` for full LTO
or omit the variable for the benchmark crate’s default. With ThinLTO
the default Rust entry adds no instructions to the core in these tests.
Without LTO it adds 1–13 instructions, although all four operations still
cost less than C. Secure figures vary with randomized page extension and
reuse. The C range spans the runs paired with the two Rust arms.

The static lookup probes in `bench/v3-lookup-asm.sh` count 12 instructions
for both native lookups and 15 Rust versus 16 C for the checked lookup.
With `--secure`, both probes use the checked path.

### Memory baselines

`bench/rss.sh` with the initial-exec library, 11 runs per arm and a pinned
Perl hash seed, gives these peak resident sizes. Reclaim now operates on
abandoned pages of the same heap. Unix and Windows use the upstream
1000 ms purge delay, so retain the 10 ms setting as a separate comparison.

| Arm | Median MiB | Min–max MiB |
|---|---:|---:|
| Rust default A | 64.4 | 63.6–64.5 |
| Rust default B | 64.1 | 63.3–64.5 |
| v3.7.2 C | 63.9 | 63.2–64.0 |
| glibc | 52.3 | 51.9–52.4 |
| Rust with 10 ms purge | 53.1 | 52.4–53.3 |

The default difference from C is smaller than the 1.2 MiB spread in
the repeated Rust measurement. Use this range as a noise floor, with
the churn and abandonment tests checking reuse independently.

`task wasm:size` measures 154,162 raw bytes, 50,801 gzipped. The baseline
falls from 53,164 to 50,801 after the switch to one core and the changes
to allocation and free. Keep the 3% limit (52,325 bytes). Linear memory
has a separate geometric bound. The wasm backend reserves whole arenas
in 16 MiB chunks with space for metadata. The waste gate in
`bench/wasm-selftest.mjs` allows 48 MiB for a 20 MiB block and 64 MiB
for a 33 MiB block. Repeated allocation and free must stop growing the
memory after warmup.
