# Builds the three C mimalloc v3.7.2 oracle arms (Windows / MSVC) from
# oracle/mimalloc-v3. Dev-only — the
# oracle is never a runtime dependency.
#   mi  — release            (the performance oracle)
#   dmi — debug, MI_DEBUG=FULL (the correctness oracle: padding, internal asserts)
#   smi — release, MI_SECURE   (the hardening oracle)
# Requires: cmake + an MSVC toolchain (VS Build Tools). Output: oracle/out/<arm>/

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$src = Join-Path $root "mimalloc-v3"
if (-not (Test-Path (Join-Path $src "CMakeLists.txt"))) {
    throw "oracle/mimalloc-v3 is empty - run: git submodule update --init oracle/mimalloc-v3"
}

$arms = @(
    @{ name = "mi";  flags = @("-DCMAKE_BUILD_TYPE=Release") },
    @{ name = "dmi"; flags = @("-DCMAKE_BUILD_TYPE=Debug", "-DMI_DEBUG=FULL") },
    @{ name = "smi"; flags = @("-DCMAKE_BUILD_TYPE=Release", "-DMI_SECURE=ON") }
)

foreach ($arm in $arms) {
    # OS-namespaced: the repo is shared with WSL2 — mixed-OS cmake caches in
    # one dir corrupt both builds.
    $out = Join-Path $root "out\win\$($arm.name)"
    Write-Host "== building oracle arm '$($arm.name)' -> $out"
    $cfg = "Release"; if ($arm.name -eq "dmi") { $cfg = "Debug" }
    cmake -S $src -B $out @($arm.flags) -DMI_BUILD_TESTS=OFF -DMI_PROFILE=OFF
    if ($LASTEXITCODE -ne 0) { throw "cmake configure failed for $($arm.name)" }
    cmake --build $out --config $cfg --parallel
    if ($LASTEXITCODE -ne 0) { throw "cmake build failed for $($arm.name)" }
}
Write-Host "== oracle arms built. Version check:"
Write-Host "   (mi_version should report 30702 = v3.7.2)"
