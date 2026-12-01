param(
    [switch]$SkipModels
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    $env:UV_PYTHON_INSTALL_DIR = Join-Path $root '.local/python'
    $env:UV_CACHE_DIR = Join-Path $root '.local/uv-cache'
    $python = Join-Path $root '.local/training-venv/Scripts/python.exe'
    if (!(Test-Path -LiteralPath $python -PathType Leaf)) {
        uv venv --python 3.12.14 .local/training-venv
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    uv pip install --python $python 'torch==2.7.1' --index-url https://download.pytorch.org/whl/cu128
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    uv pip install --python $python --requirements crates/trainer/runtime/requirements.txt --index-url https://pypi.org/simple
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $archive = Join-Path $root '.local/llama-converter-b12308.zip'
    $expected = 'B8F71EF2AE749011EB01BEEA3C7FE4A8804C3C60A9AF425B712A3D1879488FAD'
    if (!(Test-Path -LiteralPath $archive -PathType Leaf)) {
        Invoke-WebRequest -Uri 'https://github.com/ggml-org/llama.cpp/archive/refs/tags/b12308.zip' -OutFile $archive
    }
    if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $expected) {
        throw 'The pinned llama.cpp converter archive failed its SHA-256 check.'
    }
    $converter = Join-Path $root '.local/llama-converter/llama.cpp-b12308'
    if (!(Test-Path -LiteralPath (Join-Path $converter 'convert_lora_to_gguf.py') -PathType Leaf)) {
        Expand-Archive -LiteralPath $archive -DestinationPath '.local/llama-converter'
    }
    & $python -c "import torch; assert torch.cuda.is_available(); x=torch.ones(8,8,device='cuda'); print(torch.__version__, torch.cuda.get_device_name(), float((x@x).sum()))"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    if (!$SkipModels) {
        & $python crates/trainer/runtime/download_models.py --repo Qwen/Qwen3-1.7B --revision 70d244cc86ccca08cf5af4e1e306ecf908b1ad5e --output .local/models/training/Qwen3-1.7B
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        & $python crates/trainer/runtime/download_models.py --repo Qwen/Qwen3-0.6B --revision c1899de289a04d12100db370d81485cdf75e47ca --output .local/models/training/Qwen3-0.6B
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
} finally {
    Pop-Location
}
