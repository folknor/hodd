#Requires -Version 7.1
#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Config,
    [string]$TestRepositoryUrl,
    [ValidateSet('CheckConfig', 'CheckSystem', 'VssTest', 'DryRun', 'SmallBackup', 'FullBackup', 'Restore')]
    [string]$StartAt = 'CheckConfig',
    [ValidateSet('CheckConfig', 'CheckSystem', 'VssTest', 'DryRun', 'SmallBackup', 'FullBackup', 'Restore')]
    [string]$Through,
    [switch]$ContinueOnFailure,
    [string]$TestFolder,
    [string]$ResticExe = 'restic.exe',
    [string]$ResticPasswordFile,
    [ValidatePattern('^[a-fA-F0-9]{8,64}$')][string]$Snapshot
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
. (Join-Path $PSScriptRoot 'smoke-compare.ps1')

$steps = @('CheckConfig', 'CheckSystem', 'VssTest', 'DryRun', 'SmallBackup', 'FullBackup', 'Restore')
$first = [array]::IndexOf($steps, ($steps -eq $StartAt)[0])
if (-not $Through) { $Through = $steps[[Math]::Max($first, 1)] }
$last = [array]::IndexOf($steps, ($steps -eq $Through)[0])
if ($last -lt $first) { throw '-Through must be at or after -StartAt' }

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
$script:failed = $false
$script:report = @()
$script:smallSnapshot = $null
Start-Transcript -Path (Join-Path $logs 'smoke.txt') | Out-Null

function Invoke-SmokeHodd([string]$Name, [string]$Configuration, [string[]]$Extra = @()) {
    & $Exe $Name --config $Configuration @Extra 2>&1
    if ($LASTEXITCODE -ne 0) { throw "hodd $Name exited $LASTEXITCODE" }
}

function Save-ConfigReport {
    $script:report = @(& $Exe check-config --config $Config 2>&1)
    $script:report | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "hodd check-config exited $LASTEXITCODE" }
}

function Invoke-SystemCheck {
    $worker = Join-Path $work 'check-system.ps1'
    $argumentsFile = Join-Path $work 'system-arguments.json'
    @{ exe = $Exe; config = $Config; output = (Join-Path $logs 'check-system.txt') } |
        ConvertTo-Json | Set-Content -LiteralPath $argumentsFile
    @'
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$job = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'system-arguments.json') -Raw | ConvertFrom-Json
[Security.Principal.WindowsIdentity]::GetCurrent().User.Value | Set-Content -LiteralPath $job.output
& $job.exe check-config --config $job.config 2>&1 | Out-File -LiteralPath $job.output -Append
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
# check-config only proves the password file is readable. Listing snapshots also proves
# SYSTEM can decrypt it and reach the repository; it only reads.
& $job.exe snapshots --config $job.config 2>&1 | Out-File -LiteralPath $job.output -Append
exit $LASTEXITCODE
'@ | Set-Content -LiteralPath $worker

    $action = New-ScheduledTaskAction -Execute (Join-Path $PSHOME 'pwsh.exe') `
        -Argument "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$worker`""
    $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 2)
    $null = Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings
    try {
        $before = (Get-ScheduledTaskInfo -TaskName $taskName).LastRunTime
        Start-ScheduledTask -TaskName $taskName
        $timer = [Diagnostics.Stopwatch]::StartNew()
        do {
            Start-Sleep -Seconds 1
            $info = Get-ScheduledTaskInfo -TaskName $taskName
            # Ready can be visible while LastTaskResult still says running or not yet run.
            if ($info.LastRunTime -ne $before -and (Get-ScheduledTask -TaskName $taskName).State -eq 'Ready' -and
                $info.LastTaskResult -notin 0x41301, 0x41303) {
                $outputPath = Join-Path $logs 'check-system.txt'
                if (-not (Test-Path -LiteralPath $outputPath)) {
                    throw "SYSTEM check produced no output, task result $($info.LastTaskResult)"
                }
                $output = @(Get-Content -LiteralPath $outputPath)
                $output | Out-Host
                if (-not $script:report) { $script:report = $output }
                if ($info.LastTaskResult -ne 0 -or $output[0] -ne 'S-1-5-18') {
                    throw "SYSTEM check failed, task result $($info.LastTaskResult)"
                }
                return
            }
        } while ($timer.Elapsed.TotalSeconds -lt 135)
        throw 'SYSTEM check timed out'
    } finally {
        if ((Get-ScheduledTask -TaskName $taskName).State -in 'Running', 'Queued') {
            Stop-ScheduledTask -TaskName $taskName
        }
        Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
    }
}

