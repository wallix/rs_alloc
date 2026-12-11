# The image every check runs in. The GitHub workflows build it and run
# `task <name>` inside (.github/actions/task); locally, virtkit boots it as a
# throwaway microVM (AGENTS.md):
#
#   tools/vk-task.sh dev-ia32 gates
#   tools/vk-task.sh proofs kani
#
# Every input is pinned: the base by digest, rustup-init and task by SHA-256,
# the toolchains and cargo tools by exact version. `task versions:check`
# fails when a pin below disagrees with rust-toolchain.toml, Cargo.toml or
# Taskfile.yml. The apt packages are the base image's: they build and measure,
# and nothing they produce ships.
#
# Two stages. `dev` is what a pull request needs. `proofs` adds Kani, whose
# bundle is large and which only the scheduled and release runs use.

# debian:trixie-20261123, by manifest-list digest.
FROM debian:trixie-20261123@sha256:3cda3ca472ce45507a5109c6a3907093e24d9ae67d55954c9a07a45665dafba2 AS dev

ARG DEBIAN_FRONTEND=noninteractive

# gcc/g++/cmake build the mimalloc oracle and upstream's C and C++ test
# programs. nodejs runs the wasm self-test. binutils is `objdump` for
# tools/no-unwind-scan.sh. valgrind and libjemalloc2 are for bench/icount-arms.sh.
# libssl-dev and pkg-config are for the cargo tools built below.
RUN apt-get update && apt-get install -y --no-install-recommends \
        bash-completion \
        binutils \
        ca-certificates \
        cmake \
        curl \
        g++ \
        gcc \
        git \
        jq \
        libc6-dev \
        libjemalloc2 \
        libssl-dev \
        make \
        nodejs \
        pipx \
        pkg-config \
        python3 \
        unzip \
        valgrind \
        xz-utils \
    && rm -rf /var/lib/apt/lists/*

# The toolchains live under /opt, owned by root and read-only to the user
# the checks run as (the caller's uid): a channel, component or target that rust-toolchain.toml names and this
# image lacks fails the command instead of being downloaded behind its back.
ENV RUSTUP_HOME=/opt/rustup \
    CARGO_HOME=/opt/cargo \
    PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# RUST_VERSION and the targets are rust-toolchain.toml's, plus musl for
# `task test:musl`.
ARG RUSTUP_VERSION=1.29.3
ARG RUSTUP_SHA256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
ARG RUST_VERSION=1.100.0
RUN curl --proto '=https' --tlsv1.2 -sSfL \
        "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/x86_64-unknown-linux-gnu/rustup-init" \
        -o /tmp/rustup-init \
    && echo "${RUSTUP_SHA256}  /tmp/rustup-init" | sha256sum -c - \
    && chmod +x /tmp/rustup-init \
    && /tmp/rustup-init -y --no-modify-path --profile minimal \
        --default-toolchain "${RUST_VERSION}" \
        --component rustfmt --component clippy \
        --target x86_64-pc-windows-msvc \
        --target x86_64-unknown-linux-musl \
        --target i686-unknown-linux-musl \
        --target riscv32imac-unknown-none-elf \
        --target riscv32imafc-unknown-none-elf \
        --target wasm32-unknown-unknown \
    && rm /tmp/rustup-init

# The declared minimum (`rust-version` in Cargo.toml), for `task msrv`.
ARG RUST_MSRV=1.88.0
RUN rustup toolchain install "${RUST_MSRV}" --profile minimal \
        --target riscv32imac-unknown-none-elf \
        --target wasm32-unknown-unknown

# One dated nightly for Miri, cargo-fuzz and the TSAN run (-Zbuild-std needs
# rust-src). Taskfile.yml's NIGHTLY names the same date.
ARG RUST_NIGHTLY=nightly-2026-12-01
RUN rustup toolchain install "${RUST_NIGHTLY}" --profile minimal \
        --component miri --component rust-src

# The cargo tools, each at an exact version with its own lockfile. One layer
# each, so bumping one rebuilds one. `cargo install` ignores the publish-age
# cooldown of .cargo/config.toml, which is why the versions are exact.
ARG CARGO_DENY_VERSION=0.20.2
RUN cargo install --locked --root /usr/local cargo-deny --version "${CARGO_DENY_VERSION}" \
    && rm -rf /opt/cargo/registry /opt/cargo/git
ARG CARGO_AUDIT_VERSION=0.22.2
RUN cargo install --locked --root /usr/local cargo-audit --version "${CARGO_AUDIT_VERSION}" \
    && rm -rf /opt/cargo/registry /opt/cargo/git
ARG CARGO_VET_VERSION=0.10.2
RUN cargo install --locked --root /usr/local cargo-vet --version "${CARGO_VET_VERSION}" \
    && rm -rf /opt/cargo/registry /opt/cargo/git
ARG CARGO_FUZZ_VERSION=0.13.2
RUN cargo install --locked --root /usr/local cargo-fuzz --version "${CARGO_FUZZ_VERSION}" \
    && rm -rf /opt/cargo/registry /opt/cargo/git
ARG CARGO_CYCLONEDX_VERSION=0.5.9
RUN cargo install --locked --root /usr/local cargo-cyclonedx --version "${CARGO_CYCLONEDX_VERSION}" \
    && rm -rf /opt/cargo/registry /opt/cargo/git
# `cargo miri nextest run`: one Miri process per test, in parallel. Under
# plain `cargo miri test` a binary's tests share one interpreter and run one
# after the other.
ARG CARGO_NEXTEST_VERSION=0.9.152
RUN cargo install --locked --root /usr/local cargo-nextest --version "${CARGO_NEXTEST_VERSION}" \
    && rm -rf /opt/cargo/registry /opt/cargo/git

ARG SEMGREP_VERSION=1.173.0
RUN PIPX_HOME=/opt/pipx PIPX_BIN_DIR=/usr/local/bin pipx install "semgrep==${SEMGREP_VERSION}"

# `task` (WALLIX task-rs) runs Taskfile.yml. The release archive, verified
# against its published SHA-256. .github/workflows/quality.yml installs the
# same release on the Windows and macOS runners.
ARG TASK_VERSION=v4.14.0
ARG TASK_SHA256=d7405f51736b5cc93a5c02e897f1bbec75fbcb81f803b3b614556a177b20a912
RUN curl --proto '=https' --tlsv1.2 -sSfL \
        "https://github.com/wallix/task-rs/releases/download/${TASK_VERSION}/task-linux-x86_64.tar.gz" \
        -o /tmp/task.tar.gz \
    && echo "${TASK_SHA256}  /tmp/task.tar.gz" | sha256sum -c - \
    && tar --no-same-owner -C /usr/local/bin -xzf /tmp/task.tar.gz task \
    && rm /tmp/task.tar.gz \
    && task --completion bash > /etc/bash_completion.d/task

# --- proofs: dev + Kani ------------------------------------------------------
FROM dev AS proofs

# `cargo kani setup` unpacks CBMC and Kani's own nightly; KANI_HOME keeps
# them out of root's home so any uid reads them.
ARG KANI_VERSION=0.67.0
ENV KANI_HOME=/opt/kani
RUN cargo install --locked --root /usr/local kani-verifier --version "${KANI_VERSION}" \
    && rm -rf /opt/cargo/registry /opt/cargo/git \
    && cargo kani setup \
    && chmod -R a+rX /opt/kani /opt/rustup
