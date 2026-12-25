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

## VER-227 - A maintenance test runs close to the test time limit

`maintenance_never_lets_partial_snapshots_displace_complete_ones` in `crates/hodd/tests/maintenance.rs` takes a
large part of brokkr's limit of 20 seconds for one test. It took 14.4 s alone after opening the repository with the
master key, and before that change it passed the limit once in a full `brokkr check`, which stops the whole run.
Most of the time should be the password derivation in each restic call (inferred, not profiled), so a slower or
busier machine can fail it again. Splitting its two `--apply` runs into two tests, or a cheaper key in the test
repositories, would give it room. (swarm work on maintenance guards)

## VER-226 - No test backs up a real block device

Socket nodes are checked by decoding and restore and a character device against stock restic, on real nodes. Block
devices have no test with a real node. (swarm work on interop coverage)

## VER-225 - That a shadow copy reports the live volume's serial is unproven

A host that goes from live reads to a shadow copy, as backup paths in cloud folders now do, keeps its parent matching
only if Windows reports the same volume serial and file ids on the shadow. The file ids are relied on already; the
serial is assumed. If it differs, the first such run reads every file again. Only a Windows run can show it. (upgrade
review of 0b9ecf0 to 3016f7e)

## VER-223 - The full restore test asserts nothing about the synthesised ancestors

`restic_reads_what_hodd_wrote` restores the whole snapshot for the sake of the synthetic directories above the backup
root, but checks nothing about their restored mode, owner or time. (swarm work on ancestor metadata, scout)

## VER-222 - The journal retry of a closing console is untested

When the append of a run's outcome fails and the console is closing, `publish` leaves the retry to `publish_status`,
which makes it after the status is written. No test covers that path, since nothing outside Windows records a close
deadline. (swarm work on interrupts)

## VER-220 - The two-hop mount test passes without its fixture

`two_hop_mount_resolves_to_child_shadow` in `crates/hodd-vss/tests/windows.rs` prints a SKIP line and returns
success if `HODD_VSS_MOUNT_FIXTURE` is not set. The harness hides the output of a passing test. It is an ignored
test and `windows-vss.ps1` skips it by name without the fixture, so only a plain `--ignored` run is misled.
`shadow_walk_crosses_two_volume_mounts` fails in the same case. Whether the Linux workflow can set the file
capability that two tests now require shows on its first run. (swarm work on CI)

## VER-216 - Nothing about cloud files has been run on Windows

Unproven: that a downloaded file has no recall attribute as hodd sees it, that a read from the no-follow handle
returns the whole content, and that both hold on a shadow copy, with and without the cloud filter attached. No test
fixture creates a cloud file. The rule rests on Microsoft's "Handling placeholders" page and on attribute values
reported by others. Also unproven: that a backup root in or below a cloud directory is captured with VSS. hodd
accepts the tag, but if Windows does not open names through such a directory on a shadow copy, `verify_root` fails
the whole snapshot set. That `vss = "preferred"` falls back to live reads for a root below a partly present cloud
directory. And that a provider cannot dehydrate a file while hodd's handle is open, which `check_file` takes from
Microsoft's documentation. (swarm work on cloud files)

## VER-214 - The Linux workflow and the new Windows workflow steps have never run

Start both workflows by hand.

`linux.yml`, and in `windows.yml` the source identity step, the greeting check, the file system check and the
ignored walker tests with 8.3 names turned on for the scratch volume, were written without a run on GitHub. A
first run has to show that the identity script works under Git Bash, that C: is NTFS and then makes short
names, that xorriso installs and the ISO readback test passes with it, and that the suite passes on
`ubuntu-24.04` with `--all-features` and one test at a time. It also prints the file system of the checkout
volume, which no log shows so far. It is also the first run of the Windows code and
of the `windows-e2e.ps1` changes not yet pushed, so it can fail for reasons outside the workflows. The lifecycle
cases `cleanup-interrupt-twice` and `repository-interrupt` in `windows-lifecycle.ps1` are among what has not run.
(swarm work on CI)

## VER-215 - The index repair step for wrong chunk lengths has not been run

`docs/maintenance.md` tells the operator to run `restic repair index --read-all-packs` for the backup warning
about wrong chunk lengths. Nobody has run it against such an index, so that it clears the warning is unproven.
Tests run `repair index` against a damaged index and against null lengths, not against wrong ones. (swarm work on
the backup warnings)

## VER-210 - No test covers the VSS teardown when the handle goes away before handoff

