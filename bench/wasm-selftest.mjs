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
  12: "steady-state cycles GREW linear memory - segment/huge recycling failed (the v1.1.4 wasm leak)",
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
// Bounds are upstream's sizing on the 32-bit geometry (4 MiB segments of
// 32 KiB slices), not aspirations. A large or huge block is
// `_mi_os_good_alloc_size(size)` long (a 64 KiB granule from 512 KiB, 256 KiB
// from 2 MiB, 1 MiB from 8 MiB, 4 MiB from 32 MiB). Up to 2 MiB
// (`MI_LARGE_OBJ_SIZE_MAX`, half a segment) it is a span of a segment, in
// whole medium pages (8 slices): three 1 MiB blocks (32 slices) pack in the
// 127 slices of a segment, one 2 MiB block (64) does. Above 2 MiB it is huge
// and has a reservation of its own, of one header slice plus the block in
// whole wasm pages: 20 MiB costs 20.06 MiB and shares nothing, and 33 MiB
// costs 36.06 MiB.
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
    ["1 MiB single (packs 3/segment)",        () => single(1 * MIB, 1, 9),                      2 * MIB],
    ["2 MiB single (a span, 1/segment)",      () => single(2 * MIB, 1, 9),                      5 * MIB],
    ["8 MiB single (huge)",                   () => single(8 * MIB, 1, 9),                      9 * MIB],
    ["15 MiB single (huge)",                  () => single(15 * MIB, 1, 9),                    16 * MIB],
    ["16 MiB - 128 KiB single (a 16 MiB block)", () => single(16 * MIB - 128 * 1024, 1, 9),    17 * MIB],
    ["20 MiB single (huge)",                  () => single(20 * MIB, 1, 9),                    21 * MIB],
    ["20 MiB + 11.875 MiB pair",              () => mix(20 * MIB, 190 * 65536, 1, 5),          33 * MIB],
    ["25.1 MiB + 6 MiB pair",                 () => mix(402 * 65536, 6 * MIB, 1, 5),           33 * MIB],
    // A huge block reserves the page round of header + block, not a whole
    // number of segments, and every freed page is serviceable again. The
    // bounds allow the header slice and a page of rounding.
    ["33 MiB single (a 36 MiB block)",        () => single(33 * MIB, 1, 3),                    37 * MIB],
    ["32 MiB exact",                          () => single(32 * MIB, 1, 3),                    33 * MIB],
    ["48 MiB frame (12 MP RGBA)",             () => single(48 * MIB, 1, 3),                    49 * MIB],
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
    console.error("WASTE GATE FAILED: a marginal cost exceeded its geometric bound (the segment tax)");
    process.exitCode = 1;
  } else {
    console.log("WASTE GATE PASSED");
  }
}
