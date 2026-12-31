# Verification

From the verification hunt of 2026-12-13: eight scopes (repo-storage, repo-pipeline,
repo-verify, source, vss, binary-control, binary-reporting, windows-scripts), one Opus hunter
each, asking what makes each scope's tests and checks misleading, entangled, or more expensive
than they need to be. Hunt reports are work documents: an entry may be wrong, and the work pass
judges before acting. The raw reports are in git history as
`notes/hunt-verification-<scope>.md`, removed in the commit that filed this. Findings that
describe the same mechanism as an entry in `bugs-defect.md`, `design.md`, `bugs.md`,
`hygiene.md`, `hygiene-policy.md` or `hygiene-values.md` are recorded there as addenda.

```
1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.
```

## VER-229 - The metadata of directories above a root is unproven on Windows

The code that reads them there, `pin_top` and `pin_at` in `sys/windows.rs` and the drive lookup in the VSS requester,
is only partly tested. In `walk_windows.rs` the test with an empty `subst` drive as a root and the one with an ordinary
parent and a parent behind a junction pass in CI. Not covered by any Windows test: the lookup through a shadow copy, a
`subst` drive under VSS, a volume with several GUID names, a drive letter moved during discovery (tested with made-up
lookups on Linux), a parent in a partly present cloud directory, one that denies `FILE_TRAVERSE`, and what stock restic
restores for the drive's folder. The Windows e2e compares nodes with stock restic only from the root down.
(spar work on ancestor metadata)

## VER-231 - What the second DACL read rests on is only partly known

Snapshots made on Windows Server 2019 and in CI on 2022 have the marks the second read is there for. Open, and only
Windows can answer:

- Entries that Windows reorders when it works out the marks. Seen on 2019 and since then accepted, but only tested with
  made-up descriptors. `mixed.txt` of the `unmarked-acl` fixture covers it in the next Windows run. If its setup fails
  there, that Windows did not reorder. On 2019, `C:\Windows\System32\GroupPolicyUsers` should no longer warn.
- Entries that Windows splits or merges, which the documentation of `ConvertToAutoInheritPrivateObjectSecurity` allows.
  hodd then warns and records the full read's DACL. That `GetSecurityInfo` does the same as that function is inferred.
- Whether Windows looks up the parent in the shadow copy or on the live volume. The two agree in the fixture. A parent
  changed after the snapshot would tell: the marks would then be wrong without a warning.
- What Windows returns when it finds no parent. The function above would mark the DACL protected. If both reads lack
  the marks instead, nothing warns.
- Whether the marks can be missing from a SACL in the same way, with an old-style SACL beside a modern DACL. A restore
  would then add the new parent's audit entries. The SACL is recorded as the full read gives it. Compare that with a
  read of the SACL alone, for absent, NULL, empty and filled ones, before changing anything.

(spar work on security descriptors)

## VER-232 - The Windows test scripts have not run on Windows since they moved to shared modules

`ps/HoddSmoke.psm1` and `scripts/HoddTest.psm1` now hold what the smoke and the Windows tests share, and
`windows-e2e.ps1`, `windows-cache.ps1`, `windows-sql.ps1`, `windows-lifecycle.ps1`, `windows-vss.ps1` and
`server-smoke.ps1` were rewritten around them. On Linux only the lint and the mock tests,
`test-windows-scripts.ps1` among them, have run. A run of the Windows workflow with the SQL job settles it, apart
from the smoke beyond `-FixtureOnly`. (swarm work on the script modules)

## VER-233 - Lifecycle case cleanup can kill an unrelated process

`Invoke-LifecycleCase` in `scripts/windows-lifecycle.ps1` ends by running `Stop-Process -Force` on every process id the
case observed, also after those processes have exited and been checked. If Windows has given such an id to another
process by then and the runner may end it, the cleanup kills that process. Keeping process objects instead of bare ids
would tie the cleanup to the processes observed. (swarm work on settled findings)

## VER-234 - Starting a child through a suspended process has not run on Windows

`platform::spawn` creates every hook and the worker on a thread of its own, suspended in its job, and
`ContainedChild::supervise` resumes it after a last look at the deadline and the interrupt. On Windows this is only
linted. The Linux start is another mechanism, so its tests say nothing about it. A Windows run has to show:

- Hooks (`.exe`, `.cmd`, a bare name found in `PATH`, a missing program) and the worker start, run and are stopped as
  before. `scripts/windows-lifecycle.ps1` covers most of that.
- An interrupt, a hook's timeout and a console close each end a start that hangs, with the status written. This needs
  a program or a `PATH` directory on a share that does not answer, and no test does it.
