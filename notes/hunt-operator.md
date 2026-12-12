# Hygiene hunt: operator surface

Scope: `crates/hodd/src/` `cli.rs`, `main.rs`, `commands.rs`, `commands/report.rs`,
`config.rs`, `status.rs`, `journal.rs`, `eventlog.rs`, `logging.rs`, `password.rs`,
`hooks.rs`, `exit.rs`, `units.rs`, `vss.rs`, `rest.rs`, `repo.rs`, with reads into
`supervisor.rs`, `lock.rs`, `worker.rs`, `ps/register-task.ps1`, `README.md`, `e2e.rs`,
`brokkr.toml` and `clippy.toml`.

Each finding ends with **Enforce:**, which says whether the fixed form can be held
mechanically and by what.

---

## 1. One value, one owner

### 1.1 The state directory layout has six owners and no map
The names inside `[backup] state-dir` are spelled in whichever module first needed each one:
- `config.rs`: `"status.json"` (default status file), `"runs"` (`runs_dir`), `"cache"` (`cache_dir`)
- `lock.rs`: `"run.lock"` (`lock_file`)
- `journal.rs`: `"runs.jsonl"`, plus `TEMP_PREFIX = ".runs.jsonl.tmp-"`. It derives the root from `lock.state_dir()`, while everything else uses `cfg.state_dir`, so the root itself has two sources.
- `status.rs`: `RESERVED_PREFIX ".hodd-status."`, `LOCK_NAME`, `TEMP_PREFIX`
- `password.rs`: `".hodd-password.tmp-"`
- `hooks.rs`: `<name>.log` and `<name>.manifest.json` under `runs/<run_id>`

Nothing lists the whole layout, so config validation cannot check against it (see 4.1, a real collision bug that follows from this). The PowerShell harnesses (`scripts/windows-lifecycle.ps1`, `windows-e2e.ps1`, `ps/server-smoke.ps1`) restate `status.json` and `runs` on their own. That copy is a cross-language boundary, but nothing keeps it in step.

**Fix:** one `StateLayout` type, built from `Config`, that owns every name and temporary prefix. The journal, lock, status, hooks and cache would take paths from it, and config validation would check status and password paths against `StateLayout::reserved()`.

**Enforce:** a textlint rule over `crates/hodd/src` for the literals `"runs.jsonl"`, `"run.lock"`, `"status.json"`, `"cache"`, `"runs"` and `.tmp-`, excluding the layout module. This is the same shape as the existing `repository-layout` rule. The PowerShell copies could be checked by an e2e test that asserts the layout names hodd reports (for example a `check-config` line) against what the scripts read.

### 1.2 The durable "temp file, sweep leftovers, replace" policy is implemented three times, and the copies have diverged
- `status::write` with `remove_leftover_temps`: logs `read_dir` failures, logs per-entry errors, and reports a failed temp removal in the error chain ("also failed to remove temporary status file").
- `Journal::replace` with `remove_temps`: silently ignores a `read_dir` failure (`let Ok(entries) = ... else return`), uses `entries.flatten()` so per-entry errors vanish, and drops a failed temp removal (`_ = std::fs::remove_file(&tmp)`). It treats `NotDurable` as a warning or an error depending on a flag.
- `password::store`: retries in a loop on `AlreadyExists` (the other two fail on `create_new`), discards the removal error on `NotPublished`, never sweeps leftovers at all (see 8.2 and 9.1), and always returns `NotDurable` as an error.

The divergences are fact, not prediction: three different leftover policies, three different removal-error policies and two different collision policies for the same operation.

**Fix:** one `durable::publish(dir, prefix, bytes, Durability)` helper, owned next to `hodd_repo::durable::replace_file`, that owns the sweep, the temporary naming (prefix plus `RunId`), the cleanup on error and the `NotDurable` policy.

**Enforce:** a textlint rule for `replace_file(` outside the helper, plus a structural test that every temporary prefix is swept by its owner.

### 1.3 Enum string forms are hand-spelled next to serde's own spelling
`status::Commit`, `status::Cleanup`, `journal::State` and `journal::Quality` each derive `Serialize` with `rename_all = "kebab-case"` and also carry a hand-written `Display` match with the same strings. `hooks::phase(HookWhen)` does the same against `HookWhen`'s serde names. `Commit` and `State` share `committed`, `not` and `unknown` as two separate enums with separate spellings.

The copies agree today, but nothing ties them together. A renamed variant changes the JSON while the log line, `status` text output, `HODD_PHASE` and `check-config` output keep the old word.

**Fix:** derive both forms from one source, either `strum` with serialize and display from the same attribute, or `Display` implemented by serializing to a string. Fold `Commit` and `State` together or make one convert from the other.

