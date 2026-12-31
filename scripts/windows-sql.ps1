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
$data = Join-Path $Source 'sql-data'
$mdf = Join-Path $data "$db.mdf"
$ldf = Join-Path $data "$db.ldf"
$chain = Join-Path $Root 'sql-chain'
$base = Join-Path $chain 'base.bak'
$firstLog = Join-Path $chain 'first.trn'
$lastLog = Join-Path $chain 'last.trn'
$createdDatabase = $false
$createdLogin = $false
$grantedCreate = $false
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
            # This test grants SQL permissions and attaches restored files. Never
            # point it at a standing instance, even if it happens to be Express.
            if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
                (Get-Service -Name 'MSSQL$SQLEXPRESS' -ErrorAction SilentlyContinue)) {
                throw 'SQL fixtures require a disposable GitHub-hosted runner without an existing SQLEXPRESS service'
            }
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
            foreach ($dir in $stage, $data, $chain) {
                $null = New-Item -ItemType Directory $dir
                Invoke-Native 'icacls.exe' @($dir, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:(OI)(CI)M')
            }
            Invoke-Sql @"
CREATE DATABASE [$db] ON (NAME=N'probe_data', FILENAME=N'$mdf')
    LOG ON (NAME=N'probe_log', FILENAME=N'$ldf');
"@
            $script:createdDatabase = $true
            Invoke-Sql @"
ALTER DATABASE [$db] SET RECOVERY FULL;
EXEC (N'USE [$db]; CREATE TABLE dbo.probe (id int PRIMARY KEY); INSERT dbo.probe VALUES (42);');
BACKUP DATABASE [$db] TO DISK=N'$base' WITH CHECKSUM;
EXEC (N'USE [$db]; CREATE TABLE dbo.log_probe (id int PRIMARY KEY); INSERT dbo.log_probe VALUES (1);');
BACKUP LOG [$db] TO DISK=N'$firstLog' WITH CHECKSUM;
"@
            $file = Invoke-Sql "SELECT physical_name FROM sys.master_files WHERE database_id = DB_ID(N'$db') AND file_id = 1"
            if ([IO.Path]::GetPathRoot($file) -ne [IO.Path]::GetPathRoot($Source)) {
                throw "SQL data file $file is on a different volume from the VSS root"
            }
        }

        Invoke-TestCase 'strict writer policy on the SQL host' {
            $cfg = Join-Path $Root 'sql-strict.toml'
            Write-HoddTestConfig @ConfigInputs -Path $cfg -Roots $Source -StateDir $StateDir -VssWriters '"strict"'
            Invoke-LoggedHodd -Exe $Hodd -Logs $Logs -Label 'sql-strict' -Arguments @('vss-test', '--config', $cfg)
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

        Invoke-TestCase 'attach and check the restored VSS data and log files in isolation' {
            $status = Read-HoddStatus $facts
            Assert-CompleteBackup $status
            $target = Join-Path $Root 'sql-shadow-restore'
            Invoke-Native $Restic ($resticOptions + @('restore', $status.snapshot_id, '--target', $target,
                '--include', (ConvertTo-ResticPath $data)))
            $copyData = Get-ResticRestorePath $target $mdf
            $copyLog = Get-ResticRestorePath $target $ldf
            foreach ($file in $copyData, $copyLog) {
                Invoke-Native 'icacls.exe' @($file, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:M')
            }
            Invoke-Sql "CREATE DATABASE [HoddShadow] ON (FILENAME=N'$copyData'), (FILENAME=N'$copyLog') FOR ATTACH;"
            try {
                Invoke-Sql 'DBCC CHECKDB ([HoddShadow]) WITH NO_INFOMSGS;'
                if ((Invoke-Sql 'SELECT id FROM [HoddShadow].dbo.probe') -ne 42) { throw 'Missing VSS row' }
            } finally {
                Invoke-Sql 'DROP DATABASE [HoddShadow];'
            }
        }

        Invoke-TestCase -Required 'configure the native COPY_ONLY SQL hook' {
            # Exercise both the configured root's identity and the spelling of entries below it.
            $hookStage = Join-Path ($Source.ToUpperInvariant()) 'SQL-STAGE'
            $argv = ConvertTo-Json -Compress -InputObject @(
                (Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hookScript,
                '-Instance', '.\SQLEXPRESS', '-Stage', $hookStage, '-Databases', $db
            )
            # Require the SQL writer by class as well as by the name used in the hook-free case.
            $policy = '["SqlServerWriter", "{a65faa63-5ea8-4ebc-9dbd-a0c4db26912a}"]'
            Write-HoddTestConfig @ConfigInputs -Path $Config -Roots $Source -StateDir $StateDir -VssWriters $policy -Extra @"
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
            # This is a fresh Express instance on a disposable runner. Give the actual
            # task account the documented rights, then check msdb for who ran BACKUP.
            if ((Invoke-Sql "SELECT COUNT(*) FROM sys.server_principals WHERE name=N'NT AUTHORITY\SYSTEM'") -eq 0) {
                Invoke-Sql 'CREATE LOGIN [NT AUTHORITY\SYSTEM] FROM WINDOWS;'
                $script:createdLogin = $true
            }
            $existing = Invoke-Sql @"
SELECT COUNT(*) FROM sys.server_permissions
WHERE grantee_principal_id=SUSER_ID(N'NT AUTHORITY\SYSTEM') AND permission_name=N'CREATE ANY DATABASE'
"@
            if ($existing -ne 0) { throw 'Unexpected CREATE ANY DATABASE permission on fresh instance' }
            Invoke-Sql 'GRANT CREATE ANY DATABASE TO [NT AUTHORITY\SYSTEM];'
            $script:grantedCreate = $true
            Invoke-Sql @"
USE [$db];
CREATE USER [NT AUTHORITY\SYSTEM] FOR LOGIN [NT AUTHORITY\SYSTEM];
ALTER ROLE db_backupoperator ADD MEMBER [NT AUTHORITY\SYSTEM];
"@
            if ((Invoke-Sql "SELECT IS_SRVROLEMEMBER('sysadmin', N'NT AUTHORITY\SYSTEM')") -ne 0) {
                throw 'SYSTEM has sysadmin or its role could not be checked'
            }
            $before = Invoke-Sql "SELECT MAX(backup_set_id) FROM msdb.dbo.backupset"
            $task = "hodd SQL $([guid]::NewGuid())"
            $action = New-ScheduledTaskAction -Execute $Hodd -Argument ('backup --config "{0}"' -f $Config)
            $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount
            $null = Register-ScheduledTask -TaskName $task -Action $action -Principal $principal
            try {
                Start-ScheduledTask -TaskName $task
                $info = Wait-HoddTask $task '\' (New-TimeSpan -Minutes 6) { $true }
                if ($info.LastTaskResult -ne 0) { throw "SYSTEM backup exited $($info.LastTaskResult)" }
            } finally {
                if ((Get-ScheduledTask -TaskName $task).State -in 'Running', 'Queued') {
                    Stop-ScheduledTask -TaskName $task
                }
                Unregister-ScheduledTask -TaskName $task -Confirm:$false
            }
            $copies = Invoke-Sql @"
SELECT COUNT(*) FROM msdb.dbo.backupset
WHERE database_name=N'$db' AND backup_set_id > $before AND user_name=N'NT AUTHORITY\SYSTEM'
AND type='D' AND is_copy_only=1 AND is_snapshot=0;
"@
            if ($copies -ne 1) { throw 'Expected exactly one native COPY_ONLY backup by SYSTEM' }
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

        Invoke-TestCase 'replay the transaction log across VSS and the native COPY_ONLY hook' {
            $replayData = Join-Path $chain 'replay.mdf'
            $replayLog = Join-Path $chain 'replay.ldf'
            Invoke-Sql @"
INSERT [$db].dbo.log_probe VALUES (2);
BACKUP LOG [$db] TO DISK=N'$lastLog' WITH CHECKSUM;
RESTORE DATABASE [HoddReplay] FROM DISK=N'$base' WITH NORECOVERY,
    MOVE N'probe_data' TO N'$replayData', MOVE N'probe_log' TO N'$replayLog';
RESTORE LOG [HoddReplay] FROM DISK=N'$firstLog' WITH NORECOVERY;
RESTORE LOG [HoddReplay] FROM DISK=N'$lastLog' WITH RECOVERY;
"@
            try {
                if ((Invoke-Sql 'SELECT COUNT(*) FROM [HoddReplay].dbo.log_probe WHERE id IN (1,2)') -ne 2) {
                    throw 'Log replay did not recover both transactions'
                }
            } finally {
                Invoke-Sql 'DROP DATABASE [HoddReplay];'
            }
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

        Invoke-TestCase 'failed promotion removes only this run''s partial' {
            $hookStage = Join-Path $Root 'sql-promotion-stage'
            $null = New-Item -ItemType Directory $hookStage
            Invoke-Native 'icacls.exe' @($hookStage, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:(OI)(CI)M')
            # A directory at the final name makes File.Move fail after VERIFYONLY.
            $null = New-Item -ItemType Directory (Join-Path $hookStage "$db.bak")
            $older = Join-Path $hookStage "$db.other.bak.partial"
            Set-Content -LiteralPath $older -Value 'previous' -NoNewline
            $before = Invoke-Sql 'SELECT MAX(backup_set_id) FROM msdb.dbo.backupset'
            $manifest = Join-Path $Root 'sql-promotion-manifest.json'
            $env:HODD_RUN_ID = 'promotion'
            $env:HODD_MANIFEST = $manifest
            try {
                $out = & (Join-Path $PSHOME 'pwsh.exe') -NoProfile -NonInteractive -File $hookScript `
                    -Instance '.\SQLEXPRESS' -Stage $hookStage -Databases $db 2>&1
                $code = $LASTEXITCODE
            } finally {
                Remove-Item Env:HODD_RUN_ID, Env:HODD_MANIFEST
            }
            $out | Out-Host
            $written = Invoke-Sql "SELECT COUNT(*) FROM msdb.dbo.backupset WHERE database_name=N'$db' AND backup_set_id > $before"
            if ($code -eq 0 -or $written -ne 1 -or (Test-Path -LiteralPath $manifest) -or
                (Test-Path -LiteralPath (Join-Path $hookStage "$db.promotion.bak.partial")) -or
                (Get-Content -LiteralPath $older -Raw) -cne 'previous') {
                throw 'Expected a successful SQL backup, failed promotion and cleanup of only its own partial'
            }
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
    if ($grantedCreate) {
        Invoke-TestCase 'revoke the SQL fixture grant' {
            Invoke-Sql 'REVOKE CREATE ANY DATABASE FROM [NT AUTHORITY\SYSTEM];'
        }
    }
    if ($createdDatabase) {
        Invoke-TestCase 'release the live SQL fixture files' {
            Invoke-Sql "ALTER DATABASE [$db] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [$db];"
        }
    }
    if ($createdLogin) {
        Invoke-TestCase 'drop the SQL fixture login' {
            Invoke-Sql 'DROP LOGIN [NT AUTHORITY\SYSTEM];'
        }
    }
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
