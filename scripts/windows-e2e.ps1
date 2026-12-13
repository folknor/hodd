#Requires -Version 7.2
#Requires -RunAsAdministrator
param(
    [Parameter(Mandatory)][string]$Exe,
    # The hodd-test driver (test-seams build), for the worker-hang lifecycle cases only.
    [string]$DriverExe,
    [Parameter(Mandatory)][string]$LogDirectory,
    [switch]$Sql
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$logs = (New-Item -Force -ItemType Directory $LogDirectory).FullName
$root = (New-Item -ItemType Directory (Join-Path $env:SystemDrive "\hodd-e2e-$([guid]::NewGuid())")).FullName
$source = Join-Path $root 'source tree'
$config = Join-Path $root 'hodd config.toml'
$state = Join-Path $root 'state'
$passwordFile = Join-Path $root 'repo-password.dpapi'
$facts = $null
$restore = Join-Path $root 'restore'
$password = [guid]::NewGuid().ToString()
$started = [datetime]::UtcNow
$taskName = "hodd E2E $([guid]::NewGuid())"
$taskPath = '\hodd\'
$taskRunning = 0x41301
$taskHasNotRun = 0x41303
$provider = $null
$server = $null
$held = $null
$script:failures = 0
$script:hoddInvocation = 0
$repoRoot = Split-Path $PSScriptRoot
Start-Transcript -Path (Join-Path $logs 'e2e.txt') | Out-Null
. (Join-Path $PSScriptRoot 'hodd-facts.ps1')

function Test-Case([string]$Name, [scriptblock]$Body) {
    try {
        & $Body
        Write-Host "PASS $Name"
    } catch {
        $script:failures++
        Write-Host "FAIL $Name - $($_ | Out-String)"
    }
}

function Invoke-Native([string]$Program, [string[]]$Arguments) {
    if (-not $Program) { throw 'Required executable is unavailable' }
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program exited $LASTEXITCODE ($($Arguments -join ' '))" }
}

function Invoke-LoggedHodd([string]$Label, [string[]]$Arguments) {
    if (-not $hodd) { throw 'Required hodd executable is unavailable' }
    $script:hoddInvocation++
    $prefix = Join-Path $logs ('hodd-{0:D2}-{1}' -f $script:hoddInvocation, $Label)
    $input | & $hodd @Arguments 2> "$prefix.stderr.txt" |
        Tee-Object -FilePath "$prefix.stdout.txt"
    if ($LASTEXITCODE -ne 0) { throw "hodd $Label exited $LASTEXITCODE (see $prefix logs)" }
}

function Invoke-Hodd([string]$Command, [string[]]$Extra = @()) {
    Invoke-LoggedHodd $Command (@($Command, '--config', $config) + $Extra)
}

function Get-ReleaseTool([string]$Name, [string]$Version) {
    $dir = (New-Item -ItemType Directory (Join-Path $root $Name)).FullName
    $asset = "${Name}_${Version}_windows_amd64.zip"
    $url = "https://github.com/restic/$Name/releases/download/v$Version"
    $zip = Join-Path $dir $asset
    switch ($Name) {
        'restic' {
            $versionKey = 'RESTIC_VERSION'
            $digestKey = 'RESTIC_WINDOWS_AMD64_SHA256'
        }
        'rest-server' {
            $versionKey = 'REST_SERVER_VERSION'
            $digestKey = 'REST_SERVER_WINDOWS_AMD64_SHA256'
        }
        default { throw "No interop pins are defined for $Name" }
    }
    $pinLines = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'interop-versions.env') |
        Where-Object { $_ -match '^[A-Z_]+=' }
    $pins = ConvertFrom-StringData ($pinLines -join "`n")
    if ($Version -cne $pins[$versionKey]) {
        throw "$Name version $Version does not match the interop pin $($pins[$versionKey])"
    }
    $expected = $pins[$digestKey]
    if ($expected -notmatch '^[a-fA-F0-9]{64}$') {
        throw "Missing or invalid pinned SHA-256 for $asset"
    }

    $download = Join-Path $dir ".$asset.download"
    try {
        Invoke-WebRequest "$url/$asset" -OutFile $download -TimeoutSec 120
        $actual = (Get-FileHash -LiteralPath $download -Algorithm SHA256).Hash
        if ($actual -ine $expected) { throw "Pinned SHA-256 verification failed for $asset" }
        Move-Item -LiteralPath $download -Destination $zip -Force
    } finally {
        Remove-Item -LiteralPath $download -Force -ErrorAction SilentlyContinue
    }
    Expand-Archive -LiteralPath $zip -DestinationPath $dir
    $bins = @(Get-ChildItem -LiteralPath $dir -Filter "$Name*.exe" -Recurse)
    if ($bins.Count -ne 1) { throw "Expected one $Name executable in $asset" }
    $bins[0].FullName
}

