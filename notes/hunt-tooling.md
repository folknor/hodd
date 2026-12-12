# Hygiene hunt: tooling and scripts

Scope: `ps/`, `hooks/`, `scripts/`, `.github/workflows/`, `benches/`, `brokkr.toml`,
`brokkr.d/`, `tools/hodd-verify/`, `tools/notes_drop.py`, `crates/hodd-test-fixture/`,
`crates/hodd-repo/src/bench*`, `crates/hodd-repo/src/verify*`, `crates/hodd/src/bin/`.

Before the findings: these copies already have an owner and do not need fixing.
`register-task.ps1`, `server-smoke.ps1` and `windows-e2e.ps1` all ask hodd for the event
source name and the task time limit (`check-config --event-source` / `--task-time-limit`)
instead of restating them. The interop versions file is shared by all three consumers.
The status field names the scripts read (`exit_code`, `commit`, `quality`, `cleanup`,
`vss_release`, `snapshot_id`, `run_id`, `writers[].phase/failure/consistency_unverified`)
all match `crates/hodd/src/status.rs` today. That is the pattern the rest of this report
measures against.

---

## 1. One value, one owner

### T1. Exit codes restated as bare literals in the lifecycle harness
`scripts/windows-lifecycle.ps1` asserts `Assert-Exit 20` (deadline), `Assert-Exit 21`
(hook timeout), `Assert-Exit 130` (interrupt) and `0`. The owner is
`crates/hodd/src/exit.rs` (`Exit::classification`). They agree today. Nothing ties them
together, and the operator-facing list of exit codes exists nowhere outside `exit.rs`.
README has no exit-code table and `docs/` is empty, yet the scheduled task's
`LastTaskResult` is exactly this number. Related: `0x41301`/`0x41303` (Task Scheduler
"running"/"not yet run") is restated in both `server-smoke.ps1` and `windows-e2e.ps1`.
*Enforce:* add a machine-readable export (`hodd check-config --exit-codes` printing
`name=code` lines, like `--event-source`) that the scripts read by name. Alternatively, a
Rust test can parse the `Assert-Exit N` literals out of the script and compare them with
`Exit`. Either is mechanical. A text rule alone cannot tell which code is meant.

### T2. Interop release pins parsed by three independent parsers, with asset naming restated in each
`scripts/interop-versions.env` is read by:
- `fetch-interop-bins.sh` (shell `.` sourcing: full shell semantics, quotes, comments);
- `crates/hodd/tests/rest_server.rs` (`split_once('=')`: no trimming, no quote or comment
  handling, so a CRLF checkout yields `0.20.0\r`. `.gitattributes` may guard that, but
  nothing states it);
- `windows-e2e.ps1` (`^[A-Z_]+=` filter + `ConvertFrom-StringData`: different escaping rules again).

Each consumer also spells the asset names on its own: `restic_${V}_linux_amd64.bz2`,
`rest-server_${V}_linux_amd64.tar.gz` in the shell script,
`rest-server_{}_linux_amd64/rest-server` in the Rust test, and
`${Name}_${Version}_windows_amd64.zip` in PowerShell. The download-and-verify step itself
exists twice: shell `gh release download` + awk SHA256SUMS parser, and PowerShell
`Invoke-WebRequest` (unauthenticated, so subject to GitHub rate limits) + regex parser.
*Enforce:* restrict the env file to a grammar all three can parse identically
(`^[A-Z_]+=[0-9.]+$`, checked by a textlint rule or a Rust test that reads the file
strictly). The asset-name copies are forced by the language boundary. A Rust test that
formats each name and greps for it in both scripts would keep them in step.

### T3. Pack writer queue depth restated as a literal in the bench report, and the cancel gate depends on it
`crates/hodd-repo/src/blob/packer.rs` builds the writer actor with a bare `1`
(`Actor::new(..., 1, ...)`). `bench/pipeline.rs` reports `"pack_queue_per_writer": 1` as
a literal, so the report would keep saying 1 after the real depth changed.
`bench/edges.rs::writer_backlogged` waits for `submitted_before_start.current >= 2`, which
holds only while the depth is 1 (one queued, one blocked sender). Changing the depth would
make the cancel scenario's gate mean something else, or time out after `GATE_TIMEOUT`.
*Enforce:* a named `pub(crate) const PACK_WRITER_QUEUE: usize` in packer.rs, read by
both the actor and the bench (report and gate threshold `PACK_WRITER_QUEUE + 1`). Type-level.

