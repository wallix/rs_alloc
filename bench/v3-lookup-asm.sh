#!/usr/bin/env bash
# The v3 page lookups, Rust against upstream C, by instruction count.
#
# Builds `bench/v3-lookup-asm` (rs_alloc's `ptr_page` and `safe_ptr_page`
# inlined into exported probes) and `probe.c` (v3.7.2's
# `mi_ptr_page` and `mi_checked_ptr_page` against `oracle/mimalloc-v3`'s
# headers, with the oracle's flags), disassembles both, and fails when a Rust
# probe has more instructions than its C counterpart. Static counts of the
# whole function, padding excluded. x86-64 Linux.
#
# Usage: bench/v3-lookup-asm.sh [--secure]
#   --secure   rs_alloc's `secure` against `MI_SECURE=4` (both checked)
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
dir="$root/bench/v3-lookup-asm"
secure=0
for a in "$@"; do
    case "$a" in
        --secure) secure=4 ;;
        *) echo "usage: $0 [--secure]" >&2; exit 2 ;;
    esac
done
inc="$root/oracle/mimalloc-v3/include"
[ -f "$inc/mimalloc/heap/page-map.h" ] || {
    echo "oracle/mimalloc-v3 is missing: task oracle:submodule" >&2
    exit 1
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

features=()
((secure)) && features=(--features secure)
export CARGO_TARGET_DIR="$root/target/cfg/v3-lookup-asm"
cargo build --release --locked \
    --manifest-path "$dir/Cargo.toml" "${features[@]}" >&2
so="$CARGO_TARGET_DIR/release/libv3_lookup_asm.so"
"${CC:-cc}" -c -O2 -fPIC -I "$inc" -DMI_DEBUG=0 -DNDEBUG "-DMI_SECURE=$secure" \
    -DMI_PROFILE=0 -DMI_QSBR=0 "$dir/probe.c" -o "$tmp/probe.o"

# The disassembly of one symbol, by its address and size (identical probes
# may be folded into one body with two names), and its instruction count
# (no padding).
disasm() {
    local addr size
    read -r addr size < <(nm -S --defined-only "$1" | awk -v s="$2" '$4 == s { print $1, $2 }')
    [ -n "${size:-}" ] || return 0
    objdump -d --no-show-raw-insn "--start-address=0x$addr" \
        "--stop-address=$((0x$addr + 0x$size))" "$1" | grep -E '^ +[0-9a-f]+:'
}
count() {
    disasm "$1" "$2" | grep -cvE '\bnop' || true
}

fail=0
for pair in "rs_v3_ptr_page c_v3_ptr_page" "rs_v3_checked_ptr_page c_v3_checked_ptr_page"; do
    read -r rs c <<<"$pair"
    nrs=$(count "$so" "$rs")
    nc=$(count "$tmp/probe.o" "$c")
    printf '%-26s %3d   %-24s %3d\n' "$rs" "$nrs" "$c" "$nc"
    disasm "$so" "$rs" | sed 's/^/    rs | /'
    disasm "$tmp/probe.o" "$c" | sed 's/^/    c  | /'
    if ((nrs == 0 || nc == 0)); then
        echo "a probe is missing" >&2
        fail=1
    elif ((nrs > nc)); then
        echo "$rs: $nrs instructions, upstream $nc" >&2
        fail=1
    fi
done
exit "$fail"
