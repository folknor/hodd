#Requires -Version 7.2
#Requires -RunAsAdministrator
param(
    [Parameter(Mandatory)][string]$Exe,
    # The hodd-test driver (test-seams build), for the worker-hang lifecycle cases only.
    [string]$DriverExe,
    # hodd-fixture, for permissions, extended attributes and console events. Not used with -Sql.
    [string]$FixtureExe,
    [Parameter(Mandatory)][string]$LogDirectory,
    [switch]$Sql
)

$ErrorActionPreference = 'Stop'
# A renamed variable has to fail here. Version 3 would also refuse to read an absent property, and
# these scripts read optional ones: of restic nodes, journal entries and event records.
Set-StrictMode -Version 1
$PSNativeCommandUseErrorActionPreference = $false
$repoRoot = Split-Path $PSScriptRoot
Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1') -Force
Import-Module (Join-Path $repoRoot 'ps/HoddSmoke.psm1') -Force

$logs = (New-Item -Force -ItemType Directory $LogDirectory).FullName
$root = (New-Item -ItemType Directory (Join-Path $env:SystemDrive "\hodd-e2e-$([guid]::NewGuid())")).FullName
$source = Join-Path $root 'source tree'
$config = Join-Path $root 'hodd config.toml'
$state = Join-Path $root 'state'
$passwordFile = Join-Path $root 'repo-password.dpapi'
# The same password for stock restic. Removed at the end of the run.
$resticPasswordFile = Join-Path $root 'restic-password.txt'
$restore = Join-Path $root 'restore'
$password = [guid]::NewGuid().ToString()
$started = [datetime]::UtcNow
$taskName = "hodd E2E $([guid]::NewGuid())"
$taskPath = '\hodd\'
# Set by cases that can fail while what reads these still runs, so the readers check them. What
# only a required case sets is not listed here.
$facts = $null
$server = $null
$held = $null
$longPayload = $null
$auditSddl = $null

function Invoke-Hodd([string]$Command, [string[]]$Extra = @()) {
    Invoke-LoggedHodd -Exe $hodd -Logs $logs -Label $Command -Arguments (@($Command, '--config', $config) + $Extra)
}

# Starts an append-only rest-server on the loopback and returns its process and address.
function Start-RestServer([string]$Label, [string[]]$Options) {
    $startupLog = Join-Path $logs "$Label.stderr.txt"
    $process = Start-Process -FilePath $restServer -PassThru -ArgumentList (
        @('--listen', '127.0.0.1:0', '--append-only') + $Options
    ) -RedirectStandardOutput (Join-Path $logs "$Label.stdout.txt") -RedirectStandardError $startupLog
    try {
        for ($attempt = 0; $attempt -lt 50; $attempt++) {
            if ($process.HasExited) { throw "$Label exited $($process.ExitCode)" }
            foreach ($line in (Get-Content -LiteralPath $startupLog)) {
                if ($line -match '^start server on (127\.0\.0\.1:[1-9][0-9]*)$') {
                    return @{ process = $process; address = $Matches[1] }
                }
            }
            Start-Sleep -Milliseconds 200
        }
        throw "$Label never listened"
    } catch {
        if (-not $process.HasExited) { $process.Kill() }
        throw
    }
}

# Facts of a rendered config, checked against what was asked of it.
function Get-E2eFacts([string]$Path, [string[]]$Roots, [string]$StateDir) {
    $result = Get-HoddConfigFacts $hodd $Path
    Assert-HoddConfigFacts $result $Roots $StateDir
    $result
}

function Read-Status { Read-HoddStatus $facts }

# Read the fixture root node and recurse by subtree ID so names need no path quoting.
function Read-FixtureNodes([string]$Repository, [string]$Tree, [string]$Parent, [string]$OnlyName, $Nodes) {
    $kind = if ($OnlyName) { 'tree' } else { 'blob' }
    $raw = (Invoke-Native $restic @('--repo', $Repository, '--password-file', $resticPasswordFile, 'cat', $kind, $Tree)) -join "`n"
    foreach ($node in ($raw | ConvertFrom-Json -AsHashtable).nodes) {
        if ($OnlyName -and $node.name -cne $OnlyName) { continue }
        $path = "$Parent/$($node.name)"
        $Nodes.Add($path, $node)
        if ($node.type -eq 'dir') {
            if (-not $node.subtree) { throw "Missing subtree ID at $path" }
            Read-FixtureNodes $Repository $node.subtree $path '' $Nodes
        }
    }
}

function Get-ComparableNode($Node) {
    $generic = $Node.generic_attributes
    $creation = $generic.'windows.creation_time'
    $descriptor = $generic.'windows.security_descriptor'
    $sddl = if ($descriptor) {
        $sd = [Security.AccessControl.RawSecurityDescriptor]::new([Convert]::FromBase64String($descriptor), 0)
        $sd.GetSddlForm([Security.AccessControl.AccessControlSections]'Owner, Group, Audit')
    }
    # Stock restic's Windows stat truncates mtime and atime to seconds and uses
    # mtime as ctime. Compare Windows metadata by value and the SD in SDDL. The DACL is
    # compared with the live object instead, since restic can lack its inheritance marks.
    [ordered]@{
        type = $Node.type
        size = [long]$Node.size
        mtime = ([datetimeoffset]$Node.mtime).ToUnixTimeSeconds()
        atime = ([datetimeoffset]$Node.atime).ToUnixTimeSeconds()
        linktarget = $Node.linktarget
        linktarget_raw = $Node.linktarget_raw
        file_attributes = $generic.'windows.file_attributes'
        creation_low = $creation.LowDateTime
        creation_high = $creation.HighDateTime
        security_descriptor = $sddl
        extended_attributes = @($Node.extended_attributes | Sort-Object -CaseSensitive name |
            ForEach-Object { [ordered]@{ name = $_.name; value = $_.value } })
    }
}

# The recorded DACL, in the form Get-Acl gives for the same descriptor.
function Get-NodeAccess($Node) {
    $descriptor = $Node.generic_attributes.'windows.security_descriptor'
    if (-not $descriptor) { return }
    $sd = [Security.AccessControl.CommonSecurityDescriptor]::new(
        $Node.type -eq 'dir', $false, [Convert]::FromBase64String($descriptor), 0)
    $sd.GetSddlForm([Security.AccessControl.AccessControlSections]::Access)
}

