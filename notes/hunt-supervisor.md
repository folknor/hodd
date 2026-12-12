# Hygiene hunt: supervisor and processes

Scope: `crates/hodd/src/` `supervisor.rs`, `platform.rs`, `worker.rs`, `protocol.rs`,
`interrupt.rs`, `lock.rs`, `bin/hodd-bench.rs`. Read into `hooks.rs`, `vss.rs`,
`status.rs`, `config.rs`, `logging.rs`, `exit.rs`, `ps/register-task.ps1`, the e2e
tests and the brokkr/clippy configuration where the questions led. Read only, nothing
built or run. Anything under `cfg(windows)` below is reasoned from the code, not observed.

Findings are grouped by question. Each one ends with whether the fixed version can be
held mechanically.

## 1. One value, one owner

### 1.1 The exit code 130 is spelled twice

`exit.rs` owns the code table (`Exit::Interrupted => 130`). The Unix signal handler in
`platform.rs` (`interrupt_handler::Registration::install`, `on_signal`) hard-codes
`libc::_exit(130)` for the second signal. The two agree today; nothing ties them.

Enforcement: make `Exit::code` a `const fn` (the `match` already allows it) and call
`_exit(Exit::Interrupted.code().into())`. A textlint rule for `_exit\(\d` in
`crates/hodd/src` would then hold it.

### 1.2 The "poll every 100 ms" fallback has four owners

- `platform.rs` `wait_ready` (Unix, no pidfd): `remaining.min(Duration::from_millis(100))`
- `platform.rs` `wait_ready` (neither Unix nor Windows): `sleep(remaining.min(Duration::from_millis(100)))`
- `vss.rs` `CLOSE_POLL = 100 ms` (how often the release wait re-reads the console close deadline)
- `rest.rs` `SLICE = 100 ms`

These exist for one reason: some wait cannot be woken by the interrupt `Wake`, so it
polls the interrupt state and the close deadline. Two are unnamed literals. The `vss.rs`
and `rest.rs` polls exist only because the close deadline cannot wake a waiter. If
`close_deadline` publication also notified the interrupt `Wake` (`on_console` already
calls `notify()`), and those waits selected on it, the `vss.rs` and `rest.rs` slices
could go. What would be left is one named "unwakeable wait" interval in `platform`.

Enforcement: a textlint rule against `Duration::from_millis\(` outside a named `const`
in this crate's `src/` is feasible (brokkr textlint supports `region = "code"`).
Narrower: one `pub(crate) const POLL_FALLBACK` in `platform` and a rule against the
literal `from_millis(100)`.

### 1.3 Reap bounds and the Task Scheduler margin are separate values that have to agree

- `supervisor.rs` `REAP_TIMEOUT = 120 s` (worker)
- `hooks.rs` `HOOK_REAP_TIMEOUT = 5 s`
- `supervisor.rs` `task_time_limit_minutes`: `BACKSTOP_MARGIN_MINUTES = 30`

The margin's doc says it "absorbs only the fixed bounds (such as worker and hook reap)
and synchronous work that cannot be cut". Nothing derives the margin from those bounds
or checks it against them. The hook reap is paid once per hook that times out, and the
number of hooks comes from the config. So the margin needed is
`REAP_TIMEOUT + n_hooks * HOOK_REAP_TIMEOUT + status LOCK_WAIT + ...`, and it is not
constant. A config with many hooks can in principle exceed it. The margin is safe
today only because 30 minutes is much larger than the realistic sum.

Fix: compute the margin from the named bounds and the configured hook count, in the
function `check-config --task-time-limit` already calls. Failing that, add a unit test
asserting `BACKSTOP_MARGIN >= REAP_TIMEOUT + MAX_HOOKS * HOOK_REAP_TIMEOUT + ...` with
an explicit hook cap in config validation.

Enforcement: a test can hold it once the inputs are named and in one module.

### 1.4 The console-close reserve does not cover the status lock wait (divergence)

`platform.rs`: `CLOSE_GRACE = 4 s` and `CLOSE_RESERVE = 1 s`, where the reserve is
"the part kept for the journal and status writes". `status.rs`: `LOCK_WAIT = 5 s`,
`LOCK_RETRY = 50 ms`. On a console close, cleanup waits stop at `close_deadline`
(`at + 3 s`), and then `publish_status` calls `status::write`. That call can wait up to
5 s for `.hodd-status.lock` (for example, `hodd status` holding it at that moment).
Windows ends the process at about 5 s after the event, and `on_console` returns at
`at + CLOSE_GRACE`, so the status write is cut. The two values have already diverged:
the reserve is 1 s and the wait it is meant to cover can be 5 s.

The journal append (fsync of the journal file and possibly the state directory) has no
bound at all.

Fix: thread a deadline into `status::write` (and the journal append). It would be
`close_deadline() + CLOSE_RESERVE` when closing, else the run deadline plus a fixed
slack. Then `LOCK_WAIT` becomes "min(5 s, time left)".

Enforcement: a signature (`write(path, &st, until: Instant)`) makes an unbounded call
unrepresentable. A unit test on the closing path can hold the arithmetic.

### 1.5 Three ways of writing "the version"

- `protocol::RELEASE = env!("CARGO_PKG_VERSION")`
- `worker.rs` `program_version = format!("hodd {}", env!("CARGO_PKG_VERSION"))`, stamped
  into every snapshot as `command` and `program_version`
