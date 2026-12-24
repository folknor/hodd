#Requires -Version 7.2
# Parses and analyzes every PowerShell file of the checkout. Run by scripts/lint.sh.
#
# It proves that the files parse at the pinned PowerShell, that the analyzer's selected rules
# hold, and that every literal command name is spelled like one hodd knows. It does not prove
# that a function is visible where it is called: a lost dot-source, a conditional definition or
# a function only a test mocks goes unseen. Neither are dynamic calls, splatted arguments,
# PowerShell written in strings, or the run blocks of the workflows.
param(
    [Parameter(Mandatory)][string]$AnalyzerDirectory,
    # The git checkout to lint. scripts/test-lint-powershell.ps1 passes its fixtures here.
    [string]$Checkout = (Split-Path -Parent $PSScriptRoot)
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
# Modules installed for the user must not change the result.
$env:PSModulePath = Join-Path $PSHOME 'Modules'

# Commands outside the profile: native programs, cmdlets newer than PowerShell 7.0, and cmdlets
# of modules a script installs or imports itself.
$otherCommands = @(
    'cargo'
    'choco.exe'
    'git'
    'Invoke-ScriptAnalyzer' # from the pinned module imported below
)

Import-Module (Join-Path $AnalyzerDirectory 'PSScriptAnalyzer.psd1')
$settings = Join-Path $PSScriptRoot 'PSScriptAnalyzerSettings.psd1'
$problems = [Collections.Generic.List[string]]::new()

# Untracked files count, so a new script is linted before it is staged. A file deleted but not
# yet staged is still listed, and skipped.
$listing = & git -C $Checkout ls-files -z --cached --others --exclude-standard -- `
    ':(icase)*.ps1' ':(icase)*.psm1' ':(icase)*.psd1'
if ($LASTEXITCODE -ne 0) { throw "git ls-files exited $LASTEXITCODE" }
$files = @(($listing -join "`n").Split([char]0) | Where-Object { $_ } | Sort-Object -Unique -CaseSensitive |
    Where-Object { Test-Path -LiteralPath (Join-Path $Checkout $_) -PathType Leaf })
if ($files.Count -eq 0) { throw 'Found no PowerShell files to lint' }

$known = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($name in $otherCommands) { $null = $known.Add($name) }
$profileName = (Import-PowerShellDataFile -LiteralPath $settings).Rules.PSUseCompatibleCommands.TargetProfiles[0]
$profilePath = Join-Path $AnalyzerDirectory "compatibility_profiles/$profileName.json"
$runtime = (Get-Content -Raw -LiteralPath $profilePath | ConvertFrom-Json -AsHashtable).Runtime
foreach ($module in $runtime.Modules.Values) {
    foreach ($version in $module.Values) {
        foreach ($kind in 'Cmdlets', 'Functions', 'Aliases') {
            if ($version.ContainsKey($kind)) {
                foreach ($name in $version[$kind].Keys) { $null = $known.Add($name) }
            }
        }
    }
}

$calls = [Collections.Generic.List[object]]::new()
foreach ($file in $files) {
    $path = Join-Path $Checkout $file
    $tokens = $null
    $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile($path, [ref]$tokens, [ref]$errors)
    if ($errors.Count) {
        foreach ($item in $errors) {
            $problems.Add("${file}:$($item.Extent.StartLineNumber) ParseError $($item.Message)")
        }
        continue
    }
    foreach ($node in $ast.FindAll({ $true }, $true)) {
        if ($node -is [Management.Automation.Language.FunctionDefinitionAst]) {
            $null = $known.Add($node.Name)
        } elseif ($node -is [Management.Automation.Language.CommandAst] -and $node.GetCommandName()) {
            $calls.Add([pscustomobject]@{
                File = $file; Line = $node.Extent.StartLineNumber; Name = $node.GetCommandName()
            })
        }
    }
    foreach ($finding in @(Invoke-ScriptAnalyzer -Path $path -Settings $settings)) {
        $problems.Add("${file}:$($finding.Line) $($finding.RuleName) $($finding.Message)")
    }
}
foreach ($call in $calls) {
    if (-not $known.Contains($call.Name)) {
        $problems.Add("$($call.File):$($call.Line) Unknown literal command $($call.Name): " +
            'correct it, or list it in $otherCommands in scripts/lint-powershell.ps1')
    }
}

if ($problems.Count) {
    $problems | Write-Output
    exit 1
}
# scripts/lint.sh requires this last line.
'PASS every PowerShell file'
