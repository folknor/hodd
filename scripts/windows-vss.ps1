#Requires -Version 7.2
#Requires -RunAsAdministrator
param([Parameter(Mandatory)][string]$LogDirectory)

$ErrorActionPreference = 'Stop'
$logs = (New-Item -Force -ItemType Directory $LogDirectory).FullName
$testArguments = @('--ignored', '--test-threads=1', '--nocapture')

if ([string]::IsNullOrWhiteSpace($env:HODD_VSS_MOUNT_FIXTURE)) {
    # The hosted runner rejected the nested VHDX fixture with VSS_E_NESTED_VOLUME_LIMIT.
    $testArguments += @('--skip', 'two_hop_mount_resolves_to_child_shadow')
    Write-Host 'SKIP two_hop_mount_resolves_to_child_shadow - set HODD_VSS_MOUNT_FIXTURE on a host with a supported fixture'
}

& cargo test --locked -p hodd-vss --test windows --features fault-injection -- @testArguments 2>&1 |
    Tee-Object -FilePath (Join-Path $logs 'vss-fault-injection.txt')
$testExit = $LASTEXITCODE
if ($testExit -ne 0) {
    Write-Host "FAIL VSS integration suite - cargo exited $testExit"
    exit $testExit
}
Write-Host 'PASS selected VSS integration tests'
