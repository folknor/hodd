#Requires -Version 7.2
#Requires -RunAsAdministrator
[Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingPlainTextForPassword',
    'ResticPasswordFile', Justification = 'A path, not a password')]
[Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingPlainTextForPassword',
    'TestHttpPasswordFile', Justification = 'A path, not a password')]
[CmdletBinding(DefaultParameterSetName = 'Range')]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Config,
    [string]$TestRepositoryUrl,
    [Parameter(ParameterSetName = 'Range')]
    [ValidateSet('CheckConfig', 'CheckSystem', 'VssTest', 'DryRun', 'SmallBackup', 'FullBackup', 'Restore')]
    [string]$StartAt = 'CheckConfig',
    [Parameter(ParameterSetName = 'Range')]
    [ValidateSet('CheckConfig', 'CheckSystem', 'VssTest', 'DryRun', 'SmallBackup', 'FullBackup', 'Restore')]
    [string]$Through,
    [Parameter(ParameterSetName = 'Range')][switch]$ContinueOnFailure,
    [Parameter(ParameterSetName = 'Range')][string]$TestFolder,
    [Parameter(ParameterSetName = 'Fixture', Mandatory)][switch]$FixtureOnly,
    [string]$ResticExe = 'restic.exe',
    [string]$ResticPasswordFile,
    [string]$TestHttpUser,
    [string]$TestHttpPasswordFile,
    [Parameter(ParameterSetName = 'Range')]
    [ValidatePattern('^[a-fA-F0-9]{8,64}$')][string]$Snapshot
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
. (Join-Path $PSScriptRoot 'smoke-compare.ps1')
$systemCheckScript = Join-Path $PSScriptRoot 'smoke-system-check.ps1'

# A URL is an argument of every process it is passed to, and the transcript records it.
function Assert-TestLogin {
    if ($TestRepositoryUrl -match '^rest:https?://[^/?#]*@') {
        throw 'Keep the login out of -TestRepositoryUrl; use -TestHttpUser and -TestHttpPasswordFile'
    }
    if ([bool]$TestHttpUser -ne [bool]$TestHttpPasswordFile) {
        throw 'Supply -TestHttpUser and -TestHttpPasswordFile together'
    }
}
Assert-TestLogin

if ($PSCmdlet.ParameterSetName -eq 'Fixture') {
    $selected = @('SmallBackup', 'Restore')
} else {
    $steps = @('CheckConfig', 'CheckSystem', 'VssTest', 'DryRun', 'SmallBackup', 'FullBackup', 'Restore')
    $first = [array]::IndexOf($steps, ($steps -eq $StartAt)[0])
    if (-not $Through) { $Through = $steps[[Math]::Max($first, 1)] }
    $last = [array]::IndexOf($steps, ($steps -eq $Through)[0])
    if ($last -lt $first) { throw '-Through must be at or after -StartAt' }
    $selected = $steps[$first..$last]
}

$begin = Get-Date
$work = Join-Path $env:ProgramData "hodd-smoke-$([guid]::NewGuid())"
# Protect the SYSTEM task's helper and arguments, and keep diagnostic output private.
$security = [Security.AccessControl.DirectorySecurity]::new()
$security.SetAccessRuleProtection($true, $false)
foreach ($id in 'S-1-5-18', 'S-1-5-32-544') {
    $sid = [Security.Principal.SecurityIdentifier]::new($id)
    $rule = [Security.AccessControl.FileSystemAccessRule]::new(
        $sid, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow')
    $security.AddAccessRule($rule)
}
[IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($work), $security)
$logs = (New-Item -ItemType Directory (Join-Path $work 'logs')).FullName
$zip = Join-Path $work 'hodd-smoke.zip'
$taskName = "hodd smoke $([guid]::NewGuid())"
$taskRunning = 0x41301
$taskHasNotRun = 0x41303
$script:failed = $false
$script:facts = $null
$script:smallSnapshot = $null
Start-Transcript -Path (Join-Path $logs 'smoke.txt') | Out-Null

function Invoke-SmokeHodd([string]$Name, [string]$Configuration, [string[]]$Extra = @()) {
    & $Exe $Name --config $Configuration @Extra 2>&1
    if ($LASTEXITCODE -ne 0) { throw "hodd $Name exited $LASTEXITCODE" }
}

# hodd's own account of a config: effective values and the state layout. Read by field;
# never restate a state file name or parse the TOML here.
function Get-ConfigFacts([string]$Configuration) {
    $text = & $Exe check-config --config $Configuration --json
    if ($LASTEXITCODE -ne 0) { throw "hodd check-config --json exited $LASTEXITCODE" }
    ($text -join "`n") | ConvertFrom-Json
}

function Save-ConfigReport {
    & $Exe check-config --config $Config 2>&1 | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "hodd check-config exited $LASTEXITCODE" }
    $script:facts = Get-ConfigFacts $Config
}

