# The installer checks against real NTFS objects, in a throwaway directory under %TEMP%.
# No installation, service, task or clock changes. The checks that need a trusted owner
# run only when elevated (as on CI) and are reported as skipped otherwise.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = Split-Path $PSScriptRoot -Parent
. (Join-Path $root 'install-security.ps1')

$script:checks = 0
$script:skipped = 0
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
function Grant-EveryoneWrite([string]$Path) {
    icacls $Path /grant '*S-1-1-0:(W)' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls failed for $Path" }
}
function Revoke-Everyone([string]$Path) {
    icacls $Path /remove '*S-1-1-0' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls failed for $Path" }
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$me = $identity.User.Value
$elevated = (New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)
$productionTrust = @(Get-TrustedInstallSid)

$work = Join-Path ([IO.Path]::GetTempPath()) ('nts-time-fs-test-' + [guid]::NewGuid().ToString('N'))
$junctions = @()
New-Item -ItemType Directory -Path $work | Out-Null
try {
    # %TEMP% can carry inherited rules for other accounts (sandbox users, for example), so
    # start from a known DACL: SYSTEM, Administrators and the current user, nothing inherited.
    icacls $work /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' "*${me}:(OI)(CI)F" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls failed for $work" }
    $tree = Join-Path $work 'tree'
    $sub = Join-Path $tree 'sub'
    $file = Join-Path $tree 'nts-time.exe'
    $nested = Join-Path $sub 'planted.dll'
    New-Item -ItemType Directory -Path $sub | Out-Null
    Set-Content -LiteralPath $file -Value 'x'
    Set-Content -LiteralPath $nested -Value 'x'

    # With the production trust list, a directory under a user profile is refused: the user
    # owns it, or (when elevated) has an inherited full-control rule on it.
    Assert-Throws { Assert-TrustedInstallTree -Path $tree } '*untrusted principal*'
    Assert-Throws { Assert-TrustedInstallItem -Path $file } '*untrusted principal*'

    # Trust the current user for the rest of the unelevated checks, so that the walk itself
    # (real Get-Item, Get-ChildItem and Get-Acl) is what gets exercised.
    function Get-TrustedInstallSid { return $productionTrust + $me }

    Assert-TrustedInstallTree -Path $tree
    $script:checks++
    Assert-TrustedInstallTree -Path (Join-Path $work 'does-not-exist')
    $script:checks++
    Assert-TrustedInstallItem -Path (Join-Path $work 'no-such-dir\no-such-file')
    $script:checks++

    # A writable file is refused wherever it sits in the tree, not only under known names.
    Grant-EveryoneWrite $nested
    Assert-Throws { Assert-TrustedInstallTree -Path $tree } "*writable by an untrusted principal: $nested"
    Revoke-Everyone $nested
    Grant-EveryoneWrite $sub
    Assert-Throws { Assert-TrustedInstallTree -Path $tree } "*writable by an untrusted principal: $sub"
    Revoke-Everyone $sub
    Assert-TrustedInstallTree -Path $tree
    $script:checks++

    # Wrong kind of object.
    Assert-Throws { Assert-TrustedInstallItem -Path $file -Directory } '*Unexpected file/directory*'
    Assert-Throws { Assert-TrustedInstallItem -Path $sub } '*Unexpected file/directory*'
    Assert-Throws { Assert-TrustedInstallTree -Path $file } '*Unexpected file/directory*'

    # Junctions need no privilege to create. One inside the tree must be refused without
    # being followed, and so must any path that passes through one.
    $outside = Join-Path $work 'outside'
    New-Item -ItemType Directory -Path $outside | Out-Null
    Set-Content -LiteralPath (Join-Path $outside 'secret.txt') -Value 'x'
    $inner = Join-Path $sub 'link'
    New-Item -ItemType Junction -Path $inner -Target $outside | Out-Null
    $junctions += $inner
    Assert-Throws { Assert-TrustedInstallTree -Path $tree } "*reparse point in installation path: $inner"
    Assert-Throws { Assert-TrustedInstallItem -Path (Join-Path $inner 'secret.txt') } '*reparse point*'
    Assert-Throws { Assert-TrustedInstallItem -Path (Join-Path $inner 'not-created-yet.json') } '*reparse point*'
    Assert-Throws { Initialize-ProtectedInstallDirectory -Path (Join-Path $inner 'new-dir') } '*reparse point*'
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $outside 'new-dir'))) 'Nothing may be created through a junction'
    [IO.Directory]::Delete($inner)
    $junctions = @()
    $whole = Join-Path $work 'whole-dir-link'
    New-Item -ItemType Junction -Path $whole -Target $outside | Out-Null
    $junctions += $whole
    Assert-Throws { Assert-TrustedInstallTree -Path $whole } '*reparse point*'
    [IO.Directory]::Delete($whole)
    $junctions = @()

    Remove-Item -LiteralPath Function:\Get-TrustedInstallSid
    . (Join-Path $root 'install-security.ps1')
    Assert-True ((@(Get-TrustedInstallSid) -join ',') -eq ($productionTrust -join ',')) 'Production trust list must be back'

    if ($elevated) {
        # The real thing: create, protect, read back.
        $protected = Join-Path $work 'protected'
        Initialize-ProtectedInstallDirectory -Path $protected
        $acl = Get-Acl -LiteralPath $protected
        Assert-True $acl.AreAccessRulesProtected 'Installed directory must not inherit'
        Assert-True ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-544') 'Owner must be Administrators'
        $rules = @($acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]))
        Assert-True ($rules.Count -eq 3) "Expected three rules, found: $($acl.Sddl)"
        foreach ($rule in $rules) {
            $sid = $rule.IdentityReference.Value
            if ($sid -eq 'S-1-5-32-545') {
                $allowed = [Security.AccessControl.FileSystemRights]::ReadAndExecute -bor
                           [Security.AccessControl.FileSystemRights]::Synchronize
                Assert-True (($rule.FileSystemRights -band (-bnot [int]$allowed)) -eq 0) "Users must be read/execute only: $($acl.Sddl)"
            } else {
                Assert-True ($sid -in @('S-1-5-18', 'S-1-5-32-544')) "Unexpected principal: $($acl.Sddl)"
            }
        }
        # Files created inside inherit the protection, and the tree then passes as installed.
        $child = Join-Path $protected 'runs.jsonl'
        Set-Content -LiteralPath $child -Value '{}'
        Assert-TrustedInstallTree -Path $protected
        $script:checks++
        # Running it again over an existing protected directory is the reinstall path.
        Initialize-ProtectedInstallDirectory -Path $protected
        $script:checks++
        Grant-EveryoneWrite $child
        Assert-Throws { Assert-TrustedInstallTree -Path $protected } '*writable by an untrusted principal*'
        # A directory that was open to users before is refused, not repaired.
        $loose = Join-Path $work 'loose'
        New-Item -ItemType Directory -Path $loose | Out-Null
        Grant-EveryoneWrite $loose
        Assert-Throws { Initialize-ProtectedInstallDirectory -Path $loose } '*untrusted principal*'
        Assert-True (-not (Get-Acl -LiteralPath $loose).AreAccessRulesProtected) 'A refused directory must be left as it was'
    } else {
        $script:skipped = 1
        Write-Output 'SKIPPED: creating and reading back a protected directory needs elevation (runs on CI)'
    }
} finally {
    # Junctions first and non-recursively, so cleanup can never reach through one.
    foreach ($junction in $junctions) {
        if (Test-Path -LiteralPath $junction) { [IO.Directory]::Delete($junction) }
    }
    Remove-Item -LiteralPath $work -Recurse -Force
}

Write-Output "Installer filesystem tests: $script:checks assertions passed, $script:skipped section(s) skipped (PowerShell $($PSVersionTable.PSVersion), elevated: $elevated)"
