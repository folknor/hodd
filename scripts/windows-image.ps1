#Requires -Version 7.2
#Requires -RunAsAdministrator
# Exercise real DISM against a disposable tree standing in for the VSS root.
# Use a local destination so this check needs neither an SMB server nor a VM disk.
. "$PSScriptRoot/../crates/hodd/src/image.ps1"

$root = Join-Path "$env:SystemDrive\" "hodd-image-test-$([guid]::NewGuid())"
$source = Join-Path $root 'source'
$stage = Join-Path $root 'scratch'
$wim = Join-Path $root 'test image.wim'
$target = Join-Path $root 'applied'
$omit = @(
    'Users\Test Profile\OneDrive\sync.txt',
    'Users\Test Profile\OneDrive - Team\sync.txt',
    'Nested\Custom\OneDrive - Other\sync.txt',
    'Mail\Folder\archive.PST',
    'Mail\cache.ost',
    'Data\skip.bak'
)
$keep = @(
    'Users\Test Profile\Documents\keep.txt',
    'Applications\OneDriveSetup.exe',
    'Data\keep.txt'
)

New-Item -Type Directory $root | Out-Null
try {
    foreach ($relative in $omit + $keep) {
        $file = Join-Path $source $relative
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($file)) | Out-Null
        [IO.File]::WriteAllText($file, $relative)
    }
    Write-Image capture $source $wim @('*.bak', '\Nested\Custom\OneDrive*') $null $stage $null
    if (Test-Path -LiteralPath $stage) { throw 'Capture scratch survived publication' }
    New-Item -Type Directory $target | Out-Null
    Invoke-Tool dism @('/Apply-Image', "/ImageFile:$wim", '/Index:1', "/ApplyDir:$target", '/CheckIntegrity', '/EA')
    foreach ($relative in $omit) {
        if (Test-Path -LiteralPath (Join-Path $target $relative)) { throw "Unexpected file $relative" }
    }
    foreach ($relative in $keep) {
        if ([IO.File]::ReadAllText((Join-Path $target $relative)) -cne $relative) {
            throw "Content mismatch for $relative"
        }
    }
    'PASS DISM fixture capture, exclusions and apply'
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
