# hodd

Backs up servers to a restic repository on a rest-server. hodd writes and lists backups.
On a Linux NAS it drives stock `restic` for repository maintenance. Use stock `restic`
for restore.

It is built for Windows: VSS shadow copies and writers, Windows ACLs and extended
attributes, a SQL Server hook, a scheduled task. It also runs on Linux, which is where it
is developed and tested, but there it reads live files (no snapshots), records mode,
owner (ids and names), times and extended attributes (ACLs and file capabilities included), and relies on
the host for scheduling.

Alternate data streams on NTFS are not backed up. A run warns about each entry that has
them, and about each one it could not check. An entry whose only such stream is
`Zone.Identifier`, the mark Windows puts on downloads, is listed in the run log alone.

The author currently uses hodd on several Windows Server hosts and has performed test
restores, but does not rely on it exclusively yet.

## Install

On each server (PowerShell 7.2 or later):

1. Copy `hodd.exe` to `C:\Program Files\hodd\hodd.exe`.
2. Create `C:\ProgramData\hodd\`, readable only by SYSTEM and Administrators.
3. On SQL Server hosts, copy `hooks\sql-backup.ps1` to `C:\ProgramData\hodd\hooks\`.

## Configure

`C:\ProgramData\hodd\hodd.toml`:

```toml
version = 1                      # config format; a hodd that changes it refuses old files

[repository]
url = "rest:https://nas.example.ts.net:8000/db/"   # one repository per server
password-file = 'C:\ProgramData\hodd\repo-password.dpapi'
password-format = "dpapi"
host = "db"                      # snapshot host name; pick one and never change it

