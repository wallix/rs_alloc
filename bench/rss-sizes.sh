#!/usr/bin/env bash
# At a FIXED thread count, sweep allocation SIZE.
#
# rss-threads.sh sweeps thread count with blocks up to 32 KB (binned path).
# Workloads that allocate in the hundreds-of-KB..MB range take the span/huge
# path, arena-backed and cached; this sweeps size to cover it.
#
# If the sign flips as size grows, large-allocation retention is the gap.
set -uo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
RS="${RS_OVERRIDE_LIB:-$HOME/rs_target/release/librs_alloc_override.so}"
MI="${MI_ORACLE_LIB:-$root/oracle/out/linux/mi/libmimalloc.so}"
BIN="$HOME/rs_rss_threads"
THREADS="${THREADS:-8}"
ROUNDS="${ROUNDS:-12}"
REPS="${REPS:-3}"

gcc -O2 -o "$BIN" "$root/bench/rss-threads.c" -lpthread || exit 1

peak() { # preload, maxsize
    local pre="$1" sz="$2" best=99999999 i v
    for ((i=0; i<REPS; i++)); do
        v=$(env ${pre:+LD_PRELOAD="$pre"} /usr/bin/time -f "%M" \
            "$BIN" "$THREADS" "$ROUNDS" "$sz" 2>&1 >/dev/null | tail -1)
        [ "${v:-0}" -lt "$best" ] 2>/dev/null && best=$v
    done
    echo "$best"
}

echo "peak RSS at $THREADS threads, sweeping max allocation size"
echo
printf "%-12s %12s %12s %12s\n" max-size mimalloc rs_alloc "rs-mi"
printf "%-12s %12s %12s %12s\n" -------- -------- ----------- -----
for sz in 32768 262144 1048576 4194304; do
    m=$(peak "$MI" "$sz")
    r=$(peak "$RS" "$sz")
    awk -v s="$sz" -v m="$m" -v r="$r" 'BEGIN{
        printf "%-12s %9.1f MiB %9.1f MiB %+9.1f MiB (%+.1f%%)\n",
               (s>=1048576? sprintf("%d MiB", s/1048576) : sprintf("%d KiB", s/1024)),
               m/1024, r/1024, (r-m)/1024, (m>0? 100*(r-m)/m : 0) }'
done
