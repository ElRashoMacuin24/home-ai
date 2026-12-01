[CmdletBinding()]
param(
    [string]$Config = 'config/default.json',
    [string]$Fixtures = '.local/phase4-fixtures',
    [string]$AgentProfiles = '.local/swarm-agent-voices-check/agent-profiles.json',
    [string]$SpeakerModel = '.local/models/speaker/3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx',
    [string]$SpeakerProfiles,
    [string]$App = 'target/release/home-ai.exe',
    [string]$Satellite = 'target/release/home-satellite.exe',
    [string]$SourceOutputId,
    [string]$DestinationOutputId,
    [ValidateRange(1024,65535)][int]$Port = 4793
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

function Write-Json($Value, [string]$Path) {
    [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 30))
}

function Start-ReplayProcess([string]$Exe, [string[]]$Arguments, [string]$Log) {
    $commandLine = ($Arguments | ForEach-Object {
        $escaped = $_ -replace '(\\*)"', '${1}${1}\"'
        $escaped = $escaped -replace '(\\+)$', '${1}${1}'
        '"' + $escaped + '"'
    }) -join ' '
    $process = Start-Process -FilePath $Exe -ArgumentList $commandLine -WorkingDirectory $root -WindowStyle Hidden -RedirectStandardOutput "$Log.out" -RedirectStandardError "$Log.err" -PassThru
    $null = $process.Handle
    $process
}

function Require-One($Rows, [string]$Description) {
    $items = @($Rows)
    if ($items.Count -ne 1 -or $null -eq $items[0]) {
        throw "Expected one $Description."
    }
    $items[0]
}

function New-AliceClips([string]$Directory) {
    Add-Type -AssemblyName System.Speech
    $speaker = [System.Speech.Synthesis.SpeechSynthesizer]::new()
    try {
        $speaker.SelectVoiceByHints([System.Speech.Synthesis.VoiceGender]::Female)
        $format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(
            16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
            [System.Speech.AudioFormat.AudioChannel]::Mono
        )
        $phrases = @{
            manager = 'Make agent Cedar project manager.'
            roster = 'Please add all agents.'
            project = 'Start a swarm project to suggest a short seed tray plan.'
            report = 'Play agent number two report.'
            interrupt = 'Calculate nine times eight.'
        }
        $clips = @{}
        foreach ($entry in $phrases.GetEnumerator()) {
            $path = Join-Path $Directory "alice-$($entry.Key).wav"
            $speaker.SetOutputToWaveFile($path, $format)
            $speaker.Speak($entry.Value)
            $speaker.SetOutputToNull()
            $clips[$entry.Key] = $path
        }
        $clips
    } finally {
        $speaker.Dispose()
    }
}

function Get-Turns([string]$Path, [switch]$Live) {
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        foreach ($line in Get-Content -LiteralPath $Path) {
            if (!$line) { continue }
            try { ConvertFrom-Json -InputObject $line }
            catch { if (!$Live) { throw } }
        }
    }
}