function Get-TestProfile {
    # Only project the documented table layout. Reject unfamiliar syntax instead of
    # guessing which repository, paths or settings the original config would select.
    $sourceText = Get-Content -LiteralPath $Config -Raw
    if ($sourceText.Contains('"""') -or $sourceText.Contains("'''")) {
        throw 'Test steps require a config without multiline TOML strings'
    }
    $headers = [regex]::Matches($sourceText, '(?m)^\s*\[+[^\r\n]*')
    $sections = @{}
    for ($i = 0; $i -lt $headers.Count; $i++) {
        $header = $headers[$i]
        $name = $header.Value.Trim() -replace '\s*#.*$', ''
        if ($name -notin '[repository]', '[repository.options]', '[backup]', '[exclude]', '[status]', '[[hook]]') {
            throw "Unsupported TOML table in smoke profile - $name"
        }
        if ($name -eq '[[hook]]') { continue }
        $end = if ($i + 1 -lt $headers.Count) { $headers[$i + 1].Index } else { $sourceText.Length }
        $start = $header.Index + $header.Length
        $sections[$name] = $sourceText.Substring($start, $end - $start).Trim()
    }

    $urlLines = @($sections['[repository]'] -split '\r?\n' | Where-Object { $_ -match '^\s*url\s*=' })
    if ($urlLines.Count -ne 1 -or $urlLines[0] -notmatch '^\s*url\s*=\s*(?:"([^"\\]*)"|''([^'']*)'')\s*(?:#.*)?$') {
        throw 'Test steps require a simple url assignment in the [repository] table'
    }
    $liveUrl = $Matches[1] + $Matches[2]
    if ($liveUrl -match '^rest:https?://') {
        $liveUri = [uri]$liveUrl.Substring(5)
        $testUri = [uri]$TestRepositoryUrl.Substring(5)
        if ($liveUri.IdnHost -eq $testUri.IdnHost -and $liveUri.Port -eq $testUri.Port -and
            $liveUri.AbsolutePath.TrimEnd('/') -eq $testUri.AbsolutePath.TrimEnd('/')) {
            throw 'The supplied test repository matches the production endpoint'
        }
    }
    if (-not $sections.ContainsKey('[backup]')) { throw 'Expected a [backup] table' }
    $sections
}

function Assert-TestRepository {
    if ($TestRepositoryUrl -notmatch '^rest:https?://[^\s''"\\]+$' -or
        -not [uri]::IsWellFormedUriString($TestRepositoryUrl.Substring(5), 'Absolute')) {
        throw 'Supply a dedicated -TestRepositoryUrl in rest:https://host/path/ format'
    }
    if (-not $ResticPasswordFile -or -not (Test-Path -LiteralPath $ResticPasswordFile -PathType Leaf)) {
        throw 'Supply -ResticPasswordFile for the initialized test repository'
    }
    if (-not $script:report) { Save-ConfigReport }
    Get-TestProfile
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
        return $item.FullName
    }
    $folder = Join-Path $work 'fixture'
    if (-not (Test-Path -LiteralPath $folder)) {
        $null = New-Item -ItemType Directory $folder
        Set-Content -LiteralPath (Join-Path $folder 'probe.txt') -Value 'hodd server smoke fixture'
    }
    $folder
}

