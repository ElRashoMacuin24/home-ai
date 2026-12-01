param(
    [ValidateRange(1, 50)][int]$Runs = 10,
    [ValidateRange(1, 60000)][int]$MaxP50TtfaMs = 700,
    [ValidateRange(1, 60000)][int]$MaxP95TtfaMs = 1000,
    [ValidateRange(1, 60000)][int]$MaxBargeMs = 100,
    [ValidateRange(0.02, 1.0)][double]$Gain = 0.12,
    [switch]$UseSonar,
    [string]$FeedId,
    [string]$InputId,
    [string]$OutputId,
    [string]$Utterance,
    [string]$Interruption,
    [string]$Config = 'config/default.json',
    [string]$Profile,
    [string]$VoiceReference,
    [switch]$StockVoice,
    [string]$Report = '.local/voice-bench.json',
    [switch]$Display,
    [string]$RenderReport,
    [string]$Screenshot
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    $app = Join-Path $root 'target/release/home-ai.exe'
    if (!(Test-Path -LiteralPath $app -PathType Leaf)) {
        throw 'Run scripts/Setup-Voice.ps1 to build home-ai and its speech worker.'
    }
    if ($UseSonar) {
        if ($FeedId) { throw 'Choose either -UseSonar or an explicit -FeedId.' }
        $probe = & $app probe
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        $audio = (($probe -join "`n") | ConvertFrom-Json).audio
        if ($audio.PSObject.Properties['error']) { throw "Audio device probe failed: $($audio.error)" }
        $sonarName = '^SteelSeries Sonar - Microphone(?:\s*\(|$)'
        $feed = @($audio.devices.outputs | Where-Object name -Match $sonarName)
        if ($feed.Count -ne 1) { throw 'Could not select a unique Sonar microphone render endpoint. Use -FeedId and -InputId with the IDs from probe.' }
        $FeedId = $feed[0].id
        if (!$InputId) {
            $inputs = @($audio.devices.inputs | Where-Object name -Match $sonarName)
            $mic = @($inputs | Where-Object is_default)
            if ($mic.Count -eq 0) { $mic = $inputs }
            if ($mic.Count -ne 1) { throw 'Could not select a unique Sonar microphone input. Use -InputId with the recording endpoint ID from probe.' }
            $InputId = $mic[0].id
        }
        if (!$OutputId) {
            $OutputId = ($audio.devices.outputs | Where-Object is_default | Select-Object -First 1).id
        }
    }
    if ($InputId -and !$FeedId) { throw '-InputId requires -FeedId or -UseSonar.' }
    if ($FeedId -and $FeedId -eq $OutputId) { throw 'Choose separate audio feed and reply output endpoints.' }

    $benchArgs = @(
        '--config', $Config, 'voice-bench', '--runs', $Runs,
        '--gain', $Gain.ToString([System.Globalization.CultureInfo]::InvariantCulture),
        '--report', $Report, '--max-p50-ttfa-ms', $MaxP50TtfaMs,
        '--max-p95-ttfa-ms', $MaxP95TtfaMs, '--max-barge-ms', $MaxBargeMs
    )
    if ($Profile) { $benchArgs += '--profile', $Profile }
    if ($VoiceReference) { $benchArgs += '--voice-reference', $VoiceReference }
    if ($StockVoice) { $benchArgs += '--stock-voice' }
    if ($FeedId) { $benchArgs += '--feed-id', $FeedId }
    if ($InputId) { $benchArgs += '--input-id', $InputId }
    if ($OutputId) { $benchArgs += '--output-id', $OutputId }
    if ($Utterance) { $benchArgs += '--utterance', $Utterance }
    if ($Interruption) { $benchArgs += '--interruption', $Interruption }
    if ($Display -or $RenderReport -or $Screenshot) { $benchArgs += '--display' }
    if ($RenderReport) { $benchArgs += '--render-report', $RenderReport }
    if ($Screenshot) { $benchArgs += '--screenshot', $Screenshot }
    & $app @benchArgs
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
