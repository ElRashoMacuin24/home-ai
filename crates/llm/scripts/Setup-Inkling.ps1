param(
    [switch]$RuntimeOnly
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../../..')).Path
$cache = Join-Path $root '.local/downloads'
$runtime = Join-Path $root '.local/llama-b12600-cuda-13.5'
$models = Join-Path $root '.local/models'

function Test-VerifiedFile([string]$Path, [long]$Size, [string]$Sha256) {
    return (Test-Path -LiteralPath $Path -PathType Leaf) -and
        (Get-Item -LiteralPath $Path).Length -eq $Size -and
        (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -eq $Sha256
}

function Get-VerifiedFile([string]$Uri, [string]$Destination, [long]$Size, [string]$Sha256) {
    if (Test-VerifiedFile $Destination $Size $Sha256) { return }

    $partial = "$Destination.part"
    if (!(Test-VerifiedFile $partial $Size $Sha256)) {
        $resume = @()
        if (Test-Path -LiteralPath $partial -PathType Leaf) {
            $length = (Get-Item -LiteralPath $partial).Length
            if ($length -gt 0 -and $length -lt $Size) { $resume = @('--continue-at', '-') }
        }

        Write-Host "Downloading $(Split-Path -Leaf $Destination)"
        curl.exe --fail --location --retry 2 --show-error --progress-bar @resume --output $partial $Uri
        if ($resume.Count -and $LASTEXITCODE -eq 33) {
            curl.exe --fail --location --retry 2 --show-error --progress-bar --output $partial $Uri
        }
        if ($LASTEXITCODE -ne 0) { throw "Download failed for $Uri ($LASTEXITCODE)." }
        if (!(Test-VerifiedFile $partial $Size $Sha256)) {
            throw "Size or SHA-256 mismatch for $Uri. Run the installer again to replace a corrupt download."
        }
    }
    Move-Item -LiteralPath $partial -Destination $Destination -Force
}

function Test-InklingRuntime([string]$Directory) {
    foreach ($file in @('llama-server.exe', 'ggml-cuda.dll', 'cudart64_13.dll', 'cublas64_13.dll', 'cublasLt64_13.dll')) {
        if (!(Test-Path -LiteralPath (Join-Path $Directory $file) -PathType Leaf)) { return $false }
    }
    # llama-server prints its version to stderr on a successful exit.
    $ErrorActionPreference = 'Continue'
    $version = & (Join-Path $Directory 'llama-server.exe') --version 2>&1 | Out-String
    return $LASTEXITCODE -eq 0 -and $version -match 'build 12600, commit 29b52d398\b'
}

if (!(Test-InklingRuntime $runtime)) {
    New-Item -ItemType Directory -Path $cache, $runtime -Force | Out-Null
    $release = 'https://github.com/ggml-org/llama.cpp/releases/download/b12600'
    $binaryZip = 'llama-b12600-bin-win-cuda-13.5-x64.zip'
    $cudaZip = 'cudart-llama-bin-win-cuda-13.5-x64.zip'
    $binaryArchive = Join-Path $cache $binaryZip
    $cudaArchive = Join-Path $cache $cudaZip
    Get-VerifiedFile "$release/$binaryZip" $binaryArchive 225604843 '6c3d4724732b1a520e7e100585a0928e5a27521cd6d022fbab4b573dd1c0b52a'
    Get-VerifiedFile "$release/$cudaZip" $cudaArchive 426314199 'c2bf4cc202bfbaaa7a0b75f5082457c3811326947bb216059b72839d844e9cba'
    foreach ($archive in @($binaryArchive, $cudaArchive)) {
        tar.exe -xf $archive -C $runtime
        if ($LASTEXITCODE -ne 0) { throw "Extraction failed for $archive ($LASTEXITCODE)." }
    }
    if (!(Test-InklingRuntime $runtime)) { throw "The Inkling CUDA runtime failed its version check." }
}
Write-Host "Inkling CUDA runtime ready at $runtime"

if (!$RuntimeOnly) {
    New-Item -ItemType Directory -Path $models -Force | Out-Null
    $modelFile = 'Inkling-2-Mini-Uncensored-AD-Q4_K.gguf'
    $revision = '82b34b9b0e5bc2e3e7b6d617ec8cc3e0f9692ee2'
    $modelUri = "https://huggingface.co/AtomicChat/Inkling-2-Mini-Uncensored/resolve/$revision/${modelFile}?download=true"
    $modelPath = Join-Path $models $modelFile
    Get-VerifiedFile $modelUri $modelPath 16525559776 '36e99f1f56ca33cb356f19d7e3822938f65af1cde978ad13170238928d4c955f'
    Write-Host "Verified Inkling model ready at $modelPath"
}