### T4. Repository on-disk layout restated in the Python generator
`benches/fixtures/backup-v1.py::clone_repository` creates `data`, `index`, `keys`,
`snapshots`, 256 `data/xx` shards and `config`. `repository_shape` re-lists
`snapshots`/`index`/`data`. The owner is `FileType`/`RepoLayout` in hodd-repo. The
`repository-layout-name-owner` textlint rule covers only `*.rs`, so this copy sits outside
the rule that exists for exactly this.
*Enforce:* better to remove the copy: have hodd (or a `hodd-bench clone-repo` subcommand)
write the empty repository from the fixture. If Python must keep it, extend the textlint
`paths` to `benches/**/*.py` with an explicit exception naming this one function. Then a
second copy cannot appear silently.

### T5. Default status path and state layout restated in tooling
- `backup-v1.py` `mutate` and `summarize` read `work / "state/status.json"`. That is the
  default from `config.rs` (`state_dir.join("status.json")`), and the generator relies on
  it by not writing a `[status] file`.
- `crates/hodd-repo/src/verify/fixture.rs::check_incremental` fabricates
  `state/status.json` with only `snapshot_id`, purely so the Python `mutate` step accepts
  it. A hodd-repo test thus forges a hodd-binary status file to satisfy a bench script.
- `windows-e2e.ps1` reads `$state\status.json` and `$state\runs`. `windows-cache.ps1`
  assumes `$state\cache\<one id>\snapshots\xx\<id>`. `windows-lifecycle.ps1` copies
  `status.json` and `runs`. `server-smoke.ps1` writes `[status] file = 'status.json'`,
  which is redundant with `state-dir = '.'`.

The owners are `Config::status_file`, `Config::runs_dir`, `Config::cache_dir` and the
cache layout in hodd-repo. Only the smoke script asks hodd (it scrapes `check-config`, see
T13).
*Enforce:* give `check-config` a machine-readable mode (`--json`) carrying `status`,
`state dir`, `runs dir` and `cache dir`, and make every script read it. Have `mutate`
take the parent snapshot ID as an argument instead of reading a status file. That removes
the forgery in verify/fixture.rs.

### T6. Config file format restated in nine generators
`version = 1` plus hand-written TOML tables appear in `backup-v1.py`, `server-smoke.ps1`
(`New-BackupConfig`), `windows-e2e.ps1`, `windows-lifecycle.ps1`
(`Write-FixtureConfig`), `windows-sql.ps1` (appended `[[hook]]`), `windows-cache.ps1`
and the e2e junction case (both string-replace an existing config:
`.Replace("state-dir = '$state'", ...)`, `.Replace("paths = ['$source']", ...)`), the
`hooks/sql-backup.ps1` header comment, and `bench-contracts.lua`. The owner is `config.rs`
(`SUPPORTED_VERSIONS`, `RawConfig`, `deny_unknown_fields`). The bench changelog already
records one break ("v5: Generate configs with the required hodd format version"), so this
has diverged once before.
The `.Replace` edits are the fragile part. If the base config's quoting or ordering
changes, `Replace` silently does nothing, and the derived config backs up the wrong
paths or shares the wrong state dir. The cache cases then assert on a run against the
original state directory.
*Enforce:* `deny_unknown_fields` already turns key typos into refusals at load, which is
good. To catch silent no-op replaces, the script should assert the text changed (or build
each config from one function with parameters). PowerShell has no build-time check here.
A `hodd check-config` run on every generated config (the smoke script does this; e2e does
it only for the base config) is the mechanical guard.

### T7. Smoke script restates the config schema's table list
`server-smoke.ps1::Get-TestProfile` allow-lists `[repository]`, `[repository.options]`,
`[backup]`, `[exclude]`, `[status]`, `[[hook]]` and re-parses TOML with regexes. It then
copies `[backup]` minus `state-dir|no-start-after` (a second list of keys) and drops
`[repository.options]`. A production config that needs `[repository.options]`, for
example TLS or REST options for the NAS, gets a test config without them, and the backup
steps then fail against the test repository for a reason unrelated to the test. A new table
added to `RawConfig` is refused by the smoke script until someone edits the list.
*Enforce:* have hodd derive the test config (`hodd check-config --derive-test-config
--repository URL --password-file ...` or similar), using the real parser, so the list
lives in `config.rs`. If it stays in PowerShell, nothing checks it.

