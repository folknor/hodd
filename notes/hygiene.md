# Hygiene

From the hygiene hunt of 2026-12-12: eight scopes (supervisor, operator surface, storage,
archive pipeline, repository core, source walker, VSS requester, tooling), one Opus hunter
each, all eleven questions. Hunt reports are work documents: an entry may be wrong, and the
fix pass verifies before acting. The raw reports are in git history (`notes/hunt-*.md`,
removed in the commit that filed this). Defects the hunters found are in `bugs.md`.

Each entry names the scopes that reported it. Where hunters disagreed, both readings are
kept. **Rec:** lines are the orchestrator's recommendation from the session's context, not a
ruling; the fix pass decides.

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

## HYG-212 - The task registration script still calls its backstop case unproven

The header of `ps/register-task.ps1` says that the time limit backstop case of `windows-e2e.ps1` needs a Windows run to
prove it. DEF-071 in `bugs-defect.md` records that the case passes on Windows CI. (swarm work on interrupts)

## HYG-211 - Reconciliation and retention each judge a snapshot's completeness

`recorded_quality` in `crates/hodd/src/supervisor.rs` (complete or partial) and `Evidence::of` in
`crates/hodd/src/maintenance/retention.rs` (complete, partial or unknown) read the same counts and tags. A new tag or
count that marks a backup as partial has to be added to both, and nothing checks that. One function with the three
answers would do, with reconciliation taking unknown as partial. DES-047 in `design.md` records another copy of the
rule. (swarm work on retention)

## HYG-210 - The backup-write warning lint misses two files on the write path

The `backup-write-warnings` textlint in `brokkr.toml` covers `crates/hodd-repo/src/backend/**` and other modules,
but not `crates/hodd-repo/src/backends/local.rs` or `durable.rs`, both on the backup write path. `durable.rs` calls
`log::warn!`. Whether those calls should go to the warning sink was not established. (swarm work on leftover
uploads)

## HYG-011 - Exit codes are restated and the classification differs per command

Residue: run the updated lifecycle, server smoke and E2E scripts on Windows. The lifecycle
assertions now read the named `exit_codes` from `check-config --json`. Each scheduler script
names the Windows task results locally so `ps/` can still ship on its own.
(supervisor, operator, tooling)

## HYG-048 - The PowerShell scripts share no module, and pins and bench names are restated

Residue. `brokkr check` now parses and analyzes every PowerShell file, runs the mock tests at PowerShell
7.2 on Linux, and lints the workflows. What that lint cannot see: whether a function is visible where it is
called, dynamic calls and splatted arguments, PowerShell in strings (the one-line hooks `windows-e2e.ps1`
writes) and in the workflows' `run` blocks.

**No shared module.** Shared code is `ps/smoke-compare.ps1` and `scripts/hodd-facts.ps1`, which
`ps/server-smoke.ps1` still copies as `Get-ConfigFacts`. Each script has its own case runner, PASS and FAIL
format and native-call wrapper with different `$LASTEXITCODE` and stream handling. The restic path mapping
(`C:\x` to `/C/x`) is written five times and its inverse three times, none handling UNC or verbatim paths.
The scheduled-task run-and-poll loop is in the smoke and e2e scripts with unrelated timeouts, and
`test-scheduled-completion.ps1` spells its two result codes again. e2e and lifecycle each render config TOML,
and SQL appends its hook table by `Add-Content`.

**Implicit context.** `windows-e2e.ps1` dot-sources `windows-sql.ps1` and `windows-cache.ps1`, which read and
write `$url`, `$password`, `$source`, `$state`, `$root`, `$config`, `$backup`, `$restic`, `$repoRoot`,
`$script:hoddInvocation` and the `Test-Case`/`Invoke-Hodd` helpers without saying so. `windows-cache.ps1`
rebuilds a stderr filename from `$script:hoddInvocation` and the `Invoke-LoggedHodd` naming format, and
`windows-sql.ps1` sets `RESTIC_PASSWORD` in the process. Test order is load-bearing, a renamed variable is a
silent `$null` because the test scripts do not `Set-StrictMode`, and one failed case cascades into "No X"
failures.

Proposed: one module holding the case runner, native invocation that returns its log paths, task polling, path
mapping, status reading, config facts and config writing, with the SQL and cache suites as functions taking an
explicit context object, under `Set-StrictMode -Version 3`. `ps/` ships to servers on its own, and
`docs/windows-pilot.md` names `ps/smoke-compare.ps1`, so what the smoke needs has to live there. The mock tests
lift functions out of the smoke and e2e scripts by name.

**Pins.** `interop-versions.env` is read by `fetch-interop-bins.sh`, `go-printable.py`,
`hodd_test_fixture::interop`, twice by `windows-e2e.ps1` and once, unfiltered, by `windows-vss.ps1`, each with its
own rules. Release download and verification exists in `release-assets.sh`, `Get-ReleaseTool` and
`Save-ResticWindowsTree`. The SQL Chocolatey pin is inline in `windows-sql.ps1`. Proposed: a stated strict grammar,
one PowerShell reader, and the SQL pin in the file.

