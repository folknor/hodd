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

## HYG-210 - Temporary file cleanup warnings can bypass backup diagnostics

`backends/local.rs` is covered by `backup-write-warnings`. Its `write_atomically` uses
`durable::TempFile`. Failed discard after no-replace publication or a collision, and failed
removal in Drop, can log during a backup. The shared file and backend interfaces carry no
per-run sink. Thread one through those paths before linting them. The standalone
`remove_leftovers` sweep also logs outside the write path. (swarm work on leftover uploads)

## HYG-011 - Exit codes are restated and the classification differs per command

Residue: run all steps of `ps/server-smoke.ps1` on Windows. CI passes the lifecycle and E2E
scripts, but runs the smoke only with `-FixtureOnly` (small backup and restore). The lifecycle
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
`hodd_test_fixture::interop`, `maintenance.rs`, twice by `windows-e2e.ps1` and once, unfiltered, by
`windows-vss.ps1`, each with its own rules. Release download and verification exists in `release-assets.sh`,
`Get-ReleaseTool` and `Save-ResticWindowsTree`. The SQL Chocolatey pin is inline in `windows-sql.ps1`. Proposed: a
stated strict grammar, one PowerShell reader, and the SQL pin in the file.

**Scraped text.** The scripts match the debug line `worker: running job for run` (as does `e2e.rs`) and
`using no cache`.

**Benches.** The empty-repository fixture's password lives only in `backup-v1.py`, which also spells the
repository layout. Scenario names, the `cycles` bound and `small-v1`'s file limit are spelled in TOML, Lua and Rust.
`nested-v1.json` equals `pipeline-v1.json` apart from its name, since Rust picks the nesting from the recipe
string. verify's `run_case` decides sizes by matching case names in separate blocks, so a case added to `CASES`
but not to the `match` fails only at run time. Proposed: `nested` and the password in the fixture JSON, and a `Case`
struct table for verify. (tooling, windows-scripts, repo-verify)

**Rec:** the shared module next. Its functions can now be tested on Linux with `scripts/lint.sh powershell-tests`.

## HYG-044 - Stale-temp cleanup still depends on openat2 and exclusive Windows ancestors

Cleanup now warns when it cannot pin its directories and works through directory descriptors on
Linux, without `/proc`. It still needs `openat2` and a symlink-free cache path on Linux, and on
Windows every ancestor opened denying write and delete sharing; other platforms warn and skip.
The Windows sharing, reparse refusal and deletion paths have not run. (storage)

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