function Invoke-SystemCheck {
    $worker = Join-Path $work 'check-system.ps1'
    $argumentsFile = Join-Path $work 'system-arguments.json'
    $outputPath = Join-Path $logs 'check-system.txt'
    $resultPath = Join-Path $work 'system-result.txt'
    @{ exe = $Exe; config = $Config; output = $outputPath; result = $resultPath } |
        ConvertTo-Json | Set-Content -LiteralPath $argumentsFile
    Copy-Item -LiteralPath $systemCheckScript -Destination $worker

    $action = New-ScheduledTaskAction -Execute (Join-Path $PSHOME 'pwsh.exe') `
        -Argument "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$worker`""
    $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 2)
    $null = Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings
    try {
        $previousResult = (Get-ScheduledTaskInfo -TaskName $taskName).LastTaskResult
        Start-ScheduledTask -TaskName $taskName
        $timer = [Diagnostics.Stopwatch]::StartNew()
        do {
            $info = Get-ScheduledTaskInfo -TaskName $taskName
            $task = Get-ScheduledTask -TaskName $taskName
            # Ready can be visible while LastTaskResult still says running or not yet run.
            if ($task.State -eq 'Ready' -and
                $info.LastTaskResult -notin $taskRunning, $taskHasNotRun) {
                # A demand start can finish without advancing LastRunTime. The worker
                # publishes its exit code after writing all output under this run's directory.
                if (Test-Path -LiteralPath $resultPath -PathType Leaf) {
                    $code = Get-Content -LiteralPath $resultPath -Raw
                    if ($code -and [int]$code -eq $info.LastTaskResult) {
                        $output = @(Get-Content -LiteralPath $outputPath)
                        $output | Out-Host
                        if ($info.LastTaskResult -ne 0 -or $output[0] -ne 'S-1-5-18') {
                            throw "SYSTEM check failed, task result $($info.LastTaskResult)"
                        }
                        return
                    }
                } elseif ($info.LastTaskResult -ne 0 -and $info.LastTaskResult -ne $previousResult) {
                    throw "SYSTEM check exited before publishing its result, task result $($info.LastTaskResult)"
                }
            }
            Start-Sleep -Seconds 1
        } while ($timer.Elapsed.TotalSeconds -lt 135)
        throw "SYSTEM check timed out (state $($task.State), last result $($info.LastTaskResult))"
    } finally {
        if ((Get-ScheduledTask -TaskName $taskName).State -in 'Running', 'Queued') {
            Stop-ScheduledTask -TaskName $taskName
        }
        Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
    }
}

function Assert-TestRepository {
    if ($TestRepositoryUrl -notmatch '^rest:https?://[^\s''"\\]+$' -or
        -not [uri]::IsWellFormedUriString($TestRepositoryUrl.Substring(5), 'Absolute')) {
        throw 'Supply a dedicated -TestRepositoryUrl in rest:https://host/path/ format'
    }
    if (-not $ResticPasswordFile -or -not (Test-Path -LiteralPath $ResticPasswordFile -PathType Leaf)) {
        throw 'Supply -ResticPasswordFile for the initialized test repository'
    }
    if ($TestHttpUser) { $null = Read-TestHttpPassword }
}

# hodd stores the password as given and restic gets it from its environment, so both must
# see the same one: nothing is trimmed but the line ending.
function Read-TestHttpPassword {
    $text = (Get-Content -LiteralPath $TestHttpPasswordFile -Raw) -replace '\r?\n\z', ''
    if (-not $text -or $text -match '[\r\n\0]' -or $text -cne $text.Trim()) {
        throw 'Expected a single HTTP password line without surrounding whitespace'
    }
    $text
}

