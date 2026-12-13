#Requires -Version 7.2
param(
    # The release hodd.exe: repository init and the hook cases, which use no test seam.
    [Parameter(Mandatory)][string]$Exe,
    # The hodd-test driver (test-seams build): only the worker-hang cases need it.
    [Parameter(Mandatory)][string]$DriverExe,
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Logs
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$script:failed = $false
. (Join-Path $PSScriptRoot 'hodd-facts.ps1')
$fixture = Join-Path $Root 'lifecycle'
$repo = Join-Path $fixture 'repo'
$data = Join-Path $fixture 'data'
$null = New-Item -ItemType Directory -Force $data
Set-Content -LiteralPath (Join-Path $data 'probe') -Value 'worker input'
Set-Content -LiteralPath (Join-Path $fixture 'password') -Value 'disposable fixture'
$hook = Join-Path $fixture 'hook probe.ps1'
@'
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
} else {
    $child = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') -PassThru -ArgumentList @(
        '-NoProfile', '-NonInteractive', '-Command', 'Start-Sleep -Seconds 120'
    )
    "$PID,$($child.Id)" | Set-Content -LiteralPath ready.tmp
    Move-Item -LiteralPath ready.tmp -Destination ready
    if ($args[0] -eq 'wait') { Start-Sleep -Seconds 120 }
}
'@ | Set-Content -LiteralPath $hook

Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class HoddTestConsole {
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GenerateConsoleCtrlEvent(uint signal, uint group);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern uint GetConsoleProcessList([Out] uint[] processes, uint count);
}
'@

function Assert-PrivateConsole {
    $attached = [uint[]]::new(32)
    $count = [HoddTestConsole]::GetConsoleProcessList($attached, $attached.Length)
    if ($count -ne 1 -or $attached[0] -ne $PID) {
        throw 'Expected an isolated console containing only the lifecycle harness'
    }
}

function Send-Interrupt {
    if (-not [HoddTestConsole]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)) {
        throw "Could not ignore Ctrl-C in the harness - $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    }
    if (-not [HoddTestConsole]::GenerateConsoleCtrlEvent(0, 0)) {
        throw "Could not send Ctrl-C to the private console - $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    }
}

function Wait-Ready([Diagnostics.Process]$Process, [scriptblock]$Find) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        $found = & $Find
        if ($found) { return $found }
        if ($Process.HasExited) { throw "Supervisor exited $($Process.ExitCode) before readiness" }
        Start-Sleep -Milliseconds 30
    } while ($timer.Elapsed.TotalSeconds -lt 20)
    throw 'Readiness marker did not appear'
}

function Assert-Reaped([int[]]$Ids) {
    foreach ($id in $Ids) {
        $process = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($process -and -not $process.WaitForExit(5000)) { throw "PID $id survived" }
    }
}

function Invoke-LifecycleCase([string]$Name, [scriptblock]$Body) {
    $dir = (New-Item -ItemType Directory (Join-Path $fixture $Name)).FullName
    $cfg = Join-Path $dir 'hodd.toml'
    $caseLogs = (New-Item -ItemType Directory (Join-Path $Logs $Name)).FullName
    $supervisor = $null
    $observed = @()
    $facts = $null
    try {
        . $Body
        Write-Host "PASS $Name"
    } catch {
        $script:failed = $true
        Write-Host "FAIL $Name - $($_ | Out-String)"
    } finally {
        if ($supervisor -and -not $supervisor.HasExited) { $supervisor.Kill(); $supervisor.WaitForExit() }
        foreach ($id in $observed) { Stop-Process -Id $id -Force -ErrorAction SilentlyContinue }
        if ($supervisor) { $supervisor.Dispose() }
        $null = [HoddTestConsole]::SetConsoleCtrlHandler([IntPtr]::Zero, $false)
        Remove-Item Env:HODD_FAKE_WORKER_HANG, Env:HODD_FAKE_WORKER_MARKER -ErrorAction SilentlyContinue
        if ($facts) {
            foreach ($item in $facts.state.status_file, $facts.state.runs) {
                if (Test-Path -LiteralPath $item) { Copy-Item -LiteralPath $item -Destination $caseLogs -Recurse }
            }
        }
    }
}

