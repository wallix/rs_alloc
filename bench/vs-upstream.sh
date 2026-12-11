#!/usr/bin/env bash
# rs_alloc against upstream C mimalloc at the oracle pin, under LD_PRELOAD.
#
# Both arms are a malloc-override shared object preloaded into the same
# workload binary, so the caller code is identical and only the allocator
# differs. Counters are user-space `perf stat` events, pinned with taskset,
# arms interleaved (ABBA), medians over N runs. Peak RSS comes from a separate
# run without perf (wait4 ru_maxrss).
#
# usage: bench/vs-upstream.sh [build|run|all] [workload-regex]
#
#   N=7          repetitions per arm
#   AUX=2        of which this many also get the second counter pass and the RSS run
#   CPUS=8-11    taskset list; the thread count of threaded workloads is its size
#   SECURE=1     measure `--features secure` against MI_SECURE=4 instead. That
#                upstream build has MI_PADDING on (a canary per block, checked
#                on free), which rs_alloc does not implement.
#   SECURE=nopad the same against MI_SECURE=4 with MI_PADDING=0
#   OUT=dir      build and result directory (default target/vs-upstream)
#   RS_LIB, UP_LIB   use these shared objects in place of the built ones
#
# The rs_alloc arm built here is a stable general-dynamic build: every
# malloc and free reaches the heap through __tls_get_addr. The artifact to
# compare is the initial-exec .so of `task build:preload`; pass it, by
# absolute path, as
#   RS_LIB="$PWD/target/preload-ie/dist/librs_alloc_override.so"
# (with SECURE=1, an IE build of the same command with
# `--features rs_alloc/secure`). The script prints the RS_LIB it measured.
#
# Needs: gcc, g++, cargo, python3, perf (perf_event_paranoid <= 2), taskset and
# the oracle/mimalloc and corpus/mimalloc-bench submodules.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
out="${OUT:-$root/target/vs-upstream}"
bin="$out/bin"
mode="${1:-all}"
filter="${2:-.}"
mi="$root/oracle/mimalloc"
mb="$root/corpus/mimalloc-bench/bench"

# Upstream as CMake's Release configuration builds it (no cmake needed).
build_upstream() { # name extra-defines...
    local name="$1"; shift
    local d="$out/up/$name"
    mkdir -p "$d"
    local srcs=(alloc alloc-aligned alloc-posix arena bitmap heap init libc options os page random segment segment-map stats prim/prim)
    local objs=() s
    for s in "${srcs[@]}"; do
        gcc -O3 -DNDEBUG -std=gnu11 -fPIC -fvisibility=hidden -ftls-model=initial-exec \
            -fno-builtin-malloc -Wno-unknown-pragmas -g \
            -DMI_SHARED_LIB -DMI_SHARED_LIB_EXPORT -DMI_MALLOC_OVERRIDE "$@" \
            -I"$mi/include" -c "$mi/src/$s.c" -o "$d/${s//\//_}.o" &
        objs+=("$d/${s//\//_}.o")
    done
    wait
    gcc -shared -o "$d/libmimalloc.so" "${objs[@]}" -lpthread
}