# Runs restic on the test repository with the test server's login or none. The session may
# hold production's in the same variables, which restic would offer to the test server.
function Invoke-TestRestic([string[]]$Arguments) {
    $login = @{ RESTIC_REST_USERNAME = $null; RESTIC_REST_PASSWORD = $null }
    if ($TestHttpUser) {
        $login.RESTIC_REST_USERNAME = $TestHttpUser
        $login.RESTIC_REST_PASSWORD = Read-TestHttpPassword
    }
    $inherited = @{}
    foreach ($name in $login.Keys) { $inherited[$name] = [Environment]::GetEnvironmentVariable($name) }
    # Unlike $null, which becomes an empty string, NullString removes the variable.
    $apply = {
        param($Values)
        foreach ($name in $Values.Keys) {
            $value = if ($null -eq $Values[$name]) { [NullString]::Value } else { $Values[$name] }
            [Environment]::SetEnvironmentVariable($name, $value)
        }
    }
    try {
        & $apply $login
        & $ResticExe --repo $TestRepositoryUrl --password-file $ResticPasswordFile @Arguments 2>&1 | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "restic $($Arguments[0]) exited $LASTEXITCODE" }
    } finally {
        & $apply $inherited
    }
}

function Resolve-SmokePath([IO.FileSystemInfo]$Item) {
    if ($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        $target = $Item.ResolveLinkTarget($true)
        if ($target) { return Resolve-SmokePath $target }
    }
    $parent = if ($Item -is [IO.DirectoryInfo]) { $Item.Parent } else { $Item.Directory }
    if ($parent) { return [IO.Path]::Join((Resolve-SmokePath $parent), $Item.Name) }
    $Item.FullName
}

function Assert-SmokePasswordOutsideFixture([IO.DirectoryInfo]$Folder, [IO.FileInfo]$PasswordFile) {
    $separator = [IO.Path]::DirectorySeparatorChar
    $prefix = [IO.Path]::GetFullPath($Folder.FullName).TrimEnd($separator) + $separator
    $resolvedPrefix = [IO.Path]::GetFullPath((Resolve-SmokePath $Folder)).TrimEnd($separator) + $separator
    if ($PasswordFile.FullName.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) -or
        (Resolve-SmokePath $PasswordFile).StartsWith($resolvedPrefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Move the password files outside -TestFolder before running the smoke test'
    }
}

