#Requires -Version 7.2
param(
    # The release hodd.exe: repository init and the hook cases, which use no test seam.
    [Parameter(Mandatory)][string]$Exe,
    # The hodd-test driver (test-seams build): only the worker-hang cases need it.
    [Parameter(Mandatory)][string]$DriverExe,
    # hodd-fixture, which sends the console events. Start this harness through its
    # run-with-ctrl-c, or the supervisors can inherit that Ctrl-C is ignored.
    [Parameter(Mandatory)][string]$FixtureExe,
    [Parameter(Mandatory)][string]$Restic,
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Logs
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1
$PSNativeCommandUseErrorActionPreference = $false
Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1') -Force
Import-Module (Join-Path $PSScriptRoot '../ps/HoddSmoke.psm1') -Force
$script:consoleEvent = 0
$fixture = Join-Path $Root 'lifecycle'
$repo = Join-Path $fixture 'repo'
$data = Join-Path $fixture 'data'
$null = New-Item -ItemType Directory -Force $data
Set-Content -LiteralPath (Join-Path $data 'probe') -Value 'worker input'
Set-Content -LiteralPath (Join-Path $fixture 'password') -Value 'disposable fixture'
# The space is part of the test: hodd has to quote the hook's path.
$hook = Join-Path $fixture 'hook probe.ps1'
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'windows-hook-probe.ps1') -Destination $hook

