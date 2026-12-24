#Requires -Version 7.2
$ErrorActionPreference = 'Stop'

# Load the production functions without starting the elevated smoke script or its transcript.
$repo = Split-Path -Parent $PSScriptRoot
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $repo 'ps/server-smoke.ps1'), [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
foreach ($name in 'Assert-TestLogin', 'Read-TestHttpPassword', 'Invoke-TestRestic', 'Resolve-SmokePath',
    'Assert-SmokePasswordOutsideFixture', 'Get-FixturePath', 'New-BackupConfig') {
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

function Assert-Equal([string]$Actual, [string]$Expected) {
    if ($Actual -cne $Expected) { throw "Expected '$Expected', got '$Actual'" }
}

function Get-RestLogin {
    foreach ($name in 'RESTIC_REST_USERNAME', 'RESTIC_REST_PASSWORD') {
        $value = [Environment]::GetEnvironmentVariable($name)
        if ($null -eq $value) { 'unset' } else { $value }
    }
}

$root = (New-Item -ItemType Directory (Join-Path $repo "data/test-scratch/smoke-password-$([guid]::NewGuid())")).FullName
try {
    $fixture = New-Item -ItemType Directory (Join-Path $root 'Fixture')
    $nested = New-Item -ItemType Directory (Join-Path $fixture.FullName 'nested')
    $sibling = New-Item -ItemType Directory (Join-Path $root 'Fixture-sibling')
    $unsafe = New-Item -ItemType File (Join-Path $nested.FullName 'password.txt') -Value 'disposable test password'
    $safe = New-Item -ItemType File (Join-Path $sibling.FullName 'password.txt') -Value 'disposable test password'
    $expected = 'Move the password files outside -TestFolder before running the smoke test'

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

    $inUrl = 'Keep the login out of -TestRepositoryUrl; use -TestHttpUser and -TestHttpPasswordFile'
    foreach ($login in 'user:secret@', 'user@', ':secret@', '@') {
        $TestRepositoryUrl = "rest:https://${login}nas.invalid/smoke/"
        Assert-Throws { Assert-TestLogin } $inUrl
    }
    $TestRepositoryUrl = 'rest:https://nas.invalid/smoke@home/'
    Assert-TestLogin
    $TestHttpUser = 'smoke'
    Assert-Throws { Assert-TestLogin } 'Supply -TestHttpUser and -TestHttpPasswordFile together'
    $TestHttpPasswordFile = Join-Path $root 'http.txt'
    Assert-TestLogin

    $secret = 's3cr@t: ' + [char]0x00E9
    foreach ($text in '', "`n", "two`nlines`n", " edge`n") {
        [IO.File]::WriteAllText($TestHttpPasswordFile, $text)
        Assert-Throws { Read-TestHttpPassword } `
            'Expected a single HTTP password line without surrounding whitespace'
    }
    [IO.File]::WriteAllText($TestHttpPasswordFile, "$secret`r`n")
    Assert-Equal (Read-TestHttpPassword) $secret

    # What restic sees, and what this process has once it is done, also after a failure.
    $ResticExe = {
        $script:seen = Get-RestLogin
        $global:LASTEXITCODE = $script:resticExit
    }
    $before = @('RESTIC_REST_USERNAME', 'RESTIC_REST_PASSWORD' |
        ForEach-Object { [Environment]::GetEnvironmentVariable($_) })
    try {
        foreach ($inherited in @('db', 'production'), @('db', $null), @($null, 'production'), @($null, $null)) {
            foreach ($i in 0, 1) {
                $value = if ($inherited[$i]) { $inherited[$i] } else { [NullString]::Value }
                [Environment]::SetEnvironmentVariable(@('RESTIC_REST_USERNAME', 'RESTIC_REST_PASSWORD')[$i], $value)
            }
            $kept = "$($inherited | ForEach-Object { if ($_) { $_ } else { 'unset' } })"
            foreach ($script:resticExit in 0, 1) {
                foreach ($user in 'smoke', '') {
                    $TestHttpUser = $user
                    try { Invoke-TestRestic @('restore'); $failed = $false } catch {
                        if ($_.Exception.Message -ne 'restic restore exited 1') { throw }
                        $failed = $true
                    }
                    if ($failed -ne [bool]$script:resticExit) { throw 'A restic failure went unnoticed' }
                    Assert-Equal "$script:seen" $(if ($user) { "smoke $secret" } else { 'unset unset' })
                    Assert-Equal "$(Get-RestLogin)" $kept
                }
            }
        }
    } finally {
        foreach ($i in 0, 1) {
            $value = if ($null -eq $before[$i]) { [NullString]::Value } else { $before[$i] }
            [Environment]::SetEnvironmentVariable(@('RESTIC_REST_USERNAME', 'RESTIC_REST_PASSWORD')[$i], $value)
        }
    }
    $global:LASTEXITCODE = 0
    $TestHttpUser = $TestHttpPasswordFile = $null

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
            $TestHttpUser = 'smoke'
            $TestHttpPasswordFile = $unsafe.FullName
            Assert-Throws { New-BackupConfig SmallBackup } $expected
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
