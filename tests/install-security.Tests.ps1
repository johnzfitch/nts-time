# No administrator rights, installation, service/task changes, or clock changes required.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = Split-Path $PSScriptRoot -Parent

foreach ($name in @('install.ps1', 'uninstall.ps1', 'install-security.ps1')) {
    $tokens = $null
    $errors = $null
    [void][Management.Automation.Language.Parser]::ParseFile((Join-Path $root $name), [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw "$name syntax errors: $errors" }
}
. (Join-Path $root 'install-security.ps1')

$script:checks = 0
function Assert-True($Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
    $script:checks++
}
function Assert-Throws([scriptblock]$Action, [string]$Pattern) {
    try { & $Action } catch {
        Assert-True ($_.Exception.Message -like $Pattern) "Unexpected error: $_"
        return
    }
    throw "Expected error matching $Pattern"
}

# Real Windows security descriptor construction; no filesystem writes.
$acl = New-ProtectedDirectoryAcl
Assert-True $acl.AreAccessRulesProtected 'DACL must not inherit writable parent rules'
Assert-True ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-544') 'Owner must be Administrators'
$rules = @($acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]))
Assert-True ($rules.Count -eq 3) 'Expected exactly SYSTEM, Administrators and Users rules'
foreach ($rule in $rules) {
    $sid = $rule.IdentityReference.Value
    if ($sid -eq 'S-1-5-32-545') {
        Assert-True (($rule.FileSystemRights -band [Security.AccessControl.FileSystemRights]::Write) -eq 0) 'Users may not write'
        Assert-True (($rule.FileSystemRights -band [Security.AccessControl.FileSystemRights]::ChangePermissions) -eq 0) 'Users may not change the DACL'
    } else {
        Assert-True ($sid -in @('S-1-5-18', 'S-1-5-32-544')) 'Unexpected principal'
    }
}

# Provider mocks exercise fail-closed decisions without touching Program Files or ProgramData.
$script:targetPath = 'C:\nts-time-installer-test\data'
$script:mockAcl = New-ProtectedDirectoryAcl
$script:exists = $true
$script:directory = $true
$script:reparsePath = ''
$script:setFails = $false
$script:setCalls = 0
$script:children = @()
$script:childPath = ''
$script:childAcl = $null
$script:plantOnCreate = $null
function Test-Path { param($LiteralPath) return ($LiteralPath -ne $script:targetPath -or $script:exists) }
function Get-Item {
    [CmdletBinding()] param($LiteralPath, [switch]$Force)
    $attributes = [IO.FileAttributes]::Normal
    if ($LiteralPath -eq $script:reparsePath) { $attributes = [IO.FileAttributes]::ReparsePoint }
    return [pscustomobject]@{ Attributes = $attributes; PSIsContainer = ($script:directory -and $LiteralPath -ne $script:childPath) }
}
function Get-ChildItem {
    [CmdletBinding()] param($LiteralPath, [switch]$Force)
    if ($LiteralPath -eq $script:targetPath) { return $script:children }
    return @()
}
function Get-Acl {
    [CmdletBinding()] param($LiteralPath)
    if ($LiteralPath -eq $script:childPath) { return $script:childAcl }
    return $script:mockAcl
}
function Set-Acl {
    [CmdletBinding()] param($LiteralPath, $AclObject)
    if ($script:setFails) { throw 'simulated Set-Acl failure' }
    $script:mockAcl = $AclObject
    $script:setCalls++
}
function New-Item {
    [CmdletBinding()] param($Path, $ItemType)
    $script:exists = $true
    # Another process winning the race between directory creation and the ACL change.
    if ($script:plantOnCreate) { $script:children = @($script:plantOnCreate) }
}

Initialize-ProtectedInstallDirectory -Path $script:targetPath
Assert-True ($script:setCalls -eq 1) 'Valid existing directory must be protected'
$script:exists = $false
Initialize-ProtectedInstallDirectory -Path $script:targetPath
Assert-True ($script:exists -and $script:setCalls -eq 2) 'New directory must be protected'

$script:mockAcl.SetOwner((New-Object Security.Principal.SecurityIdentifier('S-1-5-32-545')))
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } '*owned by an untrusted principal*'
Assert-True ($script:setCalls -eq 2) 'Must not repair an untrusted-owned directory'

