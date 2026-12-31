#Requires -Version 7.2
# Parses and analyzes every PowerShell file of the checkout. Run by scripts/lint.sh.
#
# It proves that the files parse at the pinned PowerShell and that the analyzer's selected rules
# hold. Of every literal command name it proves that it is spelled like one hodd knows, and of a
# function of hodd's own that the calling file defines it or loads it: imports the module that
# exports it, dot-sources its file, or names it to Get-ProductionFunction. Of every variable read,
# also in a string, it proves that the same file or one that it dot-sources assigns that name
# somewhere. So a script cannot read the variables of one that loads it. Pass them as parameters.
#
# The last two do not follow scopes and order: a name assigned only in another function or later
# passes here, and strict mode has to catch it. Dynamic calls, splatted arguments, PowerShell
# written in strings and the run blocks of the workflows are not checked.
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

# Variables that PowerShell itself sets, as far as the scripts read them.
$automaticVariables = @(
    '_', 'args', 'ExecutionContext', 'false', 'input', 'IsWindows', 'LASTEXITCODE', 'Matches', 'MyInvocation', 'null',
    'PID', 'PSBoundParameters', 'PSCmdlet', 'PSCommandPath', 'PSHOME', 'PSScriptRoot', 'PSVersionTable', 'true'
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

function New-NameSet { , [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase) }

# The variables that the left side of an assignment sets: more than one in a list, and none if it
# is a property or an element.
function Get-AssignedVariable($Target) {
    switch ($Target) {
        { $_ -is [Management.Automation.Language.VariableExpressionAst] } { $_ }
        { $_ -is [Management.Automation.Language.AttributedExpressionAst] } { Get-AssignedVariable $_.Child }
        { $_ -is [Management.Automation.Language.ArrayLiteralAst] } {
            foreach ($element in $_.Elements) { Get-AssignedVariable $element }
        }
    }
}

function Get-PlainName([string]$Name) { $Name -replace '^(script|global|local|private):', '' }

# Every string literal below a command.
function Get-LiteralText($Command) {
    $Command.FindAll({
        param($node)
        $node -is [Management.Automation.Language.StringConstantExpressionAst] -or
            $node -is [Management.Automation.Language.ExpandableStringExpressionAst]
    }, $true) | ForEach-Object { $_.Value }
}

$platform = New-NameSet
$platform.UnionWith($known)
# By file: the functions it defines, the ones it exports, the names it gives to
# Get-ProductionFunction, the leaf names of the files it dot-sources and imports, and the
# variables it assigns and reads.
$sources = @{}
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
    $source = @{ Defines = New-NameSet; Exports = New-NameSet; Lifts = New-NameSet; Dots = New-NameSet; Imports = New-NameSet }
    $source.Assigned = New-NameSet
    $source.Reads = [Collections.Generic.List[object]]::new()
    $sources[$file] = $source
    foreach ($node in $ast.FindAll({ $true }, $true)) {
        if ($node -is [Management.Automation.Language.FunctionDefinitionAst]) {
            $null = $source.Defines.Add((Get-PlainName $node.Name))
        } elseif ($node -is [Management.Automation.Language.AssignmentStatementAst]) {
            foreach ($target in Get-AssignedVariable $node.Left) {
                $null = $source.Assigned.Add((Get-PlainName $target.VariablePath.UserPath))
            }
        } elseif ($node -is [Management.Automation.Language.ParameterAst]) {
            $null = $source.Assigned.Add($node.Name.VariablePath.UserPath)
        } elseif ($node -is [Management.Automation.Language.ForEachStatementAst]) {
            $null = $source.Assigned.Add((Get-PlainName $node.Variable.VariablePath.UserPath))
        } elseif ($node -is [Management.Automation.Language.VariableExpressionAst] -and
            -not $node.VariablePath.IsDriveQualified) {
            $source.Reads.Add($node)
        } elseif ($node -is [Management.Automation.Language.CommandAst]) {
            $command = $node.GetCommandName()
            if ($command) {
                $calls.Add([pscustomobject]@{ File = $file; Line = $node.Extent.StartLineNumber; Name = $command })
            }
            $lifting = $node.Extent.Text -match '\bGet-ProductionFunction\b'
            $role = if ($command -eq 'Get-ProductionFunction') { 'Lifts' }
                elseif ($command -eq 'Export-ModuleMember') { 'Exports' }
                elseif ($command -eq 'Import-Module') { 'Imports' }
                elseif ($node.InvocationOperator -eq 'Dot' -and -not $lifting) { 'Dots' }
            if ($role) {
                foreach ($text in Get-LiteralText $node) { $null = $source[$role].Add(($text -split '[\\/]')[-1]) }
            }
        }
    }
    $known.UnionWith($source.Defines)
    foreach ($finding in @(Invoke-ScriptAnalyzer -Path $path -Settings $settings)) {
        $problems.Add("${file}:$($finding.Line) $($finding.RuleName) $($finding.Message)")
    }
}
foreach ($file in $sources.Keys | Sort-Object) {
    $assigned = New-NameSet
    $assigned.UnionWith([string[]]$automaticVariables)
    $assigned.UnionWith($sources[$file].Assigned)
    foreach ($other in $sources.Keys) {
        if ($sources[$file].Dots.Contains((Split-Path $other -Leaf))) { $assigned.UnionWith($sources[$other].Assigned) }
    }
    foreach ($read in $sources[$file].Reads) {
        $name = Get-PlainName $read.VariablePath.UserPath
        if (-not $assigned.Contains($name)) {
            $problems.Add("${file}:$($read.Extent.StartLineNumber) Variable $name is read, but never assigned in this file")
        }
    }
}
foreach ($call in $calls) {
    if (-not $known.Contains($call.Name)) {
        $problems.Add("$($call.File):$($call.Line) Unknown literal command $($call.Name): " +
            'correct it, or list it in $otherCommands in scripts/lint-powershell.ps1')
        continue
    }
    $source = $sources[$call.File]
    if ($platform.Contains($call.Name) -or $source.Defines.Contains($call.Name) -or $source.Lifts.Contains($call.Name)) {
        continue
    }
    $loaded = foreach ($other in $sources.Keys) {
        $leaf = Split-Path $other -Leaf
        ($source.Dots.Contains($leaf) -and $sources[$other].Defines.Contains($call.Name)) -or
            ($source.Imports.Contains($leaf) -and $sources[$other].Exports.Contains($call.Name))
    }
    if ($loaded -notcontains $true) {
        $problems.Add("$($call.File):$($call.Line) Function $($call.Name) is neither defined nor loaded in this file")
    }
}

if ($problems.Count) {
    $problems | Write-Output
    exit 1
}
# scripts/lint.sh requires this last line.
'PASS every PowerShell file'
