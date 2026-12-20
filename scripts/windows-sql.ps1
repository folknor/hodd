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

Test-Case 'VSS inventory refuses a missing required writer' {
    $missing = 'hodd-smoke-missing-writer'
    $cfg = Join-Path $root 'sql-missing-writer.toml'
    $missingState = Join-Path $root 'sql-missing-writer-state'
    $policy = ConvertTo-Json -Compress -InputObject @('SqlServerWriter', $missing)
    Write-E2eConfig $cfg @($source) $missingState -WriterPolicy $policy
    $missingFacts = Get-E2eFacts $cfg @($source) $missingState
    try {
        Invoke-LoggedHodd 'sql-missing-writer' @('backup', '--config', $cfg) $missingFacts.exit_codes.vss_failed
    } finally {
        $statusPath = $missingFacts.state.status_file
        if (Test-Path -LiteralPath $statusPath) {
            Copy-Item -LiteralPath $statusPath -Destination (Join-Path $logs 'sql-missing-writer-status.json')
        }
    }
    $status = Get-Content -LiteralPath $statusPath -Raw | ConvertFrom-Json
    if ($status.exit_code -ne $missingFacts.exit_codes.vss_failed -or $status.commit -ne 'not' -or
        $status.snapshot_id -or -not ($status.writer_findings -like "required writer *$missing* not present")) {
        throw "Expected an uncommitted VSS inventory refusal for $missing"
    }
}

Test-Case 'required SqlServerWriter completes hook-free VSS COPY with copy-only history' {
    $before = Invoke-Sql "SELECT COALESCE(MAX(backup_set_id), 0) FROM msdb.dbo.backupset;"
    Invoke-Hodd 'backup'
    $copyBackup = Assert-Backup
    Copy-Item -LiteralPath $facts.state.status_file -Destination (Join-Path $logs 'sql-vss-status.json')
    # SQL Express previously recorded zero rows for this non-component snapshot.
    # If it records a row, only a copy-only backup is acceptable.
    $history = Invoke-Sql @"
SELECT CONCAT(COUNT_BIG(*), '|', COUNT_BIG(CASE WHEN is_copy_only = 1 THEN 1 END))
FROM msdb.dbo.backupset
WHERE database_name = N'$db' AND backup_set_id > $before;
"@
    $added, $copyOnly = $history -split '\|' | ForEach-Object { [long]$_ }
    "msdb backupset for $db after backup_set_id=$before added=$added copy-only=$copyOnly" |
        Tee-Object -FilePath (Join-Path $logs 'sql-vss-history.txt')
    $writer = @($copyBackup.writers | Where-Object name -eq 'SqlServerWriter')
    if (-not $writer -or -not ($writer | Where-Object phase -eq 'complete') -or
        ($writer | Where-Object { $_.failure -or $_.consistency_unverified })) {
        throw 'SqlServerWriter participation could not be verified, so the history result is inconclusive'
    }
    if ($added -gt 1 -or $added -ne $copyOnly) {
        throw "Expected zero new msdb backup rows or one copy-only row, got $added rows ($copyOnly copy-only)"
    }
}

Test-Case 'configure the native COPY_ONLY SQL hook' {
    $hookPath = Join-Path $repoRoot 'hooks/sql-backup.ps1'
    # Exercise both the configured root's identity and the spelling of entries below it.
    $hookStage = Join-Path ($source.ToUpperInvariant()) 'SQL-STAGE'
    $argv = ConvertTo-Json -Compress -InputObject @(
        (Join-Path $PSHOME 'pwsh.exe'), '-NoProfile', '-NonInteractive', '-File', $hookPath,
        '-Instance', '.\SQLEXPRESS', '-Stage', $hookStage, '-Databases', $db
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
    $artifacts = @($sqlStatus.artifacts | Where-Object { $_.in_snapshot -and $_.path -ceq $sqlBackup })
    if ($artifacts.Count -ne 1) { throw "Expected one verified manifest artifact at $sqlBackup" }
    $path = '/' + $sqlBackup.Substring(0, 1) + $sqlBackup.Substring(2).Replace('\', '/')
    $listing = @(Invoke-Native $restic @('ls', $sqlStatus.snapshot_id, $path))
    $listing | Out-Host
    if ($listing -cnotcontains $path) { throw "Snapshot is missing $path" }
}

Test-Case 'stock restic check --read-data on the SQL repository' {
    Invoke-Native $restic @('check', '--read-data')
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

Test-Case 'SQL hook fails on an offline covered database but refreshes the others' {
    $offline = 'HoddOffline'
    Invoke-Sql "CREATE DATABASE [$offline];"
    # Dropping an OFFLINE database leaves its files on disk, so bring it back online first.
    try {
        Invoke-Sql "ALTER DATABASE [$offline] SET OFFLINE;"
        $hookStage = Join-Path $root 'sql-offline-stage'
        $null = New-Item -ItemType Directory $hookStage
        Invoke-Native 'icacls.exe' @($hookStage, '/grant', 'NT SERVICE\MSSQL$SQLEXPRESS:(OI)(CI)M')
        $seeded = Join-Path $hookStage "$db.bak"
        Set-Content -LiteralPath $seeded -Value 'stale'
        $hookManifest = Join-Path $root 'sql-offline-manifest.json'
        $env:HODD_RUN_ID = 'offline-case'
        $env:HODD_MANIFEST = $hookManifest
        try {
            $out = & (Join-Path $PSHOME 'pwsh.exe') -NoProfile -NonInteractive -File (Join-Path $repoRoot 'hooks/sql-backup.ps1') `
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

Test-Case 'collect SQL installer and database logs' {
    $sqlRoot = Join-Path $env:ProgramFiles 'Microsoft SQL Server'
    Get-ChildItem -LiteralPath $sqlRoot -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -in 'Summary.txt', 'Detail.txt', 'ERRORLOG' } |
        ForEach-Object {
            $name = $_.FullName.Substring($sqlRoot.Length).TrimStart('\').Replace('\', '-')
            Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $logs $name)
        }
}