# Sends console-interrupt or console-close to the supervisor, which has a console of its own. A
# process of its own does it, so this harness keeps its console and gets no event. It checks
# that nothing is in the supervisor's console but the supervisor and $Others. A worker is in it,
# a hook is not.
function Send-ConsoleEvent([string]$Command, [int[]]$Others = @()) {
    $script:consoleEvent++
    $log = Join-Path $caseLogs "$Command-$script:consoleEvent"
    $helper = Start-Process -FilePath $FixtureExe -ArgumentList (@($Command, $supervisor.Id) + $Others) -NoNewWindow -PassThru `
        -RedirectStandardOutput "$log.stdout.txt" -RedirectStandardError "$log.stderr.txt"
    try {
        # Its own waits end before this, so it is stuck otherwise. The next cases must still run.
        if (-not $helper.WaitForExit(30000)) { throw "$Command did not finish" }
        if ($helper.ExitCode -ne 0) { throw "$Command failed - $(Get-Content -LiteralPath "$log.stderr.txt" -Raw)" }
    } finally {
        if (-not $helper.HasExited) { $helper.Kill() }
        $helper.Dispose()
    }
}

function Wait-HookMarker([string]$Name) {
    Wait-Ready $supervisor {
        if (Test-Path -LiteralPath $facts.state.runs) {
            Get-ChildItem -LiteralPath $facts.state.runs -Recurse -Filter $Name | Select-Object -First 1
        }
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

# A live child keeps its PID. Reuse after exit can make us wait up to five
# seconds for a different process and falsely report that the child survived.
# Use these IDs only to observe. Killing by a PID from a marker (even through a
# freshly opened process object) could kill an unrelated process. Cleanup ends
# the supervisor by its original handle and lets its jobs take the descendants.
function Assert-Reaped([int[]]$Ids) {
    foreach ($id in $Ids) {
        $process = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($process) {
            try {
                if (-not $process.WaitForExit(5000)) { throw "PID $id survived" }
            } finally {
                $process.Dispose()
            }
        }
    }
}

# Runs a case with a directory, config path and log directory of its own. The body is dot-sourced,
# so that the process ids and facts it sets are in the scope that cleans up after it, and the
# functions here that it calls see them too. A failed cleanup fails the case.
function Invoke-LifecycleCase([string]$Name, [scriptblock]$Body) {
    Invoke-TestCase $Name {
        $dir = (New-Item -ItemType Directory (Join-Path $fixture $Name)).FullName
        $cfg = Join-Path $dir 'hodd.toml'
        $caseLogs = (New-Item -ItemType Directory (Join-Path $Logs $Name)).FullName
        $supervisor = $null
        $caseStart = Get-Date
        $observed = @()
        $facts = $null
        try {
            . $Body
        } finally {
            if ($supervisor -and -not $supervisor.HasExited) { $supervisor.Kill(); $null = $supervisor.WaitForExit(5000) }
            if ($supervisor) { $supervisor.Dispose() }
            Remove-Item Env:HODD_FAKE_WORKER_HANG, Env:HODD_FAKE_WORKER_MARKER -ErrorAction SilentlyContinue
            if ($facts) {
                foreach ($item in $facts.state.status_file, $facts.state.runs) {
                    if (Test-Path -LiteralPath $item) { Copy-Item -LiteralPath $item -Destination $caseLogs -Recurse }
                }
            }
        }
    }
}

# Writes a case config and returns hodd's facts for it: the case's state paths come from
# there, never from a file name spelled here.
function Write-FixtureConfig([string]$File, [string]$Runtime, [string]$Extra = '', [string]$Url = $repo,
    [string]$Vss = 'off', [string]$Cleanup = '2s', [switch]$EventLog) {
    Write-HoddTestConfig -Path $File -Repository $Url -PasswordFile (Join-Path $fixture 'password') `
        -PasswordFormat 'plain' -Roots $data -Vss $Vss -MaxRuntime $Runtime -CleanupBudget $Cleanup -Extra $Extra `
        -EventLog:$EventLog
    $result = Get-HoddConfigFacts $Exe $File
    Assert-HoddConfigFacts $result $data
    $result
}

function Start-Supervisor([string]$Program, [switch]$NewConsole, [switch]$Commit) {
    $modeFlag = if ($Commit) { '' } else { '--dry-run' }
    Start-Process -FilePath $Program -ArgumentList "-vv backup $modeFlag --config `"$cfg`"" -NoNewWindow:(-not $NewConsole) -PassThru `
        -RedirectStandardOutput (Join-Path $caseLogs 'stdout.txt') `
        -RedirectStandardError (Join-Path $caseLogs 'stderr.txt')
}

function Get-ExitCode($Facts, [string]$Name) {
    $code = $Facts.exit_codes.$Name
    if ($null -eq $code) { throw "hodd check-config did not report exit code '$Name'" }
    $code
}

function Assert-Exit([string]$Name, [int]$WaitMilliseconds = 25000) {
    $expected = Get-ExitCode $facts $Name
    if (-not $supervisor.WaitForExit($WaitMilliseconds)) { throw "Supervisor did not exit within $WaitMilliseconds ms" }
    if ($supervisor.ExitCode -ne $expected) { throw "Expected exit $Name ($expected), got $($supervisor.ExitCode)" }
    $status = Read-HoddStatus $facts
    if ($status.exit_code -ne $expected -or $status.commit -ne 'not' -or $status.cleanup -ne 'ok') {
        throw "Unexpected status - $($status | ConvertTo-Json -Depth 10 -Compress)"
    }
}

# The e2e scheduled run registers the source. Filter by run as well as provider so
# another case cannot supply an event with the expected level.
function Assert-RunEvent([int]$Id, [int]$Level) {
    $status = Read-HoddStatus $facts
    $events = @(Get-WinEvent -FilterHashtable @{
        LogName = $facts.event_log.log
        ProviderName = $facts.event_log.source
        StartTime = $caseStart
    } | Where-Object { $_.Properties.Value -like "*$($status.run_id)*" })
    if ($events.Count -ne 1 -or $events[0].Id -ne $Id -or $events[0].Level -ne $Level) {
        throw "Expected one event $Id at level $Level for $($status.run_id)"
    }
    $rendered = $events[0].Message | ConvertFrom-Json
    if ($rendered.run_id -ne $status.run_id -or $rendered.exit_code -ne $status.exit_code) {
        throw 'Rendered event differs from the published outcome'
    }
    $events[0]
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
            $status = Read-HoddStatus $facts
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
        $globs = @(0..2047 | ForEach-Object { '"**/' + ('x' * 500) + "-$_.skip`"" })
        $facts = Write-FixtureConfig $cfg '14s' ("[exclude]`nglobs = [" + ($globs -join ',') + ']') `
            -EventLog:($mode -eq 'deadline')
        $env:HODD_FAKE_WORKER_HANG = 'before-read'
        $env:HODD_FAKE_WORKER_MARKER = Join-Path $dir 'before-read'
        $supervisor = Start-Supervisor $DriverExe -NewConsole:($mode -eq 'interrupt')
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
            'deadline' { Assert-Exit 'timeout'; $null = Assert-RunEvent 1003 2 }
            'interrupt' { Send-ConsoleEvent 'console-interrupt' $observed; Assert-Exit 'interrupted' }
        }
        Assert-Reaped $observed
    }
}

# Force enough real sharing violations to overflow the event insertion string.
# Keep a readable file beside them so the dry run still processes a file.
Invoke-LifecycleCase 'partial-event' {
    $facts = Write-FixtureConfig $cfg '45s' -EventLog
    $handles = [Collections.Generic.List[IO.FileStream]]::new()
    $folder = Join-Path $data 'locked'
    try {
        $deep = $folder
        # Each of the first 20 errors contains the full path.
        foreach ($i in 1..9) { $deep = Join-Path $deep ('d' * 180) }
        $null = [IO.Directory]::CreateDirectory($deep)
        foreach ($i in 1..21) {
            $handle = [IO.File]::Open((Join-Path $deep "$i.txt"), 'CreateNew', 'ReadWrite', 'None')
            $handles.Add($handle)
            $handle.WriteByte(1)
            $handle.Flush()
        }
        $supervisor = Start-Supervisor $Exe
        Assert-Exit 'partial'
        $record = Assert-RunEvent 1001 3
        $message = $record.Properties[0].Value
        # event_log_omitted is only in the event, never in status.json.
        $eventBody = $message | ConvertFrom-Json
        if ($message.Length -lt 27000 -or $message.Length -gt 31000 -or
            $eventBody.event_log_omitted.errors -lt 1 -or $eventBody.summary.error_count -ne $handles.Count) {
            throw "Expected a shortened partial event near the insertion limit, got $($message.Length) units"
        }
    } finally {
        foreach ($handle in $handles) { $handle.Dispose() }
        if ([IO.Directory]::Exists($folder)) { [IO.Directory]::Delete($folder, $true) }
    }
}

# The Linux driver exercises the supervisor's release decisions with a fake provider.
# Here the worker decodes the real shadow map, then stalls before walking the source.
Invoke-LifecycleCase 'vss-worker-deadline' {
    $facts = Write-FixtureConfig $cfg '90s' -Vss 'required' -Cleanup '30s'
    $env:HODD_FAKE_WORKER_HANG = 'after-started'
    $env:HODD_FAKE_WORKER_MARKER = Join-Path $dir 'after-started'
    $supervisor = Start-Supervisor $DriverExe
    Assert-Exit 'timeout' 100000
    $status = Read-HoddStatus $facts
    if ($status.vss -ne 'used' -or $status.vss_release -ne 'aborted') {
        throw 'Expected an aborted real shadow set after the worker deadline'
    }
    $observed = @([int](Get-Content -LiteralPath $env:HODD_FAKE_WORKER_MARKER -Raw))
    Assert-Reaped $observed
}

# The server takes the connection and never answers TLS. A Ctrl-C then gives up on the step, and
# the process has to end without the thread that is still in it. This exercises the same waiting
# code as paths, passwords, manifest reads, repository open and listing. The step tests control
# the deadline directly. A REST timeout can race that deadline and return normally. Neither test
# establishes how fast Windows cancels a blocked filesystem call when the process exits.
Invoke-LifecycleCase 'repository-interrupt' {
    $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $client = $null
    try {
        $url = "rest:https://127.0.0.1:$($listener.LocalEndpoint.Port)/repo/"
        $facts = Write-FixtureConfig $cfg '60s' -Url $url
        $supervisor = Start-Supervisor $Exe -NewConsole
        $null = Wait-Ready $supervisor { $listener.Pending() }
        $client = $listener.AcceptTcpClient()
        # The first bytes of the handshake show that the step is waiting for the answer.
        $null = Wait-Ready $supervisor { $client.Available -gt 0 }
        Send-ConsoleEvent 'console-interrupt'
        Assert-Exit 'interrupted'
        $status = Read-HoddStatus $facts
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
        $supervisor = Start-Supervisor $Exe -NewConsole:($mode -eq 'interrupt')
        if ($mode -eq 'argv') {
            Assert-Exit 'ok'
            $stderr = Get-Content -LiteralPath (Join-Path $caseLogs 'stderr.txt') -Raw
            # The e2e test of the hodd crate looks for the start of this line on Linux.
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
            # This comparison is diagnostic only. Different quoting can yield the same argv.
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
                Send-ConsoleEvent 'console-interrupt'
                Assert-Exit 'interrupted'
                $status = Read-HoddStatus $facts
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

foreach ($mode in 'batch', 'missing') {
    Invoke-LifecycleCase "hook-$mode" {
        $program = Join-Path $dir 'missing program.exe'
        if ($mode -eq 'batch') {
            $program = Join-Path $dir 'hook probe.cmd'
            Set-Content -LiteralPath $program -Encoding ascii -Value '@echo [%~1] [%~2]'
        }
        $argv = ConvertTo-Json -InputObject @($program, 'two words', 'more') -Compress
        $facts = Write-FixtureConfig $cfg '45s' -EventLog @"
[[hook]]
name = "probe"
when = "before-snapshot"
command = $argv
on-failure = "abort"
timeout = "15s"
"@
        $supervisor = Start-Supervisor $Exe
        if ($mode -eq 'batch') {
            Assert-Exit 'ok'
            $status = Read-HoddStatus $facts
            $log = Join-Path $facts.state.runs "$($status.run_id)/probe.log"
            if ((Get-Content -LiteralPath $log -Raw).Trim() -cne '[two words] [more]') {
                throw 'Unexpected batch hook arguments'
            }
        } else {
            Assert-Exit 'hook_abort'
            $status = Read-HoddStatus $facts
            if ($status.hooks.Count -ne 1 -or $status.hooks[0].ok -or
                $status.hooks[0].error -notlike '*starting *missing program.exe*') {
                throw 'Expected the missing executable to fail during hook start'
            }
            $null = Assert-RunEvent 1002 2
        }
    }
}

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
    $status = Read-HoddStatus $facts
    $log = Get-Content -LiteralPath (Join-Path $facts.state.runs "$($status.run_id)/cmd-probe.log")
    foreach ($sentinel in 'cmd stdout sentinel', 'cmd stderr sentinel') {
        if ($sentinel -cnotin $log) { throw "Missing $sentinel" }
    }
}

# Close while the before hook is still running. A dry run takes no repository
# lock, and a close first delivered during cleanup would come after its release.
Invoke-LifecycleCase 'before-close' {
    $options = @('--repo', $repo, '--password-file', (Join-Path $fixture 'password'))
    # The default hostname of stock restic on this host, independent of hodd.
    Invoke-Native $Restic ($options + @('backup', $data)) | Out-Host
    $snapshots = (Invoke-Native $Restic ($options + @('snapshots', '--json'))) -join "`n" | ConvertFrom-Json
    if (-not $snapshots.hostname) { throw 'Missing stock restic hostname' }
    $pwsh = Join-Path $PSHOME 'pwsh.exe'
    $command = @($pwsh, '-NoProfile', '-NonInteractive', '-File', $hook)
    $before = ConvertTo-Json -InputObject ($command + 'wait') -Compress
    $cleanup = ConvertTo-Json -InputObject ($command + 'cleanup') -Compress
    $facts = Write-FixtureConfig $cfg '60s' @"