# Every e2e config, the base one and its variants, is rendered here from its inputs. A
# variant is never a text edit of another config, which would silently do nothing if
# the other's spelling moved.
function Write-E2eConfig([string]$Path, [string[]]$Roots, [string]$StateDir,
    [string]$Runtime = '5m', [string]$Repository = $url, [string]$Extra = '', [string]$Vss = 'required') {
    $paths = ($Roots | ForEach-Object { "'$_'" }) -join ', '
    @"
version = 1
[repository]
url = '$Repository'
password-file = '$passwordFile'
password-format = "dpapi"
[backup]
paths = [$paths]
state-dir = '$StateDir'
vss = "$Vss"
vss-writers = "lenient"
max-runtime = "$Runtime"
cleanup-budget = "30s"
[status]
event-log = true
$Extra
"@ | Set-Content -LiteralPath $Path
}

# Facts of a rendered config, checked against what was asked of it.
function Get-E2eFacts([string]$Path, [string[]]$Roots, [string]$StateDir) {
    $result = Get-HoddConfigFacts $hodd $Path
    Assert-HoddStateDir $result $StateDir
    Assert-HoddRoots $result $Roots
    $result
}

function Read-Status {
    if (-not $facts) { throw 'No config facts' }
    Get-Content -LiteralPath $facts.state.status_file -Raw | ConvertFrom-Json
}

function Assert-Backup($status = (Read-Status)) {
    if ($status.exit_code -ne 0 -or $status.quality -ne 'complete' -or
        $status.commit -ne 'committed' -or $status.vss_release -ne 'completed' -or -not $status.snapshot_id) {
        throw "Expected a complete VSS backup, got $($status | ConvertTo-Json -Depth 12 -Compress)"
    }
    $status
}

# A demand start can verify the action, but it bypasses the scheduler's execution limit.
function Wait-ScheduledTaskRun([datetime]$Previous, [datetime]$Deadline) {
    do {
        $info = Get-ScheduledTaskInfo -TaskName $taskName -TaskPath $taskPath
        $task = Get-ScheduledTask -TaskName $taskName -TaskPath $taskPath
        # Ready can be visible while LastTaskResult still says running or not yet run.
        if ($info.LastRunTime -gt $Previous -and $task.State -eq 'Ready' -and
            $info.LastTaskResult -notin $taskRunning, $taskHasNotRun) {
            return $info
        }
        Start-Sleep -Seconds 1
    } while ((Get-Date) -lt $Deadline)
    throw "Scheduled task did not finish (state $($task.State), last result $($info.LastTaskResult))"
}

function Test-ScheduledBackstop {
    $fixture = (New-Item -ItemType Directory (Join-Path $root 'scheduled-backstop')).FullName
    $fixtureLogs = (New-Item -ItemType Directory (Join-Path $logs 'scheduled-backstop')).FullName
    $cfg = Join-Path $fixture 'backstop config.toml'
    $gate = Join-Path $fixture 'stall'
    $blocked = Join-Path $fixture 'blocked'
    $relayScript = Join-Path $fixture 'relay.py'
    $portFile = Join-Path $fixture 'port'
    # The supervisor finishes its repository preflight before the hook arms this relay.
    # The worker opens a separate connection and waits for a reply that never comes.
    @'
import pathlib
import select
import socket
import socketserver
import sys
import time

upstream, gate, blocked, port_file = sys.argv[1:]

class Relay(socketserver.BaseRequestHandler):
    def handle(self):
        if pathlib.Path(gate).exists():
            pathlib.Path(blocked).touch()
            time.sleep(300)
            return
        with socket.create_connection(("127.0.0.1", int(upstream)), timeout=10) as remote:
            remote.settimeout(None)
            peers = {self.request: remote, remote: self.request}
            while True:
                readable, _, _ = select.select(list(peers), [], [])
                for peer in readable:
                    data = peer.recv(65536)
                    if not data:
                        return
                    peers[peer].sendall(data)

with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Relay) as server:
    pathlib.Path(port_file).write_text(str(server.server_address[1]), encoding="ascii")
    server.serve_forever()
