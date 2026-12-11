#!/usr/bin/env bash
# Unsafe inventory with a RATCHET: the count may only go down.
#
# `cargo geiger` counts unsafe in DEPENDENCIES, which is of little use here:
# the runtime dependency set is `libc` plus bindings-only `windows-sys`, both
# unsafe by nature and both certified via cargo-vet. What needs a ratchet is
# this workspace's own unsafe, and that is what this counts, per module,
# against a committed baseline.
#
# The line total below is the coarse ratchet. `tools/unsafe-forms.py`,
# run after it, splits the same sites by file, syntactic form and kind
# (production, test, mock, tooling) and holds each production (file, form)
# count against `tools/unsafe-forms-baseline.txt`, so a site moved between
# forms or files is seen even when the total is unchanged.
#
# Usage:
#   tools/unsafe-census.sh            # print the census, check both ratchets
#   tools/unsafe-census.sh --update   # rewrite both baselines (deliberate act)
set -uo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
baseline="$root/tools/unsafe-baseline.txt"
mode="${1:-check}"

census() {
    # Count `unsafe` in CODE per shipped source file: unsafe fns, unsafe
    # blocks and unsafe impls alike.
    #
    # Comments are stripped first: the word "unsafe" in prose must not trip
    # the ratchet. A gate that cries wolf over prose is a gate people learn
    # to re-baseline without reading.
    #
    # Still deliberately coarse in the other direction (one count per line,
    # no parsing): a ratchet wants a number that cannot drift DOWN by
    # accident, and over-counting real code is safe in that direction.
    for f in $(find "$root/crates" -path '*/src/*.rs' | sort); do
        rel="${f#"$root"/}"
        n=$(sed -e 's://!.*::' -e 's:///.*::' -e 's://.*::' "$f" | grep -c '\bunsafe\b')
        [ "$n" -gt 0 ] && printf '%6d  %s\n' "$n" "$rel"
    done
}

if [ "$mode" = "--update" ]; then
    census > "$baseline"
    total=$(awk '{s+=$1} END{print s}' "$baseline")
    echo "baseline updated: $total occurrences across $(wc -l < "$baseline") files"
    python3 "$root/tools/unsafe-forms.py" --update | tail -n 1
    exit "${PIPESTATUS[0]}"
fi

cur=$(mktemp); census > "$cur"
cur_total=$(awk '{s+=$1} END{print s+0}' "$cur")

if [ ! -f "$baseline" ]; then
    echo "no baseline at $baseline — run with --update"; rm -f "$cur"; exit 2
fi
base_total=$(awk '{s+=$1} END{print s+0}' "$baseline")

echo "unsafe census: $cur_total occurrences (baseline $base_total)"
echo
diff -u "$baseline" "$cur" | grep -E '^[+-][^+-]' && echo

if [ "$cur_total" -gt "$base_total" ]; then
    cat <<EOF
RATCHET FAILED: unsafe grew $base_total -> $cur_total.

That is not automatically wrong — an allocator legitimately adds unsafe — but
it must be DELIBERATE. Describe the new sites' purpose in their file's row of
crates/rs_alloc/UNSAFE.md, then re-run with --update in the same commit.
EOF
    rm -f "$cur"; exit 1
fi

if [ "$cur_total" -lt "$base_total" ]; then
    echo "unsafe DECREASED ($base_total -> $cur_total). Run --update to lock in the gain."
fi
rm -f "$cur"
echo "RATCHET OK"
echo
python3 "$root/tools/unsafe-forms.py"