[backup]
paths = ['C:\', 'D:\Shares\Data']
vss = "required"                 # required | preferred | off
vss-writers = "strict"           # strict | lenient | ["SqlServerWriter", ...]
max-runtime = "6h"
no-start-after = "04:00-07:00"   # the prune window; see Maintenance

[exclude]
presets = ["windows-system", "user-caches", "onedrive", "pst", "sql-data"]
globs = ['D:\Shares\Data\Temp\**']
if-present = [".nobackup"]
larger-than = "50GiB"

[[hook]]                         # SQL Server hosts only
name = "sql-copy-only"
when = "before-snapshot"
command = ['C:\Program Files\PowerShell\7\pwsh.exe', '-NoProfile', '-NonInteractive',
           '-File', 'C:\ProgramData\hodd\hooks\sql-backup.ps1',
           '-Instance', '.', '-Stage', 'D:\Shares\Data\HoddStage\sql']
timeout = "1h"
on-failure = "abort"
manifest = true

[status]
file = 'C:\ProgramData\hodd\status.json'
event-log = true
```

Configure the target path of a symlink, junction or volume mount. If the link itself
is a backup path, `vss = "required"` rejects the whole run during discovery (exit 22).
With `preferred`, discovery fails for the whole set and hodd reads all roots live.
On live reads (`off` or fallback), the walker records an error for the link root
and continues with the other roots.

A user glob may not end in a
path separator: to exclude a directory and everything under it, write the TOML string
`'D:\Shares\Data\Temp'`, without the final backslash of `'D:\Shares\Data\Temp\'`. Glob wildcards
count encoded bytes, not characters. A Windows filename holding a lone surrogate keeps
its WTF-8 bytes during matching. `larger-than` excludes files strictly larger than the
limit, so `larger-than = 0` excludes every non-empty file below a backup path. Excludes
apply below the configured backup paths, never to a path itself. Each excluded entry is
a line in the run log, and the status warnings count them per kind (glob, `if-present`,
`larger-than`) with a few sample paths.

Leaving one of these keys out is the same as setting its default:

| Key | Default |
|---|---|
| `repository.password-format` | `"dpapi"` |
| `repository.options.timeout` | `"10m"` |
| `repository.options.retry` | `"5"` |
| `backup.vss` | `"required"` |
| `backup.vss-writers` | `"strict"` |
| `backup.max-runtime` | `"6h"` |
| `backup.cleanup-budget` | `"15m"` |
| `backup.vss-cleanup-timeout` | `"5m"` |
| `hook.timeout` | `"1h"` |
| `hook.on-failure` | `"abort"` |
| `hook.manifest` | `false` |
| `status.event-log` | `false` |

A backup still running `cleanup-budget` before the end of `max-runtime` is stopped, to
leave time for cleanup. `vss-cleanup-timeout` limits the wait for the shadow copy's
release. The options are for a REST repository and are written as strings: `timeout` limits
one request including its body, and `retry` counts the repeats after a failed one. A third,
`http-connect-timeout`, limits name resolution and connecting separately, and by default
only `timeout` does. Without `repository.host` hodd uses the machine's name in lower case.
Without `backup.state-dir` the state files go in the config file's directory, and without
`status.file` the status goes to `status.json` in the state directory. There is no
maintenance window, size limit, exclude or extra tag unless you set one.

If uploads repeatedly fail with HTTP 500, check the free space and quota on
rest-server. It can report a full quota during an upload as 500, which hodd
retries. Hodd stops retrying on 507 (insufficient storage) or 400 (bad request).
A 400 can mean the uploaded bytes failed the server's integrity check. Check
the server log for the cause.

During VSS creation, `vss-writers = "strict"` rejects the snapshot set if
any writer fails or its status cannot be collected. A list requires the named
writers (by name or class GUID) and tolerates failures of other writers.
An incomplete status check cannot satisfy required writers, even if they
appeared healthy before the check stopped. `"lenient"` records such findings
and allows creation to continue. If creation fails, `vss = "preferred"`
can fall back to live reads for every root. Use `"required"` to prevent that.

With `vss = "off"`, hodd attempts to read live files even when another process
has them open. On Windows the worker tries to enable
[`SeBackupPrivilege`](https://learn.microsoft.com/en-us/windows/win32/secauthz/privilege-constants)
and opens files with [backup intent](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntcreatefile).
Microsoft documents how these affect ACL checks. It gives no general guarantee
that they override [sharing restrictions](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew).
In the Windows Server 2022 test with share mode zero, an ordinary reader
failed in both cases. The worker read the entire file while the other handle
was read-only. A read/write handle blocked the worker (sharing violation 32).
An exclusive [byte-range lock](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex)
blocks a live read of the locked bytes. Hodd counts either failure in
`summary.error_count` and reports `partial` (exit 3). Use `vss = "required"`
when you need a consistent point-in-time view.

Windows Data Deduplication and Windows Overlay Filter (WOF) are expected to
preserve file contents when they change how a file is stored. Hodd can reuse
matching parent content across that change. If a file has a visible Dedup or
WOF tag and a read returns more or fewer bytes than its reported logical size,
hodd counts a file error even for a live read. Test a restore on the actual
volume to check the installed filter.

The SQL hook writes `COPY_ONLY` backups to `-Stage` before the snapshot. Its coverage set
is every user database in any state, excluding database snapshots and the four system
databases, as found when the hook starts; `-Databases` replaces that set (each name must
exist) and `-Exclude` leaves databases out deliberately. It backs up every covered database
it can, then fails without writing a manifest if any covered database is offline, restoring,
missing, denied or otherwise has no verified `.bak` this run. It fails before any backup if
the selected names collide as Windows file names or are reserved device names. System
databases and database snapshots cannot be selected. SYSTEM needs no sysadmin: its login
needs `CREATE DATABASE` in `master`, which `CREATE ANY DATABASE` grants (`RESTORE
VERIFYONLY` requires it, and without it offline databases are invisible to the hook), and
`BACKUP DATABASE` in each covered database, which `db_backupoperator` grants. The SQL Server service account must be able to write to the stage folder. Keep the stage under a configured backup root
and make sure the backup excludes and size limit allow its artifacts.

Monitor free space in the stage. The last verified `<database>.bak` stays even
after a database is dropped or renamed. Each interruption or lost connection
can also leave a full-sized `*.bak.partial` per affected database. The hook
never sweeps older partials because SQL Server can keep writing after it exits.
Before removing leftovers, stop new runs and have the database administrator
confirm the corresponding backups and verification have ended.

With `manifest = true`, hodd requires a valid manifest within the run's artifact report
budget and checks its listed artifacts in the committed snapshot. If the hook or manifest
fails under
`on-failure = "warn"`, the backup can still commit, but it reports `partial`,
skips `after-success` hooks, and does not advance `status --max-age` freshness. Such a
snapshot carries the tag `hodd-manifest-failed`. A snapshot whose run had artifacts
to check carries `hodd-artifact-checks`, and its summary counts them in `expected_files` and
those not in the snapshot in `expected_files_missing`. If that run ended before reporting the
checks, the next run judges the snapshot by these counts. A snapshot from an older hodd has no
counts and is recorded as `partial`.

Hodd confirms that each listed file is in the snapshot as a regular file with the listed path
and size. It does not read the file back from the server. It does not check that the file is
the right one either, so a hook that lists yesterday's
dump gets a `complete` backup. A manifest hook of your own must therefore:

- Write each dump to a new file with `HODD_RUN_ID` in its name, check that the dump command
  succeeded, verify the dump if you can, and only then rename it to the name it lists.
- If it collects a dump that another job made, have proof from that job that this is the
  successful dump it means to collect.
- Exit nonzero if any dump is missing or failed.
- Leave the listed files unchanged until the snapshot is taken, or with live reads until the
  backup has ended.

If hodd cannot look a file up after the backup, for example because the server stopped
answering, the backup is `partial` and the error says that the file could not be verified. An
error that says `missing from the snapshot` means that the file is not there.

A run that committed but ended before its result was known has a null `quality` in its
status. The next run looks up the snapshot it recorded and judges it `complete` or
`partial`. If that snapshot is gone, the run stays without a quality.
If the worker ended before it could report what it had read, `summary` in the status holds
only zeros and `artifacts` is empty. The error in the status says that the worker sent no report
or was stopped.
The next run looks up any other unfinished run on the same backup host, by its `hodd-run`
tag. If the listing
is incomplete, several snapshots carry the tag, or only copies rewritten by restic
(`tag`, `rewrite`, `repair snapshots`) are left, the run stays under `unresolved_runs`:
those commands drop hodd's error counts, so a copy cannot show whether the backup was
complete. After an inconclusive lookup the run leaves that list once there is a newer
commit. If console close interrupted this step, the next lookup can finish it using the
journal, even on a dry run. The run that closes it warns once. The next backups still look
the latest such runs up again, in case the repository can answer after all. For the same reason
`hodd snapshots` prints `errors=?` for such a copy. A
backup builds only on the exact snapshot the journal recorded, so after such a rewrite the
next backup may read every file again.
If a complete listing holds no snapshot with the tag, the run is recorded as not committed.
Later backups look the latest such runs up again, since an upload can finish after its run
ended. A snapshot forgotten before that listing can also look like a run that
never committed. Keep unfinished runs' snapshots and tags intact. Anyone with
the repository key and write access can put a run tag on another snapshot.
If that is the only matching snapshot left, hodd can accept it as the run's
result and reuse it as a parent.

Every hodd snapshot also carries `hodd` and `hodd-run=<run_id>`; `[backup] tags` adds
your own, and config validation refuses `hodd-manifest-failed`, `hodd-artifact-checks`
and any `hodd-run=` tag there. hodd itself sets `hodd-unrepaired-trees` on a snapshot with
trees it could not repair; listed in `[backup] tags` it is ignored, and `check-config` warns.

## Set up

Keep upload verification enabled on rest-server. Concurrent uploads to the same
name can race even in append-only mode. With verification enabled, both uploads
must match the hash in the name.

A proxy in front of rest-server must pass its status codes through, and answer an
upload with 200 only once rest-server has. Hodd takes no other status as success.

On a shared rest-server, enable authentication and run with `--append-only`
and `--private-repos`. Give each backup host its own HTTP user and unique
repository password. The first URL path component must match the HTTP user
(`db` for `/db/`). Different paths alone let other clients read and add
repository files. The examples omit HTTP credentials. For Basic authentication
add these two keys under `[repository]`, then store the password with
`hodd password set --http`:

```toml
http-user = "db"
http-password-file = 'C:\ProgramData\hodd\http-password.dpapi'
```

`password-format` applies to both password files. Credentials in the URL
(`rest:https://db:HTTP_PASSWORD@nas.example.ts.net:8000/db/`) still work, but the
password is then plain text in the config, and `check-config` warns about it. To move it
out, first remove `db:HTTP_PASSWORD@` from the URL and add the two keys, since hodd refuses
a config with both, then store the password with percent-encoding decoded. Backups fail
until it is stored. A password with surrounding whitespace, a leading BOM or a line break
cannot be stored this way: change it first. A hodd from before these keys refuses to back
up with them, and its `snapshots` ignores them.

Elevated pwsh:

```powershell
$h = 'C:\Program Files\hodd\hodd.exe'; $c = 'C:\ProgramData\hodd\hodd.toml'

& $h password set --config $c       # prompts; writes the DPAPI password file
& $h init --config $c               # creates the repository, once per server
& $h check-config --config $c       # config, host, roots, password, compiled excludes
& $h check-config --config $c --json   # every effective value and the state paths
& $h check-config --config $c --test-path 'C:\some\path'   # is this path excluded?
& $h vss-test --config $c           # create and abort a shadow copy, list VSS writers
& $h backup --config $c --dry-run   # run without committing a backup
& $h backup --config $c
```

`vss-test` exits 22 if the shadow set fails or a backup path lies below a partly downloaded
cloud folder. In the latter case `backup` can read live files with `preferred` or finish
partial with exit 3 under `required`.

`backup --dry-run` reads and chunks the backup data without writing it to the
repository. It skips the checks against a committed snapshot. Configured
`before-snapshot` and `always-after` hooks still execute normally, and on Windows
the run creates real VSS shadow copies with the configured writer coordination
when VSS is enabled. The SQL hook takes real `COPY_ONLY` backups and updates the
stage. A dry run updates `status.json` as the latest run and can bind an unbound
local journal to the repository.

Repository write verification is on when the stored repository config omits
`extra_verify`: before publishing, hodd decrypts the prepared data, decompresses it when
applicable, and checks it matches the original bytes.

Keep a copy of the repository password off the server. Without it the backups cannot be
read. `password set` reads one line. It refuses an empty password, surrounding whitespace
and a leading UTF-8 BOM, so the password you typed is the one hodd uses.
To restore with restic, put that exact password in a UTF-8 file and pass it with
`--password-file`, and protect the HTTP password there too. On Windows, create the password file's directory and the status file's directory beforehand if a file hodd
writes there must survive a crash right after it is written: hodd creates a missing
directory but cannot make that creation durable. The same limit applies to the
state directory and to local repository directories, including pack shards.
The Windows file guarantee assumes a durable directory tree on NTFS. It does
not extend to another writer's existing files, mapped drives or shares.

## Schedule

Elevated pwsh:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File ps\register-task.ps1 -At 20:00
```

This registers a daily task running as SYSTEM, plus hodd's event log source. Re-run it
after raising `max-runtime`; until then, backups refuse to start. Pick a start time whose
allowance ends before `no-start-after`. Use `hodd check-config --task-time-limit` to
see the allowance in minutes, including hodd's margin.

## Check

```powershell
& $h status --config $c                  # report only: exits 0 whatever the last run did
& $h status --config $c --max-age 24h    # check the recorded backup age against 24h
& $h snapshots --config $c
```

`--max-age` measures the age of the last complete backup recorded in the status file,
even if a later attempt failed. It exits 0 when that record is within the limit and 30
(stale) when the record is absent or older. A missing, unreadable or invalid status file,
a config error affecting status, or a future success time yields exit 1.

When a backup gets a complete snapshot listing, hodd checks the newest complete backups in
its journal against it. If the last one was forgotten, the run warns, and the status names
the newest one it finds. Until such a run, `status` still counts a backup that was
forgotten. A copy rewritten by restic does not count as the original.

`status` uses the config to locate the status file and works offline. The
`repository_id` in JSON identifies the journal binding for the recorded history.
The configured repository's identity is unverified by `status`. If the repository
setting changes while the status location stays the same, a recent success from the
old repository can still yield exit 0, even after a backup fails the binding check.
`snapshots` reads the repository and password settings and lists snapshots
with caching disabled. `password set` reads the password settings and checks the files
against the state layout. These commands still require valid TOML and a supported config
version, and can run while unrelated backup settings are under repair.

### Exit codes

The scheduled task's last result is hodd's exit code. Invalid command-line arguments exit
2 before any of these. `hodd check-config --json` exports the names and codes as
`exit_codes`.

| Code | Name | Meaning |
|---|---|---|
| 0 | `ok` | Complete backup, or a successful command; `status --max-age`: recorded success within the age limit |
| 1 | `fatal` | Failed, nothing committed (or `commit` is `unknown`); any command error |
| 3 | `partial` | Source errors, unrepaired trees, a failed required manifest hook or failed artifact checks; the repository lock was lost, or could not be confirmed after the commit; or the worker ended after the commit without its result (`quality` in status is then null) |
| 10 | `repository_missing` | The repository config is missing (its HEAD ended in HTTP 404, or a local repository has no `config`) |
| 11 | `locked` | Another hodd run holds this state directory's run lock |
| 12 | `wrong_password` | No key matches the password |
| 20 | `timeout` | `max-runtime` cut the run; `commit` in status says whether a snapshot landed |
| 21 | `hook_abort` | A hook with `on-failure = "abort"` failed |
| 22 | `vss_failed` | Required VSS failed for `backup` or `image`, or `vss-test` could not use the set |
| 23 | `maintenance_window` | The run could reach `no-start-after` within its allowance (reported by `check-config --task-time-limit`), or the system time zone could not be determined (checked after the run lock) |
| 24 | `repository_locked` | Another process holds an exclusive lock in the repository, such as restic's `prune` or `check`, or left one behind. Nothing was backed up |
| 30 | `stale` | `status --max-age`: no complete backup recorded, or the last one is too old |
| 130 | `interrupted` | Ctrl-C, console close, SIGINT or SIGTERM |

When Task Scheduler stops a run at its time limit, it sends a console close.
If the worker dies before the supervisor sees the close, hodd can record exit 1
for the missing worker report. If the supervisor sees the interrupt first, it
can record 130.

A run refused before the journal admits it (11, 23, a run directory that already exists,
a journal written by a newer hodd in a format this one does not know) leaves the previous
`status.json` in place. When `event-log` is enabled, hodd still
records such a refusal as an event with its exit code and reason, as it does for every
refusal after the configuration loads. A configuration that does not load goes to stderr
only, since the event-log setting is not known yet. Every other backup publishes one event and gives after hooks its result as
`HODD_RESULT`; both are fixed by how the backup settled, before status is written, so a
status write that fails after the hooks ran exits 1 with the event 1002 while the hooks saw
`ok`. A repeated Ctrl-C, Ctrl-Break, SIGINT or SIGTERM ends the process at once with 130. It
abandons cleanup and whatever was not yet published, usually the status and the event. After a
console close hodd ignores Ctrl-C and Ctrl-Break, so that the status still gets written in the few seconds
that Windows leaves it. Logoff and shutdown use the same grace period
if Windows delivers the notification. A session ending without that
notification, or a forced stop, can leave the previous status in place.

| `HODD_RESULT` | Event | Exits |
|---|---|---|
| `ok` | 1000 | 0 |
| `partial` | 1001 | 3 |
| `failed` | 1002 | 1, 10, 12, 21, 22, 24 |
| `timeout` | 1003 | 20 |
| `interrupted` | 1002 | 130 |

A backup whose outcome cannot be written to the run journal keeps its exit code, 0 for a
complete one, and the status and the event list the failure under `errors`. If a second try
succeeds, it is only a warning. After a console close the second try comes after the status, so
the failure stays under `errors` even if that try succeeds. Check the disk that holds the state directory. If the journal
then still shows the run as unfinished, the next backup looks it up in the repository. It
records it as `partial`, as not committed if its snapshot was forgotten, or leaves it
unresolved. If the journal stays unwritable, the next backup exits 1.

Details of each run go to the configured status file (`status.json` by default) and, when
`event-log` is enabled, the Windows event log named by `event_log.log` in
`check-config --json`. An event too large for the log keeps the earliest diagnostic
samples and says how many it omitted. Events can contain host labels, artifact paths,
and sampled source paths, including user profile paths. Windows event log permissions
can allow more accounts to read these details than the permissions on
`C:\ProgramData\hodd` allow. Each run's full log,
every file error included, is `<state-dir>\runs\<run_id>\hodd.log` (UTC timestamps,
the run id on every line); only the newest run directories are kept. When hodd creates a
run log, `status.json` gives its path in `log` (`null` when the log could not be created,
in which case the details are on stderr). If a log stops accepting writes, hodd drops lines
rather than stall the backup. Each log reports its dropped lines when it can, and the
status warnings report known losses and say when worker output may be missing or lines were
not confirmed as written, up to the time status is built. If the worker is stopped, the status keeps the warning counts it last
sent and says that they can be too low. A run refused before its run log opens (lock held, `no-start-after`,
a config that does not load) logs to stderr; the first two also send the refusal event
described above when `event-log` is enabled.
`-v` adds hodd's debug lines, `-vv` its trace lines.

## Restore

With stock restic, from any machine that can reach the repository:

```bash
export RESTIC_REPOSITORY=rest:https://nas.example.ts.net:8000/db/
export RESTIC_PASSWORD_FILE=~/db.pw
# With HTTP credentials; restic ignores both if the URL holds a user name or password.
export RESTIC_REST_USERNAME=db
read -rs RESTIC_REST_PASSWORD && export RESTIC_REST_PASSWORD
restic snapshots
restic ls latest
restic restore latest --target /restore --include '/C/Users/x/Documents'
```

**Restore into a fresh, empty directory on an isolated system.** Inspect the
result before copying selected files back. With restic 0.20.0, observe these
precautions:

- If a directory contains names that differ only in case, such as `A` and `a`,
  restore to a case-sensitive destination. On ordinary Windows directories
  both names refer to the same path and you may lose one file. Hodd does
  not record which Windows directories had case sensitivity enabled. Check
  the original settings if available, even when no names collide.
- Avoid `--delete`. A full restore of `C:\Users` to `C:\` puts the snapshot's
  `/C/Users` under `C:\C\Users`. Restic can delete everything else on the
  drive as extra. Even in a smaller target, restic can skip an out-of-order
  entry in a damaged or hostile tree and delete the corresponding live file.
  Even a complete backup can omit excluded names. A directory in the snapshot
  gives no assurance that it lists every child on disk.
- Check empty files against the cloud provider before replacing anything.
  Hodd records a cloud placeholder, or a file under a reparse tag it cannot
  read, as an empty file. Restoring over the live file could truncate it.
  Such entries, and directories recorded empty without being read, carry
  `hodd.content_not_captured` in the snapshot, except in snapshots from older
  versions. Restic then warns about an unrecognized generic attribute of that
  name and suggests an upgrade. No upgrade helps, and the warning can come after
  a file was overwritten. The backup's run log lists the entries. Older versions
  could also record fully downloaded cloud files as empty files, and cloud
  folders as empty directories with everything beneath them missing.
- Restic removes extended attributes that the snapshot does not list. On Linux,
  older versions of hodd recorded none, so a privileged restore of such a
  snapshot over live files can strip ACLs and file capabilities even when file
  contents match. Reapply security metadata from a trusted source.
- Restic restores owners by numeric id. With `--ownership-by-name` it uses the
  recorded names, and the ids where a snapshot has no name: older versions of
  hodd recorded none, and a run warns about names it could not record. One backup waits
  about a minute in total for name lookups, so a directory service that hangs costs names, not
  the backup. The first tenth of a second of each lookup that gets an answer does not count,
  even if the answer is that there is no such account, so a host with many owners can wait
  longer. When a slow service uses up the time, the owners left without a name can differ from
  one backup to the next.
- Restoring as an ordinary user can lose extended attributes without a message, and restic
  still reports success. Only root can set file capabilities, SELinux labels and other `security.*` or `trusted.*`
  attributes. At the first attribute the system refuses, restic skips the rest of that
  file's list, ACLs included. Hodd lists the privileged ones last, so only those are lost,
  but in snapshots from other versions or tools they can come first. Pass
  `--exclude-xattr 'security.*'` and, if needed, `--exclude-xattr 'trusted.*'` to keep the
  others, or restore as root to get all of them. Root in a container can lack the rights
  for that, so check the restored files there.
- A warning that names `hodd.extended_attributes` means that restic cannot
  restore some extended attributes as they were: a name is not UTF-8, a Windows
  attribute has flags, or hodd could not read them all. The backup's run log
  names them, and the snapshot holds what hodd read.
- Check parent directories too. For a backup root of `C:\Data\Shares`, the
  snapshot also holds `C` and `Data`, and a restore of the whole snapshot sets
  their metadata. `Data` has its own permissions, attributes and times. `C` has
  the times of the drive only, since a folder with a drive's attributes would be hidden.
  On Linux, root in a user namespace cannot restore parents whose owner is not mapped there.
  Restore the subtree (`<id>:/path`) instead.
- Some parents have made-up metadata, with mode 0755, the backup user as owner on
  Linux, and no times: all parents in snapshots from older hodd versions, and in newer ones those from the
  first link, unread drive or unreadable directory downwards. The run log names where
  that starts. Restoring them can reset an existing directory. In
  `restic cat tree`, a parent with an `inode` was read from a real directory. One without
  it was made up, or in rare cases has an id that hodd records as zero.
- On Windows, snapshots from older hodd versions and from stock restic can lack the marks that
  tell inherited permissions from explicit ones and protected folders from others. It
  happens to objects whose permissions were set without automatic inheritance, often in
  user profiles and IIS folders. Restored elsewhere, such an object also gets the permissions its new
  parent passes on, which can give more accounts access. A restored
  parent can pass on permissions too, so an empty destination is no protection. Restore to a place others cannot
  reach, and check the permissions (`Get-Acl`) before giving access or moving the files. A run warns where
  hodd's read of the marks failed or did not fit the rest of the permissions. It cannot tell when Windows
  itself reports none or when it derived them from a different parent.
  Hodd takes audit permissions from the full descriptor. Check them with
  `Get-Acl -Audit` too, especially on folders with older permissions.
- Even with `--overwrite never`, a restored hard link could point to an
  existing file and change its metadata. On Windows, restoring a symlink's
  creation time could change the target's creation time. Keep live targets
  out of reach of the restore process.
- A snapshot does not say whether a Windows link was a junction or a directory
  symlink, and restic recreates both as symlinks. SMB clients follow symlinks
  themselves and can refuse to, so recreate junctions inside shares by hand.
  A link keeps the target Windows follows, which can differ from the one
  Explorer or `dir` displays. The permissions of the link itself are not in the
  snapshot, as with stock restic.
- After a failed restore, retry in a new directory or rerun in the staging
  directory with `--overwrite always --verify` to compare contents and verify
  restored files. A partial file can have the expected size and modification
  time, causing `--overwrite if-changed` to skip it.

Use `restic dump` tar output only for extraction where link identity and
special files do not matter. Hard links become separate files. Special files
at the top level can become empty regular files and nested ones can disappear.

## Bootable Linux recovery ISO

On Linux, run `sudo hodd iso --output /mnt/backup/server.iso` for a standalone
recovery system and full file backup on one disc image. This uses ReaR and
xorriso independently of the restic repository. Read the
[Linux recovery guide](docs/linux-iso.md) before capture and test recovery on
an isolated machine.

## Bootable Windows image

For a standalone copy of the Windows OS volume, run
`hodd image --output 'E:\Images\server.vhdx'` in an elevated console.
When space is tight, use `hodd image capture` to write a WIM directly to a
share and `hodd image build` on a Windows helper to assemble the UEFI disk.
Capture requires VSS and skips OneDrive folders under standard user profiles, PST and
OST files. Use `--exclude` for other locations. The disk stays outside the
restic repository. See the [image guide](docs/image.md) for requirements,
exclusions and an isolated boot test.

## Maintenance

On the Linux NAS, use [hodd maintenance](docs/maintenance.md) for integrity checks,
snapshot retention and pruning. Preview the policy before enabling the systemd timer.
Keep the repository password and delete access on the NAS. The Windows clients can
continue to use an append-only rest-server.

A backup holds a shared restic lock in the repository from before it reads the snapshots until
its last write. Restic's `check`, `forget` and `prune` refuse to run beside it, however old it
is, and a backup refuses to start beside an exclusive lock (exit 24). A dry run takes no lock.
After the last write, hodd checks that the lock was there all along. If it was removed, or that
cannot be found out, the backup is `partial` even if everything was stored, since a prune may have
deleted data it needs.

A host that lost power during a backup leaves its lock behind. Hodd never removes a lock of another run.
It warns about an old one of the same host, and maintenance fails until someone removes it.
[Restic reports a repository lock](docs/maintenance.md#restic-reports-a-repository-lock) says what
to make sure of first: removing the lock of a host that is only asleep can cost data.

The lock does not replace the window. Prune only with rest-server stopped, which also ends uploads
that the server had received from a client that is gone. A backup still running then makes maintenance fail, and
loses its server. With `no-start-after` configured, hodd refuses to
start when the allowance reported by `check-config --task-time-limit` would reach the
window. The sample maintenance unit has a time limit to fit the window.
Adjust both together. Set the window in each backup host's local time. Convert the NAS timer
schedule for each host, including seasonal clock changes. Work in flight when `max-runtime` expires
can outlast the allowance.
`restic check` verifies the repository.

## Upgrade

Try one server for a few days first. Servers and the NAS can be upgraded in either order.

### Before replacing hodd

For Windows, run `gh workflow run windows.yml --ref BRANCH` with the branch at the chosen
commit. Verify the run's commit and take `hodd.exe` from that run only if it passed.
For the NAS and Linux hosts, run `brokkr build hodd --release` on Linux in a clean checkout
of that commit. Use the file at the printed path. Brokkr stamps it with a digest of selected
working-tree files.

If upgrading from a version without `http-user` in `[repository]`, check these first:

- For SQL Server, use a green Windows run started with `-f sql=true` and check that the SQL
  job passed. The default run skips it.
- Pipe only one line to `password set`. It rejects extra data buffered after the newline.
- Check proxies that return HTTP 503. Hodd now honours `Retry-After` waits up to an hour per
  attempt, which can exhaust `max-runtime`.
- Check proxies that change the status of successful uploads. Hodd now fails a backup whose
  upload is answered with a success status other than 200, such as 201 or 202. The upload,
  even of the snapshot, may still have been stored, so list the snapshots before repeating
  the backup.
- If restic's `tag`, `rewrite` or `repair snapshots` replaced snapshots of a server, take one
  complete backup with the old hodd after that, and leave its snapshot as it is. The new one
  does not build on a rewritten snapshot. If no older complete one is left untouched either, it
  reads every file again, on each run until one is complete.
- Look for servers with OneDrive or Azure File Sync folders in or above a backup path. Signs
  are `cloud placeholder (not hydrated)` in the last run log, exit code 22, or `vss` showing
  `fallback` in the status. Hodd now reads local files in fully populated folders, so the
  first run can read and upload far more than before. **A partly populated folder inside
  a backup tree is recorded empty**, even if it contains local files that have never
  synced. The log names the folder once. Download the entire tree or keep unsynced
  work outside it, then verify a restore. Check the excludes, and raise
  `max-runtime` if needed and register the task again. If a folder above a backup path is only
  partly downloaded, `vss = "preferred"` keeps reading live files, with `vss` showing
  `fallback`. With `vss = "required"`, that path fails with "shadow ancestor is not a directory
  that can be passed through", and the backup is partial on every run. `vss = "preferred"` or
  `"off"` avoids that, without a point-in-time view.

### On the NAS

Suspend the maintenance timer. Wait for maintenance to finish, save the old executable
and install the new Linux build. Outside backup hours, follow
[Before the first timer run after an upgrade](docs/maintenance.md#before-the-first-timer-run-after-an-upgrade).
Restart the timer only after the timed preview passes.

With `--apply`, every run reads the whole repository while rest-server is stopped.
Use restic 0.20.0. Installed units are not replaced. Even a preview fails if a repository
directory is missing or there is data but no snapshot. Later repositories in the unit
are then skipped. See
[Missing directories and missing snapshots](docs/maintenance.md#missing-directories-and-missing-snapshots).

### On each backup host

Wait for backups to finish. A running backup can fail if its executable changes.
Keep the old executable and its Windows `ps` directory together. Replace the executable
and on Windows the whole `ps` directory. Run `check-config`. Register the task again
only if you raised `max-runtime`.

Check the first backup's exit code and review `vss`, `parent_id`, `warnings` and
`unresolved_runs` in `status.json`. A null `parent_id` means no earlier snapshot was used.
For a volume mounted in a folder below a backup path, check with `restic ls` that the
first snapshot contains files inside that folder. A skipped mount can leave only a
warning ("recorded as a link; target contents not read") even on a complete backup.

The first backup uploads every directory's metadata once more. Unchanged files are not read
again, unless one of the cases above applies. Do not upgrade all servers in one night if the
link is slow. `restic diff` across the upgrade can list nearly everything as changed.

From this version on, a backup locks the repository, so the account hodd uses must be able to
create and delete files under `locks/`. Rest-server allows both even with `--append-only`. Hosts not
upgraded yet take no lock: until the last one is, confirm before maintenance that none of
them still runs a backup.

An upgrade keeps the state directory. The run journal in it, `runs.jsonl`, names a format
version only if the format changed. A hodd that does not know that version refuses to back
up, with exit 1, and leaves the journal and `status.json` as they are.

`status.json` names its version too. If you go back to an older hodd that does not know the
version, its `status`, with or without `--max-age`, exits 1 until one of its own backups
writes the file again. A backup refused because of the journal does not.

### Monitoring

In monitoring, alert on the exit code or the event id, and on `status --max-age`. These have
changed:

- After a snapshot is written, a timeout or interrupt can still leave a `complete` backup
  that advances `last_success`, even with exit 20 or 130. A later repository check can
  change a recent run from `not` to `committed`.
- If you match log text for damaged blobs, include `C013` for decoding failures.
- `quality` can be null with exit code 3, where it was `partial`.
- `last_success` can move back to an older backup, or become null, when the newest one is no
  longer in the repository. `status --max-age` can then exit 30 without a failed backup.
- Check expected Windows volume mounts separately. A mount removed or replaced between
  planning and the snapshot no longer triggers a warning just for that change.
- Watch `unresolved_runs`. Even a partial backup can clear an undecided run from the list
  with just one warning.
- `warnings` is filled more often, for example by files with alternate data streams.
- `writer_findings` now also names VSS writers that Windows shows as unhealthy after the
  backup was written. That does not change the exit code. `hodd status` now shows this list.
  If a status query fails partway through, failures already read are still reported.
  The incomplete check counts as unavailable under the selected writer policy during
  creation. The report keeps the first 256 rows of `writers` and 256 `writer_findings`
  across phases, with up to 4096 bytes per name or finding. A warning counts omitted rows.
- A server that is shut down during the first seconds of a backup now usually reports that run,
  with exit code 130 and event 1002, where the previous status used to stay. A second Ctrl-C
  also exits 130 on Windows.
- If the repository, a backup path or a password file does not answer before the backup
  starts, the run now gives up when its time is over, with exit code 20. It could hang until
  the task's time limit. The same goes for the check of a hook's manifest, and for starting
  the worker or a hook: the start of a hook counts toward its `timeout`, so an always-after
  hook on a share that does not answer no longer keeps the status from being written.
- Exit code 24 is new: the repository is locked exclusively. A backup that finds its own lock
  gone is partial. If a host dies during a backup, a later run finds that backup partial at
  most, even if its snapshot is there.
- Maintenance can fail because a host left its lock behind. The next backups of that host warn about it.
- `hodd snapshots` prints `errors=?` for snapshots that restic rewrote or made.
- `hodd maintenance` reports its retention decisions on stderr. Restic's table is gone.

### Going back

Leave the new hodd on the NAS. It works with old hosts. To downgrade the NAS, first remove
`--apply` from the units and reload systemd. The old policy can delete the last complete
backup when partial backups take its place.

Restore the old executable and its matching Windows scripts on each host. The config must omit
`http-user` and `http-password-file`, which the old one refuses. Adopt them only when you are
sure to stay. The old build ignores the mark that a snapshot is gone. Until it makes a new
complete backup, `last_success` and `status --max-age` can count a deleted backup again.
Check `last_success` against the listing from `hodd snapshots` until then.
The old hodd skips committed runs with null quality and can count a rewritten snapshot as
complete when resolving an open run. It uploads the directory metadata once more. It can
list a run under `unresolved_runs` again that the new one had closed. Its
snapshots again lack local cloud files, and on Linux owner names and extended attributes.
Backup paths in cloud folders fail again with `vss = "required"`.

## Testing on Windows

For a first live trial, follow the [Windows deployment and test checklist](docs/windows-pilot.md).
It verifies a small restore before backing up real shares.

Run `gh workflow run windows.yml` to start the Windows tests. The Windows end-to-end job backs up to an append-only
rest-server, checks the repository data with stock restic, and restores a fixture with
long Unicode paths, links and NTFS metadata. It runs the full smoke sequence
under PowerShell 7.2. Start it by hand with `-f sql=true` to also install SQL Server
2022 Express on a disposable runner. That job tests SqlServerWriter by name
and class, attaches the restored VSS data and log files, runs the native
`COPY_ONLY` hook as SYSTEM, checks log replay across both backups and restores
the hook's backup for `DBCC CHECKDB`. The workflow pins `windows-2022`
to keep the Windows Server version stable across runner label migrations.
The console tests require a classic console window. They exercise Ctrl-C
and close without ending a user session. The time limits bound hodd's
waits. Windows can still take longer to finish cancelling a blocked call
on a disconnected share.
Download `hodd-x86_64-pc-windows-msvc` and `windows-logs` from the run. The SQL
job publishes `windows-sql-logs`.

On a real server, use elevated PowerShell 7.2 or later. The default run checks
the config as your account and as SYSTEM. The SYSTEM check decrypts the password file
and reads snapshots from the repository with caching disabled. The script prints the
diagnostic zip path. The archive can contain production status, hodd events from the
24 hours before the smoke run through collection, and VSS events from the run. Review
it for sensitive details such as host labels and user profile paths before attaching
it to a ticket.

```powershell
.\ps\server-smoke.ps1 -Exe $h -Config $c
```

Use `-StartAt` and `-Through` to opt into a range of steps. The order is
`CheckConfig`, `CheckSystem`, `VssTest`, `DryRun`, `SmallBackup`, `FullBackup`,
`Restore`. The script stops at the first failure unless you pass
`-ContinueOnFailure`. Run VSS off-hours when possible since writers briefly
freeze I/O.

Use `-FixtureOnly` to back up a temporary fixture and restore that exact snapshot
with stock restic. The script compares file contents, owner, group and DACL.
It leaves SACLs, attributes, timestamps and extended attributes to the Windows
end-to-end fixtures. With a custom `-TestFolder` the owner and group may already
match the restoring account's defaults. Use the built-in probe to distinguish
restored values from defaults. This mode runs only `SmallBackup` and `Restore`. The inclusive range
`-StartAt SmallBackup -Through Restore` also runs a **full backup of the configured roots**.

```powershell
.\ps\server-smoke.ps1 -Exe $h -Config $c -FixtureOnly `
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
repository must be a dedicated one. Deny the test account write access to
production on the server. The script also refuses an output where the two configs'
files would be in each other's way, such as in production's cache or run directories, also
through links, junctions or short names that exist at that time. For that it resolves the
state, status, password and config paths and local repositories of both configs, so the drives
they are on must be present and the account must be able to look them up. A local directory and
a share exporting it are not recognized as the same place. Use separate storage even
when a mapped drive, volume mount or second share gives it a different path.
If the test server needs an HTTP login, pass `-TestHttpUser` and `-TestHttpPasswordFile`,
a file with the password on a single line. The script and `derive-test-config` refuse a
login in the test URL, which process listings would show. The production login and any
`RESTIC_REST_USERNAME` and `RESTIC_REST_PASSWORD` in the session stay away from the test
server. DryRun and FullBackup add the smoke scratch files and
the test password files to the excludes. SmallBackup replaces the roots with the fixture,
drops the production excludes and requires VSS. Scripts read config facts and state paths
from `hodd check-config --json`, never from the TOML or the human report. The small
backup creates a fixture in the scratch directory by default. Keep
both password files outside a custom `-TestFolder`. The script rejects a password
file inside the fixture before backup so that every fixture file can be compared.
To resume at Restore in a later invocation, use a
persistent `-TestFolder` for the backup and restore, and pass its snapshot ID with
`-Snapshot`. Successful runs retain the diagnostic zip under the printed private
run directory. Failed runs also retain their scratch files for diagnosis.

## Acknowledgements

- [restic](https://restic.net/) defines the repository format hodd writes, and restic and
  [rest-server](https://github.com/restic/rest-server) do everything hodd does not.
- `crates/hodd-repo` is a hard fork of [rustic](https://github.com/rustic-rs)'s
  `rustic_core` and `rustic_backend`, with `rustic_cdc`'s Rabin chunker in-tree. Its
  README records its provenance and describes the current crate.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
`crates/hodd-repo` keeps rustic's licences in its own directory.
