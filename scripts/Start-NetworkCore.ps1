[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Manifest,
    [ValidateRange(5, 300)][int]$StartupTimeoutSeconds = 90
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$manifestPath = (Resolve-Path -LiteralPath $Manifest).Path
$stateDirectory = Split-Path -Parent $manifestPath
$settings = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
$logDirectory = Join-Path $stateDirectory 'logs'
$stopFile = Join-Path $stateDirectory 'stop'

function Resolve-CorePath([string]$Path) {
    if (![IO.Path]::IsPathRooted($Path)) { $Path = Join-Path $root $Path }
    [IO.Path]::GetFullPath($Path)
}

function Start-CoreChild([string]$Executable, [string[]]$Arguments, [string]$LogName) {
    $commandLine = ($Arguments | ForEach-Object {
        '"' + ($_ -replace '(\\*)"', '${1}${1}\"' -replace '(\\+)$', '${1}${1}') + '"'
    }) -join ' '
    $process = Start-Process -FilePath $Executable -ArgumentList $commandLine -WorkingDirectory $root `
        -WindowStyle Hidden -RedirectStandardOutput (Join-Path $logDirectory "$LogName.out") `
        -RedirectStandardError (Join-Path $logDirectory "$LogName.err") -PassThru
    $null = $process.Handle
    $process
}

function Write-CoreLog([string]$Message) {
    $path = Join-Path $logDirectory 'supervisor.log'
    if ((Test-Path -LiteralPath $path) -and (Get-Item -LiteralPath $path).Length -gt 1MB) {
        Move-Item -LiteralPath $path -Destination (Join-Path $logDirectory 'supervisor.previous.log') -Force
    }
    Add-Content -LiteralPath $path -Value ('{0:O} {1}' -f [DateTimeOffset]::Now, $Message)
}

function Test-CoreModel([int]$Port) {
    $reply = & curl.exe --noproxy '*' --silent --fail --max-time 2 "http://127.0.0.1:$Port/health"
    $LASTEXITCODE -eq 0 -and ($reply -match '"status"\s*:\s*"ok"')
}

function Test-CoreAddress([Net.IPAddress]$Address) {
    foreach ($adapter in [Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()) {
        if ($adapter.OperationalStatus -ne [Net.NetworkInformation.OperationalStatus]::Up) { continue }
        foreach ($interfaceAddress in $adapter.GetIPProperties().UnicastAddresses) {
            if ($interfaceAddress.Address.Equals($Address)) { return $true }
        }
    }
    $false
}

function Stop-CoreChild([Diagnostics.Process]$Process) {
    try {
        if (!$Process.HasExited) {
            $Process.Kill()
            $null = $Process.WaitForExit(5000)
        }
    } finally {
        $Process.Dispose()
    }
}

function Get-SpeakerProfileStamp {
    if ([IO.File]::Exists($speakerProfiles)) {
        [IO.File]::GetLastWriteTimeUtc($speakerProfiles)
    }
}

function Test-CommitHeadroom([long]$ModelMiB) {
    try {
        $memory = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfOS_Memory `
            -Property CommitLimit,CommittedBytes -ErrorAction Stop
        return $memory.CommitLimit -gt $memory.CommittedBytes -and
            ($memory.CommitLimit - $memory.CommittedBytes) -ge (($ModelMiB + $commitReserveMiB) * 1MB)
    } catch {
        return $false
    }
}

if ($settings.listen_ipv4 -notmatch '^(?:\d{1,3}\.){3}\d{1,3}$') { throw 'Choose a specific LAN IPv4 address.' }
$address = [Net.IPAddress]::Parse($settings.listen_ipv4)
if ([Net.IPAddress]::IsLoopback($address) -or $address.Equals([Net.IPAddress]::Any)) {
    throw 'Choose the 5090 LAN address for room connections.'
}
$roomPort = [int]$settings.room_port
$models = @($settings.models)
if ($roomPort -lt 1 -or $roomPort -gt 65535 -or !$settings.room_ids -or $models.Count -eq 0) {
    throw 'The startup manifest needs a valid room port, room IDs, and model servers.'
}
$ports = @($roomPort)
$commitBudgetMiB = 0L
$commitReserveMiB = 6144
$hasCommitBudgets = $true
foreach ($model in $models) {
    $port = [int]$model.port
    if ($port -lt 1 -or $port -gt 65535 -or $port -in $ports -or [int]$model.slots -lt 1) {
        throw 'Model servers need unique loopback ports and at least one slot.'
    }
    $contextPerSlot = 0
    if ($null -ne $model.context_per_slot -and
        (![int]::TryParse([string]$model.context_per_slot, [ref]$contextPerSlot) -or
            $contextPerSlot -lt 1024 -or $contextPerSlot -gt 32768)) {
        throw "Set context_per_slot to an integer from 1024 through 32768 for model port $port."
    }
    $modelBudget = 0L
    if (![long]::TryParse([string]$model.commit_budget_mib, [ref]$modelBudget) -or $modelBudget -lt 1) {
        $hasCommitBudgets = $false
    } else {
        $commitBudgetMiB += $modelBudget
    }
    $ports += $port
}
$app = Resolve-CorePath 'target/release/home-ai.exe'
$config = Resolve-CorePath $settings.config
$credentials = Resolve-CorePath $settings.credentials
$speakerProfiles = Resolve-CorePath $settings.speaker_profiles
if (!(Test-Path -LiteralPath $app -PathType Leaf) -or !(Test-Path -LiteralPath $config -PathType Leaf) -or
    !(Test-Path -LiteralPath $credentials -PathType Container)) {
    throw 'Build the release application and configure the core and room credentials before startup.'
}
$null = New-Item -ItemType Directory -Path $logDirectory -Force
$coreArguments = @('--config', $config, 'network-core', '--listen', "${address}:$roomPort",
    '--credentials', $credentials, '--speaker-profiles', $speakerProfiles, '--allow-unenrolled')
$lock = $null
try {
    $lock = [IO.File]::Open((Join-Path $stateDirectory 'supervisor.lock'), [IO.FileMode]::OpenOrCreate,
        [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
} catch [IO.IOException] {
    throw 'This deployment already has a network core supervisor.'
}
$previousRustLog = $env:RUST_LOG
$previousNoProxy = $env:NO_PROXY
try {
    $env:RUST_LOG = 'home_ai::voice=info'
    $env:NO_PROXY = '127.0.0.1,localhost,::1'
    $voiceRetryAt = [DateTimeOffset]::MinValue
    Write-CoreLog "Supervisor $PID started."
    if (!$hasCommitBudgets) {
        Write-CoreLog 'Model commit budgets are missing or invalid. Keeping room links available with voice off.'
    }
    while (!(Test-Path -LiteralPath $stopFile -PathType Leaf)) {
        $children = [Collections.Generic.List[Diagnostics.Process]]::new()
        $voiceEnabled = $false
        try {
            while (!(Test-CoreAddress $address)) {
                if (Test-Path -LiteralPath $stopFile -PathType Leaf) { break }
                Start-Sleep -Seconds 2
            }
            if (Test-Path -LiteralPath $stopFile -PathType Leaf) { break }
            $profileStamp = Get-SpeakerProfileStamp
            $voiceEnabled = $hasCommitBudgets -and $null -ne $profileStamp -and [DateTimeOffset]::UtcNow -ge $voiceRetryAt -and
                (Test-CommitHeadroom $commitBudgetMiB)
            $remainingBudgetMiB = $commitBudgetMiB
            $launchModels = if ($voiceEnabled) { $models }
            foreach ($model in $launchModels) {
                $port = [int]$model.port
                $slots = [int]$model.slots
                $contextPerSlot = if ($null -ne $model.context_per_slot) { [int]$model.context_per_slot } else { 4096 }
                $runtime = Resolve-CorePath $model.runtime
                $weights = Resolve-CorePath $model.weights
                if (!(Test-CommitHeadroom $remainingBudgetMiB)) {
                    throw "Model startup would leave less than $commitReserveMiB MiB of Windows commit headroom."
                }
                if (Test-CoreModel $port) { throw "The reserved model port $port is already running." }
                $modelArguments = @('--offline', '--host', '127.0.0.1', '--port', "$port", '--no-ui',
                    '--cors-origins', "http://127.0.0.1:$port", '--no-cors-credentials',
                    '--model', $weights, '--gpu-layers', 'all', '--parallel', "$slots",
                    '--ctx-size', ($slots * $contextPerSlot).ToString(), '--flash-attn', 'on',
                    '--temp', '0', '--cache-ram', '0', '--no-cache-idle-slots')
                $process = Start-CoreChild $runtime $modelArguments "model-$port"
                $children.Add($process)
                $deadline = [DateTimeOffset]::UtcNow.AddSeconds($StartupTimeoutSeconds)
                $nextMemoryCheck = [DateTimeOffset]::MinValue
                while (!$process.HasExited -and [DateTimeOffset]::UtcNow -lt $deadline -and
                    $profileStamp -eq (Get-SpeakerProfileStamp) -and
                    !(Test-Path -LiteralPath $stopFile -PathType Leaf)) {
                    if ([DateTimeOffset]::UtcNow -ge $nextMemoryCheck) {
                        if (!(Test-CommitHeadroom 0)) { throw 'Windows commit headroom dropped during model startup.' }
                        $nextMemoryCheck = [DateTimeOffset]::UtcNow.AddSeconds(1)
                    }
                    if (Test-CoreModel $port) { break }
                    Start-Sleep -Milliseconds 400
                }
                if (Test-Path -LiteralPath $stopFile -PathType Leaf) { break }
                if ($profileStamp -ne (Get-SpeakerProfileStamp)) { break }
                if ($process.HasExited -or !(Test-CoreModel $port)) {
                    throw "Model on port $port did not become ready. See model-$port.err."
                }
                $remainingBudgetMiB -= [long]$model.commit_budget_mib
                Write-CoreLog "Model $($process.Id) is ready on loopback port $port."
            }
            if (Test-Path -LiteralPath $stopFile -PathType Leaf) { break }
            if ($profileStamp -ne (Get-SpeakerProfileStamp)) { continue }
            if ($voiceEnabled -and !(Test-CommitHeadroom 0)) { throw 'Windows commit headroom dropped after model startup.' }
            $arguments = $coreArguments
            $mode = 'voice'
            if (!$voiceEnabled) {
                $arguments += '--room-links-only'
                $mode = 'room links only'
            }
            $core = Start-CoreChild $app ($arguments + @($settings.room_ids)) 'core'
            $children.Add($core)
            Write-CoreLog "Core $($core.Id) starting on ${address}:$roomPort in $mode mode."
            $nextMemoryCheck = [DateTimeOffset]::UtcNow.AddSeconds(5)
            while (!(Test-Path -LiteralPath $stopFile -PathType Leaf) -and $profileStamp -eq (Get-SpeakerProfileStamp)) {
                $failed = $children | Where-Object HasExited | Select-Object -First 1
                if ($failed) { throw "Required process $($failed.Id) exited with code $($failed.ExitCode)." }
                if ($hasCommitBudgets -and $null -ne $profileStamp -and [DateTimeOffset]::UtcNow -ge $nextMemoryCheck) {
                    if ($voiceEnabled -and !(Test-CommitHeadroom 0)) {
                        throw 'Windows commit headroom dropped below the reserve. Suspending voice models.'
                    }
                    if (!$voiceEnabled -and [DateTimeOffset]::UtcNow -ge $voiceRetryAt -and
                        (Test-CommitHeadroom $commitBudgetMiB)) { break }
                    $nextMemoryCheck = [DateTimeOffset]::UtcNow.AddSeconds(5)
                }
                Start-Sleep -Seconds 1
            }
            continue
        } catch {
            if ($voiceEnabled) {
                $voiceRetryAt = [DateTimeOffset]::UtcNow.AddSeconds(30)
                Write-CoreLog "$_. Restoring room links and deferring model startup."
                continue
            }
            Write-CoreLog "$_. Retrying room links in ten seconds."
        } finally {
            # Shut the core down before stopping any backend it can still call.
            for ($index = $children.Count - 1; $index -ge 0; $index--) {
                Stop-CoreChild $children[$index]
            }
        }
        for ($wait = 0; $wait -lt 10 -and !(Test-Path -LiteralPath $stopFile -PathType Leaf); $wait++) {
            Start-Sleep -Seconds 1
        }
    }
} finally {
    $env:RUST_LOG = $previousRustLog
    $env:NO_PROXY = $previousNoProxy
    if (Test-Path -LiteralPath $stopFile -PathType Leaf) { Remove-Item -LiteralPath $stopFile }
    Write-CoreLog "Supervisor $PID stopped."
    $lock.Dispose()
}
