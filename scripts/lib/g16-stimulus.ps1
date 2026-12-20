# The calling shell supplies operation, taskName, folder and timeoutSecs.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$dir = Join-Path $env:TEMP $folder
$scriptPath = Join-Path $dir 'win-bench-stimulus.ps1'
$readyFile = Join-Path $dir 'ready.txt'

function Get-StimulusProcess {
    if (!(Test-Path -LiteralPath $readyFile)) { return }
    $line = [IO.File]::ReadAllText($readyFile)
    if ($line -cmatch '^READY ([1-9][0-9]*) ([1-9][0-9]*)$') {
        $process = Get-Process -Id ([int]$Matches[1]) -ErrorAction SilentlyContinue
        # A reused PID must never identify a different PowerShell process.
        if ($process -and !$process.HasExited -and $process.ProcessName -eq 'powershell' -and
            $process.StartTime.ToUniversalTime().Ticks -eq [long]$Matches[2]) {
            return $process
        }
    }
}

switch ($operation) {
    'start' {
        New-Item -ItemType Directory -Path $dir | Out-Null
        $source = [Convert]::FromBase64String([Console]::In.ReadToEnd())
        [IO.File]::WriteAllBytes($scriptPath, $source)
        $arguments = '-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "{0}" -TimeoutSecs {1} -ReadyFile "{2}"' -f $scriptPath, $timeoutSecs, $readyFile
        $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $arguments
        $principal = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType Interactive -RunLevel Limited
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
        Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings | Out-Null
        Start-ScheduledTask -TaskName $taskName
    }
    'status' {
        $owner = Get-StimulusProcess
        if ($owner) { "READY $($owner.Id)" }
    }
    'cleanup' {
        try {
            $task = Get-ScheduledTask -TaskPath '\' -TaskName $taskName -ErrorAction SilentlyContinue
            if ($task) {
                try {
                    Stop-ScheduledTask -InputObject $task
                } finally {
                    Unregister-ScheduledTask -InputObject $task -Confirm:$false
                }
            }
        } finally {
            try {
                $owner = Get-StimulusProcess
                if ($owner) { Stop-Process -InputObject $owner -Force }
            } finally {
                if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force }
            }
        }
    }
    default { throw 'Unknown stimulus operation' }
}
