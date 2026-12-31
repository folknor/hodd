#Requires -Version 7.2
# Proves that lint-powershell.ps1 fails on what it claims to catch. Run by scripts/lint.sh.
param([Parameter(Mandatory)][string]$AnalyzerDirectory)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$root = (New-Item -ItemType Directory (Join-Path $repo "data/test-scratch/lint-$([guid]::NewGuid())")).FullName

# Lints one checkout that has these files beside two that others load, and returns the exit code
# and the output. Starting the analyzer takes seconds, so many files share a checkout.
function Invoke-Lint([string]$Name, $Files) {
    $checkout = (New-Item -ItemType Directory (Join-Path $root $Name)).FullName
    & git init --quiet $checkout
    if ($LASTEXITCODE -ne 0) { throw "git init exited $LASTEXITCODE" }
    Set-Content -LiteralPath (Join-Path $checkout 'helper.ps1') -Value "function Get-Sample { 'sample' }"
    Set-Content -LiteralPath (Join-Path $checkout 'Shared.psm1') `
        -Value "function Get-Shared { Get-Private }`nfunction Get-Private { 'x' }`nExport-ModuleMember -Function 'Get-Shared'"
    foreach ($file in $Files.Keys) { Set-Content -LiteralPath (Join-Path $checkout $file) -Value $Files[$file] }
    $output = @(& (Join-Path $PSHOME 'pwsh') -NoProfile -NonInteractive -File (
            Join-Path $PSScriptRoot 'lint-powershell.ps1') -AnalyzerDirectory $AnalyzerDirectory -Checkout $checkout 2>&1)
    $LASTEXITCODE, ($output -join "`n")
}

$dot = ". (Join-Path `$PSScriptRoot 'helper.ps1')`n"
$import = "Import-Module (Join-Path `$PSScriptRoot 'Shared.psm1') -Force`n"
$clean = @{
    'commands.ps1' = "$dot${import}Get-Sample`nGet-Shared`nGet-ScheduledTask -TaskPath '\hodd\'"
    'variables.ps1' = 'param([int]$Given) $one, [int]$two = 1, $Given; $script:three = "$one$two"; ' +
        'foreach ($item in $three) { "$item $env:PATH" -match "(.)"; $Matches[1] }'
}
$unassigned = 'Variable reslut is read, but never assigned'
$unloaded = 'is neither defined nor loaded in this file'
# File name, content, and the only problem that the lint may report for it.
$bad = @(
    @('syntax.ps1', 'if ($true) {', '1 ParseError'),
    @('extension-case.PS1', 'if ($true) {', '1 ParseError'),
    # Beside helper.ps1, which has to stay a file of its own.
    @('Helper.ps1', 'if ($true) {', '1 ParseError'),
    @('rule.ps1', "if (2 > 1) { 'more' }", '1 PSPossibleIncorrectUsageOfRedirectionOperator'),
    @('command.ps1', "Register-ScheduledTaks -TaskName 'x'", '1 Unknown literal command Register-ScheduledTaks'),
    @('parameter.ps1', "Get-ScheduledTask -TaskPhat '\hodd\'", "1 PSUseCompatibleCommands .*'TaskPhat'"),
    @('variable.ps1', '$result = 1; if ($reslut) { $result }', "1 $unassigned"),
    @('variable-in-string.ps1', '$result = 1; "$result $($reslut)"', "1 $unassigned"),
    @('variable-property.ps1', '$reslut.name = 1', "1 $unassigned"),
    @('lost-dot-source.ps1', "'helper.ps1'`nGet-Sample", "2 Function Get-Sample $unloaded"),
    @('lost-import.ps1', "'Shared.psm1'`nGet-Shared", "2 Function Get-Shared $unloaded"),
    @('not-exported.ps1', "${import}Get-Private", "2 Function Get-Private $unloaded"),
    # Naming a function to the loader stands for that function alone.
    @('lifted.ps1', ("function Get-ProductionFunction {}`n. (Get-ProductionFunction 'helper.ps1' 'Get-Sample')`n" +
        "Get-Sample`nGet-Shared"), "4 Function Get-Shared $unloaded")
)

try {
    $code, $output = Invoke-Lint 'clean' $clean
    if ($code -ne 0) { throw "The clean files exited ${code}: $output" }

    # Names that differ only in case are two files, which a hashtable literal would merge.
    $files = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::Ordinal)
    foreach ($case in $bad) { $files.Add($case[0], $case[1]) }
    $code, $output = Invoke-Lint 'bad' $files
    if ($code -eq 0) { throw "The bad files passed: $output" }
    $reported = @([regex]::Matches($output, '(?m)^([^\s:]+\.(?i:psm?1)):\d') | ForEach-Object { $_.Groups[1].Value })
    foreach ($case in $bad) {
        if ($output -cnotmatch "(?m)^$([regex]::Escape($case[0])):$($case[2])") {
            throw "$($case[0]) was not reported with '$($case[2])': $output"
        }
        if (@($reported -ceq $case[0]).Count -ne 1) { throw "$($case[0]) was reported more than once: $output" }
    }
    if ($reported.Count -ne $bad.Count) { throw "Another file was reported: $output" }
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
Write-Host 'PASS PowerShell lint'
# A caller such as Actions checks $LASTEXITCODE, still set by an expected failure.
exit 0
