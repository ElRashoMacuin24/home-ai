param(
    [Parameter(Mandatory)][string]$Failures,
    [Parameter(Mandatory)][string]$Output,
    [string]$BaseModel = '.local/models/Qwen3-1.7B-Q8_0.gguf',
    [string]$Model = '.local/models/training/Qwen3-1.7B',
    [string]$Config = 'config/default.json',
    [string]$Endpoint
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    $python = Join-Path $root '.local/training-venv/Scripts/python.exe'
    if (!(Test-Path -LiteralPath $python -PathType Leaf)) {
        throw 'Run scripts/Setup-Training.ps1 before proposing a repair.'
    }
    $arguments = @('crates/trainer/runtime/propose_repair.py', '--failures', $Failures, '--output', $Output,
        '--base-model', $BaseModel, '--model', $Model, '--config', $Config)
    if ($Endpoint) { $arguments += '--endpoint', $Endpoint }
    & $python @arguments
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
