param([string]$UvPath)

# Install offline denoising and translation beside the portable app.
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
if (!(Test-Path (Join-Path $root 'tray-dictate.exe'))) { $root = Join-Path $root 'dist' }
$runtime = (New-Item -ItemType Directory -Force (Join-Path $root 'enhancement')).FullName

function Install-File($Url, $Path, $Hash) {
    if ((Test-Path -LiteralPath $Path) -and (Get-FileHash -LiteralPath $Path).Hash -eq $Hash) { return }
    New-Item -ItemType Directory -Force (Split-Path $Path) | Out-Null
    $partial = "$Path.part"
    try {
        curl.exe -fL --connect-timeout 20 --retry 2 -o $partial $Url
        if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $partial).Hash -ne $Hash) {
            throw "Download or checksum failed: $Url"
        }
        Move-Item -LiteralPath $partial -Destination $Path -Force
    } finally {
        if (Test-Path -LiteralPath $partial) { Remove-Item -LiteralPath $partial }
    }
}

$oldPython = $env:UV_PYTHON_INSTALL_DIR
$oldCache = $env:UV_CACHE_DIR
try {
    Install-File 'https://github.com/Rikorose/DeepFilterNet/releases/download/v0.5.6/deep-filter-0.5.6-x86_64-pc-windows-msvc.exe' `
        (Join-Path $runtime 'deep-filter.exe') '75E11FA16445F560CB6B021521DDB89E89270D13B83089705D98776F58FD7915'
    Install-File 'https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/gtcrn_simple.onnx' `
        (Join-Path $runtime 'gtcrn_simple.onnx') 'E77603AC0C23DAC3227DD2D7135B3A585CBEE2679048AECFA886657D3AE1B534'
    $repo = 'https://huggingface.co/mydubber-org/m2m100-418M-ct2-int8/resolve/71ff251591f41fa743595db5577a144460d77296'
    $weights = @{
        'config.json' = '72901FBD8ABD89FB5CF4A388F26FC681F5C4C58A1E1A88B30B879F107270E7EE'
        'model.bin' = '590E9C7E229E84DE8AFFE7B15487660A286D3D76E44A4CA10E33099B198D9A76'
        'shared_vocabulary.json' = '18916AC68F9AC8FBD5250CA603DCB3861AAC8672924D93A8DADC82EB3147F941'
        'sentencepiece.bpe.model' = 'D8F7C76ED2A5E0822BE39F0A4F95A55EB19C78F4593CE609E2EDBC2AEA4D380A'
        'LICENSE' = '52412D7BC7CE4157EA628BBAACB8829E0A9CB3C58F57F99176126BC8CF2BFC85'
    }
    foreach ($file in $weights.Keys) {
        Install-File "$repo/${file}?download=true" (Join-Path $runtime "translation\$file") $weights[$file]
    }

    if (!$UvPath) { $UvPath = (Get-Command uv.exe -ErrorAction SilentlyContinue).Source }
    if (!$UvPath) {
        $toolDir = (New-Item -ItemType Directory -Force (Join-Path $runtime 'setup')).FullName
        $archive = Join-Path $toolDir 'uv.zip'
        Install-File 'https://github.com/astral-sh/uv/releases/download/0.13.10/uv-x86_64-pc-windows-msvc.zip' `
            $archive '297B3881FE1ADFB922BECC2C1613202ABB41DC83EA5FF43D472AA087CA1F8683'
        tar.exe -xf $archive -C $toolDir
        if ($LASTEXITCODE) { throw 'Cannot unpack uv.' }
        $UvPath = (Get-ChildItem -LiteralPath $toolDir -Filter uv.exe -Recurse | Select-Object -First 1).FullName
    }
    $env:UV_PYTHON_INSTALL_DIR = Join-Path $runtime 'python'
    if (!$env:UV_CACHE_DIR) { $env:UV_CACHE_DIR = Join-Path $runtime 'setup\cache' }
    $venv = Join-Path $runtime 'venv'
    $python = Join-Path $venv 'Scripts\python.exe'
    $config = Join-Path $venv 'pyvenv.cfg'
    $localPython = 'home = ' + $env:UV_PYTHON_INSTALL_DIR + '\'
    $validVenv = (Test-Path -LiteralPath $python) -and (Test-Path -LiteralPath $config) -and
        (Select-String -LiteralPath $config -Pattern ('^' + [regex]::Escape($localPython)) -Quiet)
    if (!$validVenv) {
        & $UvPath venv --clear --managed-python --python 3.12.16 $venv
        if ($LASTEXITCODE) { throw 'Cannot create the offline tools Python environment.' }
    }
    & $UvPath pip install --python $python 'sherpa-onnx==1.12.39' 'ctranslate2==4.8.3' 'sentencepiece==0.2.1' 'numpy==1.26.4'
    if ($LASTEXITCODE) { throw 'Cannot install the offline tools.' }
    Write-Output "Ready: $runtime"
} finally {
    $env:UV_PYTHON_INSTALL_DIR = $oldPython
    $env:UV_CACHE_DIR = $oldCache
}