function Get-FixturePath {
    if ($TestFolder) {
        $item = Get-Item -LiteralPath $TestFolder -Force
        if (-not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'The test folder must be an ordinary directory'
        }
        if ($item.FullName -notmatch '^[A-Za-z]:\\.+' -or $item.FullName -match '[\[\]*?\r\n]') {
            throw 'Use a test folder on a local drive with no restic glob characters in its path'
        }
        foreach ($file in @($ResticPasswordFile, $TestHttpPasswordFile) | Where-Object { $_ }) {
            Assert-SmokePasswordOutsideFixture $item (Get-Item -LiteralPath $file -Force)
        }
        return $item.FullName.TrimEnd('\')
    }
    $folder = Join-Path $work 'fixture'
    if (-not (Test-Path -LiteralPath $folder)) {
        $null = New-Item -ItemType Directory $folder
        Set-SmokeAclProbe $folder
        Set-Content -LiteralPath (Join-Path $folder 'probe.txt') -Value 'hodd server smoke fixture'
    }
    $folder
}

# hodd derives the test config from the production one through its own parser: same
# roots, excludes, host, repository options and durations; the test repository, a fresh
# state directory, the test server's login or none, no hooks, no maintenance window, no
# event log. It refuses a test repository at the production endpoint (a different endpoint
# reaching the same storage is not caught, so the test repository must be a dedicated one).
function New-BackupConfig([string]$Step) {
    $path = Join-Path (Join-Path $work $Step) 'smoke.toml'
    $derive = @('derive-test-config', '--config', $Config, '--output', $path,
        '--repository-url', $TestRepositoryUrl)
    if ($TestHttpUser) { $derive += @('--http-user', $TestHttpUser) }
    if ($Step -eq 'SmallBackup') {
        $derive += @('--path', (Get-FixturePath), '--vss', 'required')
    } else {
        $secrets = @($ResticPasswordFile, $TestHttpPasswordFile) | Where-Object { $_ } |
            ForEach-Object { (Get-Item -LiteralPath $_).FullName }
        if ($secrets -match '[\[\]*?{}\r\n]') { throw 'Use password file paths without glob characters' }
        foreach ($private in @($work, "$work\**") + $secrets) {
            $derive += @('--extra-exclude', $private.Replace('\', '/'))
        }
    }
    & $Exe @derive 2>&1 | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "hodd derive-test-config exited $LASTEXITCODE" }

    $secretText = (Get-Content -LiteralPath $ResticPasswordFile -Raw).Trim()
    if (-not $secretText -or $secretText -match '[\r\n]') { throw 'Expected a single repository password line' }
    try { $secretText | & $Exe password set --config $path }
    finally { Remove-Variable secretText }
    if ($LASTEXITCODE -ne 0) { throw "hodd password set exited $LASTEXITCODE" }
    if ($TestHttpUser) {
        Read-TestHttpPassword | & $Exe password set --http --config $path
        if ($LASTEXITCODE -ne 0) { throw "hodd password set --http exited $LASTEXITCODE" }
    }
    Invoke-SmokeHodd 'check-config' $path | Out-Host
    $path
}

function Invoke-TestBackup([string]$Step) {
    Assert-TestRepository
    $cfg = New-BackupConfig $Step
    $derived = Get-ConfigFacts $cfg
    if ($Step -eq 'SmallBackup' -and
        (@($derived.roots).Count -ne 1 -or $derived.roots[0] -ne (Get-FixturePath))) {
        throw 'SmallBackup must have only the fixture as its root'
    }
    $path = $derived.state.status_file
    try {
        $extra = if ($Step -eq 'DryRun') { @('--dry-run') } else { @() }
        Invoke-SmokeHodd 'backup' $cfg $extra | Out-Host
        $status = Get-Content -LiteralPath $path -Raw | ConvertFrom-Json
        if ($status.exit_code -ne 0 -or $status.cleanup -ne 'ok') {
            throw "Backup status reports exit $($status.exit_code) and cleanup $($status.cleanup)"
        }
        if ($Step -eq 'DryRun') {
            if ($status.commit -ne 'not') { throw 'Dry run did not report commit=not' }
        } elseif ($status.commit -ne 'committed' -or $status.quality -ne 'complete' -or -not $status.snapshot_id) {
            throw 'Backup did not report a complete committed snapshot'
        } elseif ($Step -eq 'SmallBackup') {
            $script:smallSnapshot = $status.snapshot_id
            Write-Host "Small snapshot $smallSnapshot from $(Get-FixturePath)"
        }
    } finally {
        if (Test-Path -LiteralPath $path) {
            Copy-Item -LiteralPath $path -Destination (Join-Path $logs "$Step-status.json")
        }
    }
}

function Restore-TestFolder {
    Assert-TestRepository
    $id = if ($Snapshot) { $Snapshot } else { $smallSnapshot }
    if (-not $id -or ($Snapshot -and -not $TestFolder)) {
        throw 'Run SmallBackup in this invocation or supply both -Snapshot and -TestFolder'
    }
    $folder = Get-FixturePath
    $resticPath = '/' + $folder.Substring(0, 1) + $folder.Substring(2).Replace('\', '/')
    $target = Join-Path $work 'restore'
    $aclProbe = if (-not $TestFolder) { $folder }
    New-SmokeRestoreTarget $target $aclProbe
    Invoke-TestRestic @('restore', $id, '--target', $target, '--include', $resticPath)
    $restored = Join-Path $target ($folder.Substring(0, 1) + $folder.Substring(2))
    Compare-SmokeTree -Source $folder -Restored $restored -Contents -Acl
}

function Get-SmokeEvents([hashtable]$Filter) {
    try {
        Get-WinEvent @Filter -ErrorAction Stop
    } catch {
        if ($_.FullyQualifiedErrorId -ne 'NoMatchingEventsFound,Microsoft.PowerShell.Commands.GetWinEventCommand') {
            throw
        }
    }
}

try {
    $exeItem = Get-Item -LiteralPath $Exe
    $configItem = Get-Item -LiteralPath $Config
    if ($exeItem -isnot [IO.FileInfo] -or $configItem -isnot [IO.FileInfo]) {
        throw 'The executable and config paths must both be files'
    }
    $Exe = $exeItem.FullName
    $Config = $configItem.FullName
    foreach ($step in $selected) {
        try {
            switch ($step) {
                'CheckConfig' { Save-ConfigReport }
                'CheckSystem' { Invoke-SystemCheck }
                'VssTest' {
                    Write-Warning 'VSS writers briefly freeze I/O. Run this step off-hours.'
                    Invoke-SmokeHodd 'vss-test' $Config | Out-Host
                }
                'Restore' { Restore-TestFolder }
                default { Invoke-TestBackup $step }
            }
            Write-Host "PASS $step"
        } catch {
            $script:failed = $true
            Write-Host "FAIL $step - $($_ | Out-String)"
            if (-not $ContinueOnFailure) { break }
        }
    }
} catch {
    $script:failed = $true
    Write-Host "FAIL smoke setup - $_"
} finally {
    try {
        $statusFile = if ($script:facts) { $script:facts.state.status_file }
        if ($statusFile -and (Test-Path -LiteralPath $statusFile)) {
            Copy-Item -LiteralPath $statusFile -Destination (Join-Path $logs 'production-status.json')
        } elseif ($exeItem -is [IO.FileInfo] -and $configItem -is [IO.FileInfo]) {
            $lastStatus = & $Exe status --config $Config --json 2>&1
            $name = if ($LASTEXITCODE -eq 0) { 'production-status.json' } else { 'production-status.txt' }
            $lastStatus | Set-Content -LiteralPath (Join-Path $logs $name)
        }
        if ($exeItem -is [IO.FileInfo] -and $configItem -is [IO.FileInfo]) {
            $sourceErrors = Join-Path $logs 'event-source.stderr.txt'
            $sourceOutput = @(& $Exe check-config --config $Config --event-source 2> $sourceErrors)
            $sourceExit = $LASTEXITCODE
            if ($sourceExit -ne 0) {
                $script:failed = $true
                Write-Host "FAIL read event source - hodd exited $sourceExit (see event-source.stderr.txt)"
            } elseif ($sourceOutput.Count -ne 1 -or $sourceOutput[0].Trim() -notmatch '^[a-zA-Z0-9_. -]+$') {
                $script:failed = $true
                Write-Host 'FAIL read event source - expected one provider name safe for the event query'
            } else {
                $provider = $sourceOutput[0].Trim()
                $elapsed = [long]((Get-Date) - $begin.AddHours(-24)).TotalMilliseconds
                $query = "*[System[Provider[@Name='$provider'] and TimeCreated[timediff(@SystemTime) <= $elapsed]]]"
                $events = Get-SmokeEvents @{ LogName = 'Application'; FilterXPath = $query }
                $events | Select-Object TimeCreated, Id, RecordId, ProviderName, Message |
                    ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $logs 'hodd-events.json')
                $events | ForEach-Object { $_.ToXml() } |
                    Set-Content -LiteralPath (Join-Path $logs 'hodd-events.xml.txt')
            }
        }
        Get-SmokeEvents @{ FilterHashtable = @{ LogName = @('Application', 'System'); StartTime = $begin } } |
            Where-Object { $_.ProviderName -match '^(VSS|Volsnap|SQLWRITER|Microsoft-Windows-Volsnap)$' } |
            ForEach-Object { $_.ToXml() } |
            Set-Content -LiteralPath (Join-Path $logs 'vss-events.xml.txt')
    } catch {
        $script:failed = $true
        Write-Host "FAIL collect status and events - $_"
    } finally {
        Stop-Transcript | Out-Null
        Compress-Archive -LiteralPath $logs -DestinationPath $zip
        if (-not $script:failed) {
            try {
                # Keep the diagnostic zip under the private ACL and remove the scratch state and credentials.
                Get-ChildItem -LiteralPath $work -Force |
                    Where-Object { $_.FullName -ne $zip } |
                    ForEach-Object { Remove-Item -LiteralPath $_.FullName -Recurse -Force }
            } catch {
                $script:failed = $true
                Write-Host "FAIL clean smoke scratch - $_"
            }
        }
        Write-Host "Diagnostic zip $zip"
        Write-Warning 'Review the diagnostic zip before sharing. Status and events can contain host labels and sensitive paths.'
    }
}
if ($script:failed) { exit 1 }
exit 0
