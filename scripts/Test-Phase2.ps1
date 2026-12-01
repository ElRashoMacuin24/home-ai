param(
    [string]$OutputId,
    [string]$Config = 'config/default.json',
    [string]$Report = '.local/phase2-replay.json'
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    & ./scripts/New-Phase2Fixtures.ps1
    $app = './target/release/home-ai.exe'
    if (!(Test-Path -LiteralPath $app -PathType Leaf)) { throw 'Run scripts/Setup-Phase2.ps1 first.' }
    $clips = @(
        '.local/turn-fixtures/other-2.wav', '.local/turn-fixtures/wake-command.wav',
        '.local/phase2-fixtures/remember.wav', '.local/phase2-fixtures/recall.wav',
        '.local/phase2-fixtures/tools.wav', '.local/phase2-fixtures/deep.wav',
        '.local/phase2-fixtures/continuation.wav', '.local/phase2-fixtures/timer.wav'
    )
    $arguments = @('--config', $Config, 'voice-replay', '--wake', '--wait-seconds', 5)
    if ($OutputId) { $arguments += '--output-id', $OutputId }
    & $app @arguments @clips > $Report
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $records = @(Get-Content -Raw -LiteralPath $Report | ConvertFrom-Json)
    $wake = @($records | Where-Object { $_.context.kind -eq 'wake' })
    if ($wake.Count -ne 1 -or $records[0].context.kind -ne 'wake' -or
        $null -eq $wake[0].timings.offsets_us.wake_detected) { throw 'Wake or negative-control replay failed.' }
    $ack = $wake[0].timings.offsets_us.wake_acknowledged
    if ($wake[0].context.acknowledgement -eq 'audio_estimate') {
        if ($null -eq $ack) { throw 'Audible wake cue did not reach playback.' }
    } elseif ($wake[0].context.acknowledgement -ne 'silent' -or $null -ne $ack) {
        throw 'Muted wake produced an invalid audio acknowledgement.'
    }
    $recall = $records | Where-Object { $_.context.route -eq 'recall' } | Select-Object -First 1
    $tools = @($records | ForEach-Object tool_calls)
    $stored = $tools | Where-Object { $_.name -eq 'remember' -and $_.result } | Select-Object -First 1
    if (!$recall -or !$stored -or $stored.arguments.text -notmatch '\bBLUE\b' -or
        $recall.spoken_response -notmatch [regex]::Escape($stored.arguments.text.TrimEnd('.'))) {
        throw 'Stored fact did not survive verbatim voice recall.'
    }
    if (!($tools | Where-Object { $_.name -eq 'calculate' -and $_.result.value -eq 84 }) -or
        !($tools | Where-Object { $_.name -eq 'local_time' -and $_.result.time })) { throw 'Parallel calculation and clock calls failed.' }
    $deep = $records | Where-Object { $_.context.route -eq 'deep' } | Select-Object -First 1
    if (!$deep -or @($deep.context.subagents | Where-Object { $_.text -and !$_.error }).Count -ne 2 -or
        $deep.status -ne 'completed') { throw 'Deep model and specialist replay failed.' }
    if (!($tools | Where-Object { $_.name -eq 'timer' -and $_.result.id }) -or
        !($records | Where-Object { $_.context.kind -eq 'proactive' -and $_.spoken_response -match 'Timer finished' })) {
        throw 'Timer scheduling or proactive playback failed.'
    }
    $continuation = $records | Where-Object { $_.transcript -match 'KITCHEN.+PANTRY' } | Select-Object -First 1
    if (!$continuation -or $null -eq $continuation.timings.offsets_us.speculation_cancelled) {
        throw 'The continuation fixture did not stay in one turn and discard its earlier draft.'
    }
    Write-Host "Phase 2 voice replay passed. Report saved to $Report."
} finally {
    Pop-Location
}
