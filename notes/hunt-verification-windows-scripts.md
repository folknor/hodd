# Hunt: verification, windows-scripts

Scope: `.github/workflows/windows.yml`, `scripts/*.ps1`, `scripts/windows-ea.cs`,
`ps/server-smoke.ps1`, `ps/smoke-compare.ps1`, and what they prove about
`hooks/sql-backup.ps1` and `ps/register-task.ps1`. The question is what a green run proves,
compared with what `notes/todo.md` ("Proven there: ...") and the code comments say it proves.

## Summary

The machinery is mostly honest. `Test-Case` records failures and keeps going, cases that
depend on earlier ones guard on their inputs and fail loudly, and every script ends with
`exit 1` on any failure. I found no case where a script swallows a failed native call and
still reports PASS. The weak points are elsewhere:

1. Several assertions cannot tell the code under test apart from the fixture or the host:
   the restored owner/group/DACL compare, the cache link-traversal cases and the two-hop
   VSS test.
2. The scheduled-task check and the lifecycle check run a different binary or a different
   action shape from what ships.
3. About a fifth of the CI wall time buys nothing: duplicate cargo runs, a VHDX fixture
   whose only consumer always skips, and VSS tests run twice.
4. Two production scripts carry "Unproven" comments that are now half wrong. The
   PowerShell 7.1 floor they declare is never exercised.

Ordered roughly by how much they mislead.

## 1. "restored owner and DACL" mostly proves inheritance from an identical parent

`scripts/windows-e2e.ps1` calls `Compare-SmokeTree $source $restoredSource -Acl`
(`ps/smoke-compare.ps1`). That compares the full SDDL (Owner, Group, Access) for every
entry. `notes/todo.md` lists "owner, DACL" as proven.

What it actually proves:

- **Owner and group.** The source tree is created by the elevated runner account and
  restored by the same account. A restore that ignored the recorded security descriptor
  would give the same owner and group. On the source side, hodd could record a wrong or
  empty owner and the check would still pass whenever restic falls back to the creating
  token. Nothing in the fixture has a non-default owner, so this half of the check
  proves nothing.
- **DACL.** The source (`C:\hodd-e2e-<guid>\source tree`) and the restore target
  (`C:\hodd-e2e-<guid>\restore\...`) share the same parent chain. Inherited ACEs come out
  the same whether restic applied the recorded descriptor or Windows re-derived them from
  the new parent. The only ACE that can tell the two apart is the one explicit
  `BUILTIN\Users:Read` on `metadata.txt`. Every other entry in the tree adds noise, not
  coverage.
- **`ps/server-smoke.ps1` Restore step.** It has the same flaw: the fixture and the
  restore both sit under the same protected `$work` directory, so the same blind spot
  applies.

Fix: give the fixture discriminating values on several entries, not one.

- Set a non-default owner (for example `S-1-5-32-544` vs `S-1-5-18`) and a non-default
  primary group.
- Add a protected DACL (`SetAccessRuleProtection($true, ...)`) on a directory.
- Add explicit deny ACEs.
- Restore to a parent whose inheritable ACEs differ from the source's (for example a
  restore root with an extra inheritable ACE). Then assert that the extra ACE does not
  appear on protected entries.

Then the comparison measures hodd and restic, not NTFS inheritance.

## 2. Cache stale-temp traversal cases pass if cleanup never runs

`scripts/windows-cache.ps1` has six cases, "cache stale-temp traversal skips {Junction,
SymbolicLink} at {root,type,shard}". Each plants a 2-day-old `aaaa...-tmp-probe` behind a
link and asserts it survives `hodd snapshots`.

There is no positive control: no stale temp in a non-aliased location that must be
removed. If stale-temp cleanup were deleted, gated off, or keyed to a different name
pattern or age, all six cases still pass. The `root` level has a second, discriminating
check: stderr must contain `using no cache`. The `type` and `shard` levels have only the
survival assertion. For those four cases the test proves "a file we created still exists",
whatever hodd's cleanup does.

