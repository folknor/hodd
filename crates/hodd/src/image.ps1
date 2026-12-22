# Embedded by hodd. The parent owns the snapshot for this entire invocation.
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

function Export-Image($Shadow, $Destination, $Patterns) {
    if (!$IsWindows -or $PSVersionTable.PSVersion -lt [version]'7.2' -or
        $env:SystemRoot -ne 'C:\Windows' -or $env:SystemDrive -ne 'C:' -or
        [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64' -or
        $Shadow -notmatch '^\\\\\?\\GLOBALROOT\\Device\\HarddiskVolumeShadowCopy[0-9]+\\\z') {
        throw 'Expected x64 Windows on C:\Windows, PowerShell 7.2+ and a VSS device root'
    }
    if ($Destination -notmatch '^[a-z]:\\.+\.vhdx\z' -or $Destination -match '[\p{C}"\[\]]' -or
        (Test-Path -LiteralPath $Destination)) {
        throw "Expected a new local .vhdx path: $Destination"
    }
    $size = [math]::Ceiling((Get-Volume -DriveLetter C).Size / 1MB) + 1024
    $work = Join-Path ([IO.Path]::GetDirectoryName($Destination)) ".hodd-$([guid]::NewGuid())"
    Write-Image $Shadow $Destination $Patterns $size $work
}

function Write-Image($Shadow, $Destination, $Patterns, $Size, $Work) {
    $link = Join-Path $work 'source'
    $ini = Join-Path $work 'WimScript.ini'
    $wim = Join-Path $work 'capture.wim'
    $layout = Join-Path $work 'layout.txt'
    $disk = Join-Path $work 'image.vhdx'
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        [IO.File]::WriteAllLines($layout, (New-Layout $disk $size), [Text.Encoding]::ASCII)
        [IO.Directory]::CreateSymbolicLink($link, $Shadow) | Out-Null
        try {
            $profiles = [IO.Directory]::GetDirectories((Join-Path $link 'Users')) |
                ForEach-Object { [IO.Path]::GetFileName($_) }
            $exclusions = Get-Exclusions $Patterns $profiles
            [IO.File]::WriteAllLines($ini, $exclusions, [Text.Encoding]::Unicode)
            Invoke-Tool dism @('/Capture-Image', "/ImageFile:$wim", "/CaptureDir:$link\", '/Name:hodd',
                "/ConfigFile:$ini", '/Compress:fast', '/CheckIntegrity', '/EA')
        } finally {
            [IO.Directory]::Delete($link)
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
        foreach ($file in $disk, $layout, $wim, $ini) {
            try { [IO.File]::Delete($file) } catch { Write-Warning "$_" }
        }
        try { [IO.Directory]::Delete($work) } catch { Write-Warning "$_" }
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    Export-Image $env:HODD_IMAGE_SHADOW $env:HODD_IMAGE_OUTPUT (ConvertFrom-Json -NoEnumerate $env:HODD_IMAGE_EXCLUDES)
}
