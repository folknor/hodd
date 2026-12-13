# Design hunt: windows-scripts

Scope: `hooks/sql-backup.ps1`, `ps/register-task.ps1`, `ps/server-smoke.ps1`,
`ps/smoke-compare.ps1`, `scripts/*.ps1`, `scripts/windows-ea.cs`,
`scripts/fetch-interop-bins.sh`, `scripts/interop-versions.env`,
`.github/workflows/windows.yml`, and the Rust ends they talk to in `crates/hodd`
(`hooks.rs`, `supervisor.rs` admission and artifact grading, `worker.rs`
`check_artifacts`, `commands.rs` / `commands/report.rs`, `cli.rs`, `eventlog.rs`).

The overall shape: hodd's operational surface on Windows (scheduling, event source,
smoke-test profile derivation, machine probes, argv quoting) is split between the binary
and PowerShell, and the split runs through the middle of several responsibilities. The
binary owns the facts (task limit formula, event source name, config semantics, status
path); PowerShell owns the actions and re-derives or scrapes the facts back out through a
growing set of one-off probes and regex parsing. Most findings below are instances of
that one problem.

---

## 1. Scheduling is owned by a PowerShell script while the binary owns every fact it needs

**Now.** `ps/register-task.ps1` registers the task, but every value it needs comes from
hodd: it calls `check-config --task-time-limit` (optionally `--task-max-runtime`) for the
limit and `check-config --event-source` for the source name, then hand-quotes the config
path with its own `Quote-WindowsCommandLineArgument` (a reimplementation of the MSVCRT
argv rules that Rust's `std::process` already implements and that `platform::spawn_hook`
on Windows must also get right), builds the action string, and registers the event source
through .NET `EventLog.CreateEventSource`. The task limit then exists in three places:
the formula in `supervisor::task_time_limit_minutes`, the task's `ExecutionTimeLimit`,
and the `--task-time-limit-minutes` argument on the task's command line. Admission in
`supervisor::backup` compares the formula against the argument, not against the task.

**Costs.**
- The admission check trusts a copy. Editing the task's limit in Task Scheduler (or
  re-registering with a hand-edited action) desynchronises the argument from the real
  limit, and hodd cannot see it. The comment in `register-task.ps1` and the README
  ("until then, backups refuse to start") describe a guarantee that only holds while
  nobody touches the task.
- "Lowering max-runtime leaves the old, looser backstop in place" is an accepted
  imprecision that exists only because the limit is frozen at registration.
- Three CLI flags (`--task-time-limit`, `--task-max-runtime`, `--event-source`) and the
  `Report` enum in `commands.rs` exist purely to feed this script. `--task-max-runtime`
  is an override whose only validation ("at least max-runtime") lives in
  `check_config`, far from the formula.
- The event source registration depends on the PowerShell install's message file; the
  script itself warns that a PowerShell upgrade can break rendering. `eventlog.rs`
  documents the dependency on the script. The Rust event writer and the registration
  that decides how its messages render are in different languages and processes.
- None of it is testable off Windows, and the quoting function has no test at all.
- `-LogDirectory` (below, finding 2) changes the production action shape.

**Right shape.** `hodd schedule install --at 22:00 [--config ...]` (and
`hodd schedule remove`), implemented in Rust through the Task Scheduler COM API (the
project already generates COM bindings for VSS with `windows-bindgen`; `ITaskService`
fits the same tool) plus the registry or `RegisterEventSource` path for the event source.
The action is built with the same argv encoder the rest of hodd uses; the limit comes
from the same function. At backup start, hodd can then read its own registered task
(`ITaskService` -> folder -> task -> `Settings.ExecutionTimeLimit`) instead of trusting
`--task-time-limit-minutes`, which can be deleted. Admission becomes "the task's real
limit is too small", and `check-config` can report the real limit, not "at least N".
For the event source, register an `EventMessageFile` hodd controls (a message-table
resource embedded in `hodd.exe`, or the stable `%SystemRoot%` .NET
`EventLogMessages.dll`) instead of whatever PowerShell's runtime points at. The
PowerShell script shrinks to nothing, or to a one-line wrapper.

**Reach.** New `schedule` subcommand and a Windows module beside `platform`; delete
`--task-time-limit`, `--task-max-runtime`, `--task-time-limit-minutes`,
`Report::TaskTimeLimit`, most of `register-task.ps1`; update `eventlog.rs` docs,
README "Schedule", `windows-e2e.ps1`'s scheduled-task case.

