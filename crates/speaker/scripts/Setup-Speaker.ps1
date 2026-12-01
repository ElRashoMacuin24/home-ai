$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$models = Join-Path $root '.local/models/speaker'
New-Item -ItemType Directory -Force -Path $models | Out-Null

$name = '3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx'
$source = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/$name"
$hash = 'c59158379255ad66e161679cca6af8d52d51e389e3224ab7d7a7baae295c2db5'
$destination = Join-Path $models $name
if (!(Test-Path -LiteralPath $destination -PathType Leaf) -or
    (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash -ne $hash) {
    $partial = "$destination.part"
    curl.exe --fail --location --retry 2 --show-error --progress-bar --output $partial $source
    if ($LASTEXITCODE -ne 0) { throw "Download failed for $name ($LASTEXITCODE)." }
    if ((Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash -ne $hash) { throw "SHA-256 mismatch for $name." }
    Move-Item -LiteralPath $partial -Destination $destination -Force
}
Write-Host "Verified the local speaker model at $destination."
