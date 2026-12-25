# Permissions as programs without automatic inheritance write them: nothing on disk says that
# the folder's are protected or that the file's are inherited, and the SACL is marked
# auto-inherited. Used by the e2e script and by a test in hodd-source. Needs an elevated process.
function New-UnmarkedAclFixture([string]$Path) {
    if (-not ('HoddRawAcl' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'windows-acl.cs') }
    $file = Join-Path $Path 'file.txt'
    $null = New-Item -ItemType Directory $Path
    Set-Content -LiteralPath $file -Value 'permissions without inheritance marks'

    # Administrators may only modify, so that the folder's entries do not pass for ones inherited
    # from a parent that gives full access. The check at the end tells if they did.
    $sacl = 'S:ARAI(AU;SA;FR;;;BU)'
    $written = [ordered]@{
        $Path = "D:(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;BA)$sacl"
        $file = "D:(A;;FA;;;SY)(A;;0x1301bf;;;BA)$sacl"
    }
    foreach ($entry in $written.GetEnumerator()) {
        $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($entry.Value)
        $bytes = [byte[]]::new($descriptor.BinaryLength)
        $descriptor.GetBinaryForm($bytes, 0)
        [HoddRawAcl]::Set($entry.Key, $bytes)
    }

    # Without all of this the fixture does not show what it is for.
    $marks = [Security.AccessControl.ControlFlags]
    foreach ($item in $written.Keys) {
        $raw = [Security.AccessControl.RawSecurityDescriptor]::new([HoddRawAcl]::Get($item), 0)
        $flags = $raw.ControlFlags
        if (($flags -band ($marks::DiscretionaryAclAutoInherited -bor $marks::DiscretionaryAclProtected)) -or
            -not ($flags -band $marks::SystemAclAutoInherited) -or
            @($raw.DiscretionaryAcl | Where-Object IsInherited)) {
            throw "Unexpected permissions on disk for $item - $flags"
        }
    }
    $folderSddl = (Get-Acl -LiteralPath $Path).GetSecurityDescriptorSddlForm('Access')
    $fileSddl = (Get-Acl -LiteralPath $file).GetSecurityDescriptorSddlForm('Access')
    if ($folderSddl -notmatch '^D:P' -or $folderSddl -match ';[A-Z]*ID[A-Z]*;' -or
        $fileSddl -match '^D:P' -or [regex]::Matches($fileSddl, '\(A;ID;').Count -ne 2) {
        throw "Windows did not work out the inheritance - folder $folderSddl, file $fileSddl"
    }
}