function Compare-StockResticTree {
    if (-not $longPayload) { throw 'Missing the payload fixture' }
    $encoding = [Console]::OutputEncoding
    try {
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        # Use an independent repository so stock restic cannot reuse hodd's nodes.
        $oracle = $url -replace '/smoke/$', '/oracle/'
        Invoke-Native $restic @('--repo', $oracle, '--password-file', $resticPasswordFile, 'init') | Out-Host
        $events = @(Invoke-Native $restic @('--repo', $oracle, '--password-file', $resticPasswordFile, 'backup', '--json', $source) |
            ForEach-Object { $_ | ConvertFrom-Json })
        $stockId = ($events | Where-Object message_type -eq 'summary').snapshot_id
        if (-not $stockId) { throw 'Missing stock restic snapshot ID' }

        $parent = ConvertTo-ResticPath $root
        $name = [IO.Path]::GetFileName($source)
        $actual = [Collections.Generic.Dictionary[string,object]]::new([StringComparer]::Ordinal)
        $expected = [Collections.Generic.Dictionary[string,object]]::new([StringComparer]::Ordinal)
        Read-FixtureNodes $url "$($backup.snapshot_id):$parent" '' $name $actual
        Read-FixtureNodes $oracle "${stockId}:$parent" '' $name $expected
    } finally {
        [Console]::OutputEncoding = $encoding
    }
    ConvertTo-Json -InputObject $actual -Depth 16 | Set-Content -LiteralPath (Join-Path $logs 'tree-hodd.json')
    ConvertTo-Json -InputObject $expected -Depth 16 | Set-Content -LiteralPath (Join-Path $logs 'tree-restic.json')

    $payload = "/$name/" + [IO.Path]::GetRelativePath($source, $longPayload).Replace('\', '/')
    if (-not $actual.ContainsKey($payload) -or @($actual[$payload].content).Count -lt 2) {
        throw 'Expected the hodd payload node to reference multiple data blobs'
    }
    $unmarked = [Collections.Generic.List[string]]::new()
    $differences = foreach ($path in (@($actual.Keys) + @($expected.Keys) | Sort-Object -CaseSensitive -Unique)) {
        if (-not $actual.ContainsKey($path) -or -not $expected.ContainsKey($path)) {
            "$path is missing from one tree"
            continue
        }
        $a = Get-ComparableNode $actual[$path]
        $b = Get-ComparableNode $expected[$path]
        if ($null -eq $a.file_attributes -or $null -eq $b.file_attributes) {
            "$path is missing windows.file_attributes"
        }
        foreach ($key in $a.Keys) {
            $left = ConvertTo-Json -InputObject $a[$key] -Depth 6 -Compress
            $right = ConvertTo-Json -InputObject $b[$key] -Depth 6 -Compress
            if ($left -cne $right) { "$path $key differs (hodd $left, restic $right)" }
        }
        # Neither records a descriptor for a link.
        if ($a.type -ne 'symlink') {
            $recorded = Get-NodeAccess $actual[$path]
            $live = (Get-Acl -LiteralPath (Join-Path $root $path)).GetSecurityDescriptorSddlForm('Access')
            if ($recorded -cne $live) { "$path DACL differs (hodd $recorded, live $live)" }
            if ((Get-NodeAccess $expected[$path]) -cne $live) { $unmarked.Add($path) }
        }
    }
    # Get-NodeAccess can merge entries. These are the recorded ones as they are.
    foreach ($fixture in @(
            @('unmarked', '^D:P(AI)?\(A;OICI;FA;;;SY\)\(A;OICI;0x1301bf;;;BA\)$'),
            @('unmarked/file.txt', '^D:(AI)?\(A;ID;FA;;;SY\)\(A;ID;0x1301bf;;;BA\)$'),
            @('unmarked/mixed.txt', '^D:(AI)?\(A;;0x1200a9;;;BA\)\(A;ID;FA;;;SY\)\(A;ID;0x1301bf;;;BA\)$'))) {
        $descriptor = $actual["/$name/$($fixture[0])"].generic_attributes.'windows.security_descriptor'
        $raw = [Security.AccessControl.RawSecurityDescriptor]::new([Convert]::FromBase64String($descriptor), 0)
        $sddl = $raw.GetSddlForm([Security.AccessControl.AccessControlSections]::Access)
        if ($sddl -notmatch $fixture[1]) { throw "Unexpected recorded DACL for $($fixture[0]) - $sddl" }
        # Restic reads once, as hodd used to. If that is enough here, the fixture proves nothing.
        if ("/$name/$($fixture[0])" -cnotin $unmarked) {
            throw "Stock restic recorded the inheritance marks of $($fixture[0]), so the defect was not reproduced"
        }
    }
    Write-Host "Stock restic's DACL differs from the live one at $($unmarked.Count) paths: $($unmarked -join ', ')"
    if ($differences) {
        $differences | Set-Content -LiteralPath (Join-Path $logs 'tree-differences.txt')
        throw "Node metadata differs at $(@($differences).Count) fields or paths. See tree-differences.txt"
    }
    foreach ($link in 'junction', 'symlink') {
        if (-not $actual.ContainsKey("/$name/$link") -or $actual["/$name/$link"].type -ne 'symlink' -or
            -not $actual["/$name/$link"].linktarget) {
            throw "Expected $link to be recorded as a symlink with a target"
        }
    }
    Write-Host "Compared $($actual.Count) source nodes with stock restic"
}

# Whether the status belongs to a new run that ended as the task did.
function Test-ScheduledRunStatus($TaskInfo, [string]$PreviousRunId) {
    $status = Read-Status
    [bool]$status.run_id -and $status.run_id -ne $PreviousRunId -and $status.exit_code -eq $TaskInfo.LastTaskResult
}

function Test-FixtureSmoke {
    $outside = (New-Item -ItemType Directory (Join-Path $root 'configured-root')).FullName
    Set-Content -LiteralPath (Join-Path $outside 'sentinel.txt') -Value 'must stay outside the smoke snapshot'
    $cfg = Join-Path $root 'fixture-smoke.toml'
    Write-HoddTestConfig @configInputs -Path $cfg -Roots $outside -StateDir (Join-Path $root 'fixture-smoke-state')
    # A server with logins, each kept to the prefix of its own name.
    $user = 'fixture-only'
    $secret = "http-$([guid]::NewGuid())"
    $hash = [Convert]::ToBase64String(
        [Security.Cryptography.SHA1]::HashData([Text.Encoding]::UTF8.GetBytes($secret)))
    $accounts = Join-Path $root 'htpasswd'
    Set-Content -LiteralPath $accounts -Value "${user}:{SHA}$hash" -Encoding utf8NoBOM
    $httpPasswordFile = Join-Path $root 'http-password.txt'
    Set-Content -LiteralPath $httpPasswordFile -Value $secret -Encoding utf8NoBOM
    $loginServer = Start-RestServer 'rest-server-login' @(
        '--private-repos', '--htpasswd-file', $accounts, '--path', (Join-Path $root 'login-repository'))
    try {
        $repo = "rest:http://$($loginServer.address)/$user/"
        $options = @('--repo', $repo, '--password-file', $resticPasswordFile)
        $env:RESTIC_REST_USERNAME = $user
        $env:RESTIC_REST_PASSWORD = $secret
        Invoke-Native $restic ($options + 'init') | Out-Host

        # The smoke inherits another server's login, which it must not offer to this one.
        $env:RESTIC_REST_USERNAME = 'production'
        $env:RESTIC_REST_PASSWORD = 'production-password'
        $smoke = Join-Path $repoRoot 'ps/server-smoke.ps1'
        $lines = @(Invoke-Native (Join-Path $PSHOME 'pwsh.exe') @(
            '-NoProfile', '-NonInteractive', '-File', $smoke, '-Exe', $hodd, '-Config', $cfg,
            '-FixtureOnly', '-ResticExe', $restic, '-ResticPasswordFile', $resticPasswordFile,
            '-TestRepositoryUrl', $repo, '-TestHttpUser', $user, '-TestHttpPasswordFile', $httpPasswordFile
        ) | Tee-Object -FilePath (Join-Path $logs 'fixture-smoke.txt'))

        $env:RESTIC_REST_USERNAME = $user
        $env:RESTIC_REST_PASSWORD = $secret
        Assert-FixtureSmoke $lines $options $secret

        # Only the disposable sentinel is in the configured roots. The full range
        # must restore the small snapshot even though the full one is newer.
        $range = @(Invoke-Native (Join-Path $PSHOME 'pwsh.exe') @(
            '-NoProfile', '-NonInteractive', '-File', $smoke, '-Exe', $hodd, '-Config', $cfg,
            '-Through', 'Restore', '-ResticExe', $restic, '-ResticPasswordFile', $resticPasswordFile,
            '-TestRepositoryUrl', $repo, '-TestHttpUser', $user, '-TestHttpPasswordFile', $httpPasswordFile
        ) | Tee-Object -FilePath (Join-Path $logs 'range-smoke.txt'))
        $steps = 'CheckConfig', 'CheckSystem', 'VssTest', 'DryRun', 'SmallBackup', 'FullBackup', 'Restore'
        if (($range -match '^PASS ' -join ',') -ne "PASS $($steps -join ',PASS ')" -or
            !($range -match '^Compared 2 entries from ')) {
            throw 'Expected the full smoke sequence and a successful fixture comparison'
        }
        $zip = ($range -match '^Diagnostic zip ')[0] -replace '^Diagnostic zip ', ''
        $diagnostics = Join-Path $root 'range-diagnostics'
        Expand-Archive -LiteralPath $zip -DestinationPath $diagnostics
        $status = Get-Content -LiteralPath (Join-Path $diagnostics 'logs/FullBackup-status.json') -Raw | ConvertFrom-Json
        Assert-CompleteBackup $status
        $sentinel = ConvertTo-ResticPath (Join-Path $outside 'sentinel.txt')
        if ((Invoke-Native $restic ($options + @('ls', $status.snapshot_id, $sentinel))) -cnotcontains $sentinel) {
            throw 'FullBackup did not include the configured root sentinel'
        }
    } finally {
        Remove-Item Env:RESTIC_REST_USERNAME, Env:RESTIC_REST_PASSWORD -ErrorAction SilentlyContinue
        if (-not $loginServer.process.HasExited) { $loginServer.process.Kill() }
        Remove-Item -LiteralPath $httpPasswordFile -Force -ErrorAction SilentlyContinue
    }
}

function Assert-FixtureSmoke([string[]]$lines, [string[]]$options, [string]$secret) {
    if (($lines -match '^PASS ' -join ',') -ne 'PASS SmallBackup,PASS Restore' -or
        !($lines -match '^Compared 2 entries from ')) {
        throw 'Expected only SmallBackup and a successful fixture comparison'
    }
    $zip = ($lines -match '^Diagnostic zip ')[0] -replace '^Diagnostic zip ', ''
    $work = Split-Path $zip
    if (!(Test-Path -LiteralPath $zip -PathType Leaf) -or @(Get-ChildItem -LiteralPath $work -Force).Count -ne 1) {
        throw 'Expected cleanup to leave only the diagnostic zip'
    }
    $unpacked = Join-Path $root 'fixture-diagnostics'
    Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
    $secrets = $secret, 'production-password'
    if (($lines | Select-String -SimpleMatch $secrets -List) -or
        (Get-ChildItem -LiteralPath $unpacked -File -Recurse | Select-String -SimpleMatch $secrets -List)) {
        throw 'The smoke shows an HTTP password in its output or diagnostic zip'
    }
    $status = Get-Content -LiteralPath (Join-Path $unpacked 'logs/SmallBackup-status.json') -Raw | ConvertFrom-Json
    Assert-CompleteBackup $status
    $json = Invoke-Native $restic ($options + @('snapshots', '--json'))
    $snapshots = ConvertFrom-Json -InputObject ($json -join "`n") -NoEnumerate
    if ($snapshots.Count -ne 1 -or $snapshots[0].id -ne $status.snapshot_id) {
        throw 'Expected exactly the small snapshot in the smoke repository'
    }
    $nodes = Invoke-Native $restic ($options + @('ls', '--json', $status.snapshot_id)) |
        ForEach-Object { $_ | ConvertFrom-Json }
    $files = @($nodes | Where-Object type -eq 'file')
    if ($files.Count -ne 1 -or $files[0].name -ne 'probe.txt' -or $nodes.name -contains 'sentinel.txt') {
        throw 'Expected the default probe alone, without the configured root sentinel'
    }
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
        $backstopInputs = $configInputs + @{ Path = $cfg; Roots = $source; StateDir = $backstopState }
        Write-HoddTestConfig @backstopInputs -Repository $relayUrl -Vss 'off' -Extra @"
[[hook]]
name = "arm-rest-stall"
when = "before-snapshot"
command = $argv
on-failure = "abort"
timeout = "15s"
"@
        $backstopFacts = Get-E2eFacts $cfg @($source) $backstopState
        & (Join-Path $repoRoot 'ps/register-task.ps1') -At ((Get-Date).AddHours(8).ToString('HH:mm')) `
            -Exe $hodd -Config $cfg -TaskName $taskName -TaskPath $taskPath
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
        # Two real triggers a while apart, so LastRunTime does advance here.
        $ended = Wait-HoddTask $taskName $taskPath ($second.AddSeconds(-35) - (Get-Date)) {
            param($info)
            $info.LastRunTime -gt $before
        }
        if ($ended.LastTaskResult -eq 0) { throw 'Expected the scheduler to stop the stalled run' }
        # Every scheduler event for this task, kept for diagnosis. Event 329 (timeout stop)
        # appears when the scheduler has to end the task; a run that exits on the graceful
        # stop can leave none.
        $taskEvents = @(Get-WinEvent -FilterHashtable @{ LogName = $channel; StartTime = $first.AddSeconds(-1) } -ErrorAction SilentlyContinue |
            Where-Object { $_.Properties.Value -contains "$taskPath$taskName" })
        $taskEvents | ForEach-Object { "$($_.TimeCreated.ToString('o')) $($_.Id) $($_.Message)" } |
            Set-Content -LiteralPath (Join-Path $fixtureLogs 'task-events.txt')
        $timedOut = @($taskEvents | Where-Object Id -eq 329).Count -gt 0
        if (-not $supervisor.WaitForExit(5000) -or -not $worker.WaitForExit(5000)) {
            throw 'Supervisor or worker survived the scheduler timeout'
        }
        # The scheduler first tries a graceful stop, so hodd may or may not publish the
        # stalled run's outcome before it ends. Either way that run never committed.
        $journal = $backstopFacts.state.journal
        $entries = @(Get-Content -LiteralPath $journal | ForEach-Object { $_ | ConvertFrom-Json })
        $stalledIds = @($entries | Where-Object state -eq 'started' | ForEach-Object run_id | Sort-Object -Unique)
        if ($stalledIds.Count -ne 1) { throw "Expected one stalled run in the journal, got $($stalledIds.Count)" }
        $stalledId = $stalledIds[0]
        $stalledLast = $entries | Where-Object run_id -eq $stalledId | Select-Object -Last 1
        if (Test-Path -LiteralPath $backstopFacts.state.status_file) {
            Copy-Item -LiteralPath $backstopFacts.state.status_file -Destination (Join-Path $fixtureLogs 'stalled-status.json')
            $stalled = Read-HoddStatus $backstopFacts
            $published = $backstopFacts.exit_codes.fatal, $backstopFacts.exit_codes.interrupted
            if ($stalled.run_id -ne $stalledId -or $stalled.commit -ne 'not' -or $stalled.snapshot_id -or
                $stalled.cleanup -ne 'ok' -or $stalled.exit_code -notin $published -or $stalledLast.state -ne 'not') {
                throw "Unexpected status for the stopped run - $($stalled | ConvertTo-Json -Depth 10 -Compress)"
            }
            # Without a timeout event, the timing shows who stopped it: the one-minute task
            # limit, far short of hodd's own five-minute max-runtime.
            $elapsed = ([datetimeoffset]$stalled.finished - [datetimeoffset]$stalled.started).TotalSeconds
            if (-not $timedOut -and ($elapsed -lt 50 -or $elapsed -gt 120)) {
                throw "No timeout event, and the run ended after $elapsed s, not at the task limit"
            }
        } elseif ($stalledLast.state -notin 'started', 'not') {
            # The outcome is journaled before status is written, so `not` can stand alone.
            throw "Stopped before publishing, yet the journal says $($stalledLast.state)"
        } elseif (-not $timedOut) {
            throw 'Stopped before publishing, yet the scheduler logged no timeout event'
        }

        Write-HoddTestConfig @backstopInputs -Repository $relayUrl -Vss 'off'
        Remove-Item -LiteralPath $gate
        $recovered = Wait-HoddTask $taskName $taskPath ($second.AddMinutes(2) - (Get-Date)) {
            param($info)
            $info.LastRunTime -gt $ended.LastRunTime
        }
        if ($recovered.LastTaskResult -ne 0) { throw "Next timed trigger exited $($recovered.LastTaskResult)" }
        $status = Read-HoddStatus $backstopFacts
        if ($status.exit_code -ne 0 -or $status.commit -ne 'committed' -or
            $status.quality -ne 'complete' -or -not $status.snapshot_id) {
            throw 'Expected a complete backup on the next timed trigger'
        }
        $previousRun = Get-Content -LiteralPath $journal | ForEach-Object { $_ | ConvertFrom-Json } |
            Where-Object run_id -eq $stalledId | Select-Object -Last 1
        # A run stopped before its outcome was journaled is left for the next run to reconcile.
        $needsReconcile = $stalledLast.state -eq 'started'
        if ($status.run_id -eq $stalledId -or $previousRun.state -ne 'not' -or
            ($needsReconcile -and -not $previousRun.reconciled)) {
            throw 'Next timed trigger left the stopped run other than not committed'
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

# Restic needs the password of the run in a file. It is read as a line, so nothing else is in it.
function Write-ResticPasswordFile {
    Set-Content -LiteralPath $resticPasswordFile -Value $password -Encoding utf8NoBOM
}

# A failed setup case ends the run: everything after it would fail for the same reason.
function Invoke-Setup {
    Invoke-TestCase -Required 'source, repository and state are on NTFS' {
        $format = [IO.DriveInfo]::new($root).DriveFormat
        if ($format -cne 'NTFS') { throw "$root is on $format" }
    }

    Invoke-TestCase -Required 'resolve hodd executable' { $script:hodd = (Resolve-Path -LiteralPath $Exe).Path }

    Invoke-TestCase -Required 'download and verify pinned restic and rest-server' {
        $script:restic = Get-ReleaseTool 'restic' (Join-Path $root 'restic')
        $script:restServer = Get-ReleaseTool 'rest-server' (Join-Path $root 'rest-server')
    }

    Invoke-TestCase -Required 'start append-only loopback rest-server' {
        $plain = Start-RestServer 'rest-server' @('--no-auth', '--path', (Join-Path $root 'repository'))
        $script:server = $plain.process
        $script:url = "rest:http://$($plain.address)/smoke/"
        # What every config of the run has unless a case says otherwise.
        $script:configInputs = @{
            Repository = $url
            PasswordFile = $passwordFile
            PasswordFormat = 'dpapi'
            Vss = 'required'
            VssWriters = '"lenient"'
            MaxRuntime = '5m'
            CleanupBudget = '30s'
            EventLog = $true
        }
    }

    Invoke-TestCase -Required 'create source tree, explicit DACL, attributes and timestamps' {
        $null = New-Item -ItemType Directory $source
        if (-not $Sql) { Set-SmokeAclProbe $source }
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

    if (-not $Sql) {
        Invoke-TestCase -Required 'resolve hodd-fixture executable' {
            if (-not $FixtureExe) { throw 'Supply -FixtureExe, the hodd-fixture program' }
            $script:fixtureTool = (Resolve-Path -LiteralPath $FixtureExe).Path
        }

        Invoke-TestCase 'create permissions without inheritance marks on disk' {
            Invoke-Native $fixtureTool @('unmarked-acl', (Join-Path $source 'unmarked'))
        }

        Invoke-TestCase 'set and read a real NTFS extended attribute' {
            Invoke-Native $fixtureTool @('ea-set', $probe)
        }

        Invoke-TestCase 'create long Unicode paths, multi-blob payload and links' {
            $unicode = 'unicode-' + [char]0x00F8 + [char]::ConvertFromUtf32(0x1F642)
            $deep = Join-Path $source (Join-Path ($unicode + ('a' * 100)) ('b' * 120))
            $null = [IO.Directory]::CreateDirectory($deep)
            $script:longPayload = Join-Path $deep 'multi-blob.bin'
            if ($longPayload.Length -le 260) { throw 'Expected a path longer than MAX_PATH' }
            # The zero prefix forces a Rabin split. The fixed-seed suffix exercises nonzero data.
            $suffix = [byte[]]::new(2MB)
            [Random]::new(4318).NextBytes($suffix)
            $bytes = [byte[]]::new(3MB)
            [Array]::Copy($suffix, 0, $bytes, 1MB, $suffix.Length)
            [IO.File]::WriteAllBytes($longPayload, $bytes)

            $outside = (New-Item -ItemType Directory (Join-Path $root 'link-target')).FullName
            $sentinel = Join-Path $outside 'must-not-follow.txt'
            Set-Content -LiteralPath $sentinel -Value 'outside the root'
            $null = New-Item -ItemType Junction -Path (Join-Path $source 'junction') -Target $outside
            $null = New-Item -ItemType SymbolicLink -Path (Join-Path $source 'symlink') -Target $sentinel

            $directory = Join-Path $source 'nested\deeper'
            [IO.File]::SetAttributes($directory, [IO.FileAttributes]'Directory, Hidden')
            [IO.Directory]::SetCreationTimeUtc($directory, [datetime]'2002-03-04T05:06:07Z')
            [IO.Directory]::SetLastWriteTimeUtc($directory, [datetime]'2005-06-07T08:09:10Z')
        }
        Invoke-TestCase 'set an explicit SACL audit rule' {
            $acl = Get-Acl -LiteralPath $probe -Audit
            $sid = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
            $acl.AddAuditRule([Security.AccessControl.FileSystemAuditRule]::new($sid, 'Read', 'Success'))
            Set-Acl -LiteralPath $probe -AclObject $acl
            $script:auditSddl = (Get-Acl -LiteralPath $probe -Audit).GetSecurityDescriptorSddlForm('Audit')
            if ($auditSddl -notmatch 'AU;') { throw 'Expected an explicit audit rule' }
        }
    }

    Invoke-TestCase -Required 'write VSS-required config and DPAPI password from stdin' {
        if ($Sql) { $configInputs.VssWriters = '["SqlServerWriter"]' }
        Write-HoddTestConfig @configInputs -Path $config -Roots $source -StateDir $state
        Write-ResticPasswordFile
        $password | Invoke-LoggedHodd -Exe $hodd -Logs $logs -Label 'password-set' `
            -Arguments @('password', 'set', '--config', $config)
        # check-config reads the password file, so the facts come after it exists.
        $script:facts = Get-E2eFacts $config @($source) $state
    }

    Invoke-TestCase -Required 'hodd init' { Invoke-Hodd 'init' }
    Invoke-TestCase 'hodd check-config' { Invoke-Hodd 'check-config' }
}

