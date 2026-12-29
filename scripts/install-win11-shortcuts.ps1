param(
    [string]$DesktopExe = "C:\Users\xiaodan\localdesk-win64\localdesk-desktop.exe",
    [bool]$StartMenu = $true,
    [bool]$Desktop = $true,
    [switch]$StartMinimized,
    [string]$StartMenuDir = [Environment]::GetFolderPath('Programs'),
    [string]$DesktopDir = [Environment]::GetFolderPath('DesktopDirectory'),
    [switch]$DryRun,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
if (-not $Uninstall -and -not $DryRun -and -not (Test-Path -LiteralPath $DesktopExe -PathType Leaf)) {
    throw "LocalDesk desktop executable missing"
}
$arguments = if ($StartMinimized) { '--start-minimized' } else { '' }
$folders = @()
if ($StartMenu) { $folders += $StartMenuDir }
if ($Desktop) { $folders += $DesktopDir }
foreach ($folder in $folders) {
    if ([string]::IsNullOrWhiteSpace($folder)) { throw 'Shortcut directory missing' }
    $link = Join-Path $folder 'LocalDesk.lnk'
    if ($DryRun) {
        if ($Uninstall) { Write-Output "[DryRun] Remove $link" }
        else { Write-Output "[DryRun] $link -> $DesktopExe $arguments (icon $DesktopExe,0)" }
        continue
    }
    if ($Uninstall) {
        if (Test-Path -LiteralPath $link -PathType Leaf) { Remove-Item -LiteralPath $link }
        continue
    }
    [void][IO.Directory]::CreateDirectory($folder)
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($link)
    $shortcut.TargetPath = $DesktopExe
    $shortcut.WorkingDirectory = Split-Path -LiteralPath $DesktopExe
    $shortcut.Arguments = $arguments
    $shortcut.IconLocation = "$DesktopExe,0"
    $shortcut.Description = "LocalDesk LAN Remote Desktop"
    $shortcut.Save()
}