# Writes a case config and returns hodd's facts for it: the case's state paths come from
# there, never from a file name spelled here.
function Write-FixtureConfig([string]$File, [string]$Runtime, [string]$Extra = '') {
    @"
version = 1
[repository]
url = '$repo'
password-file = '$(Join-Path $fixture 'password')'
password-format = "plain"
[backup]
paths = ['$data']
vss = "off"
max-runtime = "$Runtime"
cleanup-budget = "2s"
$Extra
"@ | Set-Content -LiteralPath $File
    $result = Get-HoddConfigFacts $Exe $File
    Assert-HoddRoots $result @($data)
    $result
}

function Start-Supervisor([string]$Program) {
    Start-Process -FilePath $Program -ArgumentList "-vv backup --dry-run --config `"$cfg`"" -NoNewWindow -PassThru `
        -RedirectStandardOutput (Join-Path $caseLogs 'stdout.txt') `
        -RedirectStandardError (Join-Path $caseLogs 'stderr.txt')
}

function Get-ExitCode($Facts, [string]$Name) {
    $code = $Facts.exit_codes.$Name
    if ($null -eq $code) { throw "hodd check-config did not report exit code '$Name'" }
    $code
}

function Assert-Exit([string]$Name) {
    $expected = Get-ExitCode $facts $Name
    if (-not $supervisor.WaitForExit(25000)) { throw 'Supervisor did not exit within 25 seconds' }
    if ($supervisor.ExitCode -ne $expected) { throw "Expected exit $Name ($expected), got $($supervisor.ExitCode)" }
    $st = Get-Content -LiteralPath $facts.state.status_file -Raw | ConvertFrom-Json
    if ($st.exit_code -ne $expected -or $st.commit -ne 'not' -or $st.cleanup -ne 'ok') {
        throw "Unexpected status - $($st | ConvertTo-Json -Depth 10 -Compress)"
    }
}

$init = Join-Path $fixture 'init.toml'
$initFacts = Write-FixtureConfig $init '30s'
$initOk = Get-ExitCode $initFacts 'ok'
& $Exe init --config $init
if ($LASTEXITCODE -ne $initOk) { throw "Could not initialize lifecycle repository ($LASTEXITCODE)" }

foreach ($mode in 'hard-kill', 'deadline', 'interrupt') {
    Invoke-LifecycleCase "worker-$mode" {
        if ($mode -eq 'interrupt') { Assert-PrivateConsole }
        $globs = @(0..2047 | ForEach-Object { '"**/' + ('x' * 500) + "-$_.skip`"" })
        $facts = Write-FixtureConfig $cfg '14s' ("[exclude]`nglobs = [" + ($globs -join ',') + ']')
        $env:HODD_FAKE_WORKER_HANG = 'before-read'
        $env:HODD_FAKE_WORKER_MARKER = Join-Path $dir 'before-read'
        $supervisor = Start-Supervisor $DriverExe
        $observed = @(Wait-Ready $supervisor {
            if (Test-Path -LiteralPath $env:HODD_FAKE_WORKER_MARKER) {
                $text = Get-Content -LiteralPath $env:HODD_FAKE_WORKER_MARKER -Raw
                if ($text -match '^[1-9][0-9]*$') { [int]$text }
            }
        })
        if ($observed.Count -ne 1) { throw "Expected one worker, saw $observed" }
        Write-Host "Observed worker PID $observed before stdin read"
        switch ($mode) {
            'hard-kill' { $supervisor.Kill(); $supervisor.WaitForExit() }
            'deadline' { Assert-Exit 'timeout' }
            'interrupt' { Send-Interrupt; Assert-Exit 'interrupted' }
        }
        Assert-Reaped $observed
    }
}

