#Requires -Version 7.2
# Tests what the Windows test scripts share, as far as that needs no Windows. Run by scripts/lint.sh.
param(
    # Set when this script starts itself, to stand in for a test script and one that it calls.
    [ValidateSet('Caller', 'Called')][string]$As
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1

if ($As -eq 'Called') {
    # As windows-cache.ps1 and windows-sql.ps1 import it.
    Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1')
    Invoke-TestGroup 'called group' {
        Invoke-TestCase -Required 'needed' { throw 'on purpose' }
        Invoke-TestCase 'dependent' { }
    }
    return
}

Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1') -Force
if ($As -eq 'Caller') {
    Invoke-TestGroup 'whole run' {
        $local = 'visible'
        Invoke-TestCase 'a body sees where it was written' { if ($local -ne 'visible') { throw 'wrong scope' } }
        & $PSCommandPath -As Called
        Invoke-TestCase 'independent' { }
        Write-Host "COUNT $(Get-TestFailureCount)"
        throw 'between cases'
    }
    Write-Host "COUNT $(Get-TestFailureCount)"
    if (Get-TestFailureCount) { exit 1 }
    exit 0
}

$repo = Split-Path -Parent $PSScriptRoot
Import-Module (Join-Path $repo 'ps/HoddSmoke.psm1') -Force

function Assert-Equal($Actual, $Expected, [string]$What) {
    if ("$Actual" -cne "$Expected") { throw "$What - expected '$Expected', got '$Actual'" }
}

function Assert-Throws([scriptblock]$Action, [string]$Pattern) {
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -match $Pattern) { return }
        throw
    }
    throw "Expected a failure like $Pattern"
}