## 2. Supervisor output capture lives in a test-only branch of the production task

**Now.** `register-task.ps1 -LogDirectory` replaces the production action (`hodd.exe
backup ...`) with `pwsh -EncodedCommand` running `Start-Process hodd ... -Wait
-RedirectStandardOutput/-RedirectStandardError`. `windows-e2e.ps1` always passes
`-LogDirectory`. So CI's "register and run scheduled backup as SYSTEM" proves a task
whose action is pwsh, whose `LastTaskResult` is pwsh's exit code, and whose process tree
has an extra parent between Task Scheduler's job and hodd. The production shape
(hodd.exe directly as the action, with its stderr going nowhere) is never run.

**Costs.** The case that most needs proof (production action quoting, hodd as the task's
direct process, Task Scheduler ending hodd at the limit) is exactly what the test
bypasses. And the reason the wrapper exists is real: a production scheduled run's
supervisor log (stderr) is discarded. Operators only get status.json, the journal and
one event.

**Right shape.** hodd writes its own supervisor log to a file (for example
`<state>/runs/<run_id>/supervisor.log`, pruned with the hook directories by
`prune_run_dirs`, or a rolling `<state>/hodd.log`). Then the task action is always
`hodd.exe` directly, CI tests the production shape, and `-LogDirectory` goes away from
`register-task.ps1` (it can copy the log from the state dir afterwards, as it already
does for `runs`).

**Reach.** `logging.rs`, `supervisor.rs` run-directory handling, `register-task.ps1`,
`windows-e2e.ps1`.

## 3. Machine-readable facts are exposed one flag at a time, and the rest is scraped

**Now.** Scripts need several facts about a config: the task limit
(`--task-time-limit`), the event source (`--event-source`), the status file path
(`server-smoke.ps1` regex-scrapes `^status\s+(.+)$` out of the human `check-config`
report), the backup roots and repository URL (`server-smoke.ps1` regex-parses the TOML
itself, finding 4). Each machine flag is a separate mode of `check_config`, mutually
exclusive through clap `conflicts_with_all`, each printing one bare value.

**Costs.** Every new script need adds a flag and a `Report` variant. The human report's
layout (`CONFIG_LABEL_WIDTH` column alignment) is an unacknowledged machine interface:
change the label and the smoke script silently stops collecting production status.
`--event-source` loads and fully validates the config (host lookup, roots, password file
read, exclude compile) to print a compile-time constant (`eventlog::SOURCE = "hodd"`),
so in `server-smoke.ps1`'s diagnostics `finally` block a broken config also loses the
event export, which is exactly when the events matter.

**Right shape.** One `check-config --json` that emits the validated, resolved config
facts in one document: host, roots (on-disk casing), state dir, status file, required
task limit, event source, repository URL, hook names, compiled excludes. Scripts read
fields. The event source name, being a constant, needs no config at all; if scheduling
moves into hodd (finding 1) the scripts stop needing it entirely.

**Reach.** `commands.rs`, `commands/report.rs`, `cli.rs`; `register-task.ps1`,
`server-smoke.ps1`, `windows-e2e.ps1`.

## 4. `server-smoke.ps1` reimplements config parsing to derive a test profile

**Now.** `Get-TestProfile` splits the production TOML by regex on table headers, refuses
multiline strings and any table outside a hard-coded list, extracts `url` with a regex,
and `New-BackupConfig` reassembles a new TOML by text: copies the `[backup]` body with
`state-dir` and `no-start-after` lines removed by regex, splices exclusion globs into the
first `globs = [` it finds in `[exclude]`, and writes its own `[repository]`. The
production-endpoint guard compares hosts and paths only for `rest:http(s)` URLs.

**Costs.** This is a second, weaker TOML parser with its own view of hodd's config
schema, in a language with no tests here. Concretely visible in the code:
- `[repository]` keys other than `url` are dropped, including `host`. The README's
  example sets `host = "db"`; the smoke DryRun/FullBackup then snapshot under a
  different host than production, so they do not exercise the production host
  resolution or parent lineage they claim to mirror.
- `[repository.options]` is accepted by the header check and then discarded.
- A `globs` array that spans lines, or a `globs` key with a comment or inline table
  formatting the regex does not expect, gets the private paths spliced in wrongly or
  produces a second `globs` key (a TOML error, at best).
