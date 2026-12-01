param(
    [ValidateRange(1, 20)][int]$Runs = 3,
    [ValidateRange(1024, 65535)][int]$Port = 4788,
    [ValidateRange(1, 60000)][int]$MaxP50TtfaMs = 700,
    [ValidateRange(1, 60000)][int]$MaxP95TtfaMs = 1000,
    [ValidateRange(1, 60000)][int]$MaxBargeMs = 100,
    [ValidateRange(0.0, 1.0)][double]$SpeakerThreshold = 0.48,
    [ValidateRange(0.0, 1.0)][double]$SpeakerMargin = 0.15,
    [string]$Config = 'config/default.json',
    [string]$Fixtures = '.local/phase4-fixtures',
    [string]$SpeakerModel = '.local/models/speaker/3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx',
    [string]$SpeakerProfiles,
    [string]$RoomAOutputId,
    [string]$RoomBOutputId,
    [string]$RoomCOutputId,
    [string]$Report = '.local/phase4/bench.json'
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

function Start-BenchProcess([string]$App, [string[]]$Arguments, [string]$Log) {
    $commandLine = ($Arguments | ForEach-Object { Quote-Argument $_ }) -join ' '
    Start-Process -FilePath $App -ArgumentList $commandLine -WorkingDirectory $root -WindowStyle Hidden `
        -RedirectStandardOutput "$Log.out" -RedirectStandardError "$Log.err" -PassThru
}

function Stop-BenchProcess($Process) {
    if ($null -ne $Process -and !$Process.HasExited) {
        Stop-Process -InputObject $Process -ErrorAction SilentlyContinue
        $null = $Process.WaitForExit(5000)
    }
}

function Wait-Core($Process, [string]$Log, [string]$Address) {
    $deadline = [DateTime]::UtcNow.AddSeconds(25)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($Process.HasExited) { throw "Core exited before startup. See $Log.err." }
        if (Select-String -LiteralPath "$Log.err","$Log.out" -Pattern "Network voice ready on $Address" -SimpleMatch -Quiet) {
            return
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Core did not start within 25 seconds. See $Log.err."
}

function Get-OutputId($Devices, [string]$Name) {
    $found = @($Devices.outputs | Where-Object name -Like $Name)
    if ($found.Count -ne 1 -or !$found[0].id) {
        throw "Could not find a unique $Name output. Pass all three room endpoint IDs from home-satellite probe."
    }
    $found[0].id
}

function Get-Stats([double[]]$Samples) {
    if (!$Samples.Count) { throw 'No latency samples were recorded.' }
    [double[]]$ordered = @($Samples | Sort-Object)
    [ordered]@{
        samples = $ordered.Count
        p50_ms = $ordered[[int][Math]::Ceiling($ordered.Count * 0.5) - 1]
        p95_ms = $ordered[[int][Math]::Ceiling($ordered.Count * 0.95) - 1]
        max_ms = $ordered[-1]
    }
}

function New-Summary($Iterations, $Outputs) {
    [ordered]@{
        transport = 'Three concurrent Opus/TLS satellite processes and one core on Windows loopback.'
        input = 'Paced local synthetic WAVs through the satellite wake detector, AEC, and VAD.'
        output = 'Independent WASAPI render loopback on each of three selected endpoints.'
        room_outputs = [ordered]@{ 'room-a' = $Outputs[0]; 'room-b' = $Outputs[1]; 'room-c' = $Outputs[2] }
        ttfa = Get-Stats @($Iterations | ForEach-Object ttfa_ms)
        barge_in = Get-Stats @($Iterations | ForEach-Object barge_in_ms)
        barge_already_silent = ($Iterations | ForEach-Object barge_already_silent | Measure-Object -Sum).Sum
        handoff_audio_gap = Get-Stats @($Iterations | ForEach-Object handoff_audio_gap_ms)
        handoff_to_audio = Get-Stats @($Iterations | ForEach-Object handoff_to_audio_ms)
        handoff_control = Get-Stats @($Iterations | ForEach-Object handoff_control_ms)
        handoff_wake_to_audio = Get-Stats @($Iterations | ForEach-Object handoff_wake_to_audio_ms)
        private_recall_passes = [ordered]@{
            alice = @($Iterations | Where-Object { $_.alice_recall_verified }).Count
            bob = @($Iterations | Where-Object { $_.bob_recall_verified }).Count
        }
        iterations = $Iterations
    }
}

function New-Clip([string]$Name, [int]$AtMs, [double]$Gain = 1.0) {
    @{ wav = (Join-Path $Fixtures "$Name.wav"); at_ms = $AtMs; gain = $Gain }
}

function New-Interrupt([string]$Name) {
    @{ wav = (Join-Path $Fixtures "$Name-interruption.wav"); after_audio_ms = 180 }
}

function Assert-UserMemory($Records, [string]$User, [string]$Room, [string]$Fact, [string]$OtherFact) {
    $turns = @($Records | Where-Object { $_.context.user -eq $User })
    $stored = @($turns | Where-Object {
        @($_.tool_calls | Where-Object {
            $_.name -eq 'remember' -and $_.result -and
            $_.arguments.scope.user -eq $User -and $_.arguments.text -match $Fact
        }).Count -gt 0
    })
    $recalls = @($turns | Where-Object { $_.context.route -eq 'recall' })
    if (@($recalls | Where-Object { $_.spoken_response -match $OtherFact }).Count) {
        throw "The $User session spoke another user's private fact."
    }
    $recall = @($recalls | Where-Object {
        $_.room_id -eq $Room -and $_.spoken_response -match $Fact -and $_.status -eq 'completed' -and
        @($_.tool_calls | Where-Object { $_.name -eq 'recall' -and $_.result.scope.user -eq $User }).Count -gt 0
    })
    $sessions = @($turns | ForEach-Object session_id | Sort-Object -Unique)
    if ($stored.Count -ne 1 -or $sessions.Count -ne 1 -or !$sessions[0]) {
        throw "The $User session did not store its private bicycle fact."
    }
    @{ session = $sessions[0]; recall_verified = $recall.Count -eq 1 }
}

function Verify-Iteration([string]$Directory, $Rooms) {
    $a = Get-Content -Raw -LiteralPath (Join-Path $Directory "$($Rooms[0]).json") | ConvertFrom-Json
    $b = Get-Content -Raw -LiteralPath (Join-Path $Directory "$($Rooms[1]).json") | ConvertFrom-Json
    $c = Get-Content -Raw -LiteralPath (Join-Path $Directory "$($Rooms[2]).json") | ConvertFrom-Json
    if ($a.start_unix_ms -ne $b.start_unix_ms -or $a.start_unix_ms -ne $c.start_unix_ms) {
        throw 'Room replays did not use a common time origin.'
    }
    $overlap = [Math]::Min($a.clips[1].end_ms, $b.clips[1].end_ms) -
        [Math]::Max($a.clips[1].first_ms, $b.clips[1].first_ms)
    if ($overlap -lt 500) { throw 'The two user captures did not substantially overlap.' }
    $replyOverlap = 0.0
    foreach ($left in $a.outputs) {
        foreach ($right in $b.outputs) {
            $replyOverlap = [Math]::Max($replyOverlap, [Math]::Min($left.last_end_ms, $right.last_end_ms) -
                [Math]::Max($left.first_ms, $right.first_ms))
        }
    }
    if ($replyOverlap -lt 500) { throw 'The two user replies did not substantially overlap.' }
    $decision = "Wake election alice winner $($Rooms[0]) rejected $($Rooms[2])"
    if (!(Select-String -LiteralPath (Join-Path $Directory 'core.err'),(Join-Path $Directory 'core.out') -Pattern $decision -SimpleMatch -Quiet)) {
        throw "The duplicate Alice wake did not produce a two-room election. See $Directory."
    }
    $rejected = @($c.events | Where-Object kind -eq 'wake_rejected')
    if ($rejected.Count -ne 1) { throw 'Room C did not reject exactly one duplicate wake.' }

    $records = @(Get-Content -LiteralPath (Join-Path $Directory 'turns.jsonl') | ForEach-Object { ConvertFrom-Json -InputObject $_ })
    $turns = @($records | Where-Object { $_.context.kind -eq 'network_voice' })
    if (@($turns | Where-Object status -eq 'failed').Count) { throw "A core voice turn failed. See $Directory." }
    $aliceMemory = Assert-UserMemory $turns 'alice' $Rooms[2] '\bBLUE\b' '\bRED\b'
    $bobMemory = Assert-UserMemory $turns 'bob' $Rooms[1] '\bRED\b' '\bBLUE\b'
    $alice = $aliceMemory.session
    $bob = $bobMemory.session
    if ($alice -eq $bob) { throw 'Distinct speakers received the same session.' }
    $interruptionTurns = @()
    $barge = @()
    $alreadySilent = 0
    foreach ($sample in @(@{ replay = $a; user = 'alice' }, @{ replay = $b; user = 'bob' })) {
        $clip = $sample.replay.clips[2]
        $event = $sample.replay.events | Where-Object {
            $_.kind -eq 'barge_in' -and $_.at_ms -ge ($clip.first_ms - 60) -and $_.at_ms -le $clip.end_ms
        } | Select-Object -First 1
        if (!$event -or !($turns | Where-Object {
            $_.turn_id -eq $event.turn_id -and $_.context.user -eq $sample.user -and $_.status -eq 'interrupted'
        })) {
            throw "The core did not cancel the measured interruption for $($sample.user)."
        }
        $interruptionTurns += $event.turn_id
        if ($null -eq $clip.barge_in_ms) {
            $heard = @($sample.replay.outputs | Where-Object turn_id -eq $event.turn_id)
            if ($heard.Count -ne 1 -or $heard[0].last_end_ms -ge $clip.first_ms) {
                throw "Missing the WASAPI cutoff for $($sample.user)."
            }
            # An interruption in a natural pause still cancels the turn. It has no overlapping
            # output from which to measure time to silence.
            $alreadySilent++
        } elseif ($clip.barge_in_ms -lt 0) {
            throw "Invalid WASAPI cutoff for $($sample.user)."
        } else {
            $barge += $clip.barge_in_ms
        }
    }
    $moves = @($records | Where-Object {
        $_.context.kind -eq 'handoff' -and $_.context.user -eq 'alice' -and
        $_.context.source -eq $Rooms[0] -and $_.context.destination -eq $Rooms[2] -and
        $_.context.source_cutoff_confirmed -and $_.session_id -eq $alice
    })
    if ($moves.Count -ne 1) { throw "Expected one confirmed Alice handoff. See $Directory." }
    $handoff = @($a.events | Where-Object {
        $_.kind -eq 'handoff' -and $_.destination -eq $Rooms[2] -and $_.session_id -eq $alice
    })
    if ($handoff.Count -ne 1 -or !$handoff[0].turn_id) { throw 'Source room did not report an active turn during handoff.' }
    $from = @($a.outputs | Where-Object turn_id -eq $handoff[0].turn_id)
    $to = @($c.outputs | Where-Object turn_id -eq $handoff[0].turn_id)
    if ($from.Count -ne 1 -or $to.Count -ne 1 -or $from[0].session_id -ne $alice -or $to[0].session_id -ne $alice) {
        throw 'The destination did not resume the same turn and session.'
    }
    $gap = $to[0].first_ms - $from[0].last_end_ms
    if ($gap -lt 0) { throw "Source and destination audio overlapped by $(-$gap) ms." }
    $destinationWake = $c.events | Where-Object {
        $_.kind -eq 'wake_detected' -and $_.at_ms -lt $to[0].first_ms
    } | Select-Object -Last 1
    if (!$destinationWake) { throw 'Destination wake marker is missing from handoff.' }
    if ($null -eq $a.clips[-1].first_ms -or $null -ne $a.clips[-1].ttfa_ms -or
        @($a.outputs | Where-Object first_ms -gt $to[0].first_ms).Count) {
        throw 'The old room produced playback after transfer.'
    }
    $measured = @($a.clips[1..4]) + @($b.clips[1..4]) + @($c.clips[-1])
    # The final prompt in A is heard there first. C's wake-only clips do not start replies.
    $ttfa = @($measured | ForEach-Object ttfa_ms)
    if ($ttfa.Count -ne $measured.Count -or @($ttfa | Where-Object { $null -eq $_ -or $_ -lt 0 }).Count) {
        throw "Missing a reply onset sample. See $Directory."
    }
    [ordered]@{
        directory = $Directory
        capture_overlap_ms = $overlap
        reply_overlap_ms = $replyOverlap
        alice_session = $alice
        bob_session = $bob
        alice_recall_verified = $aliceMemory.recall_verified
        bob_recall_verified = $bobMemory.recall_verified
        handoff_turn = $handoff[0].turn_id
        other_interrupted_turns = @($turns | Where-Object {
            $_.status -eq 'interrupted' -and $_.turn_id -notin $interruptionTurns
        }).Count
        ttfa_ms = $ttfa
        barge_in_ms = $barge
        barge_already_silent = $alreadySilent
        handoff_control_ms = $moves[0].context.control_ms
        handoff_to_audio_ms = $to[0].first_ms - $handoff[0].at_ms
        handoff_audio_gap_ms = $gap
        handoff_wake_to_audio_ms = $to[0].first_ms - $destinationWake.at_ms
    }
}

Push-Location $root
try {
    $app = (Resolve-Path './target/release/home-ai.exe').Path
    $satellite = (Resolve-Path './target/release/home-satellite.exe').Path
    $Fixtures = (Resolve-Path -LiteralPath $Fixtures).Path
    $SpeakerModel = (Resolve-Path -LiteralPath $SpeakerModel).Path
    if (!$SpeakerProfiles) { $SpeakerProfiles = Join-Path $Fixtures 'profiles.json' }
    $SpeakerProfiles = (Resolve-Path -LiteralPath $SpeakerProfiles).Path
    if (![IO.Path]::IsPathRooted($Report)) { $Report = Join-Path $root $Report }
    $Report = [IO.Path]::GetFullPath($Report)
    $parent = Split-Path -Parent $Report
    $null = New-Item -ItemType Directory -Path $parent -Force
    $bench = Join-Path $parent ('phase4-' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    $null = New-Item -ItemType Directory -Path $bench
    $rooms = @('room-a', 'room-b', 'room-c')
    $address = "127.0.0.1:$Port"
    $devices = ((& $satellite probe) -join "`n" | ConvertFrom-Json)
    if ($LASTEXITCODE -ne 0) { throw 'Satellite audio endpoint probe failed.' }
    if (!$RoomAOutputId) { $RoomAOutputId = Get-OutputId $devices 'SteelSeries Sonar - Chat*' }
    if (!$RoomBOutputId) { $RoomBOutputId = Get-OutputId $devices 'SteelSeries Sonar - Media*' }
    if (!$RoomCOutputId) { $RoomCOutputId = Get-OutputId $devices 'SteelSeries Sonar - Gaming*' }
    $outputs = @($RoomAOutputId, $RoomBOutputId, $RoomCOutputId)
    if (@($outputs | Sort-Object -Unique).Count -ne 3) { throw 'Use three independent reply endpoints.' }
    $credentials = Join-Path $bench 'credentials'
    & $app provision-rooms --directory $credentials @rooms | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Room credential provisioning failed.' }
    $base = Get-Content -Raw -LiteralPath $Config | ConvertFrom-Json
    $durationMs = 60000
    $scenarios = @(
        @{ duration_ms = $durationMs; clips = @(
            (New-Clip 'alice-wake' 1000), (New-Clip 'alice-ask' 3300), (New-Interrupt 'alice'),
            (New-Clip 'alice-remember' 15000), (New-Clip 'alice-ask' 26000),
            (New-Clip 'alice-recall' 46500)
        ) },
        @{ duration_ms = $durationMs; clips = @(
            (New-Clip 'bob-wake' 1000), (New-Clip 'bob-ask' 3300), (New-Interrupt 'bob'),
            (New-Clip 'bob-remember' 15500), (New-Clip 'bob-recall' 28000)
        ) },
        @{ duration_ms = $durationMs; clips = @(
            (New-Clip 'alice-wake' 1000 0.7), (New-Clip 'alice-wake' 29500), (New-Clip 'alice-recall' 42000)
        ) }
    )
    foreach ($scenario in $scenarios) {
        foreach ($clip in $scenario.clips) { $null = Resolve-Path -LiteralPath $clip.wav }
    }
    $iterations = @(for ($run = 1; $run -le $Runs; $run++) {
        $directory = Join-Path $bench "run-$run"
        $null = New-Item -ItemType Directory -Path $directory
        $base.interaction_log = Join-Path $directory 'turns.jsonl'
        $base.phase2.memory_path = Join-Path $directory 'memory.redb'
        $base.phase2.reminders_path = Join-Path $directory 'reminders.redb'
        $configPath = Join-Path $directory 'config.json'
        Write-Json $base $configPath
        $core = $null
        $clients = @()
        try {
            $coreLog = Join-Path $directory 'core'
            $core = Start-BenchProcess $app (@(
                '--config', $configPath, 'network-core', '--listen', $address, '--credentials', $credentials,
                '--speaker-model', $SpeakerModel, '--speaker-profiles', $SpeakerProfiles,
                '--speaker-threshold', $SpeakerThreshold.ToString($culture),
                '--speaker-margin', $SpeakerMargin.ToString($culture)
            ) + $rooms) $coreLog
            Wait-Core $core $coreLog $address
            $start = [DateTimeOffset]::UtcNow.AddSeconds(4).ToUnixTimeMilliseconds()
            for ($i = 0; $i -lt $rooms.Count; $i++) {
                $room = $rooms[$i]
                $scenario = Join-Path $directory "$room-scenario.json"
                Write-Json $scenarios[$i] $scenario
                $clients += Start-BenchProcess $satellite @(
                    'replay', '--core', $address, '--room', $room, '--cert', (Join-Path $credentials 'server-cert.der'),
                    '--token', (Join-Path $credentials "$room.token"), '--scenario', $scenario,
                    '--start-unix-ms', $start.ToString($culture), '--output-id', $outputs[$i],
                    '--report', (Join-Path $directory "$room.json")
                ) (Join-Path $directory $room)
            }
            $deadline = [DateTime]::UtcNow.AddMilliseconds($durationMs + 15000)
            while (@($clients | Where-Object { !$_.HasExited }).Count) {
                if ($core.HasExited) { throw "Core stopped during replay. See $coreLog.err." }
                if (@($clients | Where-Object { $_.HasExited -and $_.ExitCode -ne 0 }).Count) {
                    throw "A room replay failed. See $directory."
                }
                if ([DateTime]::UtcNow -ge $deadline) { throw "Room replay timed out. See $directory." }
                Start-Sleep -Milliseconds 150
            }
            if (@($clients | Where-Object ExitCode -ne 0).Count) { throw "A room replay failed. See $directory." }
            $sample = Verify-Iteration $directory $rooms
            Write-Host ("{0}/{1} handoff audio gap {2:F1} ms. Artifacts in {3}" -f $run, $Runs, $sample.handoff_audio_gap_ms, $directory)
            $sample
        } finally {
            foreach ($client in $clients) { Stop-BenchProcess $client }
            Stop-BenchProcess $core
        }
    })
    $summary = New-Summary $iterations $outputs
    Write-Json $summary $Report
    $summary | ConvertTo-Json -Depth 30
    if ($summary.ttfa.p50_ms -gt $MaxP50TtfaMs -or $summary.ttfa.p95_ms -gt $MaxP95TtfaMs -or
        $summary.barge_in.max_ms -gt $MaxBargeMs) {
        throw "The network voice latency gate failed. See $Report."
    }
    if ($summary.private_recall_passes.alice -ne $Runs -or $summary.private_recall_passes.bob -ne $Runs) {
        throw "Some private facts were not read back. The timing report was saved to $Report."
    }
} finally {
    Pop-Location
}
