# Embedded by hodd. The parent owns the snapshot for capture and one-shot imaging.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Invoke-Tool($Tool, [string[]]$Arguments) {
    & "$env:SystemRoot\System32\$Tool.exe" @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Tool failed with exit code $LASTEXITCODE" }
}

function Get-Exclusions($Patterns, $Profiles) {
    # Keep DISM's standard exclusions when supplying our own WimScript.ini.
    '[ExclusionList]'
    '\$ntfs.log'
    '\hiberfil.sys'
    '\pagefile.sys'
    '\swapfile.sys'
    '\System Volume Information'
    '\RECYCLER'
    '\Windows\CSC'
    '\$Recycle.Bin'
    foreach ($profile in $Profiles) {
        if ($profile -match '[\p{C}]') { throw 'Unsupported profile name' }
        "\Users\$profile\OneDrive*"
    }
    '*.pst'
    '*.ost'
    foreach ($pattern in $Patterns) {
        if ($pattern -isnot [string] -or $pattern -notmatch '[^\\\s]' -or
            $pattern -match '[\p{C}\[\]";:/]|^\s|\s$|\\\\|(^|\\)\.{1,2}(\\|$)' -or
            ($pattern[0] -ne '\' -and $pattern -match '[*?].*\\')) {
            throw "Invalid DISM exclusion: $pattern"
        }
        $pattern
    }
}

function New-Layout($Path, $SizeMiB) {
    # One DiskPart session with no physical disk selection and no 'noerr'.
    # Every command depends on focus established by the preceding command.
    # DiskPart's script reader depends on the host code page. Never let
    # a lossy conversion redirect a command to another directory.
    if ($Path -match '[^ -~]|["\[\]]') { throw 'Unsupported character in image path (use an ASCII directory)' }
    "create vdisk file=`"$Path`" maximum=$SizeMiB type=expandable"
    "select vdisk file=`"$Path`""
    'attach vdisk'
    'convert gpt'
    'create partition efi size=300'
    'format quick fs=fat32 label=System'
    'assign'
    'create partition msr size=16'
    'create partition primary'
    'format quick fs=ntfs label=Windows'
    'assign'
}

function Get-ImageDrives($Path) {
    $disk = Get-DiskImage -ImagePath $Path | Get-Disk
    if (@($disk).Count -ne 1 -or $disk.IsBoot -or $disk.IsSystem -or $disk.PartitionStyle -ne 'GPT') {
        throw "Expected one attached GPT data disk for $Path"
    }
    foreach ($type in '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}', '{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}') {
        $part = $disk | Get-Partition | Where-Object GptType -EQ $type
        if (@($part).Count -ne 1 -or $part.DriveLetter -notmatch '^[A-BD-Z]$' -or
            (Get-Partition -DriveLetter $part.DriveLetter).DiskNumber -ne $disk.Number) {
            throw "Missing or unexpected partition for $Path ($type)"
        }
        "$($part.DriveLetter):"
    }
}

function Install-Image($Path, $Wim) {
    $efi, $os = Get-ImageDrives $Path
    Invoke-Tool dism @('/Apply-Image', "/ImageFile:$Wim", '/Index:1', "/ApplyDir:$os\", '/CheckIntegrity', '/EA')

    # The new GPT partition has a different identity. Let mount manager
    # assign C: afresh on first boot. Only edit the applied SYSTEM hive.
    $hive = "HKLM\Hodd_$([guid]::NewGuid().ToString('N'))"
    Invoke-Tool reg @('load', $hive, "$os\Windows\System32\config\SYSTEM")
    try {
        Invoke-Tool reg @('delete', "$hive\MountedDevices", '/va', '/f')
    } finally {
        Invoke-Tool reg @('unload', $hive)
    }
    Invoke-Tool bcdboot @("$os\Windows", '/s', $efi, '/f', 'UEFI')
    foreach ($file in "$efi\EFI\Microsoft\Boot\BCD", "$efi\EFI\Boot\bootx64.efi", "$os\Windows\System32\winload.efi") {
        if (![IO.File]::Exists($file)) { throw "Missing boot file: $file" }
    }
}

function Get-BuildSizeMiB($SizeGiB) {
    if ($SizeGiB -notmatch '^[1-9][0-9]{0,4}\z' -or [int]$SizeGiB -gt 65536) {
        throw 'Expected a VHDX size from 1 to 65536 GiB'
    }
    [int]$SizeGiB * 1024
}

function Export-Image($Mode, $Destination) {
    if (!$IsWindows -or $PSVersionTable.PSVersion -lt [version]'7.2' -or
        [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
        throw 'Expected x64 Windows and PowerShell 7.2+'
    }
    if ($Mode -notin 'image', 'capture', 'build') { throw 'Expected image, capture or build' }
    if ($Destination -match '[\p{C}"\[\]]' -or (Test-Path -LiteralPath $Destination)) {
        throw "Expected a new image path: $Destination"
    }
    $shadow = $patterns = $size = $wimInput = $null
    if ($Mode -ne 'build') {
        $shadow = $env:HODD_IMAGE_SHADOW
        if ($env:SystemRoot -ne 'C:\Windows' -or $env:SystemDrive -ne 'C:' -or
            $shadow -notmatch '^\\\\\?\\GLOBALROOT\\Device\\HarddiskVolumeShadowCopy[0-9]+\\\z') {
            throw 'Expected Windows on C:\Windows and a VSS device root'
        }
        $patterns = ConvertFrom-Json -NoEnumerate -InputObject $env:HODD_IMAGE_EXCLUDES
    }
    $parent = [IO.Path]::GetDirectoryName($Destination)
    $uncWim = '^\\\\(?!\.\.?\\)[^\\?:]+\\[^\\:]+\\[^:]+\.wim\z'
    if ($Mode -eq 'capture') {
        if ($Destination -notmatch $uncWim) { throw 'Expected a UNC .wim destination' }
        # Create the shadow link on the source server, never on the file share.
        $parent = $env:ProgramData
    } else {
        if ($Destination -notmatch '^[a-z]:\\.+\.vhdx\z') { throw 'Expected a local .vhdx destination' }
        if ($Mode -eq 'build') {
            $wimInput = $env:HODD_IMAGE_INPUT
            if (($wimInput -notmatch $uncWim -and $wimInput -notmatch '^[a-z]:\\.+\.wim\z') -or
                ![IO.File]::Exists($wimInput)) {
                throw 'Expected an existing .wim file'
            }
            $size = Get-BuildSizeMiB $env:HODD_IMAGE_SIZE_GIB
        } else {
            $size = [math]::Ceiling((Get-Volume -DriveLetter C).Size / 1MB) + 1024
        }
    }
    $work = Join-Path $parent ".hodd-$([guid]::NewGuid())"
    Write-Image $mode $shadow $Destination $patterns $size $work $wimInput
}

function New-CaptureScratch($Path) {
    # ProgramData can be readable by other users. Restrict access to the
    # link and exclusion list at creation time.
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($id in 'S-1-5-18', 'S-1-5-32-544') {
        $sid = [Security.Principal.SecurityIdentifier]::new($id)
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $sid, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow'))
    }
    [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($Path), $acl)
}

function Save-Wim($Shadow, $Patterns, $Work, $Wim) {
    $link = Join-Path $Work 'source'
    $ini = Join-Path $Work 'WimScript.ini'
    [IO.Directory]::CreateSymbolicLink($link, $Shadow) | Out-Null
    try {
        $profiles = [IO.Directory]::GetDirectories((Join-Path $link 'Users')) |
            ForEach-Object { [IO.Path]::GetFileName($_) }
        $exclusions = Get-Exclusions $Patterns $profiles
        [IO.File]::WriteAllLines($ini, $exclusions, [Text.Encoding]::Unicode)
        Invoke-Tool dism @('/Capture-Image', "/ImageFile:$Wim", "/CaptureDir:$link\", '/Name:hodd',
            "/ConfigFile:$ini", '/Compress:fast', '/CheckIntegrity', '/EA')
    } finally {
        [IO.Directory]::Delete($link)
    }
}

function Write-Image($Mode, $Shadow, $Destination, $Patterns, $Size, $Work, $WimInput) {
    $layout = Join-Path $Work 'layout.txt'
    $disk = Join-Path $Work 'image.vhdx'
    $scratch = @()
    if ($Mode -eq 'capture') {
        New-CaptureScratch $Work
    } else {
        New-Item -ItemType Directory -Path $Work | Out-Null
    }
    try {
        if ($Mode -ne 'capture') {
            $scratch += $disk, $layout
            [IO.File]::WriteAllLines($layout, (New-Layout $disk $Size), [Text.Encoding]::ASCII)
        }
        $wim = $WimInput
        if ($Mode -ne 'build') {
            # Stage beside the destination for publication without overwriting.
            # A helper's input WIM never belongs to the scratch set.
            $wim = if ($Mode -eq 'capture') {
                Join-Path ([IO.Path]::GetDirectoryName($Destination)) ".hodd-$([guid]::NewGuid()).wim"
            } else {
                Join-Path $Work 'capture.wim'
            }
            $scratch += $wim, (Join-Path $Work 'WimScript.ini')
            Save-Wim $Shadow $Patterns $Work $wim
            if ($Mode -eq 'capture') {
                [IO.File]::Move($wim, $Destination)
                return
            }
        }
        try {
            Invoke-Tool diskpart @('/s', $layout)
            Install-Image $disk $wim
        } finally {
            if ([IO.File]::Exists($disk) -and (Get-DiskImage -ImagePath $disk).Attached) {
                Dismount-DiskImage -ImagePath $disk | Out-Null
            }
        }
        [IO.File]::Move($disk, $Destination)
    } finally {
        # Never recursively traverse the shadow link, even on a cleanup error.
        foreach ($file in $scratch) {
            try { [IO.File]::Delete($file) } catch { Write-Warning "$_" }
        }
        try { [IO.Directory]::Delete($Work) } catch { Write-Warning "$_" }
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    Export-Image $env:HODD_IMAGE_MODE $env:HODD_IMAGE_OUTPUT
}