- `clap`'s `version` attribute in `cli.rs`

They are the same source, so they cannot diverge. But the snapshot stamp's format
(`"hodd X"`) is assembled in the worker. Stock restic's format for this field is the
thing it has to match, and that is a repository-format decision that belongs in one
`const fn` beside `RELEASE`.

Enforcement: a textlint rule against `env!\("CARGO_PKG_VERSION"\)` outside
`protocol.rs`.

### 1.6 Sample and cap sizes for one kind of value are chosen per site

- `supervisor::diagnostics::MAX_WARNINGS = 50`
- `worker::MAX_FILE_ERRORS = 20`
- `worker::MAX_CHANGED_FILE_SAMPLES = 5`
- `journal::WARNING_SAMPLE = 20`
- the echo prefix in `read_worker_output`, a function-local `ECHO = 200`

Status has one reader (an operator or a monitor). How many lines of each kind it shows
is one policy, the status budget, and today it is spread over three modules. Two caps
share the value 20 by coincidence, not by reference.

Enforcement: once they are moved into a `status::limits` module, a textlint rule can
forbid `const MAX_.*: usize` elsewhere in `crates/hodd/src`. Weak but cheap.

### 1.7 `HODD_TAG` filtering and event source

`supervisor.rs` drops a user tag equal to `HODD_TAG` before adding it
(`tags.extend(cfg.tags.iter().filter(|t| *t != HODD_TAG))`), but does not filter
user tags that start with `RUN_TAG_PREFIX`. A user tag `hodd-run=<something>` would
attach a second run id to the snapshot. Reconciliation (`run_id_of` over every tag in
`listed_runs`) and parent selection (`any(|id| good.contains(id))`) would then trust
it: a configured tag can make an unrelated run id look committed, and journal compaction
uses `listed_runs`.

The rule "which tags are reserved" belongs in `protocol::tags`, applied at config
validation (refuse at boot), not filtered at the use site.

Enforcement: a `tags::is_reserved(&str)` used by config validation, plus a config test.

## 2. Values nobody can find, change, or trust

### 2.1 There is no answer to "what are the tunables of a run"

The tunables for supervision live as private consts in five files: `REAP_TIMEOUT`,
`FRAME_MAX`, `QUEUE`, `BACKSTOP_MARGIN_MINUTES` (function-local), `ECHO`
(function-local), `MAX_WARNINGS` (in a nested module), `CLOSE_GRACE`, `CLOSE_RESERVE`
(nested module in `platform.rs`), `HOOK_REAP_TIMEOUT`, `CLOSE_POLL`, `LOCK_WAIT`,
`LOCK_RETRY`, `MAX_FILE_ERRORS`, `MAX_CHANGED_FILE_SAMPLES`,
`MAX_STORED_PARENT_SNAPSHOT`, and the 64 KiB / 16 MiB registry buffer limits inside
`files_not_to_backup`. Configured knobs (`max-runtime`, `cleanup-budget`,
`vss-cleanup-timeout`) are in `config.rs`. The fixed ones that interact with them
(1.3, 1.4, 2.2) are not visible from there.

Fix: a `limits` module (or a `RunBounds` struct built once from config plus the fixed
values) that `Run` holds. It would carry the cross-checks of 1.3, 1.4 and 2.2 in one
`validate()`.

Enforcement: structural only: a struct passed by value makes the set discoverable, and a
test on its `validate()` holds the relations. A textlint can forbid `const .*: Duration`
outside that module.

### 2.2 Worker reap is not clamped to the run deadline, unlike every other cleanup wait

Config validation requires only `cleanup-budget < max-runtime` (and positive). The
worker is stopped at the soft deadline (`deadline - cleanup_budget`) and then reaped for
up to `REAP_TIMEOUT` (120 s). VSS release is clamped to `self.deadline()`. After hooks
are budgeted to `deadline()`. Worker reap is clamped only to the console close.