build_workloads() {
    mkdir -p "$bin"
    # Peak RSS and system time of a child. A fork from python would not do:
    # ru_maxrss never drops below the RSS of the process that forked.
    gcc -O2 -x c -o "$bin/rusage" - <<'C'
#include <stdio.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>
int main(int argc, char **argv) {
    struct rusage ru;
    int st;
    pid_t p = fork();
    if (p == 0) { execvp(argv[2], argv + 2); _exit(127); }
    if (p < 0 || wait4(p, &st, 0, &ru) < 0) return 1;
    FILE *f = fopen(argv[1], "w");
    fprintf(f, "%ld %ld\n", ru.ru_maxrss, ru.ru_stime.tv_sec * 1000000L + ru.ru_stime.tv_usec);
    fclose(f);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 1;
}
C
    local w="-w -Wno-implicit-function-declaration -Wno-implicit-int -Wno-int-conversion -Wno-incompatible-pointer-types"
    gcc -O2 -o "$bin/opscan" "$root/bench/opscan.c" -lpthread -ldl
    g++ -O2 -fsized-deallocation -o "$bin/sizedchurn" "$root/bench/sizedchurn.cpp"
    gcc -O2 -o "$bin/churn" "$root/bench/churn.c" -lpthread
    gcc -O2 -o "$bin/rss-threads" "$root/bench/rss-threads.c" -lpthread
    gcc -O2 -o "$bin/light-storm" "$root/bench/light-storm.c" -lpthread
    # Upstream's stress test through malloc/free, as its `test-stress-dynamic`.
    gcc -O2 -DNDEBUG -DUSE_STD_MALLOC -I"$mi/include" -o "$bin/test-stress" "$mi/test/test-stress.c" -lpthread
    [ -d "$mb/cfrac" ] || { echo "corpus/mimalloc-bench is empty; skipping its workloads" >&2; return 0; }
    local cfrac="cfrac pops pconst pio pabs pneg pcmp podd phalf padd psub pmul pdivmod psqrt ppowmod atop ptoa itop utop ptou errorp pfloat pidiv pimod picmp primes pcfrac pgcd"
    # shellcheck disable=SC2086
    (cd "$mb/cfrac" && gcc -O2 -std=gnu89 $w -DNOMEMOPT=1 -o "$bin/cfrac" $(printf '%s.c ' $cfrac) -lm)
    local esp="cofactor cols compl contain cubestr cvrin cvrm cvrmisc cvrout dominate equiv espresso essen exact expand gasp getopt gimpel globals hack indep irred main map matrix mincov opo pair part primes reduce rows set setc sharp sminterf solution sparse unate utility verify"
    # shellcheck disable=SC2086
    (cd "$mb/espresso" && gcc -O2 -std=gnu89 $w -o "$bin/espresso" $(printf '%s.c ' $esp) -lm)
    cp "$mb/espresso/largest.espresso" "$bin/"
    # shellcheck disable=SC2086
    {
        g++ -O2 -w -DCPP=1 -o "$bin/larson" "$mb/larson/larson.cpp" -lpthread
        g++ -O2 -w -DCPP=1 -DSIZED=1 -fsized-deallocation -o "$bin/larson-sized" "$mb/larson/larson.cpp" -lpthread
        g++ -O2 -w -std=c++17 -DBENCH=4 -o "$bin/alloc-test" "$mb/alloc-test/test_common.cpp" "$mb/alloc-test/allocator_tester.cpp" -lpthread
        g++ -O2 -w -o "$bin/cache-scratch" "$mb/cache-scratch/cache-scratch.cpp" -lpthread
        g++ -O2 -w -o "$bin/cache-thrash" "$mb/cache-thrash/cache-thrash.cpp" -lpthread
        gcc -O2 $w -o "$bin/xmalloc-test" "$mb/xmalloc-test/xmalloc-test.c" -lpthread
        g++ -O2 -w -o "$bin/malloc-large" "$mb/malloc-large/malloc-large.cpp" -lpthread
        gcc -O2 $w -o "$bin/mstress" "$mb/mstress/mstress.c" -lpthread
        gcc -O2 $w -fpermissive -I"$mb/rptest" -o "$bin/rptest" "$mb/rptest/rptest.c" "$mb/rptest/thread.c" "$mb/rptest/timer.c" -lpthread -lm
        gcc -O2 $w -o "$bin/glibc-simple" "$mb/glibc-bench/bench-malloc-simple.c" -lpthread
        gcc -O2 $w -o "$bin/glibc-thread" "$mb/glibc-bench/bench-malloc-thread.c" -lpthread
    }
}

build() {
    [ -f "$mi/CMakeLists.txt" ] || { echo "run: git submodule update --init oracle/mimalloc" >&2; exit 1; }
    echo "== upstream mimalloc $(git -C "$mi" rev-parse --short HEAD 2>/dev/null || true)"
    build_upstream mi
    echo "== rs_alloc override"
    CARGO_TARGET_DIR="$out/rs" cargo build --release --locked -q -p rs_alloc-override
    if [ "${SECURE:-0}" != 0 ]; then
        build_upstream smi -DMI_SECURE=4
        build_upstream smi-nopad -DMI_SECURE=4 -DMI_PADDING=0
        CARGO_TARGET_DIR="$out/rs-secure" cargo build --release --locked -q \
            -p rs_alloc-override -p rs_alloc --features rs_alloc/secure
    fi
    echo "== workloads"
    build_workloads
}

