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

## VER-001 - The Windows workflow runs only on manual dispatch, so it gates nothing

`.github/workflows/windows.yml` has only a `workflow_dispatch` trigger; no push or PR runs it.
It is the only runtime proof of every `#[cfg(windows)]` path: job objects with kill-on-close,
the console control handler, the Windows hook environment allowlist, hook command-line quoting,
DPAPI, Task Scheduler, the event log, the Windows run lock, and all of hodd-vss's `src/win/`.
Every "proven on Windows" claim (the README's "Testing on Windows" section, the "Proven there"
list in `notes/todo.md`) dates from the last time someone dispatched it by hand, carries no
commit, and goes stale on the next commit that touches `cfg(windows)` code. There is no badge,
schedule or gate recording when it last ran. The AGENTS.md invariant says Windows code is
unproven until run on a Windows box; a regression in `src/win/` goes unseen until someone
remembers to dispatch. The vss hunter calls this the largest gap in its scope; the
binary-control hunter puts it first by false confidence. The windows-scripts hunter finds the
README section accurate and the todo claim acceptable for a notes file.

Proposed: run the workflow on push to `main` or nightly, or at least on pushes touching
`crates/hodd-vss`, `crates/hodd/src/vss.rs`, `crates/hodd-source`, `crates/*/src/**/win*`,
`ps/`, `hooks/` or `scripts/windows-*`; treat the recorded run as part of the definition of done
for any `cfg(windows)` change. (vss, binary-control, windows-scripts)

## VER-002 - No CI runs the Linux interop test

AGENTS.md says that on Linux x86_64 the interop test proves restorability against the binaries
in `interop-bin/`. The only workflow is the dispatch-only Windows one, and
`crates/hodd/tests/rest_server.rs` is `cfg(all(target_os = "linux", target_arch = "x86_64"))`,
so the Windows job's `cargo test --workspace` compiles it out. The invariant is checked only
when a developer runs `brokkr check` on a host with `interop-bin/` filled; nothing enforces it on
a commit. The Windows e2e runs stock restic `check --read-data` and `restore`, but only on
manual dispatch. Doc and setup agree with each other, but "proves" overstates a check that runs
only when someone remembers; the hunter thinks the document is the wrong side until the test
grows (see the interop entries below). Proposed: a Linux workflow that fetches the pinned
binaries and runs `rest_server.rs`, or reword the invariant as a local check.
(binary-reporting)

## VER-018 - Bench contract tests echo their stubs

`benches/tests/bench-contracts.lua` are honest contract tests of argv and ordering with stubbed
children, but the record checks (`archive_seconds == 0.25`, `worker_peak_rss_bytes == 8192`)
only echo the stub. The real correctness gates live in `backup-v1.py summarize` and in
`run_pipeline`, which the contracts never exercise. The positional checks
(`origins[7] == "input"`, `argv[3] == "8"`) are tied to argument order, so a reordering breaks
them with no behaviour change. (repo-verify)

## VER-027 - No test drives a damaged cached file through the real read stack

Cache tests use `cached()`, a scripted store serving arbitrary bytes; cache verification is
`hash(content) == id`, the real check, so they are sound for what the cache does. What they do
not reach: in production the cache sits over a `DecryptBackend`, and no test drives a real
`Repository` read through cache plus decrypt plus `LocalBackend` with a damaged cached file.
`index_load_evicts_cached_packs_no_index_names` in `repository.rs` is the only stacked test. The
hunter rates it low risk, noted for completeness. (repo-storage)

## VER-042 - source.rs and walk.rs define the same ok() helper

The `source.rs` tests and `walk.rs` each define an identical `ok()` helper, minor duplication
coming from the cfg split; a shared test-support module would remove it. (source)

## VER-047 - The Linux VSS end-to-end tests never run the production resolver

