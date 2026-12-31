# First live backup on a Windows server

Use this checklist for one supervised trial on a member server. The goal is
to recover files from two different points in time with stock restic. Keep
the existing backup service in place throughout. A pass covers only the
tested host, paths, account and build.

The examples use a disposable folder on D:, then add a real share on the
same volume. Substitute the actual drive, paths, host and NAS endpoint
throughout. Stop at each failed check. Run each block separately.

## 1. Select the build and window

- [ ] Record the Git commit. Run `brokkr check` on Linux with the
  [interop binaries](../scripts/fetch-interop-bins.sh) installed.
- [ ] Find the [Windows testing](../.github/workflows/windows.yml) run for
  that commit. To start the Windows tests by hand, run `gh workflow run windows.yml`
  with `--ref` naming a branch at that commit. Add `-f sql=true` for the SQL job.
  Verify the run's actual SHA and results. Require a green Windows job.
  Require the SQL job too for a SQL trial.
- [ ] Download `hodd-x86_64-pc-windows-msvc` from that run. Take the
  [ps directory](../ps/) from the same commit. Record the run URL and
  the executable's SHA-256. Use the stock Windows restic version in
  [the interop pins](../scripts/interop-versions.env).
- [ ] Pick an off-hours window clear of other VSS jobs. Agree when to
  stop for service impact, low free space or running out of time. Check
  source volume, shadow storage, restore disk and NAS capacity. Allow
  time for a full repository read. Record baseline writer and shadow
  state with `vssadmin list writers`, `vssadmin list shadows` and
  `vssadmin list shadowstorage`.
