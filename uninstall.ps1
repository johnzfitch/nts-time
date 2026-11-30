#Requires -RunAsAdministrator
# Removes the nts-time task and binary and restores Windows' own time sync from the saved backup.
# Run logs in %ProgramData%\nts-time are kept.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'install-security.ps1')

$binDir   = Join-Path $env:ProgramFiles 'nts-time'
$dataDir  = Join-Path $env:ProgramData 'nts-time'
$exe      = Join-Path $binDir 'nts-time.exe'
$backup   = Join-Path $dataDir 'w32time-backup.json'
$w32Param = 'HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Parameters'
$w32Config = 'HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Config'
$w32Tasks = '\Microsoft\Windows\Time Synchronization\'
$taskPath = '\nts-time\'
$taskName = 'Sync'

# Check everything this script reads or deletes before it changes anything. Any user can
# create %ProgramData%\nts-time on a machine where nts-time was never installed, and the
# backup in it decides which time server and service settings are written back below.
Assert-TrustedInstallItem -Path $binDir -Directory
Assert-TrustedInstallItem -Path $exe
Assert-TrustedInstallItem -Path $dataDir -Directory
Assert-TrustedInstallItem -Path $backup
$restore = $null
if (Test-Path -LiteralPath $backup) {
    if ((Get-Item -LiteralPath $backup -Force).Length -gt 65536) { throw "Refusing oversized backup: $backup" }
    $restore = ConvertTo-ValidatedW32TimeBackup -Backup (Get-Content -LiteralPath $backup -Raw | ConvertFrom-Json)
}

$task = Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName -ErrorAction SilentlyContinue
if ($task) {
    # A run that is slewing holds the clock rate off nominal until it finishes (at most five
    # minutes), so let it finish instead of killing it; stop it only as a last resort.
    $deadline = (Get-Date).AddMinutes(6)
    while ((Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName).State -eq 'Running' -and (Get-Date) -lt $deadline) {
        Write-Host 'waiting for the running sync to finish...'
        Start-Sleep 5
    }
    if ((Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName).State -eq 'Running') {
        Stop-ScheduledTask -TaskPath $taskPath -TaskName $taskName
    }
    Unregister-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Confirm:$false
}

# Remove the program only, never the directory tree: anything else in there (such as
# --slew-test results) is not ours to delete.
# A file that cannot be removed must not stop W32Time from being restored below, or the
# machine would be left with no time sync at all.
try {
    if (Test-Path -LiteralPath $exe) { Remove-Item -LiteralPath $exe -Force }
    if (Test-Path -LiteralPath $binDir) {
        if (@(Get-ChildItem -LiteralPath $binDir -Force).Count -eq 0) {
            Remove-Item -LiteralPath $binDir -Force
        } else {
            Write-Host "kept $binDir because it still holds other files"
        }
    }
} catch {
    Write-Warning "could not remove the program from $binDir ($_); delete it by hand"
}

if ($restore) {
    Set-ItemProperty $w32Param -Name Type -Value $restore.Type
    if ($null -ne $restore.NtpServer) { Set-ItemProperty $w32Param -Name NtpServer -Value $restore.NtpServer }
    Set-Service W32Time -StartupType $restore.StartType
    if ($null -ne $restore.UtilizeSslTimeData) {
        Set-ItemProperty $w32Config -Name UtilizeSslTimeData -Type DWord -Value $restore.UtilizeSslTimeData
    } else {
        # Install always writes 0; a value that was not there before goes again.
        Remove-ItemProperty $w32Config -Name UtilizeSslTimeData -ErrorAction SilentlyContinue
    }
    # Names from the backup only select among the tasks Windows has in this folder.
    Get-ScheduledTask -TaskPath $w32Tasks | Where-Object { $_.TaskName -in $restore.EnableTasks } |
        Enable-ScheduledTask | Out-Null
    Rename-Item -LiteralPath $backup "w32time-backup.restored-$(Get-Date -Format yyyyMMdd-HHmmss).json"
    Write-Host "restored W32Time: Type=$($restore.Type) NtpServer=$($restore.NtpServer)"
} else {
    # Windows 11 defaults
    Set-ItemProperty $w32Param -Name Type -Value 'NTP'
    Set-ItemProperty $w32Param -Name NtpServer -Value 'time.windows.com,0x9'
    Set-ItemProperty $w32Config -Name UtilizeSslTimeData -Type DWord -Value 1
    Get-ScheduledTask -TaskPath $w32Tasks | Enable-ScheduledTask | Out-Null
    Write-Host 'no backup found; restored Windows defaults (time.windows.com, NTP)'
}

# The Settings > Apps entry that `nts-time.exe install` adds, so this script can also undo
# an installation made by the program itself.
Remove-Item -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nts-time' -Recurse -ErrorAction SilentlyContinue

Start-Service W32Time
w32tm /config /update | Out-Null
w32tm /resync