[[hook]]
name = "before"
when = "before-snapshot"
command = $before
on-failure = "abort"
timeout = "30s"
[[hook]]
name = "cleanup"
when = "always-after"
command = $cleanup
timeout = "20s"
"@
    $supervisor = Start-Supervisor $Exe -NewConsole -Commit
    $ready = Wait-HookMarker 'ready'
    $observed = [int[]]((Get-Content -LiteralPath $ready.FullName -Raw).Trim().Split(','))
    $locks = Join-Path $repo 'locks'
    $files = @(Get-ChildItem -LiteralPath $locks -File -Force)
    if ($files.Count -ne 1) { throw 'Expected a repository lock' }
    $lock = (Invoke-Native $Restic ($options + @('--no-lock', 'cat', 'lock', $files[0].Name))) -join "`n" | ConvertFrom-Json
    if ($lock.hostname -cne $snapshots.hostname -or $lock.pid -ne $supervisor.Id) {
        throw 'Unexpected host or process in the repository lock'
    }
    Send-ConsoleEvent 'console-close'
    $status = Read-HoddStatus $facts
    if ($status.exit_code -ne (Get-ExitCode $facts 'interrupted') -or $status.commit -ne 'not') {
        throw 'Expected an interrupted backup on close'
    }
    if (Get-ChildItem -LiteralPath $locks -File -Force) { throw 'Console close left a repository lock' }
    Assert-Reaped $observed
}