case "$mode" in
    build) build; exit 0 ;;
    all) build ;;
    run) ;;
    *) echo "usage: $0 [build|run|all] [workload-regex]" >&2; exit 2 ;;
esac

case "${SECURE:-0}" in
    0) rs="$out/rs" up="$out/up/mi" ;;
    1) rs="$out/rs-secure" up="$out/up/smi" ;;
    nopad) rs="$out/rs-secure" up="$out/up/smi-nopad" ;;
    *) echo "SECURE must be 0, 1 or nopad" >&2; exit 2 ;;
esac
RS_LIB="${RS_LIB:-$rs/release/librs_alloc_override.so}" \
UP_LIB="${UP_LIB:-$up/libmimalloc.so}" \
BIN="$bin" OUT="$out" FILTER="$filter" N="${N:-7}" CPUS="${CPUS:-8-11}" SECURE="${SECURE:-0}" \
exec python3 - <<'PY'
import os, re, subprocess, sys, time, statistics, tempfile

BIN, OUT = os.environ["BIN"], os.environ["OUT"]
N = int(os.environ["N"])
CPUS = os.environ["CPUS"]

def cpu_list(s):
    r = []
    for part in s.split(","):
        a, _, b = part.partition("-")
        r += range(int(a), int(b or a) + 1)
    return r

cpus = cpu_list(CPUS)
T = len(cpus)

arms = [("rs", os.environ["RS_LIB"]), ("up", os.environ["UP_LIB"])]
for _, lib in arms:
    if not os.path.exists(lib):
        sys.exit(f"missing {lib}: run `bench/vs-upstream.sh build` first")

PERL = ("my %h; for my $r (1..4) { for my $i (1..150000) { $h{\"key$r-$i\"} = [ $i, \"v$i\" ]; } }"
        " my $s=0; while (my ($k,$v)=each %h) { $s += $v->[0] } print \"$s\\n\";")

# (name, argv, rate) - `rate` is a regex capturing an operations-per-second
# figure for the time-bounded workloads; their counters are then divided by
# it, so a row reads "per unit of throughput" and the ratio stays comparable.
def b(name, *args):
    return [os.path.join(BIN, name), *map(str, args)]

W = [(f"op:{op}", b("opscan", op, n), None) for op, n in [
        ("small", 40_000_000), ("small_live", 40_000_000), ("small_touch", 40_000_000),
        ("med", 40_000_000), ("med_live", 40_000_000),
        ("big", 20_000_000), ("big_live", 20_000_000), ("large", 2_000_000), ("huge", 500_000),
        ("giant", 20_000),
        ("calloc", 30_000_000), ("calloc_big", 5_000_000),
        ("batch_lifo", 40_000_000), ("batch_fifo", 40_000_000),
        ("calloc_batch", 30_000_000), ("new_batch", 40_000_000),
        ("realloc", 4_000_000), ("realloc_small", 20_000_000),
        ("aligned", 20_000_000), ("aligned_alloc", 20_000_000),
        ("usable", 40_000_000), ("mixed", 20_000_000), ("liveset", 20_000_000),
        ("shbench", 20_000_000), ("xthread", 4_000_000), ("xthread_pc", 4_000_000)]]