**Scraped text.** The scripts match the debug line `worker: running job for run` (as does `e2e.rs`) and
`using no cache`.

**Benches.** The empty-repository fixture's password lives only in `backup-v1.py`, which also spells the
repository layout. Scenario names, the `cycles` bound and `small-v1`'s file limit are spelled in TOML, Lua and Rust.
`nested-v1.json` equals `pipeline-v1.json` apart from its name, since Rust picks the nesting from the recipe
string. verify's `run_case` decides sizes by matching case names in separate blocks, so a case added to `CASES`
but not to the `match` fails only at run time. Proposed: `nested` and the password in the fixture JSON, and a `Case`
struct table for verify. (tooling, windows-scripts, repo-verify)

**Rec:** the shared module next. Its functions can now be tested on Linux with `scripts/lint.sh powershell-tests`.

## HYG-050 - VSS diagnostics are strings, unlogged or without their subject

`Created.warnings` is `Vec<String>` assembled at the site (COM security),
while writer findings and cleanup issues are typed, and the crate also `log::warn!`s directly.
In `com::wait` the post-Cancel `QueryStatus` is `warn!` though "logged only, never changes the
outcome", so a timeout produces a warn line with no set or volume id plus the caller's
report. Cleanup lines carry op and HRESULT but not the set or snapshot ids an operator needs
for `vssadmin delete shadows`. A successful create, the abort path and a successful explicit
delete are not logged, so a drop-path teardown cannot be told from none. `Error`'s `Display`
concatenates kind, attempts, budget, every cleanup issue and every earlier attempt with its
own issues into one line. A failed `FreeWriterMetadata`/`FreeWriterStatus` is only logged,
though it leaves requester state. Proposed: a typed `CreateWarning`; `set_id` in
`CleanupIssue`; failed frees as cleanup issues; a short `Display` and structured rendering by
the caller. (vss)

The 2026-12-13 design hunt adds, from two scopes. VSS: hodd's `vss.rs` flattens the structured
results into strings at the boundary: `vss::Created` carries `findings: Vec<String>` and
`warnings: Vec<String>`, `Failure` carries `message: String` and `findings: Vec<String>`,
`Finished` carries `ok: bool, messages: Vec<String>`, and `writer_status` stringifies `state`,
`phase` and `failure`. The `Snapshot` list (volume, shadow id, device, creation time) is logged at
info in the Windows provider and dropped, so `vss-test` can show the shadow map only as a JSON dump
of `u16` arrays (`report::vss_created`), and `Finished::ok` is a hand-computed conjunction
(`notify.is_ok() && deleted && cleanup.is_empty()`) the supervisor turns into
`Cleanup::Warnings`. Anything wanting to act on VSS outcomes (exit codes, status.json fields, an
event log category per cause, a supervisor retry decision) has to parse English, the shadow device
per volume (what an operator debugging a VSS run wants from `vss-test`) is not in the result type,
and the fake provider mirrors the strings, so tests assert on text. Proposed: keep the structure to
the rendering edge (`Created` carries `Vec<Snapshot>` and typed findings; `Finished` carries
`Completion`-shaped data, notify result, deletion outcome and cleanup issues, with `ok()` a
method); since the provider trait exists only so the supervisor's mode logic runs on Linux, its
types can be hodd-vss's portable types directly; render to strings only in `status`/`report`; give
`ShadowMap` a human `Display` (root to volume to device, edges with state) for `vss-test`. Reach:
hodd `vss.rs`, `report.rs`, the supervisor. Binary-reporting: `WriterStatus.state` and `phase`
are `String` with documented closed sets (`prepare | snapshot | complete`), produced by `vss.rs`
(which imports `status::WriterStatus`, so status types flow into the VSS layer) and rendered by
`report::vss_created`; an enum owned by `vss` (or hodd-vss), with `status` embedding it, would put
the dependency the right way round. (vss, binary-reporting)

The 2026-12-13 verification hunt adds: `FakeSpec` `Mode::Fail` returns the finding
"writer `Fake Writer` failed-at-freeze at snapshot", a hand copy of `WriterFinding::Failed`'s
`Display` output. The e2e test only counts findings (`len() == 1`), so drift costs nothing today,
but the fake mirrors a format instead of producing it. Proposed: build a real
`hodd_vss::WriterFinding::Failed(...)` and render it with `Failure::from_error`, so the fake
exercises the real `from_error` mapping, which today only `writer_error_names_the_missing_writer`
covers. (vss)

## HYG-051 - VSS session state and COM security rest on call order