function New-BackupConfig([string]$Step, [hashtable]$TestSettings) {
    $dir = (New-Item -ItemType Directory (Join-Path $work $Step)).FullName
    $path = Join-Path $dir 'smoke.toml'
    if ($Step -eq 'SmallBackup') {
        $folder = Get-FixturePath
        $literal = ConvertTo-Json -Compress -InputObject $folder
        $backupSettings = "paths = [$literal]`nvss = 'required'"
        $excludes = ''
    } else {
        $backupSettings = $TestSettings['[backup]'] -replace '(?m)^\s*(?:state-dir|no-start-after)\s*=.*$', ''
        $excludes = [string]$TestSettings['[exclude]']
        $secret = (Get-Item -LiteralPath $ResticPasswordFile).FullName
        if ($secret -match '[\[\]*?{}\r\n]') { throw 'Use a password file path without glob characters' }
        $privatePaths = @($work, "$work\**", $secret) | ForEach-Object {
            ConvertTo-Json -Compress -InputObject $_.Replace('\', '/')
        }
        $prefix = ($privatePaths -join ', ') + ', '
        $globs = [regex]::new('(?m)^[ \t]*globs[ \t]*=[ \t]*\[')
        if ($globs.IsMatch($excludes)) {
            $excludes = $globs.Replace($excludes, { param($match) $match.Value + $prefix }, 1)
        } else {
            $excludes = "globs = [$($privatePaths -join ', ')]`n$excludes"
        }
    }
    @"
version = 1
[repository]
url = '$TestRepositoryUrl'
password-file = 'password.dpapi'
password-format = "dpapi"
[backup]
state-dir = '.'
$backupSettings
[exclude]
$excludes
[status]
file = 'status.json'
event-log = false
"@ | Set-Content -LiteralPath $path

    $secretText = (Get-Content -LiteralPath $ResticPasswordFile -Raw).Trim()
    if (-not $secretText -or $secretText -match '[\r\n]') { throw 'Expected a single repository password line' }
    try { $secretText | & $Exe password set --config $path }
    finally { Remove-Variable secretText }
    if ($LASTEXITCODE -ne 0) { throw "hodd password set exited $LASTEXITCODE" }
    Invoke-SmokeHodd 'check-config' $path | Out-Host
    $path
}

function Invoke-TestBackup([string]$Step) {
    $testSettings = Assert-TestRepository
    $cfg = New-BackupConfig $Step $testSettings
    $path = Join-Path (Split-Path $cfg) 'status.json'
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
    $null = Assert-TestRepository
    $id = if ($Snapshot) { $Snapshot } else { $smallSnapshot }
    if (-not $id -or ($Snapshot -and -not $TestFolder)) {
        throw 'Run SmallBackup in this invocation or supply both -Snapshot and -TestFolder'
    }
    $folder = Get-FixturePath
    $resticPath = '/' + $folder.Substring(0, 1) + $folder.Substring(2).Replace('\', '/')
    $target = (New-Item -ItemType Directory (Join-Path $work 'restore')).FullName
    & $ResticExe --repo $TestRepositoryUrl --password-file $ResticPasswordFile restore $id `
        --target $target --iinclude $resticPath 2>&1 | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "restic restore exited $LASTEXITCODE" }
    $restored = Join-Path $target ($folder.Substring(0, 1) + $folder.Substring(2))
    Compare-SmokeTree -Source $folder -Restored $restored -Contents -Acl
}

try {
    $exeItem = Get-Item -LiteralPath $Exe
    $configItem = Get-Item -LiteralPath $Config
    if ($exeItem -isnot [IO.FileInfo] -or $configItem -isnot [IO.FileInfo]) {
        throw 'The executable and config paths must both be files'
    }
    $Exe = $exeItem.FullName
    $Config = $configItem.FullName
    foreach ($index in $first..$last) {
        $step = $steps[$index]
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
        $statusLine = $script:report | ForEach-Object { "$_" } |
            Where-Object { $_ -match '^status\s+(.+)$' } | Select-Object -Last 1
        if ($statusLine -match '^status\s+(.+)$' -and (Test-Path -LiteralPath $Matches[1])) {
            Copy-Item -LiteralPath $Matches[1] -Destination (Join-Path $logs 'production-status.json')
        } elseif ($exeItem -is [IO.FileInfo] -and $configItem -is [IO.FileInfo]) {
            $lastStatus = & $Exe status --config $Config --json 2>&1
            $name = if ($LASTEXITCODE -eq 0) { 'production-status.json' } else { 'production-status.txt' }
            $lastStatus | Set-Content -LiteralPath (Join-Path $logs $name)
        }
        $sourceOutput = & $Exe check-config --config $Config --event-source 2>&1
        if ($LASTEXITCODE -eq 0) {
            $provider = ([string]$sourceOutput).Trim()
            if ($provider -match '^[a-zA-Z0-9_. -]+$') {
                $elapsed = [long]((Get-Date) - $begin.AddHours(-24)).TotalMilliseconds
                $query = "*[System[Provider[@Name='$provider'] and TimeCreated[timediff(@SystemTime) <= $elapsed]]]"
                $events = Get-WinEvent -LogName Application -FilterXPath $query -ErrorAction SilentlyContinue
                $events | Select-Object TimeCreated, Id, RecordId, ProviderName, Message |
                    ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $logs 'hodd-events.json')
                $events | ForEach-Object { $_.ToXml() } |
                    Set-Content -LiteralPath (Join-Path $logs 'hodd-events.xml.txt')
            }
        } else {
            $sourceOutput | Set-Content -LiteralPath (Join-Path $logs 'event-source-error.txt')
        }
        Get-WinEvent -FilterHashtable @{ LogName = @('Application', 'System'); StartTime = $begin } `
            -ErrorAction SilentlyContinue |
            Where-Object { $_.ProviderName -match '^(VSS|Volsnap|SQLWRITER|Microsoft-Windows-Volsnap)$' } |
            ForEach-Object { $_.ToXml() } |
            Set-Content -LiteralPath (Join-Path $logs 'vss-events.xml.txt')
    } catch {
        $script:failed = $true
        Write-Host "FAIL collect status and events - $_"
    } finally {
        Stop-Transcript | Out-Null
        Compress-Archive -LiteralPath $logs -DestinationPath $zip
        Write-Host "Diagnostic zip $zip"
    }
}
if ($script:failed) { exit 1 }
exit 0
