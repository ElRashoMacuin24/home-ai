param([string]$Voice = 'Microsoft Zira Desktop')

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
& (Join-Path $root 'crates/turn/scripts/New-TurnFixtures.ps1')
$folder = Join-Path $root '.local/phase2-fixtures'
New-Item -ItemType Directory -Force -Path $folder | Out-Null
Add-Type -AssemblyName System.Speech

$clips = [ordered]@{
    'remember' = 'Remember that blue is the color of my bicycle lock.'
    'recall' = 'What do you remember about my bicycle lock?'
    'tools' = 'Calculate twelve times seven and tell me the current time.'
    'timer' = 'Set a timer for two seconds.'
    'deep' = 'Compare two approaches to household energy savings and explain the tradeoffs.'
}
$speaker = [System.Speech.Synthesis.SpeechSynthesizer]::new()
try {
    $speaker.SelectVoice($Voice)
    $format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(
        16000,
        [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
        [System.Speech.AudioFormat.AudioChannel]::Mono
    )
    foreach ($clip in $clips.GetEnumerator()) {
        $speaker.SetOutputToWaveFile((Join-Path $folder "$($clip.Key).wav"), $format)
        $speaker.Speak($clip.Value)
    }
    $speaker.SetOutputToWaveFile((Join-Path $folder 'continuation.wav'), $format)
    $continuation = [System.Speech.Synthesis.PromptBuilder]::new()
    $continuation.AppendText('Tell me a simple way to clean the kitchen and')
    $continuation.AppendBreak([TimeSpan]::FromMilliseconds(180))
    $continuation.AppendText('organize the pantry.')
    $speaker.Speak($continuation)
    $speaker.SetOutputToNull()
} finally {
    $speaker.Dispose()
}
Write-Host "Saved local Phase 2 replay WAVs in $folder."
