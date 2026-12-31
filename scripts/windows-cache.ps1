#Requires -Version 7.2
# The cache cases of windows-e2e.ps1, which calls this once a snapshot has been committed and listed.
param(
    [Parameter(Mandatory)][string]$Hodd,
    # Where the committed backup has its cache, from hodd check-config.
    [Parameter(Mandatory)][string]$CacheDirectory,
    # The snapshot in the same repository.
    [Parameter(Mandatory)][string]$SnapshotId,
    # Arguments of Write-HoddTestConfig for the same repository.
    [Parameter(Mandatory)][hashtable]$ConfigInputs,
    [Parameter(Mandatory)][string]$Source,
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Logs
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1
$PSNativeCommandUseErrorActionPreference = $false
# Without -Force, so that failures count for the run that called this.
Import-Module (Join-Path $PSScriptRoot 'HoddTest.psm1')
Import-Module (Join-Path $PSScriptRoot '../ps/HoddSmoke.psm1')

# snapshots opens with no cache. A dry-run backup opens it, lists snapshots through it and runs
# the stale-temp cleanup.
function Invoke-DryRun([string]$Label, [string]$File) {
    Invoke-LoggedHodd -Exe $Hodd -Logs $Logs -Label $Label -Arguments @('backup', '--dry-run', '--config', $File)
}

Invoke-TestGroup 'the cache checks' {
    Invoke-TestCase -Required 'cache path for the committed snapshot' {
        # The cache base is hodd's state layout; the per-repository directory below it and
        # its snapshots shard shape are hodd-repo's cache layout, asserted here.
        $roots = @(Get-ChildItem -LiteralPath $CacheDirectory -Directory)
        if ($roots.Count -ne 1) { throw 'Expected one repository cache directory' }
        $script:cacheRoot = $roots[0].FullName
        $script:cachedSnapshot = Join-Path $cacheRoot "snapshots\$($SnapshotId.Substring(0, 2))\$SnapshotId"
        if (-not (Test-Path -LiteralPath $cachedSnapshot -PathType Leaf)) { throw "Missing $cachedSnapshot" }
    }

    Invoke-TestCase 'cache replacement with a second process holding the damaged file open' {
        $knownGood = (Get-FileHash -LiteralPath $cachedSnapshot).Hash
        # Damage only a private cache. A failed repair can then be inspected as
        # it ended, and no subsequent case inherits either repair or damage.
        $dir = (New-Item -ItemType Directory (Join-Path $Root 'cache-replacement')).FullName
        $cfg = Join-Path $dir 'config.toml'
        $state = Join-Path $dir 'state'
        Write-HoddTestConfig @ConfigInputs -Path $cfg -Roots $Source -StateDir $state -Vss 'off'
        $privateFacts = Get-HoddConfigFacts $Hodd $cfg
        Assert-HoddConfigFacts $privateFacts $Source $state
        $relative = [IO.Path]::GetRelativePath($CacheDirectory, $cachedSnapshot)
        $damaged = Join-Path $privateFacts.state.cache $relative
        $null = New-Item -ItemType Directory -Force (Split-Path $damaged)
        $bad = [byte[]]::new((Get-Item -LiteralPath $cachedSnapshot).Length)
        [IO.File]::WriteAllBytes($damaged, $bad)
        $marker = Join-Path $Root 'cache-reader-ready'
        $release = Join-Path $Root 'cache-reader-release'
        $readerScript = Join-Path $PSScriptRoot 'windows-cache-reader.ps1'
        # The reader must retain the damaged bytes from before hodd atomically replaces the file.
        $preReplacementHash = (Get-FileHash -LiteralPath $damaged).Hash
        $output = Join-Path $Logs 'cache-reader.txt'
        $reader = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') -PassThru `
            -ArgumentList "-NoProfile -File `"$readerScript`" `"$damaged`" `"$marker`" `"$release`"" `
            -RedirectStandardOutput $output -RedirectStandardError (Join-Path $Logs 'cache-reader.stderr.txt')
        try {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            while (-not (Test-Path -LiteralPath $marker)) {
                if ($reader.HasExited -or $timer.Elapsed.TotalSeconds -gt 10) { throw 'Cache reader never opened the file' }
                Start-Sleep -Milliseconds 50
            }
            Invoke-DryRun 'cache-repair' $cfg
            if ((Get-FileHash -LiteralPath $damaged).Hash -ne $knownGood) { throw 'Snapshot cache was not repaired' }
            Set-Content -LiteralPath $release -Value 'read now'
            if (-not $reader.WaitForExit(10000) -or $reader.ExitCode -ne 0) { throw 'Cache reader failed' }
            if ((Get-Content -LiteralPath $output -Raw).Trim() -ne $preReplacementHash) {
                throw 'Open reader did not retain the pre-replacement damaged bytes'
            }
        } finally {
            if (-not $reader.HasExited) { $reader.Kill() }
            $reader.Dispose()
        }
    }

    foreach ($kind in 'Junction', 'SymbolicLink') {
        foreach ($level in 'root', 'type', 'shard') {
            $caseName = if ($level -eq 'root') {
                "cache root $kind is refused"
            } else {
                "cache stale-temp traversal skips $kind at $level"
            }
            Invoke-TestCase $caseName {
                $dir = (New-Item -ItemType Directory (Join-Path $Root "cache-$kind-$level")).FullName
                $aliasState = Join-Path $dir 'state'
                # Same repository and password file, its own state directory. hodd names where that
                # directory's cache is.
                $cfg = Join-Path $dir 'config.toml'
                Write-HoddTestConfig @ConfigInputs -Path $cfg -Roots $Source -StateDir $aliasState -Vss 'off'
                $aliasFacts = Get-HoddConfigFacts $Hodd $cfg
                Assert-HoddConfigFacts $aliasFacts $Source $aliasState
                if (Test-Path -LiteralPath $aliasFacts.state.status_file) { throw 'The new state directory has a status' }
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
                Invoke-DryRun "cache-$kind-$level" $cfg
                if ($sentinel -and -not (Test-Path -LiteralPath $sentinel -PathType Leaf)) {
                    throw "Cleanup followed the $kind"
                }
                if ($control -and (Test-Path -LiteralPath $control)) { throw 'Cleanup did not run in the ordinary shard' }
                if ($level -eq 'root') {
                    # The fallback alone could be any cache failure. The cause names the alias.
                    $status = Read-HoddStatus $aliasFacts
                    if (-not ($status.warnings -like '*using no cache*' -like
                        '*cache root must be a directory without a symlink or reparse point*')) {
                        throw 'Cache root alias was not reported as refused'
                    }
                }
            }
        }
    }
}
