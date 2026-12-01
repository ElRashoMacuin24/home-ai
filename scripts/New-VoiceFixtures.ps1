param([string]$Voice = 'Microsoft Zira Desktop')

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$folder = Join-Path $root '.local/voice-fixtures'
New-Item -ItemType Directory -Force -Path $folder | Out-Null
Add-Type -AssemblyName System.Speech

$speaker = [System.Speech.Synthesis.SpeechSynthesizer]::new()
try {
    $speaker.SelectVoice($Voice)
    $format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(
        16000,
        [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
        [System.Speech.AudioFormat.AudioChannel]::Mono
    )
    $speaker.SetOutputToWaveFile((Join-Path $folder 'question.wav'), $format)
    $speaker.Speak('Describe three ways to save water at home.')
    $speaker.SetOutputToWaveFile((Join-Path $folder 'interruption.wav'), $format)
    $speaker.Speak('Calculate two plus two for me.')
    $speaker.SetOutputToNull()
} finally {
    $speaker.Dispose()
}
Write-Host "Saved two synthetic WAVs to $folder."
