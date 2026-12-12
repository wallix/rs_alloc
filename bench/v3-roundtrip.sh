#!/usr/bin/env bash
# Instructions per small round trip (`malloc(size)` then `free`) of the v3
# core (`rs_alloc::tooling::mimalloc`) and of upstream
# v3.7.2 (`oracle/mimalloc-v3`, `src/static.c`, -O2), each a static
# executable (local-exec TLS). Callgrind, `Ir(2N) - Ir(N)` over `N`, so
# startup and warmup cancel.
#
#   bench/v3-roundtrip.sh [--secure] [--guarded] [--global] [--zeroed] [--grow] [size]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
dir="$root/bench/v3-lookup-asm"
secure=0
guarded=0
global=0
variant=""
cflags=()
features=()
size=32
for a in "$@"; do
    case "$a" in
        --secure) secure=4 ;;
        --global) global=1 ;;
        --guarded) guarded=1 ;;
        --zeroed) features+=(--features zeroed); cflags+=(-DROUNDTRIP_ZEROED); variant+=" (zeroed)" ;;
        --grow) features+=(--features grow); cflags+=(-DROUNDTRIP_GROW); variant+=" (grow)" ;;
        [0-9]*) size="$a" ;;
        *) echo "usage: $0 [--secure] [--guarded] [--global] [--zeroed] [--grow] [size]" >&2; exit 2 ;;
    esac
done
command -v valgrind >/dev/null || { echo "valgrind is missing" >&2; exit 1; }
v3="$root/oracle/mimalloc-v3"
[ -f "$v3/src/static.c" ] || { echo "oracle/mimalloc-v3 is missing: task oracle:submodule" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

((secure)) && features+=(--features secure)
((guarded)) && features+=(--features guarded)
((global)) && features+=(--features global)
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/cfg/v3-lookup-asm}"
cargo build --release --locked \
    --manifest-path "$dir/Cargo.toml" --bin v3_roundtrip "${features[@]}" >&2
rs="$CARGO_TARGET_DIR/release/v3_roundtrip"
"${CC:-cc}" "${cflags[@]}" -O2 -DNDEBUG -DMI_DEBUG=0 "-DMI_SECURE=$secure" "-DMI_GUARDED=$guarded" -DMI_PROFILE=0 -DMI_QSBR=0 \
    -I "$v3/include" "$v3/src/static.c" "$dir/roundtrip.c" -o "$tmp/c_roundtrip" -lpthread

ir() {
    valgrind --tool=callgrind --callgrind-out-file="$tmp/cg.out" "$@" >/dev/null 2>&1 || return 1
    awk '/^summary:/ { print $2; found=1 } END { exit !found }' "$tmp/cg.out"
}
per_op() {
    local n=200000 a b
    a=$(ir "$1" "$n" "$size") || return 1
    b=$(ir "$1" $((2 * n)) "$size") || return 1
    awk -v a="$a" -v b="$b" -v n="$n" 'BEGIN { printf "%.1f", (b - a) / n }'
}
r=$(per_op "$rs")
c=$(per_op "$tmp/c_roundtrip")
printf 'size %d%s%s%s%s: rs_alloc v3 %s, upstream v3 %s instructions per round trip\n' \
    "$size" "$variant" "$( ((global)) && echo ' (GlobalAlloc)' || true)" "$( ((secure)) && echo ' (secure)' || true)" "$( ((guarded)) && echo ' (guarded)' || true)" "$r" "$c"