- The program of a start that was given up never runs, and its suspended process is gone afterwards.
- Ending the process while the thread is still inside `CreateProcessW` works. It may have to wait for the system to
  cancel the call.

(swarm work on the bounded child start)

## VER-235 - The repository lock has not run on Windows

The shared restic lock that a backup holds is only linted there. A Windows run has to show:

- The lock names the machine as a restic on the same host does (`machine_host_name`).
- A backup leaves `locks/` empty, also after a console close, where the release comes after the status and the event.
- A lock lost while the machine slept is noticed.

`scripts/windows-e2e.ps1` runs an append-only rest-server but does not look at `locks/`. A check there, and one after a
console close in `scripts/windows-lifecycle.ps1`, would cover the second point. (swarm work on the repository lock)

## VER-236 - No test shows that stock `forget` and `prune` refuse beside a backup

`README.md` says that restic's `check`, `forget` and `prune` refuse to run beside a backup's lock.
`restic_reads_the_lock_of_a_backup_and_stays_out` in `crates/hodd/tests/rest_server.rs` runs only `check`; for the
other two the claim rests on reading restic's source. Running them from the same hook would settle it on Linux.
(swarm work on the repository lock)

## VER-216 - Nothing about cloud files has been run on Windows

Unproven: that a downloaded file has no recall attribute as hodd sees it, that a read from the no-follow handle
returns the whole content, and that both hold on a shadow copy, with and without the cloud filter attached. No test
fixture creates a cloud file. The rule rests on Microsoft's "Handling placeholders" page and on attribute values
reported by others. Also unproven: that a backup root in or below a cloud directory is captured with VSS. hodd
accepts the tag, but if Windows does not open names through such a directory on a shadow copy, `verify_root` fails
the whole snapshot set. That `vss = "preferred"` falls back to live reads for a root below a partly present cloud
directory. And that a provider cannot dehydrate a file while hodd's handle is open, which `check_file` takes from
Microsoft's documentation. Nor is it known whether mount planning makes a provider fetch anything: it opens
directories on the live volume for their attributes and names without `FILE_FLAG_OPEN_NO_RECALL`, and
`located_ancestor` in `win/volume.rs` goes through cloud directories without asking whether they are partly
present. (swarm work on cloud files)

## VER-047 - The Linux VSS end-to-end tests never run the production resolver

The `hodd-test` driver's fake VSS set hands the worker `ResolverSpec::Live` (the remapping
`Prefix` kind and the public `PrefixResolver` are gone), so `vss_modes_and_release`,
`vss_release_is_bounded`, the tests of a stopped or stalled worker and
`expired_hook_budget_skips_vss_and_worker` prove the supervisor's side only (modes, complete
after commit, abort otherwise, bounded release). The production path, `ShadowMap` serde through
the job, `validate` on decode, "never fall back to the live path" and mount crossing by target, is
observed only on the Windows happy path: one root on C:, no mounts. Never
against real VSS: `required` failure exiting 22, `preferred` falling back, a hung release giving
`vss-unfinished`, a deadline stop releasing with abort. A real `ShadowMap` cannot stand in on
Linux: its roots carry a drive letter, the read path it builds is backslash-spelled, and a Unix
walker never meets a volume mount. The `walk.rs` tests use a local prefix resolver.

Proposed: Windows cases in the lifecycle harness with a `ShadowMap` whose device base is a
stand-in directory (distinct live and stand-in contents, assert the restored bytes), a fixture
reparse point the Windows walker classifies as a mount of an uncaptured volume, and a deadline stop
with `vss = required` and the worker-hang seam. (vss, binary-control, source)

## VER-051 - The locked-file e2e case proves the read succeeds, not that it is frozen

`exclusive_file_reads_frozen_content` (hodd-vss) is good: it changes the file after the snapshot
and reads the old content from the shadow. The e2e "hodd backup while a source file is locked"
never changes the file after the snapshot, so it proves only that a share-mode-0 file is readable
through hodd's real backup. It is not vacuous (a worker silently reading live files would fail on
a sharing violation), but it does not prove point-in-time content through the whole hodd
pipeline, which `notes/todo.md` claims ("VSS backup with a locked file"). The vss hunter
proposes a hook or a timed writer modifying `locked.txt` through the held handle after the
snapshot, comparing the restored content with the pre-snapshot bytes. The windows-scripts hunter
notes that writing through `$held` would close the gap only if timed after snapshot creation,
which the script cannot observe, and would accept the split as long as it is known which test
proves what. (vss, windows-scripts)

## VER-053 - The tests of live mount discovery and of a handle gone before handoff have not run on Windows