function Measure-Test([string]$Directory, $Profiles) {
    $a = Get-Content -Raw -LiteralPath (Join-Path $Directory 'room-a.json') | ConvertFrom-Json
    $b = Get-Content -Raw -LiteralPath (Join-Path $Directory 'kitchen.json') | ConvertFrom-Json
    if ($a.start_unix_ms -ne $b.start_unix_ms) { throw 'The two reports have different time origins.' }
    $rows = @(Get-Turns (Join-Path $Directory 'turns.jsonl'))
    $sessions = @{}
    $memory = @{}
    foreach ($case in @(
        @{ user = 'alice'; colour = 'blue'; private = 'red'; room = 'kitchen' },
        @{ user = 'bob'; colour = 'red'; private = 'blue'; room = 'room-a' }
    )) {
        $stored = Require-One @($rows | Where-Object {
            $_.context.user -eq $case.user -and $_.status -in @('completed', 'interrupted') -and $_.room_id -eq 'room-a' -and
            @($_.tool_calls | Where-Object {
                $_.name -eq 'remember' -and $_.result -eq $true -and $_.arguments.scope.user -eq $case.user -and
                $_.arguments.text -match "\b$($case.colour)\b"
            }).Count -eq 1
        }) "private memory write by $($case.user)"
        $read = Require-One @($rows | Where-Object {
            $_.context.user -eq $case.user -and $_.session_id -eq $stored.session_id -and
            $_.status -eq 'completed' -and $_.room_id -eq $case.room -and
            $_.spoken_response -match "\b$($case.colour)\b" -and $_.spoken_response -notmatch "\b$($case.private)\b" -and
            @($_.tool_calls | Where-Object { $_.name -eq 'recall' -and $_.result.scope.user -eq $case.user }).Count -eq 1
        }) "isolated spoken recall by $($case.user)"
        $report = if ($case.user -eq 'alice') { $b } else { $a }
        $null = Require-One @($report.outputs | Where-Object turn_id -eq $read.turn_id) "audible $($case.user) recall"
        $sessions[$case.user] = $stored.session_id
        $memory[$case.user] = @{ store = $stored; recall = $read }
    }
    $alice = $sessions.alice
    $bob = $sessions.bob
    if (!$alice -or !$bob -or $alice -eq $bob -or @($b.outputs | Where-Object session_id -ne $alice).Count) {
        throw 'The rooms did not retain two concurrent independent sessions.'
    }

    $start = Require-One @($rows | Where-Object {
        $_.session_id -eq $alice -and $_.context.route -eq 'swarm' -and $_.response -match '^I started the swarm project'
    }) 'accepted spoken project start'
    $project = $start.context.swarm_project_id
    $swarm = @($rows | Where-Object { $_.context.kind -eq 'swarm_progress' })
    if (!$project -or @($swarm | Where-Object {
        $_.session_id -ne $alice -or $_.context.swarm_project_id -ne $project -or $_.context.swarm_voice -ne 'custom'
    }).Count) { throw 'Swarm speech escaped its session, project, or custom voice.' }
    $projectResult = $swarm | Where-Object {
        $_.context.swarm.manager_name -eq 'Cedar' -and $_.context.swarm.manager -eq 'qwen-fast'
    } | Select-Object -Last 1
    if (!$projectResult -or !($swarm | Where-Object {
        $_.context.swarm_announcement -eq 'manager_progress' -and $_.context.swarm_speaker -eq 'Cedar' -and
        $_.status -eq 'completed'
    })) { throw 'The completed project or audible Cedar progress was missing.' }
    $voices = [ordered]@{}
    foreach ($name in 'Cedar', 'Maple', 'Willow') {
        $profile = Require-One @($Profiles | Where-Object name -CEQ $name) "$name profile"
        $speech = @($swarm | Where-Object { $_.context.swarm_speaker -eq $name })
        if (!$speech.Count -or @($speech | Where-Object { $_.context.swarm_agent_id -cne $profile.id }).Count) {
            throw "$name did not speak with its assigned voice profile."
        }
        if ($name -ne 'Cedar') {
            $null = Require-One @($projectResult.context.swarm.workers | Where-Object {
                $_.name -eq $name -and $_.model -eq $profile.model_id -and $_.success
            }) "successful $name model result"
        }
        $voices[$name] = @{ model = $profile.model_id; reference_sha256 = (Get-FileHash -LiteralPath $profile.voice_reference).Hash }
    }
    if (@($voices.Values | ForEach-Object reference_sha256 | Sort-Object -Unique).Count -ne 3) {
        throw 'Each of the three agents must use a distinct reference recording.'
    }

    $move = Require-One @($rows | Where-Object {
        $_.context.kind -eq 'handoff' -and $_.context.source -eq 'room-a' -and $_.context.destination -eq 'kitchen' -and
        $_.context.source_cutoff_confirmed -and $_.session_id -eq $alice
    }) 'confirmed Alice handoff'
    $maple = @($swarm | Where-Object {
        $_.context.swarm_speaker -eq 'Maple' -and $_.context.swarm_announcement -eq 'worker_result'
    })
    $original = Require-One @($maple | Where-Object {
        $_.turn_id -eq $move.context.turn -and $_.status -eq 'interrupted'
    }) 'Maple result carried across the handoff'
    $from = Require-One @($a.outputs | Where-Object { $_.turn_id -eq $original.turn_id -and $_.session_id -eq $alice }) 'original Maple signal'
    $to = Require-One @($b.outputs | Where-Object { $_.turn_id -eq $original.turn_id -and $_.session_id -eq $alice }) 'resumed Maple signal'
    $sourceControl = Require-One @($a.events | Where-Object {
        $_.kind -eq 'handoff' -and $_.turn_id -eq $original.turn_id -and $_.session_id -eq $alice
    }) 'source handoff control for Maple'
    $gap = $to.first_ms - $from.last_end_ms
    if ($gap -lt 0 -or @($a.outputs | Where-Object { $_.session_id -eq $alice -and $_.last_end_ms -gt $to.first_ms }).Count) {
        throw 'The first room continued playing Alice after the move.'
    }
    $request = Require-One @($rows | Where-Object {
        $_.session_id -eq $alice -and $_.room_id -eq 'kitchen' -and $_.context.swarm_project_id -eq $project -and
        $_.response -match 'play the report from Maple'
    }) 'Maple replay acknowledgement'
    $exact = Require-One @($maple | Where-Object {
        $_.turn_id -ne $original.turn_id -and $_.room_id -eq 'kitchen' -and $_.status -eq 'completed'
    }) 'completed Maple replay'
    if (!$original.response -or $exact.response -cne $original.response -or $exact.spoken_response -cne $original.response) {
        throw 'Maple did not replay the exact saved report.'
    }
    $replayAudio = Require-One @($b.outputs | Where-Object turn_id -eq $exact.turn_id) 'audible exact report replay'
    $bobAudio = Require-One @($a.outputs | Where-Object {
        $_.turn_id -eq $memory.bob.recall.turn_id -and $_.session_id -eq $bob
    }) 'audible Bob recall in the vacated room'
    $overlaps = foreach ($aliceAudio in $to, $replayAudio) {
        [Math]::Min($bobAudio.last_end_ms, $aliceAudio.last_end_ms) - [Math]::Max($bobAudio.first_ms, $aliceAudio.first_ms)
    }
    $overlap = ($overlaps | Measure-Object -Maximum).Maximum
    if ($overlap -lt 500) { throw 'Bob and Alice had less than 500 ms of overlapping reply playback.' }

    $barge = Require-One @($b.events | Where-Object {
        $_.kind -eq 'barge_in' -and $_.turn_id -eq $original.turn_id -and $_.session_id -eq $alice
    }) 'satellite barge-in of the resumed report'
    $bargeClip = $b.clips[1]
    if ($null -eq $bargeClip.first_ms -or $barge.at_ms -lt ($bargeClip.first_ms - 60) -or $barge.at_ms -gt $bargeClip.end_ms) {
        throw 'The satellite interruption did not match the injected speech.'
    }
    $alreadySilent = $to.last_end_ms -lt $bargeClip.first_ms
    if (!$alreadySilent -and $null -eq $bargeClip.barge_in_ms) {
        throw 'The endpoint did not record a cutoff for overlapping speech.'
    }
    $calculation = Require-One @($rows | Where-Object {
        $_.session_id -eq $alice -and $_.room_id -eq 'kitchen' -and $_.status -eq 'completed' -and
        @($_.tool_calls | Where-Object { $_.name -eq 'calculate' -and $_.result.value -eq 72 }).Count -eq 1
    }) 'calculation completed after barge-in'
    $null = Require-One @($b.outputs | Where-Object turn_id -eq $calculation.turn_id) 'audible calculation'

    $wake = [ordered]@{}
    foreach ($sample in @(
        @{ label = 'alice_first_room'; report = $a; index = 0; session = $alice },
        @{ label = 'alice_destination'; report = $b; index = 0; session = $alice },
        @{ label = 'bob_first_room'; report = $a; index = 5; session = $bob }
    )) {
        $clip = $sample.report.clips[$sample.index]
        $detected = Require-One @($sample.report.events | Where-Object {
            $_.kind -eq 'wake_detected' -and $_.at_ms -ge $clip.first_ms -and $_.at_ms -lt ($clip.end_ms + 500)
        }) "$($sample.label) wake detection"
        $verified = $sample.report.events | Where-Object {
            $_.kind -eq 'wake_accepted' -and $_.session_id -eq $sample.session -and $_.at_ms -ge $detected.at_ms
        } | Select-Object -First 1
        if (!$verified) { throw "The core did not verify wake for $($sample.label)." }
        $wake[$sample.label] = @{
            detected_at_ms = $detected.at_ms
            clip_onset_to_detection_ms = $detected.at_ms - $clip.first_ms
            clip_end_to_detection_ms = $detected.at_ms - $clip.end_ms
            detection_to_acceptance_ms = $verified.at_ms - $detected.at_ms
        }
    }
    $timedTurns = @(
        @{ label = 'alice_store'; report = $a; index = 1; turn = $memory.alice.store },
        @{ label = 'alice_start'; report = $a; index = 4; turn = $start },
        @{ label = 'bob_store'; report = $a; index = 6; turn = $memory.bob.store },
        @{ label = 'bob_recall'; report = $a; index = 7; turn = $memory.bob.recall },
        @{ label = 'alice_calculation'; report = $b; index = 1; turn = $calculation },
        @{ label = 'alice_replay_request'; report = $b; index = 2; turn = $request },
        @{ label = 'alice_recall'; report = $b; index = 3; turn = $memory.alice.recall }
    )
    $samples = [ordered]@{}
    foreach ($sample in $timedTurns) {
        $end = $sample.report.clips[$sample.index].end_ms
        $reply = Require-One @($sample.report.outputs | Where-Object {
            $_.turn_id -eq $sample.turn.turn_id -and $_.session_id -eq $sample.turn.session_id
        }) "audible $($sample.label) reply"
        if ($null -eq $end -or $reply.first_ms -lt $end) { throw "Invalid TTFA pair for $($sample.label)." }
        $samples[$sample.label] = $reply.first_ms - $end
    }
    $ttfa = @($samples.Values | Sort-Object)
    [ordered]@{
        measurement = 'Two Windows loopback satellites with paced synthetic WAV input and independent WASAPI captures. The wake cue is muted.'
        behavior_passed = $true
        voices = $voices
        project_id = $project
        manager_synthesis_completed = [bool]($swarm | Where-Object {
            $_.context.swarm_announcement -eq 'manager_synthesis' -and $_.status -eq 'completed'
        })
        sessions = $sessions
        concurrent_output_ms = $overlap
        wake = $wake
        ttfa_ms = @{
            count = $ttfa.Count
            p50 = $ttfa[[int][Math]::Ceiling($ttfa.Count * 0.5) - 1]
            p95 = $ttfa[[int][Math]::Ceiling($ttfa.Count * 0.95) - 1]
            samples = $samples
        }
        handoff = @{
            turn_id = $original.turn_id
            control_ms = $move.context.control_ms
            wake_to_resumed_audio_ms = $to.first_ms - $wake.alice_destination.detected_at_ms
            control_to_resumed_audio_ms = $to.first_ms - $sourceControl.at_ms
            source_to_destination_audio_gap_ms = $gap
        }
        barge_in_ms = $bargeClip.barge_in_ms
        barge_already_silent = $alreadySilent
        barge_onset_to_detection_ms = $barge.at_ms - $bargeClip.first_ms
        final_replay_turn_id = $exact.turn_id
        foreground_calculation_turn_id = $calculation.turn_id
    }
}

