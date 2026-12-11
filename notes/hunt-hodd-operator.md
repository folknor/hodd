# Hunt: the `hodd` operator surface

Scope: `crates/hodd/src/{main,cli,commands,config,exit,logging,eventlog,status,journal,units,hooks}.rs`,
`hooks/sql-backup.ps1`, `ps/register-task.ps1`. All read in full. I also followed questions
into `supervisor.rs` (status assembly, hook calls, worker spawn), `docs/design.md` §4, §6, §10
and `brokkr.toml`.

Existing enforcement: `brokkr.toml` has one lint sweep (windows-msvc clippy). There is no
`clippy.toml`, and no `[lints]` table in either `Cargo.toml`. So nothing in the build
currently holds any rule below. Clippy can hold several of them (`print_stdout`,
`print_stderr`, `disallowed_macros`, `disallowed_methods`, `disallowed_types` through a new
`clippy.toml` and `[workspace.lints]`). Types can hold most of the rest.

---

## 1. One value, one owner

**1.1 Exit-code mappings are spread over four tables.** `exit.rs::Exit::code()` owns the
numbers. Three other sites each re-derive something from `Exit` with their own `match` and
a wildcard:
- `eventlog::event_for` maps Exit to an event id and level (1000/1001/1003, `_ => 1002`);
- `supervisor::finish` maps Exit to `HODD_RESULT` (`ok`/`partial`/`timeout`, `_ => "failed"`);
- `status.exit_code` stores `exit.code()` as a bare `u8`, so a reader of `status.json` cannot
  get back to the enum.

Because of the wildcards, a new `Exit` variant silently falls into "failed"/1002 in two
places without the compiler saying anything. They agree with each other today. Fix: make
these methods on `Exit` (`fn event()`, `fn hook_result()`) using exhaustive matches with no
`_`. Enforce with clippy `wildcard_enum_match_arm` (restriction lint) on that module, or by
convention in the methods. The design table (§6.3) is a third copy of the code numbers and
is held by nothing. A test that renders the table from `Exit` and compares it with
design.md would hold it.

**1.2 Status strings are free-form `String`s owned by the supervisor.** `Status.cleanup`
(`ok|warnings|worker-stuck|vss-unfinished`) and `Status.vss_release`
(`completed|aborted|unfinished|left|failed`) are typed in `status.rs` as `String`, with the
allowed values only in doc comments. The values are spelled as literals in
`supervisor.rs:340,369,377,380,386,387,489,589,781-788`. The `self.cleanup: Vec<&str>` plus
the `contains(&"worker-stuck")` precedence ladder is a hand-written enum ordering. Meanwhile
`commit`, `quality` and `vss` in the same struct are proper enums. These copies have
**already diverged**: design §6.4's schema shows `"cleanup":"ok|warnings"`, and the extra
values are only mentioned in a later paragraph. Fix: `enum Cleanup` (ordered by severity,
`max()` instead of the ladder) and `enum VssRelease`, both serde kebab-case. A type makes a
misspelling unrepresentable.