$script:mockAcl = New-ProtectedDirectoryAcl
$everyone = New-Object Security.Principal.SecurityIdentifier('S-1-1-0')
$writeRule = New-Object Security.AccessControl.FileSystemAccessRule($everyone, 'Write', 'Allow')
$script:mockAcl.AddAccessRule($writeRule)
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } '*writable by an untrusted principal*'
Assert-True ($script:setCalls -eq 2) 'Must not silently trust previously writable content'

$script:mockAcl = New-ProtectedDirectoryAcl
$trustedInstaller = New-Object Security.Principal.SecurityIdentifier('S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
$script:mockAcl.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule($trustedInstaller, 'FullControl', 'Allow')))
Assert-TrustedInstallItem -Path $script:targetPath -Directory
$script:checks++
$script:mockAcl = New-ProtectedDirectoryAcl
$script:mockAcl.SetSecurityDescriptorSddlForm('O:BAG:BAD:NO_ACCESS_CONTROL')
Assert-Throws { Assert-TrustedInstallItem -Path $script:targetPath -Directory } '*null DACL*'
$script:mockAcl = New-ProtectedDirectoryAcl
$script:reparsePath = $script:targetPath
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } '*reparse point*'
$script:reparsePath = 'C:\nts-time-installer-test'
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } '*reparse point*'
$script:reparsePath = ''

$script:directory = $false
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } '*Unexpected file/directory*'
Assert-TrustedInstallItem -Path $script:targetPath
$script:mockAcl.AddAccessRule($writeRule)
Assert-Throws { Assert-TrustedInstallItem -Path $script:targetPath } '*writable by an untrusted principal*'
$script:mockAcl = New-ProtectedDirectoryAcl
$script:directory = $true
$script:setFails = $true
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } '*simulated Set-Acl failure*'
$script:setFails = $false

# %ProgramData% lets any user add files to a folder created in it until that folder's own
# ACL is in place. A file planted in that window keeps its owner afterwards, so a new
# directory must be checked again, contents included, once it is protected.
$script:childPath = Join-Path $script:targetPath 'w32time-backup.json'
$script:childAcl = New-ProtectedDirectoryAcl
$script:childAcl.SetOwner((New-Object Security.Principal.SecurityIdentifier('S-1-5-32-545')))
$script:plantOnCreate = [pscustomobject]@{
    FullName = $script:childPath; PSIsContainer = $false; Attributes = [IO.FileAttributes]::Normal
}
$script:mockAcl = New-ProtectedDirectoryAcl
$script:exists = $false
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } "*owned by an untrusted principal: $($script:childPath)*"
$script:plantOnCreate.Attributes = [IO.FileAttributes]::ReparsePoint
$script:children = @()
$script:exists = $false
Assert-Throws { Initialize-ProtectedInstallDirectory -Path $script:targetPath } '*reparse point*'
$script:children = @()
$script:plantOnCreate = $null
$script:childPath = ''

# The backup uninstall.ps1 applies while elevated: a real one must pass unchanged, and
# anything Windows would not have stored there must be refused before it is written back.
$goodBackup = @'
{ "saved": "2026-11-12T15:34:52.6354131-08:00", "Type": "NTP", "NtpServer": "time.windows.com,0x9",
  "UtilizeSslTimeData": 1, "StartType": "Manual",
  "Tasks": [ { "name": "ForceSynchronizeTime", "state": "Ready" },
             { "name": "SynchronizeTime", "state": "Disabled" } ] }
'@
$restore = ConvertTo-ValidatedW32TimeBackup -Backup ($goodBackup | ConvertFrom-Json)
Assert-True ($restore.Type -eq 'NTP' -and $restore.StartType -eq 'Manual') 'Type and StartType must round-trip'
Assert-True ($restore.NtpServer -eq 'time.windows.com,0x9') 'NtpServer must round-trip'
Assert-True ($restore.UtilizeSslTimeData -eq 1) 'UtilizeSslTimeData must round-trip'
Assert-True (@($restore.EnableTasks).Count -eq 1 -and $restore.EnableTasks[0] -eq 'ForceSynchronizeTime') 'Only tasks that were enabled are re-enabled'

