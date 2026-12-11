# The `dev` stage of .devcontainer/Dockerfile plus a Debian kernel, for
# tools/vk-task.sh: virtkit's own guest kernel has no IA32 emulation, so the
# i686 test binaries of `task test:32bit` fail with ENOEXEC there. Booted
# with `vk run --kernel image`, the guest runs this kernel instead.
FROM dev AS dev-ia32
RUN apt-get update && apt-get install -y --no-install-recommends linux-image-amd64 \
    && rm -rf /var/lib/apt/lists/*