- [ ] Provision a **new, dedicated, append-only** rest-server directory
  on the NAS. Verify the backing directory with the NAS operator. Two
  URLs can reach the same storage. On a shared rest-server, require
  authentication and `--private-repos` with a separate user per host.
  Use the pilot account name as the first path component
  (`hodd-pilot-fs01` below). Verify another account cannot list this
  repository. The examples omit HTTP credentials. If the server needs
  them, set `http-user` and `http-password-file` as the
  [setup section](../README.md#set-up) shows. Give restic the same pair
  in `RESTIC_REST_USERNAME` and `RESTIC_REST_PASSWORD`, in this session
  only.
  Keep prune and other writers away for the whole trial. A backup locks the repository, and
  restic refuses to prune meanwhile, but do not rely on that here.
- [ ] Confirm the selected data may be copied to that repository and
  agree how long to keep it. Store a unique repository password off
  the server. Keep any HTTP credentials separate from that password.

## 2. Stage an isolated installation

Use elevated PowerShell 7.2 or later. Keep this session open between steps.
Use fresh paths. If a trial directory already exists, inspect it before
proceeding. Do not overwrite another installation or reuse its journal.

- [ ] Install the verified executable and scripts under
  `C:\Program Files\hodd-pilot`, with the scripts in its `ps` subfolder.
  Only trusted administrators and SYSTEM should be able to change them.
- [ ] Create `C:\ProgramData\hodd-pilot`. Restrict access to SYSTEM and
  Administrators before placing secrets, logs or restored data there.
  Verify the ACL, including inherited entries. Keep it outside all
  backup roots. Leave daily task registration and hooks for later.

```powershell
$ErrorActionPreference = 'Stop'
$bin = 'C:\Program Files\hodd-pilot'
$work = 'C:\ProgramData\hodd-pilot'
$h = Join-Path $bin 'hodd.exe'
$c = Join-Path $work 'hodd.toml'
$smoke = Join-Path $bin 'ps\server-smoke.ps1'
$restic = 'C:\Tools\restic.exe'
$repo = 'rest:https://nas.example.net/hodd-pilot-fs01/'
$probe = 'D:\HoddProbe'
Get-FileHash -LiteralPath $h
Get-Acl -LiteralPath $work | Format-List
& $restic version
if ($LASTEXITCODE -ne 0) { throw 'Check restic installation' }
if (Test-Path -LiteralPath $probe) { throw 'Choose an unused probe path' }
New-Item -ItemType Directory -Path $probe | Out-Null
Set-Content -LiteralPath "$probe\version.txt" -Value 'first'
Set-Content -LiteralPath "$probe\stable.txt" -Value 'unchanged'
```

- [ ] Save this as `$c`. Verify the URL matches `$repo`. The config
  directory holds the trial state by default. Use a distinct host label.

```toml
version = 1

[repository]
url = "rest:https://nas.example.net/hodd-pilot-fs01/"
password-file = 'repo-password.dpapi'
password-format = "dpapi"
host = "fs01-pilot"

[backup]
paths = ['D:\HoddProbe']
vss = "required"
vss-writers = "strict"
max-runtime = "6h"

[status]
event-log = false
```

- [ ] Initialize the empty repository once. The restic commands below
  assume interactive password entry and no inherited restic credentials
  other than the HTTP pair. With HTTP credentials, also run
  `& $h password set --http --config $c` before `check-config`.
  Enter the same saved repository password at both prompts. Never pass
  the password on the command line.

```powershell
& $restic -r $repo init
if ($LASTEXITCODE -ne 0) { throw 'Stop and inspect the NAS target' }
& $h password set --config $c
if ($LASTEXITCODE -ne 0) { throw 'Password setup failed' }
& $h check-config --config $c --json
if ($LASTEXITCODE -ne 0) { throw 'Config rejected' }
```

## 3. Check access and VSS

- [ ] Inspect the reported host, URL, roots, excludes, state paths and
  time limit. Confirm there are no hooks. Check that the window can
  accommodate the configured runtime and cleanup.
- [ ] Run the default smoke checks. Require `PASS CheckConfig` and
  `PASS CheckSystem`. The temporary SYSTEM task must decrypt the
  password and list snapshots. An empty list is expected.

```powershell
& $smoke -Exe $h -Config $c
if ($LASTEXITCODE -ne 0) { throw 'Preflight failed' }
```

- [ ] During the agreed window, create and abort a real shadow set.
  Writers may briefly freeze I/O. Check the output and compare writers
  and shadows with the baseline before continuing.

```powershell
& $smoke -Exe $h -Config $c -StartAt VssTest -Through VssTest
if ($LASTEXITCODE -ne 0) { throw 'VSS test failed' }
vssadmin list writers
vssadmin list shadows
```

### Cloud folders

- [ ] On each provider in use, compare the restored bytes of a downloaded file
  with its original, both live and through a shadow. Include a root below a
  cloud folder. Check `vss` in the status so fallback cannot pass for a shadow.
  Check the provider's activity during discovery as well as during the walk.
  Looking up a root or a mount can fetch directory entries.
- [ ] A recall attribute on a child directory skips its whole subtree. Use a
  disposable partly populated folder with a local file and an online-only
  sibling to check the warning and the empty directory in the restore.
  A partly present root itself is an error. Keep the full path and tree
  locally available, rerun the backup and compare the restore before relying
  on it. An exit code alone cannot establish provider behavior.

### Optional fixture-only restore

If you have **another initialized test repository**, run this single command
to exercise the backup and restore path before reading any configured roots.
The test config does not carry over the HTTP credentials, and the script keeps
`RESTIC_REST_USERNAME` and `RESTIC_REST_PASSWORD` from the test server. If that
server needs a login of its own, add `-TestHttpUser` and
`-TestHttpPasswordFile`, a protected file with the password on a single line.
The script refuses a login in the test URL, since the URL appears in process
command lines. A refused one has already appeared in the script's own, so
change that password.
Supply a protected single-line password file for that separate repository.

```powershell
& $smoke -Exe $h -Config $c -FixtureOnly -ResticExe $restic `
    -TestRepositoryUrl 'rest:https://nas.example.net/hodd-smoke/' `
    -ResticPasswordFile 'C:\Secure\hodd-smoke-password.txt'
if ($LASTEXITCODE -ne 0) { throw 'Fixture smoke test failed' }
```

Require `PASS SmallBackup` and `PASS Restore`. The script backs up only a
temporary fixture with VSS, restores that exact snapshot with stock restic
and compares contents, owner, group and DACL. It prints the diagnostic zip
path and removes the other scratch files on success. Keep the zip private.

Avoid `-StartAt SmallBackup -Through Restore` for this check. That inclusive
range runs `FullBackup` on all configured roots. The remaining pilot steps
use direct backups to the original trial repository.

## 4. Prove a small restore first

Define these helpers once. The first captures the exact committed ID.
The second restores only the probe into a fresh destination and checks
file contents, owner, group and DACL against the still unchanged source.

```powershell
Import-Module (Join-Path $bin 'ps\HoddSmoke.psm1') -Force

function Invoke-PilotBackup {
    & $h backup --config $c | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Backup exited $LASTEXITCODE" }
    $json = & $h status --config $c --json
    if ($LASTEXITCODE -ne 0) { throw 'Cannot read status' }
    $s = ($json -join "`n") | ConvertFrom-Json
    $s | Format-List | Out-Host
    if ($s.exit_code -ne 0 -or $s.commit -ne 'committed' -or
        $s.quality -ne 'complete' -or $s.cleanup -ne 'ok' -or
        $s.vss -ne 'used' -or $s.vss_release -ne 'completed' -or
        $s.snapshot_id -notmatch '^[a-f0-9]{64}$') {
        throw 'Inspect status and run log before continuing'
    }
    $s
}