Fix: in each case, also plant an identically named and aged temp in a real (non-link)
shard of the same cache, and assert it is gone afterwards.

## 3. The two-hop VSS test is green while proving nothing, and its fixture is expensive

`crates/hodd-vss/tests/windows.rs` `two_hop_mount_resolves_to_child_shadow` returns
`Ok(())` with an `eprintln!("SKIP ...")` when `AddToSnapshotSet` fails with
`VSS_E_NESTED_VOLUME_LIMIT`. `notes/todo.md` records that the windows-2022 runner always
hits that error.

- **It passes without testing anything.** In CI the test is reported as passing, and
  `scripts/windows-vss.ps1` prints `PASS VSS default`. Mount crossing into a child shadow
  has never been tested, and only a log line says so.
- **It still costs a full fixture.** `windows-vss.ps1` builds two nested VHDX volumes for
  it. That is four `diskpart` invocations (two create, two detach), each followed by a
  hard-coded `Start-Sleep -Seconds 15`: a fixed 60 s, plus VHDX create/format time, on
  every run.

Recommendation: make the skip loud and tied to the environment.

- Option 1: mark the test with its own `#[ignore]` reason and run it only behind an
  explicit flag.
- Option 2: make the skip a distinct, failing-to-warn outcome. For example, have the
  script grep for `SKIP` and print `SKIP` instead of `PASS`.

Either way, drop the VHDX fixture from the default workflow until there is a runner where
VSS accepts it. If the fixture stays, replace the 15 s sleep with a poll on the volume
state. The "DiskPart requires a pause" comment is folklore that costs 60 s per run.

Related, already known in `notes/todo.md`: `drop_without_finish_cleans_up` accepts any
`metadata` error as proof that the shadow is gone.

## 4. VSS tests run twice for one extra test

`scripts/windows-vss.ps1` runs `cargo test -p hodd-vss --test windows -- --ignored` twice:
once with default features and once with `--features fault-injection`.

The feature only adds `failure_after_prepare_aborts`. Per the file header, the injection
"is scoped to its request", so it changes nothing for the other tests. The second
invocation therefore re-runs every real VSS snapshot test (create, BackupComplete,
deletion; tens of seconds each) and recompiles the crate under a different feature set.

Run once with `--features fault-injection`. If the claim is that the default build has no
fault seam, a separate compile-only check gives that more cheaply.

## 5. "NTFS atomic_file_tests / cache / layout" re-runs tests the workflow already ran

At its end, `scripts/windows-e2e.ps1` runs `cargo test --locked -p hodd-repo --lib <filter>`
for `atomic_file_tests`, `backend::cache::tests` and `backend::layout::tests`.
`notes/todo.md` counts "the NTFS atomic write tests" as proven by this.

These tests are not `#[ignore]`. The workflow step "Native workspace tests"
(`cargo test --workspace --all-features`) already ran them, on the same runner, on the
same NTFS `C:` volume. The re-run adds nothing:

- It uses a different feature set from the workspace run (no `--all-features`), so it
  triggers a fresh debug compile of `hodd-repo` and its dependents.
- It is nested inside the `if (-not $Sql)` e2e block, where nothing about the e2e state
  (repo, cache, elevation) is relevant to these unit tests.
- A filter that matches zero tests exits 0. Renaming any of the three modules would turn
  these cases into a silent PASS.

Delete the loop. The workspace step covers it.

## 6. The scheduled task check runs a test-only action, not the one that ships

`scripts/windows-e2e.ps1` "register and run scheduled backup as SYSTEM" calls
`ps/register-task.ps1 ... -LogDirectory $logs`. With `-LogDirectory`, register-task
registers a different action:

- **What CI registers:** `pwsh.exe -EncodedCommand <wrapper>`. The wrapper does
  `Start-Process -FilePath hodd.exe -ArgumentList <string> -Wait`, redirects stdout and
  stderr, and exits with the child's code.
- **What ships:** `New-ScheduledTaskAction -Execute $Exe -Argument $backupArguments`,
  so Task Scheduler launches hodd directly.

So the CI run proves SYSTEM, DPAPI, the event source and the backup through a pwsh
intermediary. What ships differs in four ways:

- **Process tree.** Task Scheduler's `ExecutionTimeLimit` kill would hit pwsh, not hodd.
  The register-task comment's claim that "the job object takes the worker with it" is
  about hodd being the task process, and that has never been exercised.
- **Command-line handling.** The direct action's argument string goes through Task
  Scheduler's own CreateProcess, not .NET `Start-Process`.
- **Exit code.** The direct path's exit code is what Task Scheduler shows as
  `LastTaskResult`.
- **Quoting.** `Quote-WindowsCommandLineArgument` is reached in both shapes. However, the
  test config path (`C:\hodd-e2e-<guid>\hodd.toml`) has no space, quote or trailing
  backslash, so the quoting edge cases it was written for are never hit.

Recommendation: let register-task always register the production action, and capture
output another way. hodd already writes `status.json` and `runs/`. Alternatively, have the
e2e register both shapes, or put the config under a path with a space. Then the test-only
branch can leave the production script. A production script that grows a CI-only branch is
itself a smell. Also, nothing tests `ExecutionTimeLimit` or `--task-time-limit-minutes`
refusal on Windows. The Rust test `task_time_limit_refuses_an_outgrown_registration` is in
`crates/hodd/tests/e2e.rs`, which is `#![cfg(unix)]`.

## 7. The lifecycle cases run a debug binary built with a test seam

The workflow step "Build worker lifecycle test executable" builds `target/debug/hodd.exe`
with `--features windows-test-worker`, and `scripts/windows-lifecycle.ps1` runs that
binary. `notes/todo.md` says "every worker and hook lifecycle case (hard kill, deadline,
interrupt)" is proven.

- **Different build from what ships.** It is debug, not release, and
  `crates/hodd/src/worker.rs` compiles different code under
  `cfg(any(not(windows), feature = "windows-test-worker"))`.
- **The hook cases do not need the seam.** That is fine for the worker-hang cases, which
  need the seam. The five hook cases (argv, normal, hard-kill, timeout, interrupt) do not
  use `HODD_FAKE_WORKER_HANG` at all, yet they also run on the seam build. They could run
  against the release `hodd.exe` the workflow already built and uploaded. That would prove
  job-object reaping and Ctrl-C handling on the shipped binary.
- **The build step may be redundant.** "Native workspace tests" (`--all-features`) already
  builds `target/debug/hodd.exe` with `windows-test-worker` on. The separate build step
  then recompiles with a different feature unification and overwrites the same path. Pick
  one.

## 8. Windows native tests exclude every hodd end-to-end Rust test

`crates/hodd/tests/e2e.rs` is `#![cfg(unix)]`, and `crates/hodd/tests/rest_server.rs` is
`cfg(all(target_os = "linux", target_arch = "x86_64"))`. So the workflow's
"Native workspace tests" runs only unit tests for `hodd`.

The following end-to-end tests never run on Windows: `vss_modes_and_release`,
`vss_release_is_bounded`, `hook_abort_and_partial`, `unreadable_file_is_partial`,
`missing_artifact_survives_file_error_cap`, `repository_failure_keeps_run_history_in_status`,
`task_time_limit_refuses_an_outgrown_registration`, `root_alias_is_rejected_at_run_time`,
and the rest. The PowerShell e2e covers a happy path plus lifecycle. It does not cover:

- partial quality on Windows (an unreadable file, an ACL read failure),
- hook abort,
- a lost snapshot reply,
- a repository failure.