In `win/volume.rs`, `root_verification_rejects_a_different_file_id` now also covers the canonical
volume name and the ancestor search, and `a_mount_folder_gives_its_own_name_and_target` (elevated)
mounts a volume in two folders of its own, enumerates them and reads each one's name and target.
In `win/mod.rs`, `a_handle_gone_before_the_handoff_leaves_no_snapshots` (elevated) checks a real
set. Linux tests cover the planner's comparisons, the ancestor rules and the order of the handoff,
not the Win32 enumeration, the handle queries or the COM cleanup. A run of the Windows workflow
settles it. (vss)

## VER-071 - The event log ids and levels are unproven on Windows

The unit test pins `event_for`, the pure mapping. The Windows e2e case "Application event renders
scheduled status JSON" checks only that some event from the provider carries the run id and that
its message parses and matches `run_id` and `snapshot_id`. It does not check the event ID (1000)
or the level (Information), exactly what monitoring filters on. The partial, failed and timeout
events and the truncation path in `message()` are never written through the real `ReportEvent`
call, and `MAX_MESSAGE = 31_000`, justified by a comment about the insertion-string limit, is never
proven by writing a message near that size to the real log. The `eventlog.rs` module doc says one
event per run with ids 1000 to 1003; only 1000 has been seen on a real Windows log, and its id was
not checked. The hunter reads the doc as plausible but unproven, the gap being in the tests, the
shape AGENTS.md warns about. (binary-reporting)

## VER-080 - The smoke's production guard is endpoint equality, not repository identity

`hodd derive-test-config` (`config::derive_test_config`, and `Layout::check_apart` for a local
repository) refuses a test repository at the production endpoint, but a different endpoint
reaching the same storage (an IP-versus-hostname alias, a proxy, a local directory also served
over REST) passes. The guarantee that would close it is identity at the write boundary: open
both repositories read-only and refuse equal repository ids before the smoke backup writes,
which needs the production password and a connection, or a test-only admission input on
`backup`. Until then a dedicated test repository is the caller's precondition, and server
permissions denying the smoke credentials production writes are the only hard stop.
(windows-scripts)

## VER-081 - server-smoke's Restore step proves less than CI on host-specific metadata

`server-smoke.ps1`'s Restore compares contents, owner, group and DACL only. It does not compare SACL, attributes, timestamps or EAs, which the CI e2e
checks. The README claims no more, so this is consistent, but a real-server run proves less than
CI on exactly the metadata that differs between hosts. (windows-scripts)

## VER-039 - Multi-root walk order on Windows is unproven

A Windows-only unit test now sorts roots whose native component order differs from raw string
order. A native multi-root walk through real directory entries is still not run anywhere, and the
Windows e2e has a single root. (source)

## VER-044 - Mount crossing through a real shadow is unproven

The walker test `shadow_walk_crosses_two_volume_mounts` is opt-in (`HODD_VSS_MOUNT_FIXTURE`), fails on VSS errors when enabled,
and the default run no longer builds the VHDX fixture. Real mount discovery and
crossing into a child shadow by the mount's target remain unproven: run the opt-in case on a host whose
provider takes all three volumes in one set, or add a one-hop case to hosted CI once a fixture is
shown to work there. A real-shadow case for a planned mount replaced by an ordinary directory is
still missing. (source, vss, windows-scripts)

## VER-069 - The cache replacement case repairs the cache for later cases

The message now says it compares with the damaged bytes. The `finally` block still runs a repair
that later cases inherit; the first repair is checked before it, so it cannot hide that failure,
but later cases always start on a repaired cache. (binary-reporting)

## VER-003 - Most hodd and hodd-source tests still do not run on Windows

The pure hook tests now compile on Windows. The run-directory pruning test still uses Unix
directory handles and the artifact-path test Unix root syntax, and the wider gap stands: the
commands tests are unix-only and `platform.rs`'s Windows process, job and console code has no
unit tests. (vss, binary-control)

## VER-030 - Windows walker coverage gaps

`crates/hodd-source/tests/walk_windows.rs` now walks real NTFS trees (links, junctions, hard
links, WOF, EAs, 8.3 alias, a replaced entry, a junction and a volume mount by target). All but
`shadow_walk_crosses_two_volume_mounts`, which needs a mount fixture, pass in Windows CI. Still
uncovered: a positive recall-on-open signal, VSS shadow-ancestor checks, real
volume mount traversal and alias detection, and legacy FAT ids. The lookup of a root's recall
attribute in its parent directory has a test, `recall_lookup_finds_the_entry_in_its_parent` in
`sys/windows.rs`, that has not run yet. It does not cover a root directly below a shadow device or
a parent that denies listing. (source)

## VER-036 - Reparse parsing has no captured kernel buffers