function Restore-PilotProbe($Run) {
    $target = Join-Path $work $Run.snapshot_id
    New-Item -ItemType Directory -Path $target | Out-Null
    & $restic -r $repo restore $Run.snapshot_id --target $target --include '/D/HoddProbe'
    if ($LASTEXITCODE -ne 0) { throw 'Restore failed' }
    Compare-SmokeTree -Source $probe -Restored "$target\D\HoddProbe" -Contents -Acl
}

$small = Invoke-PilotBackup
Restore-PilotProbe $small
```

- [ ] Require a successful comparison. For every run, record the run ID,
  snapshot ID and times. Review warnings, writer findings, unresolved
  runs and the log named by `log`. Investigate unexpected exclusions.
  A recent `status --max-age` alone can reflect an earlier success.

## 5. Back up real data twice

- [ ] Change only the test config. Set `paths = ['D:\HoddProbe', 'D:\Shares']`
  and add the intended [exclude rules](../README.md#configure). Keep
  roots disjoint. Keep the same repository, host and state. Pick a
  stable real file to recover and record its SHA-256 and ACL before
  backup. Include examples from each important share or mounted volume.
- [ ] Check expected inclusions and exclusions. Repeat the VSS test if
  adding volumes. An optional `backup --dry-run` still reads and chunks
  the data, uses VSS, updates local state and runs configured before
  and always-after hooks. Budget for the extra I/O.

```powershell
& $h check-config --config $c --test-path 'D:\Shares\example.txt'
if ($LASTEXITCODE -ne 0) { throw 'Check the expanded config' }
```

- [ ] Review the printed selection before starting. Monitor service
  latency, free space, shadow storage, peak memory and NAS throughput.

```powershell
$full = Invoke-PilotBackup
Restore-PilotProbe $full
```

- [ ] Change only the disposable probe. Leave the real data alone.

```powershell
Set-Content -LiteralPath "$probe\version.txt" -Value 'second version'
Set-Content -LiteralPath "$probe\added.txt" -Value 'new'
$next = Invoke-PilotBackup
if ($next.parent_id -ne $full.snapshot_id) { throw 'Investigate parent selection' }
Restore-PilotProbe $next
& $restic -r $repo check --read-data
if ($LASTEXITCODE -ne 0) { throw 'Repository verification failed' }
```

- [ ] Confirm the first expanded restore still contains `first` and
  lacks `added.txt`. Confirm the second has both changes and the stable
  file stayed identical. Compare durations and uploaded bytes.
- [ ] Inspect each expanded snapshot with `restic ls`. Verify expected
  roots, exclusions and mounted-volume contents. Restore the chosen
  real files to fresh, private destinations. Adapt this example to
  the selected paths and repeat for `$next`.

```powershell
& $restic -r $repo ls $full.snapshot_id /D/Shares
if ($LASTEXITCODE -ne 0) { throw 'Listing failed' }
$dest = Join-Path $work "sample-$($full.snapshot_id)"
New-Item -ItemType Directory -Path $dest | Out-Null
& $restic -r $repo restore $full.snapshot_id --target $dest --include '/D/Shares/example.txt'
if ($LASTEXITCODE -ne 0) { throw 'Sample restore failed' }
Get-FileHash -LiteralPath "$dest\D\Shares\example.txt"
Get-Acl -LiteralPath "$dest\D\Shares\example.txt" | Format-List
```

- [ ] Match hashes, owner, group and permissions against the recorded
  originals. Open representative files. Check writers and shadows
  again. Investigate any new VSS or Volsnap errors and leftover shadows.
- [ ] Compare inherited and explicit permissions, protection and audit
  entries on representative folders with older ACLs. On Server 2019,
  include `C:\Windows\System32\GroupPolicyUsers` if the backup covers it.
  Compare `Get-Acl -Audit` before backup and after restore into a restricted
  directory with different inherited permissions. Review the run log for
  inheritance warnings even when the command succeeds.
- [ ] Where a volume is mounted in a folder, compare a file inside the
  mount with the original on the child volume. A listed folder alone can
  be a link. Check each hop of nested mounts. Keep drive assignments and
  mounts stable from discovery until the snapshot is taken.

## 6. Decide and close out

**Pass** only if all selected files were recovered, both versions were
correct, repository verification passed, cleanup was confirmed and the
host stayed within the agreed limits. The manual backups ran as the
operator. SYSTEM has only demonstrated repository access.

- [ ] For a later scheduled trial, use the [task setup](../README.md#schedule)
  with explicit `-Exe`, `-Config` and a unique `-TaskName`. Check SYSTEM
  backup and restore separately. Registration creates a recurring task.
  A run that reaches the task's time limit is stopped by Task Scheduler.
  Check the run ID, commit state and Task Scheduler history together.
  In the [Windows Server 2022 time-limit test](https://github.com/folknor/hodd/actions/runs/51038105858),
  the worker received a console close first. The supervisor classified
  the missing report as a failure (exit 1) before observing its own close.
  An earlier interrupt can give exit 130. These are hodd status codes.
  Windows can terminate the process with a different code or stop it
  before status publication, leaving the previous run in the status file.
  The next run reconciles unfinished journal entries.
- [ ] For SQL, separately exercise the [SQL hook](../hooks/sql-backup.ps1)
  with a dedicated stage, manifest checks and the intended task account.
  Restore the recovered `.bak` to an isolated instance and run
  `DBCC CHECKDB` before claiming SQL recovery. File copies alone do
  not establish that result.

**On failure or service impact**, stop advancing. For an active manual
backup press Ctrl-C once and allow cleanup. Keep the console open.
Capture the exit code, stderr, status, run log, smoke zip and relevant
events. A refused run can leave old status in place. For an uncertain
commit, inspect snapshots for `hodd-run=<run_id>` and preserve the
journal for reconciliation. Check writer state and remaining shadows.
Do not delete unrelated shadows or prune as a recovery step.

- [ ] Record host, build, operator, window, repository ID, snapshot IDs,
  checks, resource peaks, exceptions and pass or hold decision. Keep
  evidence private. Smoke archives can include paths and event details.
- [ ] Confirm hodd is idle and the existing backup service is healthy.
  Remove only trial tasks if registered. After evidence is secured and
  diagnosis is complete, remove trial restores, probe, scratch directories,
  credentials and installation as agreed. Failed smoke runs retain scratch
  files. Have the NAS owner retire the isolated repository on the agreed
  date. Keep its recovery password until then.

## Trial record

Copy this section into the private test log for each host.

| Item | Result |
|---|---|
| Host, OS, operator, window | |
| Commit, workflow URL, executable SHA-256, restic version | |
| Repository ID, roots, exclusions and selected restore samples | |
| SYSTEM access, VSS before and after, service impact | |
| Repository check, recovered versions, hashes and ACLs | |
| Exceptions, follow-up owner, pass or hold | |
| Cleanup completed, repository expiry and owner | |

| Backup | Run ID | Snapshot ID | Parent ID | Elapsed | Uploaded | Peak memory | Restore |
|---|---|---|---|---|---|---|---|
| Probe | | | | | | | |
| Expanded | | | | | | | |
| Incremental | | | | | | | |