$minimal = ConvertTo-ValidatedW32TimeBackup -Backup ('{"Type":"NT5DS","StartType":"Automatic","NtpServer":null,"UtilizeSslTimeData":null,"Tasks":[]}' | ConvertFrom-Json)
Assert-True ($null -eq $minimal.NtpServer -and $null -eq $minimal.UtilizeSslTimeData -and @($minimal.EnableTasks).Count -eq 0) 'Absent settings stay absent'
$peers = ConvertTo-ValidatedW32TimeBackup -Backup ('{"Type":"AllSync","StartType":"Disabled","NtpServer":"dc1.corp.example,0x8 [2001:db8::1],0x9 10.0.0.1"}' | ConvertFrom-Json)
Assert-True ($peers.NtpServer -like '*2001:db8::1*') 'Peer lists with IP literals and flags are valid'
# The registry's own spelling is saved; nts-time.exe accepts the same values regardless of case.
$mixed = ConvertTo-ValidatedW32TimeBackup -Backup ('{"Type":"ntp","StartType":"manual","Tasks":[{"name":"SynchronizeTime","state":"ready"}]}' | ConvertFrom-Json)
Assert-True ($mixed.Type -eq 'NTP' -and $mixed.StartType -eq 'Manual' -and @($mixed.EnableTasks).Count -eq 1) 'Known names match regardless of case'

function Assert-BackupRejected([string]$Json, [string]$Pattern) {
    Assert-Throws { ConvertTo-ValidatedW32TimeBackup -Backup ($Json | ConvertFrom-Json) } $Pattern
}
Assert-BackupRejected '{"Type":"NTP; calc","StartType":"Manual"}' '*unexpected Type*'
Assert-BackupRejected '{"StartType":"Manual"}' '*unexpected Type*'
Assert-BackupRejected '{"Type":["NTP"],"StartType":"Manual"}' '*unexpected Type*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Boot"}' '*unexpected StartType*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","NtpServer":"evil.example\",0x9"}' '*unexpected NtpServer*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","NtpServer":"a\nb"}' '*unexpected NtpServer*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","NtpServer":{"x":1}}' '*unexpected NtpServer*'
Assert-BackupRejected ('{"Type":"NTP","StartType":"Manual","NtpServer":"' + ('a' * 1025) + '"}') '*unexpected NtpServer*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","UtilizeSslTimeData":"1"}' '*unexpected UtilizeSslTimeData*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","UtilizeSslTimeData":-1}' '*unexpected UtilizeSslTimeData*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","UtilizeSslTimeData":4294967296}' '*unexpected UtilizeSslTimeData*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","Tasks":[{"name":"..\\\\nts-time\\\\Sync","state":"Ready"}]}' '*unexpected task name*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","Tasks":[{"name":"*","state":"Ready"}]}' '*unexpected task name*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","Tasks":[{"state":"Ready"}]}' '*unexpected task name*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","Tasks":[{"name":"SynchronizeTime","state":"Enabled"}]}' '*unexpected state*'
Assert-BackupRejected '{"Type":"NTP","StartType":"Manual","Tasks":["SynchronizeTime"]}' '*unexpected task entry*'
Assert-Throws { ConvertTo-ValidatedW32TimeBackup -Backup 'NTP' } '*not a JSON object*'
Assert-Throws { ConvertTo-ValidatedW32TimeBackup -Backup @(1, 2) } '*not a JSON object*'

# install.ps1 -Servers ends up inside the SYSTEM task's argument string. Read the pattern
# from the script itself (it cannot be run here: it requires elevation).
$installAst = [Management.Automation.Language.Parser]::ParseFile((Join-Path $root 'install.ps1'), [ref]$null, [ref]$null)
$serversParam = $installAst.ParamBlock.Parameters | Where-Object { $_.Name.VariablePath.UserPath -eq 'Servers' }
$patternAttr = $serversParam.Attributes | Where-Object { $_.TypeName.Name -eq 'ValidatePattern' }
Assert-True ($null -ne $patternAttr) 'install.ps1 -Servers must carry a ValidatePattern'
$serversPattern = $patternAttr.PositionalArguments[0].Value
foreach ($ok in @('', 'time.cloudflare.com=cloudflare,nts.netnod.se=netnod', 'A.Example.=ONE, b=Two,::1=THREE', 'a_b-c.d:1=x')) {
    Assert-True ($ok -match $serversPattern) "Valid -Servers value rejected: $ok"
}
foreach ($bad in @('a=x" --min-agree 1 --servers "a=x', "a=x' b", 'a=x;calc', 'a=x`n', "a=x`nb=y", 'a=$(calc)', 'a=x|y', 'a=x&y', 'a=x\"')) {
    Assert-True ($bad -notmatch $serversPattern) "Unsafe -Servers value accepted: $bad"
}

Write-Output "Installer security tests: $script:checks assertions passed (PowerShell $($PSVersionTable.PSVersion))"
