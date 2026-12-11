# hodd before-snapshot hook: native COPY_ONLY SQL Server backups into a stage folder that
# hodd then backs up (docs/design.md section 5). Writes the manifest hodd checks against the
# committed snapshot tree.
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

if ($Databases.Count -eq 0) {
    $Databases = Get-Column "SELECT name FROM sys.databases WHERE database_id > 4 AND state = 0 AND source_database_id IS NULL ORDER BY name"
}

# Backup compression exists in Enterprise/Standard/Developer, not Express (EngineEdition 4).
$edition = (Get-Column "SELECT CAST(SERVERPROPERTY('EngineEdition') AS int)")[0]
$compression = if ($edition -eq 4) { '' } else { ', COMPRESSION' }

$files = @()
foreach ($db in $Databases) {
    if ($db -match '[\\/:*?"<>|]') { throw "database name '$db' is not usable as a file name" }
    $final = Join-Path $Stage "$db.bak"
    $partial = Join-Path $Stage "$db.$runId.bak.partial"
    $q = $db.Replace(']', ']]')
    $p = $partial.Replace("'", "''")
    Write-Output "backing up [$db] to $partial"
    Invoke-Sql "BACKUP DATABASE [$q] TO DISK = N'$p' WITH COPY_ONLY, CHECKSUM, INIT$compression"
    Invoke-Sql "RESTORE VERIFYONLY FROM DISK = N'$p' WITH CHECKSUM"
    Move-Item -Force -LiteralPath $partial -Destination $final
    $files += [ordered]@{ path = $final; size = (Get-Item -LiteralPath $final).Length; kind = 'sql'; db = $db }
}
$conn.Close()

# Leftovers of failed earlier runs.
Get-ChildItem -LiteralPath $Stage -Filter '*.bak.partial' | Remove-Item -Force

$doc = [ordered]@{ run_id = $runId; files = $files }
$doc | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
Write-Output "manifest written: $($files.Count) database(s)"
