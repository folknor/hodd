# hodd before-snapshot hook: native COPY_ONLY SQL Server backups into a stage folder that
# hodd then backs up. Each backup is staged under a run-specific partial name and
# verified before publication. The manifest lists the artifacts for this run. The
# hodd worker checks their file type and size in the committed snapshot tree.
#
# Config:
#   [[hook]]
#   name = "sql-copy-only"
#   when = "before-snapshot"
#   command = ['C:\Program Files\PowerShell\7\pwsh.exe', '-NoProfile', '-NonInteractive',
#              '-File', 'C:\ProgramData\hodd\hooks\sql-backup.ps1',
#              '-Instance', '.', '-Stage', 'D:\HoddStage\sql']
#   timeout = "1h"
#   on-failure = "abort"
#   manifest = true
#
# Runs as SYSTEM. Its login needs no sysadmin: server CREATE ANY DATABASE (or CREATE DATABASE
# in master) plus db_backupoperator in each covered database. The SQL Server service account
# must be able to write -Stage. The hook fails, writing no manifest, when any database in its
# coverage set has no verified .bak this run. The optional SQL job in the Windows testing
# workflow exercises this hook against SQL Server Express.

# System.Data.SqlClient remains the provider used by this PowerShell 7 deployment. Moving to
# Microsoft.Data.SqlClient requires packaging its assembly with the hook.
#
# The SQL service, not this process, opens backup files. A trustworthy write preflight would
# have to issue a real BACKUP (and add a backup-history row); checking this process's ACLs
# cannot establish the service token's effective access. Let the first real BACKUP report it.
#
# Keep the SQL command timeout unbounded: the hook deadline is external and is not passed to
# this script, so a fixed per-command limit could cancel a valid long backup without matching
# the total hook budget. A hard-killed hook still cannot cancel SQL Server's request.