foreach ($mode in 'interrupt', 'interrupt-twice', 'close', 'interrupt-close') {
    Invoke-LifecycleCase "cleanup-$mode" {
        $close = $mode -cin 'close', 'interrupt-close'
        # The before hook is stopped by a Ctrl-C, so a cleanup hook told `interrupted` proves
        # that hodd handled it before the second event is sent.
        $interruptFirst = $mode -cin 'interrupt-twice', 'interrupt-close'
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
        $supervisor = Start-Supervisor $Exe -NewConsole

        $ending = 'ok'
        if ($interruptFirst) {
            $beforeReady = Wait-HookMarker 'ready'
            $observed = [int[]]((Get-Content -LiteralPath $beforeReady.FullName -Raw).Trim().Split(','))
            Send-ConsoleEvent 'console-interrupt'
            $ending = 'interrupted'
        }

        $ready = Wait-HookMarker 'cleanup-ready'
        $hookId, $result = (Get-Content -LiteralPath $ready.FullName -Raw).Trim().Split(',')
        $observed += [int]$hookId
        if ($result -cne $ending) { throw "Expected cleanup to start with result $ending, got $result" }
        $done = Join-Path $ready.DirectoryName 'cleanup-done'
        if ($mode -eq 'interrupt-twice') {
            Send-ConsoleEvent 'console-interrupt'
            $expected = Get-ExitCode $facts 'interrupted'
            if (-not $supervisor.WaitForExit(10000)) { throw 'The second Ctrl-C did not end the supervisor' }
            if ($supervisor.ExitCode -ne $expected) { throw "Expected exit $expected, got $($supervisor.ExitCode)" }
            if (Test-Path -LiteralPath $facts.state.status_file) { throw 'A hard stop published a status' }
            if (Test-Path -LiteralPath $done) { throw 'Gated cleanup unexpectedly finished' }
            Assert-Reaped $observed
            return
        }
        if (-not $close) {
            Send-ConsoleEvent 'console-interrupt'
            # The hook stays gated until the supervisor has seen the event and let the hook run on.
            $null = Wait-Ready $supervisor {
                Select-String -LiteralPath (Join-Path $caseLogs 'stderr.txt') -SimpleMatch 'interrupted: the cleanup hook runs on'
            }
            New-Item -ItemType File (Join-Path $ready.DirectoryName 'cleanup-release') | Out-Null
            Assert-Exit 'ok'
            if ((Get-Content -LiteralPath $done -Raw).Trim() -cne 'ok') {
                throw 'Cleanup did not finish with the settled backup result'
            }
        } else {
            # Also checks how long after the close the supervisor ends.
            Send-ConsoleEvent 'console-close'
            if (Test-Path -LiteralPath $done) { throw 'Gated cleanup unexpectedly finished' }
        }

        # Windows can terminate the supervisor as its close handler returns.
        # The published status is the outcome contract for a console close.
        $status = Read-HoddStatus $facts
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
        # On a close the hook has used up the close deadline, which is no sign of a stalled log.
        if ($status.warnings -match '^the run log (is|may be) incomplete') {
            throw "The status doubts a healthy run log: $($status.warnings -join '; ')"
        }
        # Logged after the status, so it depends on the last flush before the process ends.
        if (-not (Select-String -LiteralPath $status.log -SimpleMatch 'finished: exit ' -Quiet)) {
            throw 'The run log lacks its final record'
        }
        if ($mode -eq 'interrupt-close' -and ($status.hooks.Count -ne 2 -or
            $status.hooks[0].name -ne 'before' -or $status.hooks[0].ok -ne $false -or
            $status.hooks[0].error -ne 'interrupted')) {
            throw 'Expected Ctrl-C to stop the before-snapshot hook before console close'
        }
        Assert-Reaped $observed
    }
}
if (Get-TestFailureCount) { exit 1 }
exit 0
