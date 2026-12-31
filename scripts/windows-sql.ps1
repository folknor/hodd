#Requires -Version 7.2
# The SQL Server cases of windows-e2e.ps1 -Sql, which calls this with an initialized repository.
[Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingPlainTextForPassword',
    'ResticPasswordFile', Justification = 'A path, not a password')]
param(
    [Parameter(Mandatory)][string]$Hodd,
    # Requires SqlServerWriter and backs up $Source. Rewritten here to add the hook.
    [Parameter(Mandatory)][string]$Config,
    # The arguments of Write-HoddTestConfig that $Config was made with, but for these two paths.
    [Parameter(Mandatory)][hashtable]$ConfigInputs,
    [Parameter(Mandatory)][string]$Source,
    [Parameter(Mandatory)][string]$StateDir,
    [Parameter(Mandatory)][string]$Restic,
    [Parameter(Mandatory)][string]$RepositoryUrl,
    [Parameter(Mandatory)][string]$ResticPasswordFile,
    # A directory for stock restic to create and restore to.
    [Parameter(Mandatory)][string]$Restore,
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Logs
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1
$PSNativeCommandUseErrorActionPreference = $false
# Without -Force, so that failures count for the run that called this.
Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1')
Import-Module (Join-Path $PSScriptRoot '../ps/HoddSmoke.psm1')

$hookScript = Join-Path $PSScriptRoot '../hooks/sql-backup.ps1' -Resolve
$resticOptions = @('--repo', $RepositoryUrl, '--password-file', $ResticPasswordFile)
$db = 'HoddSmoke'
$stage = Join-Path $Source 'sql-stage'
$sqlBackup = Join-Path $stage "$db.bak"
$facts = Get-HoddConfigFacts $Hodd $Config

function Invoke-Sql([string]$Query) {
    $connection = [System.Data.SqlClient.SqlConnection]::new(
        'Server=.\SQLEXPRESS;Database=master;Integrated Security=True;Connect Timeout=10')
    try {
        $connection.Open()
        $command = $connection.CreateCommand()
        $command.CommandText = $Query
        $command.CommandTimeout = 120
        $command.ExecuteScalar()
    } finally {
        $connection.Dispose()
    }
}

function Invoke-Backup {
    Invoke-LoggedHodd -Exe $Hodd -Logs $Logs -Label 'backup' -Arguments @('backup', '--config', $Config)
}

try {
    Invoke-TestGroup 'the SQL checks' {
        Invoke-TestCase -Required 'install SQL Server 2022 Express and start SQL Writer' {
            # The last two codes ask for a restart, which the tests do not need.
            $version = Get-InteropPin 'SQL_SERVER_EXPRESS_CHOCOLATEY_VERSION'
            Invoke-Native 'choco.exe' @('install', 'sql-server-express', "--version=$version", '-y', '--no-progress') `
                -Log (Join-Path $Logs 'sql-install.txt') -ExpectedExit 0, 1641, 3010 | Out-Host
            Start-Service -Name 'MSSQL$SQLEXPRESS'
            Start-Service -Name 'SQLWriter'
            $edition = Invoke-Sql "SELECT CAST(SERVERPROPERTY('Edition') AS nvarchar(128))"
            Write-Host "SQL edition $edition"
            if ($edition -notlike '*Express*') { throw 'Expected SQL Server Express' }
        }

        Invoke-TestCase -Required 'create SQL fixture database on the VSS test volume' {
            $null = New-Item -ItemType Directory $stage
            Invoke-Native 'icacls.exe' @($stage, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:(OI)(CI)M')
            Invoke-Sql @"
CREATE DATABASE [$db];
EXEC (N'USE [$db]; CREATE TABLE dbo.probe (id int PRIMARY KEY); INSERT dbo.probe VALUES (42);');
"@
            $file = Invoke-Sql "SELECT physical_name FROM sys.master_files WHERE database_id = DB_ID(N'$db') AND file_id = 1"
            if ([IO.Path]::GetPathRoot($file) -ne [IO.Path]::GetPathRoot($Source)) {
                throw "SQL data file $file is on a different volume from the VSS root"
            }
        }

        Invoke-TestCase 'VSS inventory refuses a missing required writer' {
            $missing = 'hodd-smoke-missing-writer'
            $cfg = Join-Path $Root 'sql-missing-writer.toml'
            $missingState = Join-Path $Root 'sql-missing-writer-state'
            $policy = ConvertTo-Json -Compress -InputObject @('SqlServerWriter', $missing)
            Write-HoddTestConfig @ConfigInputs -Path $cfg -Roots $Source -StateDir $missingState -VssWriters $policy
            $missingFacts = Get-HoddConfigFacts $Hodd $cfg
            Assert-HoddConfigFacts $missingFacts $Source $missingState
            try {
                Invoke-LoggedHodd -Exe $Hodd -Logs $Logs -Label 'sql-missing-writer' `
                    -Arguments @('backup', '--config', $cfg) -ExpectedExit $missingFacts.exit_codes.vss_failed
            } finally {
                $statusPath = $missingFacts.state.status_file
                if (Test-Path -LiteralPath $statusPath) {
                    Copy-Item -LiteralPath $statusPath -Destination (Join-Path $Logs 'sql-missing-writer-status.json')
                }
            }
            $status = Read-HoddStatus $missingFacts
            if ($status.exit_code -ne $missingFacts.exit_codes.vss_failed -or $status.commit -ne 'not' -or
                $status.snapshot_id -or -not ($status.writer_findings -like "required writer *$missing* not present")) {
                throw "Expected an uncommitted VSS inventory refusal for $missing"
            }
        }

        Invoke-TestCase 'required SqlServerWriter completes hook-free VSS COPY with copy-only history' {
            $before = Invoke-Sql "SELECT COALESCE(MAX(backup_set_id), 0) FROM msdb.dbo.backupset;"
            Invoke-Backup
            $status = Read-HoddStatus $facts
            Assert-CompleteBackup $status
            Copy-Item -LiteralPath $facts.state.status_file -Destination (Join-Path $Logs 'sql-vss-status.json')
            # SQL Express previously recorded zero rows for this non-component snapshot.
            # If it records a row, only a copy-only backup is acceptable.
            $history = Invoke-Sql @"
SELECT CONCAT(COUNT_BIG(*), '|', COUNT_BIG(CASE WHEN is_copy_only = 1 THEN 1 END))
FROM msdb.dbo.backupset
WHERE database_name = N'$db' AND backup_set_id > $before;
"@
            $added, $copyOnly = $history -split '\|' | ForEach-Object { [long]$_ }
            "msdb backupset for $db after backup_set_id=$before added=$added copy-only=$copyOnly" |
                Tee-Object -FilePath (Join-Path $Logs 'sql-vss-history.txt')
            $writer = @($status.writers | Where-Object name -eq 'SqlServerWriter')
            if (-not $writer -or -not ($writer | Where-Object phase -eq 'complete') -or
                ($writer | Where-Object { $_.failure -or $_.consistency_unverified }) -or
                ($status.writer_findings -like 'writer ?SqlServerWriter? *')) {
                throw 'SqlServerWriter participation could not be verified, so the history result is inconclusive'
            }
            if ($added -gt 1 -or $added -ne $copyOnly) {
                throw "Expected zero new msdb backup rows or one copy-only row, got $added rows ($copyOnly copy-only)"
            }
        }

        Invoke-TestCase -Required 'configure the native COPY_ONLY SQL hook' {
            # Exercise both the configured root's identity and the spelling of entries below it.
            $hookStage = Join-Path ($Source.ToUpperInvariant()) 'SQL-STAGE'
            $argv = ConvertTo-Json -Compress -InputObject @(
                (Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hookScript,
                '-Instance', '.\SQLEXPRESS', '-Stage', $hookStage, '-Databases', $db
            )
            Write-HoddTestConfig @ConfigInputs -Path $Config -Roots $Source -StateDir $StateDir -Extra @"
[[hook]]
name = "sql-copy-only"
when = "before-snapshot"
command = $argv
timeout = "2m"
on-failure = "abort"
manifest = true
"@
            $hooks = @((Get-HoddConfigFacts $Hodd $Config).hooks | Where-Object name -eq 'sql-copy-only')
            if ($hooks.Count -ne 1 -or $hooks[0].phase -ne 'before-snapshot' -or -not $hooks[0].manifest) {
                throw 'hodd does not report the SQL hook as configured'
            }
        }

        Invoke-TestCase -Required 'backup with SQL hook and find its verified artifact in stock restic' {
            Invoke-Backup
            $status = Read-HoddStatus $facts
            Assert-CompleteBackup $status
            $script:sqlSnapshot = $status.snapshot_id
            $artifacts = @($status.artifacts | Where-Object { $_.in_snapshot -and $_.path -ceq $sqlBackup })
            if ($artifacts.Count -ne 1) { throw "Expected one verified manifest artifact at $sqlBackup" }
            $path = ConvertTo-ResticPath $sqlBackup
            $listing = @(Invoke-Native $Restic ($resticOptions + @('ls', $sqlSnapshot, $path)))
            $listing | Out-Host
            if ($listing -cnotcontains $path) { throw "Snapshot is missing $path" }
        }

        Invoke-TestCase 'stock restic check --read-data on the SQL repository' {
            Invoke-Native $Restic ($resticOptions + @('check', '--read-data'))
        }

        Invoke-TestCase 'restore the SQL artifact from restic and run DBCC CHECKDB' {
            $path = ConvertTo-ResticPath $sqlBackup
            Invoke-Native $Restic ($resticOptions + @('restore', $sqlSnapshot, '--target', $Restore, '--include', $path))
            $restoredBak = Get-ResticRestorePath $Restore $sqlBackup
            if ((Get-FileHash -LiteralPath $sqlBackup).Hash -ne (Get-FileHash -LiteralPath $restoredBak).Hash) {
                throw 'Restored SQL backup bytes differ'
            }
            Invoke-Native 'icacls.exe' @($restoredBak, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:R')
            Invoke-Sql @"
ALTER DATABASE [$db] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
RESTORE DATABASE [$db] FROM DISK = N'$restoredBak' WITH REPLACE;
ALTER DATABASE [$db] SET MULTI_USER;
DBCC CHECKDB ([$db]) WITH NO_INFOMSGS;
"@
            if ((Invoke-Sql "SELECT id FROM [$db].dbo.probe") -ne 42) { throw 'SQL row was not restored' }
        }

        Invoke-TestCase 'SQL hook fails on an offline covered database but refreshes the others' {
            $offline = 'HoddOffline'
            Invoke-Sql "CREATE DATABASE [$offline];"
            # Dropping an OFFLINE database leaves its files on disk, so bring it back online first.
            try {
                Invoke-Sql "ALTER DATABASE [$offline] SET OFFLINE;"
                $hookStage = Join-Path $Root 'sql-offline-stage'
                $null = New-Item -ItemType Directory $hookStage
                Invoke-Native 'icacls.exe' @($hookStage, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:(OI)(CI)M')
                $seeded = Join-Path $hookStage "$db.bak"
                Set-Content -LiteralPath $seeded -Value 'stale'
                $hookManifest = Join-Path $Root 'sql-offline-manifest.json'
                $env:HODD_RUN_ID = 'offline-case'
                $env:HODD_MANIFEST = $hookManifest
                try {
                    $out = & (Join-Path $PSHOME 'pwsh.exe') -NoProfile -NonInteractive -File $hookScript `
                        -Instance '.\SQLEXPRESS' -Stage $hookStage 2>&1
                    $code = $LASTEXITCODE
                } finally {
                    Remove-Item Env:HODD_RUN_ID, Env:HODD_MANIFEST
                }
            } finally {
                Invoke-Sql "ALTER DATABASE [$offline] SET ONLINE; DROP DATABASE [$offline];"
            }
            $out | Out-Host
            if ($code -eq 0) { throw 'hook succeeded with an offline database in its coverage set' }
            if (-not (($out -join "`n") -match "\[$offline\]: database is OFFLINE")) { throw "hook failure does not name $offline" }
            if (Test-Path -LiteralPath $hookManifest) { throw 'hook wrote a manifest despite failing' }
            if ((Get-Item -LiteralPath $seeded).Length -lt 1024) { throw "$db.bak was not refreshed" }
        }
    }
} finally {
    Invoke-TestCase 'collect SQL installer and database logs' {
        $sqlRoot = Join-Path $env:ProgramFiles 'Microsoft SQL Server'
        Get-ChildItem -LiteralPath $sqlRoot -Recurse -File -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -in 'Summary.txt', 'Detail.txt', 'ERRORLOG' } |
            ForEach-Object {
                $name = $_.FullName.Substring($sqlRoot.Length).TrimStart('\').Replace('\', '-')
                Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $Logs $name)
            }
    }
}
