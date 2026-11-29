# Shared installer path/ACL checks. Dot-sourcing this file does not change the machine.
# Use SIDs so this also works on non-English Windows installations.

function Get-TrustedInstallSid {
    # SYSTEM, Administrators, and Windows TrustedInstaller. Program Files normally inherits a
    # full-control rule for TrustedInstaller, so existing items may carry it.
    return @('S-1-5-18', 'S-1-5-32-544',
             'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
}

function New-ProtectedDirectoryAcl {
    $acl = New-Object System.Security.AccessControl.DirectorySecurity
    $acl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)')
    return $acl
}

function Assert-NoReparsePoint {
    param([Parameter(Mandatory = $true)][string]$Path)
    $part = [IO.Path]::GetFullPath($Path)
    while ($part) {
        try {
            $item = Get-Item -LiteralPath $part -Force -ErrorAction Stop
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Refusing reparse point in installation path: $part"
            }
        } catch [System.Management.Automation.ItemNotFoundException] { }
        $parent = [IO.Path]::GetDirectoryName($part)
        if ($parent -eq $part) { break }
        $part = $parent
    }
}

function Assert-TrustedInstallItem {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [switch]$Directory
    )
    Assert-NoReparsePoint -Path $Path
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction Stop
    if ([bool]$item.PSIsContainer -ne [bool]$Directory) {
        throw "Unexpected file/directory at installation path: $Path"
    }
    $acl = Get-Acl -LiteralPath $Path -ErrorAction Stop
    $raw = New-Object Security.AccessControl.RawSecurityDescriptor($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $raw.DiscretionaryAcl) { throw "Refusing installation item with a null DACL: $Path" }
    $trusted = @(Get-TrustedInstallSid)
    $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    if ($owner -notin $trusted) {
        throw "Refusing installation item owned by an untrusted principal: $Path ($owner)"
    }
    # Changing a DACL cannot revoke an already-open writable handle. Refuse insecure
    # existing objects instead of trusting a permission repair to make their content safe.
    $writeRights = [Security.AccessControl.FileSystemRights]::Write -bor
                   [Security.AccessControl.FileSystemRights]::Delete -bor
                   [Security.AccessControl.FileSystemRights]::DeleteSubdirectoriesAndFiles -bor
                   [Security.AccessControl.FileSystemRights]::ChangePermissions -bor
                   [Security.AccessControl.FileSystemRights]::TakeOwnership -bor
                   0x10000000 -bor 0x40000000 # GENERIC_ALL, GENERIC_WRITE
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) { continue }
        if ($rule.AccessControlType -eq [Security.AccessControl.AccessControlType]::Allow -and
            ($rule.FileSystemRights -band $writeRights) -and
            $rule.IdentityReference.Value -notin $trusted) {
            throw "Refusing installation item writable by an untrusted principal: $Path"
        }
    }
}

function Assert-TrustedInstallTree {
    # A directory and everything already in it. Resetting the directory's DACL does not make
    # a previously writable child trustworthy, whatever its name: a planted DLL beside a
    # program that runs as SYSTEM matters as much as the program file itself.
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [int]$Depth = 0
    )
    if ($Depth -gt 8) { throw "Refusing unexpectedly deep installation directory: $Path" }
    Assert-TrustedInstallItem -Path $Path -Directory
    if (-not (Test-Path -LiteralPath $Path)) { return }
    foreach ($child in @(Get-ChildItem -LiteralPath $Path -Force -ErrorAction Stop)) {
        # Checked before descending, so a junction is never followed.
        if ($child.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Refusing reparse point in installation path: $($child.FullName)"
        }
        if ($child.PSIsContainer) {
            Assert-TrustedInstallTree -Path $child.FullName -Depth ($Depth + 1)
        } else {
            Assert-TrustedInstallItem -Path $child.FullName
        }
    }
}

function Initialize-ProtectedInstallDirectory {
    param([Parameter(Mandatory = $true)][string]$Path)
    Assert-TrustedInstallItem -Path $Path -Directory
    if (-not (Test-Path -LiteralPath $Path)) {
        # No -Force: if another process creates this path after the check, fail closed.
        New-Item -ItemType Directory -Path $Path -ErrorAction Stop | Out-Null
    }
    Set-Acl -LiteralPath $Path -AclObject (New-ProtectedDirectoryAcl) -ErrorAction Stop
    # Contents too: until Set-Acl lands, a directory just created under %ProgramData% inherits
    # rules that let any user add files to it, and such a file keeps its owner afterwards.
    Assert-TrustedInstallTree -Path $Path
}

function ConvertTo-ValidatedW32TimeBackup {
    # uninstall.ps1 runs elevated and writes these values to the W32Time registry keys and to
    # the service and task configuration. The backup's ACL is checked before it is read; this
    # is the second line of defence: only the kinds of value Windows itself stores there are
    # accepted, and the result names the tasks to re-enable instead of passing text through.
    param([Parameter(Mandatory = $true)]$Backup)
    if ($Backup -isnot [Management.Automation.PSCustomObject]) { throw 'W32Time backup is not a JSON object' }
    # Indexing a hashtable returns each value as it is; returning it from a function would
    # unwrap a one-element array into its element and let ["NTP"] pass as "NTP".
    $fields = @{}
    foreach ($property in $Backup.PSObject.Properties) { $fields[$property.Name] = $property.Value }

    $type = $fields['Type']
    if ($type -isnot [string] -or $type -notin @('NTP', 'NT5DS', 'NoSync', 'AllSync')) {
        throw "W32Time backup has an unexpected Type: $type"
    }
    $startType = $fields['StartType']
    if ($startType -isnot [string] -or $startType -notin @('Automatic', 'Manual', 'Disabled')) {
        throw "W32Time backup has an unexpected StartType: $startType"
    }
    # Space-separated peers, each "host,0xflags"; hosts may be names or IP literals.
    $ntpServer = $fields['NtpServer']
    if ($null -ne $ntpServer -and
        ($ntpServer -isnot [string] -or $ntpServer.Length -gt 1024 -or
         $ntpServer -notmatch '^[A-Za-z0-9.:,_\[\] -]*$')) {
        throw 'W32Time backup has an unexpected NtpServer value'
    }
    $seeding = $fields['UtilizeSslTimeData']
    if ($null -ne $seeding -and
        (($seeding -isnot [int] -and $seeding -isnot [long]) -or $seeding -lt 0 -or $seeding -gt 4294967295)) {
        throw 'W32Time backup has an unexpected UtilizeSslTimeData value'
    }
    $enable = @()
    foreach ($task in @($fields['Tasks'])) {
        if ($null -eq $task) { continue }
        if ($task -isnot [Management.Automation.PSCustomObject]) { throw 'W32Time backup has an unexpected task entry' }
        $name = $task.PSObject.Properties['name']
        $state = $task.PSObject.Properties['state']
        if ($null -eq $name -or $name.Value -isnot [string] -or $name.Value -notmatch '^[A-Za-z0-9 _.-]{1,128}$') {
            throw 'W32Time backup has an unexpected task name'
        }
        if ($null -eq $state -or $state.Value -isnot [string] -or
            $state.Value -notin @('Ready', 'Running', 'Queued', 'Disabled', 'Unknown')) {
            throw "W32Time backup has an unexpected state for task $($name.Value)"
        }
        if ($state.Value -ne 'Disabled') { $enable += $name.Value }
    }
    return @{
        Type               = $type
        StartType          = $startType
        NtpServer          = $ntpServer
        UtilizeSslTimeData = $seeding
        EnableTasks        = $enable
    }
}
