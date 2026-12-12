#!/usr/bin/env bash
# No handwritten assembly in the allocator (`task no-asm`).
#
# rs_alloc and rs_alloc_api have one TLS implementation, in Rust; the
# LD_PRELOAD build reaches upstream's initial-exec code through compiler
# flags (`task build:preload`), not through `asm!`. This holds that: no
# `asm!`, `global_asm!`, `naked_asm!`, naked function or assembly file in
# either crate's sources, tests or build script.
set -euo pipefail
cd "$(dirname "$0")/.."

crates=(crates/rs_alloc crates/rs_alloc_api)
bad=0
if hits=$(grep -rnE --include='*.rs' \
    '\b(global_asm|naked_asm|asm)[[:space:]]*!|#\[[[:space:]]*(unsafe[[:space:]]*\([[:space:]]*)?naked\b|\bnaked_functions\b' \
    "${crates[@]}"); then
    echo "$hits" >&2
    bad=1
fi
if files=$(find "${crates[@]}" -type f \( -name '*.s' -o -name '*.S' -o -name '*.asm' \) | grep .); then
    echo "$files" >&2
    bad=1
fi
if ((bad)); then
    echo "NO-ASM FAILED: handwritten assembly in rs_alloc or rs_alloc_api" >&2
    exit 1
fi
echo "no-asm: no handwritten assembly in ${crates[*]}"
