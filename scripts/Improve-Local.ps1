param(
    [ValidateSet('lora','draft','surgery')][string]$Kind = 'lora',
    [string]$Dataset,
    [string[]]$Logs = @('.local/turns.jsonl'),
    [string]$Model = '.local/models/Qwen3-1.7B-Q8_0.gguf',
    [string]$Registry = '.local/training/registry.json',
    [ValidateRange(1, 10000)][int]$Steps = 40,
    [ValidateRange(1, 20)][int]$Repeats = 3,
    [ValidateRange(1024, 65535)][int]$Port = 8094,
    [string]$Failures,
    [string]$Proposal,
    [string]$EvidenceGraph = '.local/exploration.redb',
    [string]$User = 'local',
    [switch]$KeepCandidate
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$modelProcess = $null

function Quote-Argument([string]$Value) {
    $escaped = $Value -replace '(\\*)"', '${1}${1}\"'
    $escaped = $escaped -replace '(\\+)$', '${1}${1}'
    '"' + $escaped + '"'
}

function Start-EvaluationModel($Deployment, [string]$Log) {
    $arguments = @('--offline','--host','127.0.0.1','--port',$Port,'--no-ui',
        '--model',$Deployment.model,'--gpu-layers','all','--parallel','1','--ctx-size','4096',
        '--flash-attn','on','--temp','0','--cache-ram','0','--no-cache-idle-slots')
    if ($Deployment.adapter) { $arguments += '--lora', $Deployment.adapter }
    if ($Deployment.draft) {
        $speculation = if ($Deployment.speculation -and $Deployment.speculation -ne 'none') { $Deployment.speculation } else { 'draft-simple' }
        $width = if ($Deployment.draft_tokens) { $Deployment.draft_tokens } else { 3 }
        $arguments += '--model-draft', $Deployment.draft, '--gpu-layers-draft', 'all',
            '--spec-type', $speculation, '--spec-draft-n-max', $width
    }
    $line = ($arguments | ForEach-Object { Quote-Argument ([string]$_) }) -join ' '
    $process = Start-Process -FilePath (Join-Path $root '.local/llama-b12308-cuda-13.5/llama-server.exe') `
        -ArgumentList $line -WorkingDirectory $root -WindowStyle Hidden -PassThru `
        -RedirectStandardOutput "$Log.out" -RedirectStandardError "$Log.err"
    $deadline = [DateTime]::UtcNow.AddSeconds(40)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($process.HasExited) { throw "Evaluation model exited. See $Log.err." }
        try {
            $health = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/health" -TimeoutSec 2
            if ($health.status -eq 'ok') { return $process }
        } catch { }
        Start-Sleep -Milliseconds 150
    }
    Stop-Process -InputObject $process -ErrorAction SilentlyContinue
    throw 'Evaluation model did not become ready.'
}

function Stop-EvaluationModel($Process) {
    if ($null -ne $Process -and !$Process.HasExited) {
        Stop-Process -InputObject $Process
        $null = $Process.WaitForExit(5000)
    }
}

function Evaluate($Deployment, [string]$Manifest, [string]$Report) {
    $arguments = @('run','--endpoint',"http://127.0.0.1:$Port",'--model',$Deployment.model,
        '--dataset-manifest',$Manifest,'--report',$Report,'--repeats',$Repeats)
    if ($Deployment.adapter) { $arguments += '--adapter', $Deployment.adapter }
    if ($Deployment.draft) { $arguments += '--draft', $Deployment.draft }
    if ($Deployment.compact_prompt) { $arguments += '--compact' }
    & './target/release/home-evals.exe' @arguments > "$Report.log"
    if ($LASTEXITCODE -ne 0) { throw "Model evaluation failed. See $Report.log." }
}