'@ | Set-Content -LiteralPath $relayScript
    $upstream = ([uri]($url -replace '^rest:', '')).Port
    $python = (Get-Command python.exe -CommandType Application | Select-Object -First 1).Source
    $relayArgs = @("`"$relayScript`"", $upstream, "`"$gate`"", "`"$blocked`"", "`"$portFile`"")
    $relay = Start-Process -FilePath $python -ArgumentList $relayArgs `
        -RedirectStandardError (Join-Path $fixtureLogs 'relay.stderr.txt') -PassThru
    $backstopFacts = $null
    $channel = 'Microsoft-Windows-TaskScheduler/Operational'
    $eventLog = $null
    $restoreEventLog = $false
    $supervisor = $null
    $worker = $null
    try {
        $startup = (Get-Date).AddSeconds(10)
        do {
            if ($relay.HasExited) { throw "REST relay exited $($relay.ExitCode)" }
            $port = if (Test-Path -LiteralPath $portFile) { Get-Content -LiteralPath $portFile -Raw }
            if ($port -match '^[1-9][0-9]*$') { break }
            Start-Sleep -Milliseconds 100
        } while ((Get-Date) -lt $startup)
        if ($port -notmatch '^[1-9][0-9]*$') { throw 'REST relay did not publish its port' }
        $relayUrl = "rest:http://127.0.0.1:$port/smoke/"
        $hook = Join-Path $fixture 'arm.ps1'
        "Set-Content -LiteralPath '$gate' -Value 'stall'" |
            Set-Content -LiteralPath $hook
        $argv = ConvertTo-Json -Compress -InputObject @(
            (Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hook)
        $backstopState = Join-Path $fixture 'state'
        Write-E2eConfig $cfg @($source) $backstopState -Repository $relayUrl -Vss 'off' -Extra @"
[[hook]]
name = "arm-rest-stall"
when = "before-snapshot"
command = $argv
on-failure = "abort"
timeout = "15s"
"@
        $backstopFacts = Get-E2eFacts $cfg @($source) $backstopState
        & (Join-Path $repoRoot 'ps/register-task.ps1') -At ((Get-Date).AddHours(8).ToString('HH:mm')) `
            -Exe $hodd -Config $cfg -TaskName $taskName
        $registered = Get-ScheduledTask -TaskName $taskName -TaskPath $taskPath
        $registered.Settings.ExecutionTimeLimit = 'PT1M'
        $eventLog = Get-WinEvent -ListLog $channel
        if (-not $eventLog.IsEnabled) {
            $eventLog.IsEnabled = $true
            $eventLog.SaveChanges()
            $restoreEventLog = $true
        }
        $before = (Get-ScheduledTaskInfo -TaskName $taskName -TaskPath $taskPath).LastRunTime
        $first = (Get-Date).AddSeconds(30)
        $second = $first.AddMinutes(3)
        $triggers = @(
            (New-ScheduledTaskTrigger -Once -At $first)
            (New-ScheduledTaskTrigger -Once -At $second)
        )
        # Keep the production action, principal and command-line guard. Shorten only the
        # scheduler setting and use two actual time triggers in one task definition.
        Set-ScheduledTask -TaskName $taskName -TaskPath $taskPath -Trigger $triggers `
            -Settings $registered.Settings | Out-Null
        do {
            if (Test-Path -LiteralPath $blocked) { break }
            Start-Sleep -Milliseconds 250
        } while ((Get-Date) -lt $first.AddSeconds(50))
        if (-not (Test-Path -LiteralPath $blocked)) { throw 'Worker did not reach the stalled REST request' }
        $parents = @(Get-CimInstance Win32_Process -Filter "Name = 'hodd.exe'" |
            Where-Object { $_.ExecutablePath -eq $hodd -and $_.CommandLine -like "*$cfg*" })
        if ($parents.Count -ne 1) { throw 'Expected one scheduled hodd supervisor' }
        $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($parents[0].ProcessId)" |
            Where-Object { $_.ExecutablePath -eq $hodd -and $_.CommandLine -match '\sworker$' })
        if ($children.Count -ne 1) { throw 'Expected one worker under the scheduled supervisor' }
        $supervisor = Get-Process -Id $parents[0].ProcessId
        $worker = Get-Process -Id $children[0].ProcessId
        Write-Host "Observed scheduled supervisor $($supervisor.Id) and stalled worker $($worker.Id)"
        $ended = Wait-ScheduledTaskRun $before ($second.AddSeconds(-35))
        if ($ended.LastTaskResult -eq 0 -or (Test-Path -LiteralPath $backstopFacts.state.status_file)) {
            throw 'Expected scheduler termination before hodd could publish final status'
        }
        $timeoutEvents = @(Get-WinEvent -FilterHashtable @{ LogName = $channel; Id = 329; StartTime = $first.AddSeconds(-1) } |
            Where-Object { $_.Properties.Value -contains "$taskPath$taskName" })
        if ($timeoutEvents.Count -ne 1) { throw 'Expected one scheduler execution-timeout event for this task' }
        $timeoutEvents[0].ToXml() | Set-Content -LiteralPath (Join-Path $fixtureLogs 'timeout-event.xml')
        if (-not $supervisor.WaitForExit(5000) -or -not $worker.WaitForExit(5000)) {
            throw 'Supervisor or worker survived the scheduler timeout'
        }
        $journal = $backstopFacts.state.journal
        $unfinished = @(Get-Content -LiteralPath $journal | ForEach-Object { $_ | ConvertFrom-Json } |
            Where-Object state -eq 'started')
        if ($unfinished.Count -ne 1) { throw 'Expected a single unfinished journal entry' }

        Write-E2eConfig $cfg @($source) $backstopState -Repository $relayUrl -Vss 'off'
        Remove-Item -LiteralPath $gate
        $recovered = Wait-ScheduledTaskRun $ended.LastRunTime ($second.AddMinutes(2))
        if ($recovered.LastTaskResult -ne 0) { throw "Next timed trigger exited $($recovered.LastTaskResult)" }
        $status = Get-Content -LiteralPath $backstopFacts.state.status_file -Raw | ConvertFrom-Json
        if ($status.exit_code -ne 0 -or $status.commit -ne 'committed' -or
            $status.quality -ne 'complete' -or -not $status.snapshot_id) {
            throw 'Expected a complete backup on the next timed trigger'
        }
        $previousRun = Get-Content -LiteralPath $journal | ForEach-Object { $_ | ConvertFrom-Json } |
            Where-Object run_id -eq $unfinished[0].run_id | Select-Object -Last 1
        if ($status.run_id -eq $unfinished[0].run_id -or $previousRun.state -ne 'not' -or
            -not $previousRun.reconciled) {
            throw 'Next timed trigger did not reconcile the interrupted run as not committed'
        }
    } finally {
        if (-not $relay.HasExited) { $relay.Kill() }
        $relay.Dispose()
        if ($supervisor) { $supervisor.Dispose() }
        if ($worker) { $worker.Dispose() }
        if ($restoreEventLog) {
            $eventLog.IsEnabled = $false
            $eventLog.SaveChanges()
        }
        if ($backstopFacts) {
            foreach ($path in $backstopFacts.state.status_file, $backstopFacts.state.runs, $backstopFacts.state.journal) {
                if (Test-Path -LiteralPath $path) { Copy-Item -LiteralPath $path -Destination $fixtureLogs -Recurse }
            }
        }
    }
}