The worker thread in `hodd_vss::win` logs teardown issues itself when the handle goes away before handoff or
before sending a command. The drop test covers only the second case; the doc comment on `run` says the first is
untested. (swarm work on VSS mounts)

## VER-211 - Restoring Linux file capabilities is never tested

The interop test compares `security.capability` with a stock restic backup at capture only, because restoring it
needs privileges. That stock restic restores the capability from a hodd snapshot is unproven. User attributes and
ACLs are restored in the test. (swarm work on Linux extended attributes)

## VER-018 - Bench contract tests echo their stubs

`benches/tests/bench-contracts.lua` are honest contract tests of argv and ordering with stubbed
children, but the record checks (`archive_seconds == 0.25`, `worker_peak_rss_bytes == 8192`)
only echo the stub. The real correctness gates live in `backup-v1.py summarize` and in
`run_pipeline`, which the contracts never exercise. The positional checks
(`origins[7] == "input"`, `argv[3] == "8"`) are tied to argument order, so a reordering breaks
them with no behaviour change. (repo-verify)

## VER-042 - source.rs and walk.rs define the same ok() helper

The `source.rs` tests and `walk.rs` each define an identical `ok()` helper, minor duplication
coming from the cfg split; a shared test-support module would remove it. (source)

## VER-047 - The Linux VSS end-to-end tests never run the production resolver

The `hodd-test` driver's fake VSS set hands the worker `ResolverSpec::Live` (the remapping
`Prefix` kind and the public `PrefixResolver` are gone), so `vss_modes_and_release`,
`vss_release_is_bounded`, `worker_deadline_stop`, `stalled_worker_stdin_is_supervised` and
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

## VER-053 - The planner's fake topology and the real one compare differently