W += [
    ("sizedchurn", b("sizedchurn", 20_000_000), None),
    ("churn", b("churn"), None),
    ("rss-threads", b("rss-threads", T, 400), None),
    ("rss-threads-1m", b("rss-threads", T, 100, 1 << 20), None),
    ("light-storm", b("light-storm", T, 2000), None),
    ("test-stress", b("test-stress", T, 50, 20), None),
    ("cfrac", b("cfrac", "17545186520507317056371138836327483792789528"), None),
    ("espresso", b("espresso", os.path.join(BIN, "largest.espresso")), None),
    ("alloc-test1", b("alloc-test", 1), None),
    ("alloc-testN", b("alloc-test", T), None),
    ("cache-scratch1", b("cache-scratch", 1, 1000, 1, 2000000, T), None),
    ("cache-scratchN", b("cache-scratch", T, 1000, 1, 2000000, T), None),
    ("malloc-large", b("malloc-large"), None),
    ("mstress", b("mstress", T, 50, 10), None),
    ("glibc-simple", b("glibc-simple"), None),
    ("glibc-thread", b("glibc-thread", T), r"(\d+) iterations"),
    ("cache-thrash1", b("cache-thrash", 1, 1000, 1, 2000000, T), None),
    ("cache-thrashN", b("cache-thrash", T, 1000, 1, 2000000, T), None),
    ("rptest", b("rptest", T, 0, 1, 2, 500, 1000, 100, 8, 16000), None),
    ("larson", b("larson", 3, 8, 1000, 5000, 100, 4141, T), r"Throughput =\s*(\d+)"),
    ("larson-sized", b("larson-sized", 3, 8, 1000, 5000, 100, 4141, T), r"Throughput =\s*(\d+)"),
    ("xmalloc-test", b("xmalloc-test", "-w", T, "-t", 3, "-s", 64), r"rtime:\s*([\d.]+)"),
    ("perl-hash", ["perl", "-e", PERL], None),
]
flt = re.compile(os.environ["FILTER"])
W = [w for w in W if flt.search(w[0]) and (os.path.exists(w[1][0]) or "/" not in w[1][0])]

# Two passes: some virtual PMUs (KVM, Broadwell host) read cycles as 0 once a
# sixth hardware event is added, and multiplexing would cost precision.
EV = ["instructions:u", "cycles:u", "branches:u", "branch-misses:u", "L1-dcache-load-misses:u"]
EV_AUX = ["cache-misses:u", "dTLB-load-misses:u", "dTLB-store-misses:u"]
SW = ["page-faults", "task-clock", "duration_time"]
AUX_REPS = int(os.environ.get("AUX", "2"))  # repetitions that also get the EV_AUX pass and the RSS run

def pin():
    os.sched_setaffinity(0, cpus)