# Registration normally sees only resolved file names. Exercise parser boundary
# cases directly, including quotes that cannot occur in Windows file names.
. (Get-ProductionFunction (Join-Path $repo 'ps/register-task.ps1') 'ConvertTo-WindowsCommandLineArgument')
foreach ($case in @(
        @('', '""'), @('C:\a b\file', '"C:\a b\file"'),
        @('a"b', '"a\"b"'), @('a\"b', '"a\\\"b"'),
        @('x\', '"x\\"'), @('x\\', '"x\\\\"'))) {
    Assert-Equal (ConvertTo-WindowsCommandLineArgument $case[0]) $case[1] 'Task argument quoting'
}

$pwsh = Join-Path $PSHOME $(if ($IsWindows) { 'pwsh.exe' } else { 'pwsh' })
$root = (New-Item -ItemType Directory (Join-Path $repo "data/test-scratch/windows-scripts-$([guid]::NewGuid())")).FullName
try {
    # The failure count of a called script reaches the caller, a failed required case skips only
    # its own group, and it is counted once.
    $output = @(& $pwsh -NoProfile -NonInteractive -File $PSCommandPath -As Caller)
    Assert-Equal $LASTEXITCODE 1 'Exit code after a failure'
    $summary = $output -match '^(PASS|SKIP|COUNT|FAIL) ' -replace '^(FAIL [^-]*) - .*', '$1'
    Assert-Equal ($summary -join '|') ('PASS a body sees where it was written|FAIL needed|' +
        'SKIP the rest of called group, which needs the case that failed|PASS independent|COUNT 1|' +
        'FAIL whole run|COUNT 2') 'Reported cases'

    foreach ($case in @(
            @('C:\hodd-e2e\source tree', '/C/hodd-e2e/source tree', 'C/hodd-e2e/source tree'),
            @('d:\Shares\', '/d/Shares', 'd/Shares'), @('C:\', '/C', 'C'),
            @("D:\sn$([char]0xF8)", "/D/sn$([char]0xF8)", "D/sn$([char]0xF8)"))) {
        Assert-Equal (ConvertTo-ResticPath $case[0]) $case[1] 'Path in restic'
        # Join-Path writes the separator of the system it runs on.
        Assert-Equal (Get-ResticRestorePath '/restore' $case[0]).Replace('\', '/') "/restore/$($case[2])" 'Restored path'
    }
    foreach ($path in '\\nas\share\x', '\\?\C:\x', '\\?\UNC\nas\share', '\\.\C:', 'C:', 'C:x', '\x', 'x\y', '1:\x') {
        Assert-Throws { ConvertTo-ResticPath $path } 'Expected an absolute path on a drive letter'
        Assert-Throws { Get-ResticRestorePath '/restore' $path } 'Expected an absolute path on a drive letter'
    }

    # The scheduled task tests cover the wait itself. Here, what its callers can get wrong.
    function global:Get-ScheduledTaskInfo { [pscustomobject]@{ LastRunTime = $null; LastTaskResult = 7 } }
    function global:Get-ScheduledTask { [pscustomobject]@{ State = 'Ready' } }
    foreach ($check in { }, { 'text' }, { 'text'; $true }) {
        Assert-Throws { Wait-HoddTask 'mock' '\' (New-TimeSpan -Minutes 1) $check } 'did not answer with one Boolean'
    }
    Assert-Throws { Wait-HoddTask 'mock' '\' (New-TimeSpan -Seconds -5) { $false } } 'did not finish .* last result 7'
    Assert-Throws { Wait-HoddTask 'mock' '\' (New-TimeSpan -Minutes 1) { throw 'gave up' } } '^gave up$'

    foreach ($name in 'RESTIC_VERSION', 'SQL_SERVER_EXPRESS_CHOCOLATEY_VERSION') {
        if (-not (Get-InteropPin $name)) { throw "No $name" }
    }
    Assert-Throws { Get-InteropPin 'NO_SUCH_PIN' } 'does not pin NO_SUCH_PIN'
    $pins = Join-Path $root 'pins.env'
    foreach ($bad in 'A=1 ', 'A = 1', 'a=1', 'A="1"', 'A=', 'export A=1', ' # note', 'A=1 # note', '') {
        Set-Content -LiteralPath $pins -Value 'B=2', $bad, 'C=3'
        Assert-Throws { Get-InteropPin 'B' $pins } 'Malformed pin'
    }
    Set-Content -LiteralPath $pins -Value 'A=1', 'A=2'
    Assert-Throws { Get-InteropPin 'A' $pins } 'pinned twice'

    # An explicit argument replaces the one in the shared inputs, as every variant relies on.
    $inputs = @{
        Repository = 'rest:http://127.0.0.1:8000/smoke/'; PasswordFile = 'C:\it\pw'; PasswordFormat = 'dpapi'
        Vss = 'required'; VssWriters = '"lenient"'; MaxRuntime = '5m'; CleanupBudget = '30s'; EventLog = $true
    }
    $file = Join-Path $root 'config.toml'
    Write-HoddTestConfig @inputs -Path $file -Roots 'C:\a b', 'D:\c' -StateDir 'C:\state' -Vss 'off' -Extra "[[hook]]`nname = `"x`""
    Assert-Equal ((Get-Content -LiteralPath $file) -join '|') ("version = 1|[repository]|" +
        "url = 'rest:http://127.0.0.1:8000/smoke/'|password-file = 'C:\it\pw'|password-format = `"dpapi`"|[backup]|" +
        "paths = ['C:\a b', 'D:\c']|state-dir = 'C:\state'|vss = `"off`"|vss-writers = `"lenient`"|" +
        "max-runtime = `"5m`"|cleanup-budget = `"30s`"|[status]|event-log = true|[[hook]]|name = `"x`"") 'Rendered config'
    Write-HoddTestConfig -Path $file -Repository '/repo' -PasswordFile '/pw' -PasswordFormat 'plain' -Roots '/data' `
        -Vss 'off' -MaxRuntime '30s' -CleanupBudget '2s'
    Assert-Equal ((Get-Content -LiteralPath $file) -join '|') ("version = 1|[repository]|url = '/repo'|" +
        "password-file = '/pw'|password-format = `"plain`"|[backup]|paths = ['/data']|vss = `"off`"|" +
        "max-runtime = `"30s`"|cleanup-budget = `"2s`"") 'Rendered config without the optional parts'
    Assert-Throws { Write-HoddTestConfig @inputs -Path $file -Roots "C:\it's" } 'TOML literal'

    # Native calls: exit codes, output, stderr and stdin. PowerShell stands in for the program.
    $native = @('-NoProfile', '-NonInteractive', '-Command')
    Assert-Equal (Invoke-Native $pwsh ($native + "'out'; exit 3") -ExpectedExit 0, 3) 'out' 'Native output'
    Assert-Throws { Invoke-Native $pwsh ($native + 'exit 3') } 'exited 3'
    Assert-Throws { Invoke-Native '' @() } 'Required executable is unavailable'
    $log = Join-Path $root 'native.txt'
    $null = Invoke-Native $pwsh ($native + "'out'; [Console]::Error.WriteLine('err')") -Log $log
    Assert-Equal ((Get-Content -LiteralPath $log | Sort-Object) -join '|') 'err|out' 'Native log'

    $echo = "[Console]::Out.WriteLine('got ' + [Console]::In.ReadToEnd().Trim()); [Console]::Error.WriteLine('err'); exit 4"
    $returned = 'secret' | Invoke-LoggedHodd -Exe $pwsh -Logs $root -Label 'echo' -Arguments ($native + $echo) -ExpectedExit 4
    if ($null -ne $returned) { throw "Invoke-LoggedHodd returned $returned" }
    Assert-Equal (Get-Content -LiteralPath (Join-Path $root 'hodd-01-echo.stdout.txt')) 'got secret' 'Stdin and stdout'
    Assert-Equal (Get-Content -LiteralPath (Join-Path $root 'hodd-01-echo.stderr.txt')) 'err' 'Stderr'
    Assert-Throws { Invoke-LoggedHodd -Exe $pwsh -Logs $root -Label 'code' -Arguments ($native + 'exit 4') } `
        'hodd code exited 4, expected 0 \(see .*hodd-02-code logs\)'

    # A check of spelling: PowerShell reads a status field that does not exist as null, which would
    # satisfy a check that something is absent. By convention these variables hold a hodd status.
    # The hodd crate keeps the golden file equal to what it writes.
    $golden = Get-Content -Raw -LiteralPath (Join-Path $repo 'crates/hodd/src/status.golden.json') | ConvertFrom-Json -AsHashtable
    $holders = 'status', 'stalled', 'backup', 'scheduled', 'result', 'rendered'
    $seen = 0
    foreach ($source in 'ps/server-smoke.ps1', 'scripts/HoddTest.psm1', 'scripts/windows-cache.ps1',
        'scripts/windows-e2e.ps1', 'scripts/windows-lifecycle.ps1', 'scripts/windows-sql.ps1') {
        $ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $repo $source), [ref]$null, [ref]$null)
        $members = $ast.FindAll({
            param($node)
            $node -is [Management.Automation.Language.MemberExpressionAst] -and
                $node.Expression -is [Management.Automation.Language.VariableExpressionAst] -and
                ($node.Expression.VariablePath.UserPath -replace '^script:', '') -in $holders
        }, $true)
        foreach ($member in $members) {
            $seen++
            if (-not $golden.ContainsKey($member.Member.Value)) {
                throw "${source}:$($member.Extent.StartLineNumber) hodd's status has no field $($member.Member.Value)"
            }
        }
    }
    if ($seen -lt 50) { throw "Found only $seen reads of a status, so the variables have other names now" }
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
Write-Host 'PASS shared code of the Windows scripts'
# A caller such as Actions checks $LASTEXITCODE, still set by an expected failure.
exit 0
