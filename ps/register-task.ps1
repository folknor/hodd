# Registers the scheduled task that runs `hodd backup` as SYSTEM, and the `hodd` event log
# source (docs/design.md sections 6.4, 6.5). Run elevated in Windows PowerShell 5.1 (the
# ScheduledTasks module and New-EventLog ship with it). Idempotent: re-running replaces the
# task with the given settings.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File register-task.ps1 -At 22:00
#
# The task's command line holds only the exe and the config path: no secrets (event 4688
# logs command lines). The repository password stays in the DPAPI blob named by the config.
#
# Settings, per design 6.5:
# - principal SYSTEM (ServiceAccount logon; RunLevel is meaningless for SYSTEM and is not
#   relied on);
# - MultipleInstancesPolicy IgnoreNew: a run still going is never doubled;
# - StartWhenAvailable off: a missed start is not caught up later, where it could land in
#   the maintenance window;
# - ExecutionTimeLimit = max-runtime + 30 min: the outer backstop. Task Scheduler then ends
#   hodd without notice; the job object takes the worker with it and the next run
#   reconciles the journal;
# - battery conditions off.
#
# Unproven until run on Windows.

#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    # Daily start time (local).
    [Parameter(Mandatory = $true)][string]$At,
    [string]$Exe = 'C:\Program Files\hodd\hodd.exe',
    [string]$Config = 'C:\ProgramData\hodd\hodd.toml',
    [string]$TaskName = 'hodd backup',
    [string]$TaskPath = '\hodd\',
    # Overrides `[backup] max-runtime` from the config (same syntax: 6h, 90m, 1h30m).
    [string]$MaxRuntime = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

function ConvertTo-Minutes([string]$text) {
    $t = $text.Trim()
    if ($t -notmatch '^(\d+[dhms])+$') {
        throw "cannot parse duration '$text' (use e.g. 6h, 90m, 1h30m)"
    }
    $minutes = 0.0
    foreach ($m in [regex]::Matches($t, '(\d+)([dhms])')) {
        $n = [double]$m.Groups[1].Value
        switch ($m.Groups[2].Value) {
            'd' { $minutes += $n * 1440 }
            'h' { $minutes += $n * 60 }
            'm' { $minutes += $n }
            's' { $minutes += $n / 60 }
        }
    }
    [math]::Ceiling($minutes)
}

# Always quote the argument, doubling backslashes before quotes and at the end as required
# by the Windows command-line parser. In particular, a trailing backslash must not escape
# the closing quote around the config path.
function Quote-WindowsCommandLineArgument([string]$Argument) {
    $quoted = New-Object System.Text.StringBuilder
    [void]$quoted.Append([char]34)
    $backslashes = 0
    foreach ($character in $Argument.ToCharArray()) {
        if ($character -eq [char]92) {
            $backslashes++
            continue
        }
        if ($character -eq [char]34) {
            [void]$quoted.Append([char]92, [int](2 * $backslashes + 1))
            [void]$quoted.Append([char]34)
        } else {
            [void]$quoted.Append([char]92, [int]$backslashes)
            [void]$quoted.Append($character)
        }
        $backslashes = 0
    }
    [void]$quoted.Append([char]92, [int](2 * $backslashes))
    [void]$quoted.Append([char]34)
    $quoted.ToString()
}

if (-not (Test-Path -LiteralPath $Exe)) { throw "hodd not found at $Exe" }
if (-not (Test-Path -LiteralPath $Config)) { throw "config not found at $Config" }

if ($MaxRuntime -eq '') {
    # The [backup] table's max-runtime, else hodd's default.
    $MaxRuntime = '6h'
    $inBackup = $false
    foreach ($line in Get-Content -LiteralPath $Config) {
        if ($line -match '^\s*\[(.+?)\]\s*$') { $inBackup = ($Matches[1].Trim() -eq 'backup'); continue }
        if ($inBackup -and $line -match '^\s*max-runtime\s*=\s*["'']([^"'']+)["'']') {
            $MaxRuntime = $Matches[1]
        }
    }
}
$limit = New-TimeSpan -Minutes ((ConvertTo-Minutes $MaxRuntime) + 30)

# Check the config parses before scheduling it.
& $Exe check-config --config $Config | Out-Null
if ($LASTEXITCODE -ne 0) { throw "hodd check-config failed ($LASTEXITCODE)" }

$configArgument = Quote-WindowsCommandLineArgument $Config
$action = New-ScheduledTaskAction -Execute $Exe -Argument "backup --config $configArgument"
$trigger = New-ScheduledTaskTrigger -Daily -At $At
$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet `
    -MultipleInstances IgnoreNew `
    -ExecutionTimeLimit $limit `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries
# New-ScheduledTaskSettingsSet leaves StartWhenAvailable off unless asked; make it explicit.
$settings.StartWhenAvailable = $false

Register-ScheduledTask -TaskName $TaskName -TaskPath $TaskPath -Action $action `
    -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
Write-Host "registered $TaskPath$TaskName daily at $At, ExecutionTimeLimit $limit"

# Event source for `[status] event-log = true`. New-EventLog registers
# EventLogMessages.dll as the message file, whose text for every event id is the
# insertion string, so hodd's status JSON shows up as the message.
if (-not [System.Diagnostics.EventLog]::SourceExists('hodd')) {
    New-EventLog -LogName Application -Source 'hodd'
    Write-Host "registered event source hodd (Application log)"
}
