[CmdletBinding()]
param(
    [switch]$Setup,
    [switch]$NoShortcut
)

$ErrorActionPreference = 'Stop'
$root = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
$release = Join-Path $root 'target/release'
$launcher = Join-Path $release 'Home AI.exe'
$source = Join-Path $PSScriptRoot 'windows/launcher.rs'
$rustc = Get-Command rustc.exe -CommandType Application -ErrorAction SilentlyContinue
if (!$rustc) { throw 'Install the stable x86_64-pc-windows-msvc Rust toolchain before building the launcher.' }
if ($Setup) {
    & (Join-Path $PSScriptRoot 'Setup-Phase2.ps1')
    if ($LASTEXITCODE -ne 0) { throw "Home AI setup exited with code $LASTEXITCODE." }
}
if (!(Test-Path -LiteralPath (Join-Path $release 'home-ai.exe') -PathType Leaf)) {
    throw 'Run this installer with -Setup to install the models and build Home AI.'
}

$staged = Join-Path $release ('.home-ai-launcher-' + [Guid]::NewGuid().ToString('N') + '.exe')
$checkLog = "$staged.check.log"
try {
    & $rustc.Source --edition 2021 --target x86_64-pc-windows-msvc -C opt-level=s -C strip=symbols -o $staged $source
    if ($LASTEXITCODE -ne 0) { throw 'The Windows launcher build failed.' }
    $check = Start-Process -FilePath $staged -ArgumentList '--check' -WorkingDirectory $root `
        -WindowStyle Hidden -RedirectStandardError $checkLog -PassThru -Wait
    try {
        if ($check.ExitCode -ne 0) {
            $detail = Get-Content -LiteralPath $checkLog -Raw
            throw "Home AI did not pass its launch check. $detail"
        }
    } finally {
        $check.Dispose()
    }
    Move-Item -LiteralPath $staged -Destination $launcher -Force
} finally {
    foreach ($artifact in $staged, $checkLog, ([IO.Path]::ChangeExtension($staged, '.pdb'))) {
        if (Test-Path -LiteralPath $artifact -PathType Leaf) { Remove-Item -LiteralPath $artifact -Force }
    }
}

if (!$NoShortcut) {
    $programs = [Environment]::GetFolderPath('Programs')
    if (!$programs) { throw "Windows could not find your Start menu. Open $launcher directly." }
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut((Join-Path $programs 'Home AI.lnk'))
    $shortcut.TargetPath = $launcher
    $shortcut.WorkingDirectory = $root
    $shortcut.Description = 'Start the local Home AI voice assistant'
    $shortcut.Save()
    Write-Host 'Open Home AI from the Windows Start menu.'
}
Write-Host "Launcher ready at $launcher"
