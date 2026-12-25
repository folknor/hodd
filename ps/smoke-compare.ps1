# Shared by the disposable Windows runner and the production smoke script.
function Set-SmokeAclProbe([string]$Path) {
    $acl = Get-Acl -LiteralPath $Path
    $sidType = [Security.Principal.SecurityIdentifier]
    $administrators = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        $owner = if ($acl.GetOwner($sidType) -eq $administrators) { $identity.User } else { $administrators }
        $group = if ($acl.GetGroup($sidType) -eq $administrators) {
            [Security.Principal.SecurityIdentifier]::new('S-1-5-11')
        } else { $administrators }
        $acl.SetOwner($owner)
        $acl.SetGroup($group)
    } finally {
        $identity.Dispose()
    }
    $acl.SetAccessRuleProtection($true, $true)
    $guests = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-546')
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($guests, 'WriteData', 'Deny'))
    Set-Acl -LiteralPath $Path -AclObject $acl
    $actual = Get-Acl -LiteralPath $Path
    if ($actual.GetOwner($sidType) -ne $owner -or $actual.GetGroup($sidType) -ne $group -or
        -not $actual.AreAccessRulesProtected) {
        throw "Could not set the ACL probe on $Path"
    }
}

function New-SmokeRestoreTarget([string]$Path, [string]$AclProbe) {
    $null = New-Item -ItemType Directory $Path
    $acl = Get-Acl -LiteralPath $Path
    $guests = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-546')
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        $guests, 'Delete', 'ContainerInherit, ObjectInherit', 'InheritOnly', 'Deny'))
    Set-Acl -LiteralPath $Path -AclObject $acl
    if ($AclProbe) {
        # Measure what the restore token and the new parent would supply on their own.
        $control = Join-Path $Path 'acl-control'
        $null = New-Item -ItemType Directory $control
        try {
            $default = Get-Acl -LiteralPath $control
            $expected = Get-Acl -LiteralPath $AclProbe
            $sidType = [Security.Principal.SecurityIdentifier]
            $inherited = $default.GetAccessRules($false, $true, $sidType) | Where-Object {
                $_.IdentityReference -eq $guests -and $_.AccessControlType -eq 'Deny' -and
                    ($_.FileSystemRights -band [Security.AccessControl.FileSystemRights]::Delete)
            }
            if ($default.GetOwner($sidType) -eq $expected.GetOwner($sidType) -or
                $default.GetGroup($sidType) -eq $expected.GetGroup($sidType) -or
                -not $expected.AreAccessRulesProtected -or -not $inherited) {
                throw "Restore defaults do not distinguish owner, group and DACL for $AclProbe"
            }
        } finally {
            Remove-Item -LiteralPath $control
        }
    }
}

function Compare-SmokeTree {
    param([string]$Source, [string]$Restored, [switch]$Contents, [switch]$Acl, [switch]$Links)

    $sourceRoot = Get-Item -LiteralPath $Source -Force -ErrorAction Stop
    $restoredRoot = Get-Item -LiteralPath $Restored -Force -ErrorAction Stop
    if (-not $sourceRoot.PSIsContainer -or -not $restoredRoot.PSIsContainer) {
        throw 'Both comparison roots must be directories'
    }

    $originals = @($sourceRoot) + @(Get-ChildItem -LiteralPath $Source -Force -Recurse)
    $copies = @($restoredRoot) + @(Get-ChildItem -LiteralPath $Restored -Force -Recurse)
    if ($originals.Count -ne $copies.Count) {
        throw "Tree entry counts differ - source $($originals.Count), restore $($copies.Count)"
    }
    foreach ($original in $originals) {
        $relative = [IO.Path]::GetRelativePath($sourceRoot.FullName, $original.FullName)
        $copy = Get-Item -LiteralPath (Join-Path $restoredRoot.FullName $relative) -Force -ErrorAction Stop
        $originalLink = $original.Attributes -band [IO.FileAttributes]::ReparsePoint
        $copyLink = $copy.Attributes -band [IO.FileAttributes]::ReparsePoint
        if ($originalLink -or $copyLink) {
            # Stock restic can restore a junction as a directory symbolic link.
            if (-not $Links -or -not $originalLink -or -not $copyLink -or
                $copy.PSIsContainer -ne $original.PSIsContainer -or
                -not $original.LinkTarget -or $original.LinkTarget -cne $copy.LinkTarget) {
                throw "Unexpected reparse point or link target at $relative"
            }
            continue
        }
        if ($copy.PSIsContainer -ne $original.PSIsContainer) { throw "Node type differs at $relative" }
        if ($Contents -and -not $original.PSIsContainer) {
            if ((Get-FileHash -LiteralPath $original.FullName).Hash -ne
                (Get-FileHash -LiteralPath $copy.FullName).Hash) { throw "Content differs at $relative" }
        }
        if ($Acl) {
            $sections = [Security.AccessControl.AccessControlSections]'Owner, Group, Access'
            $a = (Get-Acl -LiteralPath $original.FullName).GetSecurityDescriptorSddlForm($sections)
            $b = (Get-Acl -LiteralPath $copy.FullName).GetSecurityDescriptorSddlForm($sections)
            # Restic's restore turns automatic inheritance on, also where it was off. The
            # protected flag and the inherited marks still have to match.
            $a, $b = $a, $b -creplace 'D:(P?)(?:AR)?(?:AI)?', 'D:$1'
            if ($a -cne $b) { throw "Owner, group or DACL differs at $relative - source $a, restore $b" }
        }
    }
    Write-Host "Compared $($originals.Count) entries from $Source"
}
