#Requires -Version 7.2
#Requires -RunAsAdministrator
param([Parameter(Mandatory)][string]$LogDirectory)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1
$PSNativeCommandUseErrorActionPreference = $false
Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1') -Force
Import-Module (Join-Path $PSScriptRoot '../ps/HoddSmoke.psm1') -Force
$logs = (New-Item -Force -ItemType Directory $LogDirectory).FullName
$testArguments = @('--ignored', '--test-threads=1', '--nocapture')

function Save-ResticWindowsTree {
    $name = "restic-capture-$([guid]::NewGuid())"
    $scratch = (New-Item -ItemType Directory (Join-Path $logs $name)).FullName
    # The capture records the source's attributes, so take it from the system drive, which
    # the workflow requires to be NTFS. The log directory's volume may not be.
    $source = Join-Path $env:SystemDrive "\hodd-$name"
    try {
        $restic = Get-ReleaseTool 'restic' (Join-Path $scratch 'restic')
        $versionText = Invoke-Native $restic @('version')

        $null = New-Item -ItemType Directory $source
        $null = New-Item -ItemType Directory (Join-Path $source 'Shares')
        Set-Content -LiteralPath (Join-Path $source 'report.txt') -Value 'Windows tree fixture'
        New-Item -ItemType File (Join-Path $source 'plain.txt') | Out-Null
        $password = Join-Path $scratch 'password.txt'
        Set-Content -LiteralPath $password -Value ([guid]::NewGuid().ToString())
        $repoArgs = @('--repo', (Join-Path $scratch 'repo'), '--password-file', $password)
        Invoke-Native $restic ($repoArgs + 'init') | Out-Host
        $events = @(Invoke-Native $restic ($repoArgs + @('backup', '--json', $source)))
        $snapshot = ($events | ForEach-Object { $_ | ConvertFrom-Json } |
            Where-Object message_type -eq 'summary').snapshot_id
        if (-not $snapshot) { throw 'Missing restic fixture snapshot ID' }
        $relative = ConvertTo-ResticPath $source

        # Copy native stdout as bytes so PowerShell does not rewrite the JSON or its newline.
        $start = [System.Diagnostics.ProcessStartInfo]::new($restic)
        $start.UseShellExecute = $false
        $start.RedirectStandardOutput = $true
        foreach ($argument in ($repoArgs + @('cat', 'tree', "${snapshot}:$relative"))) {
            $start.ArgumentList.Add($argument)
        }
        $capture = Join-Path $scratch 'restic-windows-tree.json'
        $file = [System.IO.File]::Create($capture)
        try {
            $process = [System.Diagnostics.Process]::Start($start)
            try {
                $process.StandardOutput.BaseStream.CopyTo($file)
                $process.WaitForExit()
                if ($process.ExitCode -ne 0) { throw "restic cat tree exited $($process.ExitCode)" }
            } finally {
                $process.Dispose()
            }
        } finally {
            $file.Dispose()
        }

        $names = (Get-Content -Raw -LiteralPath $capture | ConvertFrom-Json).nodes.name
        if (Compare-Object @('Shares', 'plain.txt', 'report.txt') @($names)) {
            throw "Unexpected restic fixture nodes: $($names -join ', ')"
        }
        Move-Item -Force -LiteralPath $capture -Destination $logs
        Set-Content -LiteralPath (Join-Path $logs 'restic-windows-tree-version.txt') -Value $versionText
    } finally {
        if (Test-Path -LiteralPath $source) { Remove-Item -LiteralPath $source -Recurse -Force }
        Remove-Item -LiteralPath $scratch -Recurse -Force
    }
}

Invoke-TestCase 'stock restic Windows tree capture' { Save-ResticWindowsTree }

$hasMountFixture = -not [string]::IsNullOrWhiteSpace($env:HODD_VSS_MOUNT_FIXTURE)
if (-not $hasMountFixture) {
    # The hosted runner rejected the nested VHDX fixture with VSS_E_NESTED_VOLUME_LIMIT.
    $testArguments += @('--skip', 'two_hop_mount_resolves_to_child_shadow')
    Write-Host 'SKIP two_hop_mount_resolves_to_child_shadow - set HODD_VSS_MOUNT_FIXTURE on a host with a supported fixture'
    Write-Host 'SKIP shadow_walk_crosses_two_volume_mounts - set HODD_VSS_MOUNT_FIXTURE on a host with a supported fixture'
}

Invoke-TestCase 'selected VSS integration tests' {
    Invoke-Native 'cargo' (@('test', '--locked', '-p', 'hodd-vss', '--test', 'windows', '--features',
        'fault-injection', '--') + $testArguments) -Log (Join-Path $logs 'vss-fault-injection.txt')
}

# The ignored library tests need the same elevated host. Unfiltered, so a renamed test still runs.
Invoke-TestCase 'VSS library tests' {
    Invoke-Native 'cargo' @('test', '--locked', '-p', 'hodd-vss', '--lib', '--features', 'fault-injection',
        '--', '--ignored', '--test-threads=1', '--nocapture') -Log (Join-Path $logs 'vss-library.txt')
}

if ($hasMountFixture) {
    Invoke-TestCase 'VSS shadow walk' {
        Invoke-Native 'cargo' (@('test', '--locked', '-p', 'hodd-source', '--test', 'walk_windows', '--',
            'shadow_walk_crosses_two_volume_mounts', '--exact') + $testArguments) `
            -Log (Join-Path $logs 'vss-shadow-walk.txt')
    }
}
if (Get-TestFailureCount) { exit 1 }
