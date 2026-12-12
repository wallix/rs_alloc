#!/usr/bin/env bash
# The Rust GlobalAlloc workloads (bench/rust-globalalloc). Linux/WSL.
#
# usage: bench/rust-globalalloc.sh [n]        Ir per n steps, rs_alloc only
#        bench/rust-globalalloc.sh perf [n]   rs_alloc against upstream C
#
# Ir mode: whole-program Ir per `n` steps by the two-point estimator
# Ir(2n) - Ir(n), under callgrind, plus .text size. Read WHOLE-program Ir
# here, not an allocator-only filter: with the GlobalAlloc methods inline,
# rustc places the allocator fast paths inside the program's own functions,
# where a per-file filter cannot see them.
#
# perf mode: the same binaries built twice, once with rs_alloc and once with
# `--features upstream`, which links the oracle's mimalloc statically (gcc
# -O3, initial-exec TLS, relaxed to local-exec by the link) behind the
# `mi_*_aligned` GlobalAlloc of the `mimalloc` crate. Both are executables,
# so both get local-exec TLS. `perf stat` user-space counters, taskset to
# CPU (default 8), arms interleaved, median and half-range over N runs.
#   N=7 CPU=8 SECURE=1 (rs_alloc `secure` against MI_SECURE=4)
#
# The workloads print a checksum; it must match between the arms.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
mode=ir
if [ "${1:-}" = perf ]; then mode=perf; shift; fi
n=${1:-20000}
tgt=${CARGO_TARGET_DIR:-$root/target/rust-globalalloc}
manifest="$root/bench/rust-globalalloc/Cargo.toml"

if [ "$mode" = ir ]; then
  CARGO_TARGET_DIR=$tgt cargo build --release -q --manifest-path "$manifest"
  for b in maps maps_hash maps_str trees threads overaligned vec_global vec_direct vec_heap; do
    bin=$tgt/release/$b
    ir() { local o; o=$(mktemp); valgrind --tool=callgrind --callgrind-out-file="$o" --cache-sim=no --branch-sim=no "$bin" "$1" >/dev/null 2>&1; grep -m1 '^summary:' "$o" | awk '{print $2}'; rm -f "$o"; }
    a=$(ir "$n"); c=$(ir $((n * 2)))
    printf '%-6s Ir/%d steps %12d   text %8d   checksum %s\n' "$b" "$n" $((c - a)) \
      "$(size -A "$bin" | awk '$1==".text"{print $2}')" "$("$bin" "$n")"
  done
  exit 0
fi

feat=() updef=() sfx=""
if [ "${SECURE:-0}" != 0 ]; then feat=(--features secure) updef=(-DMI_SECURE=4) sfx=-secure; fi
mi="$root/oracle/mimalloc-v3"
up="$tgt/up$sfx"
mkdir -p "$up"
gcc -O3 -DNDEBUG -std=gnu11 -fPIC -ftls-model=initial-exec -fvisibility=hidden \
  -Wno-unknown-pragmas -g "${updef[@]}" -I"$mi/include" -c "$mi/src/static.c" -o "$up/static.o"
rm -f "$up/libmimalloc.a"; ar rcs "$up/libmimalloc.a" "$up/static.o"
CARGO_TARGET_DIR=$tgt/rs$sfx cargo build --release -q --manifest-path "$manifest" "${feat[@]}"
UP_STATIC_DIR=$up CARGO_TARGET_DIR=$tgt/up$sfx/cargo cargo build --release -q \
  --manifest-path "$manifest" --features upstream "${feat[@]}"

RS="$tgt/rs$sfx/release" UP="$tgt/up$sfx/cargo/release" STEPS=$n N=${N:-7} CPU=${CPU:-8} \
exec python3 - <<'PY'
import os, subprocess, statistics, tempfile
RS, UP, n, N, CPU = os.environ["RS"], os.environ["UP"], os.environ["STEPS"], int(os.environ["N"]), os.environ["CPU"]
EV = "instructions:u,cycles:u,branches:u,branch-misses:u,L1-dcache-load-misses:u,cache-misses:u,task-clock"
def run(path):
    with tempfile.NamedTemporaryFile("r") as f:
        p = subprocess.run(["taskset", "-c", CPU, "perf", "stat", "-x", ",", "-o", f.name, "-e", EV, path, n],
                           capture_output=True, text=True, check=True)
        r = {}
        for l in f.read().splitlines():
            c = l.split(",")
            if len(c) > 2 and c[0].replace(".", "").isdigit():
                r[c[2].split(":")[0]] = float(c[0])
        return p.stdout.strip(), r
med = statistics.median
sp = lambda v: 100 * (max(v) - min(v)) / 2 / med(v)
print(f"# steps={n} N={N} cpu={CPU}; counters in millions; x = rs/up")
print(f"{'bin':<12}{'arm':<4}{'insn':>9}{'+-%':>6}{'cyc':>9}{'+-%':>6}{'br-miss':>9}{'L1d-miss':>9}{'LLC-miss':>9}{'ms':>8}{'insn x':>8}{'cyc x':>8}{'ms x':>8}")
for b in ["maps", "maps_hash", "maps_str", "trees", "threads", "overaligned", "vec_global"]:
    d = {"rs": [], "up": []}
    sums = set()
    for i in range(N):
        for a in (["rs", "up"] if i % 2 == 0 else ["up", "rs"]):
            out, r = run(os.path.join(RS if a == "rs" else UP, b))
            sums.add(out); d[a].append(r)
    m = {a: {k: med([r[k] for r in d[a]]) for k in d[a][0]} for a in d}
    for a in ("rs", "up"):
        x = m[a]; u = m["up"]
        rat = (lambda k: f"{x[k] / u[k]:8.3f}") if a == "rs" else (lambda k: f"{'':>8}")
        print(f"{b:<12}{a:<4}{x['instructions']/1e6:9.1f}{sp([r['instructions'] for r in d[a]]):6.1f}"
              f"{x['cycles']/1e6:9.1f}{sp([r['cycles'] for r in d[a]]):6.1f}{x['branch-misses']/1e6:9.2f}"
              f"{x['L1-dcache-load-misses']/1e6:9.2f}{x['cache-misses']/1e6:9.2f}{x['task-clock']:8.1f}"
              f"{rat('instructions')}{rat('cycles')}{rat('task-clock')}")
    if len(sums) != 1:
        print(f"# {b}: CHECKSUM MISMATCH {sums}")
PY
