param(
    [ValidateRange(1, 20)][int]$Runs = 3,
    [ValidateRange(16, 1024)][int]$MaxTokens = 128,
    [ValidateRange(1024, 65535)][int]$Port = 8092,
    [string]$ModelPath = '.local/models/Qwen3-1.7B-Q8_0.gguf',
    [string]$AdapterPath,
    [string]$UntrainedDraftPath = '.local/models/Qwen3-0.6B-Q8_0.gguf',
    [string]$TrainedDraftPath = '.local/phase5/draft/model.gguf',
    [ValidateSet(2, 4, 8)][int[]]$DraftTokens = @(2, 4, 8),
    [ValidateSet('draft-simple', 'draft-simple,ngram-simple')][string]$Speculation = 'draft-simple,ngram-simple',
    [string]$Report = '.local/phase5/speculation.json'
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$culture = [Globalization.CultureInfo]::InvariantCulture

function Get-Stats([double[]]$Values) {
    if (!$Values.Count) { return $null }
    [double[]]$ordered = @($Values | Sort-Object)
    [ordered]@{
        samples = $ordered.Count
        p50 = $ordered[[int][Math]::Ceiling($ordered.Count * 0.5) - 1]
        p95 = $ordered[[int][Math]::Ceiling($ordered.Count * 0.95) - 1]
        max = $ordered[-1]
    }
}

function Quote-NativeArgument([string]$Value) {
    $quoted = $Value -replace '(\\*)"', '${1}${1}\"'
    $quoted = $quoted -replace '(\\+)$', '${1}${1}'
    '"' + $quoted + '"'
}

function Get-Counters([Net.Http.HttpClient]$Client, [string]$Endpoint) {
    $response = $Client.GetAsync("$Endpoint/metrics").GetAwaiter().GetResult()
    try {
        $null = $response.EnsureSuccessStatusCode()
        $body = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        $values = @{}
        foreach ($line in ($body -split "`n")) {
            if ($line -match '^(llamacpp:spec_decode_num_(?:draft_tokens|accepted_tokens|drafts)_total)\s+([\d.eE+-]+)\s*$') {
                $values[$Matches[1]] = [double]::Parse($Matches[2], $culture)
            }
        }
        $values
    } finally { $response.Dispose() }
}

function Invoke-Sample([Net.Http.HttpClient]$Client, [string]$Endpoint, [string]$Prompt) {
    $payload = @{
        prompt = $Prompt; n_predict = $MaxTokens; cache_prompt = $false; stream = $true
        temperature = 0; seed = 4242; id_slot = 0; stop = @('<|im_end|>')
    } | ConvertTo-Json -Depth 5 -Compress
    $body = [Net.Http.StringContent]::new($payload, [Text.Encoding]::UTF8, 'application/json')
    $request = [Net.Http.HttpRequestMessage]::new([Net.Http.HttpMethod]::Post, "$Endpoint/completion")
    $request.Content = $body
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $response = $null
    $reader = $null
    try {
        $response = $Client.SendAsync($request, [Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
        $null = $response.EnsureSuccessStatusCode()
        $stream = $response.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
        $reader = [IO.StreamReader]::new($stream, [Text.Encoding]::UTF8)
        $text = [Text.StringBuilder]::new()
        $first = $null
        $final = $null
        while ($null -ne ($line = $reader.ReadLineAsync().GetAwaiter().GetResult())) {
            if (!$line.StartsWith('data: ')) { continue }
            $raw = $line.Substring(6)
            if ($raw -eq '[DONE]') { break }
            $event = $raw | ConvertFrom-Json
            if ($event.error) { throw "Local completion failed: $($event.error | ConvertTo-Json -Compress)" }
            if ($event.content) {
                if ($null -eq $first) { $first = $watch.Elapsed.TotalMilliseconds }
                $null = $text.Append([string]$event.content)
            }
            if ($event.stop) { $final = $event; break }
        }
        $watch.Stop()
        if ($null -eq $first -or !$final -or !$final.timings -or $final.timings.predicted_n -lt 1) {
            throw 'The model stream did not contain text and final generation timings.'
        }
        $content = $text.ToString()
        $sha = [Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($content))
        [ordered]@{
            ttft_ms = $first; elapsed_ms = $watch.Elapsed.TotalMilliseconds
            tokens_per_second = [double]$final.timings.predicted_per_second
            generated_tokens = [int]$final.timings.predicted_n
            output_sha256 = [Convert]::ToHexString($sha).ToLowerInvariant()
            output = $content; timings = $final.timings
        }
    } finally {
        if ($reader) { $reader.Dispose() }
        if ($response) { $response.Dispose() }
        $request.Dispose()
    }
}

Push-Location $root
try {
    $server = (Resolve-Path '.local/llama-b12308-cuda-13.5/llama-server.exe').Path
    $model = (Resolve-Path -LiteralPath $ModelPath).Path
    $untrained = (Resolve-Path -LiteralPath $UntrainedDraftPath).Path
    $trained = (Resolve-Path -LiteralPath $TrainedDraftPath).Path
    $adapter = if ($AdapterPath) { (Resolve-Path -LiteralPath $AdapterPath).Path } else { $null }
    if (Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue) {
        throw "Port $Port is already in use. Choose an unused -Port."
    }
    $reportPath = [IO.Path]::GetFullPath($Report, $root)
    $directory = [IO.Path]::GetDirectoryName($reportPath)
    $null = New-Item -ItemType Directory -Force -Path $directory
    $runDirectory = Join-Path $directory ('speculation-' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    $null = New-Item -ItemType Directory -Path $runDirectory
    $configurations = @(
        @{ name = 'target'; type = 'none'; draft = $null; width = 0 },
        @{ name = 'prompt_lookup'; type = 'ngram-simple'; draft = $null; width = 8 }
    )
    foreach ($width in $DraftTokens) {
        $configurations += @{ name = "untrained_$width"; type = $Speculation; draft = $untrained; width = $width }
        $configurations += @{ name = "trained_$width"; type = $Speculation; draft = $trained; width = $width }
    }
    $fixtures = @(
        @{ id = 'voice'; text = 'Give three practical ways to save water at home in short spoken sentences.' },
        @{ id = 'reasoning'; text = 'If a tap leaks two liters each hour, how many liters does it waste in three days? Explain the calculation.' },
        @{ id = 'code'; text = 'Write a short Python function that returns the first duplicate integer in a list, or None if none repeat.' },
        @{ id = 'copy'; text = 'Repeat this exactly once without commentary: Amber terminal ready. Kitchen timer running. Study speaker connected. Household memory synchronized. Amber terminal ready. Kitchen timer running. Study speaker connected. Household memory synchronized.' }
    )
    $prefix = '<|im_start|>system' + "`n" + 'You are a helpful local assistant. Answer accurately and concisely.' + '<|im_end|>' + "`n" + '<|im_start|>user' + "`n"
    $suffix = '<|im_end|>' + "`n" + '<|im_start|>assistant' + "`n<think>`n`n</think>`n`n"
    $baseline = @{}
    $results = [Collections.Generic.List[object]]::new()
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.UseProxy = $false
    $client = [Net.Http.HttpClient]::new($handler)
    $client.Timeout = [TimeSpan]::FromSeconds(60)
    try {
        foreach ($configuration in $configurations) {
            $log = Join-Path $runDirectory $configuration.name
            $arguments = @('--offline', '--host', '127.0.0.1', '--port', "$Port", '--no-ui', '--model', $model,
                '--gpu-layers', 'all', '--parallel', '1', '--ctx-size', '4096', '--flash-attn', 'on', '--temp', '0',
                '--cache-ram', '0', '--no-cache-idle-slots', '--log-verbosity', '3', '--metrics')
            if ($adapter) { $arguments += '--lora', $adapter }
            if ($configuration.draft) { $arguments += '--model-draft', $configuration.draft, '--gpu-layers-draft', 'all' }
            if ($configuration.type -ne 'none') { $arguments += '--spec-type', $configuration.type, '--spec-draft-n-max', "$($configuration.width)" }
            if ($configuration.type -match 'ngram-simple') { $arguments += '--spec-ngram-simple-size-m', "$($configuration.width)" }
            $commandLine = ($arguments | ForEach-Object { Quote-NativeArgument $_ }) -join ' '
            $process = Start-Process -FilePath $server -ArgumentList $commandLine -WorkingDirectory $root -WindowStyle Hidden `
                -RedirectStandardOutput "$log.out" -RedirectStandardError "$log.err" -PassThru
            try {
                $deadline = [DateTime]::UtcNow.AddSeconds(90)
                $ready = $false
                while (!$ready) {
                    if ($process.HasExited) { throw "Model process exited. See $log.err." }
                    if ([DateTime]::UtcNow -ge $deadline) { throw "Model startup timed out. See $log.err." }
                    try {
                        $health = $client.GetStringAsync("http://127.0.0.1:$Port/health").GetAwaiter().GetResult() | ConvertFrom-Json
                        $ready = $health.status -eq 'ok'
                    } catch { Start-Sleep -Milliseconds 100 }
                }
                $endpoint = "http://127.0.0.1:$Port"
                $null = Invoke-Sample $client $endpoint ($prefix + 'Say ready.' + $suffix)
                $before = Get-Counters $client $endpoint
                $gpu = @(& nvidia-smi --query-gpu=name,driver_version,pstate,memory.used,memory.total --format=csv,noheader)
                $samples = @(foreach ($fixture in $fixtures) {
                    for ($repeat = 0; $repeat -lt $Runs; $repeat++) {
                        $sample = Invoke-Sample $client $endpoint ($prefix + $fixture.text + $suffix)
                        $sample.fixture = $fixture.id
                        $sample.repeat = $repeat
                        $key = "$($fixture.id)-$repeat"
                        if ($configuration.name -eq 'target') { $baseline[$key] = $sample.output_sha256 }
                        $sample.matches_target = $baseline[$key] -eq $sample.output_sha256
                        $sample
                    }
                })
                $after = Get-Counters $client $endpoint
                foreach ($counter in @('llamacpp:spec_decode_num_draft_tokens_total', 'llamacpp:spec_decode_num_accepted_tokens_total')) {
                    if (!$before.ContainsKey($counter) -or !$after.ContainsKey($counter)) { throw "The runtime did not expose speculative counter $counter." }
                }
                $drafted = $after['llamacpp:spec_decode_num_draft_tokens_total'] - $before['llamacpp:spec_decode_num_draft_tokens_total']
                $accepted = $after['llamacpp:spec_decode_num_accepted_tokens_total'] - $before['llamacpp:spec_decode_num_accepted_tokens_total']
                $acceptance = if ($drafted -gt 0) { $accepted / $drafted } else { $null }
                $result = [ordered]@{
                    configuration = $configuration.name; speculation = $configuration.type; draft_tokens = $configuration.width
                    draft_model = $configuration.draft; gpu = $gpu; samples = $samples
                    ttft_ms = Get-Stats @($samples | ForEach-Object ttft_ms)
                    tokens_per_second = Get-Stats @($samples | ForEach-Object tokens_per_second)
                    matches_target = @($samples | Where-Object matches_target).Count
                    total = $samples.Count; drafted_tokens = $drafted; accepted_tokens = $accepted; acceptance = $acceptance
                }
                $targetRate = if ($results.Count) { $results[0].tokens_per_second.p50 } else { $result.tokens_per_second.p50 }
                $result.speedup = $result.tokens_per_second.p50 / $targetRate
                $result.exact_output_parity = $result.matches_target -eq $result.total
                $result.by_fixture = [ordered]@{}
                foreach ($fixture in $fixtures) {
                    $subset = @($samples | Where-Object fixture -eq $fixture.id)
                    $result.by_fixture[$fixture.id] = [ordered]@{
                        ttft_ms = Get-Stats @($subset | ForEach-Object ttft_ms)
                        tokens_per_second = Get-Stats @($subset | ForEach-Object tokens_per_second)
                        matches_target = @($subset | Where-Object matches_target).Count
                        samples = $subset.Count
                    }
                }
                $results.Add($result)
                [IO.File]::WriteAllText("$log.json", ($result | ConvertTo-Json -Depth 25))
                Write-Host ('{0}: {1:F2} ms TTFT p95, {2:F1} tok/s p50, exact output {3}/{4}, accepted {5}/{6}' -f $configuration.name, $result.ttft_ms.p95, $result.tokens_per_second.p50, $result.matches_target, $result.total, $accepted, $drafted)
            } finally {
                if (!$process.HasExited) { Stop-Process -InputObject $process; $null = $process.WaitForExit(5000) }
            }
        }
    } finally { $client.Dispose() }
    $summary = [ordered]@{
        schema_version = 1; runtime = 'llama.cpp b12308 / CUDA'; hardware = 'RTX 5090 Windows'
        measurement = 'Sequential isolated model processes. Exact greedy output parity and server draft acceptance metrics. CPU TTFT to first nonempty SSE content.'
        main_model = $model; main_model_sha256 = (Get-FileHash -LiteralPath $model -Algorithm SHA256).Hash.ToLowerInvariant()
        untrained_draft_sha256 = (Get-FileHash -LiteralPath $untrained -Algorithm SHA256).Hash.ToLowerInvariant()
        trained_draft_sha256 = (Get-FileHash -LiteralPath $trained -Algorithm SHA256).Hash.ToLowerInvariant()
        adapter = $adapter; seed = 4242; max_tokens = $MaxTokens; runs = $Runs; fixtures = $fixtures
        configurations = $results.ToArray(); logs = $runDirectory
    }
    [IO.File]::WriteAllText($reportPath, ($summary | ConvertTo-Json -Depth 30))
    Write-Output $reportPath
} finally { Pop-Location }
