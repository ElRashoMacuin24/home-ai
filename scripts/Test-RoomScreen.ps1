[CmdletBinding()]
param(
    [ValidateRange(1024, 65535)][int]$Port = 4790,
    [ValidateRange(0.0, 1.0)][double]$SpeakerThreshold = 0.48,
    [ValidateRange(0.0, 1.0)][double]$SpeakerMargin = 0.15,
    [string]$Config = 'config/default.json',
    [string]$Fixtures = '.local/phase4-fixtures',
    [string]$SpeakerModel = '.local/models/speaker/3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx',
    [string]$SpeakerProfiles,
    [string]$RoomAOutputId,
    [string]$KitchenOutputId,
    [string]$App = 'target/release/home-ai.exe',
    [string]$Satellite = 'target/release/home-satellite.exe',
    [string]$Report,
    [switch]$SkipFollowUp
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$culture = [Globalization.CultureInfo]::InvariantCulture

function Write-Json($Value, [string]$Path) {
    [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 30))
}

function Quote-Argument([string]$Value) {
    $escaped = $Value -replace '(\\*)"', '${1}${1}\"'
    $escaped = $escaped -replace '(\\+)$', '${1}${1}'
    '"' + $escaped + '"'
}

function Start-RoomProcess([string]$Exe, [string[]]$Arguments, [string]$Log) {
    $commandLine = ($Arguments | ForEach-Object { Quote-Argument $_ }) -join ' '
    $process = Start-Process -FilePath $Exe -ArgumentList $commandLine -WorkingDirectory $root -WindowStyle Hidden -RedirectStandardOutput "$Log.out" -RedirectStandardError "$Log.err" -PassThru
    # Keep the exit code available after the replay process closes.
    $null = $process.Handle
    $process
}

function Stop-RoomProcess($Process) {
    if ($null -ne $Process -and !$Process.HasExited) {
        Stop-Process -InputObject $Process -ErrorAction SilentlyContinue
        $null = $Process.WaitForExit(5000)
    }
}

