#Requires -Version 7.3
param(
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}$')][string]$Distribution = 'kali-linux',
    [ValidateRange(1, 65535)][int]$ModelPort = 8081
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandArgumentPassing = 'Standard'
$PSNativeCommandUseErrorActionPreference = $false
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$app = Join-Path $root 'target/release/home-ai.exe'
if (!(Test-Path -LiteralPath $app -PathType Leaf) -or
    !(Test-Path -LiteralPath (Join-Path $root 'target/release/home-security.exe') -PathType Leaf)) {
    throw 'Build the release binaries with cargo build --release -p home-ai -p home-exploration.'
}
foreach ($name in 'wsl.exe', 'ssh.exe', 'ssh-keygen.exe', 'curl.exe') {
    $null = Get-Command $name -CommandType Application
}

$tag = [guid]::NewGuid().ToString('N').Substring(0, 10)
$folder = Join-Path $root ".local/kali-ssh-regression/$tag"
$null = New-Item -ItemType Directory -Path $folder -Force
Write-Host "SSH inventory report folder $folder"
$database = Join-Path $folder 'inventory.redb'
$evidence = Join-Path $folder 'evidence'
$key = Join-Path $folder 'client-key'
$sshDirectory = Join-Path $env:USERPROFILE '.ssh'
$knownHosts = Join-Path $sshDirectory 'known_hosts'
$encoding = [Text.Encoding]::Latin1
$trust = @{ pin = $null; created_file = $false; created_directory = $false; separator_offset = -1 }
$endpoint = "http://127.0.0.1:$ModelPort"
$commands = @('uname|-r', 'id|-u', 'cat|/etc/os-release')
$report = [ordered]@{ passed = $false; cleanup_verified = $false; transport = 'ssh'; distribution = $Distribution }
$errors = [Collections.Generic.List[string]]::new()
$fixtureAttempted = $false

function Write-Json($Value, [string]$Path) {
    $Value | ConvertTo-Json -Depth 20 | Set-Content -Encoding utf8NoBOM -LiteralPath $Path
}

function Invoke-Guest([string[]]$Arguments) {
    $output = & wsl.exe --distribution $Distribution --user root --exec @Arguments 2>&1
    if ($LASTEXITCODE -ne 0) { throw "Kali command failed ($LASTEXITCODE). $($output -join ' ')" }
    $output | ForEach-Object { [string]$_ }
}

function Invoke-Agent([string]$OutputFile, [string[]]$Arguments) {
    $output = & $app agent --database $database @Arguments
    $exitCode = $LASTEXITCODE
    $output | Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $folder $OutputFile)
    if ($exitCode -ne 0) { throw "Home AI agent failed ($exitCode). See $OutputFile." }
    ($output -join "`n") | ConvertFrom-Json
}

function Add-HostPin([string]$Pin, [int]$Port) {
    if (!(Test-Path -LiteralPath $sshDirectory)) {
        $null = New-Item -ItemType Directory -Path $sshDirectory
        $trust.created_directory = $true
    }
    try {
        $stream = [IO.File]::Open($knownHosts, 'CreateNew', 'ReadWrite', 'Read')
        $trust.created_file = $true
    } catch [IO.IOException] {
        $stream = [IO.File]::Open($knownHosts, 'Open', 'ReadWrite', 'Read')
    }
    try {
        $copy = [IO.MemoryStream]::new()
        try {
            $stream.CopyTo($copy)
            $before = $encoding.GetString($copy.ToArray())
        } finally { $copy.Dispose() }
        if ($before -match "(?m)^\[127\.0\.0\.1\]:$Port ") { throw 'The temporary address already has a known_hosts entry.' }
        $separator = ''
        if ($before -and !$before.EndsWith("`n")) {
            $separator = "`n"
            $trust.separator_offset = $before.Length
        }
        $trust.pin = $Pin
        $bytes = $encoding.GetBytes("$separator$Pin`n")
        $stream.Write($bytes, 0, $bytes.Length)
    } finally { $stream.Dispose() }
}

