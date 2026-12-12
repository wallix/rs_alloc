#!/usr/bin/env bash
# Instructions per mi_malloc/mi_free pair (bench/tls-pair.c) for rs_alloc_ffi
# and upstream mimalloc, each linked as a static archive into the executable
# and as a shared object, by the two-point estimator insn(2n) - insn(n).
# The static link relaxes rustc's general-dynamic TLS sequences to
# local-exec; the shared object keeps a __tls_get_addr call per access.
# Extra rs_alloc_ffi shared objects (e.g. nightly -Z tls-model builds) can be
# given as NAME=path arguments. Linux x86-64, perf.
#   usage: bench/tls-models.sh [NAME=lib.so ...]    CPU=8 N=10000000
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/target/tls-models
mkdir -p "$out"
mi=$root/oracle/mimalloc-v3
CARGO_TARGET_DIR=$out/ffi cargo build --release -q --locked -p rs_alloc-ffi
rs=$out/ffi/release
gcc -O3 -DNDEBUG -std=gnu11 -fPIC -ftls-model=initial-exec -fvisibility=hidden \
  -Wno-unknown-pragmas -I"$mi/include" -c "$mi/src/static.c" -o "$out/static.o"
rm -f "$out/libmimalloc.a"; ar rcs "$out/libmimalloc.a" "$out/static.o"
gcc -O3 -DNDEBUG -std=gnu11 -fPIC -ftls-model=initial-exec -fvisibility=hidden \
  -Wno-unknown-pragmas -DMI_SHARED_LIB -DMI_SHARED_LIB_EXPORT -I"$mi/include" \
  -c "$mi/src/static.c" -o "$out/shared.o"
gcc -shared -o "$out/libmimalloc.so" "$out/shared.o" -lpthread
src=$root/bench/tls-pair.c
gcc -O2 -o "$out/rs-static" "$src" "$rs/librs_alloc_ffi.a" -lpthread -ldl -lm
gcc -O2 -o "$out/rs-so" "$src" -L"$rs" -lrs_alloc_ffi -Wl,-rpath,"$rs"
gcc -O2 -o "$out/up-static" "$src" "$out/libmimalloc.a" -lpthread
gcc -O2 -o "$out/up-so" "$src" -L"$out" -lmimalloc -Wl,-rpath,"$out"
runs=(rs-static rs-so up-static up-so)
for kv in "$@"; do
  name=${kv%%=*}; lib=${kv#*=}
  d=$out/lib-$name; mkdir -p "$d"; cp "$lib" "$d/librs_alloc_ffi.so"
  gcc -O2 -o "$out/$name" "$src" -L"$d" -lrs_alloc_ffi -Wl,-rpath,"$d"
  runs+=("$name")
done
n=${N:-10000000}
insn() { taskset -c "${CPU:-8}" perf stat -x, -e instructions:u "$1" "$2" 2>&1 >/dev/null | cut -d, -f1; }
for b in "${runs[@]}"; do
  a=$(insn "$out/$b" "$n"); c=$(insn "$out/$b" $((n * 2)))
  printf '%-14s insn/pair %6.1f\n' "$b" "$(awk "BEGIN{print ($c - $a) / $n}")"
done
