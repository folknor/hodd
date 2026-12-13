# Hunt: windows-scripts

Scope: `hooks/sql-backup.ps1`, `ps/register-task.ps1`, `ps/server-smoke.ps1`,
`ps/smoke-compare.ps1`, `scripts/*.ps1`, `scripts/windows-ea.cs`,
`scripts/fetch-interop-bins.sh`, `scripts/interop-versions.env`,
`.github/workflows/windows.yml`, and the Rust they talk to (`crates/hodd/src/hooks.rs`,
`supervisor.rs`, `worker.rs`, `commands.rs`, `hodd-repo` tree lookup).

Findings are ordered by how much they hurt.

## 1. README's own example config fails the SQL hook every night (doc defect)

Claim broken: README "Configure" presents a working config, and README says "The SQL hook
writes COPY_ONLY backups ... to `-Stage` before the snapshot".

The example sets `paths = ['C:\', 'D:\Shares\Timpex']` and the hook's
`-Stage 'D:\HoddStage\sql'`. The stage is under neither root. `hooks::read_manifest`
refuses any artifact outside every configured root ("manifest artifact path ... is outside
every configured root"), so the hook fails after the SQL backups ran. With the example's
`on-failure = "abort"`, the run aborts before VSS. Copied as is, the README config never
produces a backup on a SQL host, though it still spends the hook's SQL time and leaves
fresh `.bak` files in the stage every night.

The code is right. The document is wrong: put the stage under a root (for example
`D:\Shares\Timpex\...`, or add `D:\HoddStage` to `paths`), or say outright that the stage
must sit under a root. The same wrong pairing appears in the hook's header comment, which
gives a `-Stage` without mentioning the root requirement.

Lateral: the `EXAMPLE` config in `crates/hodd/src/config.rs` tests omits `-Stage`
entirely. `-Stage` is `Mandatory`, so under `-NonInteractive` that hook would fail at
parameter binding. That's harmless as a parse fixture, but it has drifted from the README.

## 2. Artifact paths are accepted case-insensitively and then looked up case-sensitively

Claim broken: the hook header comment and `read_manifest` doc ("requires absolute
artifact paths inside a configured root, so that every listed file can be in the
snapshot"), and the worker's "checks their file type and size in the committed snapshot
tree".

- `hooks::within_roots` compares components with `to_lowercase()` on Windows, so a
  manifest path `d:\hoddstage\sql\X.bak` passes against root `D:\HoddStage`.
- `worker::check_artifacts` calls `node_from_snapshot_and_path(snap, &a.path)`, and
  `Tree::node_from_path` matches every component with `node.name() == p`, which is exact
  and case-sensitive. `comp_to_osstr` also turns a drive prefix into `char::from(p)`,
  which keeps the letter's case. The snapshot tree stores on-disk casing (`D`,
  `HoddStage`).
- `sql-backup.ps1` builds `$final` with `Join-Path $Stage "$db.bak"`, which keeps whatever
  case the operator typed in `-Stage`.

So `-Stage 'd:\hoddstage\sql'` (or any case difference from the disk) gives "not in
snapshot" for every artifact. The run is marked `partial` (`supervisor.rs`, the artifact
loop) every night even though the files are in the snapshot. CI never catches this,
because `windows-sql.ps1` builds `-Stage` from the same `Join-Path` as the root.

The fix belongs on the Rust side. One option is to resolve each manifest path to its
on-disk casing before the check, the way the roots are already canonicalised. The other
is to compare components case-insensitively in the lookup on Windows. The point is that
admission and verification must use the same equivalence.

## 3. Two databases whose names differ only by case overwrite one `.bak`

Claim broken: README "writes COPY_ONLY backups of every online user database", and the
manifest's meaning (one verified artifact per database).

On a server with a case-sensitive collation, `Sales` and `sales` are distinct databases.
NTFS is case-insensitive, so both map to `<Stage>\Sales.bak`. The second `Move-Item
-Force` replaces the first database's verified backup. The manifest then lists both
entries with one path:

- If the sizes differ, the run goes `partial` with a size mismatch that blames the wrong
  thing.
- If the sizes are equal, the run reports `complete` while one database has no backup in
  the snapshot.

The script rejects names containing `\/:*?"<>|`, but it does not reject a case collision
within the selected set. It also does not reject Windows reserved device names (`CON`,
`NUL`, `AUX`, `COM1` ...). `NUL.<runid>.bak.partial` resolves to the NUL device on
pre-Windows 11 Win32 path rules, so BACKUP "succeeds" into nothing and VERIFYONLY fails.
That one at least fails loudly. The collision case is silent.

## 4. The scheduled task's time limit can end the wrong process when `-LogDirectory` is used

Claim broken: the register-task.ps1 header says "Task Scheduler then ends hodd without
notice; the job object takes the worker with it and the next run reconciles the journal",
and README says "the job object takes the worker with it".

With `-LogDirectory`, the task action is `pwsh.exe -EncodedCommand ...`, which runs
`Start-Process hodd.exe -Wait`. At `ExecutionTimeLimit`, Task Scheduler terminates the
task's process, which is pwsh. As far as I know, Task Scheduler does not reliably
terminate descendants of the action process. Ending a task commonly leaves children of a
wrapper running. hodd.exe would then keep running past the backstop, holding its VSS set
and the worker. Because the task itself is now "not running", `MultipleInstances IgnoreNew`
no longer protects the next day's start.

