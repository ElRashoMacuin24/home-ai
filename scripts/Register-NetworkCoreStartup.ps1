[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Manifest,
    [string]$UserName = [Security.Principal.WindowsIdentity]::GetCurrent().Name,
    [string]$TaskName = 'Home AI Network Core'
)

$ErrorActionPreference = 'Stop'
$manifestPath = (Resolve-Path -LiteralPath $Manifest).Path
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$runner = Join-Path $PSScriptRoot 'Start-NetworkCore.ps1'
$settings = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
if (!$settings.config -or !$settings.credentials -or !$settings.speaker_profiles) {
    throw 'Supply the network core startup manifest.'
}

# The boot task needs one administrator registration. Its action runs as the
# chosen local user without elevating that user or requiring a stored password.
$powershell = Join-Path $env:SystemRoot 'System32/WindowsPowerShell/v1.0/powershell.exe'
$arguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "{0}" -Manifest "{1}"' -f $runner, $manifestPath
$action = New-ScheduledTaskAction -Execute $powershell -Argument $arguments -WorkingDirectory $root
$trigger = New-ScheduledTaskTrigger -AtStartup
$principal = New-ScheduledTaskPrincipal -UserId $UserName -LogonType S4U -RunLevel Limited
$taskSettings = New-ScheduledTaskSettingsSet -StartWhenAvailable -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew `
    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries

function Get-AccountSid([string]$Account) {
    if ($Account -match '^S-1-') { return $Account }
    [Security.Principal.NTAccount]::new($Account).Translate([Security.Principal.SecurityIdentifier]).Value
}

$task = Get-ScheduledTask -TaskName $TaskName -TaskPath '\' -ErrorAction SilentlyContinue
if ($task) {
    if (@($task.Actions).Count -ne 1 -or $task.Actions[0].Execute -ne $action.Execute -or
        $task.Actions[0].Arguments -ne $action.Arguments -or
        (Get-AccountSid $task.Principal.UserId) -ne (Get-AccountSid $principal.UserId) -or
        $task.Principal.LogonType -ne $principal.LogonType -or $task.Principal.RunLevel -ne $principal.RunLevel -or
        @($task.Triggers).Count -ne 1 -or $task.Triggers[0].CimClass.CimClassName -ne $trigger.CimClass.CimClassName) {
        throw "An existing task named '$TaskName' has another action or security context."
    }
} else {
    $task = Register-ScheduledTask -TaskName $TaskName -TaskPath '\' -Action $action -Trigger $trigger `
        -Principal $principal -Settings $taskSettings -Description 'Starts the local Home AI models and authenticated room core.'
}
if ($task.State -ne 'Running') {
    Start-ScheduledTask -TaskName $TaskName -TaskPath '\'
}
Get-ScheduledTask -TaskName $TaskName -TaskPath '\' | Select-Object TaskName, State