The `hodd-test` driver's fake VSS set hands the worker `ResolverSpec::Live` (the remapping
`Prefix` kind and the public `PrefixResolver` are gone), so `vss_modes_and_release`,
`vss_release_is_bounded`, `worker_deadline_stop`, `stalled_worker_stdin_is_supervised` and
`expired_hook_budget_skips_vss_and_worker` prove the supervisor's side only (modes, complete
after commit, abort otherwise, bounded release). The production path, `ShadowMap` serde through
the job, `validate` on decode, `Resolution::Blocked` handling, "never fall back to the live path"
and mount-edge classification, is observed only on the Windows happy path: one root on C:, no
mounts, no blocked edges, default `MountPolicy::Include` and `UnsupportedVolume::Fail`. Never
against real VSS: `required` failure exiting 22, `preferred` falling back, a hung release giving
`vss-unfinished`, a deadline stop releasing with abort. A real `ShadowMap` cannot stand in on
Linux: its roots carry a drive letter, the read path it builds is backslash-spelled, and a Unix
walker follows an ordinary stand-in directory without consulting the mount map. The `walk.rs`
tests use a local prefix resolver whose `at_entry` is equality, not `ShadowMap`'s depth rule.

Proposed: Windows cases in the lifecycle harness with a `ShadowMap` whose device base is a
stand-in directory (distinct live and stand-in contents, assert the restored bytes), a fixture
reparse point the Windows walker classifies as a mount for the blocked edge, and a deadline stop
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
normalisation, has no test at all. `normalized_mount_preserves_scope_and_case_sensitive_siblings`
covers only the pure `mount_folder_components` helper, not the handle-based path. (vss)

## VER-054 - Nothing runs the VSS retry loop's real sleep and teardown

`retry.rs` tests are thorough on decisions, with a fake clock and scripted results. On Windows no
test ever triggers a retryable error, so unproven are: the real composition in
`requester::create` (jitter from `RandomState`, `std::thread::sleep`, and the claim that an
attempt has fully torn down its requester before returning), and `Error.attempts` /
`prior_failures` surfacing as hodd warnings. The second could be checked with an injected
retryable fault (`VSS_E_SNAPSHOT_SET_IN_PROGRESS`) and a status assertion. (vss)

## VER-061 - "Matches restic" password semantics are hand-asserted, not checked against restic

`plain_password_matches_restic_text_file_semantics` and its invalid-UTF-8 sibling claim restic
parity: BOM stripping, UTF-16LE decoding, Go `strings.TrimSpace` over Unicode spaces including
U+00A0 and U+3000, multi-line content kept. The expected bytes are written by hand; the hunter
believes they are right, but nothing compares them with restic. `interop-bin/restic` is already
present; writing each fixture file and running `restic --password-file <f> cat config` against a
repository whose password is the expected value would prove the claim. The Windows CI uses
`password-format = "dpapi"` and `RESTIC_PASSWORD` for restic, so plain-file parity is not
exercised there either. Separately, `plain_roundtrip` carries a regression check for "the old
pid-based" temp name, guarding a scheme the code no longer has: harmless noise. (binary-control)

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

## VER-066 - lost_snapshot_reply_is_reconciled depends on the snapshot write path and a fragile proxy