def run_perf(lib, argv, rate, events):
    with tempfile.NamedTemporaryFile("r", suffix=".perf") as f:
        cmd = ["perf", "stat", "-x", ",", "-o", f.name, "-e", ",".join(events + SW), "--",
               "env", f"LD_PRELOAD={lib}", *argv]
        p = subprocess.run(cmd, preexec_fn=pin, stdin=subprocess.DEVNULL,
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        if p.returncode != 0:
            return None
        r = {}
        for line in f.read().splitlines():
            c = line.split(",")
            if len(c) > 2 and c[0].replace(".", "").isdigit():
                r[c[2].split(":")[0]] = float(c[0])
    r["wall_ms"] = r.pop("duration_time", 0.0) / 1e6
    r["cpu_ms"] = r.pop("task-clock", 0.0)
    if rate:
        m = re.search(rate, p.stdout)
        if not m:
            return None
        ops = float(m.group(1))
        # xmalloc-test reports seconds for a fixed amount of work per second.
        scale = 1.0 / ops if "rtime" not in rate else ops
        r["score"] = ops
        for k in HW:
            if k in r:
                r[k] *= scale * (1e6 if "rtime" not in rate else 1.0)
    return r

def run_rss(lib, argv):
    with tempfile.NamedTemporaryFile("r", suffix=".ru") as f:
        subprocess.run([os.path.join(BIN, "rusage"), f.name, "env", f"LD_PRELOAD={lib}", *argv],
                       preexec_fn=pin, stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        kib, sys_us = map(int, f.read().split())
    return {"rss_mb": kib / 1024.0, "sys_ms": sys_us / 1000.0}

def med(v):
    return statistics.median(v) if v else float("nan")

def spread(v):
    # Half the min-max range over the median, in percent.
    return 100.0 * (max(v) - min(v)) / 2 / med(v) if v and med(v) else float("nan")

stamp = time.strftime("%Y%m%d-%H%M%S")
resdir = os.path.join(OUT, "results")
os.makedirs(resdir, exist_ok=True)
raw = open(os.path.join(resdir, f"{stamp}.tsv"), "w")
HW = [e.split(":")[0] for e in EV + EV_AUX]
cols = HW + ["page-faults", "wall_ms", "cpu_ms", "sys_ms", "rss_mb", "score"]
raw.write("workload\tarm\trep\t" + "\t".join(cols) + "\n")

print(f"# N={N} cpus={CPUS} threads={T} secure={os.environ['SECURE']}")
for a, lib in arms:
    print(f"# {a} = {lib}")
print("# counters in millions (per Mop for larson*, per run-second for xmalloc-test); +-% is half the min-max range")
hdr = (f"{'workload':<16}{'arm':<7}{'insn(M)':>11}{'+-%':>6}{'cyc(M)':>11}{'+-%':>6}{'IPC':>6}"
       f"{'br-miss':>9}{'L1d-miss':>9}{'LLC-miss':>9}{'dTLB-ld':>9}{'pgflt':>8}{'wall ms':>8}{'cpu ms':>8}{'sys ms':>7}{'RSS MB':>8}"
       f"{'insn x':>8}{'cyc x':>8}{'cpu x':>8}{'RSS x':>8}")
print(hdr)
summary = []
for name, argv, rate in W:
    data = {a: [] for a, _ in arms}
    for i in range(N):
        order = arms if i % 2 == 0 else arms[::-1]
        for a, lib in order:
            r = run_perf(lib, argv, rate, EV)
            if r is None:
                continue
            if i < AUX_REPS:
                aux = run_perf(lib, argv, rate, EV_AUX) or {}
                r.update({k: aux[k] for k in HW if k in aux})
                r.update(run_rss(lib, argv))
            data[a].append(r)
            raw.write(f"{name}\t{a}\t{i}\t" + "\t".join(str(r.get(c, "")) for c in cols) + "\n")
            raw.flush()
    m = {}
    for a, _ in arms:
        rs = data[a]
        if not rs:
            print(f"{name:<16}{a:<7} FAILED")
            continue
        g = lambda k: [r[k] for r in rs if k in r]
        m[a] = {k: med(g(k)) for k in cols}
        m[a]["si"], m[a]["sc"] = spread(g("instructions")), spread(g("cycles"))
    for a, _ in arms:
        if a not in m:
            continue
        x = m[a]
        base = m.get("up")
        ratio = lambda k: (f"{x[k] / base[k]:8.3f}" if base and a == "rs" and base[k] else f"{'':>8}")
        print(f"{name:<16}{a:<7}{x['instructions'] / 1e6:11.1f}{x['si']:6.1f}{x['cycles'] / 1e6:11.1f}{x['sc']:6.1f}"
              f"{x['instructions'] / max(x['cycles'], 1):6.2f}{x['branch-misses'] / 1e6:9.2f}"
              f"{x['L1-dcache-load-misses'] / 1e6:9.2f}{x['cache-misses'] / 1e6:9.2f}"
              f"{x['dTLB-load-misses'] / 1e6:9.3f}{x['page-faults']:8.0f}"
              f"{x['wall_ms']:8.0f}{x['cpu_ms']:8.0f}{x['sys_ms']:7.0f}{x['rss_mb']:8.1f}"
              f"{ratio('instructions')}{ratio('cycles')}{ratio('cpu_ms')}{ratio('rss_mb')}", flush=True)
    if "rs" in m and "up" in m:
        summary.append((name, m["rs"]["instructions"] / m["up"]["instructions"],
                        m["rs"]["cycles"] / m["up"]["cycles"], m["rs"]["cpu_ms"] / m["up"]["cpu_ms"],
                        m["rs"]["rss_mb"] / m["up"]["rss_mb"]))
print("\n# rs/up, worst first by user cycles (>1 means rs_alloc is behind); cpu = user+sys task-clock")
for name, ri, rc, rt, rr in sorted(summary, key=lambda s: -s[2]):
    print(f"{name:<16} insn {ri:6.3f}  cycles {rc:6.3f}  cpu {rt:6.3f}  rss {rr:6.3f}")
print(f"# raw runs: {raw.name}")
PY
