# Shared by the Windows test scripts and the PowerShell tests in this directory. What a server
# needs too is in ps/HoddSmoke.psm1. Neither module imports the other: the scripts import both.
#
# The script a run starts with imports this with -Force, which starts the failure count and the
# log numbers over. A script it calls with & imports it without, so that both count together.
Set-StrictMode -Version 3
# A module does not inherit these from the script that imports it.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$script:failures = 0
$script:invocation = 0
# The one exception that a failed required case throws, so a group can tell it from any other.
$script:stop = [InvalidOperationException]::new('A required test case failed')

# Runs one test case and reports PASS or FAIL. After a failure the next case goes on, but a
# required case ends the group around it, since the rest of that group could only fail with it.
function Invoke-TestCase([string]$Name, [scriptblock]$Body, [switch]$Required) {
    try {
        & $Body
        Write-Host "PASS $Name"
    } catch {
        $script:failures++
        Write-Host "FAIL $Name - $($_ | Out-String)"
        if ($Required) { throw $script:stop }
    }
}

# Runs cases that depend on each other. An error from outside a case counts as a failure too.
function Invoke-TestGroup([string]$Name, [scriptblock]$Body) {
    try {
        & $Body
    } catch {
        if ([object]::ReferenceEquals($_.Exception, $script:stop)) {
            Write-Host "SKIP the rest of $Name, which needs the case that failed"
        } else {
            $script:failures++
            Write-Host "FAIL $Name - $($_ | Out-String)"
        }
    }
}

function Get-TestFailureCount { $script:failures }

# Runs a native program and throws on an unexpected exit code. Its output is returned. With
# -Log, stderr is part of it and the log gets a copy.
function Invoke-Native([string]$Program, [string[]]$Arguments, [string]$Log, [int[]]$ExpectedExit = 0) {
    if (-not $Program) { throw 'Required executable is unavailable' }
    if ($Log) {
        & $Program @Arguments 2>&1 | Tee-Object -FilePath $Log
    } else {
        & $Program @Arguments
    }
    if ($LASTEXITCODE -notin $ExpectedExit) {
        throw "$Program exited $LASTEXITCODE ($($Arguments -join ' '))"
    }
}

# Runs hodd with numbered log files. Its stdout also goes to the console, and nothing is returned.
# Pipeline input becomes its stdin, which is why no parameter here can be marked mandatory.
function Invoke-LoggedHodd([string]$Exe, [string]$Logs, [string]$Label, [string[]]$Arguments,
    [int]$ExpectedExit = 0) {
    if (-not $Exe -or -not $Logs -or -not $Label) { throw 'Supply -Exe, -Logs and -Label' }
    $script:invocation++
    $prefix = Join-Path $Logs ('hodd-{0:D2}-{1}' -f $script:invocation, $Label)
    $input | & $Exe @Arguments 2> "$prefix.stderr.txt" |
        Tee-Object -FilePath "$prefix.stdout.txt" | Out-Host
    if ($LASTEXITCODE -ne $ExpectedExit) {
        throw "hodd $Label exited $LASTEXITCODE, expected $ExpectedExit (see $prefix logs)"
    }
}

# One value of interop-versions.env, whose header states the grammar that is required here.
function Get-InteropPin([Parameter(Mandatory)][string]$Name,
    [string]$Path = (Join-Path $PSScriptRoot 'interop-versions.env')) {
    $pins = @{}
    foreach ($line in Get-Content -LiteralPath $Path) {
        if ($line -cmatch '^#') { continue }
        if ($line -cnotmatch '^([A-Z][A-Z0-9_]*)=([A-Za-z0-9._-]+)$') { throw "Malformed pin '$line' in $Path" }
        $key, $value = $Matches[1], $Matches[2]
        if ($pins.ContainsKey($key)) { throw "$key is pinned twice in $Path" }
        $pins[$key] = $value
    }
    if (-not $pins.ContainsKey($Name)) { throw "$Path does not pin $Name" }
    $pins[$Name]
}

# Downloads the pinned Windows release of restic or rest-server into the new directory $Directory,
# checks it and returns the path of the executable. A directory that exists is refused, so nothing
# that an earlier download left behind is ever used.
function Get-ReleaseTool([Parameter(Mandatory)][ValidateSet('restic', 'rest-server')][string]$Name,
    [Parameter(Mandatory)][string]$Directory) {
    $prefix = $Name.ToUpperInvariant().Replace('-', '_')
    $version = Get-InteropPin "${prefix}_VERSION"
    $expected = Get-InteropPin "${prefix}_WINDOWS_AMD64_SHA256"
    $asset = "${Name}_${version}_windows_amd64.zip"
    $dir = (New-Item -ItemType Directory $Directory).FullName
    $zip = Join-Path $dir $asset
    Invoke-WebRequest "https://github.com/restic/$Name/releases/download/v$version/$asset" -OutFile $zip -TimeoutSec 120
    if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ine $expected) {
        Remove-Item -LiteralPath $zip -Force
        throw "Pinned SHA-256 verification failed for $asset"
    }
    Expand-Archive -LiteralPath $zip -DestinationPath $dir
    $bins = @(Get-ChildItem -LiteralPath $dir -Filter "$Name*.exe" -Recurse)
    if ($bins.Count -ne 1) { throw "Expected one $Name executable in $asset" }
    $bins[0].FullName
}