### T8. restic path mapping (`C:\x` to `/C/x`) reimplemented five times
`'/' + $p.Substring(0,1) + $p.Substring(2).Replace('\','/')` appears in
`server-smoke.ps1::Restore-TestFolder`, `windows-e2e.ps1` (junction case), and twice in
`windows-sql.ps1`. The inverse (restore target join `drive + rest`) appears in smoke, e2e
and sql. The owner is hodd's snapshot path encoding (hodd-source / hodd-vss path helpers).
The Rust side has textlint rules (`drive-prefix-owner`) for exactly this. The scripts
have no equivalent. None handles UNC or verbatim inputs. Smoke uses `--iinclude` while
sql uses `--include`, an inconsistency in the same operation.
*Enforce:* one `ConvertTo-ResticPath` function in a shared dot-sourced module
(`smoke-compare.ps1` is already that module, see T21). A textlint rule over `ps/**/*.ps1`
and `scripts/**/*.ps1` matching `Substring\(0, 1\) \+` can route new copies to it.

### T9. Scheduled-task run-and-poll loop duplicated
`server-smoke.ps1::Invoke-SystemCheck` and the e2e "register and run scheduled backup as
SYSTEM" case each implement register, start, poll `LastRunTime`, `State -eq 'Ready'`,
`LastTaskResult -notin 0x41301,0x41303`, and finally stop and unregister. The comment
"Ready can be visible while LastTaskResult still says running" is duplicated word for
word. Timeouts differ (135 s vs 6 min) with no stated relation to the task's own limit
(2 min for the smoke task; for e2e, `max-runtime` 5m + 30 = 35 min, so the 6-minute poll
is the effective bound).
*Enforce:* a shared `Wait-ScheduledTaskRun` in the shared module. There is no mechanical
check beyond sharing.

### T10. Task path default `\hodd\` restated
`windows-e2e.ps1` sets `$taskPath = '\hodd\'` and relies on `register-task.ps1`'s default
`$TaskPath = '\hodd\'` matching, because it passes `-TaskName` but not `-TaskPath`.
*Enforce:* pass `-TaskPath $taskPath` explicitly. Then the copy is a parameter, not a coincidence.

### T11. Benchmark and verifier vocabulary spelled in several places with no tie
- Pipeline scenarios `steady|slow-head|slow-sink|cancel`: `brokkr.d/benches.toml`
  `choices`, `bench/pipeline.rs::Scenario::parse`, `bench-contracts.lua`. `hodd-bench`
  takes `scenario: String` instead of a clap `ValueEnum`.
- `cycles` bound 1..=64: `benches.toml` `max = 64` and `pipeline.rs` `ensure!((1..=64))`.
- Slow-sink default of 8 cycles: in `pipeline.lua`, while every fixture JSON carries its
  own `cycles: 64`. The per-scenario default lives in the Lua script, the per-fixture
  default in JSON, and the precedence (0 means "use fixture") is encoded in Rust.
- Fixture recipe names: `pipeline.rs` decides `nested` by matching the recipe string
  `"nested-v1"`. `nested-v1.json` and `pipeline-v1.json` are otherwise byte-identical
  apart from the name, so the nesting is not in the fixture at all.
- Verify cases: `verify.rs::CASES` and the `match case` in `run_case` (plus
  `count`/`pack_kib`/`compression` keyed again by case-name strings). A name in `CASES`
  without an arm fails at run time with "unknown case". An arm without a `CASES` entry is
  unreachable from the tool.
- `small-v1` file limit `65536`: `benches.toml` `max = 65536` and `small-v1.json` `files`.
- The "at most eight files" check in `backup.lua` restates `large-mixed-v1.json` `files: 8`.
*Enforce:* make `Fault` (or a `Case` enum with the per-case parameters as methods) the
only list, with `CASES` derived from it via `strum`-style iteration or a const array of
the enum. Make `Scenario` a clap `ValueEnum`. Put `nested: bool` in the fixture JSON.
The TOML/Lua copies are forced by brokkr's bench format. A bench contract test that
iterates the Rust enum's names (via `hodd-bench --list`) would keep them in step.

