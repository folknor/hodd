# What server-smoke.ps1 needs beside itself on a server, shared with the Windows test scripts in
# scripts/. Import it with -Force and without -Scope: a session that ran an older copy then gets
# this one, and an import the operator made by hand stays available after a script has run.
Set-StrictMode -Version 3
# A module does not inherit these from the script that imports it.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

# hodd's own account of a config: effective values and every path in the state directory. Read it
# by field. No script spells a state file name or parses the TOML.
function Get-HoddConfigFacts([Parameter(Mandatory)][string]$Exe, [Parameter(Mandatory)][string]$Configuration) {
    $text = & $Exe check-config --config $Configuration --json
    if ($LASTEXITCODE -ne 0) { throw "hodd check-config --json exited $LASTEXITCODE for $Configuration" }
    ($text -join "`n") | ConvertFrom-Json
}

# The part of $Path that restic keeps, as drive letter and rest. Restic names other kinds of path
# differently, so they are refused here instead of being mapped to a path that no snapshot has.
function Split-DrivePath([string]$Path) {
    if ($Path -notmatch '^([A-Za-z]):[\\/](.*)$') {
        throw "Expected an absolute path on a drive letter, got '$Path'"
    }
    $Matches[1], $Matches[2].TrimEnd('\', '/')
}

# The path by which stock restic lists what it or hodd backed up from $Path: C:\x\y is /C/x/y.
function ConvertTo-ResticPath([Parameter(Mandatory)][string]$Path) {
    $drive, $rest = Split-DrivePath $Path
    "/$drive/$($rest.Replace('\', '/'))".TrimEnd('/')
}

# Where a stock restic restore to $Target puts $Path: C:\x\y is <target>\C\x\y.
function Get-ResticRestorePath([Parameter(Mandatory)][string]$Target, [Parameter(Mandatory)][string]$Path) {
    $drive, $rest = Split-DrivePath $Path
    $root = Join-Path $Target $drive
    if ($rest) { Join-Path $root $rest } else { $root }
}

# Waits for a demand or timed start of a task to finish and returns its task info. $Finished gets
# the task info and answers with one Boolean whether it belongs to the awaited run. It may throw
# to give up early. LastRunTime alone cannot tell: a demand start that ends quickly does not
# always advance it.
function Wait-HoddTask([Parameter(Mandatory)][string]$TaskName, [Parameter(Mandatory)][string]$TaskPath,
    [Parameter(Mandatory)][timespan]$Timeout, [Parameter(Mandatory)][scriptblock]$Finished) {
    # SCHED_S_TASK_RUNNING and SCHED_S_TASK_HAS_NOT_RUN. Ready can be visible while
    # LastTaskResult still holds one of them.
    $unfinished = 0x41301, 0x41303
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        $info = Get-ScheduledTaskInfo -TaskName $TaskName -TaskPath $TaskPath
        $task = Get-ScheduledTask -TaskName $TaskName -TaskPath $TaskPath
        if ($task.State -eq 'Ready' -and $info.LastTaskResult -notin $unfinished) {
            $answer = @(& $Finished $info)
            if ($answer.Count -ne 1 -or $answer[0] -isnot [bool]) {
                throw "The check of scheduled task $TaskName did not answer with one Boolean"
            }
            if ($answer[0]) { return $info }
        }
        Start-Sleep -Seconds 1
    } while ($timer.Elapsed -lt $Timeout)
    throw 'Scheduled task {0} did not finish the awaited run (state {1}, last result {2}, last run {3:o})' -f
        $TaskName, $task.State, $info.LastTaskResult, $info.LastRunTime
}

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

Export-ModuleMember -Function 'Get-HoddConfigFacts', 'ConvertTo-ResticPath', 'Get-ResticRestorePath',
    'Wait-HoddTask', 'Set-SmokeAclProbe', 'New-SmokeRestoreTarget', 'Compare-SmokeTree'
