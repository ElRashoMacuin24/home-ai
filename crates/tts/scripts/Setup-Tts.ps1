param(
    [switch]$CompareKitten,
    [switch]$CompareKokoro,
    [switch]$ComparePiperInt8,
    [switch]$CompareSupertonic,
    [switch]$VoiceCloning
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$downloads = Join-Path $root '.local/downloads'
$models = Join-Path $root '.local/models'
New-Item -ItemType Directory -Path $downloads, $models -Force | Out-Null

function Get-VerifiedArchive([string]$Uri, [string]$ArchiveName, [string]$Sha256) {
    $archive = Join-Path $downloads $archiveName
    if (!(Test-Path -LiteralPath $archive) -or (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $Sha256) {
        curl.exe --fail --location --retry 2 --show-error --progress-bar --output "$archive.part" $Uri
        if ($LASTEXITCODE -ne 0) { throw "Download failed for $ArchiveName ($LASTEXITCODE)" }
        if ((Get-FileHash -LiteralPath "$archive.part" -Algorithm SHA256).Hash -ne $Sha256) {
            throw "SHA-256 mismatch for $ArchiveName"
        }
        Move-Item -LiteralPath "$archive.part" -Destination $archive -Force
    }
    return $archive
}

function Install-SpeechModel([string]$Name, [string]$Sha256) {
    $archiveName = "$Name.tar.bz2"
    $uri = "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/$archiveName"
    $archive = Get-VerifiedArchive $uri $archiveName $Sha256
    tar.exe -xf $archive -C $models
    if ($LASTEXITCODE -ne 0) { throw "Extraction failed for $Name ($LASTEXITCODE)" }
    Write-Host "Installed $Name under $models."
}

Install-SpeechModel 'vits-piper-en_US-ryan-low' '08d0522884652402b32d6995d9df776e85c7451a333fabe97e9e4635faf568ac'
$phonemizer = Get-VerifiedArchive `
    'https://github.com/rhasspy/piper-phonemize/releases/download/2023.11.14-4/piper-phonemize_windows_amd64.zip' `
    'piper-phonemize_windows_amd64.zip' 'a6f1a3f80eba222c1b8eb3904a9c18781f3c21827bd2dc36bd85b216a306d945'
tar.exe -xf $phonemizer -C (Join-Path $root '.local') `
    'piper-phonemize/bin/espeak-ng.dll' 'piper-phonemize/share/espeak-ng-data'
if ($LASTEXITCODE -ne 0) { throw "Extraction failed for the phonemizer ($LASTEXITCODE)" }
if ($CompareKitten) {
    Install-SpeechModel 'kitten-nano-en-v0_8-int8' '6fa5be852612ce761094ba74ee6123b4fc4acfefa79bf64dc63acae4a83af2fd'
}
if ($CompareKokoro) {
    Install-SpeechModel 'kokoro-int8-en-v0_19' 'c9f0dd393615805b0bab050c340834d5e684e732aec91c0e860cd30e982c08bd'
}
if ($ComparePiperInt8) {
    Install-SpeechModel 'vits-piper-en_US-ryan-low-int8' '659a39069edef4f0a64fa16119fa1e36c9b9644839a61aed73872f16c2e7ecb2'
}
if ($CompareSupertonic) {
    Install-SpeechModel 'sherpa-onnx-supertonic-3-tts-int8-2026-05-11' '82fa96f91c4ef8abaae3a14a3f4153facf88bed821d1f7331cec2700f432c427'
}
if ($VoiceCloning) {
    Install-SpeechModel 'sherpa-onnx-pocket-tts-int8-2026-01-26' 'f4da7c7bd465f7b91e89191487fe90504396a51d6f0bcf94d0787633e2657293'
}
