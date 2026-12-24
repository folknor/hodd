# Started by windows-cache.ps1 as a second process that holds a cache file open while hodd
# replaces it. Prints the hash of the bytes it still sees after $Release appears.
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