- Any config key renamed in Rust (allowed: no backwards compatibility) silently breaks
  the projection.
- `windows-cache.ps1` and the junction case in `windows-e2e.ps1` do the same thing in
  miniature: they derive configs by `String.Replace` on exact literal text such as
  `"paths = ['$source']"` and `"'repo-password.dpapi'"`, so a formatting change in the
  config writer makes the replace a no-op and the test runs against the wrong state dir.

**Right shape.** hodd owns config derivation. Either per-run overrides on `backup`
(`--repository-url`, `--password-file`, `--state-dir`, `--status-file`, `--no-hooks`,
`--extra-exclude`, `--ignore-window`), parsed and applied to the typed `Config` after
load, or a `hodd config derive --repository-url ... --state-dir ... > smoke.toml` that
round-trips through the real parser and serializer. The smoke script then never reads
TOML. The production-endpoint guard can compare normalized URLs in Rust, for every
backend type.

**Reach.** `config.rs` (override application or serialization), `cli.rs`,
`server-smoke.ps1` (most of `Get-TestProfile` / `New-BackupConfig` go),
`windows-cache.ps1`, `windows-e2e.ps1`.

## 5. The manifest contract is half-typed and checked at the wrong time

**Now.** The hook writes `{run_id, files: [{path, size, kind, db}]}`. `hooks::read_manifest`
deserializes `path: String, size: u64` (unknown fields silently ignored), requires an
absolute path under a configured root using a case-insensitive component comparison on
Windows, and ships `Artifact { path: String, size }` to the worker. After commit, the
worker's `check_artifacts` looks each path up with `Tree::node_from_path`, which matches
node names exactly (case-sensitive), and compares size. A miss grades the run Partial.

**Costs.**
- Case mismatch between admission and verification. `within_roots` accepts
  `d:\hoddstage\sql\x.bak` under root `D:\HoddStage`, but the snapshot records on-disk
  casing (the roots are recorded "as the on-disk casing a run would use"), so the lookup
  fails and a fully backed-up file is reported "not in snapshot". `sql-backup.ps1` builds
  paths with `Join-Path $Stage`, whose casing is whatever the operator typed in the hook
  argv, independent of the root's casing in `[backup] paths`. This is a latent false
  Partial on any host where the two are typed differently.
- Excludes are not applied at admission. A manifest artifact that `[exclude]` drops
  (README example: `larger-than = "50GiB"`, which a large `.bak` can exceed; or any user
  glob over the stage) is admitted, backed up as absent, and found missing only after the
  snapshot is committed. The supervisor has the compiled rules and could refuse before
  VSS.
- `kind` and `db` are part of what the hook "promises" but hodd discards them; they never
  reach `status.json`, so a missing artifact is reported by path only and the per-database
  outcome the hook knows is lost. Either the fields mean something or the hook should not
  emit them.