**Enforce:** a unit test per enum asserting `to_string() == serde_json::to_value()` for every variant (`strum::IntoEnumIterator` makes it total). The derive route makes the bad spelling unrepresentable.

### 1.4 The default config path is spelled in three places
- `config::default_path` (`C:\ProgramData\hodd\hodd.toml`, and `/etc/hodd/hodd.toml` on Unix)
- `ps/register-task.ps1` (`[string]$Config = 'C:\ProgramData\hodd\hodd.toml'`), and likewise `$Exe`
- `README.md`, which is documentation and is acceptable

The script already asks hodd for the task limit and the event source so that the two cannot drift. The config path is the one value it still restates.

**Fix:** a `hodd check-config --print-default-config` (or make `--config` optional in `register-task.ps1` and let hodd resolve it).

**Enforce:** the same "ask hodd" pattern the script already uses for the event source. Nothing mechanical holds the PowerShell copy otherwise.

### 1.5 The task-limit margin is restated in prose
`BACKSTOP_MARGIN_MINUTES = 30` lives in `supervisor::task_time_limit_minutes`. The header comment of `register-task.ps1` says "ExecutionTimeLimit = max-runtime + 30 min". The script computes nothing itself, so behaviour cannot diverge, but the comment will go stale.

**Fix:** reword the comment to "max-runtime plus hodd's backstop margin (`check-config --task-time-limit`)".

**Enforce:** not mechanically. It is prose.

### 1.6 The `HODD_FAKE_VSS*` and `HODD_FAKE_WORKER_*` environment names are spelled at every use
`vss.rs` reads `"HODD_FAKE_VSS"`, `"HODD_FAKE_VSS_SHADOW"` and `"HODD_FAKE_VSS_LOG"` as literals, and its error text repeats the name. `tests/e2e.rs` spells the same names about 20 times. `worker.rs` reads `HODD_FAKE_WORKER_HANG`, `HODD_FAKE_WORKER_MARKER` and `HODD_BENCH_WORKER_REPORT` (the last one twice).

The resolution rule ("unset means unavailable, other values fail") lives only in `FakeSpec::from_env` and in the module doc, which restates it.

**Fix:** `pub const` names in one test-seam module, which `e2e.rs` imports (or which a `hodd_test_fixture` re-exports).

**Enforce:** a textlint rule for `"HODD_[A-Z_]+"` outside the owning module. `hooks.rs` already does this for its own `ENV_HODD_*` names and tests the PowerShell hooks against them; that is the model.

### 1.7 REST option defaults and the `retry` grammar
`DEFAULT_RETRY` and `DEFAULT_TIMEOUT` are owned by `rest.rs`, and `config.rs` reads them through `RestOptions::default()`. That part is good. But the grammar for `retry` (`default`, `false`, `off` or a number) lives in `config::resolve_backend_options`, the option-name list is restated in `RawRestOptions`, in `RestOptions` (serialized to the worker with its own `kebab-case` names) and in the doc comment on `RepositoryConfig::options`. The doc comment will drift first.

**Enforce:** a test that parses a table containing every `RestOptions` field name round-trips. `deny_unknown_fields` on both sides already catches additions on one side only at runtime.

### 1.8 The repository location is held twice in `Config`
`Config.repository.url` (a string, rewritten in `parse` to name the resolved local directory) and `Config.repository_location` (the parsed form) describe the same value. `init` uses `repository_location.backends(...)`. `snapshots` and the supervisor pass `repository.url` to `repo::open`, which parses it again with `RepoLocation::parse`. `parse` has to keep the two in step by hand (the `raw.repository.url = format!("local:{}", ...)` rewrite).

**Fix:** keep only `RepoLocation`, give it a `Display` or `to_job_string()` for the worker job, and make `repo::open` take `&RepoLocation`.

**Enforce:** the type change makes the second copy unrepresentable.

### 1.9 The `"-"` placeholder for an absent quality is spelled twice
`report::status` and the supervisor's final `run ... finished` log line each spell `map_or_else(|| "-".into(), ...)`. This is tiny, but it is the same rendering owned twice.

**Enforce:** a `Display` wrapper for `Option<Quality>`.

---

## 2. Values nobody can find, change, or trust

### 2.1 There is no answer to "what can I tune?"
The README's example config shows `max-runtime`, `no-start-after`, `vss`, `vss-writers` and `timeout`. It does not mention `cleanup-budget` (default 15m), `vss-cleanup-timeout` (5m), `state-dir`, `tags`, `[repository] options` (`timeout` 600s, `http-connect-timeout`, `retry` 5), the hook `timeout` default (1h), `on-failure`'s default (`abort`), `password-format`'s default (`dpapi`), or `[status] event-log`'s default (off). The only complete list is the serde structs in `config.rs`, whose defaults are hidden in `d_*` functions.

