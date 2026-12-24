# server-smoke.ps1 copies this into its private work directory and runs the copy there as SYSTEM,
# beside the system-arguments.json it reads.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$job = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'system-arguments.json') -Raw | ConvertFrom-Json
[Security.Principal.WindowsIdentity]::GetCurrent().User.Value | Set-Content -LiteralPath $job.output
& $job.exe check-config --config $job.config 2>&1 | Out-File -LiteralPath $job.output -Append
$code = $LASTEXITCODE
if ($code -eq 0) {
    # Listing snapshots proves SYSTEM can decrypt the repository and reach it.
    & $job.exe snapshots --config $job.config 2>&1 | Out-File -LiteralPath $job.output -Append
    $code = $LASTEXITCODE
}
$code | Set-Content -LiteralPath $job.result
exit $code