The parser tests now use buffers hand-built from the documented layout. Bytes captured from
`FSCTL_GET_REPARSE_POINT` for a junction, absolute and relative symlink and a volume mount, tested
against hodd-vss `parse_reparse_link` directly, would prove the reading against real output.
(source)

## VER-011 - Windows restore shapes not yet covered

The Windows e2e now restores a multi-blob file, a path over 260 characters, BMP and non-BMP
names, a junction, a symlink and NTFS metadata (passed in run 51465912829 at b47c179). Still uncovered: names with
unpaired surrogates, hard-link identity, sparse allocation, alternate data streams and
multi-drive layouts. (repo-pipeline, windows-scripts)

## VER-029 - The cache under SYSTEM is untested

New Windows cache tests cover a junction cache root and ACL inheritance of written cache files.
None of it runs as `LocalSystem` in its real profile, which is how the scheduled task runs: run the
ACL test under SYSTEM, or inspect a published file's DACL in the SYSTEM-run server smoke.
(repo-storage)

## VER-032 - Restored owner and group for a caller-supplied smoke folder

The CI e2e and the built-in smoke fixture now compare owner, group and DACL against a restore
target with different defaults. A caller-supplied `-TestFolder` in `server-smoke.ps1` gets a
destination with different inheritable permissions, but its owner and group can still match the
restoring token's defaults. (source, windows-scripts)

## VER-034 - The Windows node fixture is still transcribed

The Node round trip moved to hodd-repo and its module doc names the fixture as transcribed from
restic sources. The Windows VSS job now captures stock restic's `cat tree` bytes and version as an
artifact; those bytes still have to be reviewed and wired into the test. (source)

## VER-049 - Some writer selection and writer findings are unproven on Windows

The SQL job now covers selection by writer name and an inventory refusal for a missing required
writer. Selection by class GUID and the README's `strict` preset have not run on the runner.
The findings judged after `BackupComplete` are tested only with made-up statuses on Linux; no real
writer failure has been exercised on Windows. (vss; swarm work on writer findings)

## VER-050 - The SQL job restores the hook's .bak, not the VSS-captured files

The SQL repository is now checked with stock restic, and the native `.bak` is restored for
`DBCC CHECKDB`. Recovery from the VSS-captured MDF and LDF is unproven; it would need the live
data files under the root, restored into an isolated location and attached. (vss, windows-scripts)

## VER-057 - Windows session interrupt coverage is incomplete

VER-178 covers console close cutting a cleanup hook. Verify logoff, shutdown, the VSS leave-set
path and the worker-first interrupt fallback with a Windows session fixture. On Linux the driver
can take SIGTERM for a console close (`HODD_FAKE_CONSOLE_CLOSE`), which reaches what the
supervisor does with one, such as the VSS leave-set path. A Ctrl-C or Ctrl-Break after a console
close, which must no longer end the process, is only tested that way: the Windows handler's part
of it has not run. (binary-control)

## VER-054 - The VSS retry test leaves gaps

`create_retries_after_deleting_the_failed_snapshot` injects a retryable error after a real
snapshot and checks the retry. It passed in Windows run 51694045963. Its
elapsed-time check includes teardown so it does not isolate the sleep, and terminal
`Error.attempts` and hodd's status warnings for a retried create are still unasserted on Windows.
(vss)

## VER-178 - Windows lifecycle coverage gaps

`windows-lifecycle.ps1` now covers `cmd /c` and `pwsh -File` hook logs under `CREATE_NO_WINDOW`,
a hook stopped on Ctrl-C, a cleanup hook surviving Ctrl-C, and console close cutting a cleanup
hook. These passed in run 51465912829 at b47c179. Run 51694045963 passed
`cleanup-interrupt`, `cleanup-close` and `cleanup-interrupt-close` again. The events have since
moved from the harness to `hodd-fixture`; the cleanup cases passed with it in run 52705107225
at 7fa294f. The close cases now also fail if status calls the run log incomplete, as it falsely
did when the hook had used up the close deadline. That check has not run on Windows yet.
`cleanup-interrupt` now releases the hook only once the supervisor has logged that the interrupt
leaves it running, which has not run on Windows either. The close cases need a classic console window, so pseudoconsole
behaviour is uncovered.

Of the steps before the worker that the supervisor gives up on (`step::wait_for`), only one Ctrl-C during the
repository probe is covered there (`repository-interrupt`). Not run on Windows: giving up the check of the backup
paths, the password files, a hook's manifest, the repository open or the listing; the soft deadline or a console
close during any such step; and a blocked call on a share, where ending the process may have to wait for the system
to cancel the call. (binary-control; swarm work on the waits before the worker)
