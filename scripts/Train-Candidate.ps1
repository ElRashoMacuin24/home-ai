param(
    [Parameter(Mandatory)][ValidateSet('lora','draft','surgery')][string]$Kind,
    [Parameter(Mandatory)][string]$Dataset,
    [Parameter(Mandatory)][string]$Output,
    [ValidateRange(1, 10000)][int]$Steps = 40,
    [ValidateRange(32, 2048)][int]$MaxLength = 256,
    [ValidateRange(1, 64)][int]$Rank = 8,
    [double]$LearningRate = 0.0003,
    [string]$Failures,
    [string]$Proposal,
    [switch]$Compact
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    $python = Join-Path $root '.local/training-venv/Scripts/python.exe'
    if (!(Test-Path -LiteralPath $python -PathType Leaf)) {
        throw 'Run scripts/Setup-Training.ps1 before training a candidate.'
    }
    $model = if ($Kind -eq 'draft') { '.local/models/training/Qwen3-0.6B' } else { '.local/models/training/Qwen3-1.7B' }
    $arguments = @('crates/trainer/runtime/train.py', '--kind', $Kind, '--model', $model, '--dataset', $Dataset,
        '--output', $Output, '--steps', $Steps, '--max-length', $MaxLength, '--rank', $Rank,
        '--learning-rate', $LearningRate.ToString([Globalization.CultureInfo]::InvariantCulture))
    if ($Compact) { $arguments += '--compact' }
    if ($Failures) { $arguments += '--failures', $Failures }
    if ($Proposal) { $arguments += '--proposal', $Proposal }
    & $python @arguments
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
