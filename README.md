# hodd

Backs up servers to a restic repository on a rest-server. hodd only writes backups;
listing, checking, restoring and pruning are done with stock `restic` (for now).

It is built for Windows: VSS shadow copies and writers, Windows ACLs and extended
attributes, a SQL Server hook, a scheduled task. It also runs on Linux, which is where it
is developed and tested, but there it reads live files (no snapshots), records mode,
owner and times but not extended attributes or ACLs, and has no scheduling of its own.

Not ready for production use.

## Install

On each server (PowerShell 7.1 or later):

1. Copy `hodd.exe` to `C:\Program Files\hodd\hodd.exe`.
2. Create `C:\ProgramData\hodd\`, readable only by SYSTEM and Administrators.
3. On SQL Server hosts, copy `hooks\sql-backup.ps1` to `C:\ProgramData\hodd\hooks\`.

## Configure

`C:\ProgramData\hodd\hodd.toml`:

```toml
version = 1                      # config format; a hodd that changes it refuses old files

[repository]
url = "rest:https://speilegg.example.ts.net:8000/db/"   # one repository per server
password-file = 'C:\ProgramData\hodd\repo-password.dpapi'
password-format = "dpapi"
host = "db"                      # snapshot host name; pick one and never change it

[backup]
paths = ['C:\', 'D:\Shares\Timpex']
vss = "required"                 # required | preferred | off
vss-writers = "strict"           # strict | lenient | ["SqlServerWriter", ...]
max-runtime = "6h"
no-start-after = "04:00-07:00"   # the prune window; see Maintenance

[exclude]
presets = ["windows-system", "user-caches", "onedrive", "pst", "sql-data"]
globs = ['D:\Timpex\Temp\**']
if-present = [".nobackup"]
larger-than = "50GiB"

[[hook]]                         # SQL Server hosts only
name = "sql-copy-only"
when = "before-snapshot"
command = ['C:\Program Files\PowerShell\7\pwsh.exe', '-NoProfile', '-NonInteractive',
           '-File', 'C:\ProgramData\hodd\hooks\sql-backup.ps1',
           '-Instance', '.', '-Stage', 'D:\HoddStage\sql']
timeout = "1h"
on-failure = "abort"
manifest = true

[status]
file = 'C:\ProgramData\hodd\status.json'
event-log = true
```

The SQL hook writes `COPY_ONLY` backups of every online user database to `-Stage` before
the snapshot. SYSTEM must be sysadmin on the instance, and the SQL Server service account
must be able to write to the stage folder.

## Set up

Elevated pwsh:

```powershell
$h = 'C:\Program Files\hodd\hodd.exe'; $c = 'C:\ProgramData\hodd\hodd.toml'

& $h password set --config $c       # prompts; writes the DPAPI password file
& $h init --config $c               # creates the repository, once per server
& $h check-config --config $c       # config, host, roots, password, compiled excludes
& $h check-config --config $c --json   # every effective value and the state paths
& $h check-config --config $c 'C:\some\path'   # is this path excluded?
& $h vss-test --config $c           # create and abort a shadow copy, list VSS writers
& $h backup --config $c --dry-run   # read everything, write nothing
& $h backup --config $c
```

Keep a copy of the repository password off the server. Without it the backups cannot be
read.

## Schedule

Elevated pwsh:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File ps\register-task.ps1 -At 22:00
```

This registers a daily task running as SYSTEM, plus hodd's event log source. Re-run it
after raising `max-runtime`; until then, backups refuse to start.

## Check

```powershell
& $h status --config $c                  # report only: exits 0 whatever the last run did
& $h status --config $c --max-age 24h    # the check: exit 30 unless a complete backup is no older than 24h
& $h snapshots --config $c
```

`--max-age` judges the last complete backup, even if a later attempt failed. It exits 30
(stale) when the status records no complete backup or the last one is older, and 1 when it
cannot judge: a missing or unreadable status file, a config that does not load, or a time
in the future.

### Exit codes

The scheduled task's last result is hodd's exit code. Invalid command-line arguments exit
2 before any of these. `hodd check-config --json` exports the names and codes as
`exit_codes`.

| Code | Name | Meaning |
|---|---|---|
| 0 | `ok` | Complete backup, or a successful command; `status --max-age`: fresh |
| 1 | `fatal` | Failed, nothing committed (or `commit` is `unknown`); any command error |
| 3 | `partial` | Committed with source errors, unrepaired trees or failed artifact checks |
| 10 | `repository_missing` | The repository config is missing (its HEAD ended in HTTP 404, or a local repository has no `config`) |
| 11 | `locked` | Another hodd run holds this state directory's run lock |
| 12 | `wrong_password` | No key matches the password |
| 20 | `timeout` | `max-runtime` cut the run; `commit` in status says whether a snapshot landed |
| 21 | `hook_abort` | A hook with `on-failure = "abort"` failed |
| 22 | `vss_failed` | `vss = "required"` and the snapshot set failed |
| 23 | `maintenance_window` | Started inside `no-start-after` (checked after the run lock) |
| 30 | `stale` | `status --max-age`: no complete backup recorded, or the last one is too old |
| 130 | `interrupted` | Ctrl-C, console close, SIGINT or SIGTERM |

A run refused before it starts (11, 23, a config that does not load) writes no status and
no event. Every other backup publishes one event and gives after hooks its result as
`HODD_RESULT`; both are fixed by how the backup settled, before status is written, so a
status write that fails after the hooks ran exits 1 with the event 1002 while the hooks saw
`ok`. A second interrupt ends the process at once with 130 on Unix and publishes nothing.

| `HODD_RESULT` | Event | Exits |
|---|---|---|
| `ok` | 1000 | 0 |
| `partial` | 1001 | 3 |
| `failed` | 1002 | 1, 10, 12, 21, 22 |
| `timeout` | 1003 | 20 |
| `interrupted` | 1002 | 130 |

Details of each run are in `status.json` and the Application event log. Its full log,
every file error included, is `<state-dir>\runs\<run_id>\hodd.log` (UTC timestamps,
the run id on every line); only the newest run directories are kept. A run refused before
it starts (lock held, `no-start-after`, a config that does not load) logs only to stderr.
`-v` adds hodd's debug lines, `-vv` its trace lines.

## Restore

With stock restic, from any machine that can reach the repository:

```bash
export RESTIC_REPOSITORY=rest:https://speilegg.example.ts.net:8000/db/
export RESTIC_PASSWORD_FILE=~/db.pw
restic snapshots
restic ls latest
restic restore latest --target /restore --include '/C/Users/x/Documents'
```

restic shows Windows paths as `/C/...`.

## Maintenance

hodd does not take repository locks yet, so `restic forget --prune` must never run while a
backup does. Prune only inside the maintenance window, with rest-server stopped;
`no-start-after` keeps hodd from starting during that window. `restic check` verifies the
repository.

## Upgrade

There is no service. Replace `hodd.exe` while no backup is running, then run
`check-config`.

## Testing on Windows

Once the workflow is on the default branch, start it with
`gh workflow run windows.yml`. Use `-f sql=true` to also install SQL Server 2022
Express and test the SQL hook and VSS writer. The workflow pins `windows-2022`
to keep the Windows Server version stable across runner label migrations.
Download `hodd-x86_64-pc-windows-msvc` and `windows-logs` from the run. The SQL
job publishes `windows-sql-logs`.

On a real server, use elevated PowerShell 7.1 or later. The default run checks
the config as your account and as SYSTEM, where it also lists snapshots to prove SYSTEM
can decrypt the password file and reach the repository, then prints the diagnostic zip
path.

```powershell
.\ps\server-smoke.ps1 -Exe $h -Config $c
```

Use `-StartAt` and `-Through` to opt into a range of steps. The order is
`CheckConfig`, `CheckSystem`, `VssTest`, `DryRun`, `SmallBackup`, `FullBackup`,
`Restore`. The script stops at the first failure unless you pass
`-ContinueOnFailure`. Run VSS off-hours when possible since writers briefly
freeze I/O.

```powershell
.\ps\server-smoke.ps1 -Exe $h -Config $c -StartAt SmallBackup -Through Restore `
    -TestRepositoryUrl 'rest:https://nas.example.net/hodd-smoke/' `
    -ResticPasswordFile 'C:\Secure\hodd-smoke-password.txt' -ResticExe 'C:\Tools\restic.exe'
```

The backup steps use an initialized, dedicated test repository and a separate
state directory. Create it once with stock restic, e.g.
`restic -r rest:https://nas.example.net/hodd-smoke/ --password-file C:\Secure\hodd-smoke-password.txt init`. The test configs come from
`hodd derive-test-config`, which reads the production config through hodd's own
parser and keeps its roots, excludes, host, repository options and durations. It
swaps in the test repository, a fresh state directory and the test password, and drops
hooks, the maintenance window and the event log. It refuses a test URL that names the
production endpoint. Another name for the same server is not caught, so the test
repository must be a dedicated one. DryRun and FullBackup add the smoke scratch files and
the test password file to the excludes. SmallBackup replaces the roots with the fixture,
drops the production excludes and requires VSS. Scripts read config facts and state paths
from `hodd check-config --json`, never from the TOML or the human report. The small
backup creates a fixture in the
scratch directory by default. To resume at Restore in a later invocation, pass
`-TestFolder` with the original fixture and `-Snapshot` with its snapshot ID.
The zip, scratch files, and restore remain under the printed run directory.

## Acknowledgements

- [restic](https://restic.net/) defines the repository format hodd writes, and restic and
  [rest-server](https://github.com/restic/rest-server) do everything hodd does not.
- `crates/hodd-repo` is a hard fork of [rustic](https://github.com/rustic-rs)'s
  `rustic_core` and `rustic_backend`, with `rustic_cdc`'s Rabin chunker in-tree. Its
  README records the upstream versions and every change since.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
`crates/hodd-repo` keeps rustic's licences in its own directory.