#Requires -Version 7.2
[CmdletBinding()]
param(
    [string]$Instance = '.',
    [Parameter(Mandatory = $true)][string]$Stage,
    # Default: every user database in any state, excluding database snapshots and the four
    # system databases. Given, it replaces the default set, and each name must exist.
    [string[]]$Databases = @(),
    # Databases deliberately left out of the coverage set.
    [string[]]$Exclude = @()
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

$runId = $env:HODD_RUN_ID
$manifest = $env:HODD_MANIFEST
if (-not $runId -or -not $manifest) { throw 'HODD_RUN_ID and HODD_MANIFEST must be set (run from hodd)' }

# Resolve relative paths against PowerShell's location, including stages that do not exist yet.
# SQL Server and the manifest must receive the same absolute filesystem path.
$stageProvider = $null
$stageDrive = $null
$Stage = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath(
    $Stage, [ref]$stageProvider, [ref]$stageDrive)
if ($stageProvider.Name -ne 'FileSystem' -or -not [System.IO.Path]::IsPathFullyQualified($Stage)) {
    throw '-Stage must resolve to an absolute filesystem path'
}
[void][System.IO.Directory]::CreateDirectory($Stage)

$conn = New-Object System.Data.SqlClient.SqlConnection "Server=$Instance;Database=master;Integrated Security=True;Application Name=hodd"
$conn.Open()

function Invoke-Sql([string]$sql) {
    $cmd = $conn.CreateCommand()
    $cmd.CommandText = $sql
    $cmd.CommandTimeout = 0
    [void]$cmd.ExecuteNonQuery()
}

function Get-Column([string]$sql) {
    $cmd = $conn.CreateCommand()
    $cmd.CommandText = $sql
    $r = $cmd.ExecuteReader()
    $out = @()
    while ($r.Read()) { $out += $r.GetValue(0) }
    $r.Close()
    return , $out
}

# Resolves one name the way SQL Server compares it (catalog collation). Returns the canonical
# sys.databases name and whether the hook can cover it (a user database, not a snapshot), or
# $null when no database has that name. A name over sysname's 128 characters names nothing;
# binding it would truncate it into a match on another database.
function Resolve-Database([string]$name) {
    if ($name.Length -gt 128) { return $null }
    $cmd = $conn.CreateCommand()
    $cmd.CommandText = 'SELECT name, CASE WHEN database_id > 4 AND source_database_id IS NULL THEN 1 ELSE 0 END FROM sys.databases WHERE name = @n'
    [void]$cmd.Parameters.Add('@n', [System.Data.SqlDbType]::NVarChar, 128)
    $cmd.Parameters['@n'].Value = $name
    $r = $cmd.ExecuteReader()
    $found = $null
    if ($r.Read()) { $found = [pscustomobject]@{ Name = $r.GetString(0); Eligible = ($r.GetInt32(1) -eq 1) } }
    $r.Close()
    return $found
}

# No sysadmin. The one permission checked up front is effective CREATE DATABASE in master
# (server CREATE ANY DATABASE grants it): RESTORE VERIFYONLY requires it, and without it (or
# ALTER ANY DATABASE) sys.databases hides OFFLINE databases, so coverage would silently
# shrink; VIEW ANY DATABASE alone does not show them. BACKUP DATABASE in each database (for
# example through db_backupoperator) is left to the BACKUP statement, whose error names it.
$login = (Get-Column "SELECT SUSER_SNAME()")[0]
$canCreate = (Get-Column "SELECT HAS_PERMS_BY_NAME(N'master', N'DATABASE', N'CREATE DATABASE')")[0]
if ($canCreate -ne 1) {
    throw "SQL login '$login' lacks CREATE DATABASE in master on instance '$Instance' (grant CREATE ANY DATABASE): RESTORE VERIFYONLY needs it, and without it offline databases are invisible"
}

# The coverage set, fixed at this point: every user database (any state, not a snapshot), or
# the -Databases list, minus -Exclude. A covered database without a verified, published .bak
# at the end fails the hook. Names resolve through SQL Server, so case follows its collation.
# Failures are records, not hashtable keys: names may differ only by case, or be 'Count'.
$Databases = @($Databases | Where-Object { $null -ne $_ })
$Exclude = @($Exclude | Where-Object { $null -ne $_ })
$uncovered = [System.Collections.Generic.List[object]]::new()
function Add-Uncovered([string]$db, [string]$reason) {
    $uncovered.Add([pscustomobject]@{ Name = $db; Reason = $reason })
}
if (-not $PSBoundParameters.ContainsKey('Databases')) {
    $Databases = Get-Column "SELECT name FROM sys.databases WHERE database_id > 4 AND source_database_id IS NULL ORDER BY name"
} elseif ($Databases.Count -eq 0) {
    throw '-Databases was given an empty list; omit it to cover every user database'
} else {
    $Databases = @(foreach ($name in $Databases) {
        $found = Resolve-Database $name
        if ($null -eq $found) { Add-Uncovered $name 'not found on the instance' }
        elseif (-not $found.Eligible) { Add-Uncovered $name 'is a system database or a database snapshot, which this hook does not back up' }
        else { $found.Name }
    })
}
if ($Exclude.Count -gt 0) {
    $excluded = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    foreach ($name in $Exclude) {
        $found = Resolve-Database $name
        if ($null -ne $found) { [void]$excluded.Add($found.Name) }
    }
    $Databases = @($Databases | Where-Object { -not $excluded.Contains($_) })
}
$Databases = @($Databases | Select-Object -Unique)
$states = [System.Collections.Generic.Dictionary[string, string]]::new([System.StringComparer]::Ordinal)
$cmd = $conn.CreateCommand()
$cmd.CommandText = 'SELECT name, state_desc FROM sys.databases WHERE database_id > 4'
$r = $cmd.ExecuteReader()
while ($r.Read()) { $states[$r.GetString(0)] = $r.GetString(1) }
$r.Close()

# Validate the whole selection before any BACKUP can overwrite an artifact. Windows device
# names are reserved even with extensions, including the run suffix on the partial path.
function Get-WindowsNameKey([string]$name) {
    return $name.TrimEnd([char[]]@(' ', '.'))
}

$names = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
foreach ($db in $Databases) {
    if (-not $db -or $db -match '[\x00-\x1f\\/:*?"<>|]') {
        throw "database name '$db' is not usable as a file name"
    }
    $nameKey = Get-WindowsNameKey $db
    if (-not $nameKey) {
        throw "database name '$db' is not usable as a file name"
    }
    $stem = ($db -split '\.', 2)[0].TrimEnd(' ')
    if ($stem -match '^(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9\u00B9\u00B2\u00B3])$') {
        throw "database name '$db' maps to a reserved Windows device name"
    }
    if (-not $names.Add($nameKey)) {
        throw "database name '$db' collides with another selected database's backup path"
    }
}

# A matching stage stem belongs to the same Windows name when case is ignored and trailing
# dots and spaces are removed. Only the exact database name may refresh its own stage file;
# an alias selected on a later run must not replace the earlier database's artifact.
$existingBackups = @(
    foreach ($path in [System.IO.Directory]::EnumerateFiles($Stage)) {
        $leaf = [System.IO.Path]::GetFileName($path).TrimEnd([char[]]@(' ', '.'))
        if ($leaf.EndsWith('.bak', [System.StringComparison]::OrdinalIgnoreCase)) {
            $existingName = $leaf.Substring(0, $leaf.Length - 4)
            [pscustomobject]@{
                Name = $existingName
                Key = (Get-WindowsNameKey $existingName)
            }
        }
    }
)
foreach ($db in $Databases) {
    $nameKey = Get-WindowsNameKey $db
    foreach ($existing in $existingBackups) {
        if ([System.StringComparer]::OrdinalIgnoreCase.Equals($nameKey, $existing.Key) -and
            -not [System.StringComparer]::Ordinal.Equals($db, $existing.Name)) {
            throw "database name '$db' collides with existing backup '$($existing.Name).bak'"
        }
    }
}

# EngineEdition 3 covers Enterprise, Enterprise Developer and Evaluation. EngineEdition 2
# also includes Web, so use the numeric EditionID (the counterpart of Edition) to select
# Standard, Standard Developer and Business Intelligence within that group.
$supportsCompression = (Get-Column @'
SELECT CASE WHEN SERVERPROPERTY('EngineEdition') = 3
    OR (SERVERPROPERTY('EngineEdition') = 2
        AND SERVERPROPERTY('EditionID') IN (-1534726760, -1785266663, 284895786))
    THEN 1 ELSE 0 END
'@)[0]
$compression = if ($supportsCompression -eq 1) { ', COMPRESSION' } else { '' }

# Whether a failed BACKUP or RESTORE VERIFYONLY has finished on the server, so nothing writes
# its file any more. A synchronous ExecuteNonQuery throws server errors only after reading the
# response through its DONE token, so a SqlException holding SQL Server's own 3013 ("BACKUP
# or RESTORE is terminating abnormally") and nothing above severity 16 is a statement that
# ended. A transport failure adds a fatal-class error (or is no SqlException at all), and an
# unfamiliar error collection proves nothing: those leave the file alone.
function Test-StatementEnded($err) {
    $e = $err.Exception
    while ($e -and -not ($e -is [System.Data.SqlClient.SqlException])) { $e = $e.InnerException }
    if (-not $e) { return $false }
    $ended = $false
    foreach ($x in $e.Errors) {
        if ($x.Class -gt 16) { return $false }
        if ($x.Number -eq 3013) { $ended = $true }
    }
    return $ended
}

# Removes this run's own partial after its attempt failed, best effort: a database that keeps
# failing must not grow the stage by one file per run. The original error still fails the hook.
function Remove-OwnPartial([string]$path) {
    try { Remove-Item -LiteralPath $path -ErrorAction Stop }
    catch [System.Management.Automation.ItemNotFoundException] { return }
    catch { Write-Warning "could not remove ${path}: $_" }
}

$files = @()
foreach ($db in $Databases) {
    if ($conn.State -ne [System.Data.ConnectionState]::Open) {
        Add-Uncovered $db 'not attempted: the SQL connection was lost'
        continue
    }
    $state = $null
    if (-not $states.TryGetValue($db, [ref]$state)) {
        Add-Uncovered $db 'no longer on the instance'
        continue
    }
    if ($state -ne 'ONLINE') {
        Add-Uncovered $db "database is $state"
        continue
    }
    $final = Join-Path $Stage "$db.bak"
    $partial = Join-Path $Stage "$db.$runId.bak.partial"
    $q = $db.Replace(']', ']]')
    $p = $partial.Replace("'", "''")
    Write-Output "backing up [$db] to $partial"
    try {
        try {
            Invoke-Sql "BACKUP DATABASE [$q] TO DISK = N'$p' WITH COPY_ONLY, CHECKSUM, INIT$compression"
            Invoke-Sql "RESTORE VERIFYONLY FROM DISK = N'$p' WITH CHECKSUM, STOP_ON_ERROR"
        } catch {
            if (Test-StatementEnded $_) { Remove-OwnPartial $partial }
            throw
        }
        # VERIFYONLY succeeded, so the server has finished with the file. File.Move fails when
        # the destination is a directory, where Move-Item would move into it.
        try { [System.IO.File]::Move($partial, $final, $true) }
        catch { Remove-OwnPartial $partial; throw }
        # hodd refuses any manifest field beyond path and size.
        $files += [ordered]@{ path = $final; size = [System.IO.FileInfo]::new($final).Length }
    } catch {
        Write-Warning "[$db] not backed up: $_"
        Add-Uncovered $db "$_"
    }
}
$conn.Close()

# Never report success while a covered database lacks a verified .bak this run. Without a
# manifest hodd records the hook as failed; the .bak files published above stay in the stage.
if ($uncovered.Count -gt 0) {
    $list = ($uncovered | ForEach-Object { "[$($_.Name)]: $($_.Reason)" }) -join '; '
    throw "$($uncovered.Count) database(s) in the coverage set not backed up: $list"
}

# Do not remove final <db>.bak files of databases not backed up this run. A dropped,
# renamed or offline database's last verified .bak may be the newest copy of it, and
# deleting it here loses it once snapshot retention expires. An unchanged file costs hodd a
# metadata match per night; the stage grows per database ever backed up, an operator
# action, not per run. Remove them by hand when they are no longer wanted.
#
# Do not sweep partials from earlier runs. A failed attempt removes its own when the server
# reported the statement over (above); what remains is a killed hook's or a lost
# connection's, and proving no BACKUP still writes it needs server-wide request visibility
# beyond the hook's required permissions, a tie from request to file, and a guarantee
# nothing reopens it after the check. Neither age nor a fresh run id proves that.
# Each interrupted run can leave another full-sized file per database.
# Deleting it can discard a still-running backup, and even a sharing violation would fail
# this hook before its manifest is written. Remove leftovers manually after confirming that
# no SQL BACKUP is still writing them.

$doc = [ordered]@{ run_id = $runId; files = $files }
$doc | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
Write-Output "manifest written: $($files.Count) database(s)"
