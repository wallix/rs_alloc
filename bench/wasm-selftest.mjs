// Run the allocator's self-test inside a real WebAssembly VM (Node).
//
// `cargo test` cannot execute wasm32-unknown-unknown, so this instantiates the
// cdylib and calls its `rs_selftest` export. Exit code 0 = pass.
//
// Usage: node bench/wasm-selftest.mjs <path-to.wasm>
import { readFile } from "node:fs/promises";
import process from "node:process";

const ERRORS = {
  1: "malloc returned null",
  2: "small-block pattern mismatch (blocks overlap or were clobbered)",
  3: "usable_size smaller than the requested size",
  4: "zalloc returned non-zero bytes",
  5: "realloc returned null",
  6: "realloc lost the preserved prefix",
  7: "large allocation returned null",
  8: "large-block pattern mismatch",
  9: "churn allocation returned null (page recycling failed)",
  10: "block was not word-aligned",
  11: "steady-state allocation returned null",
  12: "steady-state cycles GREW linear memory - arena slices not recycled",
  13: "aligned allocation misaligned or too small",
  14: "steady-state cycle got another block than the first cycle's - arena slices not recycled",
};

const path = process.argv[2];
if (!path) {
  console.error("usage: node wasm-selftest.mjs <path-to.wasm>");
  process.exit(2);
}

const bytes = await readFile(path);
const module = await WebAssembly.compile(bytes);

const needed = WebAssembly.Module.imports(module);
if (needed.length > 0) {
  console.log(`note: module declares ${needed.length} import(s):`);
  for (const i of needed) console.log(`  ${i.module}.${i.name} (${i.kind})`);
}

// Supply stubs for whatever the module asks for, so a stray std import cannot
// stop us from exercising the allocator itself.
const imports = {};
for (const i of needed) {
  imports[i.module] ??= {};
  imports[i.module][i.name] =
    i.kind === "function"
      ? () => {
          throw new Error(`unexpected host call: ${i.module}.${i.name}`);
        }
      : i.kind === "memory"
        ? new WebAssembly.Memory({ initial: 1 })
        : 0;
}

const instance = await WebAssembly.instantiate(module, imports);
const { rs_selftest, rs_memory_bytes } = instance.exports;

if (typeof rs_selftest !== "function") {
  console.error("FAIL: module does not export rs_selftest");
  process.exit(2);
}

const before = rs_memory_bytes ? rs_memory_bytes() >>> 0 : 0;
const t0 = process.hrtime.bigint();
const rc = rs_selftest();
const t1 = process.hrtime.bigint();
const after = rs_memory_bytes ? rs_memory_bytes() >>> 0 : 0;

const mib = (n) => (n / (1024 * 1024)).toFixed(2);
console.log(`linear memory: ${mib(before)} MiB -> ${mib(after)} MiB`);
console.log(`selftest ran in ${Number(t1 - t0) / 1e6} ms`);

// Set exitCode rather than calling process.exit(): forcing exit while stdout
// still has buffered writes trips a libuv assertion on Windows, which looks
// like a crash AFTER the test has passed.
if (rc === 0) {
  console.log("WASM SELFTEST PASSED");
  process.exitCode = 0;
} else {
  console.error(`WASM SELFTEST FAILED: code ${rc} - ${ERRORS[rc] ?? "unknown"}`);
  process.exitCode = 1;
}

// ---------------------------------------------------------------------------
// Waste gate: marginal linear memory per live block, measured with a FRESH
// INSTANCE per data point — with a shared instance every row after the first
// is served from recycled memory and reads zero. Each point holds lo blocks
// in one instance and hi in another and divides the difference by hi - lo.
//
// Bounds are upstream v3's sizing on the wasm geometry, not aspirations.
// Linear memory is committed as it is reserved, and the core reserves an
// arena whole: `arena_reserve` / 4 (32 MiB), or, for a larger request,
// the request plus one bitmap chunk for the arena's info, in whole chunks
// (`_mi_arena_reserve`; a chunk is 256 slices of 64 KiB, 16 MiB). A
// request of more than a chunk takes whole free chunks, so the chunk that
// holds the info serves smaller blocks only. A huge block is a page of
// `_mi_os_good_alloc_size(size)` (1 MiB granule from 8 MiB, 4 MiB from
// 32 MiB) plus a slice. So: blocks up to 2 MiB pack in the first arena;
// two 8 or 15 MiB blocks share a 32 MiB arena; a 16 to 31 MiB block costs a
// 48 MiB arena (2 chunks and the info chunk), whose info chunk also holds
// a second block of up to about 15 MiB; 32 and 33 MiB (a 36 MiB block)
// cost 64 MiB, 48 MiB costs 80. The single huge rows hold at most 5 blocks:
// from the eighth arena on, each new one is twice as large.
if (rc === 0) {
  const MIB = 1024 * 1024;
  const inst = async () => (await WebAssembly.instantiate(module, imports)).exports;
  const single = async (bytes, lo, hi) => {
    const a = (await inst()).rs_hold(bytes, lo) >>> 0;
    const b = (await inst()).rs_hold(bytes, hi) >>> 0;
    return (b - a) / (hi - lo);
  };
  const mix = async (x, y, lo, hi) => {
    const a = (await inst()).rs_hold_mix(x, y, lo) >>> 0;
    const b = (await inst()).rs_hold_mix(x, y, hi) >>> 0;
    return (b - a) / (hi - lo);
  };

  const rows = [
    ["1 MiB single (packs in an arena)",      () => single(1 * MIB, 1, 9),                      2 * MIB],
    ["2 MiB single (packs in an arena)",      () => single(2 * MIB, 1, 9),                      5 * MIB],
    ["8 MiB single (2 per 32 MiB arena)",     () => single(8 * MIB, 1, 5),                     16 * MIB],
    ["15 MiB single (2 per 32 MiB arena)",    () => single(15 * MIB, 1, 5),                    16 * MIB],
    ["16 MiB - 128 KiB single (a 16 MiB block)", () => single(16 * MIB - 128 * 1024, 1, 5),    48 * MIB],
    ["20 MiB single (a 48 MiB arena)",        () => single(20 * MIB, 1, 5),                    48 * MIB],
    ["20 MiB + 11.875 MiB pair (one arena)",  () => mix(20 * MIB, 190 * 65536, 1, 5),          48 * MIB],
    ["25.1 MiB + 6 MiB pair (one arena)",     () => mix(402 * 65536, 6 * MIB, 1, 5),           48 * MIB],
    ["33 MiB single (a 36 MiB block)",        () => single(33 * MIB, 1, 3),                    64 * MIB],
    ["32 MiB exact",                          () => single(32 * MIB, 1, 3),                    64 * MIB],
    ["48 MiB frame (12 MP RGBA)",             () => single(48 * MIB, 1, 3),                    80 * MIB],
  ];

  let wasteFailed = false;
  console.log("--- waste gate (marginal linear memory per block/pair) ---");
  for (const [label, run, bound] of rows) {
    const m = await run();
    const ok = m <= bound;
    if (!ok) wasteFailed = true;
    console.log(
      `${ok ? "PASS" : "FAIL"}  ${label}: ${(m / MIB).toFixed(2)} MiB (bound ${(bound / MIB).toFixed(0)} MiB)`,
    );
  }
  if (wasteFailed) {
    console.error("WASTE GATE FAILED: a marginal cost exceeded its geometric bound");
    process.exitCode = 1;
  } else {
    console.log("WASTE GATE PASSED");
  }
}
