param([ValidateSet('Dense', 'MoE', 'Both')][string]$Model = 'MoE')

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$destination = Join-Path $root '.local/models'
New-Item -ItemType Directory -Force -Path $destination | Out-Null
$weights = @(
    @{ tier = 'Dense'; repo = 'Qwen3-8B-GGUF'; revision = '7c41481f57cb95916b40956ab2f0b139b296d974'; file = 'Qwen3-8B-Q8_0.gguf'; hash = '408b955510e196121c1c375201744783b5c9a43c7956d73fc78df54c66e883d6' },
    @{ tier = 'MoE'; repo = 'Qwen3-30B-A3B-GGUF'; revision = 'e4d4bafdfb96a411a163846265362aceb0b9c63a'; file = 'Qwen3-30B-A3B-Q4_K_M.gguf'; hash = '0d003f6662faee786ed5da3e31b29c978de5ae5d275c8794c606a7f3c01aa8f5' }
)
foreach ($entry in $weights) {
    if ($Model -ne 'Both' -and $entry.tier -ne $Model) { continue }
    $path = Join-Path $destination $entry.file
    if ((Test-Path -LiteralPath $path -PathType Leaf) -and
        (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -eq $entry.hash) { continue }
    $uri = "https://huggingface.co/Qwen/$($entry.repo)/resolve/$($entry.revision)/$($entry.file)?download=true"
    curl.exe --fail --location --retry 2 --progress-bar --output "$path.part" $uri
    if ($LASTEXITCODE -ne 0) { throw "Could not download $($entry.file) ($LASTEXITCODE)" }
    if ((Get-FileHash -LiteralPath "$path.part" -Algorithm SHA256).Hash -ne $entry.hash) {
        throw "SHA-256 mismatch for $($entry.file)"
    }
    Move-Item -Force -LiteralPath "$path.part" -Destination $path
    Write-Host "Installed $($entry.file)."
}
