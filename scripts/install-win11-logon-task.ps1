param(
    [string]$BinaryPath = "C:\Users\xiaodan\localdesk-win64\localdesk.exe",
    [string]$HostArgs = "host",
    [string]$TaskName = "LocalDeskHost",
    [ValidateSet("Highest", "Limited")]
    [string]$RunLevel = "Highest",
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"

$UserId = "$env:USERDOMAIN\$env:USERNAME"
if ([string]::IsNullOrWhiteSpace($env:USERDOMAIN)) {
    $UserId = $env:USERNAME
}

$WorkDir = Split-Path -Parent $BinaryPath

if ($DryRun) {
    Write-Output "[DryRun] Scheduled Task specification (no changes applied):"
    Write-Output "  TaskName         : $TaskName"
    Write-Output "  UserId           : $UserId"
    Write-Output "  LogonType        : Interactive (Session 1 GUI/DXGI required)"
    Write-Output "  RunLevel         : $RunLevel (Highest = High IL, avoids UIPI blocking elevated apps like v2rayN)"
    Write-Output "  Execute          : $BinaryPath"
    Write-Output "  Arguments        : $HostArgs"
    Write-Output "  WorkingDirectory : $WorkDir"
    Write-Output "  Trigger          : AtLogOn (current user)"
    Write-Output "  RestartOnFailure : 3 retries, 1 minute interval"
    Write-Output "  Priority         : 3 (AboveNormal)"
    Write-Output ""
    if ($RunLevel -eq "Highest") {
        Write-Output "Note: Registering with -RunLevel Highest requires running this script once from an Administrator PowerShell."
    }
    Write-Output "Run without -DryRun when ready to register (does not start immediately unless triggered)."
    exit 0
}

if ($RunLevel -eq "Highest") {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "Registering '$TaskName' with -RunLevel Highest requires an Administrator PowerShell. Re-run this script as Administrator (or pass -RunLevel Limited if non-elevated mode is explicitly desired)."
    }
}

if (-not (Test-Path -LiteralPath $BinaryPath)) {
    throw "LocalDesk binary not found: $BinaryPath"
}

$Action = New-ScheduledTaskAction -Execute $BinaryPath -Argument $HostArgs -WorkingDirectory $WorkDir
$Trigger = New-ScheduledTaskTrigger -AtLogOn -User $UserId
$Principal = New-ScheduledTaskPrincipal -UserId $UserId -LogonType Interactive -RunLevel $RunLevel
$Settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit (New-TimeSpan -Days 0) `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 1)
$Settings.Priority = 3

Register-ScheduledTask `
    -TaskName $TaskName `
    -Action $Action `
    -Trigger $Trigger `
    -Principal $Principal `
    -Settings $Settings `
    -Description "LocalDesk Unattended Desktop Host (Session 1 interactive logon, RunLevel=$RunLevel)" `
    -Force | Out-Null

Write-Output "Registered Scheduled Task '$TaskName' for $UserId (Interactive logon, RunLevel=$RunLevel)."
Write-Output "To start immediately without logging out: Start-ScheduledTask -TaskName '$TaskName'"