Fixed knobs an operator might reasonably want are not configurable and not documented:
- `hooks::KEPT_RUN_DIRS = 30`
- `HOOK_REAP_TIMEOUT = 5s`
- `status::LOCK_WAIT = 5s`
- `journal::COMPACT_SLACK = 64`
- `supervisor::REAP_TIMEOUT = 120s`
- `BACKSTOP_MARGIN_MINUTES = 30`
- the REST backoff (1s doubling to 60s)
- `eventlog::MAX_MESSAGE`

Exit codes (`exit.rs`) and event IDs 1000 to 1003 (`eventlog.rs`) are what monitoring consumes, and neither is in `README.md` or `docs/`.

**Fix:** a `docs/` configuration reference generated from (or tested against) the config structs, an exit-code and event-ID table, and `check-config` printing every effective value including defaults. Today it prints neither budgets nor REST options.

**Enforce:** a test that every field of `RawConfig` and its subtables appears in the reference document. `check-config` output can be pinned by a golden test.

### 2.2 Config values validated only at the moment of use
- **VSS writer names** (`vss-writers = ["SqlServerWritr"]`): `config.rs` checks only for blanks ("checked against the live VSS inventory"). `check-config` never resolves them, so a typo surfaces at the first scheduled backup as a VSS failure (exit 22), not at `check-config`. `vss-test` would catch it, but `check-config` is the advertised validator.
- **Hook programs**: deliberately not checked ("Files may be provisioned by the time a hook runs"). `check-config` could still warn when the program does not resolve. Today a typo in `pwsh.exe`'s path is first seen at 22:00 as a failed hook that aborts the run.
- **The state directory and status file directory**: `check-config` does not check that they are creatable and writable by the task account. The first backup finds out.
- **`vss-cleanup-timeout` against `cleanup-budget`**: not cross-checked. `vss-cleanup-timeout = "1h"` with `cleanup-budget = "15m"` is accepted and silently clamped by the run deadline.
- **Hook `timeout` against `max-runtime`**: accepted when larger and silently clamped. That may be intended, but `check-config` does not say so.
- **`[repository] host`**: rejected only when blank. It is neither trimmed nor lower-cased, while the machine-name fallback is both (`snapshot_host`). `host = "DB "` therefore selects a different parent chain from the fallback for the same machine. Validate it into one canonical form or refuse non-canonical input.
- **Tags**: commas and the run prefix are refused, but an empty tag `""` is accepted.

**Enforce:** each of these is a unit test on `Config::parse` or `check_config`. A `check-config` that resolves VSS writers needs Windows, so on Linux only the code path can be held.

### 2.3 Values with no injection point
- **REST backoff**: the 1s start and 60s cap are hard-coded inside `rest::retry`. Tests with `retry: 3` wait 1 + 2 + 4 seconds of real time (`rest.rs` tests at `retry: 1/2/3`). Make the schedule a field of `RestOptions` (not configurable, just injectable), or a parameter of `retry`.
- `status::LOCK_WAIT` (5s): `write_waits_for_the_status_lock_and_then_fails` waits the full 5s.
- `HOOK_REAP_TIMEOUT`, `KEPT_RUN_DIRS` and `COMPACT_SLACK` are consts. The tests loop `COMPACT_SLACK` times to reach them.

**Enforce:** not mechanically. The rule is "constants that bound waits are parameters of the function that waits", which review has to hold.

### 2.4 `status` and every other subcommand need a fully valid config
`status`, `snapshots` and `password set` all call `Config::load`, which validates roots, compiles excludes and resolves hook paths. A config edit that breaks an exclude preset, for example, makes `hodd status --max-age 24h` (the monitoring check) fail with exit 1 and a parse error. Monitoring cannot tell that from "backup is stale" (see 4.5).

**Fix:** a lighter `Config::locate` for the commands that need only the status path or the repository and password, or distinct exit codes.

**Enforce:** a test that `status` succeeds with an otherwise invalid `[exclude]`.

---

## 3. One channel, one implementation

### 3.1 Log lines have no timestamp
`logging::Stderr` writes `hodd[pid] level: msg`. Scheduled runs with `-LogDirectory` (`register-task.ps1`) redirect stderr to `hodd-scheduled-backup.stderr.txt`, and nothing in that file says when a line happened. A six-hour run cannot be diagnosed from it (when did the hook start, how long was the retry storm). The only times are in `status.json` (start and finish) and in the one `no-start-after` line that prints `now`.

