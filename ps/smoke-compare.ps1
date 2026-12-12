# Shared by the disposable Windows runner and the production smoke script.
function Compare-SmokeTree {
    param([string]$Source, [string]$Restored, [switch]$Contents, [switch]$Acl)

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
        if ($copy.PSIsContainer -ne $original.PSIsContainer) { throw "Node type differs at $relative" }
        if (($original.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            ($copy.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Fixture contains a reparse point at $relative"
        }
        if ($Contents -and -not $original.PSIsContainer) {
            if ((Get-FileHash -LiteralPath $original.FullName).Hash -ne
                (Get-FileHash -LiteralPath $copy.FullName).Hash) { throw "Content differs at $relative" }
        }
        if ($Acl) {
            $sections = [Security.AccessControl.AccessControlSections]'Owner, Group, Access'
            $a = (Get-Acl -LiteralPath $original.FullName).GetSecurityDescriptorSddlForm($sections)
            $b = (Get-Acl -LiteralPath $copy.FullName).GetSecurityDescriptorSddlForm($sections)
            if ($a -cne $b) { throw "Owner, group or DACL differs at $relative - source $a, restore $b" }
        }
    }
    Write-Host "Compared $($originals.Count) entries from $Source"
}
