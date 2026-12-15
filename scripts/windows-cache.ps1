# Dot-sourced by windows-e2e.ps1 after a snapshot has been committed and listed.
Test-Case 'cache path for the committed snapshot' {
    # The cache base is hodd's state layout; the per-repository directory below it and
    # its snapshots shard shape are hodd-repo's cache layout, asserted here.
    $roots = @(Get-ChildItem -LiteralPath $facts.state.cache -Directory)
    if ($roots.Count -ne 1) { throw 'Expected one repository cache directory' }
    $script:cacheRoot = $roots[0].FullName
    if (-not $backup.snapshot_id) { throw 'No backup snapshot to look up in the cache' }
    $script:cachedSnapshot = Join-Path $cacheRoot ("snapshots\" + $backup.snapshot_id.Substring(0, 2) +
        "\" + $backup.snapshot_id)
    if (-not (Test-Path -LiteralPath $cachedSnapshot -PathType Leaf)) { throw "Missing $cachedSnapshot" }
}

Test-Case 'cache replacement with a second process holding the damaged file open' {
    if (-not $cachedSnapshot) { throw 'No cache fixture' }
    $knownGood = (Get-FileHash -LiteralPath $cachedSnapshot).Hash
    $bad = [byte[]]::new((Get-Item -LiteralPath $cachedSnapshot).Length)
    [IO.File]::WriteAllBytes($cachedSnapshot, $bad)
    $marker = Join-Path $root 'cache-reader-ready'
    $release = Join-Path $root 'cache-reader-release'
    $readerScript = Join-Path $root 'cache-reader.ps1'
    @'
param([string]$File, [string]$Marker, [string]$Release)
$ErrorActionPreference = 'Stop'
$stream = [IO.File]::Open($File, 'Open', 'Read', 'ReadWrite, Delete')
try {
    Set-Content -LiteralPath $Marker -Value 'open'
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while (-not (Test-Path -LiteralPath $Release)) {
        if ($timer.Elapsed.TotalSeconds -gt 30) { throw 'Reader release timed out' }
        Start-Sleep -Milliseconds 50
    }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '') }
    finally { $sha.Dispose() }
} finally {
    $stream.Dispose()
}
'@ | Set-Content -LiteralPath $readerScript
    # The reader must retain the damaged bytes from before hodd atomically replaces the file.
    $preReplacementHash = (Get-FileHash -LiteralPath $cachedSnapshot).Hash
    $output = Join-Path $logs 'cache-reader.txt'
    $reader = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') -PassThru `
        -ArgumentList "-NoProfile -File `"$readerScript`" `"$cachedSnapshot`" `"$marker`" `"$release`"" `
        -RedirectStandardOutput $output -RedirectStandardError (Join-Path $logs 'cache-reader.stderr.txt')
    try {
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while (-not (Test-Path -LiteralPath $marker)) {
            if ($reader.HasExited -or $timer.Elapsed.TotalSeconds -gt 10) { throw 'Cache reader never opened the file' }
            Start-Sleep -Milliseconds 50
        }
        # snapshots opens with no cache; a dry-run backup lists snapshots through it.
        Invoke-Hodd 'backup' @('--dry-run')
        if ((Get-FileHash -LiteralPath $cachedSnapshot).Hash -ne $knownGood) { throw 'Snapshot cache was not repaired' }
        Set-Content -LiteralPath $release -Value 'read now'
        if (-not $reader.WaitForExit(10000) -or $reader.ExitCode -ne 0) { throw 'Cache reader failed' }
        if ((Get-Content -LiteralPath $output -Raw).Trim() -ne $preReplacementHash) {
            throw 'Open reader did not retain the pre-replacement damaged bytes'
        }
    } finally {
        if (-not $reader.HasExited) { $reader.Kill() }
        $reader.Dispose()
        # The first repair was asserted above; restore the fixture for subsequent cases.
        Invoke-Hodd 'backup' @('--dry-run') | Out-Null
    }
}

foreach ($kind in 'Junction', 'SymbolicLink') {
    foreach ($level in 'root', 'type', 'shard') {
        $caseName = if ($level -eq 'root') {
            "cache root $kind is refused"
        } else {
            "cache stale-temp traversal skips $kind at $level"
        }
        Test-Case $caseName {
            if (-not $cacheRoot) { throw 'No cache fixture' }
            $dir = (New-Item -ItemType Directory (Join-Path $root "cache-$kind-$level")).FullName
            $aliasState = Join-Path $dir 'state'
            # Rendered from its inputs like every e2e config, same repository and password
            # file, its own state directory; hodd names where that directory's cache is.
            $cfg = Join-Path $dir 'config.toml'
            Write-E2eConfig $cfg @($source) $aliasState -Vss 'off'
            $aliasFacts = Get-E2eFacts $cfg @($source) $aliasState
            $repoCache = Join-Path $aliasFacts.state.cache (Split-Path $cacheRoot -Leaf)
            $left = $repoCache
            $right = Join-Path $dir 'external'
            switch ($level) {
                'root' { $suffix = 'index\aa' }
                'type' { $left = Join-Path $left 'index'; $suffix = 'aa' }
                'shard' { $left = Join-Path $left 'index\aa'; $suffix = '.' }
            }
            $tempDir = (New-Item -ItemType Directory -Force (Join-Path $right $suffix)).FullName
            $sentinel = $null
            if ($level -ne 'root') {
                $name = ('a' * 64) + '-tmp-probe'
                $sentinel = Join-Path $tempDir $name
                Set-Content -LiteralPath $sentinel -Value 'must survive cache cleanup'
                [IO.File]::SetLastWriteTimeUtc($sentinel, [datetime]::UtcNow.AddDays(-2))
            }
            $null = New-Item -ItemType Directory -Force (Split-Path $left)
            $null = New-Item -ItemType $kind -Path $left -Target $right
            # Below the root, a stale temp in an ordinary shard of the same cache must go on
            # the same call, or a cleanup that never ran would pass as one that skipped the link.
            $control = $null
            if ($level -ne 'root') {
                $controlDir = (New-Item -ItemType Directory -Force (Join-Path $repoCache 'snapshots\aa')).FullName
                $control = Join-Path $controlDir $name
                Set-Content -LiteralPath $control -Value 'must be removed by cache cleanup'
                [IO.File]::SetLastWriteTimeUtc($control, [datetime]::UtcNow.AddDays(-2))
            }
            # A dry-run backup opens the cache, which runs the stale-temp cleanup.
            Invoke-LoggedHodd "cache-$kind-$level" @('backup', '--dry-run', '--config', $cfg)
            if ($sentinel -and -not (Test-Path -LiteralPath $sentinel -PathType Leaf)) {
                throw "Cleanup followed the $kind"
            }
            if ($control -and (Test-Path -LiteralPath $control)) { throw 'Cleanup did not run in the ordinary shard' }
            if ($level -eq 'root') {
                $stderr = Join-Path $logs ('hodd-{0:D2}-cache-{1}-{2}.stderr.txt' -f $script:hoddInvocation, $kind, $level)
                # The fallback alone could be any cache failure; the cause names the alias.
                $text = Get-Content -LiteralPath $stderr -Raw
                if ($text -notmatch 'using no cache' -or
                    $text -notmatch 'cache root must be a directory without a symlink or reparse point') {
                    throw 'Cache root alias was not reported as refused'
                }
            }
        }
    }
}