**Fix:** a UTC timestamp prefix (the clock read in `logging`, marked with an `#[expect]` as `clippy.toml` asks).

**Enforce:** a unit test on the formatter.

### 3.2 Run identifiers are inconsistent across lines
Some supervisor lines carry `run {run_id}:` (`started`, `no-start-after`, `writing status`, `compacting the journal`, `finished`). Many do not: `parent snapshot {p}`, `no hodd parent: reading all files`, `hook {} ({})`, `snapshot {id} saved`, `state directory bound to repository {id}`, the VSS shadow copy lines, `rest::retry`'s `REST error {e}, retrying`, and `status::remove_leftover_temps`. Two hodd runs on different state directories share the same Application log and the same console, and the pid is the only key.

**Fix:** put the run id in the logger itself (a context set once by the supervisor and the worker, prefixed by `logging`), not at each call site.

**Enforce:** once the logger owns it, a textlint rule against `"run {"` in format strings.

### 3.3 The verbosity doc is wrong, and the noise floor covers one crate
- `cli.rs`: "More log output (repeat for debug)". In fact `-v` is debug and `-vv` is trace (`logging::set_verbosity`).
- `logging::Stderr::enabled` floors only the `hodd_repo` target at warn. At `-v`, every other crate that logs through `log` (reqwest, rustls, and the hyper and h2 internals reqwest bridges) logs at debug too, so `-v` floods the console with transport chatter. The floor is a hard-coded target prefix. A filter table owned by `logging` (`hodd_repo`, `reqwest`, `rustls`, `hyper` at warn unless `-vv`) would be one place to change it.

**Enforce:** a unit test on `enabled` per target.

### 3.4 Status, event log and `status` text are three renderings of one record
`report::status` formats a hand-picked subset of `Status` (host, run, result, snapshot, last ok, errors, warnings, unresolved). It omits `cleanup` detail, `vss`, `vss_release`, hooks, artifacts, writer findings and `repository_id`. The event log carries the JSON, and the supervisor's final log line is a third, smaller rendering. A field added to `Status` silently reaches only JSON consumers.

**Enforce:** a test that iterates `serde_json::to_value(Status)` keys and asserts each has a rendering or an explicit exemption in `report::status`.

### 3.5 The event-log overflow notice names the wrong file
`eventlog::message` falls back to `{"message":"Event status exceeds the size limit; see status.json"}`. The status file is configurable (`[status] file`), so on any host that sets it, the notice points at a file that does not exist. It also drops `run_id`, `exit_code` and `host`, which are what an operator needs to find the run.

**Fix:** pass the status path and keep the identifying fields.

**Enforce:** a unit test with a non-default path.

### 3.6 Refusals at admission are invisible to monitoring
A held run lock (exit 11), a `no-start-after` refusal (exit 1), a config parse failure (exit 1), and a run ID generation failure all return before any status write. `eventlog` says "Runs that return before publishing status send no event." With `event-log = true`, the Application log is silent on exactly the nights the task was refused (for example, a config edit broke parsing: no backups and no events until `--max-age` fires).

**Fix:** write a minimal event (source plus exit code plus message) for refusals. It needs no status file.

**Enforce:** an e2e test (Windows only for the event itself, or a fake event sink on Linux).

### 3.7 Direct stderr and stdout writes
All are sanctioned, but note them:
- `password::read_new` writes the prompt to stderr directly. The module comment in `commands.rs` names it as the sanctioned exception.
- `report.rs` writes stdout with `writeln!(io::stdout())`. That is the operator channel, so it is fine. The `clippy.toml` comment already notes that direct `io::stdout()` writes are not caught by `disallowed-macros`, so nothing stops a `writeln!(io::stdout())` in `worker.rs` or `hodd-repo`. A textlint rule for `io::stdout()` outside `commands/report.rs` (and the worker protocol writer) would close what the comment admits is open.

### 3.8 Error-level inconsistency for the same class of event
A failure to write the status file is `log::error!`. A failure to compact the journal is `log::warn!`. A failed journal temp cleanup is silent (1.2), while a failed status temp cleanup is a `warn` plus an error-chain entry. These are the same class of housekeeping failure at three severities.

---

## 4. Errors

### 4.1 A status or password file can clobber the journal or the run lock (bug)
`Config::parse` refuses status and password names under `.hodd-status.`. It does not refuse `[status] file = "runs.jsonl"`, `"run.lock"`, a path under `runs/` or `cache/`, or a `password-file` equal to the status file. With the default `state-dir` (the config directory), these are reachable from a config-relative path:
- `[status] file = 'runs.jsonl'` makes every status write replace the journal, losing unresolved runs and the repository binding. The next run sees an unreadable, unbound journal.
- `file = 'run.lock'` replaces the lock file inode under a held lock.
- A status file under `runs/<id>` is deleted by `prune_run_dirs`.
- `password-file = 'status.json'`: the first status write destroys the password.

