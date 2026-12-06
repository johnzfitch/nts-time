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
    # The status window reads the interval here, since it cannot read the SYSTEM task.
    Assert-True ((Get-RegistryValue $appsKey IntervalMinutes) -eq $Interval) "IntervalMinutes is $(Get-RegistryValue $appsKey IntervalMinutes)"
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
# By start time, not by counting lines: a run on the first of a month starts a new log.
$script:lastStarted = 0.0
function Get-LastRun {
    if (-not (Test-Path -LiteralPath $runs)) { return $null }
    $lines = @(Get-Content -LiteralPath $runs)
    if ($lines.Count -eq 0) { return $null }
    $lines[-1] | ConvertFrom-Json
}

# Each install ends with a real run of the task: a new --apply line must have appeared.
function Assert-FreshRun([string]$Step) {
    $last = Get-LastRun
    Assert-True ($null -ne $last) "${Step}: the first scheduled run wrote no log line"
    Assert-True ([double]$last.started_unix -gt $script:lastStarted) "${Step}: the task did not run (no new line in runs.jsonl)"
    $script:lastStarted = [double]$last.started_unix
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
    # The fault build's runs are in the log too; only runs from here on count below.
    $prior = Get-LastRun
    if ($prior) { $script:lastStarted = [double]$prior.started_unix }
}