Push-Location $root
try {
    $id = "$Kind-$([Guid]::NewGuid().ToString('N').Substring(0,12))"
    $run = Join-Path $root ".local/training/runs/$id"
    $null = New-Item -ItemType Directory -Path $run -Force
    if (!(Test-Path -LiteralPath $Registry)) {
        & './target/release/home-trainer.exe' init --registry $Registry --model $Model > (Join-Path $run 'registry-init.json')
        if ($LASTEXITCODE -ne 0) { throw 'Model registry initialization failed.' }
    }
    $deploymentJson = & './target/release/home-trainer.exe' deployment --registry $Registry
    if ($LASTEXITCODE -ne 0) { throw 'Active deployment verification failed.' }
    $active = ($deploymentJson -join "`n") | ConvertFrom-Json
    if (!$Dataset) {
        $Dataset = Join-Path $run 'dataset'
        & './target/release/home-evals.exe' dataset --base-model $active.model --output $Dataset @Logs > (Join-Path $run 'dataset-build.json')
        if ($LASTEXITCODE -ne 0) { throw 'Dataset build failed. See dataset-build.json and the selected local logs.' }
    }
    $manifest = (Resolve-Path (Join-Path $Dataset 'manifest.json')).Path
    $baselineReport = Join-Path $run 'baseline-eval.json'
    $modelProcess = Start-EvaluationModel $active (Join-Path $run 'baseline-server')
    Evaluate $active $manifest $baselineReport
    Stop-EvaluationModel $modelProcess
    $modelProcess = $null

    $output = Join-Path $run 'candidate'
    $arguments = @('train','--kind',$Kind,'--dataset',$Dataset,'--output',$output,'--steps',$Steps)
    if ($Failures) { $arguments += '--failures', $Failures }
    if ($Proposal) { $arguments += '--proposal', $Proposal }
    if ($active.compact_prompt) { $arguments += '--compact' }
    & './target/release/home-trainer.exe' @arguments > (Join-Path $run 'training.log')
    if ($LASTEXITCODE -ne 0) { throw 'Training failed. See training.log.' }
    $artifact = Join-Path $output $(if ($Kind -eq 'draft') { 'model.gguf' } else { 'adapter.gguf' })
    & './target/release/home-trainer.exe' stage --registry $Registry --id $id --kind $Kind --base $active.model `
        --artifact $artifact --dataset-manifest $manifest --training-manifest (Join-Path $output 'training-manifest.json') > (Join-Path $run 'staged.json')
    if ($LASTEXITCODE -ne 0) { throw 'Candidate provenance verification failed.' }
    $candidate = [pscustomobject]@{
        model=$active.model; adapter=$null; draft=$null; compact_prompt=$active.compact_prompt
        speculation=$(if ($active.draft) { $active.speculation } else { 'draft-simple' })
        draft_tokens=$(if ($active.draft) { $active.draft_tokens } else { 3 })
    }
    if ($Kind -eq 'draft') { $candidate.draft = $artifact } else { $candidate.adapter = $artifact }
    $candidateReport = Join-Path $run 'candidate-eval.json'
    $modelProcess = Start-EvaluationModel $candidate (Join-Path $run 'candidate-server')
    Evaluate $candidate $manifest $candidateReport
    $repairReport = $null
    if ($Kind -eq 'surgery') {
        if (!$Failures) { throw 'Experimental surgery needs its reproducible development failures.' }
        $repairReport = Join-Path $run 'repair-eval.json'
        & './target/release/home-evals.exe' repair --endpoint "http://127.0.0.1:$Port" --model $candidate.model `
            --adapter $candidate.adapter --cases $Failures --report $repairReport --repeats $Repeats > "$repairReport.log"
        if (!(Test-Path -LiteralPath $repairReport)) { throw 'The experimental repair evaluation did not produce a report.' }
    }
    Stop-EvaluationModel $modelProcess
    $modelProcess = $null
    $gateArguments = @('gate','--registry',$Registry,'--candidate',$id,
        '--baseline-report',$baselineReport,'--candidate-report',$candidateReport)
    if ($repairReport) { $gateArguments += '--repair-report', $repairReport }
    & './target/release/home-trainer.exe' @gateArguments > (Join-Path $run 'gate.json')
    $state = Get-Content -Raw -LiteralPath $Registry | ConvertFrom-Json
    $gate = $state.gates.PSObject.Properties[$id].Value
    if ($null -eq $gate) { throw 'Evaluation gate could not be recorded.' }
    $promoted = $false
    if ($gate.passed -and !$KeepCandidate) {
        & './target/release/home-trainer.exe' promote --registry $Registry --candidate $id > (Join-Path $run 'promotion.json')
        if ($LASTEXITCODE -ne 0) { throw 'The active deployment changed before promotion.' }
        $promoted = $true
    }
    $summary = @{ candidate=$id; run=$run; gate_passed=$gate.passed; promoted=$promoted; gate=$gate.outcome }
    [IO.File]::WriteAllText((Join-Path $run 'summary.json'), ($summary | ConvertTo-Json -Depth 12))
    & './target/release/home-security.exe' --database $EvidenceGraph --user $User record --kind training `
        --artifact (Join-Path $run 'summary.json') > (Join-Path $run 'evidence-graph.json')
    if ($LASTEXITCODE -ne 0) { Write-Warning 'The run is saved. Import summary.json into the evidence graph after its current writer exits.' }
    $summary | ConvertTo-Json -Depth 12
} finally {
    Stop-EvaluationModel $modelProcess
    Pop-Location
}
