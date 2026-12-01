param(
    [string]$Directory = '.local/training-fixtures',
    [string]$Config = 'config/default.json'
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    $directoryPath = [IO.Path]::GetFullPath($Directory)
    if (Test-Path -LiteralPath $directoryPath) { throw 'Choose a new fixture directory to preserve earlier logs.' }
    $null = New-Item -ItemType Directory -Path $directoryPath
    $profile = Get-Content -Raw -LiteralPath $Config | ConvertFrom-Json
    $profile.interaction_log = Join-Path $directoryPath 'turns.jsonl'
    $profilePath = Join-Path $directoryPath 'config.json'
    [IO.File]::WriteAllText($profilePath, ($profile | ConvertTo-Json -Depth 20))
    $prompts = @(
        'Give one practical way to pack a work bag the night before. Use two short spoken sentences.',
        'How can I stop desk charging cables from tangling? Use two short spoken sentences.',
        'Give one simple way to remember to water a houseplant. Use two short spoken sentences.',
        'How should I organize a small box of spare screws? Use two short spoken sentences.',
        'Give one way to keep a reusable bottle clean between uses. Use two short spoken sentences.',
        'How can I make a freezer inventory easy to update? Use two short spoken sentences.',
        'Give a brief reminder to check a smoke alarm battery. Use two short spoken sentences.',
        'How can I prepare shoes and coats for a rainy morning? Use two short spoken sentences.',
        'Give one practical habit for keeping a home office desk usable. Use two short spoken sentences.',
        'How can I store small hand tools where they are easy to find? Use two short spoken sentences.',
        'Give one way to avoid buying duplicate pantry ingredients. Use two short spoken sentences.',
        'How can I keep a pet water bowl fresh? Use two short spoken sentences.',
        'Give one practical way to label moving boxes. Use two short spoken sentences.',
        'How can I remember a recurring household maintenance task? Use two short spoken sentences.',
        'Give one way to keep spare phone chargers organized. Use two short spoken sentences.',
        'How can I make a shared grocery list easier to use? Use two short spoken sentences.',
        'Give one simple method to plan a week of lunches. Use two short spoken sentences.',
        'How can I avoid losing small parts while repairing furniture? Use two short spoken sentences.',
        'Explain why a guest wireless network can protect home devices. Use two short spoken sentences.',
        'Explain why a password manager helps with unique passwords. Use two short spoken sentences.',
        'Give one way to check that a backup can be restored. Use two short spoken sentences.',
        'How can I organize a drawer of reusable shopping bags? Use two short spoken sentences.',
        'Give a short spoken suggestion for preparing an emergency contact list.',
        'How can I reduce clutter around a bedside table? Use two short spoken sentences.'
    )
    [IO.File]::WriteAllText((Join-Path $directoryPath 'prompts.json'), ($prompts | ConvertTo-Json))
    foreach ($prompt in $prompts) {
        & './target/release/home-ai.exe' --config $profilePath text $prompt --max-tokens 128
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    [IO.File]::WriteAllText((Join-Path $directoryPath 'provenance.json'), (@{
        source = 'Synthetic local calibration prompts answered by the configured local model.'
        purpose = 'Exercise dataset and training infrastructure alongside independently held-out quality checks.'
        prompt_count = $prompts.Count
        model = $profile.llm.model_label
        interaction_log = $profile.interaction_log
    } | ConvertTo-Json))
    Write-Host "Saved synthetic local model interactions under $directoryPath."
} finally {
    Pop-Location
}
