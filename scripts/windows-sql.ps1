# Dot-sourced by windows-e2e.ps1 in the optional SQL runner job.
$env:RESTIC_REPOSITORY = $url
$env:RESTIC_PASSWORD = $password
$db = 'HoddSmoke'
$stage = Join-Path $source 'sql-stage'
$sqlBackup = Join-Path $stage "$db.bak"

Test-Case 'install SQL Server 2022 Express and start SQL Writer' {
    & choco.exe install sql-server-express --version=2022.16.0.20260305 -y --no-progress 2>&1 |
        Tee-Object -FilePath (Join-Path $logs 'sql-install.txt') | Out-Host
    if ($LASTEXITCODE -notin 0, 1641, 3010) { throw "SQL installer exited $LASTEXITCODE" }
    Start-Service -Name 'MSSQL$SQLEXPRESS'
    Start-Service -Name 'SQLWriter'
    $edition = Invoke-Sql "SELECT CAST(SERVERPROPERTY('Edition') AS nvarchar(128))"
    Write-Host "SQL edition $edition"
    if ($edition -notlike '*Express*') { throw 'Expected SQL Server Express' }
}

Test-Case 'create SQL fixture database on the VSS test volume' {
    $null = New-Item -ItemType Directory $stage
    Invoke-Native 'icacls.exe' @($stage, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:(OI)(CI)M')
    Invoke-Sql @"
CREATE DATABASE [$db];
EXEC (N'USE [$db]; CREATE TABLE dbo.probe (id int PRIMARY KEY); INSERT dbo.probe VALUES (42);');
"@
    $file = Invoke-Sql "SELECT physical_name FROM sys.master_files WHERE database_id = DB_ID(N'$db') AND file_id = 1"
    if ([IO.Path]::GetPathRoot($file) -ne [IO.Path]::GetPathRoot($source)) {
        throw "SQL data file $file is on a different volume from the VSS root"
    }
}

Test-Case 'measure msdb history across a hook-free VSS COPY backup' {
    $count = "SELECT COUNT_BIG(*) FROM msdb.dbo.backupset WHERE database_name = N'$db';"
    $before = Invoke-Sql $count
    Invoke-Hodd 'backup'
    $copyBackup = Assert-Backup
    Copy-Item -LiteralPath $facts.state.status_file -Destination (Join-Path $logs 'sql-vss-status.json')
    $after = Invoke-Sql $count
    "msdb backupset for $db before=$before after=$after delta=$($after - $before)" |
        Tee-Object -FilePath (Join-Path $logs 'sql-vss-history.txt')
    $writer = @($copyBackup.writers | Where-Object name -eq 'SqlServerWriter')
    if (-not $writer -or -not ($writer | Where-Object phase -eq 'complete') -or
        ($writer | Where-Object { $_.failure -or $_.consistency_unverified })) {
        throw 'SqlServerWriter participation could not be verified, so the history result is inconclusive'
    }
}

Test-Case 'configure the native COPY_ONLY SQL hook' {
    $hookPath = Join-Path $repoRoot 'hooks/sql-backup.ps1'
    $argv = ConvertTo-Json -Compress -InputObject @(
        (Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hookPath,
        '-Instance', '.\SQLEXPRESS', '-Stage', $stage, '-Databases', $db
    )
    @"

[[hook]]
name = "sql-copy-only"
when = "before-snapshot"
command = $argv
timeout = "2m"
on-failure = "abort"
manifest = true
"@ | Add-Content -LiteralPath $config
    $hooks = @((Get-HoddConfigFacts $hodd $config).hooks | Where-Object name -eq 'sql-copy-only')
    if ($hooks.Count -ne 1 -or $hooks[0].phase -ne 'before-snapshot' -or -not $hooks[0].manifest) {
        throw 'hodd does not report the appended SQL hook as configured'
    }
}

Test-Case 'backup with SQL hook and find its verified artifact in stock restic' {
    Invoke-Hodd 'backup'
    $script:sqlStatus = Assert-Backup
    $path = '/' + $sqlBackup.Substring(0, 1) + $sqlBackup.Substring(2).Replace('\', '/')
    $listing = @(Invoke-Native $restic @('ls', $sqlStatus.snapshot_id, $path))
    $listing | Out-Host
    if ($listing -cnotcontains $path) { throw "Snapshot is missing $path" }
}

Test-Case 'restore the SQL artifact from restic and run DBCC CHECKDB' {
    if (-not $sqlStatus.snapshot_id) { throw 'No completed SQL hook snapshot' }
    $path = '/' + $sqlBackup.Substring(0, 1) + $sqlBackup.Substring(2).Replace('\', '/')
    Invoke-Native $restic @('restore', $sqlStatus.snapshot_id, '--target', $restore, '--include', $path)
    $restoredBak = Join-Path $restore ($sqlBackup.Substring(0, 1) + $sqlBackup.Substring(2))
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

Test-Case 'collect SQL installer and database logs' {
    $sqlRoot = Join-Path $env:ProgramFiles 'Microsoft SQL Server'
    Get-ChildItem -LiteralPath $sqlRoot -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -in 'Summary.txt', 'Detail.txt', 'ERRORLOG' } |
        ForEach-Object {
            $name = $_.FullName.Substring($sqlRoot.Length).TrimStart('\').Replace('\', '-')
            Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $logs $name)
        }
}
