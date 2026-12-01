param(
    [ValidateRange(1, 65535)][int]$Port = 8080,
    [string]$ModelPath,
    [ValidateRange(1, 8)][int]$Slots = 1,
    [ValidateRange(512, 16384)][int]$ContextPerSlot = 4096,
    [string]$AdapterPath,
    [string]$DraftModelPath,
    [ValidateSet('none', 'draft-simple', 'ngram-simple', 'draft-simple,ngram-simple')][string]$Speculation = 'none',
    [ValidateRange(1, 16)][int]$DraftTokens = 3,
    [string]$RegistryPath,
    [switch]$NoAutoRollback
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$runtime = Join-Path $root '.local/llama-b12308-cuda-13.5'
$server = Join-Path $runtime 'llama-server.exe'
if ($RegistryPath) {
    if ($ModelPath -or $AdapterPath -or $DraftModelPath) { throw 'Registry deployment already selects the model artifacts.' }
    $trainer = Join-Path $root 'target/release/home-trainer.exe'
    if (!(Test-Path -LiteralPath $trainer -PathType Leaf)) { throw 'Build the home-trainer release binary first.' }
    $deploymentJson = & $trainer deployment --registry $RegistryPath
    if ($LASTEXITCODE -ne 0 -and !$NoAutoRollback) {
        $state = Get-Content -Raw -LiteralPath $RegistryPath | ConvertFrom-Json
        if ($state.previous) {
            & $trainer rollback --registry $RegistryPath --expected-current $state.active | Out-Host
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
            $deploymentJson = & $trainer deployment --registry $RegistryPath
        }
    }
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $deployment = ($deploymentJson -join "`n") | ConvertFrom-Json
    $ModelPath = $deployment.model
    $AdapterPath = $deployment.adapter
    $DraftModelPath = $deployment.draft
    if ($PSBoundParameters.ContainsKey('Speculation') -and $Speculation -ne $deployment.speculation) {
        throw 'Registry launch uses the decoding profile measured by its evaluation.'
    }
    if ($PSBoundParameters.ContainsKey('DraftTokens') -and $DraftTokens -ne $deployment.draft_tokens) {
        throw 'Registry launch uses the draft width measured by its evaluation.'
    }
    $Speculation = $deployment.speculation
    $DraftTokens = $deployment.draft_tokens
    Write-Host "Starting registered candidate $($deployment.candidate), generation $($deployment.generation)."
}
if (-not $ModelPath) {
    $ModelPath = Join-Path $root '.local/models/Qwen3-1.7B-Q8_0.gguf'
}
if (-not ((Test-Path -LiteralPath $server -PathType Leaf) -and (Test-Path -LiteralPath $ModelPath -PathType Leaf))) {
    throw 'CUDA runtime or model is missing. Run crates/llm/scripts/Setup-Cuda.ps1 first.'
}
$model = (Resolve-Path -LiteralPath $ModelPath).ProviderPath
$extraArgs = @()
if ($AdapterPath) { $extraArgs += '--lora', (Resolve-Path -LiteralPath $AdapterPath).ProviderPath }
if ($DraftModelPath) {
    $extraArgs += '--model-draft', (Resolve-Path -LiteralPath $DraftModelPath).ProviderPath, '--gpu-layers-draft', 'all'
    if ($Speculation -eq 'none') { $Speculation = 'draft-simple' }
}
if ($Speculation -match 'draft-simple' -and !$DraftModelPath) { throw 'draft-simple requires a draft model.' }
if ($Speculation -ne 'none') {
    $extraArgs += '--spec-type', $Speculation, '--spec-draft-n-max', $DraftTokens
}
& $server --offline --host 127.0.0.1 --port $Port --no-ui --model $model `
    --cors-origins "http://127.0.0.1:$Port" --no-cors-credentials `
    --gpu-layers all --parallel $Slots --ctx-size ($Slots * $ContextPerSlot) --flash-attn on --temp 0 `
    --cache-ram 0 --no-cache-idle-slots --log-verbosity 4 @extraArgs
$serverExit = $LASTEXITCODE
if ($RegistryPath -and !$NoAutoRollback -and $serverExit -notin @(0, 130, -1073741510)) {
    $state = Get-Content -Raw -LiteralPath $RegistryPath | ConvertFrom-Json
    if ($state.active -eq $deployment.candidate -and $state.previous) {
        Write-Host 'The registered model stopped unexpectedly. Restoring its previous deployment.'
        & $trainer rollback --registry $RegistryPath --expected-current $deployment.candidate | Out-Host
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        & $PSCommandPath -Port $Port -Slots $Slots -ContextPerSlot $ContextPerSlot -RegistryPath $RegistryPath -NoAutoRollback
        exit $LASTEXITCODE
    }
}
exit $serverExit