Many of these tests drive the binary through `std::process::Command` and have nothing
inherently Unix about them. The file-level `cfg(unix)` probably exists because of a few
Unix-only helpers, such as chmod for unreadable files and signals. Splitting those helpers
out and letting the rest run on the Windows runner would be cheaper and stronger than
porting them to PowerShell.

## 9. Restorability on Windows is proven for one tiny tree

The project relies on "stock restic check --read-data" plus "stock restic restore" in
`windows-e2e.ps1` as the Windows half of the restorability invariant. The AGENTS.md
invariant itself is scoped to Linux, and `notes/todo.md` lists "stock restic check and
restore" as proven. The fixture is:

- three files, each a few bytes,
- ASCII names,
- one directory name with a space.

So no Windows-specific encoding path between hodd and restic is exercised:

- multi-blob files (chunker on a Windows-read stream),
- non-ASCII or non-BMP names,
- names that are not valid UTF-16 (unpaired surrogates; restic has a specific encoding
  for these),
- long paths over 260 characters,
- hardlinks,
- sparse files,
- alternate data streams (whatever hodd's policy is, it is untested),
- a junction inside the backed-up tree being restored (the junction case compares tree
  nodes but never restores them).

The Linux interop test cannot cover any of these, because the code is `cfg(windows)`.
Grow the e2e source tree: add a few MiB of random data, Unicode names including an
unpaired surrogate (created via `CreateFileW`), and a long path. All of these are cheap,
and these are where a Windows-only encoding bug would hide.

Also, the Windows rest-server runs with `--no-auth` and without `--append-only`, while
`crates/hodd/tests/rest_server.rs` uses `--append-only`. If production runs append-only
(the hodd-repo README implies that is the protection model), the Windows run never proves
that the Windows build's write pattern is accepted by an append-only server.

## 10. Stale "unproven" comments in production scripts

- **`ps/register-task.ps1`** ends its header with "Unproven until run on Windows." CI now
  runs it, but only the `-LogDirectory` wrapper branch (section 6). The comment is wrong
  for that branch and still right for the shipped branch. Reword it to say which part is
  exercised. Saying "the direct-exe action is not exercised by CI" is accurate and won't
  drift.
- **`hooks/sql-backup.ps1`** says "Unproven until run on a SQL host." The SQL job proves
  the happy path on Express: an explicit `-Databases`, no compression, a successful
  VERIFYONLY. Never exercised:
  - default database selection,
  - the `COMPRESSION` branch (non-Express),
  - `Test-StatementEnded`,
  - `Remove-OwnPartial`,
  - the sysadmin refusal,
  - the manifest's negative path (the worker's size/type check in its header comment).

  The most intricate logic in the file is in exactly those unexercised branches. Reword the
  comment, and if the failure path matters, add a SQL-job case. For example, back up to a
  stage the service account cannot write and assert that no partial is left. Or point
  `-Databases` at an offline database.

## 11. The `#Requires -Version 7.1` floor is never exercised and is plausibly broken

Every script declares PowerShell 7.1. The runner ships 7.4. On 7.0 and 7.1,
`PSNotApplyErrorActionToStderr` was still experimental (it became mainstream in 7.2).
Under `$ErrorActionPreference = 'Stop'`, a native command whose stderr is redirected
(`2>&1`, or `2> file`) throws on its first stderr line.

hodd logs to stderr, so on 7.1 these paths would throw even on success:

- `Invoke-SmokeHodd` and `Save-ConfigReport` in `ps/server-smoke.ps1` (`2>&1`),
- `Invoke-ConfigProbe` in `ps/register-task.ps1` (`2> file`),
- the hook pwsh scripts' callers.

I have not run 7.1 to confirm. Raise the floor to 7.2 (or 7.4, which is what CI proves),
or say in the README that only the CI version is tested. The README tells operators
"7.1 or later".

## 12. Workflow-level: what a green run gates

