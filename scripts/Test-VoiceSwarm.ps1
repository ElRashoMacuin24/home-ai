[CmdletBinding()]
param(
    [string]$Config = 'config/default.json',
    [string]$OutputId,
    [ValidateRange(5, 60)][int]$WaitSeconds = 45,
    [switch]$Display,
    [switch]$PrepareOnly
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

function Write-Json($Value, [string]$Path) {
    [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 40))
}

function Assert-Spoken($Entry, [string]$Description) {
    if ($Entry.status -ne 'completed' -or [string]::IsNullOrWhiteSpace($Entry.spoken_response) -or
        $null -eq $Entry.timings.offsets_us.playback_started) {
        throw "$Description did not finish spoken playback."
    }
}

function Get-ProjectId($Entry, [string]$Description) {
    $id = [uint64]0
    if (![uint64]::TryParse([string]$Entry.context.swarm_project_id, [ref]$id) -or $id -eq 0) {
        throw "$Description has no positive swarm project ID."
    }
    return $id
}

Push-Location $root
$runDirectory = $null
$summary = $null
try {
    $configPath = (Resolve-Path -LiteralPath $Config).Path
    $app = Join-Path $root 'target/release/home-ai.exe'
    if (!(Test-Path -LiteralPath $app -PathType Leaf)) {
        throw 'Build the release home-ai executable before running voice swarm verification.'
    }
    $testConfig = Get-Content -Raw -LiteralPath $configPath | ConvertFrom-Json -AsHashtable
    if (!$testConfig.voice -or !$testConfig.phase2) {
        throw 'Voice swarm verification requires both voice and Phase 2 configuration.'
    }
    if (!($testConfig.assistant_models | Where-Object { $_.id -eq 'inkling' })) {
        throw 'The supplied config must include the Inkling model with ID inkling.'
    }

    $runName = 'voice-swarm-{0}-{1}' -f [DateTime]::UtcNow.ToString('yyyyMMdd-HHmmss'), [Guid]::NewGuid().ToString('N')
    $runDirectory = Join-Path $root ".local/$runName"
    New-Item -ItemType Directory -Path $runDirectory | Out-Null
    $replayPath = Join-Path $runDirectory 'replay.json'
    $diagnosticsPath = Join-Path $runDirectory 'replay.log'
    $renderReportPath = Join-Path $runDirectory 'render.json'
    $screenshotPath = Join-Path $runDirectory 'face.png'
    $isolatedConfigPath = Join-Path $runDirectory 'config.json'
    $settingsPath = Join-Path $runDirectory 'assistant-settings.json'
    $roster = [ordered]@{ manager = 'inkling'; workers = @('qwen-fast', 'inkling') }

    # All writable stores belong to this run. Asset paths still resolve from the workspace.
    $testConfig['assistant_settings'] = $settingsPath
    $testConfig['interaction_log'] = Join-Path $runDirectory 'turns.jsonl'
    if ($testConfig.Contains('exploration_store') -and $testConfig.exploration_store) {
        $testConfig['exploration_store'] = Join-Path $runDirectory 'exploration.redb'
    }
    $testConfig.phase2['memory_path'] = Join-Path $runDirectory 'memory.redb'
    $testConfig.phase2['reminders_path'] = Join-Path $runDirectory 'reminders.redb'
    if ($testConfig.phase2.native_agent) {
        $testConfig.phase2.native_agent['database'] = Join-Path $runDirectory 'agent.redb'
    }
    Write-Json $testConfig $isolatedConfigPath
    Write-Json ([ordered]@{ model_id = 'inkling'; swarm = $roster }) $settingsPath

    $phrases = [ordered]@{
        project = 'Start a swarm project to plan an indoor seed garden with a materials list and a short risk review.'
        tools = 'Calculate twelve times seven and tell me the current time.'
        status = 'Swarm status.'
    }
    $clips = @(
        (Join-Path $runDirectory 'project.wav'),
        (Join-Path $runDirectory 'tools.wav'),
        (Join-Path $runDirectory 'status.wav')
    )
    Add-Type -AssemblyName System.Speech
    $speaker = [System.Speech.Synthesis.SpeechSynthesizer]::new()
    try {
        $speaker.SelectVoice('Microsoft Zira Desktop')
        $speaker.Rate = 0
        $format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(
            16000,
            [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
            [System.Speech.AudioFormat.AudioChannel]::Mono
        )
        $speaker.SetOutputToWaveFile($clips[0], $format)
        $project = [System.Speech.Synthesis.PromptBuilder]::new()
        $project.AppendText($phrases.project)
        $project.AppendBreak([TimeSpan]::FromMilliseconds(250))
        $speaker.Speak($project)
        $speaker.SetOutputToWaveFile($clips[1], $format)
        $speaker.Speak($phrases.tools)
        $speaker.SetOutputToWaveFile($clips[2], $format)
        $speaker.Speak($phrases.status)
        $speaker.SetOutputToNull()
    } finally {
        $speaker.Dispose()
    }

    $replayArguments = @('--config', $isolatedConfigPath, 'voice-replay', '--wait-seconds', $WaitSeconds.ToString())
    if ($OutputId) { $replayArguments += '--output-id', $OutputId }
    if ($Display) { $replayArguments += '--display', '--render-report', $renderReportPath, '--screenshot', $screenshotPath }
    # Ask for status early so the resulting turn can coexist with automatic completion.
    $replayArguments += @($clips[0], $clips[2], $clips[1])
    $summary = [ordered]@{
        passed = $false
        prepared_only = [bool]$PrepareOnly
        display = [bool]$Display
        directory = $runDirectory
        source_config = $configPath
        config = $isolatedConfigPath
        settings = $settingsPath
        replay = $replayPath
        diagnostics = $diagnosticsPath
        voice = 'Microsoft Zira Desktop'
        roster = $roster
        phrases = $phrases
        arguments = $replayArguments
    }
    if ($Display) {
        $summary['render_report'] = $renderReportPath
        $summary['screenshot'] = $screenshotPath
    }
    Write-Json $summary (Join-Path $runDirectory 'summary.json')
    if ($PrepareOnly) {
        Write-Host "Prepared isolated voice swarm fixtures in $runDirectory."
        [pscustomobject]$summary
        return
    }

    Write-Host "Running voice swarm replay. Evidence will be saved in $runDirectory."
    if ($Display) {
        Write-Host 'Watch the native face for the project and progress updates. Let replay finish so it can save the final frame and render report.'
    }
    & $app @replayArguments 1> $replayPath 2> $diagnosticsPath
    if ($LASTEXITCODE -ne 0) {
        throw "Voice replay exited with code $LASTEXITCODE. See $diagnosticsPath."
    }
    if ($Display) {
        if (!(Test-Path -LiteralPath $renderReportPath -PathType Leaf) -or
            !(Test-Path -LiteralPath $screenshotPath -PathType Leaf)) {
            throw 'The displayed replay did not save both render evidence files.'
        }
        $render = Get-Content -Raw -LiteralPath $renderReportPath | ConvertFrom-Json
        if ($render.presented_frames -le 0) { throw 'The displayed replay presented no frames.' }
        $summary['presented_frames'] = $render.presented_frames
    }
    $records = @(Get-Content -Raw -LiteralPath $replayPath | ConvertFrom-Json)
    if ($records.Count -eq 0) { throw 'Voice replay returned no interaction records.' }
    $summary['records'] = $records.Count
    if (@($records | Where-Object { $_.status -eq 'failed' }).Count -gt 0) {
        throw 'At least one replay interaction failed.'
    }

    # The replay array is emitted in completed-playback order, which establishes
    # the tool response happened after acknowledgement and before the final notice.
    $indexed = @(for ($index = 0; $index -lt $records.Count; $index++) {
        [pscustomobject]@{ index = $index; record = $records[$index] }
    })
    $start = $indexed | Where-Object {
        $_.record.context.route -eq 'swarm' -and
        $_.record.transcript -match '\bSTART\s+A\s+SWARM\s+PROJECT(?:ED)?\b' -and
        $_.record.spoken_response -match '\bstarted\b.+\bswarm project\b'
    } | Select-Object -First 1
    if (!$start) { throw 'The spoken project did not receive a swarm start acknowledgement.' }
    Assert-Spoken $start.record 'Swarm start acknowledgement'
    $projectId = Get-ProjectId $start.record 'Swarm start acknowledgement'
    $summary['swarm_project_id'] = $projectId

    $ordinary = $indexed | Where-Object {
        $_.index -gt $start.index -and
        @($_.record.tool_calls | Where-Object { $_.name -eq 'calculate' -and $_.result.value -eq 84 -and !$_.error }).Count -gt 0 -and
        @($_.record.tool_calls | Where-Object { $_.name -eq 'local_time' -and $_.result.time -and !$_.error }).Count -gt 0
    } | Select-Object -First 1
    if (!$ordinary) { throw 'The independent calculation and clock request did not return both tool results.' }
    Assert-Spoken $ordinary.record 'Independent calculation and clock response'

    $status = $indexed | Where-Object {
        $_.index -gt $start.index -and $_.record.context.route -eq 'swarm' -and
        $_.record.transcript -match '\bSWARM\s+STATUS\b'
    } | Select-Object -First 1
    if (!$status) { throw 'The spoken swarm status request was not routed to the active project.' }
    Assert-Spoken $status.record 'Swarm status response'
    if ((Get-ProjectId $status.record 'Swarm status response') -ne $projectId) {
        throw 'Swarm status described a different project than the project start.'
    }
    if ($status.record.spoken_response -match 'no swarm project|no running swarm project|cancelled|canceled') {
        throw 'Swarm status did not describe the project that was started.'
    }

    $terminalPattern = '\b(?:swarm\s+report\s+is\s+ready|(?:swarm\s+)?project\s+(?:is\s+)?(?:now\s+)?complete(?:d)?)\b'
    $announcements = @($indexed | Where-Object { $_.index -gt $start.index -and $_.record.context.kind -eq 'swarm_progress' })
    foreach ($announcement in $announcements) {
        if ((Get-ProjectId $announcement.record 'Automatic swarm announcement') -ne $projectId) {
            throw 'An automatic swarm announcement described a different project than the project start.'
        }
    }
    $terminal = $announcements | Where-Object { $_.record.spoken_response -match $terminalPattern } | Select-Object -First 1
    if (!$terminal) { throw "No automatic spoken swarm completion arrived within the replay wait of $WaitSeconds seconds." }
    Assert-Spoken $terminal.record 'Automatic swarm completion'
    $result = $terminal.record.context.swarm
    $successfulModels = @($result.workers | Where-Object success | ForEach-Object model | Sort-Object -Unique)
    if ($result.manager -ne 'inkling' -or $successfulModels.Count -ne 2 -or
        'qwen-fast' -notin $successfulModels -or 'inkling' -notin $successfulModels) {
        throw 'The Inkling manager did not complete the voice project with both specialist models.'
    }
    if ($ordinary.index -ge $terminal.index) {
        throw 'The independent tool response did not finish before the swarm completion notification.'
    }
    $updates = @($announcements | Where-Object {
        $_.index -lt $terminal.index -and $_.record.response -match 'planning|assigned|specialist|putting the results together'
    })
    if ($updates.Count -eq 0) { throw 'No automatic stage update started playback while the swarm project ran.' }
    $bargeMs = @(foreach ($update in $updates) {
        if ($update.record.status -eq 'interrupted') {
            $time = $update.record.timings.offsets_us
            if ($null -eq $time.playback_started -or $null -eq $time.barge_in -or
                $null -eq $time.playback_silenced -or $time.playback_silenced -lt $time.barge_in) {
                throw 'An interrupted project update did not provide playback and interruption evidence.'
            }
            ($time.playback_silenced - $time.barge_in) / 1000
        } else {
            Assert-Spoken $update.record 'Automatic swarm stage update'
        }
    })

    $summary['passed'] = $true
    $summary['start_index'] = $start.index
    $summary['ordinary_tool_index'] = $ordinary.index
    $summary['status_index'] = $status.index
    $summary['terminal_index'] = $terminal.index
    $summary['stage_update_count'] = $updates.Count
    $summary['interrupted_stage_update_ms'] = $bargeMs
    $summary['model_outcome'] = $result
    $summary['spoken_timeline'] = @($indexed | ForEach-Object {
        [ordered]@{
            index = $_.index
            turn_id = $_.record.turn_id
            transcript = $_.record.transcript
            route = $_.record.context.route
            kind = $_.record.context.kind
            swarm_project_id = $_.record.context.swarm_project_id
            status = $_.record.status
            spoken = $_.record.spoken_response
        }
    })
    Write-Json $summary (Join-Path $runDirectory 'summary.json')
    Write-Host "Voice swarm replay passed with $($updates.Count) stage playback events and a completed independent tool request before the final announcement."
    Write-Host "Evidence saved in $runDirectory."
    [pscustomobject]$summary
} catch {
    if ($summary -and $runDirectory) {
        $summary['error'] = $_.Exception.Message
        Write-Json $summary (Join-Path $runDirectory 'summary.json')
    }
    throw
} finally {
    Pop-Location
}