### T12. Supervisor deadline equals the bench harness deadline
`backup-v1.py` writes `max-runtime = "15m"`, and `benches.toml` sets `deadline = 900`
(15 min) for the whole bench, preparation included. A slow run therefore races: either
brokkr kills the iteration, or hodd exits 20 at about the same moment and the record says
"failed" for a different reason. Nobody chose the two values in relation to each other.
*Enforce:* derive one from the other, for example pass max-runtime into `prepare` as a
param computed in Lua from the deadline minus a margin. Not enforceable beyond that.

### T13. Operator text scraped as an interface
- `server-smoke.ps1` finds the status file by regex `^status\s+(.+)$` over the
  human-readable `check-config` report, whose layout `commands/report.rs` pads with
  `CONFIG_LABEL_WIDTH`. Renaming the label or changing the padding breaks the diagnostics
  collection silently: the `elseif` falls back to `hodd status --json`.
- `windows-lifecycle.ps1` asserts the debug log text `worker: running job for run`
  (also asserted in `tests/e2e.rs`). `windows-cache.ps1` asserts `using no cache` from
  `hodd-repo/src/repository.rs`. `windows-e2e.ps1` and `tests/rest_server.rs` both parse
  rest-server's `start server on` banner (a third-party string, forced).
- `verify.rs` matches production error text `"has no parent directory"` from
  `archiver.rs`.
*Enforce:* a `--json` check-config output (see T5) for the first. For log assertions,
either a shared constant (Rust side) or a textlint rule that pins the literal in both
places. The verify case could match on a dedicated `ErrorKind` or error variant instead
of text.

### T14. Event log name `Application` restated
`register-task.ps1` (create, and refuse a source under another log), `server-smoke.ps1`
and `windows-e2e.ps1` queries all spell `Application`. The Rust side does not name the
log at all, because the mapping is in the registry that `register-task.ps1` writes. So
the script is the de facto owner. That is fine, but `eventlog.rs` says only "Application
log" in prose.
*Enforce:* forced duplication across the boundary. `check-config --event-source` could
print `hodd Application` (source and log), so the scripts ask for both.

### T15. Backstop margin (30 min) restated in prose
The `register-task.ps1` header says "ExecutionTimeLimit = max-runtime + 30 min". The
owner is `supervisor.rs::BACKSTOP_MARGIN_MINUTES`. The script reads the number from hodd,
so behaviour cannot drift, but the comment can.
*Enforce:* reword to "max-runtime plus hodd's backstop margin" per the house rule on drifting specifics.

### T16. The empty-repository fixture's password lives only in the Python script
`benches/fixtures/empty-repo-v1.json` holds a key encrypted under
`"disposable benchmark password\n"`, a literal written by `backup-v1.py::prepare`. No
generator exists for the JSON, and no file says which password it was made with. If you
edit the literal, every backup bench fails at open with exit 12.
*Enforce:* put the password in the fixture JSON (it is disposable) and have `prepare` read it.

## 2. Values nobody can find, change, or trust

### T17. No index of the tooling's tunables; timeouts are bare literals everywhere
The scripts' tunables are scattered and unnamed:
- lifecycle: `Wait-Ready` 20 s, poll 30 ms, `Assert-Exit` 25 s, `Assert-Reaped` 5 s, fixture
  `max-runtime` 14 s/45 s, `cleanup-budget` 2 s, hook timeouts 10 s/35 s, 2048 excludes of 500
  chars (an unexplained load generator: presumably it fills the worker's stdin job so the
  `before-read` hang point is reached before the pipe drains; there is no comment);
- e2e: outer lifecycle 240 s, scheduled poll 6 min, rest-server readiness 50 x 200 ms,
  download timeouts 120 s/60 s, event window `+1000` ms;
- smoke: SYSTEM task limit 2 min, poll 135 s, event window 24 h;
- cache: reader 30 s/10 s;
- vss: DiskPart 15 s pause, 1024 MB VHDX;
- workflow: 60 and 45 min job timeouts;
- verify: watchdog 60 s (`hodd-verify/main.rs`), `GATE_TIMEOUT` 5 s, slow writer 100 ms,
  case sizes 1/128/2048, pack 32/128/4096 KiB;
- bench: `GATE_TIMEOUT` 10 s, `LEAVES_PER_GROUP` 16, tree pack 4 KiB, Rabin polynomial.
Their relations are implicit: `Assert-Exit` 25 s must exceed max-runtime 14 s + cleanup;
the 240 s outer budget must exceed the sum of eight cases; 60 s watchdog vs incremental
2048 files on a slow machine. When one is wrong you find out by a flaky CI run.
*Enforce:* at minimum, named variables at the top of each script, with the relation
written as an expression (`$exitWait = $runtime + $cleanup + 9`). Not mechanically enforceable.

