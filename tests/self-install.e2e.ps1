# End-to-end test of `nts-time.exe install` / `uninstall` on a real machine: changes W32Time,
# registers a SYSTEM task, writes Program Files, ProgramData and the Settings > Apps entry, and
# lets the first run set the clock. Runs only on a disposable CI runner (elevated), never on a
# workstation: it refuses unless GITHUB_ACTIONS is "true".
# -FaultExe is a build with --features fault-injection: it first makes single steps fail
# (NTS_TIME_FAIL_AT) and checks that each failure leaves the PC with a working time source.
param([Parameter(Mandatory = $true)][string]$Exe, [string]$FaultExe)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ($env:GITHUB_ACTIONS -ne 'true') { throw 'self-install.e2e.ps1 changes the machine; it runs only on CI runners' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not (New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'runner is not elevated'
}

$script:checks = 0
function Assert-True($Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
    $script:checks++
}

$Exe = (Resolve-Path $Exe).Path
$binDir    = Join-Path $env:ProgramFiles 'nts-time'
$dataDir   = Join-Path $env:ProgramData 'nts-time'
$installed = Join-Path $binDir 'nts-time.exe'
$backup    = Join-Path $dataDir 'w32time-backup.json'
$appsKey   = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nts-time'
$w32Param  = 'HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Parameters'
$w32Config = 'HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Config'
$w32Tasks  = '\Microsoft\Windows\Time Synchronization\'

# A value that is not there reads as $null (strict mode would throw on the missing property).
function Get-RegistryValue([string]$Key, [string]$Name) {
    $item = Get-ItemProperty $Key -ErrorAction SilentlyContinue
    if ($null -eq $item) { return $null }
    $property = $item.PSObject.Properties[$Name]
    if ($property) { $property.Value } else { $null }
}

function Get-W32TimeState {
    [ordered]@{
        Type      = Get-RegistryValue $w32Param Type
        NtpServer = Get-RegistryValue $w32Param NtpServer
        Seeding   = Get-RegistryValue $w32Config UtilizeSslTimeData
        StartType = (Get-Service W32Time).StartType.ToString()
        Tasks     = (@(Get-ScheduledTask -TaskPath $w32Tasks | Sort-Object TaskName | ForEach-Object { "$($_.TaskName)=$($_.State -ne 'Disabled')" }) -join ',')
    }
}

function Assert-Installed([int]$Interval) {
    Assert-True (Test-Path -LiteralPath $installed) 'program not copied to Program Files'
    $t = Get-ScheduledTask -TaskPath '\nts-time\' -TaskName 'Sync'
    # A reinstall disables the task while it replaces the program; it must be on again.
    Assert-True ($t.State -ne 'Disabled' -and $t.Settings.Enabled) "task is disabled (state $($t.State))"
    Assert-True ($t.Principal.UserId -in @('SYSTEM', 'S-1-5-18')) "task must run as SYSTEM, runs as $($t.Principal.UserId)"
    Assert-True ($t.Principal.RunLevel -eq 'Highest') "task run level is $($t.Principal.RunLevel)"
    Assert-True ($t.Actions[0].Execute -eq $installed) "task runs $($t.Actions[0].Execute)"
    Assert-True ($t.Actions[0].Arguments -like '--apply --log *runs.jsonl*') "task arguments: $($t.Actions[0].Arguments)"
    Assert-True (@($t.Triggers).Count -eq 2) 'expected a boot trigger and a repeating trigger'
    $repeat = @($t.Triggers | Where-Object { $_.Repetition.Interval })[0]
    Assert-True ($repeat.Repetition.Interval -eq "PT${Interval}M") "repetition is $($repeat.Repetition.Interval)"
    Assert-True ($t.Settings.MultipleInstances -eq 'IgnoreNew') 'multiple instances policy'
    Assert-True ($t.Settings.ExecutionTimeLimit -eq 'PT30M') 'execution time limit'
    $s = Get-W32TimeState
    Assert-True ($s.Type -eq 'NoSync') "W32Time Type is $($s.Type)"
    Assert-True ($s.Seeding -eq 0) 'Secure Time Seeding must be off'
    Assert-True ($s.Tasks -notlike '*=True*') "W32Time tasks must be disabled: $($s.Tasks)"
    Assert-True ((Get-Service W32Time).Status -eq 'Stopped') 'W32Time must be stopped'
    Assert-True (Test-Path -LiteralPath $backup) 'W32Time backup missing'
    $apps = Get-ItemProperty $appsKey
    Assert-True ($apps.UninstallString -eq "`"$installed`" uninstall") "UninstallString: $($apps.UninstallString)"
    Assert-True ($apps.DisplayName -eq 'nts-time' -and $apps.NoModify -eq 1) 'Apps entry fields'
    # Uninstall can need a prompt and waits for Enter, so no unattended form is advertised.
    Assert-True ($null -eq (Get-RegistryValue $appsKey QuietUninstallString)) 'QuietUninstallString must not be set'
    foreach ($dir in @($binDir, $dataDir)) {
        $acl = Get-Acl -LiteralPath $dir
        Assert-True $acl.AreAccessRulesProtected "$dir must not inherit"
        Assert-True ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-544') "$dir owner"
    }
}

function Assert-W32TimeIs($Original, [string]$Step) {
    $s = Get-W32TimeState
    foreach ($k in @('Type', 'NtpServer', 'Seeding', 'StartType', 'Tasks')) {
        Assert-True ("$($s[$k])" -eq "$($Original[$k])") "${Step}: W32Time $k is '$($s[$k])', expected '$($Original[$k])'"
    }
}

function Assert-Uninstalled($Original) {
    Assert-True ($null -eq (Get-ScheduledTask -TaskPath '\nts-time\' -TaskName 'Sync' -ErrorAction SilentlyContinue)) 'task still registered'
    Assert-True (-not (Test-Path $appsKey)) 'Settings > Apps entry still present'
    Assert-True (-not (Test-Path -LiteralPath $installed)) 'program still installed'
    Assert-W32TimeIs $Original 'uninstalled'
    Assert-True (-not (Test-Path -LiteralPath $backup)) 'backup must be renamed after restoring'
}

$runs = Join-Path $dataDir 'runs.jsonl'
$script:runLines = 0
# Each install ends with a real run of the task: a new --apply line must have appeared.
function Assert-FreshRun([string]$Step) {
    Assert-True (Test-Path -LiteralPath $runs) "${Step}: the first scheduled run wrote no log line"
    $lines = @(Get-Content -LiteralPath $runs)
    Assert-True ($lines.Count -gt $script:runLines) "${Step}: the task did not run (no new line in runs.jsonl)"
    $script:runLines = $lines.Count
    $last = $lines[-1] | ConvertFrom-Json
    Assert-True ($last.apply -eq $true) "${Step}: the scheduled run did not run with --apply"
    Write-Output "${Step} scheduled run: $($last.action)"
}

# Secure Time Seeding absent to begin with: install writes 0, and uninstall must remove it
# again rather than leave the 0 (steps 1 to 3). Steps 4 and 5 start with it set instead.
Remove-ItemProperty $w32Config -Name UtilizeSslTimeData -ErrorAction SilentlyContinue
$original = Get-W32TimeState
Write-Output "original W32Time state: $($original | ConvertTo-Json -Compress)"

if ($FaultExe) {
    $FaultExe = (Resolve-Path $FaultExe).Path
    function Get-NtsTask { Get-ScheduledTask -TaskPath '\nts-time\' -TaskName 'Sync' -ErrorAction SilentlyContinue }
    function Invoke-Failing([string]$At, [string]$Verb) {
        $env:NTS_TIME_FAIL_AT = $At
        try { & $FaultExe $Verb | Out-Host; $code = $LASTEXITCODE } finally { Remove-Item Env:NTS_TIME_FAIL_AT }
        Assert-True ($code -eq 1) "${Verb} with a failure at ${At} exited $code, expected 1"
    }

    # F1. First install, the task cannot be registered: Windows' time settings are untouched.
    Invoke-Failing 'register' 'install'
    Assert-W32TimeIs $original 'failed registration'
    Assert-True ($null -eq (Get-NtsTask)) 'failed registration left a task'

    # F2. A backup cut short (an interrupted setup) is set aside, since Windows time sync is
    #     still on; then Windows time sync is turned off, the task cannot be turned on, and
    #     the settings go back from the fresh backup.
    Set-Content -LiteralPath $backup -Value '{' -NoNewline
    Invoke-Failing 'enable' 'install'
    Assert-W32TimeIs $original 'failed enable'
    Assert-True ((Get-NtsTask).State -eq 'Disabled') 'failed enable must leave the task off'
    Assert-True (@(Get-ChildItem -LiteralPath $dataDir -Filter 'w32time-backup.damaged-*.json').Count -eq 1) 'the cut-short backup must be set aside'

    # F3. The first run cannot start nts-time: Windows time sync goes back on.
    Invoke-Failing 'first-run' 'install'
    Assert-W32TimeIs $original 'failed first run'
    Assert-True ((Get-NtsTask).State -eq 'Disabled') 'failed first run must leave the task off'

    # F4. A reinstall that cannot register its task keeps the previous installation working.
    & $FaultExe install --interval 20
    Assert-True ($LASTEXITCODE -eq 0) "install with the fault build exited $LASTEXITCODE"
    Assert-Installed 20
    Invoke-Failing 'register' 'install'
    Assert-Installed 20

    # F5. Uninstall stops part-way through restoring Windows' settings: nts-time goes back in
    #     charge, with its backup, so uninstall can be run again.
    Invoke-Failing 'restore' 'uninstall'
    Assert-Installed 20

    & $FaultExe uninstall
    Assert-True ($LASTEXITCODE -eq 0) "uninstall with the fault build exited $LASTEXITCODE"
    Assert-Uninstalled $original
    Write-Output "Failure paths: $script:checks assertions passed"
    # The fault build's runs are in the log too; only lines from here on count below.
    if (Test-Path -LiteralPath $runs) { $script:runLines = @(Get-Content -LiteralPath $runs).Count }
}

# 1. Install from the build directory, as a user would from Downloads.
& $Exe install --interval 30
Assert-True ($LASTEXITCODE -eq 0) "install exited $LASTEXITCODE"
Assert-Installed 30
# The task must really have run, as SYSTEM, with --apply: the account argument and the start
# boundary are only proven by a run, not by the stored definition.
Assert-FreshRun 'install'
$info = Get-ScheduledTaskInfo -TaskPath '\nts-time\' -TaskName 'Sync'
Assert-True ($info.LastTaskResult -in @(0, 2, 3)) "first scheduled run returned $($info.LastTaskResult)"
if ($info.LastTaskResult -ne 0) { Write-Output "::warning::first scheduled run returned $($info.LastTaskResult) (servers disagreed or offset too large)" }
$backupHash = (Get-FileHash -LiteralPath $backup).Hash

# 2. Reinstall over it: same result, and the original backup is kept.
& $Exe install
Assert-True ($LASTEXITCODE -eq 0) "reinstall exited $LASTEXITCODE"
Assert-Installed 15
Assert-FreshRun 'reinstall'
Assert-True ((Get-FileHash -LiteralPath $backup).Hash -eq $backupHash) 'reinstall must keep the original backup'

# 3. Uninstall with the installed copy, as Settings > Apps does: it cannot delete itself,
#    so it is renamed and scheduled for deletion at the next restart.
& $installed uninstall
Assert-True ($LASTEXITCODE -eq 0) "uninstall exited $LASTEXITCODE"
Assert-Uninstalled $original
$pending = @(Get-ChildItem -LiteralPath $binDir -Filter 'nts-time.exe.uninstalled-*' -Force)
Assert-True ($pending.Count -eq 1) 'running copy must be renamed for deletion at restart'
$renames = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' -Name PendingFileRenameOperations).PendingFileRenameOperations
Assert-True (@($renames | Where-Object { $_ -like "*$($pending[0].Name)" }).Count -eq 1) 'deletion at restart not scheduled'

# 3b. Uninstalling again (from the download) finds nothing to undo and changes nothing.
& $Exe uninstall
Assert-True ($LASTEXITCODE -eq 0) "second uninstall exited $LASTEXITCODE"
Assert-Uninstalled $original

# Steps 4 and 5 start with Secure Time Seeding set, which the PowerShell fallback restores.
Set-ItemProperty $w32Config -Name UtilizeSslTimeData -Type DWord -Value 1
$original = Get-W32TimeState

# 4. Reinstall before that restart: the new program must not be the file scheduled for deletion.
& $Exe install
Assert-True ($LASTEXITCODE -eq 0) "install after uninstall exited $LASTEXITCODE"
Assert-Installed 15
Assert-FreshRun 'install after uninstall'
$renames = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' -Name PendingFileRenameOperations).PendingFileRenameOperations
Assert-True (@($renames | Where-Object { $_ -like '*\nts-time.exe' }).Count -eq 0) 'the reinstalled program is scheduled for deletion'

# 5. The PowerShell fallback undoes an installation made by the program.
& (Join-Path $PSScriptRoot '..\uninstall.ps1')
Assert-Uninstalled $original

Write-Output "Self-install end-to-end: $script:checks assertions passed"
