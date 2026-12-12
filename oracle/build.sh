#!/usr/bin/env bash
# Builds the C mimalloc v3.7.2 oracle arms (Linux/WSL2/macOS) from
# oracle/mimalloc-v3. Dev-only.
#   mi  — release; dmi — debug, MI_DEBUG=FULL; smi — release, MI_SECURE
# The profiler and QSBR are left out, as in rs_alloc's core.
# Output: oracle/out/<os>/<arm>/ (each holds the libmimalloc.so the bench/ scripts' `mi` arm preloads)
set -euo pipefail
root="$(cd "$(dirname "$0")" && pwd)"
src="$root/mimalloc-v3"
[ -f "$src/CMakeLists.txt" ] || { echo "oracle/mimalloc-v3 is empty — run: git submodule update --init oracle/mimalloc-v3" >&2; exit 1; }

build() { # name cmake-flags...
    local name="$1"; shift
    # OS-namespaced: repo is shared with Windows via /mnt/c — mixed-OS cmake
    # caches in one dir corrupt both builds.
    local out="$root/out/$(uname -s | tr '[:upper:]' '[:lower:]')/$name"
    echo "== building oracle arm '$name' -> $out"
    cmake -S "$src" -B "$out" -DMI_BUILD_TESTS=OFF -DMI_PROFILE=OFF "$@"
    cmake --build "$out" --parallel
}

build mi  -DCMAKE_BUILD_TYPE=Release
build dmi -DCMAKE_BUILD_TYPE=Debug -DMI_DEBUG=FULL
build smi -DCMAKE_BUILD_TYPE=Release -DMI_SECURE=ON
echo "== oracle arms built (mi_version: 30702 = v3.7.2)"