# Share mode zero distinguishes this backup from live reads (the lifecycle harness
# checks the sharing violation). The VSS test exclusive_file_reads_frozen_content
# writes after snapshot creation and checks the old bytes. This harness has no
# snapshot-created signal. A timed write here could change the snapshot itself.
function Invoke-FirstBackup {
    try {
        Invoke-TestCase 'hold source file with share mode zero' {
            $script:held = [IO.File]::Open((Join-Path $source 'locked.txt'), 'Open', 'ReadWrite', 'None')
        }
        Invoke-TestCase 'hodd backup --dry-run' {
            try {
                Invoke-Hodd 'backup' @('--dry-run')
                $result = Read-Status
                if ($result.commit -ne 'not' -or $result.exit_code -ne 0 -or $result.vss_release -ne 'aborted' -or
                    $result.cleanup -ne 'ok') {
                    throw 'Expected a clean dry run with an aborted VSS set'
                }
            } finally {
                if (Test-Path -LiteralPath $facts.state.status_file) {
                    Copy-Item -LiteralPath $facts.state.status_file -Destination (Join-Path $logs 'dry-run-status.json')
                }
            }
        }
        Invoke-TestCase -Required 'hodd backup while a source file is locked' {
            if (-not $held) { throw 'The exclusive handle was not acquired' }
            [IO.File]::SetLastAccessTimeUtc($probe, [datetime]'2011-12-13T14:15:16Z')
            Invoke-Hodd 'backup' @('-v')
            $status = Read-Status
            Assert-CompleteBackup $status
            $script:backup = $status
        }
    } finally {
        if ($held) { $held.Dispose(); $script:held = $null }
        # A case of its own, so that it neither hides a failed backup nor ends the group.
        Invoke-TestCase 'keep the status of the backup' {
            Copy-Item -LiteralPath $facts.state.status_file -Destination (Join-Path $logs 'backup-status.json')
        }
    }
    Invoke-TestCase 'append-only repository lock was released' {
        $locks = Join-Path $root 'repository/smoke/locks'
        if (Get-ChildItem -LiteralPath $locks -Force -File) { throw 'Backup left a repository lock' }
    }
    # The worker's debug line proves its stderr reaches the run log through the supervisor's
    # relay, tagged with the run. The e2e test of the hodd crate looks for the start of the same
    # line, so most new wordings fail on Linux first.
    Invoke-TestCase 'run log has the relayed worker line' {
        $runLog = Get-Content -Raw -LiteralPath (Join-Path $facts.state.runs "$($backup.run_id)\hodd.log")
        if ($runLog -notmatch "run $($backup.run_id) hodd\[\d+\] debug: worker: running job for run $($backup.run_id)") {
            throw 'Run log has no relayed worker line'
        }
    }
}