This follows directly from 1.1: no owner knows the full layout.

**Enforce:** a unit test per reserved name once `StateLayout::reserved()` exists.

### 4.2 Two hook names that differ only in case share a log on Windows
Hook names are validated as `[A-Za-z0-9_-]` and checked for duplicates case-sensitively (`hooks.iter().any(|x| x.name == h.name)`). On Windows, `SQL` and `sql` map to the same `sql.log` and `sql.manifest.json`, so the second hook truncates the first's log. Reserved device names (`con`, `nul`, `aux`, `prn`, `com1`, `lpt1`) also pass validation and become `con.log`. On Windows versions that still treat device names with an extension as devices, the hook's output goes to the device and `File::create` may fail or write nowhere. This is unproven, since it is Windows-only.

**Fix:** compare names case-insensitively and refuse device names.

**Enforce:** a unit test on `Config::parse`.

### 4.3 `snapshots` and `init` lose the exit-code classification that `backup` has
`backup` probes the repository and maps a definitive 404 to exit 10 and 401 or 403 to a named message. `snapshots` goes straight to `repo::open`, whose `classify` knows only `WrongPassword`. A missing repository is exit 1 with hodd-repo's open error. `init` maps everything to `anyhow!(e.display_log())`, then exit 1.

The same condition gets different exit codes from different subcommands: the classification is a per-call-site policy (see 5.3).

### 4.4 `repo::open` returns `(Exit, String)`
The error chain is flattened to a string at the boundary (`e.display_log()`, `format!("{e:#}")`), so callers cannot downcast, and any later added context is string concatenation. `RepoLocation::probe` returns the same shape. This works today, but it is the stringly-typed pattern that makes "what failed, for which subject" a property of each format string.

**Fix:** a typed `OpenError { exit, source }`.

### 4.5 `status --max-age` conflates "stale" with "broken"
An unreadable status, an unparsable config, no `last_success`, a stale backup, a future timestamp and an unsupported status version all exit 1 (`Exit::Fatal`). The doc on `fn status` says so. A monitoring check therefore cannot alert "backup stale" separately from "monitoring is misconfigured".

**Fix:** a distinct exit for "stale" (for example 3, matching Partial, or a new code).

**Enforce:** an e2e test per case.

### 4.6 Swallowed failures
- `Journal::remove_temps`: a `read_dir` error is ignored, and `.flatten()` hides per-entry errors (1.2).
- `Journal::replace` and `password::store`: `_ = std::fs::remove_file(&tmp)` drops the error. For the password store, the leftover is a password file (9.1).
- `vss::fake::note`: an open or write failure on `HODD_FAKE_VSS_LOG` is silent. That is test-only, but a test that asserts on the log then fails confusingly.
- `hooks::prune_run_dirs`: `entries.flatten()` and `e.metadata().ok()?` skip unreadable entries silently. Failures to remove are logged, but failures to inspect are not.

