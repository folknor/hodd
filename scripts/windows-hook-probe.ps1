# The hook that windows-lifecycle.ps1 configures, from a copy in its fixture. The first argument
# picks what it does; it reports through files in the directory hodd starts it in.
$ErrorActionPreference = 'Stop'
if ($args[0] -eq 'argv') {
    $result = @{
        argv = @($args | Select-Object -Skip 1)
        raw = [Environment]::CommandLine
        cwd = (Get-Location).Path
        phase = $env:HODD_PHASE
        run = $env:HODD_RUN_ID
        inherited = $env:HODD_TEST_PRIVATE
        systemRoot = $env:SystemRoot
        eof = ([Console]::In.Read() -eq -1)
    }
    $result | ConvertTo-Json -Compress | Set-Content -LiteralPath probe.json
    [Console]::Out.WriteLine('hook stdout sentinel')
    [Console]::Error.WriteLine('hook stderr sentinel')
} elseif ($args[0] -eq 'cleanup') {
    "$PID,$env:HODD_RESULT" | Set-Content -LiteralPath cleanup-ready.tmp
    Move-Item -LiteralPath cleanup-ready.tmp -Destination cleanup-ready
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while (-not (Test-Path -LiteralPath cleanup-release)) {
        if ($timer.Elapsed.TotalSeconds -ge 30) { throw 'Cleanup test gate was never released' }
        Start-Sleep -Milliseconds 30
    }
    Set-Content -LiteralPath cleanup-done -Value $env:HODD_RESULT
} else {
    $child = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') -PassThru -ArgumentList @(
        '-NoProfile', '-NonInteractive', '-Command', 'Start-Sleep -Seconds 120'
    )
    "$PID,$($child.Id)" | Set-Content -LiteralPath ready.tmp
    Move-Item -LiteralPath ready.tmp -Destination ready
    if ($args[0] -eq 'wait') { Start-Sleep -Seconds 120 }
}
