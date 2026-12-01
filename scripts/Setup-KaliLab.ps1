param(
    [switch]$InstallWSL,
    [string]$Distribution = 'kali-linux'
)

$ErrorActionPreference = 'Stop'
$wsl = Get-Command wsl.exe -ErrorAction SilentlyContinue
if (!$wsl) { throw 'Windows Subsystem for Linux is unavailable on this Windows installation.' }
if ($InstallWSL) {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Open PowerShell as Administrator, then run this script with -InstallWSL to install Kali.'
    }
    & $wsl.Source --install --distribution $Distribution --no-launch
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Write-Host 'Complete any Windows restart requested by WSL, then launch kali-linux and create your Linux account.'
    Write-Host 'Use this optional Kali environment for machine inventory and operator-run diagnostics.'
    Write-Host 'After account setup, install your preferred Kali tools and select the distribution as a WSL machine target.'
} else {
    & $wsl.Source --status
    $available = $LASTEXITCODE -eq 0
    if ($available) {
        & $wsl.Source --list --verbose
    } else {
        Write-Host 'For an optional local Kali environment, run this command from the repository folder in an Administrator PowerShell:'
        Write-Host 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File ".\scripts\Setup-KaliLab.ps1" -InstallWSL'
    }
    Write-Host 'Kali is optional. The native agent also controls the current machine or an existing machine over SSH.'
}