**1.3 `HODD_RESULT` values have no owner.** They are spelled in `supervisor::finish` and in
design §4. Hooks (`sql-backup.ps1` doesn't read it, but site hooks will) depend on them.
For before-snapshot hooks the value is `""` (supervisor passes an empty string), and design
does not say so. Fix: the `Exit::hook_result()` from 1.1, with `Option` for before-snapshot
so the absence is deliberate (unset the variable instead of setting it empty).

**1.4 Hook env names.** `HODD_RUN_ID`, `HODD_PHASE`, `HODD_RESULT` and `HODD_MANIFEST` are
literals in `hooks.rs:81-85`, in the `hooks.rs` module doc, in design §4, and read back in
`sql-backup.ps1:30-31`. That cross-language copy is forced by the boundary, and the
`hooks.rs` unit test only covers `HODD_PHASE`. Fix: `const`s in `hooks.rs`, plus a unix
test that asserts every variable is present, so a rename breaks a test. The PS side can
only be held by a grep check (for example, a test that reads `hooks/*.ps1` and asserts each
`$env:HODD_*` it uses is in the const list).

**1.5 The `max-runtime` default and duration grammar are duplicated in
`register-task.ps1`.** The script restates three things:
- the default `'6h'` (line 63), copied from `config::d_max_runtime`;
- the duration grammar, in `ConvertTo-Minutes` (a regex), copied from `units::parse_duration`;
- a TOML parser, in a line regex over `[backup]`.

The copies have **already diverged** in grammar:
- Rust trims and accepts anything matching its state machine. PS requires `^(\d+[dhms])+$`
  after Trim. These agree for well-formed input.
- The PS TOML reader misses forms TOML allows: a dotted key `backup.max-runtime = ...` at
  top level, inline table `backup = {...}`, a literal string with an embedded quote. It also
  misses `[backup]` followed by `# comment` on the header line, because
  `'^\s*\[(.+?)\]\s*$'` fails with a trailing comment. In that case the header is not
  recognised, `$inBackup` stays at its previous value and the 6h default is used silently.
  The task's ExecutionTimeLimit then kills hodd before its own deadline when max-runtime
  is above 5h30m. Silent wrong answer.

The script already runs `hodd check-config`. Fix: have `check-config` print (or `--json`
emit) the effective `max-runtime` in seconds, and have the script read that. Then the
script has no default, no grammar and no TOML parser. The `+30` minutes backstop margin is
a tunable known only to the script and design §6.5.

**1.6 Install paths are spelled in several places.**
- `C:\ProgramData\hodd\hodd.toml`: `config::default_path`, `register-task.ps1:30` (`$Config`
  default), design.
- `C:\Program Files\hodd\hodd.exe`: `register-task.ps1:29` only. Nothing installs it there.
- The state-dir default is described in `config.rs`'s module doc as `C:\ProgramData\hodd`,
  but in code it is "the config's parent directory". The doc states a consequence of the
  default config path, not a rule.

Fix: the script can ask the binary (`hodd check-config` already prints `config`/`state dir`)
instead of carrying defaults. This cannot be held mechanically across languages beyond a
grep test.

**1.7 Event source name `hodd` is spelled three times.** `eventlog.rs:55` (`"hodd\0"`),
`register-task.ps1:96-97` twice, and design. If they drift, every `RegisterEventSourceW`
succeeds anyway (Windows falls back to the Application log with "description cannot be
found"), so drift is silent. Fix: a `const SOURCE` in `eventlog.rs`. Better, have `hodd`
own registration (a `hodd register-event-source` subcommand, or do it in `init`) so the
script stops owning half the contract. Event ids 1000-1003 live only in `eventlog.rs` and
design. Whistle (out of repo) is a consumer with no shared definition.

**1.8 `MAX_ERRORS` (20) is shared by supervisor and worker but means two different
things.** The worker caps at insertion (`worker.rs:37`, and counts the rest as
`warning_count` for warnings). The supervisor truncates `errors` after concatenating its
own errors with the worker's (`supervisor.rs:779`), silently and with no "N more" line,
unlike warnings which get "N more warnings not shown". Warnings have no cap in the
supervisor at all (`self.warnings` can grow with VSS messages, hook warnings and
FilesNotToBackup warnings). Fix: one capped collection type (`Bounded<String>` with an
overflow count) used for both lists in both processes, which makes the asymmetry
unrepresentable.

**1.9 `status.version: 1`** is a literal in `supervisor.rs:791` (and the test). `read()`
never checks it. Fix: `const STATUS_VERSION` in `status.rs`, set by a constructor rather
than by the caller. `read()` should refuse an unknown version rather than mis-parse it.

**1.10 The VSS timeout for `vss-test` is a hard-coded 600s** (`commands.rs:200`), while
`backup` uses the soft deadline. A third, unconfigured value for the same knob. Fix: derive
it from `max-runtime - cleanup-budget` like backup, or add a config key. Either way, own it
in `Config`.

**1.11 The hook poll interval of 100ms** (`hooks.rs:105`) duplicates `supervisor::POLL`
(100ms) as an independent literal. Two loops with the same shape: poll `try_wait`, check the
deadline, check the interrupt, then kill/wait. See 5.1.

## 2. Values nobody can find, change, or trust

**2.1 There is no answer to "what are the tunables".** Config keys are in `config.rs`. Fixed
policy values are scattered:
- `REAP_TIMEOUT` 120s and `POLL` (supervisor);
- the 600s VSS test timeout (commands);
- the 100ms hook poll (hooks);
- `MAX_ERRORS` (status);
- `MAX_MESSAGE` 31,000 (eventlog);
- the hodd_repo log floor `Warn` (logging);
- the +30 min task backstop (ps1);
- the default hook timeout `1h`, and the default `max-runtime`, `cleanup-budget` and
  `vss-cleanup-timeout` (config, as `String`-returning functions).

`check-config` prints neither the durations nor `vss`, `vss-writers`, `tags`,
`no-start-after`, `event-log` or the repository URL. So an operator cannot see the
effective values. Fix: a `Tunables`/`Limits` struct in one module that holds every fixed
value, and `check-config` (or `check-config --json`) dumping the whole validated `Config`
via `Serialize`. A `Serialize` derive on `Config` plus a test that every field appears in
the output holds it.

**2.2 Defaults are stored as unparsed strings.** `d_max_runtime() -> "6h"` and the other
three are parsed again on every load. This is harmless, but the default is a string in one
grammar and the PS copy is in another (1.5). Prefer a custom serde deserializer
(`deserialize_with = parse_duration`) so the raw struct already holds `Duration`, and the
`RawConfig`/`Config` duplication shrinks.

**2.3 Config that is read at the moment of use, not at load.**
- `repository.options` is a `BTreeMap<String,String>` passed straight to
  `repo::backends`. Unknown keys and bad values (`timeout = "ten"`) surface only when
  `backup` opens the repo, after the lock, the journal entry and before-hooks have run. So
  a typo costs a run and a journal entry (§6.2 order). `check-config` never touches it.
  Fix: validate options in `Config::parse`, using the same parser the backend uses.
- `repository.url` is not validated at load: no scheme check, `rest:` without `https`, and
  so on.
- `password-file` existence and readability are not checked by `check-config`. The first
  scheduled run finds out.
- The hook `command[0]` is not checked for existence. `check-config` could at least stat
  absolute paths.
- `vss-writers` list names are not validated (an unknown writer name is a no-op policy, if
  `vss::writer_policy` doesn't reject it).
- No relation is checked between `vss-cleanup-timeout` and `cleanup-budget`. The VSS
  release can be given more time than the cleanup budget, and after-hooks then get
  `deadline - now` = 0. Likewise, a hook `timeout` larger than `max-runtime` is accepted
  silently.
- `parse_duration` accepts `0s` everywhere, so `max-runtime = "0s"` with
  `cleanup-budget = "0s"` fails the `>=` check, but `max-runtime = "1s"` passes, and a hook
  `timeout = "0s"` passes. Also, `"1h1h"` and `"30m1h"` (repeated or out-of-order units)
  are accepted.

**2.4 `--max-age` is parsed after the status has been printed** (`commands.rs:91`). A typo
like `--max-age 24` prints the whole status and then exits 1 with "unit missing". In a
check script, that is indistinguishable from "backup too old". Fix: `value_parser =
parse_duration` on the clap arg, so clap refuses it with exit 2 before anything runs.

**2.5 No injection points.** `hooks::run` reads `crate::interrupt::requested()` (a global)
and `Instant::now()`, so a test of hook interruption needs the real global.
`status --max-age` calls `Timestamp::now()` directly, so it is untestable without real
time. `Journal::Entry::new` stamps `Timestamp::now()`, so journal tests cannot control
ordering or `last_success.time`. See 6.

## 3. One channel, one implementation

**3.1 Scheduled runs throw away the log.** `logging.rs` writes only to stderr, and the
module doc says it goes to "the task's output". Task Scheduler does not capture a task's
stdout/stderr, so every `log::info!/warn!/error!` of a scheduled run, and the worker's
inherited stderr, goes nowhere. The record of a run is then only `status.json` (the last
run only, with errors capped at 20) and one event-log entry. Hooks get a per-run log file;
hodd itself does not. design.md never mentions where supervisor logs land. Fix: the
supervisor writes `<run_dir>/hodd.log` (tee of stderr; the worker's stderr is piped into it
rather than inherited), with retention per 8.2. This is a significant operational gap, not
a tidy-up. Hold it with an e2e test that asserts the file exists and contains the
"finished" line.

**3.2 Log lines have no timestamps.** The format is `hodd[pid] level: msg`. Once logs go to
a file (3.1), every line needs an RFC 3339 time. There is also no run id in lines from
code paths that don't spell it (most of them). Fix in the logger: carry the run id in a
logger-level field set once by the supervisor.

**3.3 Verbosity is not passed to the worker.** `spawn_worker` runs `<exe> worker` with no
`-v` (`supervisor.rs:500-501`), so the worker always logs at Info, whatever the operator
asked for. `hodd backup -vv` gives debug output from half the system. Fix: put the level in
the `Job` (the protocol already carries the job), or pass `-v` flags. A test in e2e could
assert a worker debug line appears under `-vv`.

**3.4 Operator output bypasses the channel.**
- `password_set` and `init` use `eprintln!` for success lines (`commands.rs:112,132`), with
  no `hodd[pid] info:` prefix. The same class of event goes through `log::info!` elsewhere.
- `vss_test` writes findings to stdout with `println!` and then the failure to the log
  (stderr). Its output order differs between a console and a pipe.
- `password.rs:71` has a bare `eprintln!()`.

`commands.rs` builds column-aligned text (`"host       {}"`, ...) ad hoc in three commands
with three column widths (`check-config` uses an 11-character label for `larger-than`, which
breaks alignment). Fix: one small `report` module (label/value printer) for human output,
with `--json` going through `Serialize` everywhere. Enforce with clippy `print_stdout` and
`print_stderr` as `deny` at crate level, with `#[allow]` only in that module and in
`logging.rs`.

**3.5 Levels are inconsistent.**
- `hooks::run` logs `log::error!("hook {name}: ...")` for every hook failure, including
  `on-failure = "warn"` hooks and after-hooks that the supervisor then records as
  *warnings*. The log says error and the status says warning for the same event. The level
  should be chosen by the caller (the supervisor knows the policy), not by `hooks.rs`.
- `supervisor.rs:567` logs a deadline/interrupt stop as `error` using `{stop:?}` (Debug
  formatting in operator text: `Deadline: stopping the worker`).
- `commands::status` text prints `commit {:?} quality {:?}`, which is Rust Debug output
  (`Committed`, `Some(Partial)`) rather than the kebab-case values in the JSON. The two views
  of the same record spell values differently. Fix: `Display` impls on the status enums
  that match their serde names. A test can assert `Display == serde` for every variant.

**3.6 Things that happen with nothing logged.**
- A stale manifest is removed silently (`hooks.rs:73`, error discarded).
- `read_manifest` ignores unknown fields (`kind`, `db`), which is fine, but nothing records
  the artifact count.
- The successful hook log path is never logged or put into `HookStatus`. An operator
  reading `status.json` must know the `runs/<id>/<name>.log` convention. Add `log` to
  `HookStatus`.
- The `no-start-after` refusal and the lock-held refusal return before status. That is
  documented, but only stderr sees them, which for a scheduled task means nothing does
  (3.1). The event log is also skipped, so a host that has refused to start for weeks
  looks identical to a host that is off. At minimum, write an event.

## 4. Errors

**4.1 Hook errors lose their subject.**
- `"exited with {status}"` doesn't name the log file to read. `HookStatus.error` should
  carry the log path (see 3.6).
- `std::fs::create_dir_all(run_dir)?` and `File::create(...log)?` (`hooks.rs:70,75`)
  produce bare io errors ("Access is denied") without the path.
- In `status::write`, `create_dir_all(dir)?`, `write_all` and `sync_all` are unannotated.
- In `Journal::append`, `metadata`, `seek`, `read_exact`, `write_all` and `sync_data` are
  unannotated (only the open has context).
- In `Journal::latest`, `line?` has no path.

Fix: `fs-err`, or a clippy `disallowed_methods` on `std::fs::*` pointing at path-carrying
wrappers. That rule is mechanical.

**4.2 `status::write` leaks its temp file on failure.** If `rename` fails (on Windows a
reader holding `status.json` open without `FILE_SHARE_DELETE` causes `MoveFileExW` to
fail), `.status.json.tmp-<pid>` is left behind. Because the name has the pid in it, these
accumulate. Also, the parent directory is not fsynced. On NTFS that matters less, but the
"atomic" claim is only half made.

**4.3 Event-log serialization swallows errors.** `serde_json::to_string(&st).unwrap_or_default()`
(`supervisor.rs:821`) would write an empty event on a serialization failure. That can't
happen for this type, so prefer `expect` with a reason, or one serialization shared with
`status::write` (the event message is the same JSON, minified; it is serialized twice in two
styles).

**4.4 `status` errors all collapse to exit 1.** Missing file, unparsable file, a config
error, a bad `--max-age` and "too old" are all exit 1 (`commands.rs` doc comment says so).
`scripts/check.sh` cannot tell "this host never ran" from "this host is stale" from "you
typed it wrong". Fix: distinct exit codes for "status says stale/missing" against "could
not evaluate", in `Exit`.

**4.5 `Config::load` failure in `backup` exits 1 with no status and no event.** That is
documented-ish. A config broken by an edit makes every nightly run vanish without a trace
(3.1 again).

**4.6 `vss_test`'s exit is not consistent with the design.** `Release::Completed` in
`vss_test` cannot happen (it always aborts), but the match arm merges it into failure. Fine,
but a `Completed` there would mean a set was committed during a test, and it deserves its
own message.

**4.7 Aborts on operator input.**
- `hooks.rs:76,89` index `hook.command[0]`. This is safe only because `Config::parse`
  rejects empty commands. The invariant lives in a different module from the indexing.
  Make `Hook.command` a `(program, args)` pair or a `NonEmpty` type so it is structural.
- `commands.rs:170` `&s.id.to_string()[..8]` would panic on a short id. That is safe for a
  hex id, but use `get(..8)`.
- `main` uses `Cli::parse()`, so clap's exit 2 on bad arguments collides with no `Exit`
  variant. That's fine, but it is undocumented in §6.3.

## 5. Policy invented per call site

**5.1 Two hand-rolled supervision loops.** `hooks::run` and `supervisor::run_worker` each
implement "poll `try_wait` / check deadline / check interrupt / kill / wait". They differ:
- the hook path does `kill()` then an unbounded `wait()`, while the worker path bounds the
  reap with `REAP_TIMEOUT`;
- a hook whose process ignores `TerminateProcess` (pending I/O, exactly the worker's
  failure mode) hangs the supervisor forever in `child.wait()` (`hooks.rs:97,102`), past
  the deadline and the task's backstop.

A shared `Supervised child` helper with one bounded-reap policy would make them agree.

**5.2 Hook kill does not take the process tree.** `child.kill()` ends only the direct child
(`pwsh.exe`). The worker goes into a job object (`platform::contain`), but hooks do not.
For `sql-backup.ps1`, killing pwsh on timeout leaves the server-side `BACKUP DATABASE`
running inside SQL Server. It keeps writing `<db>.<runId>.bak.partial` after hodd has
moved on to the snapshot (with `on-failure = "warn"`) or exited. Grandchildren (`sqlcmd`,
`wbadmin` in the planned `systemstate.ps1`) survive the timeout and the interrupt, and they
hold the inherited log file handle. Fix: put hooks in a job object with kill-on-close too,
using the same `platform::contain`. The SQL case additionally needs the script to handle
cancellation (it cannot; see 11.6).

**5.3 Manifest validation is half in `hooks.rs` (run_id) and half in the worker (in
snapshot).** Nothing checks:
- that manifest paths are absolute;
- that they are under a configured root (a manifest path outside the roots can never be in
  the snapshot, so it becomes a guaranteed partial with a confusing message);
- that the `size` matches the file at manifest time.

Validate at read time in one place.

## 6. Ambient dependencies

- `config::default_host` reads `COMPUTERNAME` or `/proc/sys/kernel/hostname`/`HOSTNAME`
  from inside `Config::parse`. Parsing a config therefore depends on the host, and tests
  only avoid it because the example sets `host`. On Windows `COMPUTERNAME` is the NetBIOS
  name (truncated to 15 characters). An empty or missing value gives `"unknown"` silently.
  `"unknown"` then becomes the snapshot hostname, and parent selection (`hostname ==
  cfg.host`) silently starts a fresh chain if the variable ever differs. Resolve it in
  `main`/`commands`, hand it to `parse`, and refuse `"unknown"` rather than invent it. On
  Windows, prefer `GetComputerNameExW(ComputerNameDnsHostname)` over an env var the process
  inherits.
- `Timestamp::now()` is called in `Entry::new` and `commands::status`, and `ZonedDateTime::now()`
  in the supervisor. Pass in a clock.
- `std::process::id()` names the status temp file and prefixes log lines. That is fine, but
  the temp name is ambient too.
- `crate::interrupt::requested()` is a global read inside `hooks::run`. Pass a cancel token.
- Hooks inherit the entire supervisor environment (`Command` default). The doc says "never
  the password", and that holds only because the password never enters the environment.
  If the repo password were ever supplied through env (restic's `RESTIC_PASSWORD`
  convention, or a future REST credential variable), it would flow to every hook. Make it
  structural with `env_clear()` plus an allowlist (`SystemRoot`, `PATH`, `TEMP`,
  `ComputerName`, ...).
- The hook working directory is inherited: for a SYSTEM task, `C:\Windows\System32`. A
  relative `command[0]` or a hook script that writes relative paths lands in System32. Set
  `current_dir(run_dir)` explicitly.

## 7. Shared state and locking

- `status.json` is written by `status::write`. Atomicity holds against readers, but
  nothing serialises writers other than the run lock. `hodd status` reads without the lock,
  which is fine because rename is atomic. `--status file` can be pointed by two configs
  (two `hodd.toml` with different state dirs but the same `[status] file`). Then two runs
  with different locks overwrite each other's status, and `last_success` flips between
  hosts' views. A load-time check is impossible across configs. Document it, or derive
  `status.file` from the state dir only (drop the key). The key's only use is relocating
  the file.
- `runs.jsonl`: the torn-line repair in `append` reads the last byte and then writes. That
  is safe only under the run lock. Nothing in `Journal` requires the lock. Make `Journal::new`
  take the lock guard (`&RunLock`) so it is structural.

## 8. Unbounded growth

- **8.1 `runs.jsonl`** is append-only and never compacted. Every run appends at least two
  lines, and `latest()` reads and parses the whole file on every run and holds one entry
  per run id ever in memory. Over years that is modest, but unbounded, and `entries` (all
  run ids ever) is scanned in `finish`. Compact on each run: rewrite with only the latest
  entry per id, dropping resolved entries older than the last good one.
- **8.2 `<state>/runs/<run_id>/`** directories (hook logs and manifests) are never pruned.
  There is one per run, forever. Hook logs are unbounded per run: a chatty hook (`sql-backup`
  prints a line per DB, but a site hook could stream `wbadmin` progress) fills
  `C:\ProgramData`. Add retention (keep N runs) and a size cap on the log writer.
- **8.3 `.status.json.tmp-<pid>`** leftovers (4.2).
- **8.4 `warnings`** in status are uncapped in the supervisor (1.8). The event message is
  cut at 31,000, but `status.json` is not.
- **8.5 The stage folder of `sql-backup.ps1`** keeps `<db>.bak` for every database ever
  backed up. A dropped or renamed database's last `.bak` stays forever, is backed up every
  night as live-looking data, and is not in the manifest, so nobody notices it is stale.
  Remove stage files not produced in this run.

## 9. Secrets or personal data in diagnostic output

- `check-config` prints `hook ... {:?}` of the full argv. Hook argv may carry connection
  strings or credentials (the config says "argv, never a shell string", but nothing forbids
  `-Password x`). `repository.url` is not printed by `check-config`, but
  `log::error!("{e:#}")` of a backend error may include the URL. A `rest:https://user:pass@`
  URL (restic's supported form for rest-server basic auth) would then go to stderr and,
  once 3.1 is fixed, to a log file. Check `repo.rs`/`rest.rs` for URL redaction. It is out
  of my scope, but the operator surface prints whatever they return. A `Redacted<Url>`
  type for `RepositoryConfig.url` whose `Display` strips userinfo makes this structural.
- The event-log message is the full status JSON, including:
  - error strings that contain file paths (user profile paths, so user names);
  - hook error text;
  - artifact paths.

  It lands in the Application log, readable by any local user by default, and is shipped to
  whistle. That is probably accepted, but it is undocumented as a data flow.

## 10. Code that is no longer load-bearing

- `scripts/check.sh` is referenced in `commands.rs:52` and design §6.4, but `scripts/`
  holds only `fetch-interop-bins.sh`. The reference is to an out-of-repo consumer (on the
  management side), stated as if local. Reword to name the consumer generically.
- `PasswordFormat::Plain` is "tests only" but is a production config value with no gate.
  Anyone can set `password-format = "plain"` on a server. Either gate it behind
  `cfg(test)`/a feature, or have `check-config` warn.
- `eventlog::MAX_MESSAGE`/`message` carry `allow(dead_code)` off Windows. They are not dead,
  just platform-split. OK.
- `Config.path` is used only by `check-config`'s print. Fine.
- `RawConfig` and its fields being `pub` is unused outside `config.rs` (it was presumably
  for tests). Make them private.
- `register-task.ps1`: `-RunLevel Highest` is set while its own comment says RunLevel is
  meaningless for SYSTEM and not relied on. That is a switch with one effective value; drop
  it or drop the comment.
- `hooks/` is meant to hold `sql-backup.ps1` and `systemstate.ps1` (design §9 tree).
  `systemstate.ps1` does not exist. The design tree states it as present.

## 11. Host assumptions and writes outside owned locations

- **11.1 Relative paths resolve against the cwd, not the config.** A relative `state-dir`,
  `password-file`, `[status] file` or hook `command[0]`/args resolve against the process
  cwd. Under Task Scheduler that is `C:\Windows\System32`. With `--config hodd.toml`
  (relative), `path.parent()` is empty, so state_dir becomes `"."`. State, lock, journal and
  cache then go into whatever directory the operator happened to be in. Two manual runs
  from different directories get two journals and two locks, and so lose mutual exclusion
  with the scheduled run. Fix: canonicalise the config path in `load`, and resolve every
  relative path in the config against the config's directory, or refuse relative paths.
  A test holds it.
- **11.2 `default_path` on non-Windows is `/etc/hodd/hodd.toml`.** That is a dev
  convenience on a tool that only targets Windows. Harmless, but it is a second install
  layout nobody uses.
- **11.3 `no-start-after` uses `ZonedDateTime::now()`, which means the system timezone.** On
  a host whose timezone is changed or wrong, the maintenance window silently shifts. Also,
  at a DST transition a window like `02:00-03:00` is skipped or doubled once a year. That
  is acceptable, but undocumented.
- **11.4 Event-log truncation counts chars, but the limit is in UTF-16 units.**
  `eventlog::message` compares `chars().count()` against 31,000, while `ReportEventW`'s
  31,839 limit is UTF-16 code units. 31,000 non-BMP chars (paths with emoji, some CJK
  extension planes) encode to 62,000 units, over the limit, and `ReportEventW` fails. The
  run then logs an error to stderr, which nobody sees (3.1). Fix: count `encode_utf16()`
  units. The test uses `ä` (BMP), so it does not catch this. A test with `"😀".repeat(...)`
  would. Also, the truncated message is invalid JSON, so whistle's parser gets garbage. Cut
  `errors`/`warnings` instead, so the message stays valid JSON.
- **11.5 Event source registration lives in the task script, and `hodd` assumes it.** If
  `register-task.ps1` was not run (manual install) and `event-log = true`, Windows logs the
  events with a "description cannot be found" wrapper. That is a silent degradation.
  `RegisterEventSourceW` does not fail for an unregistered source. Fix: check the registry
  key `HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application\hodd` in `check-config`.
- **11.6 `sql-backup.ps1` host assumptions:**
  - It requires PowerShell 7 (`-Encoding utf8NoBOM` is PS 6+). Under Windows PowerShell 5.1
    it throws at the very end, after every backup has run, so the manifest is never written
    and the hook fails having done all the work. There is no `#Requires -Version 7`.
    Meanwhile `register-task.ps1` requires 5.1. Two scripts, two PowerShells. Add
    `#Requires -Version 7.0`.
  - `System.Data.SqlClient` is deprecated in favour of `Microsoft.Data.SqlClient`. It ships
    with PS 7 today, but a future PS release may drop it.
  - It assumes SYSTEM is sysadmin and that the SQL service account can write `-Stage`
    (documented). It does not check this up front, so the first failure is mid-loop.
  - `database_id > 4` assumes the system database ids. That is true, but `distribution` and
    SSISDB-style databases are included. Probably intended.
  - `Get-ChildItem -Filter '*.bak.partial' | Remove-Item` runs only on success. It deletes
    partials of *any* run, including one still being written by a killed earlier hook's
    server-side BACKUP (5.2). That is a race against SQL Server writing the file: deletion
    fails with a sharing violation, which under `$ErrorActionPreference = 'Stop'` throws
    *after* the backups succeeded and *before* the manifest is written. The hook then fails
    and its good work is discarded.
  - The manifest lists only this run's databases, but the stage keeps old `.bak` files
    (8.5).
  - `CommandTimeout = 0` (infinite) on BACKUP/VERIFYONLY means only hodd's kill can stop
    it, and that kill does not reach SQL Server (5.2).
- **11.7 `register-task.ps1`:**
  - It parses the config itself (1.5).
  - `New-ScheduledTaskTrigger -At $At` is in local time.
  - The paths have no quoting issues except `-Argument "backup --config `"$Config`""`. A
    config path ending in `\` (unlikely) would escape the closing quote in Windows argv
    parsing.
- **11.8 Writes outside owned locations.**
  - `brokkr.toml:17` hard-codes `/home/folk/Programs/hodd/tools/lint-stub-ar.sh`, an
    absolute path into one user's checkout. Out of my scope, but it is a host assumption in
    the build: any other checkout location or user breaks the windows-msvc sweep (the `AR`
    is not found, and the C build scripts fail). Use a path relative to the project, if
    brokkr supports one, or have brokkr expand a `${project_root}` variable.
  - Within scope: `hooks::run` writes `<name>.log` and the manifest into `run_dir`, which
    the tool owns. `sql-backup.ps1` writes into `-Stage`, which it owns by configuration.
    No writes into foreign ignored directories were found.

## Other things noticed

- `commands::status`'s `max_age` compares `age <= max`, where `age` is `now - last.time`
  and `last.time` is the journal append time of the commit, not the snapshot time. A run
  that commits at 23:59 after a 6h backup started at 18:00 reads as fresh from 23:59. That
  is arguably right, but design says "last complete backup is younger than", which is
  ambiguous. A future-dated `last_success` (clock skew) gives a negative age, which passes.
- `Status` has no `deny_unknown_fields` and `#[serde(default)]` only on some fields, so an
  older hodd reading a newer `status.json` fails on missing required fields. Meanwhile
  `version` exists but is unchecked (1.9).
- `hooks::run` with `budget == 0` (the deadline already passed) still spawns the hook and
  then kills it on the first poll. That costs a process start and leaves a log that says
  "timed out after 0s". Check the budget before spawning.
- `Journal::latest` keeps "order of first appearance", but `finish` finds `last_success` by
  `.rev()` over that order. A reconciled old run (re-appended late) keeps its early
  position, so this is correct. But `last_success.time` is the *reconciliation* time for a
  reconciled run (`Entry::new` stamps now), not the commit time. So `--max-age` can report a
  run that committed days ago, but was only reconciled today, as fresh. That is a real
  freshness bug. Take the time from the snapshot (`s.time`) when reconciling.
- `cli.rs`: `snapshots --json` has no doc comment, unlike the other flags, so `--help` shows
  it blank.
