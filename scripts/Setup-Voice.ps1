$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    & ./crates/stt/scripts/Setup-Stt.ps1

    $vadUrl = 'https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx'
    $vadHash = '9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6'
    $vadPath = Join-Path $root '.local/models/silero-vad.onnx'
    if (!(Test-Path -LiteralPath $vadPath -PathType Leaf) -or
        (Get-FileHash -LiteralPath $vadPath -Algorithm SHA256).Hash -ne $vadHash) {
        $partial = "$vadPath.part"
        curl.exe --fail --location --retry 2 --show-error --progress-bar --output $partial $vadUrl
        if ($LASTEXITCODE -ne 0) { throw "Silero VAD download failed ($LASTEXITCODE)" }
        if ((Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash -ne $vadHash) {
            throw 'SHA-256 mismatch for Silero VAD'
        }
        Move-Item -LiteralPath $partial -Destination $vadPath -Force
    }

    & ./crates/tts/scripts/Setup-Tts.ps1
    $env:SHERPA_ONNX_LIB_DIR = (Resolve-Path '.local/sherpa-onnx-v2.0.1-win-x64-static-MD-Release-lib/lib').Path
    cargo build --locked --release --workspace --jobs 1
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