The test's premise is that snapshots go through `write_bytes`, which retries and then gets 403
from the append-only server. If snapshots moved to `write_new` (which reads back), the run would
succeed with exit 0 and the test would fail on `assert_eq!(code, Some(1))`, so it does not pass
vacuously, but it couples a reconciliation test to the choice of write path. The property ("a
snapshot published without an acknowledgement is reconciled as committed by the next run")
deserves a test independent of how the write fails. The proxy also assumes one request per
connection direction ("HTTP/1.1 without pipelining: once a request is seen, the next server bytes
answer it"); with keep-alive, a late 100-continue or leftover bytes of an earlier reply would make
it drop the wrong reply. Today `dropped` plus the exit code catches a misfire; noted as fragile.
The hunter's question why snapshots skip the readback `write_new` gives every other file is
recorded with the write-contract entry in `design.md`. (binary-reporting)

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

- `rest.rs` tests build a fresh `RestBackend` (a reqwest client with TLS setup) and a
  thread-per-server for each reply variant, about 40 in total: cheap enough, but
  `read_full_takes_only_the_file` and `read_full_into_streams...` cover the broken-body retry
  twice with identical replies.
- `rest_server.rs` spawns a real rest-server and restic for two tests, each repeating the setup.
  The cost is justified, but a shared server per test binary would halve start-up, and the saving
  should go into the extra interop shapes.

(binary-reporting)

## VER-078 - The two backends' "missing repository" semantics are never compared

`repo.rs::local_probe_distinguishes...` is good, but the local `probe` treats an empty
`list(Config)` as missing while REST relies on a 404. The two backends' "missing" semantics are
tested separately and never compared against each other. (binary-reporting)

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

## VER-178 - Windows hook console isolation and cleanup on interrupt are unproven

Windows hooks now start with `CREATE_NO_WINDOW` (`platform::win::spawn_hook`), so a Ctrl-C or
console close on hodd's console is meant not to reach a console hook, and `always-after` hooks
run on after an interrupt (`hooks::runs_on_interrupt`, `OnInterrupt::RunOn`). Both are
lint-checked only. No Windows case shows: that `pwsh -File` and `cmd /c` hooks still write their
log under the flag; that a first Ctrl-C leaves a running `always-after` hook alive while a
before-snapshot hook is stopped by hodd; that a console close cuts the cleanup hook at the close
cutoff with status still written; or that a Ctrl-C followed by a close shortens a cleanup hook
already waiting. The Linux e2e tests `interrupt_exits_130_with_status` and
`interrupt_does_not_stop_a_running_cleanup_hook` prove the supervisor side only.

## VER-202 - Exit 10 and 23 have untested edges

Exit 10 now comes from both the REST probe and the open path (an empty config listing). Unpinned:
a REST `HEAD 200` on the probe followed by `HEAD 404` on open (10) and by `GET 404` on the config
read (1); a terminal `302` without `Location` in the backend listing (an error, not missing; the
probe's table covers it); and on Windows, a regular file in the local repository's path prefix,
where `metadata(root/config)` may report `NotFound` and turn a malformed path into 10 instead of
1. (HYG-011 landing)

## VER-013 - Incremental reuse is proven only partly in brokkr check

`e2e.rs` and `rest_server.rs` now assert exact parent, unmodified and changed counts. What
remains: the one check of the exact set of opened files is hodd-verify's `incremental` case, which
does not run in `brokkr check`; `archiver/parent.rs` has no direct size-comparison test; Windows
parent reuse (the values hodd-source fills into inode, device id and ctime there) is untested
anywhere automated; and the hodd-source walk fixture no longer round-trips through a repository,
so its exact tree equality and zero-changed-files assertions are gone with it. (repo-pipeline)

## VER-039 - Multi-root walk order on Windows is unproven

A Windows-only unit test now sorts roots whose native component order differs from raw string
order. A native multi-root walk through real directory entries is still not run anywhere, and the
Windows e2e has a single root. (source)

## VER-044 - Mount crossing through a real shadow is unproven

The two-hop VSS test is now opt-in (`HODD_VSS_MOUNT_FIXTURE`), fails on VSS errors when enabled,
and the default run no longer builds the VHDX fixture. Real mount discovery, `verify_edges` and
`resolve_path` crossing into a child shadow remain unproven: run the opt-in case on a host whose
provider takes all three volumes in one set, or add a one-hop case to hosted CI once a fixture is
shown to work there. (vss, windows-scripts)

## VER-045 - drop_without_finish_cleans_up checks the file system, not VSS

The test now reads the shadow probe before drop and accepts only file- or path-not-found after.
What remains: absence of the snapshot id is not checked through VSS (`GetSnapshotProperties`
returning `VSS_E_OBJECT_NOT_FOUND`), the runner's actual error code is unverified, and the 60 s
poll encodes an undocumented cleanup bound. (vss, windows-scripts)

## VER-069 - The cache replacement case repairs the cache for later cases

The message now says it compares with the damaged bytes. The `finally` block still runs a repair
that later cases inherit; the first repair is checked before it, so it cannot hide that failure,
but later cases always start on a repaired cache. (binary-reporting)

## VER-003 - Most hodd and hodd-source tests still do not run on Windows

The pure hook tests now compile on Windows. The run-directory pruning test still uses Unix
directory handles and the artifact-path test Unix root syntax, and the wider gap stands: the
commands tests are unix-only and `platform.rs`'s Windows process, job and console code has no
unit tests. (vss, binary-control)

## VER-005 - Interop shapes still missing

`restic_reads_what_hodd_wrote` now backs up about 24 MiB of varied data with small packs and
several index files, and restores empty entries, a FIFO, symlink, hard link, non-UTF-8 name,
sparse file and file root. Still not covered: index rollover by count or age, duplicate-tree
repair, a tree large enough to matter, and socket or device nodes (restic recognises sockets but
does not recreate them on restore, so they need a decode assertion). (repo-storage,
repo-pipeline)

## VER-006 - Node metadata parity with stock restic is partial

The interop test now compares restored mode, uid, gid, mtime and link target with the source, and
selected `cat tree` fields of a file, directory and symlink with a stock-restic backup. Full
node-field parity and atime and ctime are not compared. (repo-pipeline, source)

## VER-016 - Verifier gate stalls get only the watchdog diagnostic

The weak verifier cases are strengthened and the short gate deadlines are gone; a stalled gate
now reports only the case-wide watchdog failure, not which gate stalled. Reporting the active
gate from the child would make it specific. (repo-verify)

## VER-020 - Two pipeline.rs assertions still accept doing nothing

The archiver and packer tests now use derived bounds and channel gates. In `pipeline.rs`,
`dropping_output_does_not_drain_readahead` and `a_cancelled_map_never_refills_its_window` still
assert only upper bounds that an implementation pulling nothing also satisfies. (repo-pipeline)

## VER-021 - Marked-pack discovery in tree repair is untested

The tree repair tests now distinguish their sources and check bytes, packs are checked end to end
and indexer flushes are tested. The marked-bytes repair case supplies its bytes through
`LiveReadFailures` directly, so how the archiver discovers marked packs is left untested.
(repo-pipeline)

## VER-030 - The Windows walker tests have not run

`crates/hodd-source/tests/walk_windows.rs` now walks real NTFS trees (links, junctions, hard
links, WOF, EAs, 8.3 alias, a replaced entry, mapped and blocked junctions). None of it has run
on Windows. Still uncovered: a positive recall-on-open signal, VSS shadow-ancestor checks, real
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
names, a junction, a symlink and NTFS metadata, none of it run yet. Still uncovered: names with
unpaired surrogates, hard-link identity, sparse allocation, alternate data streams and
multi-drive layouts. (repo-pipeline, windows-scripts)

## VER-029 - The cache under SYSTEM is untested

New Windows cache tests cover a junction cache root and ACL inheritance of written cache files.
None of it runs as `LocalSystem` in its real profile, which is how the scheduled task runs: run the
ACL test under SYSTEM, or inspect a published file's DACL in the SYSTEM-run server smoke.
(repo-storage)

## VER-031 - Mount crossing through a real shadow needs a compatible host

`shadow_walk_crosses_two_volume_mounts` walks a real `ShadowMap` across two mounts, but runs only
when `HODD_VSS_MOUNT_FIXTURE` is supplied, which the hosted runner cannot provide. A real-shadow
case for a planned mount replaced by an ordinary directory is still missing. (source)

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

## VER-057 - Windows interrupt delivery is untested

SIGTERM, a process-group SIGINT and the second-signal hard stop now have Linux e2e tests. On
Windows, `CTRL_CLOSE`, `CTRL_LOGOFF` and `CTRL_SHUTDOWN` delivery, the close deadline and the
VSS leave-set path are uncovered, as is the worker-first interrupt fallback: a Windows session
fixture that delivers real events, or a driver seam injecting close state, would reach them.
(binary-control)
