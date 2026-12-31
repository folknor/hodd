#Requires -Version 7.2
$ErrorActionPreference = 'Stop'

# The production functions that wait for a task, without the Windows-only setup of their scripts.
# Wait-HoddTask itself is the real one, from the module.
$repo = Split-Path -Parent $PSScriptRoot
Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1') -Force
Import-Module (Join-Path $repo 'ps/HoddSmoke.psm1') -Force

# What Task Scheduler reports for a task that is running and for one that has not run yet.
$running = 267009
$notRun = 267011
$timestamp = Get-Date
$script:poll = 0
$script:mode = 'Demand'
# Global, so that the module finds these before the real commands.
function global:Get-ScheduledTaskInfo {
    $result = if ($script:mode -eq 'Demand') {
        @(0, 0, $running, 1)[$script:poll]
    } else {
        @($notRun, 0, $running, 0)[$script:poll]
    }
    [pscustomobject]@{ LastRunTime = $timestamp; LastTaskResult = $result }
}
function global:Get-ScheduledTask { [pscustomobject]@{ State = 'Ready' } }
function Read-Status {
    if ($script:poll -eq 0) {
        return [pscustomobject]@{ run_id = 'prior-run'; exit_code = 0 }
    }
    [pscustomobject]@{ run_id = 'fresh-run'; exit_code = 1 }
}
function global:Start-Sleep {
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidOverwritingBuiltInCmdlets', '',
        Justification = 'Each poll of a waiter advances the mocked task')]
    param()
    $script:poll++
    if ($script:poll -gt 3) { throw 'Waiter ignored the completed run' }
    if ($script:mode -eq 'System') {
        if ($script:poll -eq 1) {
            'S-1-5-18' | Set-Content -LiteralPath (Join-Path $logs 'check-system.txt')
        }
        if ($script:poll -eq 2) {
            '0' | Set-Content -LiteralPath (Join-Path $work 'system-result.txt')
        }
    }
}
function New-ScheduledTaskAction {}
function New-ScheduledTaskPrincipal {}
function New-ScheduledTaskSettingsSet {}
function Register-ScheduledTask {}
function Start-ScheduledTask {}
function Unregister-ScheduledTask {}

$previousRunId = (Read-Status).run_id
. (Get-ProductionFunction (Join-Path $repo 'scripts/windows-e2e.ps1') 'Test-ScheduledRunStatus')
$info = Wait-HoddTask 'mock task' '\mock\' (New-TimeSpan -Minutes 1) {
    param($taskInfo)
    Test-ScheduledRunStatus $taskInfo $previousRunId
}
if ($script:poll -ne 3 -or $info.LastTaskResult -ne 1) {
    throw 'Demand start accepted stale status, an old result, or a running task'
}

$script:mode = 'System'
$script:poll = 0
$work = (New-Item -ItemType Directory (Join-Path $repo "data/test-scratch/system-check-$([guid]::NewGuid())")).FullName
try {
    $logs = (New-Item -ItemType Directory (Join-Path $work 'logs')).FullName
    $Exe = 'mock-hodd'
    $Config = 'mock-config'
    $systemCheckScript = Join-Path $repo 'ps/smoke-system-check.ps1'
    $taskName = 'mock task'
    . (Get-ProductionFunction (Join-Path $repo 'ps/server-smoke.ps1') 'Invoke-SystemCheck')
    Invoke-SystemCheck
    if ($script:poll -ne 3) { throw 'SYSTEM check accepted a partial result or a running task' }
    $worker = Join-Path $work 'check-system.ps1'
    if ((Get-FileHash -LiteralPath $worker).Hash -ne (Get-FileHash -LiteralPath $systemCheckScript).Hash) {
        throw 'The SYSTEM task was not given smoke-system-check.ps1'
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}

Write-Host 'PASS scheduled task completion with unchanged LastRunTime'