### T18. hodd-test-fixture bakes the build host's absolute path into every binary that uses it
`TestDir::new` uses `env!("OUT_DIR")` at compile time. A relocated binary (a CI artifact,
or a `hodd-verify` copied elsewhere) creates scratch directories under the build
machine's path, or fails if that path does not exist on the running host. Likewise
`verify/fixture.rs` uses `env!("CARGO_MANIFEST_DIR")/../../benches/fixtures` (spelled
twice in the same file) and `rest_server.rs` `../../interop-bin`. For tests that is the
standard idiom. For `hodd-verify`, a tool, it means the binary only works inside the
checkout that built it. That is undocumented, though in practice it is only run via
`brokkr run`.
*Enforce:* `TestDir` could take its root from a runtime env var set by brokkr, with
OUT_DIR as the fallback. Not lintable.

### T19. hodd-verify README is stale about where scratch lives
The README says "Scratch repositories live under `target/verify`". `TestDir` actually
roots them at `OUT_DIR.ancestors().nth(3)/fixtures`, which is `target/<profile>/fixtures`
(or `target/<triple>/<profile>/fixtures`). The README also says "Python 3.11 or later"
but the verifier never runs the generator's `preflight`. On 3.10 it fails only inside the
`incremental` case at `hashlib.file_digest`, with a Python traceback.
*Enforce:* call `preflight` from `Fixture::prepare`. Reword the README to "under the
build directory, via hodd-test-fixture".

### T20. `[test] debug = true` contradicts AGENTS.md
`brokkr.toml` sets `[test] debug = true`. AGENTS.md says `brokkr test` "Always passes
`--release`" and offers `--debug` as the opt-in. One of them is wrong. Either the config
key does not mean what it reads as, or the documented default is stale.
*Enforce:* none. Settle the wording.

## 3. One channel, one implementation