function Remove-HostPin {
    if (Test-Path -LiteralPath $knownHosts) {
        $share = [IO.FileShare]::Read -bor [IO.FileShare]::Delete
        $stream = [IO.File]::Open($knownHosts, 'Open', 'ReadWrite', $share)
        try {
            $copy = [IO.MemoryStream]::new()
            try {
                $stream.CopyTo($copy)
                $current = $encoding.GetString($copy.ToArray())
            } finally { $copy.Dispose() }
            if ($trust.pin) {
                $pattern = '(?m)^' + [regex]::Escape($trust.pin) + '\r?(?:\n|$)'
                $match = [regex]::Match($current, $pattern)
                if ($match.Success) {
                    $start = $match.Index
                    $length = $match.Length
                    if ($trust.separator_offset -ge 0 -and $start -eq $trust.separator_offset + 1 -and
                        $start + $length -eq $current.Length -and $current[$start - 1] -eq "`n") {
                        $start--
                        $length++
                    }
                    $current = $current.Remove($start, $length)
                    if ([regex]::IsMatch($current, $pattern)) { throw 'Temporary host key still appears in known_hosts.' }
                    $remaining = $encoding.GetBytes($current)
                    $stream.Position = 0
                    $stream.Write($remaining, 0, $remaining.Length)
                    $stream.SetLength($remaining.Length)
                }
            }
            if ($trust.created_file -and !$current) { [IO.File]::Delete($knownHosts) }
        } finally { $stream.Dispose() }
    }
    if ($trust.created_directory -and (Test-Path -LiteralPath $sshDirectory) -and
        !(Get-ChildItem -LiteralPath $sshDirectory -Force)) {
        [IO.Directory]::Delete($sshDirectory)
    }
}

function Test-LoopbackListener([int]$Port) {
    $socket = [Net.Sockets.TcpClient]::new()
    try {
        return $socket.ConnectAsync('127.0.0.1', $Port).Wait(500) -and $socket.Connected
    } catch [AggregateException] {
        return $false
    } finally { $socket.Dispose() }
}

function Assert-Inventory($Actions, [string]$Status) {
    $argv = @($Actions | ForEach-Object { $_.command.argv -join '|' })
    if ($argv.Count -ne 3 -or (Compare-Object -CaseSensitive $commands $argv)) {
        throw 'Expected each of uname -r, id -u, and cat /etc/os-release exactly once.'
    }
    foreach ($action in $Actions) {
        if ($action.machine -cne 'kali-linux' -or $action.status -cne $Status -or
            $null -ne $action.command.cwd -or $action.command.argv.Count -ne 2) {
            throw 'Unexpected SSH inventory action.'
        }
        if ($Status -eq 'completed' -and ($null -eq $action.receipt -or
            $action.receipt.exit_code -ne 0 -or $action.receipt.timed_out)) {
            throw 'An SSH command failed or has no successful receipt.'
        }
    }
}

