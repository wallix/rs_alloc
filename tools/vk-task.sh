#!/usr/bin/env bash
# Run a task in the CI image as a throwaway virtkit microVM, where docker is
# not available: tools/vk-task.sh <dev|proofs|dev-ia32> <task> [task args...]
#
# vk builds the .devcontainer/Dockerfile stage (cached by instruction after
# the first run), boots it with the checkout shared at /work, runs `task` and
# exits with its status; the VM is gone when the command returns. `dev-ia32`
# is `dev` booted on a Debian kernel (tools/vk-ia32.Dockerfile), for
# `task test:32bit`: virtkit's kernel cannot exec i386 binaries. The same
# environment as the docker invocation of AGENTS.md: HOME=/tmp, CARGO_HOME
# and the build under target/. VK_CPUS and VK_MEM size the guest.
#
# In a linked worktree the .git file names the common git dir by its host
# path; it is shared read-only at that same path so git (and the oracle
# submodule check) work in the guest.
#
# The command runs as root, over files the share shows owned by the host
# user: git's `safe.directory` is lifted, or cargo-deny's advisory-db
# checkout under CARGO_HOME is refused as of dubious ownership.
set -euo pipefail

if [ $# -lt 2 ]; then
    echo >&2 "usage: $0 <dev|proofs|dev-ia32> <task> [task args...]"
    exit 2
fi
target=$1
shift

root=$(git rev-parse --show-toplevel)
common=$(git -C "$root" rev-parse --path-format=absolute --git-common-dir)

files=(-f "$root/.devcontainer/Dockerfile")
kernel=()
if [ "$target" = dev-ia32 ]; then
    files+=(-f "$root/tools/vk-ia32.Dockerfile")
    kernel=(--kernel image)
fi

vols=()
case "$common" in
    "$root"/*) ;;
    *) vols=(-v "$common:$common:ro") ;;
esac

exec vk run -q "${files[@]}" --target "$target" "${kernel[@]}" \
    --cpus "${VK_CPUS:-host}" --mem "${VK_MEM:-16G}" --net \
    --workdir "$root" "${vols[@]}" \
    --env HOME=/tmp --env CARGO_HOME=/work/target/.cargo-home \
    --env GIT_CONFIG_COUNT=1 --env GIT_CONFIG_KEY_0=safe.directory \
    --env 'GIT_CONFIG_VALUE_0=*' \
    -- task "$@"