### T21. The scripts' shared module covers only tree comparison
`ps/smoke-compare.ps1` is the only shared PowerShell code. Each script has its own
`Test-Case`/PASS/FAIL printer and its own native-call wrapper (`Invoke-SmokeHodd`,
`Invoke-LoggedHodd`, `Invoke-Native`, `Invoke-ConfigProbe`), with different
`$LASTEXITCODE` handling and logging: smoke merges stderr into stdout (`2>&1`), e2e
splits stderr to numbered files, and register-task splits only when `-LogDirectory` is
given. The `PASS`/`FAIL` line format differs too ("FAIL $step - ..." with
`Out-String`, vs "FAIL $Name - ...", vs vss's bare "FAIL VSS $mode - cargo exited"). The
e2e script dot-sources `ps/smoke-compare.ps1` twice, inside two test cases.
*Enforce:* one `ps/hodd-test.psm1` module (case runner, native invocation, task polling,
restic path mapping, status reading). Nothing mechanical beyond the module itself, but a
textlint rule on `LASTEXITCODE -ne 0` outside the module would route new copies.

### T22. Bench report failure turns a committed backup into a fatal result
`worker.rs` (bench-harness, Linux): after the snapshot is committed, a failure writing
`HODD_BENCH_WORKER_REPORT` returns `fatal(...)`. The status then reports a fatal outcome
for a run whose snapshot exists. This is bench-only, but it is a measurement seam changing
production result semantics. The env check is `var_os(...).is_some()`, so an empty value
enables counting and then fails the write.
*Enforce:* log and continue, or write the report from the supervisor side. No rule.

### T23. hodd-verify output mixes channels
`run()` writes RUN/PASS to stdout and FAIL to stderr (`eprintln!`), and `verify.rs`
writes progress lines (`"  pack writer panic propagated..."`) to stdout from inside
hodd-repo. `hodd-repo` is the crate the worker links, and the clippy `disallowed-macros`
rule exists because worker stdout is the protocol. `writeln!(io::stdout())` sidesteps
that rule. It is harmless while `verify-pipelines` stays out of the hodd binary, but see
T26: with `--all-features` it is in.
*Enforce:* return the observation in the case result and let the tool print it. A
textlint rule for `io::stdout\(\)` under `crates/hodd-repo/src/` would hold it.

## 4. Errors

### T24. fetch-interop-bins.sh cannot recover from a bad cached asset
The asset is downloaded only `if [ ! -f "$bin/$asset" ]`, and verification then fails.
A truncated or tampered cached asset makes every later run fail with "SHA-256 mismatch"
until someone deletes it by hand, and the message does not say so.
*Enforce:* on mismatch, delete and re-download once, or download into `$scratch` and
move after verifying. No rule.

### T25. Script failures that shed or swallow
- `windows-vss.ps1`: if VHDX setup fails, it still runs the VSS tests, which then fail on
  the missing `HODD_VSS_MOUNT_FIXTURE` env var with a Rust `VarError`. That reports two
  failures for one cause, and the second names no fixture.
- `register-task.ps1` registers the task before the event source. If source creation
  throws (source under another log), the task is already in place and the script exits
  with an error, leaving a half-configured host. Re-running is idempotent, but the order
  is backwards for a refusal.
- `server-smoke.ps1` and `windows-e2e.ps1` use `-ErrorAction SilentlyContinue` on
  `Get-WinEvent`, so a malformed XPath (for example a provider name with a quote,
  guarded only in smoke) produces an empty export with no message.
- `sql-backup.ps1` writes `kind` and `db` into the manifest. `hooks.rs::ManifestFile`
  reads only `path` and `size`, without `deny_unknown_fields`, so those fields are dead
  (see section 10). A misspelt `path` or `size` is still refused as a missing field, but
  an extra or misspelt optional field is accepted silently: the contract is one-sided.
*Enforce:* none, beyond reordering and failing fast.

## 5. Policy invented per call site

- **SHA-256 release verification** twice, in shell and PowerShell (T2).
- **Readiness polling** reimplemented in every script (rest-server banner, task state,
  marker files, cache reader marker, `Wait-Ready`), each with its own interval and budget (T17).
- **Cleanup on the error path**: e2e kills rest-server and unregisters the task in
  `finally`. Smoke unregisters its task but leaves `$work` (including the step configs
  and DPAPI password files) on disk by design ("The zip, scratch files, and restore
  remain"). vss detaches VHDXs but leaves `$root`. The lifecycle harness kills only the
  PIDs it observed. Each script chose its own policy.
- **Config derivation**: string replace (e2e and cache), regex sectioning (smoke), and
  fresh templates (lifecycle, Python), three methods for the same job (T6, T7).

## 6. Ambient dependencies

- `verify/fixture.rs` runs `python3` from `PATH` with no version check (T19).
- `bench/pipeline.rs` hard-codes the source root `/bench` or `C:\bench` twice in the same function.
- `windows-e2e.ps1` and `windows-vss.ps1` create roots under `$env:SystemDrive`. Smoke
  creates `$env:ProgramData\hodd-smoke-<guid>`. The ProgramData placement is deliberate
  (ACL), but it is never cleaned (above).
- `register-task.ps1 -At` is parsed with the current culture by
  `New-ScheduledTaskTrigger`. `22:00` is safe, but a 12-hour locale input is not validated.
- `tools/notes_drop.py` uses `read_text()`/`write_text()` with no encoding, so
  locale-dependent. All notes are UTF-8.

## 7. Shared state and locking

### T26. Instrumented code is what every test and the Windows CI exercise
`brokkr test` defaults to `--all-features`, and the workflow runs `cargo test --workspace
--all-features`. With workspace feature unification, `hodd-repo` is then built with
`bench-harness` and `verify-pipelines` for every test, including the `hodd` binary the
e2e tests spawn. Under `bench-harness` the pack writer loop takes a different code path
(`load.run(|load| fwh.process(load), |_| 0).yielded().consume()` instead of
`fwh.process(load)`), and every pipeline item gets a `Work` wrapper whose `Drop` touches a
global `OnceLock<Mutex<_>>`. The same wrapping appears in `archiver.rs` and
`pipeline.rs`. The shipped configuration (no features) is therefore compiled by the
`windows-msvc-shipped` lint sweep and by the release build, but its tests run only in
the e2e script's three `cargo test -p hodd-repo --lib <filter>` invocations (no
`--all-features`). That is probably accidental. The cfg-alternate bodies are exactly
where a regression would hide.
*Enforce:* add a test pass without features (a `brokkr check` sweep, or CI `cargo test
--workspace` without `--all-features`). Alternatively, make the instrumentation zero-cost
types that exist in both builds, so there is no alternate body (one code path, a no-op
`Work` when disabled).

### Other shared state
- `bench/edges.rs` keeps process-global state in `OnceLock<Mutex<Measurements>>`.
  `enable()` errors on a second call, which makes `run_pipeline` single-use per process.
  That is documented for `hodd-bench`, but nothing marks it on the function.
  `Ticket::transition`/`release` do unchecked `usize` subtraction
  (`sink.retained - self.bytes`). A stage handing a ticket over between `enable` and the
  first `track` cannot happen, but the safety rests on call order.
- `verify.rs` routes `ACTIVE` probes through a `thread_local!`, but `tree_item` and
  `walk_finished` are called from whatever thread the archiver runs them on. This works
  only if those hooks run on the thread that called `archive`. Nothing states or checks
  that. If the tree archiver moves to a worker thread, the order and walk-finished checks
  silently see `None` and record nothing: `check_order` would then fail with "wrong number
  of tree handoffs" rather than pass, but `data_writes_after_walk` would read `false`
  everywhere and change the meaning of the PackWrite/FinalWrite gates.

## 8. Unbounded growth

- `TestDir` leaves `<pid>-<n>` directories behind when a process is killed (the
  hodd-verify watchdog kill, a `--test-threads` panic abort). Nothing sweeps
  `target/<profile>/fixtures`.
- `server-smoke.ps1` creates a fresh `ProgramData\hodd-smoke-<guid>` on every run
  (configs, DPAPI password files, logs, zip) and never removes it. Repeated smoke runs on
  a production server accumulate encrypted copies of the test repository password.
- `sql-backup.ps1` documents its own bounded growth (one `.bak` per database ever seen;
  partials only from killed runs). That is deliberate and documented.
- `fetch-interop-bins.sh` keeps every downloaded asset version in `interop-bin/`. After a
  pin bump the old versions stay forever. That is minor, and the directory is owned.

## 9. Secrets in diagnostic output

- `windows-e2e.ps1` puts the repository password in `$env:RESTIC_PASSWORD` for the rest
  of the process. Everything launched afterwards inherits it: the lifecycle harness via
  `Start-Process` and, through it, hodd and its hooks. hodd scrubs hook environments
  (the `HODD_TEST_PRIVATE` probe proves it), so it does not reach the hooks, but it does
  reach the cargo test runs. It is a disposable password, so this is a pattern smell, not
  a leak. Use `--password-file` or set the env only around restic calls.
- `server-smoke.ps1` keeps a transcript of the whole run (`Start-Transcript`) and zips it.
  `$secretText` is piped, not echoed, and `Remove-Variable` runs in `finally`, which is
  good. The zip includes `production-status.json` and up to 24 h of hodd events, which
  `status.rs` documents as possibly holding personal data (paths, host). The README says
  the zip goes into tickets. Nothing warns the operator what it contains.
- `register-task.ps1` passes only exe, config path and minutes on the command line, as
  its header says. Correct.

## 10. Code that is no longer load-bearing

- **`kind` and `db` in the SQL hook manifest**: written by `sql-backup.ps1`, never read
  (`ManifestFile` has only `path` and `size`). Evidence: grep of `hooks.rs`; no other
  manifest reader exists.
- **"Unproven until run on Windows"** (`register-task.ps1` header) and **"Unproven until
  run on a SQL host"** (`sql-backup.ps1`): the workflow now runs both (the e2e scheduled
  task case and the SQL job). The claims were true when written and are stale now, at
  least for a disposable runner.