`Session`'s `prepare_attempted` and `creation` are written inside `run_async` closures, after
the outcome in `steps`, and by hand in `worker::complete`, which sets `creation = Failed` to
mean "already deleted", overloading a state that elsewhere means "VSS said creation failed".
`Session::components()` panics with `.expect("session already torn down")`. `com::SECURITY`
caches the first `CoInitializeSecurity` result forever, grounded in "one VSS set per process",
so a long-running mode would never retry and `HostManaged` then `LocalRequester` returns a
result that never ran. Proposed: `Creation::Deleted` or an explicit teardown plan;
`ManuallyDrop` or an inner type; `components()` returning `Option`; a security proof token
from an init call in `main`. Enforce: `clippy::expect_used` in the workspace deny set (also
catches the supervisor's). (vss, supervisor)

The 2026-12-13 design hunt adds: `Session` tracks obligations with `components: Option<_>`,
`prepare_attempted: bool` and `creation: Creation { NotAttempted, Unresolved, Succeeded, Failed
}`; `teardown` derives "should I AbortBackup" from the bool and "should I DeleteSnapshots" from
`creation`, and `delete_set` reads `creation == Succeeded` to decide whether
`VSS_E_OBJECT_NOT_FOUND` is acceptable, so overloading `creation` is exactly how a later change
makes `delete_set`'s not-found leniency or teardown's skip wrong. Two independent flags plus an
Option allow combinations no sequence produces (for example `creation = Succeeded` with
`prepare_attempted = false`), in the code deciding whether shadow copies leak on the server, which
is only clippy-checked. Proposed: model obligations, not history, `Obligations { abort: bool,
delete: Delete { None, Owed { verify_absence: bool } } }`, or a typestate (`Started`, `Prepared`,
`Created`, `Finished`) where each transition consumes the previous state and each state's `Drop`
does the right cleanup; `complete` transitions to `Finished` rather than lying about creation; the
pure state machine can be portable and unit-tested on Linux against a fake `IVssBackupComponents`
trait (the requester-sequence entry in `design.md`), as `plan` is tested against `FakeTopology`.
Reach: `worker.rs`, `requester.rs`. On `security()`'s process-wide `OnceLock` caching the first
`CoInitializeSecurity` result including a failure: if a second set per process ever appears (say a
supervisor-level retry), the cached failure is replayed; moving the call into hodd's `main` (hodd
is the COM host) makes the invariant structural and removes `ComSecurity`. (vss)

## HYG-049 - VSS HRESULT names and checkpoint lint rules

Requester calls now go through one `Budget::call` helper, access denied is classified at the
call, and the generator selects `VSS_E_NESTED_VOLUME_LIMIT` from one export list. What remains:
the proposed textlint rules (`budget.check(` outside `com.rs`, VSS hex literals outside generated
files) are not in `brokkr.toml`, and the generator still scrapes its own formatted Rust output
instead of reading Win32 metadata (that needs `windows-metadata` as a direct dependency).
(vss)

## HYG-044 - Stale-temp cleanup still depends on openat2 and exclusive Windows ancestors

Cleanup now warns when it cannot pin its directories and works through directory descriptors on
Linux, without `/proc`. It still needs `openat2` and a symlink-free cache path on Linux, and on
Windows every ancestor opened denying write and delete sharing; other platforms warn and skip.
The Windows sharing, reparse refusal and deletion paths have not run. (storage)

## HYG-042 - Two stacks still share the walk's nesting markers

Parent now looks nodes up by name, so parent matching no longer depends on source sibling order.
What remains: `Parent`'s frame stack and the tree archiver's stack still consume the same
directory markers on opposite sides of the file readers, relying on the ordered map and file
processing passing both markers through, with separate underflow messages; and hodd-source's
queued directory handles are bounded by a hodd-repo read-ahead it does not name. One shared frame
identity, or tree assembly before the readers, would make it one owner; both change the pipeline
handoff. (pipeline, source)

## HYG-006 - The pipeline memory budget is unmeasured

`parallelism/budget.rs` now owns the in-flight memory equation and a test against a stated
ceiling. It is workload-specific (serialized trees have no size ceiling, and a cap would refuse
backups stock restic accepts) and has not been checked against measured peaks: a bench that
stalls the ordered head and the pack writers and records payload bytes per stage, pack bytes in
assembly, queue and write, retained skipped-tree bytes, pending index entries and peak RSS would
validate it. The packer and index five-minute age checks are admission-driven, so idle time and
slow I/O can push index publication past ten minutes. (pipeline, tooling)

## HYG-043 - Archiver state grows with the backup

Status samples, snapshot-listing diagnostics, the key search and profile deduplication are now
bounded; journal compaction keeps unresolved runs and the per-repository cache directories stay,
both for reasons recorded at the code. What remains is in the archiver: `BasicPacker::ids` holds
one id per new blob for the whole backup, `TreeArchiver::skipped` holds the ids of every skipped
tree, and `LiveReadFailures` holds marked bytes. Options recorded by the fix pass: a bounded exact
cache of published ids that may allow a redundant write, a disk-backed set for skipped-tree
membership, and marked bytes kept under a byte budget with spill or a locator for a verified
reread. (pipeline)
