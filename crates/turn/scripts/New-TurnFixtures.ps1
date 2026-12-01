$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$fixtures = Join-Path $root '.local/turn-fixtures'
New-Item -ItemType Directory -Force -Path $fixtures | Out-Null
Add-Type -AssemblyName System.Speech

$speaker = [System.Speech.Synthesis.SpeechSynthesizer]::new()
try {
    $format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(
        16000,
        [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
        [System.Speech.AudioFormat.AudioChannel]::Mono
    )

    function New-Clip([string]$Name, [string]$Text) {
        $speaker.SetOutputToWaveFile((Join-Path $fixtures "$Name.wav"), $format)
        $speaker.Speak($Text)
        $speaker.SetOutputToNull()
    }

    $speaker.SelectVoiceByHints([System.Speech.Synthesis.VoiceGender]::Female)
    Write-Host "Wake fixture 1 uses $($speaker.Voice.Name)."
    New-Clip 'wake-1' 'Hello Home.'
    New-Clip 'wake-command' 'Hello Home, describe three ways to save water at home.'
    New-Clip 'custom-wake-mira' 'Hey Mira.'
    New-Clip 'custom-wake-command' 'Hey Mira, what time is it?'
    New-Clip 'custom-wake-negative' 'What time is it in the morning?'
    New-Clip 'other-1' 'Hey Travis, could you turn on the kitchen lights?'
    New-Clip 'complete-1' 'Please turn on the kitchen lights.'
    New-Clip 'incomplete-1' 'Can you set a timer for, um...'
    New-Clip 'complete-2' 'What time is it?'
    New-Clip 'incomplete-2' 'I left the keys on the...'

    $speaker.SelectVoiceByHints([System.Speech.Synthesis.VoiceGender]::Male)
    $speaker.Rate = -2
    Write-Host "Wake fixture 2 uses $($speaker.Voice.Name) at rate $($speaker.Rate)."
    New-Clip 'wake-2' 'Hello Home.'
    New-Clip 'custom-wake-atlas' 'Hello Atlas.'
    $speaker.Rate = 0
    New-Clip 'other-2' 'Could you turn on the lights?'
    New-Clip 'complete-3' 'Set a timer for five minutes.'
    New-Clip 'incomplete-3' 'The meeting is on, uh...'
} finally {
    $speaker.Dispose()
}
Write-Host "Saved local synthetic speech under $fixtures."