- **`[status] file = 'status.json'`** in the smoke config is redundant with `state-dir = '.'`.
- **The `-LogDirectory` branch in `register-task.ps1`**: a CI-only seam in the production
  script. It replaces the task action with a pwsh wrapper that redirects output. The
  production path (`New-ScheduledTaskAction -Execute $Exe`) is therefore the one CI does
  not register. CI proves the wrapper, not the shipped action.
- **`nested-v1.json` vs `pipeline-v1.json`**: identical payloads; the file exists only to
  carry a different name (T11).
- **Duplicate NTFS test runs**: e2e runs `cargo test -p hodd-repo --lib` for
  `atomic_file_tests`, `backend::cache::tests` and `backend::layout::tests` on the same
  runner, after the workflow's workspace step already ran them on the same NTFS volume.
  The only difference is the feature set (T26). If that is the point, say so. Otherwise
  delete them.
- **`HODD_FAKE_WORKER_HANG`/`MARKER` seam** is compiled into every non-Windows `hodd`
  build (`cfg(any(not(windows), feature = "windows-test-worker"))`). Linux builds are
  test-only today, so this is acceptable, but it is a test seam in the production
  `worker.rs` gated by platform rather than by a feature.
- **`hodd-bench` lives in `crates/hodd/src/bin/`** but uses only `hodd_repo::bench`. It
  pulls in all of hodd's dependencies and needs a hodd feature that exists only to forward
  to `hodd-repo/bench-harness`. It belongs beside `hodd-verify` under `tools/`.