function Invoke-RestoreCases {
    Invoke-TestCase -Required 'stock restic restore' {
        New-SmokeRestoreTarget $restore $source
        Invoke-Native $restic @('--repo', $url, '--password-file', $resticPasswordFile, 'restore', $backup.snapshot_id, '--target', $restore)
        $script:restoredSource = Get-ResticRestorePath $restore $source
        $script:restoredAccess = [IO.File]::GetLastAccessTimeUtc(
            (Join-Path $restoredSource 'nested\deeper\metadata.txt'))
    }
    Invoke-TestCase 'restored long Unicode paths, payload bytes and link targets' {
        Compare-SmokeTree $source $restoredSource -Contents -Links
    }
    Invoke-TestCase 'restored owner, group and DACL against different defaults' {
        Compare-SmokeTree $source $restoredSource -Acl -Links
    }
    Invoke-TestCase 'restored attributes and timestamps' {
        foreach ($relative in 'nested\deeper', 'nested\deeper\metadata.txt') {
            $original = Get-Item -LiteralPath (Join-Path $source $relative) -Force
            $restored = Get-Item -LiteralPath (Join-Path $restoredSource $relative) -Force
            foreach ($property in 'Attributes', 'CreationTimeUtc', 'LastWriteTimeUtc') {
                if ($original.$property -ne $restored.$property) {
                    throw "$property differs at $relative - source $($original.$property), restore $($restored.$property)"
                }
            }
        }
        # Like stock restic by default, hodd records mtime in the atime field.
        if ($script:restoredAccess -ne [IO.File]::GetLastWriteTimeUtc($probe)) {
            throw "Restored last-access time differs from recorded mtime - $script:restoredAccess"
        }
    }
    Invoke-TestCase 'restored SACL' {
        if (-not $auditSddl) { throw 'No explicit audit fixture' }
        $copy = Join-Path $restoredSource 'nested\deeper\metadata.txt'
        $actual = (Get-Acl -LiteralPath $copy -Audit).GetSecurityDescriptorSddlForm('Audit')
        if ($actual -cne $auditSddl) { throw "SACL differs - source $auditSddl, restore $actual" }
    }
    Invoke-TestCase 'restored extended attribute' {
        Invoke-Native $fixtureTool @('ea-check', (Join-Path $restoredSource 'nested\deeper\metadata.txt'))
    }
}

