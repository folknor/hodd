# Registers the scheduled task that runs `hodd backup` as SYSTEM, and hodd's event log
# source in the Application log. Run elevated in PowerShell 7.2 or later. Idempotent:
# re-running replaces the task with the given settings.
#
#   pwsh -NoProfile -ExecutionPolicy Bypass -File register-task.ps1 -At 20:00
#
# The task's command line holds only the exe, the config path and the task time limit: no
# secrets (event 4688 logs command lines). The password file is read by hodd under the
# task account. Run check-config to check readability under the registering account.
#
# Task Scheduler settings:
# - principal SYSTEM (ServiceAccount logon);
# - MultipleInstancesPolicy IgnoreNew: a run still going is never doubled;
# - StartWhenAvailable off: a missed start is not caught up later, where it could land in
#   the maintenance window;
# - ExecutionTimeLimit = max-runtime + 30 min: the outer backstop. Task Scheduler then ends
#   hodd without notice; the job object takes the worker with it and the next run
#   reconciles the journal. The limit is fixed at registration and also passed to `backup`
#   as --task-time-limit-minutes; a run whose config needs more refuses to start (fatal
#   status, no hooks) until this script is re-run (`hodd check-config` shows the limit
#   needed). Lowering max-runtime leaves the old, looser backstop in place;
# - battery conditions off.
#
# Unproven until run on Windows.

#Requires -Version 7.2
#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    # Daily start time (local).
    [Parameter(Mandatory = $true)][string]$At,
    [string]$Exe = 'C:\Program Files\hodd\hodd.exe',
    [string]$Config = 'C:\ProgramData\hodd\hodd.toml',
    [string]$TaskName = 'hodd backup',
    [string]$TaskPath = '\hodd\',
    # Overrides the runtime used to calculate the task limit only (at least the configured max-runtime).
    [string]$MaxRuntime = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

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

$exeFile = Get-Item -LiteralPath $Exe -Force
if ($exeFile -isnot [System.IO.FileInfo]) { throw "hodd is not a file: $Exe" }
$Exe = $exeFile.FullName
$configFile = Get-Item -LiteralPath $Config -Force
if ($configFile -isnot [System.IO.FileInfo]) { throw "config is not a file: $Config" }
$Config = $configFile.FullName

function Invoke-ConfigProbe([string]$Label, [string[]]$Arguments) {
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) { throw "hodd check-config $Label failed ($LASTEXITCODE)" }
}

# Validate the config and ask hodd for the complete Task Scheduler limit.
$checkArgs = @('check-config', '--config', $Config, '--task-time-limit')
if ($MaxRuntime -ne '') {
    $checkArgs += "--task-max-runtime=$MaxRuntime"
}
$limitOutput = Invoke-ConfigProbe 'task-time-limit' $checkArgs

$limitMinutes = 0
if (-not [int]::TryParse([string]$limitOutput, [System.Globalization.NumberStyles]::None,
        [System.Globalization.CultureInfo]::InvariantCulture, [ref]$limitMinutes) -or $limitMinutes -le 0) {
    throw 'hodd check-config did not return a supported task time limit in minutes'
}
$limit = New-TimeSpan -Minutes $limitMinutes

$configArgument = Quote-WindowsCommandLineArgument $Config
# The same minutes go on the command line, so `backup` can refuse a config that outgrew them.
$backupArguments = "backup --config $configArgument --task-time-limit-minutes $limitMinutes"
# hodd is the task's action itself: its log is the run's hodd.log in the state directory,
# so no wrapper stands between Task Scheduler and the process it ends at the time limit.
$action = New-ScheduledTaskAction -Execute $Exe -Argument $backupArguments
$trigger = New-ScheduledTaskTrigger -Daily -At $At
$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount
$settings = New-ScheduledTaskSettingsSet `
    -MultipleInstances IgnoreNew `
    -ExecutionTimeLimit $limit `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries
# New-ScheduledTaskSettingsSet leaves StartWhenAvailable off unless asked; make it explicit.
$settings.StartWhenAvailable = $false

# Validate or create the source before publishing the task.
# Event source for `[status] event-log = true`. PowerShell 7 has no New-EventLog;
# EventLog.CreateEventSource registers the .NET runtime's event message file, whose text
# for every event id is the insertion string, so hodd's status JSON shows up as the
# message. That file lives in the PowerShell installation; if an upgrade moves it, the
# Event Viewer shows "description cannot be found" until the source is re-created.
# The source name comes from hodd itself so the two cannot drift apart.
$sourceOutput = Invoke-ConfigProbe 'event-source' @('check-config', '--config', $Config, '--event-source')
$source = ([string]$sourceOutput).Trim()
if ($source -eq '') { throw 'hodd check-config did not return an event source name' }
if ([System.Diagnostics.EventLog]::SourceExists($source)) {
    # A source belongs to exactly one log; hodd writes to Application. A source of the same
    # name under another log would take hodd's events there, so refuse rather than guess.
    $log = [System.Diagnostics.EventLog]::LogNameFromSourceName($source, '.')
    if ($log -ne 'Application') {
        throw "event source $source is registered under the $log log, not Application; remove it ([System.Diagnostics.EventLog]::DeleteEventSource('$source')) and re-run"
    }
} else {
    [System.Diagnostics.EventLog]::CreateEventSource($source, 'Application')
    Write-Host "registered event source $source (Application log)"
}

Register-ScheduledTask -TaskName $TaskName -TaskPath $TaskPath -Action $action `
    -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
Write-Host "registered $TaskPath$TaskName daily at $At, ExecutionTimeLimit $limit"
Write-Host 'the limit does not follow config edits: runs refuse to start after max-runtime outgrows it, until this script is re-run'
