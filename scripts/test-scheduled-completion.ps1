#Requires -Version 7.2
$ErrorActionPreference = 'Stop'

# The named functions of one production script, without running its Windows-only setup. Each
# waiter is loaded in its own scope, so neither script can stand in for the other.
$repo = Split-Path -Parent $PSScriptRoot
function Get-ProductionFunction([string]$Source, [string[]]$Names) {
    $tokens = $null
    $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile(
        (Join-Path $repo $Source), [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
    $texts = foreach ($name in $Names) {
        $found = @($ast.FindAll({
            param($node)
            $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name
        }, $false))
        if ($found.Count -ne 1) { throw "Expected one function $name in $Source, found $($found.Count)" }
        $found[0].Extent.Text
    }
    [scriptblock]::Create($texts -join "`n")
}

$taskName = 'mock task'
$taskPath = '\mock\'
$taskRunning = 0x41301
$taskHasNotRun = 0x41303
$timestamp = Get-Date
$script:poll = 0
$script:mode = 'Demand'
function Get-ScheduledTaskInfo {
    $result = if ($script:mode -eq 'Demand') {
        @(0, 0, $taskRunning, 1)[$script:poll]
    } else {
        @($taskHasNotRun, 0, $taskRunning, 0)[$script:poll]
    }
    [pscustomobject]@{ LastRunTime = $timestamp; LastTaskResult = $result }
}
function Get-ScheduledTask { [pscustomobject]@{ State = 'Ready' } }
function Read-Status {
    if ($script:poll -eq 0) {
        return [pscustomobject]@{ run_id = 'prior-run'; exit_code = 0 }
    }
    [pscustomobject]@{ run_id = 'fresh-run'; exit_code = 1 }
}
function Start-Sleep {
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
$info = & {
    . (Get-ProductionFunction 'scripts/windows-e2e.ps1' 'Wait-ScheduledTaskRun', 'Test-ScheduledRunStatus')
    Wait-ScheduledTaskRun -Deadline ((Get-Date).AddMinutes(1)) -NewRun {
        param($taskInfo)
        Test-ScheduledRunStatus $taskInfo $previousRunId
    }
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
    & {
        . (Get-ProductionFunction 'ps/server-smoke.ps1' 'Invoke-SystemCheck')
        Invoke-SystemCheck
    }
    if ($script:poll -ne 3) { throw 'SYSTEM check accepted a partial result or a running task' }
    $worker = Join-Path $work 'check-system.ps1'
    if ((Get-FileHash -LiteralPath $worker).Hash -ne (Get-FileHash -LiteralPath $systemCheckScript).Hash) {
        throw 'The SYSTEM task was not given smoke-system-check.ps1'
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}

Write-Host 'PASS scheduled task completion with unchanged LastRunTime'
