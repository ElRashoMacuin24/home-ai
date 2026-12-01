param([switch]$IncludeSmallModel)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$local = Join-Path $root '.local'
$downloads = Join-Path $local 'downloads'
$models = Join-Path $local 'models'

function Get-SttAsset([string]$Uri, [string]$Destination, [string]$Sha256) {
    if ((Test-Path -LiteralPath $Destination -PathType Leaf) -and
        (Get-FileHash -LiteralPath $Destination -Algorithm SHA256).Hash -eq $Sha256) {
        return
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Destination) | Out-Null
    $partial = "$Destination.part"
    curl.exe --fail --location --retry 2 --show-error --progress-bar --output $partial $Uri
    if ($LASTEXITCODE -ne 0) { throw "Download failed for $Uri ($LASTEXITCODE)" }
    if ((Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash -ne $Sha256) {
        throw "SHA-256 mismatch for $Uri"
    }
    Move-Item -LiteralPath $partial -Destination $Destination -Force
}

# Use the static MD distribution to match the standard MSVC Rust C runtime.
$runtime = 'sherpa-onnx-v2.0.1-win-x64-static-MD-Release-lib'
$archive = Join-Path $downloads "$runtime.tar.bz2"
$release = 'https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.1'
Get-SttAsset "$release/$runtime.tar.bz2" $archive '7c1f3ef15487f2a06625ef06685a9f96f03c0a1f0b3ad52de9e3bf6af6c1be39'
tar.exe -xf $archive -C $local
if ($LASTEXITCODE -ne 0) { throw "Could not extract sherpa-onnx ($LASTEXITCODE)" }
$env:SHERPA_ONNX_LIB_DIR = Join-Path $local "$runtime/lib"

function Get-SttModelFiles([string]$BaseUri, [string]$ModelDirectory, $Files) {
    foreach ($file in $Files.GetEnumerator()) {
        $name = $file.Key
        Get-SttAsset "$BaseUri/${name}?download=true" (Join-Path $ModelDirectory $name) $file.Value
    }
}

$general = 'https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-21/resolve/9a65b6ea94c311ca770c2bf895b30f456a22d703'
$generalDir = Join-Path $models 'stt-zipformer-en-general'
Get-SttModelFiles $general $generalDir ([ordered]@{
    'encoder-epoch-99-avg-1.int8.onnx' = '32c98281c7bd8b63e3e142d007251b37f120572e8fdea9a4f5a79ce22b10ec4f'
    'decoder-epoch-99-avg-1.onnx' = '9da02b77cb08826756ec6a88635f35a40374e4164e7c6359121a9145958a6ceb'
    'joiner-epoch-99-avg-1.int8.onnx' = '831477d390e59a61f1b6a6f763b9903e6c6366ff6034f1ddba613be82637122f'
    'tokens.txt' = '49e3c2646595fd907228b3c6787069658f67b17377c60aeb8619c4551b2316fb'
})

$small = 'https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17/resolve/d42f2d9f7ca24806fb667456a18a9f1b60f70d16'
$smallDir = Join-Path $models 'stt-zipformer-en-20m'
Get-SttModelFiles $small $smallDir ([ordered]@{
    'test_wavs/0.wav' = '6bc58a4efdf20daac252b6b1502632601a71efe0308f6757dc1eda34891a7e4f'
    'test_wavs/1.wav' = '5143a6ba93c4b274e2c4ac22deb75c2c48936c853f0519add1de828b6c79cc5a'
    'test_wavs/trans.txt' = 'b9ac44e7b794abb1a2d5faf0005e98a665971e7ac2ed15435832cc34edaa9100'
})
if ($IncludeSmallModel) {
    Get-SttModelFiles $small $smallDir ([ordered]@{
        'encoder-epoch-99-avg-1.int8.onnx' = '3810755ce7c3ab26b42a8bcf39d191308fa27fb0f53358823ba46141d03b7eb3'
        'decoder-epoch-99-avg-1.onnx' = '45a7f940ecfb53d89fa270ad11b88b961e53a317203eb24b1c8e95ed208b0f30'
        'joiner-epoch-99-avg-1.int8.onnx' = 'e085d73b593cf9b0707f370dbd656d58327d3fe36d80d849202ef81df02cb01e'
        'tokens.txt' = '49e3c2646595fd907228b3c6787069658f67b17377c60aeb8619c4551b2316fb'
    })
}

Write-Host "Verified speech runtime in $env:SHERPA_ONNX_LIB_DIR and Zipformer in $generalDir."