`FakeTopo` matches volumes and folders exactly, while `Plan::volume_index` matches volume names
ASCII case-insensitively. `overlapping_folders_fail_and_duplicates_coalesce` asserts that `M\`
and `m\` are two distinct edges. On default NTFS they are the same directory, and the real
`normalized_mount_folder` reads the handle's spelling, so the case arises only on case-sensitive
directories. The test is correct about the planner's exact-component rule but reflects no
topology the Windows CI produces, and `LiveTopology` (`win/volume.rs`), which does the
normalisation, has no test at all. `mount_folder_names_come_from_the_parent_volume_only`
covers only the pure `mount_folder_components` helper, not the handle-based path. (vss)

## VER-064 - Assert-Reaped identifies processes by PID only

`windows-lifecycle.ps1` `Assert-Reaped` identifies processes by PID only. The binary-control
hunter: `Get-Process -Id` after a reap could match a reused PID and falsely report "survived"; it
cannot falsely pass; low risk. The windows-scripts hunter: treating "no process with that PID" as
reaped is fine in a 5 s window, and the `finally` block force-kills the observed PIDs anyway, so
a leak in one case cannot contaminate the next. (binary-control, windows-scripts)

## VER-065 - hook-argv prints a check it does not assert

The lifecycle `hook-argv` case prints `Raw command lines identical` but does not assert it. That
is deliberate, since only the parsed argv must match, but a reader of the logs may take the
printed line as a check. (binary-control)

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

## VER-074 - Smaller test cost items in rest.rs and rest_server.rs

- `rest.rs` tests build a fresh `RestBackend` (a ureq agent) and a
  thread-per-server for each reply variant, about 40 in total: cheap enough, but
  `read_full_takes_only_the_file` and `read_full_into_streams...` cover the broken-body retry
  twice with identical replies.
- The tests in `rest_server.rs` that need a real rest-server each start their own and repeat the
  setup. The cost is justified, but a shared server per test binary would save start-up time.

(binary-reporting)

## VER-080 - The smoke's production guard is endpoint equality, not repository identity

`hodd derive-test-config` (`config::derive_test_config`, `RepoLocation::same_endpoint`) refuses
a test repository at the production endpoint for every backend type, but a different endpoint
reaching the same storage (an IP-versus-hostname alias, a proxy, a local directory also served
over REST) passes. The guarantee that would close it is identity at the write boundary: open
both repositories read-only and refuse equal repository ids before the smoke backup writes,
which needs the production password and a connection, or a test-only admission input on
`backup`. Until then a dedicated test repository is the caller's precondition, and server
permissions denying the smoke credentials production writes are the only hard stop.
(windows-scripts)

## VER-081 - server-smoke's Restore step proves less than CI on host-specific metadata

`server-smoke.ps1`'s Restore compares contents and owner/DACL only (with the inheritance weakness
of the CI comparison). It does not compare SACL, attributes, timestamps or EAs, which the CI e2e
checks. The README claims no more, so this is consistent, but a real-server run proves less than
CI on exactly the metadata that differs between hosts. (windows-scripts)

## VER-013 - Incremental reuse on Windows awaits its first run

`crates/hodd-source/tests/round_trip.rs` asserts the exact set of files a later backup opens and compares every
stored node with the walked one, on Linux and Windows. It has only been linted for Windows. Its first run there
has to show that inode, device id and change time stay the same between two backups of an unchanged NTFS
directory, directories included. (repo-pipeline)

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

## VER-045 - The VSS drop cleanup test has not run on Windows

`dropping_the_set_deletes_its_snapshots` (hodd-vss library test, run by `windows-vss.ps1`) asks VSS
for each snapshot id before the drop and after the worker has ended. It has only been lint-checked:
that a second requester with `VSS_CTX_ALL` sees the set needs a Windows run. (vss, windows-scripts)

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
links, WOF, EAs, 8.3 alias, a replaced entry, a junction and a volume mount by target). Run 51465912829 passed the
non-ignored cases at b47c179, before the volume mount cases existed. Still uncovered: a positive recall-on-open signal, VSS shadow-ancestor checks, real
volume mount traversal and alias detection, and legacy FAT ids. (source)

## VER-036 - Reparse parsing has no captured kernel buffers

The parser tests now use buffers hand-built from the documented layout. Bytes captured from
`FSCTL_GET_REPARSE_POINT` for a junction, absolute and relative symlink and a volume mount, tested
against hodd-vss `parse_reparse_link` directly, would prove the reading against real output.
(source)

## VER-060 - Remaining weak e2e observables

Hook kill on interrupt, two-process lock exclusion and the remaining `HODD_RESULT` values are now
tested on Linux. Still open: Windows lock contention and after-hook cases, `worker_inherits_verbosity`
matching a debug log prefix, and `interrupt_does_not_stop_a_running_cleanup_hook` relying on a
300 ms pause that can expire under load before the supervisor sees the signal.
(binary-control, binary-reporting)

## VER-062 - Worker deadline tests still wait real time

Hook budget and release timeouts are shortened. `worker_deadline_stop` (two 6 s passes) and
`stalled_worker_stdin_is_supervised` (8 s plus a 15 s guard) still wait real deadlines, as do the
PowerShell lifecycle cases; a test clock across supervisor and worker would remove most of it.
(binary-control, binary-reporting)

## VER-075 - rest-server's 500-after-store is proven only where the runner is unprivileged

Re-uploading an existing index to the real append-only server is now tested (403, original
bytes kept), and a sync failure test expects 500 with the bytes still readable. That case skips
when the process can read a mode 0300 directory, so on a privileged runner it proves nothing.
(binary-reporting)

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

## VER-049 - Writer selection by class GUID and the strict preset are unrun

The SQL job now covers selection by writer name and an inventory refusal for a missing required
writer. Selection by class GUID and the README's `strict` preset have not run on the runner.
(vss)

## VER-050 - The SQL job restores the hook's .bak, not the VSS-captured files

The SQL repository is now checked with stock restic, and the native `.bak` is restored for
`DBCC CHECKDB`. Recovery from the VSS-captured MDF and LDF is unproven; it would need the live
data files under the root, restored into an isolated location and attached. (vss, windows-scripts)

## VER-057 - Windows session interrupt coverage is incomplete

VER-178 covers console close cutting a cleanup hook. Verify logoff, shutdown, the VSS leave-set
path and the worker-first interrupt fallback with a Windows session fixture or a driver seam
injecting close state. (binary-control)

## VER-054 - The VSS retry test leaves gaps

`create_retries_after_deleting_the_failed_snapshot` injects a retryable error after a real
snapshot and checks the retry. `windows-vss.ps1` now selects it, but it has not run there yet. Its
elapsed-time check includes teardown so it does not isolate the sleep, and terminal
`Error.attempts` and hodd's status warnings for a retried create are still unasserted on Windows.
(vss)

## VER-178 - Windows lifecycle coverage gaps

`windows-lifecycle.ps1` now covers `cmd /c` and `pwsh -File` hook logs under `CREATE_NO_WINDOW`,
a hook stopped on Ctrl-C, a cleanup hook surviving Ctrl-C, and console close cutting a cleanup
hook. These passed in run 51465912829 at b47c179. `cleanup-interrupt` has no direct acknowledgement that the
handler ran before release, and the close cases need a classic console window, so pseudoconsole
behaviour is uncovered. (binary-control)