$env:HODD_TEST_PRIVATE = 'must not reach hook'
foreach ($mode in 'argv', 'normal', 'hard-kill', 'timeout', 'interrupt') {
    Invoke-LifecycleCase "hook-$mode" {
        if ($mode -eq 'interrupt') { Assert-PrivateConsole }
        $expected = @('two words', '', 'a"b', 'space and slash\', ('snow ' + [char]0x2603))
        $command = @((Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hook)
        switch ($mode) {
            'argv' { $command += @('argv') + $expected }
            'normal' { $command += 'normal' }
            default { $command += 'wait' }
        }
        $argv = ConvertTo-Json -InputObject $command -Compress
        $timeout = if ($mode -eq 'timeout') { '10s' } else { '35s' }
        $facts = Write-FixtureConfig $cfg '45s' @"
[[hook]]
name = "probe"
when = "before-snapshot"
command = $argv
on-failure = "abort"
timeout = "$timeout"
"@
        $supervisor = Start-Supervisor $Exe
        if ($mode -eq 'argv') {
            Assert-Exit 'ok'
            $stderr = Get-Content -LiteralPath (Join-Path $caseLogs 'stderr.txt') -Raw
            if ($stderr -notmatch 'worker: running job for run') { throw 'Worker stderr did not reach the supervisor log' }
            $json = Get-ChildItem -LiteralPath $facts.state.runs -Recurse -Filter probe.json |
                Select-Object -First 1
            $probe = Get-Content -LiteralPath $json.FullName -Raw | ConvertFrom-Json
            $probe | ConvertTo-Json -Depth 4 | Out-Host
            # Exercise the platform's ordinary subprocess launcher as a reference.
            $referenceDir = (New-Item -ItemType Directory (Join-Path $dir 'reference')).FullName
            $reference = [Diagnostics.ProcessStartInfo]::new($command[0])
            $reference.WorkingDirectory = $referenceDir
            $reference.UseShellExecute = $false
            $reference.RedirectStandardInput = $true
            foreach ($arg in ($command | Select-Object -Skip 1)) { $reference.ArgumentList.Add($arg) }
            $comparison = [Diagnostics.Process]::Start($reference)
            try {
                $comparison.StandardInput.Close()
                if (-not $comparison.WaitForExit(10000) -or $comparison.ExitCode -ne 0) {
                    throw 'Reference subprocess failed'
                }
            } finally {
                if (-not $comparison.HasExited) { $comparison.Kill() }
                $comparison.Dispose()
            }
            $baselineFile = Join-Path $referenceDir 'probe.json'
            Copy-Item -LiteralPath $baselineFile -Destination (Join-Path $caseLogs 'reference-argv.json')
            $baseline = Get-Content -LiteralPath $baselineFile -Raw | ConvertFrom-Json
            Write-Host "Reference raw command line $($baseline.raw)"
            Write-Host "Raw command lines identical: $($probe.raw -ceq $baseline.raw)"
            if ((ConvertTo-Json -InputObject $baseline.argv -Compress) -cne
                (ConvertTo-Json -InputObject $probe.argv -Compress)) { throw 'Hook and reference parsed arguments differ' }
            if ((ConvertTo-Json -InputObject $probe.argv -Compress) -cne
                (ConvertTo-Json -InputObject $expected -Compress)) { throw 'Parsed hook arguments differ' }
            if (-not $probe.raw -or -not $probe.eof -or $probe.inherited -or -not $probe.systemRoot -or
                $probe.cwd -ne $json.DirectoryName -or $probe.phase -ne 'before-snapshot' -or
                $probe.run -ne $json.Directory.Name) { throw 'Hook raw command line, stdin, cwd or environment differs' }
            $log = Get-Content -LiteralPath (Join-Path $json.DirectoryName 'probe.log') -Raw
            foreach ($sentinel in 'hook stdout sentinel', 'hook stderr sentinel') {
                if (-not $log.Contains($sentinel)) { throw "Missing $sentinel" }
            }
            return
        }
        $ready = Wait-Ready $supervisor {
            $runs = $facts.state.runs
            if (Test-Path -LiteralPath $runs) {
                Get-ChildItem -LiteralPath $runs -Recurse -Filter ready | Select-Object -First 1
            }
        }
        $observed = [int[]]((Get-Content -LiteralPath $ready.FullName -Raw).Trim().Split(','))
        Write-Host "Observed hook and descendant PIDs $observed"
        switch ($mode) {
            'normal' { Assert-Exit 'ok' }
            'hard-kill' { $supervisor.Kill(); $supervisor.WaitForExit() }
            'timeout' { Assert-Exit 'hook_abort' }
            'interrupt' { Send-Interrupt; Assert-Exit 'interrupted' }
        }
        Assert-Reaped $observed
    }
}
Remove-Item Env:HODD_TEST_PRIVATE
if ($script:failed) { exit 1 }
exit 0