function Invoke-Sql([string]$Query) {
    $connection = [System.Data.SqlClient.SqlConnection]::new(
        'Server=.\SQLEXPRESS;Database=master;Integrated Security=True;Connect Timeout=10')
    try {
        $connection.Open()
        $command = $connection.CreateCommand()
        $command.CommandText = $Query
        $command.CommandTimeout = 120
        $command.ExecuteScalar()
    } finally {
        $connection.Dispose()
    }
}

try {
    Test-Case 'resolve hodd executable' { $script:hodd = (Resolve-Path -LiteralPath $Exe).Path }

    Test-Case 'download and verify pinned restic and rest-server' {
        $lines = Get-Content (Join-Path $PSScriptRoot 'interop-versions.env') |
            Where-Object { $_ -match '^[A-Z_]+=' }
        $versions = ConvertFrom-StringData ($lines -join "`n")
        $script:restic = Get-ReleaseTool 'restic' $versions.RESTIC_VERSION
        $script:restServer = Get-ReleaseTool 'rest-server' $versions.REST_SERVER_VERSION
    }

    Test-Case 'start loopback rest-server' {
        $startupLog = Join-Path $logs 'rest-server.stderr.txt'
        $script:server = Start-Process -FilePath $restServer -PassThru -ArgumentList @(
            '--listen', '127.0.0.1:0', '--no-auth', '--path', (Join-Path $root 'repository')
        ) -RedirectStandardOutput (Join-Path $logs 'rest-server.stdout.txt') -RedirectStandardError $startupLog
        for ($attempt = 0; $attempt -lt 50; $attempt++) {
            if ($server.HasExited) { throw "rest-server exited $($server.ExitCode)" }
            foreach ($line in (Get-Content -LiteralPath $startupLog)) {
                if ($line -match '^start server on (127\.0\.0\.1:[1-9][0-9]*)$') {
                    $script:url = "rest:http://$($Matches[1])/smoke/"
                    return
                }
            }
            Start-Sleep -Milliseconds 200
        }
        throw 'rest-server never listened'
    }

    Test-Case 'create source tree, explicit DACL, attributes and timestamps' {
        $null = New-Item -ItemType Directory (Join-Path $source 'nested\deeper') -Force
        $script:probe = Join-Path $source 'nested\deeper\metadata.txt'
        Set-Content -LiteralPath $probe -Value 'metadata and content'
        Set-Content -LiteralPath (Join-Path $source 'locked.txt') -Value 'exclusive handle'
        $acl = Get-Acl -LiteralPath $probe
        $sid = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, 'Read', 'Allow'))
        Set-Acl -LiteralPath $probe -AclObject $acl
        [IO.File]::SetAttributes($probe, [IO.FileAttributes]'Archive, Hidden')
        [IO.File]::SetCreationTimeUtc($probe, [datetime]'2001-02-03T04:05:06Z')
        [IO.File]::SetLastWriteTimeUtc($probe, [datetime]'2004-05-06T07:08:09Z')
        [IO.File]::SetLastAccessTimeUtc($probe, [datetime]'2011-12-13T14:15:16Z')
    }

    Test-Case 'set and read a real NTFS extended attribute' {
        Add-Type -Path (Join-Path $PSScriptRoot 'windows-ea.cs')
        [HoddSmokeEa]::Set($probe)
        if (-not [HoddSmokeEa]::HasProbe($probe)) { throw 'EA fixture did not round trip' }
    }

    if (-not $Sql) {
        Test-Case 'set an explicit SACL audit rule' {
            $acl = Get-Acl -LiteralPath $probe -Audit
            $sid = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
            $acl.AddAuditRule([Security.AccessControl.FileSystemAuditRule]::new($sid, 'Read', 'Success'))
            Set-Acl -LiteralPath $probe -AclObject $acl
            $script:auditSddl = (Get-Acl -LiteralPath $probe -Audit).GetSecurityDescriptorSddlForm('Audit')
            if ($auditSddl -notmatch 'AU;') { throw 'Expected an explicit audit rule' }
        }
    }

    Test-Case 'write VSS-required config and DPAPI password from stdin' {
        if (-not $url) { throw 'No test repository URL' }
        Write-E2eConfig $config @($source) $state
        $password | Invoke-LoggedHodd 'password-set' @('password', 'set', '--config', $config)
        # check-config reads the password file, so the facts come after it exists.
        $script:facts = Get-E2eFacts $config @($source) $state
    }

    Test-Case 'hodd init' { Invoke-Hodd 'init' }
    Test-Case 'hodd check-config' { Invoke-Hodd 'check-config' }
    Test-Case 'hodd vss-test' { Invoke-Hodd 'vss-test' }

    if ($Sql) {
        . (Join-Path $PSScriptRoot 'windows-sql.ps1')
    } else {
        Test-Case 'hold source file with share mode zero' {
            $script:held = [IO.File]::Open((Join-Path $source 'locked.txt'), 'Open', 'ReadWrite', 'None')
        }
        Test-Case 'hodd backup --dry-run' {
            try {
                Invoke-Hodd 'backup' @('--dry-run')
                $result = Read-Status
                if ($result.commit -ne 'not' -or $result.exit_code -ne 0 -or $result.vss_release -ne 'aborted' -or
                    $result.cleanup -ne 'ok') {
                    throw 'Expected a clean dry run with an aborted VSS set'
                }
            } finally {
                if ($facts -and (Test-Path -LiteralPath $facts.state.status_file)) {
                    Copy-Item -LiteralPath $facts.state.status_file -Destination (Join-Path $logs 'dry-run-status.json')
                }
            }
        }
        Test-Case 'hodd backup while a source file is locked' {
            if (-not $held) { throw 'The exclusive handle was not acquired' }
            [IO.File]::SetLastAccessTimeUtc($probe, [datetime]'2011-12-13T14:15:16Z')
            Invoke-Hodd 'backup' @('-v')
            $script:backup = Assert-Backup
            # The worker's debug line proves its stderr reaches the run log through the
            # supervisor's relay, tagged with the run.
            $runLog = Get-Content -Raw -LiteralPath (Join-Path $facts.state.runs "$($backup.run_id)\hodd.log")
            if ($runLog -notmatch "run $($backup.run_id) hodd\[\d+\] debug: worker: running job for run") {
                throw 'Run log has no relayed worker line'
            }
            Copy-Item -LiteralPath $facts.state.status_file -Destination (Join-Path $logs 'backup-status.json')
        }
        if ($held) { $held.Dispose(); $held = $null }
        Test-Case 'hodd status' { Invoke-Hodd 'status' @('--json') }
        Test-Case 'hodd snapshots' { Invoke-Hodd 'snapshots' @('--json') }
        . (Join-Path $PSScriptRoot 'windows-cache.ps1')

        $env:RESTIC_REPOSITORY = $url
        $env:RESTIC_PASSWORD = $password
        Test-Case 'stock restic check --read-data' { Invoke-Native $restic @('check', '--read-data') }
        Test-Case 'stock restic restore' {
            if (-not $backup.snapshot_id) { throw 'No successful backup snapshot' }
            Invoke-Native $restic @('restore', $backup.snapshot_id, '--target', $restore)
            $script:restoredSource = Join-Path $restore ($source.Substring(0, 1) + $source.Substring(2))
            $script:restoredAccess = [IO.File]::GetLastAccessTimeUtc(
                (Join-Path $restoredSource 'nested\deeper\metadata.txt'))
        }
        Test-Case 'restored paths and file contents' {
            if (-not $restoredSource) { throw 'No restored tree' }
            . (Join-Path $repoRoot 'ps/smoke-compare.ps1')
            Compare-SmokeTree $source $restoredSource -Contents
        }
        Test-Case 'restored owner and DACL' {
            if (-not $restoredSource) { throw 'No restored tree' }
            . (Join-Path $repoRoot 'ps/smoke-compare.ps1')
            Compare-SmokeTree $source $restoredSource -Acl
        }
        Test-Case 'restored attributes and timestamps' {
            if (-not $restoredSource) { throw 'No restored tree' }
            $copy = Join-Path $restoredSource 'nested\deeper\metadata.txt'
            $original = Get-Item -LiteralPath $probe -Force
            $restored = Get-Item -LiteralPath $copy -Force
            foreach ($property in 'Attributes', 'CreationTimeUtc', 'LastWriteTimeUtc') {
                if ($original.$property -ne $restored.$property) {
                    throw "$property differs - source $($original.$property), restore $($restored.$property)"
                }
            }
            # Like stock restic by default, hodd records mtime in the atime field.
            if ($script:restoredAccess -ne $original.LastWriteTimeUtc) {
                throw "Restored last-access time differs from recorded mtime - $script:restoredAccess"
            }
        }
        Test-Case 'restored SACL' {
            if (-not $restoredSource -or -not $auditSddl) { throw 'No restored tree or explicit audit fixture' }
            $copy = Join-Path $restoredSource 'nested\deeper\metadata.txt'
            $actual = (Get-Acl -LiteralPath $copy -Audit).GetSecurityDescriptorSddlForm('Audit')
            if ($actual -cne $auditSddl) { throw "SACL differs - source $auditSddl, restore $actual" }
        }
        Test-Case 'restored extended attribute' {
            if (-not $restoredSource -or -not [HoddSmokeEa]::HasProbe(
                    (Join-Path $restoredSource 'nested\deeper\metadata.txt'))) {
                throw 'Expected HODD.PROBE EA with the original bytes'
            }
        }

        Test-Case 'register and run scheduled backup as SYSTEM' {
            $script:provider = $facts.event_log.source
            $previous = (Read-Status).run_id
            & (Join-Path $repoRoot 'ps/register-task.ps1') -At ((Get-Date).AddHours(8).ToString('HH:mm')) `
                -Exe $hodd -Config $config -TaskName $taskName
            $before = (Get-ScheduledTaskInfo -TaskName $taskName -TaskPath $taskPath).LastRunTime
            Start-ScheduledTask -TaskName $taskName -TaskPath $taskPath
            $info = Wait-ScheduledTaskRun $before ((Get-Date).AddMinutes(6))
            if ($info.LastTaskResult -ne 0) { throw "Task exit $($info.LastTaskResult)" }
            $status = Read-Status
            if (-not $status.run_id -or $status.run_id -eq $previous) { throw 'Expected fresh scheduled status' }
            $script:scheduled = Assert-Backup $status
            # The production action records its finish in the run log.
            $runLog = Get-Content -Raw -LiteralPath (Join-Path $facts.state.runs "$($status.run_id)\hodd.log")
            if ($runLog -notmatch "run $($status.run_id) hodd\[\d+\] info: finished: exit 0") {
                throw 'Scheduled run log has no finish record for its run'
            }
        }

        Test-Case 'Application event renders scheduled status JSON' {
            if (-not $scheduled) { throw 'No successful scheduled run status' }
            $elapsed = [long]([datetime]::UtcNow - $started).TotalMilliseconds + 1000
            $query = "*[System[Provider[@Name='$provider'] and TimeCreated[timediff(@SystemTime) <= $elapsed]]]"
            $events = Get-WinEvent -LogName Application -FilterXPath $query
            $record = $events | Where-Object { $_.Properties.Value -like "*$($scheduled.run_id)*" } |
                Select-Object -First 1
            if (-not $record) { throw "No event for run $($scheduled.run_id)" }
            $message = $record.Message
            $message | Set-Content (Join-Path $logs 'scheduled-event.txt')
            $rendered = $message | ConvertFrom-Json -ErrorAction Stop
            if ($rendered.run_id -ne $scheduled.run_id -or $rendered.snapshot_id -ne $scheduled.snapshot_id) {
                throw 'Rendered event does not match status.json'
            }
        }

        Test-Case 'scheduled backup refuses an outgrown registration before hooks' {
            if (-not $scheduled) { throw 'No successful baseline for the existing registration' }
            $marker = Join-Path $root 'after-hook-ran'
            $hook = Join-Path $root 'after.ps1'
            "Set-Content -LiteralPath '$marker' -Value 'ran'" | Set-Content -LiteralPath $hook
            $argv = ConvertTo-Json -Compress -InputObject @(
                (Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hook)
            try {
                Write-E2eConfig $config @($source) $state '6m' $url @"
[[hook]]
name = "after"
when = "always-after"
command = $argv
timeout = "15s"
"@
                $grown = Get-E2eFacts $config @($source) $state
                $before = (Get-ScheduledTaskInfo -TaskName $taskName -TaskPath $taskPath).LastRunTime
                # The scheduler reports LastRunTime at whole-second resolution.
                if ((Get-Date) -lt $before.AddSeconds(1)) { Start-Sleep -Seconds 1 }
                Start-ScheduledTask -TaskName $taskName -TaskPath $taskPath
                $info = Wait-ScheduledTaskRun $before ((Get-Date).AddSeconds(45))
                $status = Read-Status
                $status | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath (Join-Path $logs 'scheduled-refusal.json')
                $needed = [regex]::Escape("at least $($grown.task_time_limit_minutes) min")
                $registered = [regex]::Escape("$($facts.task_time_limit_minutes) min")
                if ($info.LastTaskResult -ne $grown.exit_codes.fatal -or
                    $status.exit_code -ne $grown.exit_codes.fatal -or
                    -not $status.run_id -or $status.run_id -eq $scheduled.run_id -or
                    $status.commit -ne 'not' -or $status.host -or
                    $status.last_success.snapshot_id -ne $scheduled.snapshot_id -or $status.hooks -or
                    (Test-Path -LiteralPath $marker) -or
                    ($status | ConvertTo-Json -Depth 12 -Compress) -notmatch
                        "$needed, but the task was registered with $registered") {
                    throw 'Expected a fresh fatal time-limit refusal with no hooks and the prior snapshot preserved'
                }
                $journalEntry = Get-Content -LiteralPath $facts.state.journal |
                    ForEach-Object { $_ | ConvertFrom-Json } |
                    Where-Object run_id -eq $status.run_id | Select-Object -Last 1
                if ($journalEntry.state -ne 'not') { throw 'Expected the refusal to be journaled as not committed' }
            } finally {
                Write-E2eConfig $config @($source) $state
            }
        }

        Test-Case 'junction encoding agrees with stock restic' {
            $dir = (New-Item -ItemType Directory (Join-Path $root 'junction-source')).FullName
            $target = (New-Item -ItemType Directory (Join-Path $root 'junction-target')).FullName
            Set-Content -LiteralPath (Join-Path $target 'must-not-follow.txt') -Value 'outside the root'
            $null = New-Item -ItemType Junction -Path (Join-Path $dir 'junction') -Target $target
            $cfg = Join-Path $root 'junction.toml'
            $junctionState = Join-Path $root 'junction-state'
            Write-E2eConfig $cfg @($dir) $junctionState
            $statusPath = (Get-E2eFacts $cfg @($dir) $junctionState).state.status_file
            try {
                Invoke-LoggedHodd 'junction-backup' @('backup', '--config', $cfg)
            } finally {
                if (Test-Path -LiteralPath $statusPath) {
                    Copy-Item -LiteralPath $statusPath -Destination (Join-Path $logs 'junction-status.json')
                }
            }
            $hoddSnapshot = (Get-Content -LiteralPath $statusPath -Raw | ConvertFrom-Json).snapshot_id
            $resticEvents = @(Invoke-Native $restic @('backup', '--json', $dir) |
                ForEach-Object { $_ | ConvertFrom-Json })
            $resticSnapshot = ($resticEvents | Where-Object message_type -eq 'summary').snapshot_id
            if (-not $hoddSnapshot -or -not $resticSnapshot) { throw 'Missing a junction fixture snapshot' }
            $relative = '/' + $dir.Substring(0, 1) + $dir.Substring(2).Replace('\', '/')
            $nodes = foreach ($id in $hoddSnapshot, $resticSnapshot) {
                $raw = (Invoke-Native $restic @('cat', 'tree', "${id}:$relative")) -join "`n"
                $raw | Set-Content -LiteralPath (Join-Path $logs "junction-$id.json")
                ($raw | ConvertFrom-Json).nodes | Where-Object name -eq 'junction'
            }
            if (@($nodes).Count -ne 2 -or $nodes[0].type -ne 'symlink' -or $nodes[1].type -ne 'symlink' -or
                $nodes[0].linktarget -cne $nodes[1].linktarget -or -not $nodes[0].linktarget) {
                throw "Junction node or target differs from stock restic - $($nodes | ConvertTo-Json -Compress)"
            }
        }

        Test-Case 'worker and hook process lifecycle' {
            # The hook cases run the release exe; only the worker-hang cases need the driver.
            if (-not $DriverExe) { throw 'Supply -DriverExe, the hodd-test driver' }
            $driver = (Resolve-Path -LiteralPath $DriverExe).Path
            $ps = Join-Path $PSHOME 'pwsh.exe'
            $scriptFile = Join-Path $PSScriptRoot 'windows-lifecycle.ps1'
            $arguments = "-NoProfile -NonInteractive -File `"$scriptFile`" -Exe `"$hodd`" -DriverExe `"$driver`" " +
                "-Root `"$root`" -Logs `"$logs`""
            $harness = Start-Process -FilePath $ps -ArgumentList $arguments -PassThru `
                -RedirectStandardOutput (Join-Path $logs 'lifecycle.txt') `
                -RedirectStandardError (Join-Path $logs 'lifecycle.stderr.txt')
            try {
                if (-not $harness.WaitForExit(240000)) { throw 'Lifecycle harness timed out' }
                Get-Content -LiteralPath (Join-Path $logs 'lifecycle.txt')
                if ($harness.ExitCode -ne 0) { throw "Lifecycle harness exited $($harness.ExitCode)" }
            } finally {
                if (-not $harness.HasExited) { $harness.Kill($true) }
                $harness.Dispose()
            }
        }

        foreach ($filter in 'atomic_file_tests', 'backend::cache::tests', 'backend::layout::tests') {
            Test-Case "NTFS $filter" {
                Invoke-Native 'cargo' @('test', '--locked', '-p', 'hodd-repo', '--lib', $filter, '--', '--nocapture') |
                    Tee-Object -FilePath (Join-Path $logs (($filter -replace '::', '-') + '.txt')) |
                    Out-Host
            }
        }

        Test-Case 'Task Scheduler time limit ends the supervisor and worker and allows the next timed trigger' {
            Test-ScheduledBackstop
        }
    }
} finally {
    if ($held) { $held.Dispose() }
    Test-Case 'collect run status and logs' {
        if (-not $facts) { throw 'No config facts; the state directory was not collected' }
        foreach ($path in @($facts.state.status_file, $facts.state.runs)) {
            if (Test-Path -LiteralPath $path) { Copy-Item -LiteralPath $path -Destination $logs -Recurse -Force }
        }
    }
    Test-Case 'export Windows events' {
        $milliseconds = [long]([datetime]::UtcNow - $started).TotalMilliseconds + 1000
        $query = "*[System[TimeCreated[timediff(@SystemTime) <= $milliseconds]]]"
        foreach ($channel in 'Application', 'System') {
            Invoke-Native 'wevtutil.exe' @('epl', $channel, (Join-Path $logs "$channel.evtx"), "/q:$query", '/ow:true')
        }
    }
    Test-Case 'clean up scheduled task' {
        $task = Get-ScheduledTask -TaskName $taskName -TaskPath $taskPath -ErrorAction SilentlyContinue
        if ($task) {
            if ($task.State -in 'Running', 'Queued') { $task | Stop-ScheduledTask }
            $task | Unregister-ScheduledTask -Confirm:$false
        }
    }
    if ($server -and -not $server.HasExited) { $server.Kill() }
    Remove-Item Env:RESTIC_PASSWORD, Env:RESTIC_REPOSITORY -ErrorAction SilentlyContinue
    Stop-Transcript | Out-Null
}
if ($script:failures) { exit 1 }
exit 0
