param(
    [ValidateRange(1, 50)][int]$Runs = 10,
    [ValidateRange(1, 60000)][int]$MaxWakeMs = 50,
    [switch]$UseSonar,
    [switch]$Display,
    [string]$FeedId,
    [string]$InputId,
    [string]$OutputId,
    [string]$Utterance = '.local/turn-fixtures/wake-1.wav',
    [string]$Config = 'config/default.json',
    [string]$Report = '.local/wake-bench.json',
    [string]$RenderReport = '.local/wake-render.json'
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    $app = Join-Path $root 'target/release/home-ai.exe'
    if (!(Test-Path -LiteralPath $app -PathType Leaf)) {
        throw 'Run scripts/Setup-Voice.ps1 to build home-ai and its speech worker.'
    }
    if (!(Test-Path -LiteralPath $Utterance -PathType Leaf)) {
        throw 'Run crates/turn/scripts/New-TurnFixtures.ps1 for the default wake clip, or pass a mono WAV with -Utterance.'
    }
    if ($UseSonar -and $FeedId) { throw 'Choose either -UseSonar or an explicit -FeedId.' }
    if (!$FeedId) {
        $probe = & $app probe
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        $audio = (($probe -join "`n") | ConvertFrom-Json).audio
        if ($audio.PSObject.Properties['error']) { throw "Audio device probe failed: $($audio.error)" }
        $sonarName = '^SteelSeries Sonar - Microphone(?:\s*\(|$)'
        $feed = @($audio.devices.outputs | Where-Object name -Match $sonarName)
        if ($feed.Count -ne 1) { throw 'Could not select the Sonar microphone render endpoint. Pass -FeedId and -InputId from probe.' }
        $FeedId = $feed[0].id
        if (!$InputId) {
            $inputs = @($audio.devices.inputs | Where-Object name -Match $sonarName)
            $mic = @($inputs | Where-Object is_default)
            if ($mic.Count -eq 0) { $mic = $inputs }
            if ($mic.Count -ne 1) { throw 'Could not select the Sonar recording endpoint. Pass -InputId from probe.' }
            $InputId = $mic[0].id
        }
    }
    if (!$InputId) { throw 'Specify the recording endpoint with -InputId when using -FeedId.' }

    $benchArgs = @(
        '--config', $Config, 'wake-bench', '--runs', $Runs, '--max-wake-ms', $MaxWakeMs,
        '--utterance', $Utterance, '--report', $Report, '--feed-id', $FeedId, '--input-id', $InputId
    )
    if ($OutputId) { $benchArgs += '--output-id', $OutputId }
    if ($Display) { $benchArgs += '--display', '--render-report', $RenderReport }
    & $app @benchArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    if ($Display) {
        $render = Get-Content -Raw -LiteralPath $RenderReport | ConvertFrom-Json
        $wake = $render.wake_to_present_ms
        if ($wake.samples -ne $Runs -or $null -eq $wake.max) {
            throw "Expected $Runs native wake presents, observed $($wake.samples)."
        }
        Write-Host ('Wake to native present p50 {0:F2} ms, p95 {1:F2} ms, max {2:F2} ms' -f $wake.p50, $wake.p95, $wake.max)
        if ($wake.max -gt $MaxWakeMs) {
            throw ('Maximum wake-to-present latency {0:F2} ms exceeds {1} ms.' -f $wake.max, $MaxWakeMs)
        }
    }
} finally {
    Pop-Location
}