function Wait-Core($Process, [string]$Log, [string]$Address) {
    $deadline = [DateTime]::UtcNow.AddSeconds(25)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($Process.HasExited) { throw "Core exited during startup. See $Log.err." }
        if (Select-String -LiteralPath "$Log.err","$Log.out" -Pattern "Network voice ready on $Address" -SimpleMatch -Quiet) {
            return
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Core did not become ready within 25 seconds. See $Log.err."
}

function Get-OutputId($Devices, [string]$Pattern) {
    $found = @($Devices.outputs | Where-Object name -Like $Pattern)
    if ($found.Count -ne 1 -or !$found[0].id) {
        throw "Could not find $Pattern. Pass independent output IDs for Room A and the kitchen from home-satellite probe."
    }
    $found[0].id
}

function New-MoveClip([string]$Path) {
    Add-Type -AssemblyName System.Speech
    $speaker = [System.Speech.Synthesis.SpeechSynthesizer]::new()
    try {
        # Match the Alice enrollment in crates/speaker/scripts/New-SpeakerFixtures.ps1.
        $speaker.SelectVoiceByHints([System.Speech.Synthesis.VoiceGender]::Female)
        $format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(
            16000,
            [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
            [System.Speech.AudioFormat.AudioChannel]::Mono
        )
        $speaker.SetOutputToWaveFile($Path, $format)
        $speaker.Speak('Switch to the kitchen screen.')
        $speaker.SetOutputToNull()
        $speaker.Voice.Name
    } finally {
        $speaker.Dispose()
    }
}

function Measure-Move([string]$Directory, [bool]$FollowUp) {
    $a = Get-Content -Raw -LiteralPath (Join-Path $Directory 'room-a.json') | ConvertFrom-Json
    $b = Get-Content -Raw -LiteralPath (Join-Path $Directory 'kitchen.json') | ConvertFrom-Json
    if ($a.start_unix_ms -ne $b.start_unix_ms) { throw 'Room replays used different time origins.' }
    $records = @(Get-Content -LiteralPath (Join-Path $Directory 'turns.jsonl') | ForEach-Object {
        ConvertFrom-Json -InputObject $_
    })
    $remember = @($records | Where-Object {
        $_.room_id -eq 'room-a' -and $_.context.route -eq 'remember' -and
        $_.context.user -eq 'alice' -and @($_.tool_calls | Where-Object {
            $_.name -eq 'remember' -and $_.arguments.scope.user -eq 'alice' -and
            $_.arguments.text -match '\bblue\b' -and $_.result -eq $true
        }).Count -eq 1
    })
    if ($remember.Count -ne 1 -or !$remember[0].session_id) {
        throw 'Alice did not establish one verified voice session in Room A.'
    }
    $session = $remember[0].session_id
    $moves = @($records | Where-Object { $_.context.route -eq 'room_handoff' })
    if ($moves.Count -ne 1) { throw 'Expected exactly one spoken room handoff command.' }
    $move = $moves[0]
    if ($move.room_id -ne 'room-a' -or $move.session_id -ne $session -or $move.context.user -ne 'alice' -or
        $move.status -ne 'completed' -or $move.context.handoff_destination -ne 'kitchen' -or
        $move.context.handoff_moved -ne $true -or $move.context.source_cutoff_confirmed -ne $true -or
        $move.context.playback_room -ne 'kitchen' -or $move.spoken_response -notmatch '\bmoved to the kitchen screen\b') {
        throw 'The command did not confirm a source cutoff and move the verified session to the kitchen.'
    }
    if ($null -eq $move.context.handoff_control_ms -or $move.context.handoff_control_ms -lt 0) {
        throw 'The core did not record a valid handoff control duration.'
    }
    $sourceSignal = @($a.outputs | Where-Object {
        $_.turn_id -eq $remember[0].turn_id -and $_.session_id -eq $session
    })
    $sourceMove = @($a.events | Where-Object {
        $_.kind -eq 'handoff' -and $_.session_id -eq $session -and $_.destination -eq 'kitchen'
    })
    $targetMove = @($b.events | Where-Object {
        $_.kind -eq 'handoff' -and $_.session_id -eq $session -and $_.destination -eq 'kitchen' -and
        $_.turn_id -eq $move.turn_id
    })
    $targetSignal = @($b.outputs | Where-Object {
        $_.turn_id -eq $move.turn_id -and $_.session_id -eq $session
    })
    if ($sourceSignal.Count -ne 1 -or $sourceMove.Count -ne 1 -or $targetMove.Count -ne 1 -or $targetSignal.Count -ne 1) {
        throw 'Room reports did not prove both handoff controls and destination audio for the same turn and session.'
    }
    if (@($a.outputs | Where-Object {
        $_.turn_id -eq $move.turn_id -or $_.last_end_ms -gt $targetSignal[0].first_ms
    }).Count) {
        throw 'Room A played the move confirmation or stayed audible after the kitchen began.'
    }
    if (@($b.events | Where-Object {
        $_.kind -eq 'wake_detected' -and $_.at_ms -le $targetSignal[0].first_ms
    }).Count) {
        throw 'The kitchen woke independently before the spoken handoff confirmation.'
    }
    if ($null -eq $a.clips[-1].end_ms) { throw 'Room A did not record the end of the move command.' }
    $roundTrip = $targetSignal[0].first_ms - $a.clips[-1].end_ms
    $cutoverToAudio = $targetSignal[0].first_ms - $sourceMove[0].at_ms
    if ($roundTrip -lt 0 -or $cutoverToAudio -lt 0) {
        throw 'Room reports did not measure a valid move-to-audio interval.'
    }

    $followUpTurn = $null
    if ($FollowUp) {
        $reply = @($records | Where-Object {
            $_.room_id -eq 'kitchen' -and $_.context.playback_room -eq 'kitchen' -and
            $_.session_id -eq $session -and $_.context.user -eq 'alice' -and
            $_.context.route -eq 'recall' -and $_.status -eq 'completed' -and $_.spoken_response -match '\bblue\b'
        })
        if ($reply.Count -ne 1 -or !($b.outputs | Where-Object {
            $_.turn_id -eq $reply[0].turn_id -and $_.session_id -eq $session
        })) {
            throw 'Alice could not recall the Room A fact from the kitchen in the same session.'
        }
        $followUpTurn = $reply[0].turn_id
    }
    [ordered]@{
        passed = $true
        directory = $Directory
        user = 'alice'
        session_id = $session
        source = 'room-a'
        destination = 'kitchen'
        source_cutoff_confirmed = $true
        move_turn_id = $move.turn_id
        followup_turn_id = $followUpTurn
        handoff_control_ms = $move.context.handoff_control_ms
        cutover_to_audio_ms = $cutoverToAudio
        command_end_to_destination_audio_ms = $roundTrip
    }
}

Push-Location $root
$core = $null
$clients = @()
$credentials = $null
try {
    $App = (Resolve-Path -LiteralPath $App).Path
    $Satellite = (Resolve-Path -LiteralPath $Satellite).Path
    $Fixtures = (Resolve-Path -LiteralPath $Fixtures).Path
    $SpeakerModel = (Resolve-Path -LiteralPath $SpeakerModel).Path
    if (!$SpeakerProfiles) { $SpeakerProfiles = Join-Path $Fixtures 'profiles.json' }
    $SpeakerProfiles = (Resolve-Path -LiteralPath $SpeakerProfiles).Path
    $wake = (Resolve-Path -LiteralPath (Join-Path $Fixtures 'alice-wake.wav')).Path
    $remember = (Resolve-Path -LiteralPath (Join-Path $Fixtures 'alice-remember.wav')).Path
    if (!$SkipFollowUp) { $recall = (Resolve-Path -LiteralPath (Join-Path $Fixtures 'alice-recall.wav')).Path }
    if (!$RoomAOutputId -or !$KitchenOutputId) {
        $probe = & $Satellite probe
        if ($LASTEXITCODE -ne 0) { throw 'Satellite audio endpoint probe failed.' }
        $devices = ConvertFrom-Json -InputObject ($probe -join [Environment]::NewLine)
        if (!$RoomAOutputId) { $RoomAOutputId = Get-OutputId $devices 'SteelSeries Sonar - Chat*' }
        if (!$KitchenOutputId) { $KitchenOutputId = Get-OutputId $devices 'SteelSeries Sonar - Media*' }
    }
    if ($RoomAOutputId -eq $KitchenOutputId) { throw 'Use independent output endpoints for Room A and the kitchen.' }

    $directory = Join-Path $root ('.local/phase4/room-screen-' + [Guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $directory -Force
    Write-Host "Room-screen test artifacts are in $directory."
    $moveClip = Join-Path $directory 'alice-room-screen.wav'
    $fixtureVoice = New-MoveClip $moveClip
    $base = Get-Content -Raw -LiteralPath $Config | ConvertFrom-Json
    if (!$base.phase2 -or !$base.voice) { throw 'Room-screen replay needs the voice and Phase 2 configuration.' }
    $base | Add-Member -NotePropertyName assistant_settings -NotePropertyValue $null -Force
    $base.interaction_log = Join-Path $directory 'turns.jsonl'
    if ($base.exploration_store) { $base.exploration_store = Join-Path $directory 'exploration.redb' }
    $base.phase2.memory_path = Join-Path $directory 'memory.redb'
    $base.phase2.reminders_path = Join-Path $directory 'reminders.redb'
    $base.phase2.wake_phrase = 'Hello Home'
    if ($base.phase2.native_agent) { $base.phase2.native_agent.database = Join-Path $directory 'agent.redb' }
    $isolatedConfig = Join-Path $directory 'config.json'
    Write-Json $base $isolatedConfig

    $rooms = @('room-a', 'kitchen')
    $outputs = @($RoomAOutputId, $KitchenOutputId)
    # Leave enough time for both the recall cue and the spoken memory result.
    $durationMs = if ($SkipFollowUp) { 24000 } else { 50000 }
    $targetClips = @()
    if (!$SkipFollowUp) { $targetClips += @{ wav = $recall; at_ms = 22900 } }
    $scenarios = @(
        @{ duration_ms = $durationMs; occupied = $true; clips = @(
            @{ wav = $wake; at_ms = 1000 },
            @{ wav = $remember; at_ms = 3300 },
            @{ wav = $moveClip; at_ms = 13300 }
        ) },
        @{ duration_ms = $durationMs; occupied = $false; clips = $targetClips }
    )
    $credentials = Join-Path $directory 'credentials'
    & $App provision-rooms --directory $credentials @rooms | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Room credential provisioning failed.' }
    $address = "127.0.0.1:$Port"
    $coreLog = Join-Path $directory 'core'
    $coreArgs = @(
        '--config', $isolatedConfig, '--model', 'qwen-fast', 'network-core',
        '--listen', $address, '--credentials', $credentials,
        '--speaker-model', $SpeakerModel, '--speaker-profiles', $SpeakerProfiles,
        '--speaker-threshold', $SpeakerThreshold.ToString($culture),
        '--speaker-margin', $SpeakerMargin.ToString($culture)
    ) + $rooms
    $core = Start-RoomProcess $App $coreArgs $coreLog
    Wait-Core $core $coreLog $address
    $start = [DateTimeOffset]::UtcNow.AddSeconds(5).ToUnixTimeMilliseconds()
    for ($i = 0; $i -lt $rooms.Count; $i++) {
        $room = $rooms[$i]
        $scenario = Join-Path $directory "$room-scenario.json"
        Write-Json $scenarios[$i] $scenario
        $clientArgs = @(
            'replay', '--core', $address, '--room', $room, '--cert', (Join-Path $credentials 'server-cert.der'),
            '--token', (Join-Path $credentials "$room.token"), '--scenario', $scenario,
            '--wake-phrase', 'Hello Home', '--wake-dir', $base.phase2.wake_dir, '--vad', $base.voice.vad_model,
            '--start-unix-ms', $start.ToString($culture), '--output-id', $outputs[$i],
            '--report', (Join-Path $directory "$room.json")
        )
        $clients += Start-RoomProcess $Satellite $clientArgs (Join-Path $directory $room)
    }
    $deadline = [DateTime]::UtcNow.AddMilliseconds($durationMs + 18000)
    while (@($clients | Where-Object { !$_.HasExited }).Count) {
        if ($core.HasExited) { throw "Core stopped during replay. See $coreLog.err." }
        if (@($clients | Where-Object { $_.HasExited -and $_.ExitCode -ne 0 }).Count) {
            throw "A room replay failed. See $directory."
        }
        if ([DateTime]::UtcNow -ge $deadline) { throw "Room replay timed out. See $directory." }
        Start-Sleep -Milliseconds 150
    }
    if (@($clients | Where-Object ExitCode -ne 0).Count) { throw "A room replay failed. See $directory." }
    $summary = Measure-Move $directory (!$SkipFollowUp)
    $summary['fixture_voice'] = $fixtureVoice
    $summary['room_outputs'] = [ordered]@{ 'room-a' = $RoomAOutputId; kitchen = $KitchenOutputId }
    if (!$Report) { $Report = Join-Path $directory 'summary.json' }
    if (![IO.Path]::IsPathRooted($Report)) { $Report = Join-Path $root $Report }
    $Report = [IO.Path]::GetFullPath($Report)
    $null = New-Item -ItemType Directory -Path (Split-Path -Parent $Report) -Force
    Write-Json $summary $Report
    $summary | ConvertTo-Json -Depth 30
} finally {
    foreach ($client in $clients) { Stop-RoomProcess $client }
    Stop-RoomProcess $core
    if ($credentials -and (Test-Path -LiteralPath $credentials -PathType Container)) {
        foreach ($name in @('room-a.token', 'kitchen.token', 'server-cert.der', 'server-key.der')) {
            $file = Join-Path $credentials $name
            if (Test-Path -LiteralPath $file -PathType Leaf) { Remove-Item -LiteralPath $file -Force }
        }
        if (!(Get-ChildItem -LiteralPath $credentials -Force)) { Remove-Item -LiteralPath $credentials }
    }
    Pop-Location
}
