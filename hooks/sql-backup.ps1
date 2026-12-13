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
# Runs as SYSTEM (NT AUTHORITY\SYSTEM must be sysadmin on the instance), and the SQL Server
# service account must be able to write -Stage. Unproven until run on a SQL host.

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

#Requires -Version 7.1
[CmdletBinding()]
param(
    [string]$Instance = '.',
    [Parameter(Mandatory = $true)][string]$Stage,
    # Default: every online user database except tempdb.
    [string[]]$Databases = @()
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

$runId = $env:HODD_RUN_ID
$manifest = $env:HODD_MANIFEST
if (-not $runId -or -not $manifest) { throw 'HODD_RUN_ID and HODD_MANIFEST must be set (run from hodd)' }

New-Item -ItemType Directory -Force -Path $Stage | Out-Null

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

$login = (Get-Column "SELECT SUSER_SNAME()")[0]
$isSysadmin = (Get-Column "SELECT IS_SRVROLEMEMBER(N'sysadmin')")[0]
if ($isSysadmin -ne 1) {
    throw "SQL login '$login' is not a sysadmin on instance '$Instance'"
}

if ($Databases.Count -eq 0) {
    # This includes all online user databases, including distribution and SSISDB-style
    # databases. Use -Databases when a host needs a narrower selection.
    $Databases = Get-Column "SELECT name FROM sys.databases WHERE database_id > 4 AND state = 0 AND source_database_id IS NULL ORDER BY name"
}

# Backup compression exists in Enterprise/Standard/Developer, not Express (EngineEdition 4).
$edition = (Get-Column "SELECT CAST(SERVERPROPERTY('EngineEdition') AS int)")[0]
$compression = if ($edition -eq 4) { '' } else { ', COMPRESSION' }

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
    catch [System.Management.Automation.ItemNotFoundException] {}
    catch { Write-Warning "could not remove ${path}: $_" }
}

$files = @()
foreach ($db in $Databases) {
    if ($db -match '[\\/:*?"<>|]') { throw "database name '$db' is not usable as a file name" }
    $final = Join-Path $Stage "$db.bak"
    $partial = Join-Path $Stage "$db.$runId.bak.partial"
    $q = $db.Replace(']', ']]')
    $p = $partial.Replace("'", "''")
    Write-Output "backing up [$db] to $partial"
    try {
        Invoke-Sql "BACKUP DATABASE [$q] TO DISK = N'$p' WITH COPY_ONLY, CHECKSUM, INIT$compression"
        Invoke-Sql "RESTORE VERIFYONLY FROM DISK = N'$p' WITH CHECKSUM"
    } catch {
        if (Test-StatementEnded $_) { Remove-OwnPartial $partial }
        throw
    }
    # VERIFYONLY succeeded, so the server has finished with the file.
    try { Move-Item -Force -LiteralPath $partial -Destination $final }
    catch { Remove-OwnPartial $partial; throw }
    # hodd refuses any manifest field beyond path and size.
    $files += [ordered]@{ path = $final; size = (Get-Item -LiteralPath $final).Length }
}
$conn.Close()

# Do not remove final <db>.bak files of databases not backed up this run. A dropped,
# renamed or offline database's last verified .bak may be the newest copy of it, and
# deleting it here loses it once snapshot retention expires. An unchanged file costs hodd a
# metadata match per night; the stage grows per database ever backed up, an operator
# action, not per run. Remove them by hand when they are no longer wanted.
#
# Do not sweep partials from earlier runs. A failed attempt removes its own when the server
# reported the statement over (above); what remains is a killed hook's or a lost
# connection's, and proving no BACKUP still writes it needs server-wide request visibility
# (VIEW SERVER STATE), a tie from request to file, and a guarantee nothing reopens it after
# the check. A killed hook may leave SQL Server writing one;
# deleting it can discard a still-running backup, and even a sharing violation would fail
# this hook before its manifest is written. Remove leftovers manually after confirming that
# no SQL BACKUP is still writing them.

$doc = [ordered]@{ run_id = $runId; files = $files }
$doc | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
Write-Output "manifest written: $($files.Count) database(s)"
