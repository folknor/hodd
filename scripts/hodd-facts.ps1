# Dot-sourced by the Windows test scripts. hodd's own account of a config: effective
# values and every path in the state directory, read by field. The scripts never spell a
# state file name or parse the TOML; `brokkr check` textlints them for it.
function Get-HoddConfigFacts([string]$Exe, [string]$Configuration) {
    $text = & $Exe check-config --config $Configuration --json
    if ($LASTEXITCODE -ne 0) { throw "hodd check-config --json exited $LASTEXITCODE for $Configuration" }
    ($text -join "`n") | ConvertFrom-Json
}

# The state directory hodd resolved must be the one the script asked for, so a fixture
# whose config did not say what the script meant fails here, not as a later false pass.
function Assert-HoddStateDir($Facts, [string]$Expected) {
    $want = [IO.Path]::GetFullPath($Expected).TrimEnd('\')
    $got = [IO.Path]::GetFullPath($Facts.state.dir).TrimEnd('\')
    if ($got -ne $want) { throw "Config resolved state directory $got, expected $want" }
}

# Roots are compared as a set, case-insensitively: hodd reports them sorted and in
# best-effort on-disk spelling.
function Assert-HoddRoots($Facts, [string[]]$Expected) {
    $want = @($Expected | ForEach-Object { [IO.Path]::GetFullPath($_).TrimEnd('\').ToLowerInvariant() } | Sort-Object)
    $got = @($Facts.roots | ForEach-Object { [IO.Path]::GetFullPath($_).TrimEnd('\').ToLowerInvariant() } | Sort-Object)
    if ($want.Count -ne $got.Count -or (Compare-Object $want $got)) {
        throw "Config resolved roots $($got -join ', '), expected $($want -join ', ')"
    }
}
