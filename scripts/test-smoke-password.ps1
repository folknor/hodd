#Requires -Version 7.2
$ErrorActionPreference = 'Stop'

# Load the production functions without starting the elevated smoke script or its transcript.
$repo = Split-Path -Parent $PSScriptRoot
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $repo 'ps/server-smoke.ps1'), [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
foreach ($name in 'Resolve-SmokePath', 'Assert-SmokePasswordOutsideFixture', 'Get-FixturePath', 'New-BackupConfig') {
    $function = $ast.Find({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name
    }, $false)
    if (-not $function) { throw "Missing function $name" }
    . ([scriptblock]::Create($function.Extent.Text))
}

function Assert-Throws([scriptblock]$Action, [string]$Message) {
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -eq $Message) { return }
        throw
    }
    throw "Expected failure: $Message"
}

$root = (New-Item -ItemType Directory (Join-Path $repo "data/test-scratch/smoke-password-$([guid]::NewGuid())")).FullName
try {
    $fixture = New-Item -ItemType Directory (Join-Path $root 'Fixture')
    $nested = New-Item -ItemType Directory (Join-Path $fixture.FullName 'nested')
    $sibling = New-Item -ItemType Directory (Join-Path $root 'Fixture-sibling')
    $unsafe = New-Item -ItemType File (Join-Path $nested.FullName 'password.txt') -Value 'disposable test password'
    $safe = New-Item -ItemType File (Join-Path $sibling.FullName 'password.txt') -Value 'disposable test password'
    $expected = 'Move -ResticPasswordFile outside -TestFolder before running the smoke test'

    Assert-Throws { Assert-SmokePasswordOutsideFixture $fixture $unsafe } $expected
    $differentCase = [IO.FileInfo]::new((Join-Path (Join-Path $root 'fixture') 'nested/password.txt'))
    Assert-Throws { Assert-SmokePasswordOutsideFixture $fixture $differentCase } $expected
    Assert-SmokePasswordOutsideFixture $fixture $safe

    $linkType = if ($IsWindows) { 'Junction' } else { 'SymbolicLink' }
    $alias = New-Item -ItemType $linkType (Join-Path $root 'junction') -Target $fixture.FullName
    try {
        $aliasedPassword = Get-Item -LiteralPath (Join-Path $alias.FullName 'nested/password.txt')
        Assert-Throws { Assert-SmokePasswordOutsideFixture $fixture $aliasedPassword } $expected
    } finally {
        $alias.Delete()
    }

    if ($IsWindows) {
        # Exercise the real SmallBackup configuration path up to its first native call.
        # Neither disposable password should get as far as password set or backup.
        $work = $root
        $Config = Join-Path $root 'unused.toml'
        $TestRepositoryUrl = 'rest:https://invalid.example/smoke/'
        $TestFolder = Join-Path $fixture.FullName '.'
        $Exe = {
            $pathIndex = [array]::IndexOf($args, '--path')
            if ($args[0] -ne 'derive-test-config' -or $pathIndex -lt 0 -or
                $args[$pathIndex + 1] -ne $fixture.FullName -or '--extra-exclude' -in $args) {
                throw 'Unexpected SmallBackup derivation arguments'
            }
            throw 'Reached SmallBackup config derivation'
        }
        Push-Location $root
        try {
            $ResticPasswordFile = '.\Fixture-sibling\..\Fixture\nested\password.txt'
            Assert-Throws { New-BackupConfig SmallBackup } $expected
            $ResticPasswordFile = $safe.FullName
            Assert-Throws { New-BackupConfig SmallBackup } 'Reached SmallBackup config derivation'
        } finally {
            Pop-Location
        }
    } else {
        $passwordLink = New-Item -ItemType SymbolicLink (Join-Path $root 'password-link.txt') -Target $unsafe.FullName
        Assert-Throws { Assert-SmokePasswordOutsideFixture $fixture $passwordLink } $expected
    }
    Write-Host 'PASS smoke password placement'
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