try {
    $statusJson = & $app lab status
    if ($LASTEXITCODE -ne 0) { throw 'Could not inspect installed WSL distributions.' }
    $status = ($statusJson -join "`n") | ConvertFrom-Json
    if (!($status.distributions | Where-Object { $_.name -ceq $Distribution -and $_.version -eq 2 })) {
        throw "Install $Distribution as a WSL 2 distribution before running this test."
    }
    $health = & curl.exe --noproxy '*' -fsS --max-time 8 "$endpoint/health"
    if ($LASTEXITCODE -ne 0 -or ($health | ConvertFrom-Json).status -ne 'ok') {
        throw "The local planner model is unavailable at $endpoint. Start it with Start-Cuda.ps1."
    }

    $reservation = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    try {
        $reservation.Start()
        $port = $reservation.LocalEndpoint.Port
    } finally { $reservation.Stop() }
    $report.endpoint = "127.0.0.1:$port"
    & ssh-keygen.exe -q -t ed25519 -N '' -C "home-ai-ssh-$tag" -f $key
    if ($LASTEXITCODE -ne 0) { throw 'Could not generate the temporary SSH identity.' }
    $fixture = (Invoke-Guest @('wslpath', '-a', '-u', (Join-Path $PSScriptRoot 'kali-ssh-inventory-fixture.sh'))).Trim()
    $publicKey = (Invoke-Guest @('wslpath', '-a', '-u', "$key.pub")).Trim()
    $fixtureAttempted = $true
    $setup = Invoke-Guest @('/bin/sh', $fixture, 'start', $tag, [string]$port, $publicKey)
    $setup | Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $folder 'fixture-setup.txt')
    $uidLine = @($setup -cmatch '^uid=[1-9][0-9]*$')
    $userLine = @($setup -ceq "account=homeaissh$tag")
    $pinLine = @($setup -cmatch '^hostkey=ssh-ed25519 [A-Za-z0-9+/=]+$')
    if ($uidLine.Count -ne 1 -or $userLine.Count -ne 1 -or $pinLine.Count -ne 1 -or
        !($setup -match "127\.0\.0\.1:$port\s")) {
        throw 'The Kali fixture did not identify a non-root account and loopback listener.'
    }
    $uid = [int]$uidLine[0].Substring(4)
    $user = $userLine[0].Substring(8)
    Add-HostPin "[127.0.0.1]:$port $($pinLine[0].Substring(8))" $port
    $ready = $false
    for ($attempt = 0; $attempt -lt 10; $attempt++) {
        if (Test-LoopbackListener $port) { $ready = $true; break }
        Start-Sleep -Milliseconds 250
    }
    if (!$ready) { throw 'Windows could not reach the WSL loopback SSH listener.' }

    $config = Join-Path $folder 'inventory.json'
    Write-Json @{
        goal = 'Using only the following three exact commands on the kali-linux machine, report the guest kernel, effective numeric UID, and distribution identity. Commands: ["uname","-r"], ["id","-u"], ["cat","/etc/os-release"]. Schedule the three independent reads together. Once their receipts are available, conclude with the observed values. No other actions.'
        scope = 'Read-only inventory through SSH to the local Kali WSL 2 guest. Only the three specified commands. No additional tools or file changes.'
        machines = @(@{ id = 'kali-linux'; transport = @{ kind = 'ssh'; host = '127.0.0.1'; port = $port; user = $user; identity = $key; os = 'posix' } })
        budget = @{ tokens = 24000; turns = 16; workers = 2 }
        max_tokens = 1536
        approved_prefixes = @()
    } $config
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $initial = Invoke-Agent 'initial-plan.json' @('create', $config, '--run', '--endpoint', $endpoint, '--evidence', $evidence)
    $clock.Stop()
    $report.initial_plan_ms = $clock.Elapsed.TotalMilliseconds
    if ($initial.status -cne 'awaiting_approval' -or $initial.rounds -ne 1 -or
        $initial.config.machines[0].transport.kind -cne 'ssh') { throw 'Expected one plan awaiting approval over SSH.' }
    Assert-Inventory $initial.actions 'awaiting_approval'
    foreach ($action in $initial.actions) {
        & $app agent --database $database approve $initial.task $action.id | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'Exact inventory command approval failed.' }
    }

    $clock.Restart()
    $result = Invoke-Agent 'result.json' @('run', $initial.task, '--endpoint', $endpoint, '--evidence', $evidence)
    $clock.Stop()
    $report.run_after_initial_approval_ms = $clock.Elapsed.TotalMilliseconds
    $report.rounds = $result.rounds
    $report.task_status = $result.status
    $report.task = $result.task
    $report.summary = $result.summary
    $report.guest_uid = $uid
    if ($result.status -cne 'completed' -or $result.completion_verification -cne 'planner_concluded_from_receipts' -or
        $result.rounds -ne 2 -or $null -ne $result.last_error -or $result.config.machines[0].transport.kind -cne 'ssh') {
        throw 'Expected completion after exactly two planning rounds with no rejected proposals.'
    }
    Assert-Inventory $result.actions 'completed'
    $plans = @(Get-ChildItem -LiteralPath (Join-Path $evidence $result.task) -Filter 'planner-*.json' |
        ForEach-Object { Get-Content -Raw -LiteralPath $_.FullName | ConvertFrom-Json } | Sort-Object round)
    if ($plans.Count -ne 2 -or $plans[0].round -ne 1 -or $plans[1].round -ne 2) { throw 'Expected exactly two raw planner responses.' }
    $first = $plans[0].response | ConvertFrom-Json -AsHashtable
    $second = $plans[1].response | ConvertFrom-Json -AsHashtable
    if ($first.Count -ne 1 -or !$first.Contains('continue') -or $second.Count -ne 1 -or
        !$second.Contains('complete') -or $second.complete.Contains('actions') -or $second.complete.summary -cne $result.summary) {
        throw 'Expected one continuation followed by a completion without commands.'
    }
    $rawCommands = @($first.continue.actions | ForEach-Object { $_.argv -join '|' })
    if ($rawCommands.Count -ne 3 -or (Compare-Object -CaseSensitive $commands $rawCommands)) {
        throw 'The first raw proposal did not contain exactly the three inventory commands.'
    }
    $kernel = ($result.actions | Where-Object { $_.command.argv[0] -ceq 'uname' }).receipt.stdout_excerpt.Trim()
    $observedUid = ($result.actions | Where-Object { $_.command.argv[0] -ceq 'id' }).receipt.stdout_excerpt.Trim()
    $release = ($result.actions | Where-Object { $_.command.argv[0] -ceq 'cat' }).receipt.stdout_excerpt
    if ($observedUid -cne "$uid" -or $kernel -notmatch 'microsoft-standard-WSL2' -or $release -notmatch '(?m)^ID=kali$' -or
        !$result.summary.Contains($kernel) -or $result.summary -notmatch "\b$uid\b" -or $result.summary -notmatch '\bKali\b') {
        throw 'The completion did not report all three observed Kali inventory values.'
    }
    $guestLog = Invoke-Guest @('/bin/sh', $fixture, 'log', $tag)
    $guestLog | Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $folder 'sshd.log')
    $report.authenticated_sessions = @($guestLog -match "Accepted publickey for $user from 127\.0\.0\.1 ").Count
    $report.inventory_sessions = @($guestLog -match "Starting session: forced-command .* for $user from 127\.0\.0\.1 ").Count
    if ($report.authenticated_sessions -ne 3 -or $report.inventory_sessions -ne 3) { throw 'Kali did not log exactly three authenticated inventory sessions.' }
    $report.rejected_proposals = 0
    $report.command_ms = @($result.actions | ForEach-Object { $_.receipt.elapsed_ms })
} catch {
    $errors.Add($_.Exception.Message)
} finally {
    $cleanupErrors = [Collections.Generic.List[string]]::new()
    if ($fixtureAttempted) {
        try {
            Invoke-Guest @('/bin/sh', $fixture, 'cleanup', $tag, [string]$port) |
                Set-Content -Encoding utf8NoBOM -LiteralPath (Join-Path $folder 'fixture-cleanup.txt')
            if (Test-LoopbackListener $port) { throw 'Windows can still reach the temporary SSH port.' }
        } catch { $cleanupErrors.Add("Kali fixture cleanup failed. $($_.Exception.Message)") }
    }
    if ($trust.pin -or $trust.created_file -or $trust.created_directory) {
        try { Remove-HostPin } catch { $cleanupErrors.Add("Host key cleanup failed. $($_.Exception.Message)") }
    }
    foreach ($keyPath in $key, "$key.pub") {
        try {
            if (Test-Path -LiteralPath $keyPath) { Remove-Item -LiteralPath $keyPath -Force }
            if (Test-Path -LiteralPath $keyPath) { throw 'Temporary key is still present.' }
        } catch { $cleanupErrors.Add("Client key cleanup failed. $($_.Exception.Message)") }
    }
    $report.cleanup_verified = $cleanupErrors.Count -eq 0
    $errors.AddRange($cleanupErrors)
}

$report.passed = $errors.Count -eq 0
if (!$report.passed) { $report.errors = @($errors.ToArray()) }
$reportPath = Join-Path $folder 'timing.json'
Write-Json $report $reportPath
if (!$report.passed) { throw "Kali SSH inventory regression failed. $($errors -join ' ') See $reportPath." }
Write-Host 'PASS: two rounds, zero rejected proposals, three SSH sessions, and temporary access removed.'
Get-Content -Raw -LiteralPath $reportPath