$rooms = @('room-a', 'kitchen')
$duration = 195000
$processes = @()
$credentials = $null
$priorLogging = $env:RUST_LOG
Push-Location $root
try {
    $App = (Resolve-Path -LiteralPath $App).Path
    $Satellite = (Resolve-Path -LiteralPath $Satellite).Path
    $SpeakerModel = (Resolve-Path -LiteralPath $SpeakerModel).Path
    $Fixtures = (Resolve-Path -LiteralPath $Fixtures).Path
    if (!$SpeakerProfiles) { $SpeakerProfiles = Join-Path $Fixtures 'profiles.json' }
    $SpeakerProfiles = (Resolve-Path -LiteralPath $SpeakerProfiles).Path
    if (!$SourceOutputId -or !$DestinationOutputId) {
        $probe = & $Satellite probe
        if ($LASTEXITCODE -ne 0) { throw 'Satellite audio endpoint probe failed.' }
        $devices = ($probe -join [Environment]::NewLine) | ConvertFrom-Json
        if (!$SourceOutputId) {
            $SourceOutputId = (Require-One @($devices.outputs | Where-Object name -Like 'SteelSeries Sonar - Chat*') 'Sonar Chat output').id
        }
        if (!$DestinationOutputId) {
            $DestinationOutputId = (Require-One @($devices.outputs | Where-Object name -Like 'SteelSeries Sonar - Media*') 'Sonar Media output').id
        }
    }
    if ($SourceOutputId -eq $DestinationOutputId) { throw 'Select two independent output IDs from home-satellite probe.' }
    $outputs = @($SourceOutputId, $DestinationOutputId)
    $directory = Join-Path $root ('.local/phase4/room-swarm-' + [Guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $directory
    Write-Host "Two-room swarm replay artifacts are in $directory."
    $journal = Join-Path $directory 'turns.jsonl'
    $markers = @{}
    foreach ($name in 'handoff', 'bob-wake', 'bob-awake', 'bob-recall', 'interrupt', 'replay', 'recall') {
        $markers[$name] = Join-Path $directory "$name.marker"
    }
    $manifest = Get-Content -Raw -LiteralPath $AgentProfiles | ConvertFrom-Json
    $manifest.profiles = @(foreach ($expected in @(
        @{ name = 'Cedar'; model = 'qwen-fast' },
        @{ name = 'Maple'; model = 'inkling' },
        @{ name = 'Willow'; model = 'qwen-fast' }
    )) {
        $profile = Require-One @($manifest.profiles | Where-Object {
            $_.name -ceq $expected.name -and $_.model_id -eq $expected.model
        }) "$($expected.name) profile on $($expected.model)"
        $profile.voice_reference = (Resolve-Path -LiteralPath $profile.voice_reference).Path
        $profile
    })
    Write-Json $manifest (Join-Path $directory 'agent-profiles.json')
    $clips = New-AliceClips $directory
    $base = Get-Content -Raw -LiteralPath $Config | ConvertFrom-Json -AsHashtable
    if (!$base.phase2 -or !$base.voice) { throw 'Room replay requires voice and Phase 2 configuration.' }
    $base.assistant_settings = Join-Path $directory 'assistant-settings.json'
    $base.project_permissions_dir = $directory
    $base.interaction_log = $journal
    $base.exploration_store = Join-Path $directory 'exploration.redb'
    $base.internet_access = $false
    $base.phase2.memory_path = Join-Path $directory 'memory.redb'
    $base.phase2.reminders_path = Join-Path $directory 'reminders.redb'
    $base.phase2.wake_phrase = 'Hello Home'
    if ($base.phase2.native_agent) { $base.phase2.native_agent.database = Join-Path $directory 'agent.redb' }
    $isolated = Join-Path $directory 'config.json'
    Write-Json $base $isolated
    $credentials = Join-Path $directory 'credentials'
    & $App provision-rooms --directory $credentials @rooms | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Room credential provisioning failed.' }

    $aliceWake = Join-Path $Fixtures 'alice-wake.wav'
    $scenarios = @(
        @{ duration_ms = $duration; occupied = $true; clips = @(
            @{ wav = $aliceWake; at_ms = 1000 },
            @{ wav = (Join-Path $Fixtures 'alice-remember.wav'); at_ms = 3300 },
            @{ wav = $clips.manager; at_ms = 9600 },
            @{ wav = $clips.roster; at_ms = 17100 },
            @{ wav = $clips.project; at_ms = 24100 },
            @{ wav = (Join-Path $Fixtures 'bob-wake.wav'); after_marker = $markers['bob-wake'] },
            @{ wav = (Join-Path $Fixtures 'bob-remember.wav'); after_marker = $markers['bob-awake'] },
            @{ wav = (Join-Path $Fixtures 'bob-recall.wav'); after_marker = $markers['bob-recall'] }
        ) },
        @{ duration_ms = $duration; occupied = $false; clips = @(
            @{ wav = $aliceWake; after_marker = $markers.handoff },
            @{ wav = $clips.interrupt; after_marker = $markers.interrupt },
            @{ wav = $clips.report; after_marker = $markers.replay },
            @{ wav = (Join-Path $Fixtures 'alice-recall.wav'); after_marker = $markers.recall }
        ) }
    )
    $address = "127.0.0.1:$Port"
    $coreLog = Join-Path $directory 'core'
    $env:RUST_LOG = 'home_ai::voice=info'
    $core = Start-ReplayProcess $App (@(
        '--config', $isolated, '--model', 'qwen-fast', 'network-core', '--listen', $address, '--credentials', $credentials,
        '--speaker-model', $SpeakerModel, '--speaker-profiles', $SpeakerProfiles,
        '--speaker-threshold', '0.48', '--speaker-margin', '0.15'
    ) + $rooms) $coreLog
    $processes += $core
    $readyDeadline = [DateTime]::UtcNow.AddSeconds(25)
    while (!(Select-String -LiteralPath "$coreLog.err" -Pattern "Network voice ready on $address" -SimpleMatch -Quiet)) {
        if ($core.HasExited -or [DateTime]::UtcNow -ge $readyDeadline) { throw "The core did not start. See $coreLog.err." }
        Start-Sleep -Milliseconds 100
    }
    $start = [DateTimeOffset]::UtcNow.AddSeconds(5)
    $clients = @(for ($i = 0; $i -lt $rooms.Count; $i++) {
        $room = $rooms[$i]
        $scenario = Join-Path $directory "$room-scenario.json"
        Write-Json $scenarios[$i] $scenario
        $new = Start-ReplayProcess $Satellite @(
            'replay', '--core', $address, '--room', $room, '--cert', (Join-Path $credentials 'server-cert.der'),
            '--token', (Join-Path $credentials "$room.token"), '--scenario', $scenario,
            '--start-unix-ms', $start.ToUnixTimeMilliseconds().ToString(), '--output-id', $outputs[$i],
            '--wake-phrase', $base.phase2.wake_phrase, '--wake-dir', $base.phase2.wake_dir, '--vad', $base.voice.vad_model,
            '--report', (Join-Path $directory "$room.json")
        ) (Join-Path $directory $room)
        $processes += $new
        $new
    })
    $deadline = $start.AddMilliseconds($duration + 10000)
    # Trigger wake and interruption from playback receipts so clone warm-up cannot shift the utterances.
    $maplePattern = 'Swarm announcement audio started.*speaker="Maple".*announcement="worker_result".*voice="custom"'
    $sent = @{}
    $bobRememberAt = [DateTimeOffset]::MaxValue
    $interruptAt = [DateTimeOffset]::MaxValue
    while (@($clients | Where-Object { !$_.HasExited }).Count) {
        if ($core.HasExited -or @($clients | Where-Object { $_.HasExited -and $_.ExitCode -ne 0 }).Count -or
            [DateTimeOffset]::UtcNow -ge $deadline) { throw "Room replay stopped before completion. See $directory." }
        $log = Get-Content -Raw -LiteralPath "$coreLog.err"
        $heard = [regex]::Matches($log, $maplePattern).Count
        $rows = @(Get-Turns $journal -Live)
        $move = $rows | Where-Object { $_.context.kind -eq 'handoff' -and $_.context.source_cutoff_confirmed }
        $now = [DateTimeOffset]::UtcNow
        if ($bobRememberAt -eq [DateTimeOffset]::MaxValue -and $log -match 'Wake election bob winner room-a') {
            $bobRememberAt = $now.AddMilliseconds(1000)
        }
        if ($interruptAt -eq [DateTimeOffset]::MaxValue -and $move) {
            $interruptAt = $now.AddMilliseconds(480)
        }
        $ready = [ordered]@{
            handoff = $heard -ge 1
            'bob-wake' = [bool]$move
            'bob-awake' = $now -ge $bobRememberAt
            'bob-recall' = @($rows | Where-Object {
                $_.context.route -eq 'remember' -and $_.context.user -eq 'bob' -and $_.status -eq 'completed'
            }).Count -eq 1
            interrupt = $now -ge $interruptAt
            replay = @($rows | Where-Object {
                $_.status -eq 'completed' -and $_.room_id -eq 'kitchen' -and $_.transcript -match 'CALCULATE'
            }).Count -eq 1
            recall = $heard -ge 2 -and @($rows | Where-Object {
                $_.context.swarm_speaker -eq 'Maple' -and $_.context.swarm_announcement -eq 'worker_result' -and
                $_.status -eq 'completed' -and $_.room_id -eq 'kitchen'
            }).Count -ge 1 -and @($rows | Where-Object {
                $_.context.route -eq 'remember' -and $_.context.user -eq 'bob' -and $_.status -eq 'completed'
            }).Count -eq 1
        }
        if (!$ready.handoff -and ($rows | Where-Object { $_.context.swarm_announcement -eq 'manager_synthesis' })) {
            throw "The swarm completed without speaking a custom Maple report. See $directory."
        }
        foreach ($entry in $ready.GetEnumerator()) {
            if ($entry.Value -and !$sent[$entry.Key]) {
                [IO.File]::WriteAllText($markers[$entry.Key], '')
                $sent[$entry.Key] = $true
                Write-Host "Replay reached $($entry.Key)."
            }
        }
        Start-Sleep -Milliseconds 100
    }
    if (@($clients | Where-Object ExitCode -ne 0).Count) { throw "Room replay missed a stage. See $directory." }
    $summary = Measure-Test $directory $manifest.profiles
    $summary['directory'] = $directory
    $summary['room_outputs'] = @{ 'room-a' = $SourceOutputId; kitchen = $DestinationOutputId }
    $summary['latency_passed'] = $null -ne $summary.barge_in_ms -and $summary.barge_in_ms -le 100 -and
        $summary.ttfa_ms.p50 -le 700 -and $summary.ttfa_ms.p95 -le 1000
    $summary['passed'] = $summary.behavior_passed -and $summary.latency_passed
    Write-Json $summary (Join-Path $directory 'summary.json')
    $summary | ConvertTo-Json -Depth 30
    if (!$summary.passed) { throw "The timing gate failed. See $directory." }
} finally {
    $env:RUST_LOG = $priorLogging
    [array]::Reverse($processes)
    foreach ($process in $processes) {
        if (!$process.HasExited) {
            Stop-Process -InputObject $process -ErrorAction SilentlyContinue
            $null = $process.WaitForExit(5000)
        }
    }
    if ($credentials -and (Test-Path -LiteralPath $credentials -PathType Container)) {
        foreach ($name in @('room-a.token', 'kitchen.token', 'server-cert.der', 'server-key.der')) {
            $file = Join-Path $credentials $name
            if (Test-Path -LiteralPath $file -PathType Leaf) { Remove-Item -LiteralPath $file -Force }
        }
        if (!(Get-ChildItem -LiteralPath $credentials -Force)) { Remove-Item -LiteralPath $credentials }
    }
    Pop-Location
}
