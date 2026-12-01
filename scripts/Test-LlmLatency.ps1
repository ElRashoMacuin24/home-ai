param(
    [ValidateRange(1, 200)][int]$Runs = 20,
    [ValidateRange(0.001, 10000)][double]$MaxP95TtftMs = 300,
    [string]$Report = '.local/llm-bench.json'
)

$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '..')
try {
    $limit = $MaxP95TtftMs.ToString([System.Globalization.CultureInfo]::InvariantCulture)
    cargo run --locked --release -- bench-llm --runs $Runs --report $Report --max-p95-ttft-ms $limit
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
