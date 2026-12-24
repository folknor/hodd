# Run with pwsh. No administrator privileges or Windows imaging tools needed
# on Linux. Windows needs permission to create a directory symbolic link.
. "$PSScriptRoot/../crates/hodd/src/image.ps1"

function Assert($Condition, $Message) {
    if (!$Condition) { throw $Message }
}

function Assert-Throws([scriptblock]$Action, $Expected) {
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -match $Expected) { return }
        throw
    }
    throw "Expected failure matching $Expected"
}

foreach ($bad in @('', ' ', '\', '[ExclusionException]', "a`n*.exe", '..\users', 'C:\data', 'a*\b')) {
    Assert-Throws { Get-Exclusions @($bad) @() } 'Invalid DISM'
}
Assert-Throws { New-Layout "disk`nselect disk 0" 100 } 'Unsupported character'

foreach ($bad in @($null, '', '0', '12.1', '65537', '10000MB')) {
    Assert-Throws { Get-BuildSizeMiB $bad } 'Expected a VHDX size'
}
Assert ((Get-BuildSizeMiB '65536') -eq 67108864) 'bad VHDX size'

# Exercise path handling on the host filesystem without requiring Windows ACLs.
if (!$IsWindows) {
    function New-CaptureScratch($Path) { New-Item -Type Directory $Path | Out-Null }
}

$root = Join-Path (Resolve-Path "$PSScriptRoot/..") 'data' 'test-scratch' "image-$([guid]::NewGuid())"
$source = Join-Path $root 'shadow'
$stage = Join-Path $root 'staging'
$outputFile = Join-Path $root 'output.vhdx'
$calls = [Collections.Generic.List[string]]::new()

function Get-DiskImage($ImagePath) {
    Assert ($ImagePath -eq (Join-Path $stage 'image.vhdx')) 'wrong disk queried'
    @{ Attached = $true }
}

function Dismount-DiskImage($ImagePath) {
    Assert ($ImagePath -eq (Join-Path $stage 'image.vhdx')) 'wrong disk detached'
    $calls.Add('detach')
}

function Invoke-Tool($Tool, $Arguments) {
    $calls.Add($Tool)
    if ($Tool -eq 'dism' -and $Arguments[0] -eq '/Apply-Image') {
        Assert ($Arguments -contains '/ApplyDir:W:\') 'wrong apply target'
    } elseif ($Tool -eq 'dism') {
        $config = [IO.File]::ReadAllLines((Join-Path $stage 'WimScript.ini'))
        foreach ($item in '[ExclusionList]', '\Users\Pat Doe\OneDrive*', '\Users\Lee\OneDrive*',
            '*.ost', '*.pst', '\Custom\Nested\OneDrive*', '*.bak', '\pagefile.sys') {
            Assert ($config -contains $item) "missing exclusion $item"
        }
        Assert ($config -notcontains 'OneDrive*') 'would omit OneDriveSetup.exe'
        Assert ($Arguments -contains "/CaptureDir:$(Join-Path $stage 'source')\") 'wrong capture root'
        $target = ($Arguments -match '^/ImageFile:')[0].Substring('/ImageFile:'.Length)
        if ($Mode -eq 'capture') {
            Assert ([IO.Path]::GetDirectoryName($target) -eq $share) 'WIM written on source'
            Assert ($target -ne $remote) 'capture wrote final path directly'
            Assert (!(Test-Path (Join-Path $stage 'layout.txt'))) 'unexpected disk layout'
            if ($failure -eq 'race') { [IO.File]::WriteAllText($remote, 'original') }
        } else {
            Assert ($target -eq (Join-Path $stage 'capture.wim')) 'wrong local WIM'
        }
        [IO.File]::WriteAllText($target, 'temporary')
    } elseif ($Tool -eq 'diskpart') {
        $commands = [IO.File]::ReadAllLines($Arguments[1])
        Assert ($commands[0] -eq "create vdisk file=`"$(Join-Path $stage 'image.vhdx')`" maximum=10240 type=expandable") 'wrong target'
        Assert (!($commands -match 'select disk|noerr|clean')) 'unsafe layout'
        [IO.File]::WriteAllText((Join-Path $stage 'image.vhdx'), 'disk')
    } elseif ($Tool -eq 'reg') {
        $calls.Add($Arguments[0])
        Assert ($Arguments[1] -match '^HKLM\\Hodd_') 'host registry target'
        if ($Arguments[0] -eq 'delete' -and $failure -eq 'delete') { throw 'failed delete' }
    } elseif ($Tool -eq 'bcdboot') {
        Assert (($Arguments -join ' ') -eq 'W:\Windows /s S: /f UEFI') 'wrong boot target'
    } else { throw "Unexpected tool $Tool" }
    if ($Tool -eq $failure) { throw "failed $Tool" }
}

function Get-Disk {
    process { [pscustomobject]@{ Number = 9; IsBoot = $false; IsSystem = $false; PartitionStyle = 'GPT' } }
}
function Get-Partition($DriveLetter) {
    process {
        if ($DriveLetter) {
            [pscustomobject]@{ DiskNumber = $owner }
        } else {
            [pscustomobject]@{ GptType = '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}'; DriveLetter = 'S' }
            [pscustomobject]@{ GptType = '{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}'; DriveLetter = 'W' }
        }
    }
}

$owner = 0
$stagedDisk = Join-Path $stage 'image.vhdx'
Assert-Throws { Get-ImageDrives $stagedDisk } 'unexpected partition'
$owner = 9

# Exercise registry cleanup on the actual Install-Image path before mocking it.
$failure = 'delete'
Assert-Throws { Install-Image $stagedDisk wim } 'failed delete'
Assert (($calls -join ' ') -eq 'dism reg load reg delete reg unload') 'hive left loaded'
$calls.Clear()
$failure = 'bcdboot'
Assert-Throws { Install-Image $stagedDisk wim } 'failed bcdboot'
Assert (($calls -join ' ') -eq 'dism reg load reg delete reg unload bcdboot') 'bad boot setup sequence'
try {
    New-Item -Type Directory -Path "$source/Users/Pat Doe", "$source/Users/Lee" | Out-Null
    $patterns = @('*.bak', '\Custom\Nested\OneDrive*')
    $expectedWim = Join-Path $stage 'capture.wim'
    foreach ($failure in 'dism', 'diskpart', 'install', 'race', 'success') {
        $calls.Clear()
        function Install-Image($Path, $Wim) {
            $calls.Add('install')
            Assert ($Wim -eq $expectedWim) 'wrong WIM passed to install'
            if ($failure -eq 'install') { throw 'failed install' }
            if ($failure -eq 'race') { [IO.File]::WriteAllText($outputFile, 'original') }
        }
        $run = { Write-Image image $source $outputFile $patterns 10240 $stage $null }
        if ($failure -eq 'success') {
            & $run
            Assert ([IO.File]::ReadAllText($outputFile) -eq 'disk') 'publish failed'
        } elseif ($failure -eq 'race') {
            Assert-Throws $run 'Move'
            Assert ([IO.File]::ReadAllText($outputFile) -eq 'original') 'output overwritten'
            [IO.File]::Delete($outputFile)
        } else {
            Assert-Throws $run "failed $failure"
            Assert (!(Test-Path $outputFile)) 'partial output published'
        }
        Assert ((Test-Path "$source/Users/Lee") -and !(Test-Path $stage)) 'bad cleanup'
        Assert (($calls -contains 'detach') -eq ($failure -ne 'dism')) 'bad detach'
    }

    $share = (New-Item -Type Directory (Join-Path $root 'protected share')).FullName
    $remote = Join-Path $share 'server.wim'
    foreach ($failure in 'dism', 'race', 'success') {
        $calls.Clear()
        $run = { Write-Image capture $source $remote $patterns $null $stage $null }
        if ($failure -eq 'success') {
            & $run
            Assert ([IO.File]::ReadAllText($remote) -eq 'temporary') 'WIM not published'
        } elseif ($failure -eq 'race') {
            Assert-Throws $run 'Move'
            Assert ([IO.File]::ReadAllText($remote) -eq 'original') 'WIM overwritten'
            [IO.File]::Delete($remote)
        } else {
            Assert-Throws $run 'failed dism'
            Assert (!(Test-Path $remote)) 'partial WIM published'
        }
        Assert (($calls -join ' ') -eq 'dism') 'unexpected disk work on source'
        Assert (!(Test-Path $stage) -and !(Get-ChildItem -Force $share -Filter '.hodd-*')) 'capture cleanup'
    }

    $expectedWim = $remote
    $built = Join-Path $root 'built.vhdx'
    foreach ($failure in 'diskpart', 'install', 'success') {
        $calls.Clear()
        $run = { Write-Image build $null $built $null (Get-BuildSizeMiB '10') $stage $remote }
        if ($failure -eq 'success') {
            & $run
            Assert ([IO.File]::ReadAllText($built) -eq 'disk') 'helper publish failed'
        } else {
            Assert-Throws $run "failed $failure"
            Assert (!(Test-Path $built)) 'partial helper disk published'
        }
        Assert (($calls -notcontains 'dism') -and ($calls -contains 'detach')) 'helper recaptured or did not detach'
        Assert (!(Test-Path $stage) -and [IO.File]::ReadAllText($remote) -eq 'temporary') 'helper damaged input'
    }
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
'Image backend tests passed'
