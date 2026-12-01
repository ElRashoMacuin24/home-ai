$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$cache = Join-Path $root '.local/downloads'
$runtime = Join-Path $root '.local/llama-b12308-cuda-13.5'
$models = Join-Path $root '.local/models'
New-Item -ItemType Directory -Path $cache, $runtime, $models -Force | Out-Null

function Get-VerifiedFile([string]$Uri, [string]$Destination, [string]$Sha256) {
    if ((Test-Path -LiteralPath $Destination) -and
        (Get-FileHash -LiteralPath $Destination -Algorithm SHA256).Hash -eq $Sha256) {
        return
    }
    $partial = "$Destination.part"
    curl.exe --fail --location --retry 2 --show-error --progress-bar --output $partial $Uri
    if ($LASTEXITCODE -ne 0) { throw "Download failed for $Uri ($LASTEXITCODE)" }
    if ((Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash -ne $Sha256) {
        throw "SHA-256 mismatch for $Uri"
    }
    Move-Item -LiteralPath $partial -Destination $Destination -Force
}

$release = 'https://github.com/ggml-org/llama.cpp/releases/download/b12308'
$binaryZip = 'llama-b12308-bin-win-cuda-13.5-x64.zip'
$dllZip = 'cudart-llama-bin-win-cuda-13.5-x64.zip'
$binaryArchive = Join-Path $cache $binaryZip
$dllArchive = Join-Path $cache $dllZip
Get-VerifiedFile "$release/$binaryZip" $binaryArchive 'fe8dfd070eb591eaae8bf383a7191969051d3314d4449913274d219dc97acc5f'
Get-VerifiedFile "$release/$dllZip" $dllArchive 'c2bf4cc202bfbaaa7a0b75f5082457c3811326947bb216059b72839d844e9cba'
foreach ($archive in @($binaryArchive, $dllArchive)) {
    tar.exe -xf $archive -C $runtime
    if ($LASTEXITCODE -ne 0) { throw "Extraction failed for $archive ($LASTEXITCODE)" }
}

$modelFile = 'Qwen3-1.7B-Q8_0.gguf'
$revision = '90862c4b9d2787eaed51d12237eafdfe7c5f6077'
$modelUri = "https://huggingface.co/Qwen/Qwen3-1.7B-GGUF/resolve/$revision/${modelFile}?download=true"
Get-VerifiedFile $modelUri (Join-Path $models $modelFile) '061b54daade076b5d3362dac252678d17da8c68f07560be70818cace6590cb1a'

Write-Host "Installed verified CUDA runtime and model under $(Join-Path $root '.local')."
