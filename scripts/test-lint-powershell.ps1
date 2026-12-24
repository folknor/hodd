#Requires -Version 7.2
# Proves that lint-powershell.ps1 fails on what it claims to catch. Run by scripts/lint.sh.
param([Parameter(Mandatory)][string]$AnalyzerDirectory)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$root = (New-Item -ItemType Directory (Join-Path $repo "data/test-scratch/lint-$([guid]::NewGuid())")).FullName

function Assert-Lint([string]$Name, [string]$Body, [string]$Expected, [string]$File = 'case.ps1') {
    $checkout = (New-Item -ItemType Directory (Join-Path $root $Name)).FullName
    & git init --quiet $checkout
    if ($LASTEXITCODE -ne 0) { throw "git init exited $LASTEXITCODE" }
    Set-Content -LiteralPath (Join-Path $checkout 'helper.ps1') -Value "function Get-Sample { 'sample' }"
    Set-Content -LiteralPath (Join-Path $checkout $File) -Value $Body
    $output = (& (Join-Path $PSHOME 'pwsh') -NoProfile -NonInteractive -File (
            Join-Path $PSScriptRoot 'lint-powershell.ps1') -AnalyzerDirectory $AnalyzerDirectory -Checkout $checkout 2>&1) -join "`n"
    $code = $LASTEXITCODE
    if ($Expected) {
        if ($code -eq 0 -or $output -notmatch $Expected) { throw "$Name exited $code without '$Expected': $output" }
    } elseif ($code -ne 0) {
        throw "$Name exited ${code}: $output"
    }
}

try {
    Assert-Lint 'clean' "Get-Sample`nGet-ScheduledTask -TaskPath '\hodd\'" ''
    Assert-Lint 'syntax' "if (`$true) {" 'case\.ps1:1 ParseError'
    Assert-Lint 'extension-case' "if (`$true) {" 'case\.PS1:1 ParseError' 'case.PS1'
    # Beside helper.ps1, which has to stay a file of its own.
    Assert-Lint 'name-case' "if (`$true) {" 'Helper\.ps1:1 ParseError' 'Helper.ps1'
    Assert-Lint 'rule'"if (2 > 1) { 'more' }" 'case\.ps1:1 PSPossibleIncorrectUsageOfRedirectionOperator'
    Assert-Lint 'command' "Register-ScheduledTaks -TaskName 'x'" 'case\.ps1:1 Unknown literal command Register-ScheduledTaks'
    Assert-Lint 'parameter' "Get-ScheduledTask -TaskPhat '\hodd\'" "case\.ps1:1 PSUseCompatibleCommands .*'TaskPhat'"
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
Write-Host 'PASS PowerShell lint'
