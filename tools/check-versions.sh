#!/usr/bin/env bash
# Fail when two copies of a pinned version disagree (`task versions:check`).
#
# rust-toolchain.toml, Cargo.toml and Taskfile.yml are the sources of truth.
# .devcontainer/Dockerfile and the workflows repeat them, because an image
# build cannot read files outside its context and a workflow that runs no
# task cannot read the Taskfile. A drifted copy makes every later check a
# measurement of the wrong compiler, so this runs first.
set -euo pipefail
cd "$(dirname "$0")/.."

docker=.devcontainer/Dockerfile
bad=0

arg() { sed -n "s/^ARG $1=\(.*\)\$/\1/p" "$docker"; }

same() { # what, expected, got, where
    if [ "$2" = "$3" ] && [ -n "$2" ]; then
        echo "ok    $1 = $2 ($4)"
    else
        echo "DRIFT $1: expected '$2', $4 has '$3'" >&2
        bad=1
    fi
}

channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)
same "rust toolchain" "$channel" "$(arg RUST_VERSION)" "$docker"

# Every target rust-toolchain.toml lists must be in the image, which is
# read-only to the user the checks run as. The host triple is rustup-init's.
for target in $(sed -n '/^targets = \[/,/^\]/s/^ *"\([^"]*\)",\{0,1\}$/\1/p' rust-toolchain.toml); do
    if grep -qF -- "--target $target " "$docker" || grep -qF -- "/$target/rustup-init" "$docker"; then
        echo "ok    target $target ($docker)"
    else
        echo "DRIFT target $target is in rust-toolchain.toml and not in $docker" >&2
        bad=1
    fi
done

# Cargo.toml declares `rust-version = "1.88"`; the image installs 1.88.0.
msrv=$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)
taskfile_msrv=$(sed -n "s/^  MSRV: '\(.*\)'\$/\1/p" Taskfile.yml)
same "minimum rust" "$msrv.0" "$taskfile_msrv" Taskfile.yml
same "minimum rust" "$taskfile_msrv" "$(arg RUST_MSRV)" "$docker"

nightly=$(sed -n 's/^  NIGHTLY: .*default("\(nightly-[0-9-]*\)".*$/\1/p' Taskfile.yml)
same "nightly" "$nightly" "$(arg RUST_NIGHTLY)" "$docker"

same "task" "$(arg TASK_VERSION)" \
    "$(sed -n 's/^  TASK_VERSION: \(.*\)$/\1/p' .github/workflows/quality.yml)" \
    .github/workflows/quality.yml

exit "$bad"
