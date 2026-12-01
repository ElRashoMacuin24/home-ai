param([switch]$Enroll)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$fixtures = Join-Path $root '.local/phase4-fixtures'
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
    Write-Host "Alice fixtures use $($speaker.Voice.Name)."
    New-Clip 'alice-enroll-1' 'Please leave the kitchen window open until the air cools down.'
    New-Clip 'alice-enroll-2' 'The train departs shortly after seven on Saturday morning.'
    New-Clip 'alice-enroll-3' 'There is a white cup and a green plate beside the radio.'
    New-Clip 'alice-wake' 'Hello Home.'
    New-Clip 'alice-ask' 'Describe three ways to save water at home.'
    New-Clip 'alice-wake-command' 'Hello Home, describe three ways to save water at home.'
    New-Clip 'alice-remember' 'Remember that my bicycle is blue with a silver bell.'
    New-Clip 'alice-recall' 'What do you remember about my bicycle with the bell?'
    New-Clip 'alice-interruption' 'Calculate two plus two for me.'

    $alice = $speaker.Voice.Name
    $speaker.SelectVoiceByHints([System.Speech.Synthesis.VoiceGender]::Male)
    if ($speaker.Voice.Name -eq $alice) { throw 'The fixture requires a distinct male and female Windows voice.' }
    $speaker.Rate = -2
    Write-Host "Bob fixtures use $($speaker.Voice.Name) at rate $($speaker.Rate)."
    New-Clip 'bob-enroll-1' 'A wooden box was left underneath the dining room table.'
    New-Clip 'bob-enroll-2' 'You can make hot tea after you bring the kettle to a boil.'
    New-Clip 'bob-enroll-3' 'My neighbor walks around the block every day before breakfast.'
    New-Clip 'bob-wake' 'Hello Home.'
    New-Clip 'bob-ask' 'Name three simple ways to organize a kitchen drawer.'
    New-Clip 'bob-wake-command' 'Hello Home, name three simple ways to organize a kitchen drawer.'
    New-Clip 'bob-remember' 'Remember that my bicycle is red with a golden bell.'
    New-Clip 'bob-recall' 'What do you remember about my bicycle with the bell?'
    New-Clip 'bob-interruption' 'Calculate five plus two for me.'
} finally {
    $speaker.Dispose()
}
Write-Host "Saved synthetic speaker fixtures in $fixtures."

if ($Enroll) {
    $app = Join-Path $root 'target/release/speaker-enroll.exe'
    if (!(Test-Path -LiteralPath $app -PathType Leaf)) { throw 'Build speaker-enroll in release mode first.' }
    $profiles = Join-Path $fixtures 'profiles.json'
    Push-Location $root
    try {
        foreach ($user in 'alice', 'bob') {
            $clips = @(1..3 | ForEach-Object { Join-Path $fixtures "$user-enroll-$_.wav" })
            & $app --profiles $profiles --user $user @clips
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }
    } finally {
        Pop-Location
    }
}