With `cleanup-budget = "30s"` (valid), a stuck worker takes the run 90 s past
`max-runtime`. VSS release is then handed an already-expired deadline, and after hooks
get zero. The `max-runtime` doc ("every configured wait of the run ends by
`max-runtime`") is false for this wait.

Fix: either clamp the reap to `deadline()` (and accept an `Unconfirmed` sooner), or
validate `cleanup-budget >= REAP_TIMEOUT + vss-cleanup-timeout` at config load and say
so in the refusal.

Enforcement: config validation plus a test. The clamp version is held by making
`terminate_and_reap` take an `Instant` deadline rather than a `Duration` (see 5.1).

### 2.3 `REAP_TIMEOUT` has no injection point, by stated choice

The comment says no test process can refuse a kill, so a shorter bound would exercise
nothing. That is right for Linux `SIGKILL`. It is not right for the paths where the kill
"succeeds" but the exit is never observed: a process in uninterruptible sleep (D state
on an NFS or FUSE read, which is exactly what a backup worker does), or a Windows process
stuck in a kernel I/O on a dying volume or shadow device. Those are the real
`Unconfirmed::TimedOut` cases, and the `Worker::Unconfirmed -> VssRelease::Left` path
they drive is only covered by `release_action`'s unit tests, not end to end.

Enforcement: n/a. This is a test-coverage decision, recorded here because the comment's
reasoning does not hold on the host that matters.

### 2.4 Test-seam environment variables are read at use, with three different empty-value rules

- `HODD_FAKE_WORKER_HANG` (`worker.rs`): compared to a point name. An empty value or a
  typo (`after-start`) silently never hangs, and the test then times out rather than
  failing.
- `HODD_FAKE_WORKER_MARKER`: read only if the hang matched. An empty value is a write to
  `""` that fails silently (`_ = std::fs::write`).
- `HODD_BENCH_WORKER_REPORT` (`worker.rs`, twice: once for `count_source_work`, once for
  the report path): `is_some()`, so an empty value counts as set. The worker then fails
  writing `""` and returns `fatal` after the snapshot has been committed and `Committed`
  sent. The run ends `Partial` "after commit", and the benchmark sees a partial run, not
  a harness error.
- `HODD_FAKE_VSS` (`vss.rs`): an empty value is an error, but it is reported only when
  `vss::system()` is first called. That happens in `start_vss`, after the repository
  open, the listing, reconciliation and the before-snapshot hooks.

So the same project has three resolution rules for "set": compared, `is_some`, and
validated-late. None is read once at startup. The worker-side two are read in the
worker process, so the supervisor cannot even validate them.

Fix: one `test_seams` module that reads every `HODD_FAKE_*` / `HODD_BENCH_*` variable
once in `main`, with one rule (unset = off, empty = refuse, unknown value = refuse) and a
refusal at boot. The worker gets its seams in the `Job`, or by reading the same module.

Enforcement: a textlint rule forbidding `env::var(_os)?\("HODD_` outside that module.
The e2e tests' literal names can stay as independent wire assertions, like the run-tag
rule's exceptions.

### 2.5 `FilesNotToBackup` and the Windows host paths are read mid-run, swallowing their errors

`exclude_host_paths()` and `files_not_to_backup()` are called from `Run::excludes`, after
the repository open and before the hooks. `check-config` validates excludes but, as far
as this scope shows, not against these host reads. Registry failures in
`exclude_host_paths` collapse to `None` per value (`profile_list_value` returns `None` on
any error, and `profile_image_paths` breaks out on the first enumeration error). The
supervisor then warns only "host-rooted patterns omitted because the host directory they
depend on is unavailable", which names neither the directory nor the error. See 4.2.

Enforcement: a `Result`-returning `exclude_host_paths` makes swallowing a visible choice
at the call site. Not lintable beyond that.

## 3. One channel, one implementation

### 3.1 Every per-file error goes to a log that is discarded by default

`worker.rs` `BackupDiagnostics::error` says "the log is the only full record of which
files this backup missed", and status says "N more file errors not shown" / "See the log
for details." The log is `logging.rs`'s stderr logger. `ps/register-task.ps1` redirects
stderr only when `-LogDirectory` is given. Without it, the task's action is `hodd.exe`
directly and Task Scheduler discards stderr. With it, the files are fixed names
(`hodd-scheduled-backup.stderr.txt`) and `Start-Process -RedirectStandardError`
truncates them each run. So the "only full record" is either nowhere, or kept for one
run. The status text points the operator at something that, in the default
registration, does not exist.

Fix: give the log a home hodd owns, rotated with the run directories that
`prune_run_dirs` already keeps (`KEPT_RUN_DIRS = 30`): for example
`<state>/runs/<run-id>/hodd.log`, written by the supervisor, with the worker's stderr
piped into it rather than inherited. Or write the full error list into the run
directory as a file and cite that path in status instead of "the log".

Enforcement: structural. The supervisor owns the worker's stderr handle. A test can
check that the status message names an existing path.

### 3.2 Log lines carry a pid but not the run id, and no timestamp

`logging.rs` writes `hodd[<pid>] <level>: <msg>`. About half the supervisor messages
prefix `run {id}:` by hand: the deadline, VSS, worker start, status and journal
messages. The other half do not:

- `parent snapshot {p}` / `no hodd parent: reading all files`
- `snapshot {id} saved`
- `hook {name} ({phase})`
- every hook failure
- the VSS release warnings (`{label}: ...`)
- `FilesNotToBackup: ...`
- `listing snapshots failed`
- `reading FilesNotToBackup failed`
- `state directory bound to repository`
- the passed-over-keys warning
- every `Msg::Warning` relayed from the worker

The worker's own lines (every per-file error, and `fatal`) have the worker's pid, which
appears nowhere else. One `debug` line, `worker: running job for run {id}`, shows only
at `-v`. Correlating the worker's file errors with a run needs that debug line. There is
no timestamp anywhere, so a log file cannot be lined up with `status.json`'s `started` /
`finished`, the event log, or the NAS's logs.

Fix: the logger formats a run context set once (a `static OnceLock<String>` set by the
supervisor after `RunId::random`, and by the worker from `job.run_id`) plus a UTC
timestamp, and the hand-written `run {}:` prefixes go.

Enforcement: once the logger prefixes it, a textlint against `"run \{\}: ` /
`"run \{run_id\}` in `log::`/`diagnostics.` calls holds the removal. The timestamp needs
the clock. `clippy.toml` disallows `Timestamp::now`, so it takes one deliberate
`#[expect]` in `logging.rs`.

### 3.3 Fatal worker messages are logged twice; warnings once; errors in between

The worker's `fatal()` does `log::error!` and sends `Msg::Fatal`. The supervisor records
it with `diagnostics.error`, which logs again. Both go to the same inherited stderr, so
every worker fatal appears twice, under two pids. Worker `Msg::Warning`s are not logged
by the worker (`supervisor.rs` "The worker does not log the warnings it returns"), so
those appear once. Per-file errors are logged by the worker and not by the supervisor.
That gives three conventions for one channel.

Fix: the rule "whoever records into status logs" is what `Diagnostics` already embodies.
The worker should log nothing it also sends.

Enforcement: hard to lint. A unit test of `worker::fatal` against a capturing logger
could hold "sent, not logged".

### 3.4 Level of the same event differs by path

- A controlled stop is `warn` in the log and an error in status (`Diagnostics::stopped`,
  documented).
- Per-file errors are logged at `warn` by the worker but land in status `errors`.
- The "N more file errors not shown" line is logged at `error`.
- `deadline_before` (stopped, `warn`) and the deadline stop of the worker (also
  `stopped`) are consistent. But `reading worker output failed` becomes a
  `Msg::Warning`, while `worker wrote a line over FRAME_MAX` and
  `worker said something unreadable` are logged at `warn` directly and never reach
  status. Status then shows a `Commit::Unknown` / partial outcome with no warning that
  explains why the report was incomplete.

Fix: `read_worker_output` should report its discards through `send` (as it already does
for the read error) so they reach status.

Enforcement: test (`reader_skips_an_over_long_line...` could assert a warning message
was produced).

### 3.5 Operator-facing remediation text assembled per site

Refusal strings with their remedies are built ad hoc where they arise:

- "re-run register-task.ps1"
- "give this repository its own state directory, or clear this one ..."
- "repair or clear it ..."
- `password_os` Unix: "use \"plain\" for tests"

The last one is operator text that talks about tests. These are fine individually, but
the script name `register-task.ps1` is spelled in `supervisor.rs` and in
`task_time_limit_minutes`'s doc, with no link to `ps/`. Low priority.

Enforcement: none worth building.

### 3.6 `hodd-bench` writes its report with `writeln!(io::stdout())`

`clippy.toml` bans `print!`/`println!` because stdout carries the worker protocol. The
bench binary is a separate process, so the write is harmless, but it is the pattern the
ban exists to stop. The ban's own comment admits direct `io::stdout()` writes slip
through. The worker's `send_checked` is the one legitimate writer.

Enforcement: add `std::io::stdout` to `disallowed-methods` with an `#[expect]` at
`send_checked`, `commands/report.rs` and `hodd-bench`. That closes the gap the comment
names for this crate's own code.

## 4. Errors

### 4.1 Lock, run-id and maintenance-window failures never reach status

`backup_inner` returns before any status write when:

- `lock::acquire` errors (state directory not creatable, not canonicalisable, ancestor
  `sync_dir` fails, which `lock.rs` says "refuses the run")
- `RunId::random` fails
- the run is inside `no-start-after`

For a held lock and the maintenance window this is the documented intent. For an IO
error on the state directory it means a host whose state directory broke (permissions,
full disk, a NAS-mounted ancestor that cannot be fsynced) silently stops backing up. The
last status keeps saying the previous success, and only `check-status --max-age` (if
configured) eventually notices. The failure text goes to stderr, which by default is
nowhere (3.1). With `event-log = true` nothing is written to the event log either,
because `eventlog::write` is only reached from `publish_status`.

Fix: a "pre-run failure" path that writes the event log entry (it needs no state
directory) and, when the status file's directory is writable, a minimal status. Or at
least log through the event log.

Enforcement: an e2e test with an unwritable state directory asserting an event or status.

### 4.2 Host-path and privilege failures lose the OS error

- `enable_privileges` returns only the names that failed. An `OpenProcessToken` failure
  and `ERROR_NOT_ALL_ASSIGNED` (the account lacks the privilege, which is the case that
  matters: SeBackupPrivilege missing means ACL-protected files fail with access denied)
  both become "could not enable SeBackupPrivilege, SeSecurityPrivilege". The operator
  cannot tell "not held by this account" from "API failed".
- `exclude_host_paths` / `profile_list_value` / `system_windows_directory`: every error
  becomes `None` (2.5).
- `profile_image_paths` stops enumerating at the first non-success, so a transient error
  silently truncates the list of profile roots that exclusions hang off.

Enforcement: return `Vec<(String, io::Error)>` / `Result`. The type then carries the
cause to the message.

### 4.3 `expect` on supervisor invariants that a type could carry

`run_worker` has three:

- `child.take_stdout().expect("piped")`
- `fatal.expect("settled as failed")`
- `self.result.as_ref().expect("settled as reported")`

The function returns `Exit`, so the workspace lint (`unwrap_in_result`) does not apply.
The second and third rest on `settle` being called with `fatal: fatal.is_some()` and
`has_result: self.result.is_some()`. That is two booleans standing in for two options,
with the invariant held by the caller passing matching values. A panic here happens
after the worker was spawned and possibly committed. It would unwind out of
`backup_inner` with no status, no journal end entry, and the VSS set dropped
(`SnapshotSet::drop` signals abort, which the comment in `release_vss` calls "the wrong
operation after a repository commit").

Fix: `Ending::Failed { exit, message: String }` and `Ending::Reported(WorkerResult)`,
with `settle` taking the options by value. `spawn_worker` should return the stdio
already split out of the child (`(ContainedChild, ChildStdin, ChildStdout)`), so
"piped" is a type, not a hope.

Enforcement: the types themselves. Also consider `clippy::expect_used` for
`supervisor.rs` (it is not in the workspace deny list).

### 4.4 `thread::spawn` for the reader panics on failure; the job-writer thread does not

The job writer uses `thread::Builder::spawn` and maps the error into a stop-and-fail.
The output reader, spawned a few lines later, uses `thread::spawn`, which panics if the
OS refuses a thread. That is the same consequence as 4.3, with the worker already alive
and holding the job. Two adjacent spawns follow two policies.

Enforcement: add `std::thread::spawn` to `disallowed-methods` (production code only
needs `Builder`, which also names threads; `vss-release` is named, the reader and job
writer are not).

### 4.5 Worker `send` swallows write errors without a trace

`worker::send` discards `send_checked`'s error. That is deliberate after `started` (the
commit must proceed). But nothing is logged, so a supervisor whose reader died leaves
the worker archiving for hours with every warning, `Committed` and `Result` dropped, and
no line on stderr saying so. Log the first failure once (an `AtomicBool`).

Enforcement: none mechanical.

### 4.6 Hook "exit unconfirmed" message is wrong under a console close

`hooks.rs` `stop_error` says `hook exit unconfirmed after {HOOK_REAP_TIMEOUT:?}`, but
`terminate_and_reap` clamps the wait to the close deadline. The worker path
(`supervisor.rs`) distinguishes "within the console close grace" from
"after {REAP_TIMEOUT}s". Two renderings of one `Unconfirmed::TimedOut` exist and one is
wrong. The hook version also formats with `Debug` (`5s`), the worker version with
`as_secs()`.

Fix: `Unconfirmed::TimedOut { waited: Duration, cut_by_close: bool }`, rendered once by
a `Display` in `platform`.

Enforcement: the type.

## 5. Policy invented per call site

### 5.1 Deadline arithmetic is done in three currencies

- `supervise_with_output` takes `(start: Instant, limit: Duration)`.
- `terminate_and_reap` takes a `timeout: Duration` measured from its own `Instant::now()`
  and clamps to `close_deadline()`.
- `vss::release` takes `timeout: Duration` plus `run_deadline: Option<Instant>` and
  clamps to close inside a 100 ms poll.
- `hooks::run` takes a `budget: Duration` computed by the supervisor from
  `soft_deadline()` or `deadline()`.
- `rest::Budget::new(Instant)`.
- `wait_ready` takes `remaining: Duration`.

Each site re-derives "min(own bound, run deadline, close deadline)" and gets it
differently: the worker reap omits the run deadline (2.2), the hook reap omits it, VSS
includes it, and REST includes the soft deadline.

Fix: one `Deadline` value (`Instant` plus a `Cutoff` reason) with
`Deadline::min(...)`, `.remaining()` and `.with_close()`, passed to every wait. The
"why did it stop" labels (`Cutoff::{Timeout, RunDeadline, ConsoleClose}` in `vss.rs`,
`ChildStop` and `Unconfirmed` in `platform.rs`) collapse into it.

Enforcement: signatures. Once every wait takes a `Deadline`, a raw `Duration` timeout
parameter in `platform`/`vss`/`hooks` is a review flag, and textlint can catch
`timeout: Duration` in those files.

### 5.2 Wire validation is uneven inside the protocol

`Job`, `ResolverSpec`, `Artifact`, `WorkerResult` and `Msg` carry `deny_unknown_fields`.
`Summary` and `ArtifactCheck`, nested inside `WorkerResult`, do not. A skewed worker
adding a summary counter is rejected at the top level but accepted inside `summary`, and
the new value is dropped silently. `Summary.unrepaired_trees` and `ArtifactCheck.problem`
are `#[serde(default)]` "for older status.json", which also makes them optional on the
worker wire, where the version check already guarantees equal builds.

Fix: separate wire types from status types (see 10.2), and deny unknown fields on all of
them.

Enforcement: a unit test that walks every `Deserialize` type in `protocol` and asserts an
extra field is refused (the existing `msg_rejects_unknown_fields...` covers the top level
only). Or a textlint requiring `deny_unknown_fields` on every `#[derive(...Deserialize`
in `protocol.rs`.

### 5.3 Cleanup on spawn failure: Unix and Windows contain differently

`ContainedChild` holds a `Group`. On Windows, `Group` has a `Drop` that closes the job
and kills everything. On Unix, `Group` has no `Drop`, so a `ContainedChild` dropped
without `stop()` (any panic between spawn and supervision, see 4.3 and 4.4, or a future
early return) leaves the whole process group running. Linux `PDEATHSIG` covers only the
direct child and only on the spawning thread's death, not on an unwind that keeps the
process alive. The module docs present the two as equivalent containment.

Fix: a Unix `Drop for ContainedChild` that does `group.kill()` then a non-blocking
`try_wait`. The `pgid` is still pinned while unreaped, which is the invariant
`ContainedChild` already documents.

Enforcement: a unit test that drops a spawned `ContainedChild` holding `sleep` and checks
that the group is gone.

### 5.4 Windows spawn lock covers only hodd's own `CreateProcessW` calls

`win::spawn_in_job` duplicates the three stdio handles as inheritable and calls
`CreateProcessW(bInheritHandles = TRUE)` without `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
`lock_spawn` serialises hodd's spawns. But std's `Command::spawn` (used by any
dependency, and by `rest.rs`'s test) has its own private lock, and any other inheritable
handle in the process at that moment leaks into the worker and into hooks. A hook is
operator code that may start long-lived services. If one inherited the worker's stdout
write end, the supervisor's reader join would wait on it. Today the supervisor
serialises worker and hooks, so this is a latent rather than live hazard.

Fix: add `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` with exactly the three handles. The
attribute list is already built, so this needs only a second attribute. The lock then
becomes unnecessary.

Enforcement: Windows CI could assert, from inside a hook, that no unexpected handles
are inherited. Otherwise none.

## 6. Ambient dependencies

`backup_inner`'s doc lists the ambient reads and argues against an injected context. The
argument is coherent. Within it:

- `add_files_not_to_backup` expands `FilesNotToBackup` `%VAR%`s from the supervisor's
  own environment (`std::env::var(name).ok()`). Under Task Scheduler as SYSTEM,
  `%USERPROFILE%` / `%APPDATA%` expand to the systemprofile, not the users the entries
  were written for, so per-user FNTB entries exclude the wrong place (or nothing) and no
  warning says so. A non-UTF-8 value is treated as unset (`var`, not `var_os`). This is
  a correctness assumption about the running user as much as an ambient read.
- `TimeZone::try_system()` with a UTC fallback on error: a host with a broken zone runs
  the maintenance window in UTC, with a warning. That is deliberate and visible.
- `std::env::current_exe()` for the worker: if the binary was replaced mid-run, the
  release check catches it only if the version string changed (10.1).
- The interrupt state is process-global statics (`STATE`, `CLOSE_AT`, `WAKE`,
  `REGISTRATION`). `vss::release_until` takes `close` as a function for tests.
  `terminate_and_reap` and `run_hooks` read `interrupt_close_deadline()` directly, so
  the close-clamped reap and the "hook not run: the console is closing" branch have no
  test seam. The `Deadline` of 5.1 would carry it.

Enforcement: the `Deadline` type for the close. For FNTB expansion, the decision is
semantic (refuse per-user variables, or expand from the profile). Then a unit test
against `hodd_source::fntb::to_globs` holds it.

## 7. Shared state and locking

### 7.1 The interrupt module is safe by careful ordering, and one path leaves stale state

- `on_console` (Windows) writes `CLOSE_AT` before `request(CLOSING)`. If the request
  comes back `Inactive` (handler still registered after `done()` set `IDLE`, or before
  `install` set `ACTIVE`), it returns 0 with `CLOSE_AT` left `Some`. Nothing clears it
  except `done()`, and a later `install()` does not reset it. In one-command-per-process
  use it is harmless. It is the kind of invariant that rests on call order.
- `install()` stores `ACTIVE` before `register()` and resets to `IDLE` on failure. A
  signal in that window is taken as a real request with no handler to wake.
- The handler blocks on `DONE.wait_timeout_while(CLOSE_AT guard, ...)`. It uses the
  `CLOSE_AT` mutex as the condvar's mutex, so `close_deadline()` readers and `done()`
  contend with the handler's wait for the same lock. That is correct because the condvar
  releases it while waiting, but `close_deadline` is called in tight loops
  (`terminate_and_reap`, the reader-join loop, `vss` polling). A dedicated mutex for the
  condvar would decouple them.

Fix: put `STATE` and `CLOSE_AT` into one `AtomicU64` (state plus close offset from a
process-start `Instant`). Then publication is a single store, and the handler, the
readers and `done()` never take a lock.

Enforcement: structural (one atomic).

### 7.2 The `Wake` singleton is shared by every waiter

`interrupt_handler::WAKE` is one socket pair (Unix) or one auto-reset event (Windows)
for the process. `wait_ready` clears it on wake (Unix: a single 4 KiB read; Windows:
auto-reset). If two threads ever wait on it (the VSS release thread and the main thread,
for example), one consumes the other's wakeup. Today only the main thread waits on it;
nothing prevents a second waiter.

Enforcement: make `wake()` private to `platform` and have `wait_ready` be the only
reader (it already is). Document it as single-consumer on the type.

### 7.3 Two writers of `self.commit`

`Run.commit` is set by `drain` (on `Committed` and on a `Result` naming a snapshot) and
then overwritten by `settle`'s output, which reads it back through
`committed: self.commit == Commit::Committed`. It is correct, but the commit rule is
split between `drain` (sets `Committed`) and `settle` (derives `Not`/`Unknown`).

Fix: `drain` accumulates facts into the `WorkerOutcome` (`committed_id: Option<String>`)
and only `settle` writes `self.commit`.

Enforcement: structural.

## 8. Unbounded growth

- `Diagnostics.errors` is uncapped, while `warnings` is capped at 50. Most errors are
  fixed-count, but `run_worker` pushes one error per artifact missing from the snapshot,
  and the artifact count comes from hook manifests with no visible cap. A manifest
  listing 100 000 files that all fail produces a 100 000-entry `errors` list in
  `status.json`, every one logged.
- The worker's result size scales with artifact count, and `FRAME_MAX` (32 MiB)
  discards a larger line. The run then degrades to "no report" (partial or fatal) with
  nothing in status saying it was the frame cap (3.4). The manifest artifact count is not
  bounded against `FRAME_MAX`. One owner should derive one from the other: cap the
  manifest at a count whose worst-case `ArtifactCheck` encoding fits.
- `ErrorSample` caps the count at 20 but not the length of each message, and neither do
  `Diagnostics::warn` or `Msg::Warning`. One pathological path (a 32 KiB NTFS path, or a
  hostile hook manifest path echoed back in "artifact ... missing") is stored whole in
  status and in the event log message.
- `worker::read_job` and the supervisor's `encode_job` are unbounded, but both sides are
  hodd, so that is acceptable.
- `files_not_to_backup` allocates a 16 384-unit name buffer and a 64 KiB data buffer per
  value, inside the loop, growing to 16 MiB. That is bounded, but it is reallocated per
  value; it only needs to be hoisted.

Enforcement: caps in one place (2.1, 1.6) and a test for the manifest/frame relation.

## 9. Secrets in diagnostic output

What holds:

- The master key is `Zeroizing`, `Debug`-redacted, encoded into an exact-size zeroizing
  buffer, and decoded straight into one.
- The worker's job-parse error avoids `serde_json`'s message.
- The password is dropped right after the open.

Gaps:

- `read_worker_output` echoes up to 200 characters of any unreadable worker stdout line
  to the log. The worker's stdout is shared by every crate it links (the `clippy.toml`
  comment says so), so a dependency's stray print lands in the log verbatim. That is not
  a secret today, but it is the one place where arbitrary worker-process output goes to
  diagnostics unfiltered.
- The worker inherits the supervisor's entire environment: Unix `Command` default, and
  Windows `spawn_worker` passes a null environment block. Hooks get an allowlist, the
  worker gets everything. Nothing in the repository puts a secret in the environment
  (the password comes from a file), but the asymmetry means a future `HODD_PASSWORD`-style
  variable would reach the worker and any process the worker starts, while the hook
  allowlist was built precisely to stop that. The worker needs `PATH`/`SystemRoot`-class
  variables and the test seams.
- `Job.repository` (the URL) is quoted in worker fatals ("repository at {} is now ...").
  If a REST URL with userinfo (`https://user:pass@nas/`) is accepted by config, it
  reaches status and the event log. Whether config refuses userinfo is outside this
  scope, so check it.

Enforcement: an allowlisted worker environment (the hook allowlist machinery exists in
`hooks.rs`), plus a config test refusing URL userinfo.

## 10. Code that is no longer load-bearing

### 10.1 `protocol::RELEASE` check has had one value since it was added

`RELEASE = env!("CARGO_PKG_VERSION")` and the crate version is `0.1.0`. There are no
releases and no deployments (AGENTS.md), so every supervisor and worker pair compares
`"0.1.0" == "0.1.0"`. The skew it is meant to catch (the binary replaced between
supervisor start and worker spawn) is a rebuild of the same version, which its own
comment admits it cannot see. `VERSION = 6` is the hand-bumped one. As written, the
release check guards nothing. Either replace it with a build identifier (a `build.rs`
embedding a hash of the executable's sources, or a build nonce) or delete it.

### 10.2 Compatibility for status files and workers nobody runs

AGENTS.md: "We keep no other backwards compatibility: not in config keys, the worker
protocol, `status.json` ...". In scope:

- `Job.repository` is renamed on the wire to `repository-url`, with the comment "Require
  a different key so legacy workers reject the job before opening the repo". That is
  compatibility for a legacy worker, which `VERSION`/`RELEASE` already reject before
  decoding the rest.
- `ArtifactCheck.problem` has `#[serde(default)]`, with the comment "older reports can
  omit the field".
- `Summary.unrepaired_trees` has `#[serde(default, ...)]`, with the comment "including
  reports written before this counter existed".
- `hooks.rs`: "Keep the log path in the existing diagnostic string for status v1."

All four are migration affordances against an invariant that says there is nothing to
migrate. They also explain 5.2: the protocol types double as status types, so status
compatibility leaks into the wire. The structural fix is separate wire and status types,
with the status ones owned by `status.rs`.

Enforcement: none mechanical. These are comments, not code paths.

### 10.3 Branches for targets hodd never builds

`platform.rs` carries `#[cfg(not(any(unix, windows)))]` variants of `Wake`,
`ProcessWait`, `wait_ready`, `prepare`, `exited_unreaped`, `Group` and `Registration`,
plus `#[cfg(not(any(target_os = "linux", windows)))]` `ProcessWait` and the non-Linux
Unix path of `wait_ready`. hodd targets Windows (production) and Linux (tests). No
brokkr lint sweep compiles a third target, so these are never even type-checked. The
evidence that they are dead is that `brokkr.toml`'s only extra sweep targets are
`x86_64-pc-windows-msvc`. Delete them and add `compile_error!` for other targets, or add
a sweep (for example `aarch64-apple-darwin`) if macOS development is wanted.

### 10.4 `interrupt.rs` is a rename shim

It re-exports `platform::{install_interrupt as install, interrupt_close_deadline as
close_deadline, ...}`, which `platform` itself re-exports from its private
`interrupt_handler` module under the prefixed names. So each function has three names.
Inside `platform` the prefixed names are used, outside the short ones. Move
`interrupt_handler` into `interrupt.rs` (it is about 250 lines and already a
self-contained module; it needs only `platform::Wake`) and drop both rename layers.

### 10.5 `ContainedChild::supervise` vs `supervise_with_output`

`supervise` is a thin wrapper used only by hooks, passing `None` and an infallible drain.
That is harmless, but once hooks gain a `Deadline` (5.1) the two signatures will drift.
Fold them into one.

### 10.6 `ResolverSpec::Prefix` is a test-only variant in the production protocol

It is documented "never produced on Windows", yet a Windows worker decodes and honours
it. It exists for the Linux fake VSS. Gate it, or accept it with a refusal in the
Windows worker. Today a production worker will read whatever directory a `Prefix` job
names.

### 10.7 `create_private_dir_all` on Unix is not private

The Unix version is plain `create_dir_all` (default umask permissions), and
`write_private` is `0o600`. The name promises the Windows semantics (protected DACL). It
matters only for Linux tests, but the next caller reading the name will trust it. Use
`DirBuilder::mode(0o700)` or rename the function.

### 10.8 `hodd-bench` lives in the wrong crate

`src/bin/hodd-bench.rs` calls only `hodd_repo::bench::run_pipeline`. It uses nothing
from `hodd`, but it is built by and feature-gated through `hodd`'s manifest. It belongs
in `hodd-repo` (as a `[[bin]]` or an example under its `bench-harness` feature).
`scenario: String` and `cycles: usize` are validated only by `hodd_repo::bench` and the
Lua script's `max = 64`. A `clap::ValueEnum` would refuse a bad scenario at parse time.

## 11. Where it assumes it runs

- Linux `machine_host_name` reads `/proc/sys/kernel/hostname` with no `uname` fallback.
  Without procfs (some containers), `snapshot_host` fails and the run is fatal unless
  `[repository] host` is set. That is a refusal, which is acceptable, and the trailing
  newline is trimmed by the caller.
- pidfd (Linux 5.3 and later): on an older kernel, every spawn logs a `warn` and
  supervision degrades to 100 ms polling. That is visible.
- `PR_SET_PDEATHSIG` is tied to the spawning thread. The comment relies on "the
  spawning thread is the supervisor's main thread". Nothing enforces that `spawn_worker`
  or `spawn_contained` are called from the main thread. Moving supervision onto a helper
  thread would silently make every worker die when that thread ends. Enforcement: a
  `debug_assert` comparing `gettid() == getpid()` inside `prepare`.
- Task Scheduler wrapper: with `-LogDirectory`, the task runs `pwsh`, which runs
  `Start-Process hodd.exe -Wait`. `ExecutionTimeLimit` / "End" then terminates the task's
  process. Whether that reaches `hodd.exe` (a separate process tree started by
  `Start-Process`) depends on Task Scheduler's job object, and nothing here proves it.
  `interrupt.rs` says the hard kill "terminates the process without any notification ...
  the job object takes the worker". That is true for the direct registration and
  unproven for the wrapped one. If `hodd.exe` survives, the next run finds the run lock
  held (exit 11) until the orphan finishes. Worth a Windows CI case.
- `lock.rs` `sync_ancestors` fsyncs every ancestor up to `/` on every run, and refuses
  the run if any cannot be opened. On Linux test hosts with a state directory under a
  path whose ancestor is unreadable to the user (some CI sandboxes), that is a refusal at
  boot. Fine, just noted as a host assumption.
- `lost_host_patterns` uses stand-in paths `C:\Windows` and `C:\Users` only to count
  patterns. They are never written or read, so this is harmless.
- Writes outside owned locations: in this scope, the only write outside the configured
  state, cache and status paths is the test-seam marker (`HODD_FAKE_WORKER_MARKER`) and
  the bench report (`HODD_BENCH_WORKER_REPORT`), both caller-named. Nothing writes into
  `target/` or another tool's directory.

## Lateral notes

- `supervisor.rs` `Run.roots` comment: "Filled in by `main` through
  `Config::validated_roots`". It means `Run::main`, not the binary's `main`. Reword
  ("filled in by `Run::main`").
- `backup_inner` measures `max-runtime` from after the lock, the journal append (with
  fsync) and the no-start-after check. Task Scheduler's `ExecutionTimeLimit` counts from
  process start. The 30-minute margin absorbs the difference, which is another unlisted
  input to 1.3.
- `no-start-after` refusal exits `Fatal` (1), the same code as a real failure, and
  writes no status. A wrapper or monitor cannot tell "policy said not now" from "broke".
  A dedicated exit code would separate them.
- `Wake::notify` on Unix treats any write error other than `EINTR` as "already pending"
  (the comment says a full socket). `EBADF` after a teardown would be silently swallowed
  too. That is harmless because `WAKE` lives for the process.
- `files_not_to_backup`: on `ERROR_MORE_DATA` with `data.len() >= 16 MiB`, the loop
  breaks with `r = ERROR_MORE_DATA`, which is then returned as an error for the whole
  key. One oversized value fails all FNTB reading (the supervisor warns and skips
  everything) rather than skipping that value.
