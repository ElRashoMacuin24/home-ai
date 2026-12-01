$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$models = Join-Path $root '.local/models/turn'
New-Item -ItemType Directory -Force -Path $models | Out-Null

function Install-Model([string]$Name, [string]$Url, [string]$Sha256) {
    $destination = Join-Path $models $Name
    if ((Test-Path -LiteralPath $destination) -and
        (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash -eq $Sha256) {
        return
    }

    $partial = "$destination.part"
    curl.exe --fail --location --retry 2 --show-error --progress-bar --output $partial $Url
    if ($LASTEXITCODE -ne 0) { throw "Download failed for $Name ($LASTEXITCODE)" }
    if ((Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash -ne $Sha256) {
        throw "SHA-256 mismatch for $Name"
    }
    Move-Item -LiteralPath $partial -Destination $destination -Force
}

$turn = 'https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/f766f81d3cfdf7737ac64aad813d91bbfd56bf93/smart-turn-v3.2-cpu.onnx'
Install-Model 'smart-turn-v3.2-cpu.onnx' $turn '2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f'
Write-Host "Verified the local semantic turn model under $models."

$name = 'sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01'
$files = @(
    'encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx',
    'decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx',
    'joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx',
    'tokens.txt', 'bpe.model'
)
$downloads = Join-Path $root '.local/downloads'
New-Item -ItemType Directory -Force -Path $downloads | Out-Null
$archive = Join-Path $downloads "$name.tar.bz2"
$sha = 'F170013B4716E41B62B9BFD809687C207CEF798EF9BC6534D524E17AF9B6561A'
if (!(Test-Path -LiteralPath $archive) -or (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha) {
    $uri = "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/$name.tar.bz2"
    curl.exe --fail --location --retry 2 --show-error --progress-bar --output "$archive.part" $uri
    if ($LASTEXITCODE -ne 0) { throw "Download failed for $name ($LASTEXITCODE)" }
    if ((Get-FileHash -LiteralPath "$archive.part" -Algorithm SHA256).Hash -ne $sha) {
        throw "SHA-256 mismatch for $name"
    }
    Move-Item -LiteralPath "$archive.part" -Destination $archive -Force
}
$members = $files | ForEach-Object { "$name/$_" }
tar.exe -xf $archive -C $models @members
if ($LASTEXITCODE -ne 0) { throw "Extraction failed for $name ($LASTEXITCODE)" }
Write-Host "Installed the local English custom wake model under $models."
