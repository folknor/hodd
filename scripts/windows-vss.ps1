#Requires -Version 7.1
#Requires -RunAsAdministrator
param([Parameter(Mandatory)][string]$LogDirectory)

$ErrorActionPreference = 'Stop'
$logs = (New-Item -Force -ItemType Directory $LogDirectory).FullName
$root = (New-Item -ItemType Directory (Join-Path $env:SystemDrive "\hodd-vss-$([guid]::NewGuid())")).FullName
$images = @()
$failed = $false

function Invoke-DiskPart([string[]]$Commands) {
    $file = Join-Path $root 'diskpart.txt'
    $Commands | Set-Content -LiteralPath $file -Encoding ascii
    & diskpart.exe /s $file | Tee-Object -FilePath (Join-Path $logs 'diskpart.txt') -Append | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "diskpart exited $LASTEXITCODE" }
    # DiskPart requires a pause between consecutive script invocations.
    Start-Sleep -Seconds 15
}

try {
    try {
        $mount = (New-Item -ItemType Directory (Join-Path $root 'mount')).FullName
        $fixture = $mount
        foreach ($name in 'v1', 'v2') {
            $mount = (New-Item -ItemType Directory (Join-Path $mount $name)).FullName
            $image = Join-Path $root "$name.vhdx"
            $images = @($image) + $images
            Invoke-DiskPart @(
                "create vdisk file=`"$image`" maximum=1024 type=expandable"
                "select vdisk file=`"$image`""
                'attach vdisk'
                'create partition primary'
                "format fs=ntfs label=$name quick"
                "assign mount=`"$mount`""
            )
        }
        Set-Content -LiteralPath (Join-Path $mount 'probe.txt') -Value 'nested VHDX probe'
        $env:HODD_VSS_MOUNT_FIXTURE = $fixture
        Write-Host 'PASS nested VHDX fixture'
    } catch {
        Write-Host "FAIL nested VHDX fixture - $_"
        $failed = $true
    }

    foreach ($mode in 'default', 'fault-injection') {
        $arguments = @('test', '--locked', '-p', 'hodd-vss', '--test', 'windows')
        if ($mode -eq 'fault-injection') { $arguments += @('--features', $mode) }
        & cargo @arguments -- --ignored --test-threads=1 --nocapture 2>&1 |
            Tee-Object -FilePath (Join-Path $logs "vss-$mode.txt")
        if ($LASTEXITCODE -eq 0) {
            Write-Host "PASS VSS $mode"
        } else {
            Write-Host "FAIL VSS $mode - cargo exited $LASTEXITCODE"
            $failed = $true
        }
    }
} finally {
    foreach ($image in $images) {
        if (Test-Path -LiteralPath $image) {
            try { Invoke-DiskPart @("select vdisk file=`"$image`"", 'detach vdisk') }
            catch { Write-Host "FAIL detach $image - $_"; $failed = $true }
        }
    }
}
if ($failed) { exit 1 }
