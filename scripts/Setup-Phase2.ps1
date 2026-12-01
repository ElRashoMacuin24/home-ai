$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    & ./crates/llm/scripts/Setup-Cuda.ps1
    & ./crates/llm/scripts/Setup-Tiers.ps1
    & ./crates/turn/scripts/Setup-Turn.ps1
    & ./scripts/Setup-Voice.ps1
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