### 4.7 Errors that shed their subject
- `password::load`, DPAPI path: `"password is not UTF-8"` does not name the file (the plain path does, through `read_file`'s context).
- `hooks::read_manifest`: `"manifest is not valid JSON"` carries the outer context `checking manifest <path>`, which is fine, but the serde error's line and column are discarded by `.context` wrapping, not lost.
- `config::resolve_backend_options`: `timeout` and `http-connect-timeout` errors get context `"timeout"` but not the value. The retry branch includes the value.
- `rest::retry`: `warn!("REST error {e}, retrying in {delay:?}")` names neither the file type nor the ID of the request. reqwest's `Display` includes the URL, which happens to contain them for file requests, but not for the probe, which uses `without_url()`. The two retry paths render the same failure differently.

---

## 5. Policy invented per call site

### 5.1 Retry and backoff
`rest::retry` is the only retry policy, and it is good. But the interruptibility of the backoff depends on whether a `Budget` is present (`backoff(delay, budget.is_some())`), so worker-side REST retries sleep up to 60s uninterruptibly. They rely on the supervisor killing the worker. This is documented, but it is an interrupt policy chosen per call site by the presence of an unrelated value.

`status::lock_status_dir` has its own retry loop (50ms poll, 5s cap, clamped to the close deadline). `password::store` has a third: an unbounded `loop` on `AlreadyExists`. It is effectively bounded by UUID collisions, but it has no cap.

### 5.2 Validation of values read back from disk
- `status::read` checks the version and then decodes, ignoring unknown fields.
- The journal decodes `Line` as `untagged`, so an entry with an unknown `state` becomes an unreadable line (sampled warning).
- `hooks::read_manifest` has no `deny_unknown_fields` (extra fields are ignored, which the tests rely on) and no version.
- `LastSuccess.time`, `Entry.time`, `Status.started` and `Status.finished` are `String`. `fn status` parses `last_success.time` at the moment of use and fails `--max-age` with exit 1 on garbage.

Typed `jiff::Timestamp` fields (serde-supported) would make a bad time a decode error at one place, not a parse at each reader.

### 5.3 Exit classification per command
`backup` uses `RepoLocation::probe`, `snapshots` uses `repo::classify`, and `init` uses none (4.3). There should be one `fn classify_open(err) -> Exit` used everywhere a repository is opened or created.

### 5.4 Cleanup on the error path
Three variants exist (1.2). `status::write` is the most careful: it reports both errors. The rule ("a failed publish removes the temporary and reports a removal failure") should live in the shared helper.

---

## 6. Ambient dependencies

- `hooks::run`: `std::env::vars_os()` is read at spawn time to build the allowlisted environment, so the hook environment cannot be tested without mutating the process environment. The allowlist test compares against the ambient environment. Hand `run` an environment snapshot (taken once by the supervisor).
- `hooks::prune_run_dirs`: orders by directory mtime (`meta.modified()`). That uses the filesystem clock and is sensitive to anything touching the directory (a hook writing late, an admin opening a log on some filesystems, antivirus). Run IDs are random UUIDs, so they cannot order. The journal knows run order, so prune by journal order or by a creation time recorded in the directory.
- `vss::system()` on non-Windows reads `HODD_FAKE_VSS*` from the environment inside production code (see 10.1). The supervisor's doc comment defends ambient reads in general ("each decision is a pure function over the facts observed"). `FakeSpec::from_env` fits that, but it means the production binary's VSS behaviour on Linux is selected by environment.
- `Entry::new` and `Status` times use `Timestamp::now()` with `#[expect]`. Those are deliberate and marked. Good.
- `Config::parse` uses `std::path::absolute(path)`, which reads the working directory. That is expected for a CLI path, and the tests use `current_dir()` as well.
- `rest::client`: the TLS trust comes from the platform verifier "in the context of the account running hodd". That is ambient by design and documented. It is worth a `check-config` probe, because an admin's interactive `snapshots` and SYSTEM's task can disagree about trust. `server-smoke.ps1` covers it, `check-config` does not.

---

## 7. Shared state and locking

- `rest::install_tls_provider`: a process-global `OnceLock<bool>`. It is correct, but the outcome depends on whether any other code in the process installed a rustls provider first. It is structural only because hodd is the only installer today. It is documented, and tested in a child process.
- `status::write` takes the status lock in the status file's directory. The run lock is per state directory. `StatusConfig::file`'s doc says configs that share a status file "must use the same state directory so they serialize writes under the same run lock". That is an invariant between two writers that config validation cannot see (two config files). The status lock prevents torn writes, but two state directories pointed at one status file each overwrite the other's report, and `last_success` comes from different journals. This is documented, not enforced. A status file could record its `state_dir` and refuse a write from another one.
- `Journal` borrows `&mut RunLock`, which is structural. Good.
- `hooks::run` with `crate::interrupt::requested()`, and `vss_test`'s "read `requested()` before `done()`, which clears it": the ordering rule is a comment. `done()` clearing the flag is a read-then-reset that callers must order correctly. `interrupt::take()` returning the flag and clearing it atomically would make the order unrepresentable. This is the interrupt module, outside my scope.

---

## 8. Unbounded growth

### 8.1 Hook output and manifests
Hook logs are uncapped by design (the comment explains why). `read_manifest` does `read_to_string` on a file the hook writes, with no size cap. A runaway hook writing a 10 GB manifest takes the supervisor's memory with it. A `take(limit)` read is cheap here, since the manifest is not a pipe.

### 8.2 Leftover password temporaries
`password::store` never sweeps `.hodd-password.tmp-*`, so every interrupted `password set` leaves one forever. This is small in bytes, but it is a secret (9.1).

### 8.3 Unresolved journal runs are kept forever
`Journal::compact` keeps every unresolved entry. A repository that is unreachable for weeks makes each run append `started` and leaves it unresolved (if it got past binding). The journal and `status.unresolved_runs` grow without bound. `Status.unresolved_runs` is not truncated before the event log, so `eventlog::message` eventually falls back to the overflow notice (3.5). It needs a cap, or a summary count beyond a sample, as `JournalRead` already does for warnings.

### 8.4 Unbounded reads of operator-controlled files
`password::read_file` and `read_line_zeroizing` have no cap (a password file or stdin of arbitrary size). `journal::latest` splits on `\n` with no line cap, so a journal damaged into one huge line is read whole. Each is minor.

### 8.5 The status `errors` and `warnings` lists
`supervisor` has `MAX_WARNINGS = 50` for diagnostics, so these are bounded upstream. `hooks` (one entry per hook) and `artifacts` (manifest-driven, unbounded through 8.1) are not.

---

## 9. Secrets and personal data in diagnostic output

### 9.1 Leftover password temporaries contain the password
In the plain format, the leftover is the password in cleartext (mode 0600 or the private ACL). In the DPAPI format, it is a machine-scope blob that any local account able to read it can decrypt. `store` does not sweep them (8.2), and `_ = remove_file(&tmp)` hides a failed cleanup. They sit beside the real password file, outside any reserved namespace, and survive `password set` being re-run.

**Fix:** sweep them under the same rule as status temporaries, and report a failed removal.

### 9.2 `check-config` hook rendering
`check-config` renders hooks as program plus argument count, never the arguments. That is good and deliberate. `HookStatus.error` (status.json, event log) contains `{e:#}`, which for a spawn failure is `starting \`{program}\``. That is the program only. Good.

### 9.3 Personal data in status and the event log
`status.rs`'s module doc admits that the event log gets host labels, artifact paths and sampled source paths "subject to its message size limit", with no redaction. The Application log is readable by more principals than `C:\ProgramData\hodd`. This is documented, but it is a disclosure path an operator turns on with one boolean, and the README does not mention it.

### 9.4 URL redaction is applied at some sites only
`repo::probe` uses `rest::redact`. `write_new`'s warning uses `redact`. `rest::retry`'s `warn!("REST error {e}")` uses reqwest's `Display`, which includes the URL. Userinfo was moved to the header by `Endpoint::new`, so credentials do not leak today. But the safety rests on `Endpoint` having stripped them, not on the log site. A `RestBackend::location()` that ever returned the original URL would leak. The rule "every URL in a log goes through `redact`" is per site.

**Enforce:** a textlint rule for `{e}` or `{err}` on `reqwest::Error` is impractical. A test that builds a backend from `https://user:pw@host/` and asserts that no log line or error string contains `pw` (with a capturing logger) is practical.

### 9.5 Trace logging of request headers
`-vv` sets the global level to trace for every crate. Whether reqwest, hyper or rustls trace output ever includes the `Authorization` header value depends on dependency versions, not on hodd. The noise floor in 3.3 would also be the secrecy floor. Unverified: flagged as a dependency of `logging`'s target filter.

---

## 10. Code that is no longer load-bearing

### 10.1 The Linux fake VSS provider ships in the production binary
`vss::fake` is `#[cfg(not(windows))]`, not `#[cfg(test)]` or a feature, because the e2e tests drive the real binary. On a Linux host (the README says hodd "also runs on Linux"), `HODD_FAKE_VSS=ok` in the environment makes `vss = "required"` succeed and records `vss: "used"` in status, with live reads. Likewise `HODD_FAKE_WORKER_HANG` in `worker.rs` makes the production worker hang at a named point.

These are load-bearing for tests, but they are test seams compiled into what an operator runs.

**Fix:** a cargo feature (`test-seams`) that `brokkr` enables for the e2e build, with release builds refusing the variables. At minimum, warn when they are set.

**Enforce:** a structural rule (`cfg(feature = "test-seams")` on the modules) plus a release-build test asserting the variable has no effect.

### 10.2 `RawConfig.version` duplicates the header gate
The version is read and validated through `ConfigVersion` (a `toml::Value`), then decoded again as `RawConfig.version: i64`, and only the second copy is stored and printed. With `SUPPORTED_VERSIONS` of length 1, the stored `Config.version` can only be `1`. It is a switch with one value, kept so that `check-config` can print it. That is harmless, but `Config.version` and the `version` line in the report are dead information until a second version exists.

### 10.3 A compatibility comment in a project that keeps no compatibility
`hooks::run` says "Keep the log path in the existing diagnostic string for status v1", while `AGENTS.md` says there is no backwards compatibility for `status.json`. The hook log path belongs in a `HookStatus.log` field. The string concatenation exists only for a compatibility nobody needs.

### 10.4 Duplicate check in `HookCommand::new`
`HookCommand::new` refuses an empty program, and `Config::parse` already refused it before calling ("Checked before path resolution"). The second check cannot fire from config. It is fine as a type invariant, but then the first check is the redundant one, and its error text differs ("hook `x`: empty command" against "empty hook command").

### 10.5 `vss::Options::with_default_timeout` uses `Duration::MAX`
The doc says "the Windows provider takes the minimum of this cap and the library default". `release_until` separately maps unrepresentable instants to "a year from now". Both are sentinels for "no cap" where an `Option<Duration>` would say it.

### 10.6 The README documents a CLI form that does not exist (bug)
`README.md` shows `check-config --config $c 'C:\some\path'   # is this path excluded?`. The CLI takes `--test-path <path>` (`cli.rs`, `#[arg(long = "test-path")]`), and a positional argument is a clap error (exit 2). Operators following the README get an argument error.

**Enforce:** a doc test that runs every `& $h ...` line in the README through clap's `try_parse_from`.

---

## 11. Host assumptions and writes outside owned locations

- **Default config path**: `C:\ProgramData\hodd\hodd.toml` is hard-coded rather than taken from `%ProgramData%` (`FOLDERID_ProgramData`). On a host where ProgramData is redirected (rare, but supported), the default points at a directory that does not exist, which gives a clear refusal (a read error), not a wrong answer. The Unix default `/etc/hodd/hodd.toml` is a refusal too.
- **Case sensitivity**: `hooks::component_key` lower-cases on Windows with `to_lowercase` (Unicode), while NTFS uses its own upcase table. For non-ASCII roots, the manifest-within-roots check can disagree with the filesystem. The result is a wrong answer (an artifact refused or accepted). Hook-name duplicates are compared case-sensitively on a case-insensitive filesystem (4.2).
- **Time zone**: `no-start-after` falls back to UTC with a warning when the system zone cannot be read. That is a silent degradation on the console, and refusals are invisible in monitoring (3.6).
- **The running user**: `snapshots` run by an interactive Administrator opens the repository with `cache_dir = <state-dir>/cache`, which the SYSTEM task owns. The admin's run writes cache files into SYSTEM's state directory, with the admin's ownership and inherited ACLs. Those writes collide with the task's cache (no run lock is taken by `snapshots`, so it races a running backup's cache writes) and survive the task's own cleanup. `init` uses no cache at all (`repo::options(None)`), so the two commands disagree. `snapshots` should use no cache, or a per-user cache under `%LOCALAPPDATA%`, and should never write into the task's state directory without the run lock.
- **Writes in the config directory by default**: `state-dir` defaults to the config file's directory. This is documented, but `hodd check-config --config .\hodd.toml` from a checkout writes nothing, while `hodd snapshots --config .\hodd.toml` creates `./cache/` beside the config.
- **`hook_context_names_match_power_shell_hooks`** reads `CARGO_MANIFEST_DIR/../../hooks`, assuming the workspace layout. That is test-only and acceptable.
- **The event log**: `register-task.ps1` registers the source against the .NET runtime's message file inside the PowerShell installation. The script's comment admits that a pwsh upgrade can break rendering. That is a host-layout dependency outside hodd's control, and nothing detects it. `check-config` could check that the source's `EventMessageFile` exists.
- **`interop-bin/`** and the hooks directory sit outside this scope.

---

## Lateral findings

- `rest::write_bytes` copies the whole `BytesList` into one `Vec` before every POST (one extra pack-sized copy per upload), and `Body::from(body.clone())` per attempt is a cheap `Bytes` clone. This is a performance note, flagged only.
- `eventlog::event_for` maps `Exit::Interrupted` to `Outcome::Failed`, so hooks see `HODD_RESULT=failed` for an interrupt and the event is 1002. An interrupt and a real failure are indistinguishable to `always-after` hooks.
- The hook tests pass `result` values (`"committed"`, `"success"`) that `exit::Outcome::hook_result` never produces (`ok`, `partial`, `failed`, `timeout`). The tests exercise inputs outside the real vocabulary, and the vocabulary itself is not exported to PowerShell the way the `ENV_HODD_*` names are tested.
- Plain and DPAPI password semantics differ. `load` trims surrounding whitespace for `plain` (restic semantics) but keeps it for `dpapi`, and takes only the first line for `dpapi`. `read_new` strips only trailing CR and LF. A password with leading or trailing spaces stored as DPAPI is used verbatim, while the same password in a restic `--password-file` on the restore machine is trimmed. The owner's restore then fails with "wrong password". Either trim in `read_new` and refuse surrounding whitespace, or document it at `password set`.
- `report::vss_release` maps `Cutoff::RunDeadline` to the cleanup timeout's seconds ("`vss-test` passes no run deadline"). That is correct today, but a future caller passing a deadline gets a wrong message.
