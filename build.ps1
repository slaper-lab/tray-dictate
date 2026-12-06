# Build the portable Windows release and fetch the default model once.
param([switch]$Cuda)

$ErrorActionPreference = 'Stop'

function Get-VerifiedArchive($Url, $File, $Sha256) {
    if ((Test-Path -LiteralPath $File) -and (Get-FileHash -LiteralPath $File).Hash -eq $Sha256) { return }
    $part = "$File.part"
    try {
        curl.exe --fail --location --retry 2 --output $part $Url
        if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $part).Hash -ne $Sha256) {
            throw "Download or checksum failed: $Url"
        }
        Move-Item -LiteralPath $part -Destination $File -Force
    } finally {
        if (Test-Path -LiteralPath $part) { Remove-Item -LiteralPath $part }
    }
}

Push-Location $PSScriptRoot
try {
    if (!(Get-Command cmake.exe -ErrorAction SilentlyContinue)) {
        $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
        $component = 'Microsoft.VisualStudio.Component.VC.CMake.Project'
        $cmake = & $vswhere -latest -products '*' -requires $component -find 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
        if (!$cmake) { throw 'Install CMake or the C++ CMake tools for Visual Studio.' }
        $env:Path = "$(Split-Path $cmake);$env:Path"
        $version = & $vswhere -latest -products '*' -requires $component -property installationVersion
        if (!$env:CMAKE_GENERATOR) {
            switch (([version]$version).Major) {
                17 { $env:CMAKE_GENERATOR = 'Visual Studio 17 2022' }
                18 { $env:CMAKE_GENERATOR = 'Visual Studio 18 2026' }
            }
        }
    }
    if (!$env:LIBCLANG_PATH) {
        foreach ($dir in @("$env:ProgramFiles\LLVM\bin", "$PSScriptRoot\target\libclang\clang\native")) {
            if (Test-Path "$dir\libclang.dll") { $env:LIBCLANG_PATH = $dir; break }
        }
    }
    # Cargo reports the exact C++ source tree used by the locked whisper-rs-sys build.
    $messages = cargo build --release --locked --message-format=json-render-diagnostics
    if ($LASTEXITCODE) { throw 'Rust build failed.' }
    $metadata = cargo metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Cannot locate build artifacts.' }
    $sys = $metadata.packages | Where-Object name -eq 'whisper-rs-sys'
    $native = $messages | ForEach-Object { ConvertFrom-Json $_ } | Where-Object {
        $_.reason -eq 'build-script-executed' -and $_.package_id -eq $sys.id
    }
    if (!$native.out_dir) { throw 'Cannot locate the whisper.cpp build directory.' }
    if (!$env:VULKAN_SDK -and (Test-Path 'target\vulkan-sdk\Bin\glslc.exe')) {
        $env:VULKAN_SDK = (Resolve-Path 'target\vulkan-sdk').Path
    }
    if (!(Test-Path "$env:VULKAN_SDK\Bin\glslc.exe")) {
        throw 'Install the x64 Vulkan SDK with glslc and set VULKAN_SDK before building the GPU backend.'
    }
    $source = Join-Path $native.out_dir 'whisper.cpp'
    # MSBuild's nested shader-generator projects still have a path-length limit.
    $nativeId = (Split-Path (Split-Path $native.out_dir) -Leaf) -replace '^whisper-rs-sys-', ''
    $gpuBuild = Join-Path $metadata.target_directory "vk-$nativeId"
    $cache = Get-Content (Join-Path $native.out_dir 'build\CMakeCache.txt')
    $generator = ($cache -match '^CMAKE_GENERATOR:[^=]+=') -replace '^.*?='
    $platform = ($cache -match '^CMAKE_GENERATOR_PLATFORM:[^=]+=') -replace '^.*?='
    if (!$generator) { throw 'Cannot determine the CMake generator used for whisper.cpp.' }
    $generatorArgs = @('-G', "$generator")
    if ("$platform") { $generatorArgs += @('-A', "$platform") }
    cmake.exe -S $source -B $gpuBuild @generatorArgs -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=ON -DGGML_BACKEND_DL=ON `
        -DGGML_VULKAN=ON -DGGML_CPU=OFF -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF `
        -DWHISPER_BUILD_EXAMPLES=OFF -DWHISPER_BUILD_TESTS=OFF -DWHISPER_BUILD_SERVER=OFF `
        -DCMAKE_POLICY_DEFAULT_CMP0091=NEW -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded
    if ($LASTEXITCODE) { throw 'Cannot configure the Vulkan backend.' }
    cmake.exe --build $gpuBuild --config Release --target ggml-vulkan --parallel 3
    if ($LASTEXITCODE) { throw 'Vulkan shader compilation failed. Use the Vulkan 1.4.328 SDK or a compatible glslc.' }
    $gpuBin = Join-Path $gpuBuild 'bin\Release'
    if (!(Test-Path "$gpuBin\ggml-vulkan.dll")) { $gpuBin = Join-Path $gpuBuild 'bin' }
    $runtime = @((Join-Path $gpuBin 'ggml-vulkan.dll'), (Join-Path $gpuBin 'ggml-base.dll'))
    if ($Cuda) {
        # The pinned CUDA 11.8 build supports Pascal (including GTX 1060).
        # Use the upstream release corresponding to the locked ggml/Whisper ABI.
        if ($sys.version -ne '0.15.0') { throw 'Revalidate the pinned CUDA backend after updating whisper-rs-sys.' }
        $cudaRoot = (New-Item -ItemType Directory -Force (Join-Path $metadata.target_directory 'cuda-11.8')).FullName
        $cudaZip = Join-Path $cudaRoot 'whisper-cublas-11.8.0-bin-x64.zip'
        Get-VerifiedArchive 'https://github.com/ggml-org/whisper.cpp/releases/download/v1.8.3/whisper-cublas-11.8.0-bin-x64.zip' `
            $cudaZip 'A5EF69599305BDF3E135047B1A2151DCEA79BC0FA201E3EA8681069C2ABC7A8C'
        tar.exe -xf $cudaZip -C $cudaRoot 'Release/ggml-cuda.dll'
        if ($LASTEXITCODE) { throw 'Cannot unpack ggml-cuda.dll.' }
        $runtime += Join-Path $cudaRoot 'Release\ggml-cuda.dll'
        $redist = 'https://developer.download.nvidia.com/compute/cuda/redist'
        foreach ($pkg in @(
            @{ Name='libcublas'; Version='11.11.3.6'; Zip='libcublas-11.11.3.6.zip'; Dlls=@('cublas64_11.dll', 'cublasLt64_11.dll'); Hash='67B0934A6359E4EE26FFF823C356021589D392C4FD49CA12624F570EDC08E2B9' },
            @{ Name='cuda_cudart'; Version='11.8.89'; Zip='cuda_cudart-11.8.89.zip'; Dlls=@('cudart64_110.dll'); Hash='988CC9E7D3785D4B1975521F312C57C6814CBF15E73A2B7941D961835F2A945E' }
        )) {
            $folder = "$($pkg.Name)-windows-x86_64-$($pkg.Version)-archive"
            $archive = Join-Path $cudaRoot $pkg.Zip
            Get-VerifiedArchive "$redist/$($pkg.Name)/windows-x86_64/$folder.zip" $archive $pkg.Hash
            $entries = @("$folder/LICENSE") + @($pkg.Dlls | ForEach-Object { "$folder/bin/$_" })
            tar.exe -xf $archive -C $cudaRoot @entries
            if ($LASTEXITCODE) { throw "Cannot unpack $($pkg.Name)." }
            $runtime += $pkg.Dlls | ForEach-Object { Join-Path $cudaRoot "$folder\bin\$_" }
        }
    }

    $dist = New-Item -ItemType Directory -Force -Path 'dist'
    $model = Join-Path $dist 'ggml-base-q5_1.bin'
    $hash = '422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898'
    if (!(Test-Path -LiteralPath $model)) {
        $part = "$model.$([guid]::NewGuid()).part"
        try {
            $url = 'https://huggingface.co/ggerganov/whisper.cpp/resolve/f281eb45af861ab5e5297d23694b7d46e090c02c/ggml-base-q5_1.bin?download=true'
            curl.exe --fail --location --retry 2 --output $part $url
            if ($LASTEXITCODE) { throw 'Model download failed. Run build.ps1 again to retry.' }
            if ((Get-FileHash -LiteralPath $part).Hash -ne $hash) { throw 'Model checksum mismatch.' }
            [IO.File]::Move($part, $model)
        } finally {
            if (Test-Path -LiteralPath $part) { Remove-Item -LiteralPath $part }
        }
    } elseif ((Get-FileHash -LiteralPath $model).Hash -ne $hash) {
        throw "Unexpected model at $model. Move it aside before rebuilding the portable package."
    }

    # Check the whole runtime before replacing any part of a previous release.
    $appFile = Join-Path $metadata.target_directory 'release\tray-dictate.exe'
    foreach ($item in ($runtime + $appFile)) {
        $name = Split-Path $item -Leaf
        $path = Join-Path $dist $name
        if (Test-Path -LiteralPath $path) {
            try { [IO.File]::Open($path, 'Open', 'Write', 'Read').Dispose() }
            catch { throw "Cannot update $path. Quit the running copy of Tray Dictate and try again. $($_.Exception.Message)" }
        }
    }
    foreach ($dll in $runtime) {
        Copy-Item $dll (Join-Path $metadata.target_directory 'release')
        Copy-Item $dll $dist
    }
    Copy-Item $appFile $dist
    Copy-Item 'setup-enhancement.ps1' $dist
    $notices = @(
        Get-Content 'assets\Whisper-LICENSE.txt' -Raw
        Get-Content 'assets\Vulkan-Headers-LICENSE.txt' -Raw
        "Earshot`r`n$(Get-Content 'assets\Earshot-LICENSE-MIT.txt' -Raw)"
    )
    if ($Cuda) {
        $notices += Get-Content (Join-Path $cudaRoot 'cuda_cudart-windows-x86_64-11.8.89-archive\LICENSE') -Raw
        $notices += Get-Content (Join-Path $cudaRoot 'libcublas-windows-x86_64-11.11.3.6-archive\LICENSE') -Raw
    }
    $licenses = @{
        'whisper-rs-sys' = 'whisper.cpp\LICENSE'
        'whisper-rs' = 'LICENSE'
        'speexdsp-resampler' = 'LICENSE.BSD-3'
        'cpal' = 'LICENSE'
        'sha2' = 'LICENSE-MIT'
    }
    foreach ($pkg in $metadata.packages) {
        if ($licenses.ContainsKey($pkg.name)) {
            $license = Join-Path (Split-Path $pkg.manifest_path) $licenses[$pkg.name]
            $notices += "$($pkg.name) $($pkg.version)`r`n$(Get-Content -LiteralPath $license -Raw)"
        }
    }
    $notices -join "`r`n`r`n" | Set-Content -Encoding UTF8 (Join-Path $dist 'Third-party notices.txt')
    Write-Output "Ready: $dist\tray-dictate.exe"
} finally {
    Pop-Location
}