- **`tools/notes_drop.py`** is live: the `notes/hygiene-*.md` and `notes/bugs.md`
  documents it targets exist. Its section regex ends at the next `^## `, so it would cut
  a section at a `## ` line inside a fenced block.

## 11. Where the tooling assumes it runs, and what it writes

- **`hodd-test-fixture` writes into Cargo's build output directory**
  (`target/<profile>/fixtures`, found by walking three levels up from `OUT_DIR`). This is
  the case question 11 names directly. The `owned-temporary-paths` textlint rule routes
  every test and tool to it, so all scratch for the workspace lands in a directory Cargo
  owns: `cargo clean` destroys it mid-run, and it survives in caches. The `nth(3)` walk
  also assumes Cargo's classic layout. Cargo's `build-dir` split, or any layout change,
  moves the root somewhere else silently, or fails with "unexpected Cargo OUT_DIR". Better
  owner: a project-owned scratch directory (for example a gitignored `.scratch/` at the
  workspace root, created and owned by hodd-test-fixture), or `CARGO_TARGET_TMPDIR`,
  which Cargo provides to integration tests for exactly this purpose (though not to
  `--lib` tests or tools). Note the rule also does not cover `tools/**/*.rs`
  (`paths = ["crates/**/*.rs"]`). hodd-verify uses TestDir anyway, but nothing requires it to.
- **`fetch-interop-bins.sh`** writes only into `interop-bin/` (its own, gitignored),
  including the `mktemp` scratch. Correct.
- **Python bench generator** writes into brokkr's `scratch()`/`output()` paths passed in.
  Correct. Under verify it writes `fixture.toml` into the TestDir, a config nothing reads.
- **`windows-e2e.ps1`** creates `C:\hodd-e2e-<guid>`, and `windows-vss.ps1` creates
  `C:\hodd-vss-<guid>` with VHDX images. Both are on disposable runners and neither is
  removed. On a non-disposable box (the scripts carry no guard against running there)
  they accumulate. The e2e script also registers an event source `hodd` (via
  register-task) and leaves it registered.
- **`windows-sql.ps1`** installs SQL Server via Chocolatey at a pinned version
  (`2022.16.0.20260305`) spelled inline. This tool pin lives outside
  `interop-versions.env`, the file that exists for pins.
- **Workflow**: actions are pinned by tag (`checkout@v7`, `upload-artifact@v7`,
  `download-artifact@v8`), not by SHA, and the Rust toolchain is whatever the
  `windows-2022` image ships (no `rust-toolchain.toml`). The runner OS is pinned
  deliberately (commented). The toolchain is not, so a Windows CI break can come from the
  image's toolchain update rather than from the code.
- **Bench and verifier require Linux procfs** (`/proc/self/status` VmHWM,
  `/proc/self/task`). Both check and refuse. Good.

## Enforcement already available but not applied to this scope

The build's textlint rules cover only `*.rs`. Every script copy above (layout names,
drive-prefix handling, exit codes, `0x41301`, restic path mapping, `LASTEXITCODE`
wrappers) sits outside them. Nothing lints the PowerShell itself: no PSScriptAnalyzer, no
parse check. A syntax error in `register-task.ps1` or `sql-backup.ps1` surfaces only when
the Windows workflow is dispatched by hand. A Linux-side `pwsh -NoProfile -Command
[System.Management.Automation.Language.Parser]::ParseFile(...)` step in `brokkr check`
(where pwsh is installed), plus textlint `paths` extended to `ps/**/*.ps1`,
`scripts/**/*.ps1`, `hooks/**/*.ps1` and `benches/**/*.py`, would bring this scope under
the same regime as the Rust code.
