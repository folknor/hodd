#Requires -Version 7.2
param(
    # The release hodd.exe: repository init and the hook cases, which use no test seam.
    [Parameter(Mandatory)][string]$Exe,
    # The hodd-test driver (test-seams build): only the worker-hang cases need it.
    [Parameter(Mandatory)][string]$DriverExe,
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Logs,
    # A close case detaches this harness from its console for good, so each runs in a
    # harness of its own: Normal runs every other case, Close and InterruptClose one each.
    # Not named Mode: PowerShell names are case-insensitive and the case loops use $mode.
    [ValidateSet('Normal', 'Close', 'InterruptClose')][string]$Harness = 'Normal'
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
# The space is part of the test: hodd has to quote the hook's path.
$hook = Join-Path $fixture 'hook probe.ps1'
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'windows-hook-probe.ps1') -Destination $hook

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
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool AttachConsole(uint processId);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool FreeConsole();
    [DllImport("kernel32.dll")]
    public static extern IntPtr GetConsoleWindow();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern int GetClassName(IntPtr window, System.Text.StringBuilder name, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
}
'@

function Assert-PrivateConsole([uint[]]$Expected = @($PID)) {
    $attached = [uint[]]::new(32)
    $count = [HoddTestConsole]::GetConsoleProcessList($attached, $attached.Length)
    if ($count -ne $Expected.Count -or ($Expected | Where-Object { $_ -notin $attached })) {
        throw "Expected only PIDs $Expected in the private console, got $count attached processes"
    }
}