- `Artifact.path` is a `String` whose meaning (original Windows path, to be mapped into a
  snapshot path by `node_from_path`'s component handling) is implicit. The same
  Windows-to-restic mapping (`'/' + p.Substring(0,1) + p.Substring(2).Replace('\','/')`)
  is re-derived at least five times across `server-smoke.ps1`, `windows-e2e.ps1` and
  `windows-sql.ps1`.

**Right shape.** At manifest read, hodd canonicalizes each path against the filesystem
(resolve the on-disk casing the walk will record, refuse reparse points on the way, the
same resolution `validated_roots` does for roots), stats it, compares the stated size
against the file now, runs it through the compiled `ExcludeSet`, and refuses the manifest
before VSS if any check fails. The type sent to the worker is an already-resolved
snapshot path (a newtype, not `String`), so the post-commit check is a pure lookup that
cannot disagree with admission. Carry `kind`/`db` (or a free-form `label`) through to
`ArtifactCheck` and `status.json`, and set `deny_unknown_fields` on the manifest so the
contract is explicit. Expose the snapshot-path mapping in `check-config --json` or a tiny
`hodd path` helper so scripts stop re-deriving it.

**Reach.** `hooks.rs`, `protocol.rs` (`Artifact`, `ArtifactCheck`), `worker.rs`
`check_artifacts`, `supervisor.rs` hook phase, `status.rs`; `sql-backup.ps1` manifest
shape.

## 6. The SQL hook's central promises are not what CI proves

**Now.** `sql-backup.ps1` states it runs as SYSTEM, requires SYSTEM to be sysadmin, and
relies on the SQL service account writing `-Stage`. The SQL CI job (`windows-e2e.ps1
-Sql` dot-sourcing `windows-sql.ps1`) runs `hodd backup` from the runner's elevated
interactive account, not SYSTEM, with a 2 minute timeout, one database, and Express (so
the `COMPRESSION` branch never runs). It also skips the scheduled-task case entirely,
because all of that sits in the non-SQL `else` branch.

**Costs.** The privilege model the hook documents (SYSTEM sysadmin, service-account write
on the stage) is the most likely first-deployment failure and is untested; the README
presents the hook as if proven. The compression branch and multi-database loop
(including the partial cleanup on a mid-loop failure) are unexercised.

**Right shape.** Run the SQL hook case through the scheduled SYSTEM task (which, with
finding 1, is just `hodd schedule install` plus a start), with two databases and a forced
failure on the second to exercise `Remove-OwnPartial`. Treat Express as a known gap in
the README rather than an implicit proof of the compression path.

**Reach.** `windows-sql.ps1`, `windows-e2e.ps1` branching.

## 7. The CI scripts are one dot-sourced program sharing script-scope variables

**Now.** `windows-e2e.ps1` dot-sources `windows-sql.ps1` and `windows-cache.ps1`, which
read and write `$url`, `$password`, `$source`, `$state`, `$root`, `$config`, `$backup`,
`$restic`, `$repoRoot`, `$script:hoddInvocation` and the `Test-Case`/`Invoke-Hodd`
helpers implicitly. `windows-cache.ps1` reconstructs a stderr filename from
`$script:hoddInvocation` and the `Invoke-LoggedHodd` naming format. `windows-sql.ps1`
sets `RESTIC_PASSWORD` in the process environment. Test order is load-bearing (cache
cases need `$backup` from an earlier case; restore cases need `$restoredSource`).

**Costs.** No file states its inputs; a rename in one breaks another silently (a `$null`
under non-strict mode, since these scripts do not `Set-StrictMode`). The "header"
comments are the only interface. Each case's failure cascades into "No X" failures in
later cases, which is noisy but tolerable.

**Right shape.** A small module (`scripts/HoddTest.psm1`) holding `Test-Case`,
`Invoke-LoggedHodd` (returning the log paths instead of making callers recompute them),
`Get-ReleaseTool`, `ConvertTo-ResticPath`, config writing; and the SQL and cache suites as
functions taking an explicit context object (`url`, `exe`, `root`, `state`, `config`,
`snapshot`). Add `Set-StrictMode -Version 3` as the shipped scripts already do.
`smoke-compare.ps1` belongs in that module too: it is dot-sourced twice in a row in
`windows-e2e.ps1` and once in `server-smoke.ps1`.

**Reach.** `scripts/*.ps1`, `ps/smoke-compare.ps1`.

## 8. Test selection by string filter inside an end-to-end script

**Now.** `windows-e2e.ps1` ends by running `cargo test -p hodd-repo --lib <filter>` for
`atomic_file_tests`, `backend::cache::tests` and `backend::layout::tests`, labelled "NTFS".
`windows-vss.ps1` runs `cargo test -p hodd-vss --test windows -- --ignored` twice.

**Costs.**
- The three hodd-repo filters are not `#[ignore]`d tests, so the "Native workspace tests"
  step (`cargo test --workspace --all-features`) already ran them on the same runner, on
  the same NTFS volume. The e2e rerun proves nothing new and costs a debug build of
  hodd-repo's test binary.
- A module path filter that matches zero tests makes `cargo test` exit 0. Rename or move
  `backend::cache::tests` and the case keeps passing with no tests run. Module paths in a
  PowerShell string are invisible to the Rust refactor.
- The e2e script, nominally a black-box test of `hodd.exe`, depends on a Rust toolchain
  and source tree; the SQL job (which has neither built) is the one place this would
  break, and it only avoids it by branch.

**Right shape.** Drop the hodd-repo reruns from e2e. If some tests truly need a
particular volume or privilege, mark them `#[ignore = "needs ..."]` and run them from the
workflow step explicitly, as `windows-vss.ps1` does, with `--exact` names or by test
binary rather than substring module path, and assert a nonzero test count.

**Reach.** `windows-e2e.ps1`, `.github/workflows/windows.yml`.

## 9. `hodd snapshots` is a listing command that exists as a probe and a cache driver

**Now.** The brief says listing is left to stock restic, yet `cli.rs` has `Snapshots`,
the README's "Check" section recommends it, `server-smoke.ps1`'s CheckSystem uses it to
prove SYSTEM can decrypt the DPAPI password and reach the repository, and
`windows-cache.ps1` uses it as the vehicle for cache repair and stale-temp traversal
tests.

**Costs.** A command that is out of hodd's stated job is load-bearing for two proofs.
Its real purpose (open the repository with the configured credentials as this account,
touch the cache) is incidental to what it is named for, so a future cleanup that removes
"listing" removes the SYSTEM proof with it.

**Right shape.** Name the real job: a `check-config --connect` (or `hodd check-repo`)
that decrypts the password, opens the repository, loads the snapshot list into the cache
and prints a one-line verdict (key id, snapshot count). The cache tests and CheckSystem
use that. Whether `snapshots` then stays is a separate call; the document of record
(README) and the brief disagree, and I think the brief is right: listing is restic's.

**Reach.** `cli.rs`, `commands.rs`, `server-smoke.ps1`, `windows-cache.ps1`, README.

## 10. Interop versions: one source of truth, two fetchers, two platforms

**Now.** `interop-versions.env` pins restic and rest-server. Linux fetches through
`fetch-interop-bins.sh` with `gh release download` and an awk checksum match; Windows CI
fetches through `Get-ReleaseTool` in `windows-e2e.ps1` with `Invoke-WebRequest` and a
regex checksum match; `windows-e2e.ps1` parses the `.env` with `ConvertFrom-StringData`.

**Costs.** Small: two independent checksum verifiers to keep correct. The env file
format is constrained by being both POSIX-sourced and parsed by `ConvertFrom-StringData`
(no quotes, no comments after values), which nothing states. Fine as is; noted only
because the two fetchers are the same function written twice.

**Right shape.** Leave it, but state the format constraint in the env file's header
comment, or have the Windows job call the same logic through `gh` (the runner has it).

---

## Lateral findings

- **README documents a CLI form that does not parse.** README "Set up" shows
  `& $h check-config --config $c 'C:\some\path'`, but `cli.rs` takes test paths only as
  `--test-path`; a positional argument is a clap error. The code is right; the README is
  wrong.
- **README says `check-config` covers SYSTEM.** Fine, but `server-smoke.ps1`'s default
  `Through` is `CheckSystem` while `StartAt` defaults to `CheckConfig`; with
  `-StartAt VssTest` and no `-Through`, `$Through` becomes `steps[max(2,1)]`, i.e. just
  VssTest. Coherent, but the "default run" behaviour is computed, not declared.
- **Restore include flag differs between suites.** `server-smoke.ps1` restores with
  `--iinclude`; `windows-e2e.ps1`/`windows-sql.ps1` use `--include`. If on-disk casing is
  what the snapshot records, `--include` is the stricter and more honest check; the
  smoke script's case-insensitive include would hide the casing mismatch from finding 5.
- **`HookStatus.error` embeds the log path in a free string** ("Keep the log path in the
  existing diagnostic string for status v1") although compatibility is explicitly not
  promised. A `log` field would be cleaner, and nothing needs the v1 shape.
- **`sql-backup.ps1` ignores `HODD_PHASE`.** Configured as `after-success` by mistake it
  would run a full SQL backup after the snapshot, produce a manifest only if `manifest =
  true`, and hodd would accept it. A one-line `if ($env:HODD_PHASE -ne 'before-snapshot')
  { throw }` makes the hook enforce its own contract; or hodd could reject
  `manifest = true` on after-phase hooks at config load, if it does not already.
- **Dry runs still run before-snapshot hooks**, so `backup --dry-run` on a SQL host takes
  real COPY_ONLY backups of every database (and rewrites the stage). The README calls dry
  run "read everything, write nothing". Either the hook phase should be skipped or the
  README should say hooks run.
- **`register-task.ps1` does not check `-At` against `no-start-after`.** A task
  registered to start inside the maintenance window refuses every night. hodd knows the
  window; with finding 1 (or `check-config --json`) the registration can refuse it.