# P. Someone else is in charge of the clock: setup refuses before it changes anything.
function Invoke-Refused([string]$Step, [string]$Expect, [string[]]$Arguments) {
    $out = & $Exe install @Arguments | Out-String
    $code = $LASTEXITCODE
    Write-Output $out
    Assert-True ($code -eq 1) "${Step}: install exited $code, expected 1"
    Assert-True ($out -match $Expect) "${Step}: install did not say why it stopped"
    Assert-True ($null -eq (Get-ScheduledTask -TaskPath '\nts-time\' -TaskName 'Sync' -ErrorAction SilentlyContinue)) "${Step}: a task was registered"
    Assert-True (-not (Test-Path $appsKey)) "${Step}: a Settings > Apps entry was written"
}
#    P1. Group Policy sets a time source, which W32Time would go on following: refused, even
#        when told to replace domain time.
$policyRoot = 'HKLM:\SOFTWARE\Policies\Microsoft\W32Time'
$policyKey = Join-Path $policyRoot 'Parameters'
Assert-True ($null -eq (Get-RegistryValue $policyKey Type)) 'the runner already has a W32Time policy'
$hadPolicyRoot = Test-Path $policyRoot
New-Item -Force $policyKey | Out-Null
New-ItemProperty $policyKey -Name Type -Value NTP -PropertyType String -Force | Out-Null
try {
    Invoke-Refused 'Group Policy' 'Group Policy sets this PC' @('--replace-domain-time')
} finally {
    if ($hadPolicyRoot) { Remove-ItemProperty $policyKey -Name Type } else { Remove-Item $policyRoot -Recurse -Force }
}
Assert-W32TimeIs $original 'Group Policy refusal'
#    P2. The PC follows its domain: refused unless --replace-domain-time.
Set-ItemProperty $w32Param -Name Type -Value NT5DS
try {
    Invoke-Refused 'domain time' 'replace-domain-time' @()
    Assert-True ((Get-RegistryValue $w32Param Type) -eq 'NT5DS') 'domain time refusal changed W32Time'
} finally {
    Set-ItemProperty $w32Param -Name Type -Value $original.Type
}
Assert-W32TimeIs $original 'domain time refusal'

# 0. A log left from last month: the first scheduled run closes it off into a zip beside it
#    and starts a new one, and setup still finds that run's result.
$lastMonth = [DateTimeOffset]::UtcNow.AddDays(-40)
$planted = '{"version":"e2e","started_unix":' + $lastMonth.ToUnixTimeSeconds() + ',"apply":true,"action":"planted by the end-to-end test"}'
New-Item -ItemType Directory -Force $dataDir | Out-Null
Get-ChildItem -LiteralPath $dataDir -Filter 'runs*' | Remove-Item -Force
Set-Content -LiteralPath $runs -Value $planted -Encoding ascii
# Owned by Administrators, as a file nts-time wrote would be; setup refuses other owners.
icacls $runs /setowner '*S-1-5-32-544' | Out-Null
$archive = Join-Path $dataDir ("runs-{0:yyyy-MM}.zip" -f $lastMonth.UtcDateTime)

# 1. Install from the build directory, as a user would from Downloads.
# Six of the default servers, so an update has a server list of its own to keep.
$customServers = 'time.cloudflare.com=cloudflare,nts.netnod.se=netnod,ptbtime1.ptb.de=ptb,nts.time.nl=sidn,nts.meta.com=meta,time1.mbix.ca=mbix'
$output = & $Exe install --interval 30 --servers $customServers | Out-String
Write-Output $output
Assert-True ($LASTEXITCODE -eq 0) "install exited $LASTEXITCODE"
Assert-Installed 30
Assert-True ($output -match 'Running the first sync\.\.\. (clock|not corrected)') 'setup did not report the first run''s result'
Assert-True (Test-Path -LiteralPath $archive) "last month's log was not zipped to $archive"
$zipped = Join-Path $env:RUNNER_TEMP 'nts-time-archive'
Expand-Archive -LiteralPath $archive -DestinationPath $zipped -Force
Assert-True ((Get-Content -Raw (Join-Path $zipped ("runs-{0:yyyy-MM}.jsonl" -f $lastMonth.UtcDateTime))).Trim() -eq $planted) 'the zip does not hold last month''s log'
$live = @(Get-Content -LiteralPath $runs)
Assert-True ($live.Count -eq 1 -and ($live[0] | ConvertFrom-Json).version -ne 'e2e') "the new log should hold only the new run, has $($live.Count) line(s)"
# log_rotation is only present when something went wrong.
$problem = ($live[0] | ConvertFrom-Json).PSObject.Properties['log_rotation']
Assert-True ($null -eq $problem) "the run reported a rotation problem: $(if ($problem) { $problem.Value })"
# The task must really have run, as SYSTEM, with --apply: the account argument and the start
# boundary are only proven by a run, not by the stored definition.
Assert-FreshRun 'install'
$info = Get-ScheduledTaskInfo -TaskPath '\nts-time\' -TaskName 'Sync'
Assert-True ($info.LastTaskResult -in @(0, 2, 3)) "first scheduled run returned $($info.LastTaskResult)"
if ($info.LastTaskResult -ne 0) { Write-Output "::warning::first scheduled run returned $($info.LastTaskResult) (servers disagreed or offset too large)" }
$backupHash = (Get-FileHash -LiteralPath $backup).Hash

# 1b. Another run holding the clock: a manual --apply waits for it, gives up after a minute,
#     changes nothing and says so, in its exit code and in the log.
$lockFile = Join-Path $dataDir 'clock.lock'
$held = [IO.File]::Open($lockFile, 'OpenOrCreate', 'Read', 'None')
try {
    & $installed --apply --log $runs | Out-Host
    $code = $LASTEXITCODE
} finally {
    $held.Dispose()
}
Assert-True ($code -eq 4) "a run that found the clock held exited $code, expected 4"
$skipped = Get-LastRun
Assert-True ($skipped.action -like 'skipped: another nts-time run*') "the skipped run logged: $($skipped.action)"
Assert-True ([double]$skipped.started_unix -gt $script:lastStarted) 'the skipped run wrote no log line'
$script:lastStarted = [double]$skipped.started_unix
# Created by the task, for SYSTEM and Administrators only.
$lockAcl = Get-Acl -LiteralPath $lockFile
Assert-True $lockAcl.AreAccessRulesProtected 'clock.lock must not inherit'
$who = @($lockAcl.Access | ForEach-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } | Sort-Object -Unique)
Assert-True (($who -join ',') -eq 'S-1-5-18,S-1-5-32-544') "clock.lock grants $($who -join ',')"
# The log's own lock, which runs that skip the clock lock still take: not readable by users,
# who could otherwise hold it open and keep every run from logging.
$logLockAcl = Get-Acl -LiteralPath "$runs.lock"
Assert-True $logLockAcl.AreAccessRulesProtected 'runs.jsonl.lock must not inherit'
$who = @($logLockAcl.Access | ForEach-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } | Sort-Object -Unique)
# Only SYSTEM and Administrators: setup trusts nothing else in the data folder.
Assert-True (($who -join ',') -eq 'S-1-5-18,S-1-5-32-544') "runs.jsonl.lock grants $($who -join ',')"