# Both drive letters are on one NTFS volume. This exercises a real shadow
# through subst without requiring a second VSS provider or changing mount points.
function Test-DriveRestore {
    $parent = (New-Item -ItemType Directory (Join-Path $root 'above')).FullName
    $first = (New-Item -ItemType Directory (Join-Path $parent 'first')).FullName
    $drive = (New-Item -ItemType Directory (Join-Path $root 'alias-target')).FullName
    $second = (New-Item -ItemType Directory (Join-Path $drive 'second')).FullName
    # Restic unquotes the bytes of a node name and Go on Windows converts
    # WTF-8 to UTF-16. Keep this name out of native argv and PowerShell JSON.
    $name = 'lone-' + [char]0xd800 + '.txt'
    [IO.File]::WriteAllText([IO.Path]::Combine($second, $name), 'surrogate')
    $link = Join-Path $first 'file'
    [IO.File]::WriteAllText($link, 'linked')
    $null = New-Item -ItemType HardLink -Path (Join-Path $first 'alias') -Target $link
    [IO.File]::WriteAllText("$($link):extra", 'not backed up')
    if ('extra' -cnotin (Get-Item -LiteralPath $link -Stream *).Stream) { throw 'Missing fixture stream' }
    $sparse = Join-Path $first 'sparse'
    $payload = [byte[]]::new(4MB)
    $payload[0] = 1
    $payload[-1] = 2
    [IO.File]::WriteAllBytes($sparse, $payload)
    Invoke-Native 'fsutil.exe' @('sparse', 'setflag', $sparse) | Out-Host
    Invoke-Native 'fsutil.exe' @('sparse', 'setrange', $sparse, '1048576', '2097152') | Out-Host
    # A made-up ancestor would lack the timestamps. Use different, stable
    # values so a lookup of the physical drive for the alias also fails.
    [IO.Directory]::SetLastWriteTimeUtc($parent, [datetime]'2006-08-09T01:02:03Z')
    [IO.Directory]::SetLastWriteTimeUtc($drive, [datetime]'2007-08-09T04:05:06Z')
    $letter = 90..71 | ForEach-Object { "$([char]$_):" } |
        Where-Object { "$_\" -notin [IO.Directory]::GetLogicalDrives() } | Select-Object -First 1
    if (!$letter) { throw 'No letter for subst' }
    Invoke-Native 'subst.exe' @($letter, $drive)
    try {
        $paths = @($first, "$letter\second")
        $cfg = Join-Path $root 'drive-restore.toml'
        $layoutState = Join-Path $root 'drive-state'
        Write-HoddTestConfig @configInputs -Path $cfg -Roots $paths -StateDir $layoutState
        $layoutFacts = Get-E2eFacts $cfg $paths $layoutState
        Invoke-LoggedHodd -Exe $hodd -Logs $logs -Label 'drive-restore' -Arguments @('backup', '--config', $cfg)
        $status = Read-HoddStatus $layoutFacts
        Assert-CompleteBackup $status
        if (!($status.warnings -like '*alternate data streams not backed up*')) { throw 'Missing stream warning' }
    } finally {
        Invoke-Native 'subst.exe' @($letter, '/d')
    }
    $target = Join-Path $root 'drive-restore'
    Invoke-Native $restic @('--repo', $url, '--password-file', $resticPasswordFile, 'restore',
        $status.snapshot_id, '--target', $target, '--sparse')
    $restored = Get-ResticRestorePath $target $first
    $aliasDrive = Get-ResticRestorePath $target "$letter\"
    $original = [IO.Path]::Combine($aliasDrive, 'second', $name)
    if ([IO.File]::ReadAllText($original) -cne 'surrogate') { throw 'Lone surrogate lost on restore' }
    foreach ($pair in @(@($parent, (Split-Path $restored)), @($drive, $aliasDrive))) {
        if ([IO.Directory]::GetLastWriteTimeUtc($pair[0]) -ne [IO.Directory]::GetLastWriteTimeUtc($pair[1])) {
            throw "Wrong restored ancestor timestamp for $($pair[0])"
        }
    }
    $physical = Get-ResticRestorePath $target ([IO.Path]::GetPathRoot($first))
    foreach ($folder in $physical, $aliasDrive) {
        if ([IO.File]::GetAttributes($folder) -band [IO.FileAttributes]'Hidden, System') {
            throw "$folder inherited volume attributes"
        }
    }
    $copy = Join-Path $restored 'sparse'
    if ((Get-FileHash -LiteralPath $copy).Hash -ne (Get-FileHash -LiteralPath $sparse).Hash) {
        throw 'Sparse file content differs'
    }
    # Holes depend on the restorer and destination. Retain the actual allocation
    # for diagnosis without requiring the same extent boundaries as the source.
    Invoke-Native 'fsutil.exe' @('file', 'queryallocranges', 'offset=0', 'length=4194304', $copy) | Out-Host
    $restoredLink = Join-Path $restored 'file'
    if ('extra' -cin (Get-Item -LiteralPath $restoredLink -Stream *).Stream) { throw 'Unexpected alternate stream' }
    [IO.File]::WriteAllText($restoredLink, 'changed')
    if ([IO.File]::ReadAllText((Join-Path $restored 'alias')) -cne 'changed') { throw 'Hard link identity lost' }
}

function Invoke-ScheduledCases {
    Invoke-TestCase -Required 'register and run scheduled backup as SYSTEM' {
        $previousRunId = (Read-Status).run_id
        & (Join-Path $repoRoot 'ps/register-task.ps1') -At ((Get-Date).AddHours(8).ToString('HH:mm')) `
            -Exe $hodd -Config $config -TaskName $taskName -TaskPath $taskPath
        Start-ScheduledTask -TaskName $taskName -TaskPath $taskPath
        # LastRunTime is not always advanced by a demand start that ends quickly, so the new run
        # is known by its status.
        $info = Wait-HoddTask $taskName $taskPath (New-TimeSpan -Minutes 6) {
            param($taskInfo)
            Test-ScheduledRunStatus $taskInfo $previousRunId
        }
        if ($info.LastTaskResult -ne 0) { throw "Task exit $($info.LastTaskResult)" }
        $status = Read-Status
        if (-not $status.run_id -or $status.run_id -eq $previousRunId) { throw 'Expected fresh scheduled status' }
        Assert-CompleteBackup $status
        $script:scheduled = $status
    }

    Invoke-TestCase 'SYSTEM snapshot cache file inherits its shard permissions' {
        # Only the scheduled run could have published this new snapshot ID.
        $files = @(Get-ChildItem -LiteralPath $facts.state.cache -Recurse -File -Force -Filter $scheduled.snapshot_id)
        if ($files.Count -ne 1) { throw 'Expected exactly one cached scheduled snapshot' }
        $acl = Get-Acl -LiteralPath $files[0].FullName
        $rules = $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
        if ($acl.AreAccessRulesProtected -or !$rules.Count -or ($rules | Where-Object { !$_.IsInherited })) {
            throw "Expected inherited cache permissions for SYSTEM, got $($acl.Sddl)"
        }
    }

    Invoke-TestCase 'scheduled backup reuses the unchanged source' {
        # Nothing changed since the first backup, so its files are reused from one shadow copy
        # to the next, under another account.
        $counts = $scheduled.summary
        if ($scheduled.parent_id -ne $backup.snapshot_id -or
            $counts.files_new -ne 0 -or $counts.files_changed -ne 0 -or
            $counts.files_unmodified -ne $backup.summary.total_files_processed) {
            throw "Expected every file reused from $($backup.snapshot_id), got parent $($scheduled.parent_id) and $($counts | ConvertTo-Json -Compress)"
        }
        # The folder above the source is recorded too, and this script writes to it between the
        # backups. So some data is added, but the tree of the source has to be the same one.
        $parent = ConvertTo-ResticPath $root
        $name = [IO.Path]::GetFileName($source)
        $trees = foreach ($id in $backup.snapshot_id, $scheduled.snapshot_id) {
            $nodes = [Collections.Generic.Dictionary[string,object]]::new([StringComparer]::Ordinal)
            Read-FixtureNodes $url "${id}:$parent" '' $name $nodes
            $nodes["/$name"].subtree
        }
        if ($trees.Count -ne 2 -or $trees[0] -cne $trees[1]) {
            throw "The unchanged source has different trees - $($trees -join ', ')"
        }
    }

    Invoke-TestCase 'scheduled run log has the finish of the run' {
        $runLog = Get-Content -Raw -LiteralPath (Join-Path $facts.state.runs "$($scheduled.run_id)\hodd.log")
        if ($runLog -notmatch "run $($scheduled.run_id) hodd\[\d+\] info: finished: exit 0") {
            throw 'Scheduled run log has no finish record for its run'
        }
    }

    Invoke-TestCase 'Application event renders scheduled status JSON' {
        $provider = $facts.event_log.source
        $eventLogName = $facts.event_log.log
        if (-not $provider -or -not $eventLogName) { throw 'No event source or log in config facts' }
        $record = Get-WinEvent -FilterHashtable @{ LogName = $eventLogName; StartTime = $started } -ErrorAction Stop |
            Where-Object { $_.ProviderName -eq $provider -and $_.Properties.Value -like "*$($scheduled.run_id)*" } |
            Select-Object -First 2
        if (@($record).Count -ne 1 -or $record.Id -ne 1000 -or $record.Level -ne 4) {
            throw "Expected exactly one Information event 1000 for run $($scheduled.run_id)"
        }
        $message = $record.Message
        $message | Set-Content (Join-Path $logs 'scheduled-event.txt')
        $rendered = $message | ConvertFrom-Json -ErrorAction Stop
        if ($rendered.run_id -ne $scheduled.run_id -or $rendered.snapshot_id -ne $scheduled.snapshot_id) {
            throw 'Rendered event does not match status.json'
        }
    }

    Invoke-TestCase 'scheduled backup refuses an outgrown registration before hooks' {
        $marker = Join-Path $root 'after-hook-ran'
        $hook = Join-Path $root 'after.ps1'
        "Set-Content -LiteralPath '$marker' -Value 'ran'" | Set-Content -LiteralPath $hook
        $argv = ConvertTo-Json -Compress -InputObject @(
            (Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hook)
        try {
            Write-HoddTestConfig @configInputs -Path $config -Roots $source -StateDir $state -MaxRuntime '6m' -Extra @"
[[hook]]
name = "after"
when = "always-after"
command = $argv
timeout = "15s"
"@
            $grown = Get-E2eFacts $config @($source) $state
            Start-ScheduledTask -TaskName $taskName -TaskPath $taskPath
            # The refusal publishes status under a run id of its own.
            $info = Wait-HoddTask $taskName $taskPath (New-TimeSpan -Seconds 45) {
                param($taskInfo)
                Test-ScheduledRunStatus $taskInfo $scheduled.run_id
            }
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
            Write-HoddTestConfig @configInputs -Path $config -Roots $source -StateDir $state
        }
    }
}

function Invoke-BackupCases {
    Invoke-FirstBackup
    Invoke-TestCase 'hodd status' { Invoke-Hodd 'status' @('--json') }
    Invoke-TestCase 'hodd snapshots' { Invoke-Hodd 'snapshots' @('--json') }
    & (Join-Path $PSScriptRoot 'windows-cache.ps1') -Hodd $hodd -CacheDirectory $facts.state.cache `
        -SnapshotId $backup.snapshot_id -ConfigInputs $configInputs -Source $source -Root $root -Logs $logs
    Invoke-TestCase 'stock restic check --read-data' {
        Invoke-Native $restic @('--repo', $url, '--password-file', $resticPasswordFile, 'check', '--read-data')
    }
    Invoke-TestCase 'whole source tree nodes agree with stock restic' { Compare-StockResticTree }
    Invoke-TestGroup 'the restored tree checks' { Invoke-RestoreCases }
    Invoke-TestGroup 'the scheduled backup checks' { Invoke-ScheduledCases }
    Invoke-TestCase 'VSS restore across two drive letters' { Test-DriveRestore }
}

# Fail real VSS creation at inventory without disabling an installed writer.
# A hung release is injected by the Linux driver, since stalling a real writer
# could also hold up unrelated requesters.
function Test-VssFallback([string]$Mode) {
    $dir = Join-Path $root "missing-writer-$Mode"
    $cfg = Join-Path $root "missing-writer-$Mode.toml"
    $missing = 'absent-hodd-fixture-writer'
    $policy = ConvertTo-Json -Compress -InputObject @($missing)
    Write-HoddTestConfig @configInputs -Path $cfg -Roots $source -StateDir $dir -Vss $Mode -VssWriters $policy
    $caseFacts = Get-E2eFacts $cfg @($source) $dir
    $expected = if ($Mode -eq 'preferred') { $caseFacts.exit_codes.ok } else { $caseFacts.exit_codes.vss_failed }
    Invoke-LoggedHodd -Exe $hodd -Logs $logs -Label "missing-$Mode" -ExpectedExit $expected `
        -Arguments @('backup', '--dry-run', '--config', $cfg)
    $status = Read-HoddStatus $caseFacts
    if ($status.exit_code -ne $expected -or $status.commit -ne 'not' -or
        !($status.writer_findings -like "required writer *$missing* not present")) {
        throw 'The missing writer was not reported'
    }
    if ($Mode -eq 'preferred') {
        if ($status.vss -ne 'fallback' -or $status.summary.total_bytes_processed -le 0 -or
            !($status.warnings -like '*reading live files*')) { throw 'Expected a live backup after VSS failure' }
    } elseif ($status.vss_release -ne 'failed' -or $status.summary.total_files_processed -ne 0 -or
        $status.summary.total_bytes_processed -ne 0 -or $status.summary.error_count -ne 0) {
        throw 'Expected the VSS failure to stop the backup before the walk'
    }
}

function Invoke-ProcessCases {
    Invoke-TestCase 'worker and hook process lifecycle' {
        # The hook cases run the release exe; only the worker-hang cases need the driver.
        if (-not $DriverExe) { throw 'Supply -DriverExe, the hodd-test driver' }
        $driver = (Resolve-Path -LiteralPath $DriverExe).Path
        $ps = Join-Path $PSHOME 'pwsh.exe'
        $scriptFile = Join-Path $PSScriptRoot 'windows-lifecycle.ps1'
        # Whatever started this script may ignore Ctrl-C, which the supervisors would inherit.
        $arguments = "run-with-ctrl-c `"$ps`" -NoProfile -NonInteractive -File `"$scriptFile`" " +
            "-Exe `"$hodd`" -DriverExe `"$driver`" -FixtureExe `"$fixtureTool`" -Root `"$root`" -Logs `"$logs`" -Restic `"$restic`""
        $output = Join-Path $logs 'lifecycle.txt'
        $harness = Start-Process -FilePath $fixtureTool -ArgumentList $arguments -PassThru `
            -RedirectStandardOutput $output -RedirectStandardError (Join-Path $logs 'lifecycle.stderr.txt')
        try {
            $finished = $harness.WaitForExit(480000)
            Get-Content -LiteralPath $output
            if (-not $finished) { throw 'Lifecycle harness timed out' }
            if ($harness.ExitCode -ne 0) { throw "Lifecycle harness exited $($harness.ExitCode)" }
        } finally {
            if (-not $harness.HasExited) { $harness.Kill($true) }
            $harness.Dispose()
        }
    }

    Invoke-TestCase 'Task Scheduler time limit ends the supervisor and worker and allows the next timed trigger' {
        Test-ScheduledBackstop
    }
}

Start-Transcript -Path (Join-Path $logs 'e2e.txt') | Out-Null
try {
    Invoke-TestGroup 'the run' {
        Invoke-Setup
        if ($Sql) {
            & (Join-Path $PSScriptRoot 'windows-sql.ps1') -Hodd $hodd -Config $config -ConfigInputs $configInputs `
                -Source $source -StateDir $state -Restic $restic -RepositoryUrl $url `
                -ResticPasswordFile $resticPasswordFile -Restore $restore -Root $root -Logs $logs
            return
        }
        Invoke-TestCase 'hodd vss-test' { Invoke-Hodd 'vss-test' }
        foreach ($mode in 'required', 'preferred') {
            Invoke-TestCase "missing VSS writer with $mode" { Test-VssFallback $mode }
        }
        Invoke-TestGroup 'the checks of a backup' { Invoke-BackupCases }
        Invoke-TestCase 'fixture-only and full-range server smoke' { Test-FixtureSmoke }
        Invoke-ProcessCases
    }
} finally {
    try {
        if ($facts) {
            Invoke-TestCase 'collect run status and logs' {
                foreach ($path in @($facts.state.status_file, $facts.state.runs)) {
                    if (Test-Path -LiteralPath $path) { Copy-Item -LiteralPath $path -Destination $logs -Recurse -Force }
                }
            }
        }
        Invoke-TestCase 'export Windows events' {
            $milliseconds = [long]([datetime]::UtcNow - $started).TotalMilliseconds + 1000
            $query = "*[System[TimeCreated[timediff(@SystemTime) <= $milliseconds]]]"
            foreach ($channel in 'Application', 'System') {
                Invoke-Native 'wevtutil.exe' @('epl', $channel, (Join-Path $logs "$channel.evtx"), "/q:$query", '/ow:true')
            }
        }
        Invoke-TestCase 'clean up scheduled task' {
            $task = Get-ScheduledTask -TaskName $taskName -TaskPath $taskPath -ErrorAction SilentlyContinue
            if ($task) {
                if ($task.State -in 'Running', 'Queued') { $task | Stop-ScheduledTask }
                $task | Unregister-ScheduledTask -Confirm:$false
            }
        }
        Invoke-TestCase 'stop the server and remove the password file' {
            Remove-Item -LiteralPath $resticPasswordFile -Force -ErrorAction Ignore
            if ($server -and -not $server.HasExited) { $server.Kill() }
        }
    } finally {
        Stop-Transcript | Out-Null
    }
}
if (Get-TestFailureCount) { exit 1 }
exit 0