function Wait-HookMarker([string]$Name) {
    Wait-Ready $supervisor {
        if (Test-Path -LiteralPath $facts.state.runs) {
            Get-ChildItem -LiteralPath $facts.state.runs -Recurse -Filter $Name | Select-Object -First 1
        }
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
    $selected = switch ($Harness) {
        'Close' { 'cleanup-close' }
        'InterruptClose' { 'cleanup-interrupt-close' }
        default { $null }
    }
    if ($selected) {
        if ($Name -cne $selected) { return }
    } elseif ($Name -cin 'cleanup-close', 'cleanup-interrupt-close') {
        return
    }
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
        if ($supervisor -and -not $supervisor.HasExited) { $supervisor.Kill(); $null = $supervisor.WaitForExit(5000) }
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
function Write-FixtureConfig([string]$File, [string]$Runtime, [string]$Extra = '', [string]$Url = $repo) {
    @"
version = 1
[repository]
url = '$Url'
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

function Start-Supervisor([string]$Program, [switch]$NewConsole) {
    Start-Process -FilePath $Program -ArgumentList "-vv backup --dry-run --config `"$cfg`"" -NoNewWindow:(-not $NewConsole) -PassThru `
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

# The earlier Rust fixture held a read-only handle. Exercise both access
# modes, with no parent snapshot that could let the worker skip the read.
foreach ($access in 'Read', 'ReadWrite') {
    Invoke-LifecycleCase "worker-share-none-$access" {
        $facts = Write-FixtureConfig $cfg '30s'
        $path = Join-Path $data 'probe'
        $held = [IO.File]::Open($path, 'Open', $access, 'None')
        try {
            # Allow all sharing on the second handle so only the first can deny the open.
            try {
                [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite, Delete').Dispose()
                throw 'An ordinary reader opened the exclusive file'
            } catch [IO.IOException] {
                # HRESULT_FROM_WIN32(ERROR_SHARING_VIOLATION)
                if ($_.Exception.HResult -ne 0x80070020) { throw }
            }
            $supervisor = Start-Supervisor $Exe
            if (-not $supervisor.WaitForExit(25000)) { throw 'Live backup timed out' }
            $status = Get-Content -LiteralPath $facts.state.status_file -Raw | ConvertFrom-Json
            $summary = $status.summary
            if ($status.vss -ne 'off' -or $status.parent_id -or $status.warnings -match 'SeBackupPrivilege' -or
                $held.Length -eq 0) { throw 'Expected a nonempty live fixture without parent reuse' }
            if ($access -eq 'Read' -and $supervisor.ExitCode -eq (Get-ExitCode $facts 'ok')) {
                Assert-Exit 'ok'
                if ($summary.error_count -ne 0 -or $summary.files_new -ne 1 -or
                    $summary.total_bytes_processed -ne $held.Length) {
                    throw 'Successful live backup skipped the exclusively held file'
                }
                Write-Host "Share mode zero ($access) - read $($held.Length) bytes"
            } else {
                Assert-Exit 'partial'
                if ($summary.error_count -ne 1 -or $summary.total_files_processed -ne 0 -or
                    $summary.total_bytes_processed -ne 0 -or !($status.errors -match 'os error 32\)')) {
                    throw "Expected one sharing violation - $($status | ConvertTo-Json -Depth 10 -Compress)"
                }
                Write-Host "Share mode zero ($access) - sharing violation counted"
            }
        } finally {
            $held.Dispose()
        }
    }
}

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

# The server takes the connection and never answers TLS. A Ctrl-C then gives up on the step, and
# the process has to end without the thread that is still in it.
Invoke-LifecycleCase 'repository-interrupt' {
    Assert-PrivateConsole
    $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $client = $null
    try {
        $url = "rest:https://127.0.0.1:$($listener.LocalEndpoint.Port)/repo/"
        $facts = Write-FixtureConfig $cfg '60s' -Url $url
        $supervisor = Start-Supervisor $Exe
        $null = Wait-Ready $supervisor { $listener.Pending() }
        $client = $listener.AcceptTcpClient()
        # The first bytes of the handshake show that the step is waiting for the answer.
        $null = Wait-Ready $supervisor { $client.Available -gt 0 }
        Send-Interrupt
        Assert-Exit 'interrupted'
        $status = Get-Content -LiteralPath $facts.state.status_file -Raw | ConvertFrom-Json
        if (-not ($status.warnings -match 'the repository probe: still running')) {
            throw "Expected the probe to be given up - $($status | ConvertTo-Json -Depth 10 -Compress)"
        }
        $log = Get-Content -LiteralPath $status.log -Raw
        if (-not $log.Contains('ending the process without its thread')) {
            throw 'The run log does not say that the process ends without the thread'
        }
        $entry = Get-Content -LiteralPath $facts.state.journal | Select-Object -Last 1 | ConvertFrom-Json
        if ($entry.run_id -ne $status.run_id -or $entry.state -ne 'not') {
            throw "The journal does not hold the outcome - $($entry | ConvertTo-Json -Compress)"
        }
    } finally {
        if ($client) { $client.Dispose() }
        $listener.Stop()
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
        $ready = Wait-HookMarker 'ready'
        $observed = [int[]]((Get-Content -LiteralPath $ready.FullName -Raw).Trim().Split(','))
        Write-Host "Observed hook and descendant PIDs $observed"
        switch ($mode) {
            'normal' { Assert-Exit 'ok' }
            'hard-kill' { $supervisor.Kill(); $supervisor.WaitForExit() }
            'timeout' { Assert-Exit 'hook_abort' }
            'interrupt' {
                Assert-PrivateConsole @($PID, $supervisor.Id)
                Send-Interrupt
                Assert-Exit 'interrupted'
                $status = Get-Content -LiteralPath $facts.state.status_file -Raw | ConvertFrom-Json
                if ($status.hooks.Count -ne 1 -or $status.hooks[0].ok -ne $false -or
                    $status.hooks[0].error -ne 'interrupted') {
                    throw 'Expected hodd to stop the before-snapshot hook on Ctrl-C'
                }
            }
        }
        Assert-Reaped $observed
    }
}
Remove-Item Env:HODD_TEST_PRIVATE

Invoke-LifecycleCase 'hook-cmd-log' {
    $argv = ConvertTo-Json -InputObject @(
        (Join-Path $env:SystemRoot 'System32\cmd.exe'), '/d', '/c',
        'echo cmd stdout sentinel&1>&2 echo cmd stderr sentinel'
    ) -Compress
    $facts = Write-FixtureConfig $cfg '45s' @"
[[hook]]
name = "cmd-probe"
when = "before-snapshot"
command = $argv
on-failure = "abort"
timeout = "15s"
"@
    $supervisor = Start-Supervisor $Exe
    Assert-Exit 'ok'
    $status = Get-Content -LiteralPath $facts.state.status_file -Raw | ConvertFrom-Json
    $log = Get-Content -LiteralPath (Join-Path $facts.state.runs "$($status.run_id)/cmd-probe.log")
    foreach ($sentinel in 'cmd stdout sentinel', 'cmd stderr sentinel') {
        if ($sentinel -cnotin $log) { throw "Missing $sentinel" }
    }
}

# A close case detaches the harness before closing the target window so Windows can
# terminate the supervisor without terminating the verifier. The harness cannot get a
# usable console back, so each close case runs alone in its own harness (-Harness).
foreach ($mode in 'interrupt', 'interrupt-twice', 'close', 'interrupt-close') {
    Invoke-LifecycleCase "cleanup-$mode" {
        $close = $mode -cin 'close', 'interrupt-close'
        # The before hook is stopped by a Ctrl-C, so a cleanup hook told `interrupted` proves
        # that hodd handled it before the second event is sent.
        $interruptFirst = $mode -cin 'interrupt-twice', 'interrupt-close'
        if (-not $close) { Assert-PrivateConsole }
        $pwsh = Join-Path $PSHOME 'pwsh.exe'
        $argv = ConvertTo-Json -InputObject @($pwsh, '-NoProfile', '-NonInteractive', '-File', $hook, 'cleanup') -Compress
        $before = ''
        if ($interruptFirst) {
            $beforeArgv = ConvertTo-Json -InputObject @($pwsh, '-NoProfile', '-NonInteractive', '-File', $hook, 'wait') -Compress
            $before = @"
[[hook]]
name = "before"
when = "before-snapshot"
command = $beforeArgv
on-failure = "abort"
timeout = "25s"
"@
        }
        $facts = Write-FixtureConfig $cfg '45s' @"
$before
[[hook]]
name = "cleanup"
when = "always-after"
command = $argv
timeout = "20s"
"@
        $supervisor = Start-Supervisor $Exe -NewConsole:$close
        if ($close) {
            if (-not [HoddTestConsole]::FreeConsole()) {
                throw "Could not leave the harness console - $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
            }
            # The new console may not accept clients the moment the process exists.
            $attachTimer = [Diagnostics.Stopwatch]::StartNew()
            while (-not [HoddTestConsole]::AttachConsole($supervisor.Id)) {
                $attachError = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
                if ($supervisor.HasExited -or $attachTimer.Elapsed.TotalSeconds -ge 10) {
                    throw "Could not attach to the supervisor's console - $attachError (exited: $($supervisor.HasExited))"
                }
                Start-Sleep -Milliseconds 50
            }
        }

        $ending = 'ok'
        if ($interruptFirst) {
            $beforeReady = Wait-HookMarker 'ready'
            $observed = [int[]]((Get-Content -LiteralPath $beforeReady.FullName -Raw).Trim().Split(','))
            Assert-PrivateConsole @($PID, $supervisor.Id)
            Send-Interrupt
            $ending = 'interrupted'
        }

        $ready = Wait-HookMarker 'cleanup-ready'
        $hookId, $result = (Get-Content -LiteralPath $ready.FullName -Raw).Trim().Split(',')
        $observed += [int]$hookId
        if ($result -cne $ending) { throw "Expected cleanup to start with result $ending, got $result" }
        Assert-PrivateConsole @($PID, $supervisor.Id)
        $done = Join-Path $ready.DirectoryName 'cleanup-done'
        if ($mode -eq 'interrupt-twice') {
            Send-Interrupt
            $expected = Get-ExitCode $facts 'interrupted'
            if (-not $supervisor.WaitForExit(10000)) { throw 'The second Ctrl-C did not end the supervisor' }
            if ($supervisor.ExitCode -ne $expected) { throw "Expected exit $expected, got $($supervisor.ExitCode)" }
            if (Test-Path -LiteralPath $facts.state.status_file) { throw 'A hard stop published a status' }
            if (Test-Path -LiteralPath $done) { throw 'Gated cleanup unexpectedly finished' }
            Assert-Reaped $observed
            return
        }
        if (-not $close) {
            Send-Interrupt
            # Leave the live hook gated while the supervisor handles the asynchronous event.
            Start-Sleep -Seconds 1
            New-Item -ItemType File (Join-Path $ready.DirectoryName 'cleanup-release') | Out-Null
            Assert-Exit 'ok'
            if ((Get-Content -LiteralPath $done -Raw).Trim() -cne 'ok') {
                throw 'Cleanup did not finish with the settled backup result'
            }
        } else {
            $window = [HoddTestConsole]::GetConsoleWindow()
            $class = [Text.StringBuilder]::new(64)
            if ($window -eq [IntPtr]::Zero -or
                [HoddTestConsole]::GetClassName($window, $class, $class.Capacity) -eq 0 -or
                $class.ToString() -cne 'ConsoleWindowClass') {
                throw 'Expected a private Windows console window to close'
            }
            if (-not [HoddTestConsole]::FreeConsole()) { throw 'Could not leave the target console' }
            $timer = [Diagnostics.Stopwatch]::StartNew()
            # WM_CLOSE asks the console host to deliver CTRL_CLOSE_EVENT to attached clients.
            if (-not [HoddTestConsole]::PostMessage($window, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) {
                throw "Could not close the private console - $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
            }
            if (-not $supervisor.WaitForExit(8000) -or $timer.Elapsed.TotalSeconds -lt 2) {
                throw "Supervisor exited outside the console close window ($($timer.Elapsed.TotalSeconds)s)"
            }
            if (Test-Path -LiteralPath $done) { throw 'Gated cleanup unexpectedly finished' }
        }

        # Windows can terminate the supervisor as its close handler returns.
        # The published status is the outcome contract for a console close.
        $status = Get-Content -LiteralPath $facts.state.status_file -Raw | ConvertFrom-Json
        $cleanup = @($status.hooks | Where-Object name -CEQ 'cleanup')
        $expectedCleanup = if ($close) { 'warnings' } else { 'ok' }
        if ($status.run_id -ne $ready.Directory.Name -or $status.commit -ne 'not' -or
            $status.exit_code -ne (Get-ExitCode $facts $ending) -or $status.cleanup -ne $expectedCleanup -or
            $cleanup.Count -ne 1 -or $cleanup[0].ok -ne (-not $close)) {
            throw "Unexpected cleanup status - $($status | ConvertTo-Json -Depth 10 -Compress)"
        }
        if ($close -and $cleanup[0].error -notlike '*timed out at the console close grace after *') {
            throw "Expected the console close cutoff, got $($cleanup[0].error)"
        }
        if ($mode -eq 'interrupt-close' -and ($status.hooks.Count -ne 2 -or
            $status.hooks[0].name -ne 'before' -or $status.hooks[0].ok -ne $false -or
            $status.hooks[0].error -ne 'interrupted')) {
            throw 'Expected Ctrl-C to stop the before-snapshot hook before console close'
        }
        Assert-Reaped $observed
    }
}
if ($script:failed) { exit 1 }
exit 0
