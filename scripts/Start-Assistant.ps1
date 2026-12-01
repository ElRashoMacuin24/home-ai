param(
    [string]$Config = 'config/default.json',
    [string]$Profile,
    [string]$Model,
    [string]$VoiceReference,
    [string]$InputId,
    [string]$OutputId,
    [ValidateSet('amber', 'green', 'cyan', 'clean', 'low-power')][string]$Preset,
    [ValidateRange(1, 3600)][int]$Seconds,
    [ValidateRange(5, 300)][int]$StartupTimeoutSeconds = 120,
    [switch]$Headless,
    [switch]$AlwaysListen,
    [switch]$StockVoice
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$app = Join-Path $root 'target/release/home-ai.exe'
$server = Join-Path $root '.local/llama-b12308-cuda-13.5/llama-server.exe'
$owned = [Collections.Generic.List[Diagnostics.Process]]::new()
$logDir = Join-Path $root ('.local/assistant-launch/' + [guid]::NewGuid().ToString('N'))

function Resolve-AssistantFile([string]$Path, [string]$Description) {
    if (![IO.Path]::IsPathRooted($Path)) { $Path = Join-Path $root $Path }
    if (!(Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "$Description is missing at $Path."
    }
    (Resolve-Path -LiteralPath $Path).ProviderPath
}

function Get-LoopbackEndpoint([string]$Endpoint, [string]$Tier) {
    $uri = $null
    $address = $null
    if (![uri]::TryCreate($Endpoint, [UriKind]::Absolute, [ref]$uri) -or
        $uri.Scheme -ne 'http' -or $uri.AbsolutePath -ne '/' -or
        $uri.Query -or $uri.Fragment -or $uri.UserInfo -or
        ![net.ipaddress]::TryParse($uri.Host.Trim('[', ']'), [ref]$address) -or
        ![net.ipaddress]::IsLoopback($address) -or $uri.Port -lt 1) {
        throw "The $Tier model needs a loopback HTTP address such as http://127.0.0.1:8080."
    }
    $uri
}

function Test-ModelReady([uri]$Endpoint) {
    $health = [uri]::new($Endpoint, 'health').AbsoluteUri
    try {
        $response = & curl.exe --noproxy '*' --silent --fail --max-time 1 $health 2>$null
        return $LASTEXITCODE -eq 0 -and (($response -join "`n" | ConvertFrom-Json).status -eq 'ok')
    } catch {
        return $false
    }
}

function Test-ModelPort([uri]$Endpoint) {
    $address = [net.ipaddress]::Parse($Endpoint.Host.Trim('[', ']'))
    $client = [net.sockets.tcpclient]::new($address.AddressFamily)
    try {
        $pending = $client.ConnectAsync($address, $Endpoint.Port)
        return $pending.Wait(500) -and $client.Connected
    } catch {
        return $false
    } finally {
        $client.Dispose()
    }
}

function Quote-ProcessArgument([string]$Value) {
    $escaped = $Value -replace '(\\*)"', '${1}${1}\"'
    $escaped = $escaped -replace '(\\+)$', '${1}${1}'
    '"' + $escaped + '"'
}

function Start-ModelIfNeeded([uri]$Endpoint, [string]$Tier, [int]$DefaultPort,
    [string]$Weights, [int]$Slots, [bool]$Registered, [string]$Runtime,
    [string[]]$ExtraOptions = @(), [string]$SetupScript = 'scripts/Setup-Phase2.ps1') {
    $state = @{ Endpoint = $Endpoint; Tier = $Tier; Process = $null; Log = $null }
    if (Test-ModelReady $Endpoint) {
        Write-Host "Using the running $Tier model at $Endpoint"
        return $state
    }
    if (Test-ModelPort $Endpoint) {
        Write-Host "Waiting for the $Tier model already listening at $Endpoint"
        return $state
    }
    if ($Registered) {
        throw "Start the registered $Tier deployment at $Endpoint with crates/llm/scripts/Start-Cuda.ps1 and -RegistryPath."
    }
    if ($Endpoint.Host -ne '127.0.0.1' -or $Endpoint.Port -ne $DefaultPort) {
        throw "Start your configured $Tier model at $Endpoint before launching the assistant."
    }
    if (![IO.Path]::IsPathRooted($Runtime)) { $Runtime = Join-Path $root $Runtime }
    if (![IO.Path]::IsPathRooted($Weights)) { $Weights = Join-Path $root $Weights }
    if (!(Test-Path -LiteralPath $Runtime -PathType Leaf) -or !(Test-Path -LiteralPath $Weights -PathType Leaf)) {
        throw "The $Tier CUDA runtime or weights are missing. Run $SetupScript first."
    }
    New-Item -ItemType Directory -Path $logDir -Force | Out-Null
    $stdout = Join-Path $logDir "$Tier.out.log"
    $stderr = Join-Path $logDir "$Tier.err.log"
    # Match the CUDA and sampling options of crates/llm/scripts/Start-Cuda.ps1.
    $arguments = @('--offline', '--host', '127.0.0.1', '--port', "$DefaultPort", '--no-ui',
        '--model', $Weights, '--cors-origins', $Endpoint.GetLeftPart([UriPartial]::Authority), '--no-cors-credentials',
        '--gpu-layers', 'all', '--parallel', "$Slots", '--ctx-size', ($Slots * 4096).ToString(),
        '--flash-attn', 'on', '--temp', '0', '--cache-ram', '0', '--no-cache-idle-slots', '--log-verbosity', '4') + $ExtraOptions
    $commandLine = ($arguments | ForEach-Object { Quote-ProcessArgument $_ }) -join ' '
    Write-Host "Starting the $Tier model at $Endpoint"
    $process = Start-Process -FilePath $Runtime -ArgumentList $commandLine -WorkingDirectory $root `
        -WindowStyle Hidden -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru
    $owned.Add($process)
    $state.Process = $process
    $state.Log = $stderr
    $state
}

function Wait-Model($State) {
    $deadline = [DateTime]::UtcNow.AddSeconds($StartupTimeoutSeconds)
    do {
        if ($State.Process -and $State.Process.HasExited) {
            throw "The $($State.Tier) model exited with code $($State.Process.ExitCode). See $($State.Log)."
        }
        if (Test-ModelReady $State.Endpoint) { return }
        Start-Sleep -Milliseconds 250
    } while ([DateTime]::UtcNow -lt $deadline)
    $detail = if ($State.Log) { "See $($State.Log)." } else { 'Check the process already using that address.' }
    throw "The $($State.Tier) model at $($State.Endpoint) did not become ready within $StartupTimeoutSeconds seconds. $detail"
}

if (!(Test-Path -LiteralPath $app -PathType Leaf)) {
    throw 'Build the release assistant first with scripts/Setup-Phase2.ps1.'
}
if ($StockVoice -and $VoiceReference) { throw 'Choose either -StockVoice or -VoiceReference.' }
$configPath = Resolve-AssistantFile $Config 'Assistant configuration'
$settings = Get-Content -Raw -LiteralPath $configPath | ConvertFrom-Json
if (!$settings.voice) { throw 'The selected configuration needs voice settings.' }
$fastEndpoint = Get-LoopbackEndpoint $settings.llm.endpoint 'fast'
Get-Command curl.exe -CommandType Application | Out-Null

$configArgs = @('--config', $configPath)
if ($Profile) { $configArgs += '--profile', $Profile }
if ($Model) { $configArgs += '--model', $Model }
$voiceArgs = $configArgs.Clone()
if ($VoiceReference) {
    $voiceArgs += '--voice-reference', (Resolve-AssistantFile $VoiceReference 'Voice reference recording')
}
if ($StockVoice) { $voiceArgs += '--stock-voice' }
$voiceArgs += 'voice', '--manage-deep-model', "$StartupTimeoutSeconds"
if ($InputId) { $voiceArgs += '--input-id', $InputId }
if ($OutputId) { $voiceArgs += '--output-id', $OutputId }
if ($Preset) { $voiceArgs += '--preset', $Preset }
if ($Seconds) { $voiceArgs += '--seconds', "$Seconds" }
if ($Headless) { $voiceArgs += '--headless' }
if ($AlwaysListen) { $voiceArgs += '--always-listen' }

Push-Location $root
try {
    $fastModel = Join-Path $root '.local/models/Qwen3-1.7B-Q8_0.gguf'
    $fast = Start-ModelIfNeeded $fastEndpoint 'fast' 8080 $fastModel 4 ([bool]$settings.llm.deployment_registry) $server
    Wait-Model $fast
    & $app @voiceArgs
    $voiceExit = $LASTEXITCODE
} finally {
    foreach ($process in $owned) {
        try {
            if (!$process.HasExited) {
                $process.Kill()
                if (!$process.WaitForExit(5000)) { Write-Warning "Temporary model process $($process.Id) is still stopping." }
            }
        } catch {
            if (!$process.HasExited) { Write-Warning "Could not stop temporary model process $($process.Id). $_" }
        } finally {
            $process.Dispose()
        }
    }
    Pop-Location
}
exit $voiceExit