- **Nothing triggers it automatically.** `windows.yml` is `workflow_dispatch` only, with
  no push or PR trigger, so it gates nothing. A green run is a point-in-time manual
  observation. `notes/todo.md` says "it passes" with no commit attached, and that claim
  goes stale on the next commit that touches `cfg(windows)` code. That is acceptable for a
  notes file. The README's "Testing on Windows" section is accurate. Consider triggering
  on pushes that touch `crates/hodd-vss`, `crates/*/src/**/win*`, `ps/`, `hooks/` or
  `scripts/windows-*`.
- **The SQL job skips the restorability checks.** It runs `windows-e2e.ps1 -Sql`, which
  replaces the whole non-SQL block. It does no `restic check --read-data`, no SACL case,
  no lifecycle and no junction case, and it only `ls`/`restore`s the `.bak`. That is fine
  as long as nobody reads "SQL job green" as "restorable". The repository it writes (with
  a SqlServerWriter-coordinated snapshot) is the one most worth a `check --read-data`, and
  that costs one line.
- **"measure msdb history across a hook-free VSS COPY backup" asserts nothing about
  history.** It logs the delta and only asserts SqlServerWriter participation. The
  `notes/todo.md` conclusion "SQL Server writes no msdb history for hodd's non-component
  `VSS_BT_COPY` snapshot" was read off a log, not asserted. If it is a property hodd
  relies on (the todo says hodd "does not disturb the backup history or log chain"), then
  assert `delta -eq 0`.
- **Steps share runner state.** All three cargo steps and the e2e share
  `target/`. The e2e's NTFS loop (section 5) and the lifecycle exe (section 7) depend on
  build products and feature unification from earlier steps. Under `if: !cancelled()`, a
  failure in an early cargo step leaves later steps running against whatever binary is
  there. Today that is the right binary or none, but the coupling is implicit.

## 13. Smaller items

- **`Assert-Reaped`** (`windows-lifecycle.ps1`) treats "no process with that PID" as
  reaped. That is fine in a 5 s window. The `finally` block then force-kills the observed
  PIDs anyway, so a leak in one case cannot contaminate the next. Good.
- **Production-endpoint guard.** `server-smoke.ps1` `Get-TestProfile` compares
  host/port/path literally, so an IP vs hostname alias of the production rest-server
  passes the guard. A non-`rest:` production URL (a local path) is not compared at all.
  This is a safety guard, not a test, but it is the only thing between the smoke backup
  steps and the production repository.
- **Restore step scope.** `server-smoke.ps1` Restore compares contents and owner/DACL
  only (with the section 1 weakness). It does not compare SACL, attributes, timestamps or
  EAs, which the CI e2e does check. The README does not claim more, so this is consistent,
  but a real-server run proves less than CI on exactly the metadata that differs between
  hosts.
- **Pinned tool hashes.** `Get-ReleaseTool` verifies against the `SHA256SUMS` from the same
  release URL. That catches transport corruption, not a substituted release. Pinning the
  hashes in `interop-versions.env` would cost two lines.
- **The locked-file case proves the read succeeds, not that it is frozen.** "hodd backup
  while a source file is locked" proves VSS let hodd read a share-mode-0 file, because
  without VSS the open fails. It does not prove point-in-time content, because nothing
  writes through the held handle after the snapshot. The crate-level
  `exclusive_file_reads_frozen_content` covers that for `hodd-vss` alone, but not through
  the hodd worker. Writing through `$held` during the backup would close the gap only if
  timed after snapshot creation, which the script cannot observe. Accept the split, but
  know which test proves what.
- **The two scripts duplicate their SYSTEM scheduled-task polling loop.**
  `windows-e2e.ps1` and `server-smoke.ps1` each carry their own copy, with the same
  `0x41301`/`0x41303` workaround and slightly different timeouts. A shared helper next to
  `smoke-compare.ps1` would keep them from drifting.