This is the only variant CI exercises: `windows-e2e.ps1` registers with `-LogDirectory`.
The production form (direct `hodd.exe` action) is never run in CI. The CI test also never
reaches the time limit (max-runtime 5m, so the limit is 35 min), so neither variant's
backstop is proven.

This is unverified on a box. If Task Scheduler does kill the tree, this finding drops.
Otherwise the wrapper should place hodd in a kill-on-close job (or the diagnostic mode
should go away) so that the documented backstop holds for both forms.

## 5. `#Requires -Version 7.1` is lower than what the scripts need

Claim broken: README "PowerShell 7.1 or later", the `#Requires -Version 7.1` in
register-task.ps1, server-smoke.ps1 and the CI scripts, and "Run elevated in PowerShell
7.1 or later".

Before 7.2 (where `PSNotApplyErrorActionPreferenceToStderr` became standard behaviour), a
native command's stderr under redirection (`2> file`, `2>&1`) with
`$ErrorActionPreference = 'Stop'` turns its first stderr line into a terminating
NativeCommandError. Affected call sites:

- `register-task.ps1` `Invoke-ConfigProbe` with `-LogDirectory`;
- `server-smoke.ps1` `Invoke-SmokeHodd`, `Save-ConfigReport` and the event-source probe;
- `windows-e2e.ps1` `Invoke-LoggedHodd`.

hodd logs to stderr (for example the warnings from `validated_roots`, or info lines from
`init` and `backup`), so on 7.1 these steps fail on any log line. CI runs on a newer pwsh,
so it can't see this. `$PSNativeCommandUseErrorActionPreference` (7.3+) is set as if a
newer runtime were assumed. Either raise the floor to 7.2 in every `#Requires` and in the
README, or stop combining Stop with stderr redirection. I'm confident about 5.1 and fairly
confident about 7.0 and 7.1.

## 6. server-smoke CheckSystem: "it only reads" is not quite true

Claim broken: the comment in the generated check-system.ps1 ("Listing snapshots also
proves SYSTEM can decrypt it and reach the repository; it only reads") and README ("lists
snapshots to prove SYSTEM ...").

`hodd snapshots` opens the repository with `Some(cfg.cache_dir())`, so running it as
SYSTEM against the production config writes or repairs the production cache under the
production state dir (`backend::cache` replaces damaged files, as `windows-cache.ps1`
demonstrates). It leaves the repository untouched, but it does write production state.
That's low impact, since scheduled runs are SYSTEM anyway. The wording is what's wrong:
the step reads the repository, not "only reads".

## 7. Smaller things

- `sql-backup.ps1` compression gate: the comment says compression "exists in
  Enterprise/Standard/Developer, not Express (EngineEdition 4)", and the code adds
  `COMPRESSION` for every non-4 edition. SQL Server Web edition reports EngineEdition 2
  and does not support backup compression, so every BACKUP there fails with an
  unsupported-feature error. The gate should key on the edition's capability, not on
  "not Express".
- `sql-backup.ps1` with a relative `-Stage`: `New-Item` resolves it against the hook's
  cwd (the run directory), while `BACKUP TO DISK` resolves it against the SQL Server
  service's default backup directory. The manifest then carries a relative path, which
  `read_manifest` refuses. It fails closed but late, after the SQL work. The script could
  resolve `-Stage` to a full path up front.
- `sql-backup.ps1` param comment: "Default: every online user database except tempdb"
  suggests system databases are included, but the query `database_id > 4` also excludes
  master, model and msdb. The README wording ("every online user database") matches the
  code. The param comment is the misleading one.
- `fetch-interop-bins.sh`: a cached asset that fails SHA-256 verification is never
  re-downloaded (`[ ! -f ... ]` skips the fetch), so every later run fails until someone
  deletes the file by hand. It fails closed, so this is not a correctness issue, but the
  error message does not say to delete the cached file.
- `server-smoke.ps1` `Get-TestProfile`: the header scan `(?m)^\s*\[+` also matches a
  continuation line of a multi-line array that starts with `[` (a nested array), and then
  throws "Unsupported TOML table". It fails closed, but it rejects valid configs.
- `windows-sql.ps1` "measure msdb history across a hook-free VSS COPY backup" prints the
  backupset delta but never asserts it. The name suggests a check of the `VSS_BT_COPY`
  promise (the delta should be one copy-only row, not a full backup that breaks the
  differential chain). Nothing fails if the writer records a non-copy-only backup. Also,
  the hook and the backups run as the runner's admin account, not SYSTEM, so the
  hook's "NT AUTHORITY\SYSTEM must be sysadmin" path stays unproven, as the hook header
  admits.

Checked and found consistent: the task limit pipeline
(`task_time_limit_minutes` = ceil minutes + 30, printed by `check-config
--task-time-limit`, put in both `ExecutionTimeLimit` and `--task-time-limit-minutes`, and
`--task-max-runtime` refused below the configured max-runtime), the refusal at admission,
the event-source round trip, the hook environment allowlist and the `HODD_*` names used by
the hook, the manifest JSON shape (`run_id`, `files[].path`, `files[].size`, with extra
keys ignored), the partial-file cleanup logic in `Test-StatementEnded`, the
`VSS_BT_COPY` backup type, `windows-ea.cs` buffer layout, pinned restic 0.20.0 and
rest-server 0.15.0 assets (all exist upstream), and the action versions in windows.yml
(checkout v7, download-artifact v8 exist).
