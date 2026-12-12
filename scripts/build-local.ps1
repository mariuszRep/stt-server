param([switch]$Offline)

$ErrorActionPreference = 'Stop'
$repository = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
if (-not $env:VULKAN_SDK) {
    $env:VULKAN_SDK = 'C:\VulkanSDK\1.4.357.0'
}
if (-not (Test-Path (Join-Path $env:VULKAN_SDK 'Lib\vulkan-1.lib'))) {
    throw "Vulkan SDK import library not found under $env:VULKAN_SDK"
}

$env:LIB = "$(Join-Path $env:VULKAN_SDK 'Lib');$env:LIB"
$env:TRANSCRIBE_CMAKE_ARGS = '-DGGML_NATIVE=OFF -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded'
$env:RUSTFLAGS = '-C target-feature=+crt-static'
# llama-cpp-sys-2 needs LLVM's libclang.dll (bindgen) and Ninja (its Vulkan build, see vendor/README.md).
if (-not $env:LIBCLANG_PATH) { $env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin' }
$env:PATH = "C:\Program Files\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja;$env:PATH"
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $repository 's' }
Remove-Item Env:LOCALAPPDATA -ErrorAction SilentlyContinue
Remove-Item Env:TEMP -ErrorAction SilentlyContinue

$arguments = @('build', '--release', '--bin', 'stt-server')
if ($Offline) { $arguments += '--offline' }
& cargo @arguments
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$binary = Join-Path $env:CARGO_TARGET_DIR 'release\stt-server.exe'
$folder = Split-Path $binary

# The language-model engine is llama.cpp as DLLs (a static link of it crashes loading models). The vendored
# llama-cpp-sys-2 build step copies them beside the exe; they use the shared Visual C++ runtime, which is
# copied here from the system, so the exe starts on a machine that never installed the redistributable.
$llamaLibraries = 'ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-vulkan.dll', 'llama.dll', 'llama-common.dll', 'mtmd.dll'
$runtimeLibraries = 'MSVCP140.dll', 'VCRUNTIME140.dll', 'VCRUNTIME140_1.dll'
foreach ($name in $llamaLibraries) {
    if (-not (Test-Path (Join-Path $folder $name))) { throw "$name is not beside stt-server.exe in $folder; the llama.cpp build did not place it" }
}
foreach ($name in $runtimeLibraries) {
    Copy-Item (Join-Path ([Environment]::SystemDirectory) $name) (Join-Path $folder $name) -Force
}

$file = Get-Item $binary
$checksum = (Get-FileHash $binary -Algorithm SHA256).Hash
Write-Output "Binary: $($file.FullName)"
Write-Output "Bytes: $($file.Length)"
Write-Output "SHA256: $checksum"
Write-Output "Libraries beside it: $($llamaLibraries + $runtimeLibraries -join ', ')"