# Every config of the test scripts, variants included, is rendered here from its inputs. A variant
# is never a text edit of another config, which would silently do nothing if the other's spelling
# moved. $Extra is TOML that goes last, such as hooks.
function Write-HoddTestConfig {
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingPlainTextForPassword', 'PasswordFile',
        Justification = 'A path, not a password')]
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingPlainTextForPassword', 'PasswordFormat',
        Justification = 'The name of a format')]
    param(
        [Parameter(Mandatory)][string]$Path,
        [Parameter(Mandatory)][string]$Repository,
        [Parameter(Mandatory)][string]$PasswordFile,
        [Parameter(Mandatory)][ValidateSet('dpapi', 'plain')][string]$PasswordFormat,
        [Parameter(Mandatory)][string[]]$Roots,
        [Parameter(Mandatory)][ValidateSet('required', 'preferred', 'off')][string]$Vss,
        [Parameter(Mandatory)][string]$MaxRuntime,
        [Parameter(Mandatory)][string]$CleanupBudget,
        # Without it, hodd keeps its state beside the config.
        [string]$StateDir,
        # A TOML value: a quoted policy name, or an array of writers.
        [string]$VssWriters,
        [switch]$EventLog,
        [string]$Extra
    )
    foreach ($text in @($Repository, $PasswordFile, $StateDir) + $Roots) {
        if ($text -match "['\r\n]") { throw "Cannot write '$text' as a TOML literal string" }
    }
    $lines = @(
        'version = 1'
        '[repository]'
        "url = '$Repository'"
        "password-file = '$PasswordFile'"
        "password-format = `"$PasswordFormat`""
        '[backup]'
        "paths = [$(($Roots | ForEach-Object { "'$_'" }) -join ', ')]"
        if ($StateDir) { "state-dir = '$StateDir'" }
        "vss = `"$Vss`""
        if ($VssWriters) { "vss-writers = $VssWriters" }
        "max-runtime = `"$MaxRuntime`""
        "cleanup-budget = `"$CleanupBudget`""
        if ($EventLog) { '[status]'; 'event-log = true' }
        if ($Extra) { $Extra }
    )
    Set-Content -LiteralPath $Path -Value $lines
}

# hodd's facts have to say what the script asked of the config, so a config that did not say what
# the script meant fails here, not as a later false pass.
function Assert-HoddConfigFacts([Parameter(Mandatory)]$Facts, [Parameter(Mandatory)][string[]]$Roots,
    [string]$StateDir) {
    if ($StateDir) {
        $want = [IO.Path]::GetFullPath($StateDir).TrimEnd('\')
        $got = [IO.Path]::GetFullPath($Facts.state.dir).TrimEnd('\')
        if ($got -ne $want) { throw "Config resolved state directory $got, expected $want" }
    }
    # Compared as a set, case-insensitively: hodd reports them sorted and in best-effort on-disk
    # spelling.
    $want = @($Roots | ForEach-Object { [IO.Path]::GetFullPath($_).TrimEnd('\').ToLowerInvariant() } | Sort-Object)
    $got = @($Facts.roots | ForEach-Object { [IO.Path]::GetFullPath($_).TrimEnd('\').ToLowerInvariant() } | Sort-Object)
    if ($want.Count -ne $got.Count -or (Compare-Object $want $got)) {
        throw "Config resolved roots $($got -join ', '), expected $($want -join ', ')"
    }
}

# The status that hodd published for the config of $Facts.
function Read-HoddStatus([Parameter(Mandatory)]$Facts) {
    Get-Content -LiteralPath $Facts.state.status_file -Raw | ConvertFrom-Json
}

function Assert-CompleteBackup([Parameter(Mandatory)]$Status) {
    if ($Status.exit_code -ne 0 -or $Status.quality -ne 'complete' -or $Status.commit -ne 'committed' -or
        $Status.vss_release -ne 'completed' -or -not $Status.snapshot_id) {
        throw "Expected a complete VSS backup, got $($Status | ConvertTo-Json -Depth 12 -Compress)"
    }
}

# The named functions of a script, for a test to dot-source without running the script. The lint
# takes the names given here as defined in the calling file.
function Get-ProductionFunction([Parameter(Mandatory)][string]$Source, [Parameter(Mandatory)][string[]]$Names) {
    $tokens = $null
    $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile($Source, [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
    $texts = foreach ($name in $Names) {
        $found = @($ast.FindAll({
            param($node)
            $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name
        }, $false))
        if ($found.Count -ne 1) { throw "Expected one function $name in $Source, found $($found.Count)" }
        $found[0].Extent.Text
    }
    [scriptblock]::Create($texts -join "`n")
}

Export-ModuleMember -Function 'Invoke-TestCase', 'Invoke-TestGroup', 'Get-TestFailureCount', 'Invoke-Native',
    'Invoke-LoggedHodd', 'Get-InteropPin', 'Get-ReleaseTool', 'Write-HoddTestConfig',
    'Assert-HoddConfigFacts', 'Read-HoddStatus', 'Assert-CompleteBackup', 'Get-ProductionFunction'