# 1c. Update from the status window (install --keep-settings): the interval chosen at
#     install stays, instead of going back to the default.
& $Exe install --keep-settings
Assert-True ($LASTEXITCODE -eq 0) "update exited $LASTEXITCODE"
Assert-Installed 30
$updatedArgs = (Get-ScheduledTask -TaskPath '\nts-time\' -TaskName 'Sync').Actions[0].Arguments
Assert-True ($updatedArgs -like "*--servers `"$customServers`"*") "update dropped the servers: $updatedArgs"
Assert-FreshRun 'update'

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

# Steps 4 and 5 start with Secure Time Seeding set, which uninstall must put back as it was.
Set-ItemProperty $w32Config -Name UtilizeSslTimeData -Type DWord -Value 1
$original = Get-W32TimeState

# 4. Reinstall before that restart: the new program must not be the file scheduled for deletion.
& $Exe install
Assert-True ($LASTEXITCODE -eq 0) "install after uninstall exited $LASTEXITCODE"
Assert-Installed 15
Assert-FreshRun 'install after uninstall'
$renames = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' -Name PendingFileRenameOperations).PendingFileRenameOperations
Assert-True (@($renames | Where-Object { $_ -like '*\nts-time.exe' }).Count -eq 0) 'the reinstalled program is scheduled for deletion'

# 5. Uninstall with the downloaded copy, which is not the running program and deletes the
#    installed one outright.
& $Exe uninstall
Assert-True ($LASTEXITCODE -eq 0) "uninstall with the download exited $LASTEXITCODE"
Assert-Uninstalled $original

# 6. A copy that was never installed still takes the clock lock: with no data folder, --apply
#    creates it as setup would and holds clock.lock in it. The server cannot answer, so the
#    run ends without agreement (exit 2) and the clock is not changed.
$aside = "$dataDir.e2e-aside"
if (Test-Path -LiteralPath $dataDir) { Move-Item -LiteralPath $dataDir $aside }
try {
    & $Exe --apply --servers 192.0.2.1=unreachable --min-agree 1 | Out-Host
    $code = $LASTEXITCODE
    Assert-True ($code -eq 2) "a never-installed --apply exited $code, expected 2"
    # Expected, and checked: not the script's own result (Actions ends a step with the last
    # program's exit code).
    $global:LASTEXITCODE = 0
    Assert-True (Test-Path -LiteralPath (Join-Path $dataDir 'clock.lock')) 'a never-installed --apply took no clock lock'
    $dirAcl = Get-Acl -LiteralPath $dataDir
    Assert-True $dirAcl.AreAccessRulesProtected 'the data folder a never-installed run created must not inherit'
    $owner = $dirAcl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    Assert-True ($owner -eq 'S-1-5-32-544') "the data folder a never-installed run created is owned by $owner"
} finally {
    Remove-Item -LiteralPath $dataDir -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $aside) { Move-Item -LiteralPath $aside $dataDir }
}

Write-Output "Self-install end-to-end: $script:checks assertions passed"
