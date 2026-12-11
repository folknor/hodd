# Hunt: hodd run machinery

Scope: `crates/hodd/src/{supervisor,worker,protocol,interrupt,lock,password,platform,rest,repo,vss}.rs`,
`crates/hodd/tests/{e2e,rest_server}.rs`. Read in full, plus the parts of `config.rs`,
`commands.rs`, `logging.rs`, `eventlog.rs`, `status.rs` (constants), `hodd-repo`'s
`LocalBackend::new` and `docs/design.md` §6-§7, §12 that the scope leans on.

Existing enforcement seen: `brokkr.toml` has only the `windows-msvc` clippy lint sweep (with
`tools/lint-stub-ar.sh`). There is no `clippy.toml`, so no `disallowed-methods`,
`disallowed-macros` or `disallowed-types` rules exist yet. Several fixes below name one of
those as the enforcement. Adding the file is cheap, and the sweep already runs clippy on
both targets.

Findings are numbered for reference only. The numbers are not a ranking.

---

## A. Bugs found while reading (facts, not predictions)

**A1. Supervisor-level errors are truncated out of status by the worker's errors.**
In `supervisor.rs` `run_worker`, `self.errors.extend(r.errors)` adds up to `MAX_ERRORS`
(20) per-file worker errors. Only after that does it push `root {root} was blocked`,
`artifact {} missing from the snapshot: ...` and `worker did not check every manifest
artifact`. Then `finish` does `self.errors.truncate(MAX_ERRORS)`. A run with 20 or more
unreadable files and a missing SQL artifact therefore reports exit 3 with status
`errors` that lists 20 file errors and never says the artifact is missing. That is the
single most important line for the operator. Errors also get no "N more not shown" line,
while warnings do (`warning_count`).
Fix: keep run-level errors and per-file errors as separate fields (or put run-level ones
first) and cap only the per-file list. Enforce with an e2e test (20 unreadable files plus a
missing artifact; assert the artifact line is present).

**A2. `child.try_wait()` returning `Err` breaks the loop without killing the worker.**
`run_worker`: `Err(e) => { self.error(...); break; }` leaves `stuck = false` and the child
running. Then `reader.join()` blocks until the worker closes stdout. That wait has no
deadline and no interrupt check. Once it returns, `release_vss` runs with
`worker_stuck == false` even though nothing proved the worker exited. That breaks the step-7
invariant ("never release while the worker may still read"). Fix: treat a wait error like a
stop (kill, bounded reap, mark stuck on failure). Better still, make "worker exited" a
type that `release_vss` requires (see C3).

**A3. The worker's exit status is discarded.** `Ok(Some(_)) => break` drops the
`ExitStatus`. A panicking worker (exit 101), a worker killed by a signal or OOM, and a worker
that failed `current_exe` re-exec all show up as the bare `worker ended without a report`,
with no code or signal. Fix: put the status in the error text.

**A4. Privilege failures never reach status.** `worker::execute` logs
`could not enable SeBackupPrivilege, ...` at warn and carries on. A host where SYSTEM lacks
the privilege then degrades silently into per-file access errors (or worse, unnoticed
skipped ACL'd trees). The line is only in the inherited stderr, which a scheduled task
usually discards. It belongs in `WorkerResult.warnings` (or `errors`), the way
`parent_warning` already is.

**A5. Stale comment that is also a missing feature: `password.rs` Unix `echo_off`.**
"No termios without libc; Linux is tests only. Input is echoed." `libc` is a
`cfg(unix)` dependency of this crate (`Cargo.toml`, used by `interrupt.rs`). The comment is
wrong, and `hodd password set` on Linux echoes the password.

**A6. REST retry classifies every 4xx as permanent, including 408 and 429.**
`impl Transient for reqwest::Error`: `s.is_client_error() || s == 507`. 408 Request
Timeout and 429 Too Many Requests are the two 4xx codes that mean "try again". A
rate-limiting proxy in front of rest-server fails the run on the first 429. Fix: an
explicit allow/deny table, with a unit test per status.

**A7. The supervisor can overrun `max-runtime` without bound, and Ctrl-C cannot stop it
there.** The deadline and the interrupt flag are polled only in the worker loop, between
steps, and inside hooks. Before the worker starts, the supervisor itself does
`repo::probe` (one HEAD, client timeout 600 s), `repo::open` and `get_all_snapshots` over
REST. Each request inside them is `retry()`-wrapped: up to 6 attempts × 600 s client timeout
+ 31 s of backoff, about 61 min per request, with a blocking `std::thread::sleep` in between.
A NAS that accepts connections and then stalls holds the supervisor far past the soft
deadline. A SIGINT/console Ctrl-C only sets a flag that nobody reads until the open
returns. Task Scheduler's `ExecutionTimeLimit` (max-runtime + 30 min) is then the only
bound, and that is a hard kill with no status. Fix: give the supervisor's repository work a
budget derived from the soft deadline (pass it into `RestBackend` as a deadline, not a
per-request timeout), and make `retry` check the deadline and the interrupt flag before each
sleep.

**A8. `start_vss` creates a shadow set even when the soft deadline has already passed.**
`timeout = (soft_deadline - now).max(1s)`. If before-snapshot hooks used up the budget,
a VSS set is still requested (writers get frozen) with a 1 s create budget. If that
succeeds, the worker is spawned only to be killed on the first poll. Fix: check
`now >= soft_deadline` before step 4 and before step 6, and return `Exit::Timeout` as the
worker loop does.

**A9. Console close/shutdown budget vs. VSS release.** `interrupt.rs` (Windows) waits at
most 4 s (literal `from_secs(4)`, `from_millis(50)`) for `done()`. On interrupt the
supervisor then kills and reaps the worker (`POLL` 100 ms) and calls `release_vss` bounded
by `vss-cleanup-timeout` (default 5 min). The supervisor does not know about the 4 s, so on
close/logoff/shutdown it is reliably terminated mid-release, and status is never written.
The two budgets have never been introduced to each other. Fix: the handler records which
event arrived, and the supervisor shortens its release bound (or skips release, relying on
process exit as the design's backstop) for close-class events. Not enforceable mechanically;
a unit test on a pure "budget for stop reason" function can hold it.

**A10. No second-signal escalation.** Every SIGINT/SIGTERM only stores `true`. With A7 a
stuck supervisor ignores repeated Ctrl-C and needs SIGKILL. Conventional fix: a second
request restores the default disposition, or calls `_exit(130)`.

## B. One value, one owner

**B1. The run-tag vocabulary is spelled at four or more sites.** `"hodd"` and
`"hodd-run="`: `supervisor.rs` `main` (format of the tag, filter `*t != "hodd"`), `reconcile`
(`format!("hodd-run={id}")`), `select_parent` (`contains("hodd")`,
`strip_prefix("hodd-run=")`), and `config.rs` validation (`starts_with("hodd-run=")`). The
design's speilegg check and `rest_server.rs` assert the same strings. Fix: a `tags` module
with `const HODD_TAG`, `fn run_tag(id) -> String`, `fn run_id_of(tag) -> Option<&str>`.
Enforce with a text rule that flags the literal `"hodd-run="` outside that module (a grep
check in the build).

**B2. Exit → FatalKind and FatalKind → Exit mapping in three places.** `worker::fatal`,
the open-error arm of `worker::execute`, and the end of `supervisor::run_worker` each write
the same `match`. Fix: `impl From<FatalKind> for Exit` and `FatalKind::from_exit`. A type
conversion makes the bad spelling unnecessary, though not impossible. A unit test that the
two round-trip enforces it.

**B3. The run result classification is duplicated with the event log.** `supervisor::finish`
maps `Exit` to `"ok" | "partial" | "timeout" | "failed"` (for `HODD_RESULT`), and
`eventlog::event_for` maps `Exit` to 1000/1001/1003/1002. Both encode one four-way
classification. Fix: `Exit::outcome() -> Outcome`, from which both derive. Enforce with an
exhaustive `match` in one place (adding an `Exit` variant then fails to compile at one site,
not silently fall into `_`).

**B4. Status strings as loose literals.** `cleanup` is assembled from
`Vec<&'static str>` holding `"warnings"`, `"vss-unfinished"` and `"worker-stuck"`, then
re-matched by string comparison in `finish` with its own precedence chain. `vss_release` is
a `String` set to `"failed" | "left" | "completed" | "aborted" | "unfinished"` at five sites.
`Status.version: 1` is a literal in the supervisor, not owned by `status.rs`. Fix: enums with
`serde(rename_all = "kebab-case")` in `status.rs` (as `Commit`, `Vss` and `Quality` already
are), with `cleanup` as an ordered enum whose `max()` is the precedence. A type makes the
misspelling unrepresentable.

**B5. `state_name` derives a status-file contract from `Debug` output.**
`vss::state_name` kebab-cases `format!("{s:?}")` of `hodd_vss::WriterState`. Renaming a
variant in hodd-vss, or deriving `Debug` differently, silently changes the strings in
`status.json` that monitoring reads. Fix: an explicit `as_str` table in hodd-vss (or a serde
rename). The existing test covers two variants; an exhaustive test over every variant would
hold it.

**B6. `MAX_ERRORS` restated as prose.** `protocol.rs` documents `errors` as "at most 20". It
should cite the constant. The cap is applied in two processes (the worker's `Errors` and
the supervisor's `truncate`) with different meanings (see A1).

**B7. REST option resolution has three rules for one map.** `[repository] options` is read
in:
- `rest::client_with`: `timeout` / `http-connect-timeout` that fail to parse → `warn!` and
  ignored. `retry` is accepted. Any other key → `warn!("unknown repository option")`.
- `RestBackend::new`: `retry` that fails to parse → hard error; `"default"`, `"false"` and
  `"off"` are special. `timeout` is parsed a **second** time, and failure silently means
  `DEFAULT_TIMEOUT`.
- `LocalBackend::new` (hodd-repo): an entirely different key set (`post-create-command`,
  `post-delete-command`), and everything else warns.

So a bad `timeout` warns and is ignored, while a bad `retry` aborts the run after the
journal entry is written. The client-timeout and body-deadline copies of `timeout` agree
today only because both fall back to the same constant. The unknown-key warning is printed
once per client built: probe (1) + supervisor open (2) + worker open (2) + artifact reopen
(2) = 7 identical lines per run. Fix: parse options once at config load into a typed
`RestOptions { timeout, connect_timeout, retries }` (or `LocalOptions`), with unknown keys a
config error. Pass the typed value through the `Job`. `check-config` then refuses a typo at
boot. A type enforces it.

**B8. Backend dispatch is done twice from the URL string.** `repo::backends` and
`repo::probe` each `strip_prefix("rest:")` and then fall through to `local_path`. Neither the
scheme nor the URL is validated at config load: `rset:http://...` fails at run time, after
the lock and journal entry. Fix: `enum RepoLocation { Rest(Url), Local(PathBuf) }`, parsed in
`Config::parse`, with backend construction and probe as methods on it. The type enforces it.

**B9. Four HEAD/GET-config implementations.** `probe_config` (no retry, 401/403/404
classified), `list_with_size(Config)` (retried, 404 → empty), and hodd-repo's own reading
of the config. The probe's lack of retry is a policy choice made at one site: a single
transient error at the start of the run is an immediate exit 1, while the next request of
the same kind would have been retried five times. Fix: the probe goes through `retry`, with
404/401/403 marked permanent.

**B10. Hard-coded tunables, each at the site that first needed it.** None of these is
discoverable as "the set of tunables for the run machinery", and none is injectable:
- `supervisor.rs`: `REAP_TIMEOUT = 120 s` (design §6.2 says "2 min", a second copy),
  `POLL = 100 ms`.
- `interrupt.rs`: 4 s close budget, 50 ms poll (literals inside the handler).
- `rest.rs`: `DEFAULT_RETRY = 5`, `DEFAULT_TIMEOUT = 600 s`, backoff start 1 s and cap
  60 s (literals in `retry`), `64 * 1024` chunk (4 literal copies), `MAX_INITIAL_CAPACITY`
  defined twice as local consts (`u32` in `read_body`, `u64` in `read_full_at_most`),
  `MAX_LISTING*`.
- `commands.rs` `vss_test`: `Duration::from_secs(600)`, a copy of hodd-vss's default create
  timeout (design §6.2 "hodd-vss's 600 s" is a third copy). If hodd-vss's default changes,
  `vss-test` does not follow. It should take hodd-vss's default (`SnapshotOptions::new(..).timeout`)
  rather than restate it.
- `platform.rs` registry buffers: 16384 name, 64 KiB start, 16 MiB cap.
- `supervisor.rs`: `privileges: vec!["SeBackupPrivilege", "SeSecurityPrivilege"]`
  (see D2).

Fix: a `run::Tuning` struct (reap timeout, poll, interrupt grace), built from defaults and
handed to `Run`. The REST ones live in the typed options from B7. Enforcement: a
`disallowed-methods` rule on `Duration::from_secs`/`from_millis` outside a `tuning`
module is possible but noisy. Realistically this one is held by review plus the struct
existing.

**B11. `research/bin` pins duplicated between test and script.** `rest_server.rs`
`RESTIC`/`REST_SERVER` and `scripts/fetch-interop-bins.sh` are two copies, kept in step by a
comment ("Keep in step"). Fix: a single manifest file (`research/bin/VERSIONS` or a
`tools/interop-bins.toml`) that the script reads and the test reads with `include_str!`.
That is structural.

**B12. `HODD_FAKE_VSS*` names spelled in `vss.rs`, `e2e.rs` and `design.md`.** This
duplication is forced: integration tests are a separate crate and cannot import a bin
crate's constants. What keeps them in step today is that a rename makes the fake report
"unavailable" and the VSS e2e tests fail. That is adequate, but say so in the module doc.
The resolution rule itself is weak: unset, empty and **any unknown value** (`Ok`, `okay`)
all mean "VSS is only available on Windows", which hides a typo. `note()` re-reads
`HODD_FAKE_VSS_LOG` on every event. Fix: parse the three variables once into a `FakeSpec`
and refuse an unknown mode with a message that names the variable.

## C. Structure: what has more than one owner

**C1. The protocol has no version, and the worker is not guaranteed to be the same build.**
`spawn_worker` runs `std::env::current_exe()`. On Linux an upgrade that replaces the binary
mid-run (or a deleted exe, `/proc/self/exe` → `... (deleted)`) spawns a different build. On
Windows the exe can be renamed and replaced while running. `Job` and `Msg` have
`#[serde(default)]` on four fields and do not deny unknown fields: a compatibility path for
a skew that should be refused. Fix: put `CARGO_PKG_VERSION` plus a build id in `Job`, have
the worker refuse a mismatch with `FatalKind::Other`, and drop the `serde(default)`s and
add `deny_unknown_fields`. A round-trip test in `protocol.rs` can enforce it.

**C2. The protocol shares stdout with everything else the worker links.** Any `println!`
in hodd-repo, hodd-source or a dependency corrupts the channel, and the supervisor's answer
is a `warn!` that echoes the whole line. Fix: a dedicated pipe (an inherited handle or fd 3),
or at least a `disallowed-macros` rule for `print!`/`println!` in crates the worker links
(clippy can enforce this crate-wide). `commands.rs` uses `println!` legitimately, so the rule
needs `#[allow]` there; that file belongs to the other scope.

**C3. "Worker is gone" is a boolean set by convention, not a type.** `worker_stuck`,
`stuck`, `stopped`, `started` and `fatal` are five locals and fields whose combination
decides commit state. The `Commit::Unknown if started else Not` rule is restated three times
in `run_worker`. `release_vss` trusts `worker_stuck` (A2 shows it can be wrong). Fix:
`run_worker` returns a `WorkerOutcome { exit: Exited(ExitStatus) | Stuck, stop:
Option<Stop>, started, committed, result, fatal }`, and a pure function maps it to
`(Commit, Quality, Exit)`. That function is unit-testable without processes, which also
answers the untestability of the deadline and stuck paths (D4). `release_vss` takes
`&WorkerGone`, a token only obtainable from a reaped child.

**C4. Three repository opens per run, three scrypt key derivations.** The supervisor opens
the repository (probe, listing), the worker opens it, and `check_artifacts` opens it again
("the index loaded above predates the backup"). Each open tries keys with the KDF, and each
logs `passed_over_keys_warning` (the worker and the reopen log only, the supervisor puts it in
status). A cleaner shape is an index refresh on the existing repository in hodd-repo (load
only the new index files), not a reopen. Flagged as structure and cost, not correctness.

**C5. Two modules named `platform`.** `crate::platform` (job object, privileges, registry)
and `password::platform` (DPAPI, ACL'd create, console echo). Both are OS shims for the same
binary. Fold DPAPI, the ACL'd write and console echo into `crate::platform`, so "every
`unsafe` Win32 call in hodd" has one home. A structural rule (`unsafe` only in `platform`)
can then be checked with a grep or `#![deny(unsafe_code)]` on every other module.
`interrupt.rs` and `eventlog.rs` are the other `unsafe` sites.

**C6. Four hand-rolled bounded body readers in `rest.rs`.** `read_body`, `read_file_body`,
`body_differs` and `ListingBody::refill` each re-implement `take(max + 1)`, the `Interrupted`
retry, a 64 KiB chunk, and the whole-body deadline (`check_deadline` and
`ListingBody::deadline` are two copies of the same rule). Fix: one `BoundedBody<R>` reader
(limit, exact or ceiling, deadline) that the four consume. A unit test suite on the one
reader then holds the policy.

**C7. `retry` is not interruptible and not deadline-aware** (see A7). It is also the only
place backoff policy lives, which is good. Make it the single owner of time budgets as well.

## D. Values nobody can find, change or trust

**D1. Worker verbosity is not propagated.** `spawn_worker` passes only `worker`, so
`hodd -v backup` logs debug in the supervisor and info in the worker. That is the half where
the interesting things (archiver, REST retries) happen. Pass the level in the `Job`, or as an
argument. Testable in e2e by grepping the worker's pid lines.

**D2. `privileges` is a protocol field with one value since it was added.** The supervisor
always sends the same two names, and the worker exists only to receive them. It is
flexibility nobody uses: delete the field and let the worker enable its fixed set, or make
it config. Same for `Job.cache_dir: Option<PathBuf>`: the supervisor always sends `Some`.
The `None` branch (`no_cache`) is reachable only via `commands::init`, not via the worker.

**D3. `cfg!(windows) && !failed.is_empty()` in `worker::execute`.** The non-Windows
`enable_privileges` already returns an empty list, so the `cfg!` is dead. Its doc comment
("on Linux every name 'fails' silently") contradicts the code, which returns no failures.

**D4. The deadline, stuck-worker and interrupt-during-worker paths have no injection
point.** `REAP_TIMEOUT` (120 s) and `POLL` are constants. `max-runtime` can be shortened in
config, but nothing makes a worker hang. There is no e2e test for exit 20,
`cleanup = "worker-stuck"`, or Ctrl-C while the worker runs: the e2e suite covers interrupt
only during a hook. These are the most delicate paths in the design (step 7). Fix: C3's pure
outcome function, plus a test-only `HODD_FAKE_WORKER_HANG` (same pattern as
`HODD_FAKE_VSS`) and a configurable reap timeout.

**D5. Ambient clock, randomness, environment and exe path in the supervisor.**
`uuid::Uuid::new_v4()`, `Timestamp::now()` (twice), `ZonedDateTime::now()`, `Instant::now()`
throughout, `std::env::var` for `FilesNotToBackup` expansion, `std::env::current_exe()`,
`vss::system()` (which reads the environment on Linux). `Run` takes none of these as inputs.
That is why every supervisor behaviour is testable only by spawning the real binary.
Fix: a `RunContext { clock, run_id, env_lookup, worker_cmd, vss_provider }` handed to `Run`.
Not mechanically enforceable beyond a `disallowed-methods` rule on `Timestamp::now` and
`Uuid::new_v4` in `supervisor.rs`, which clippy can do with per-path `#[allow]`.

**D6. `[repository] options` and the URL are validated at the moment of use.** See B7 and B8:
the failure lands after the run lock and the journal `started` entry, on whichever
command first builds a backend.

## E. Output channel and diagnostic quality

**E1. No `warning()` helper: status warnings are inconsistently logged.** The supervisor has
`error()` (log plus push). Warnings are pushed directly at about 15 sites. Some are also
logged (`passed_over_keys_warning`), most are not (unreadable snapshot files, listing failed,
FilesNotToBackup, VSS fallback, VSS release problems, hook warnings). Hook errors that abort
are pushed to `errors` without logging. So stderr and status disagree about the same run.
Fix: `fn warn(&mut self, msg)` and make `self.warnings` private to it. Enforce by
encapsulating `Run`'s vectors in a `Report` type with only those methods.

**E2. Journal problems are swallowed out of status.** In `main`, `journal.latest()` failing
is a `log::warn!` that then uses an empty list. Reconciliation silently does nothing, parent
selection finds no good run (a full re-read), and `last_success` is computed as null.
Monitoring sees "no success" with no reason in status. In `reconcile`, a failed append is a
`log::warn!` only. Both belong in `self.warnings`.

**E3. Messages that omit their subject.** `repository access denied (HTTP {s})` and
`repository probe failed: {e}` name no repository (the `Missing` arm does, redacted).
`deadline: worker stopped after {}s` omits the configured limit. `worker ended without a
report` omits the exit status (A3). `VSS {} did not return within {}s` is fine.
`reading journal: {e:#}` relies on the inner error carrying the path.

**E4. Unbounded and unlabelled stderr.** The worker logs every per-file error at `warn`
(`Errors::error`) even though only 20 are kept. Its stderr is the supervisor's, and
interleaving is distinguished only by pid. A tree with 10^6 denied files writes 10^6 lines
to wherever the task's stderr goes. Consider a cap with a summary line, and tag worker lines
as `worker` rather than relying on the pid.

**E5. `eventlog` JSON swallow.** `serde_json::to_string(&st).unwrap_or_default()` writes an
empty event on failure, with no log line. It cannot fail for this type, so `expect` it, or
log.

**E6. `vss::print_created` lives in the run module but is operator output for `vss-test`.**
It belongs with the other command output in the operator scope.

## F. Errors

**F1. `rest::redact` covers only the sites that remember to call it.** URLs with userinfo
are the expected form here (`--private-repos` means basic auth per host). `Probe::Other(
e.to_string())` and `warn!("REST error {e}, retrying ...")` format a `reqwest::Error`
directly. Its `Display` includes `for url (...)`. Whether the reqwest version in the lock
file strips the password there is **unverified** (I could not read the registry source).
If it does not, the password reaches stderr on every retry and in status via the probe
message. Fix regardless: build the clients with credentials as a default `Authorization`
header and a userinfo-free `Url`, so no error can carry the secret. A type
(`struct RepoUrl` without userinfo, credentials held separately) makes the leak
unrepresentable.

**F2. `Job` derives `Debug` with the password in it.** No `{job:?}` exists today, but the
derive invites it, and `Clone` copies the secret around (the `spawn_worker` JSON buffer and
the worker's `input` string are dropped unzeroed). Fix: a `Secret(String)` newtype with a
redacting `Debug` and no `Display`. A type enforces it.

**F3. `spawn_worker`'s error path after `contain` succeeds.** If `serde_json::to_vec` or
`write_all` fails, it returns `Err` without killing or waiting on the child. On Windows the
dropped guard kills it. On Linux it is left running or as a zombie for the rest of the run.

**F4. `vss::release`'s thread-spawn failure is reported as `Unfinished`.** That produces the
warning "did not return within Ns", which is false. Give it its own variant or message.

**F5. `password::store` temp name `.{name}.tmp-{pid}` with `create_new`.** A temp file left
by a crashed earlier invocation that reused the pid makes `password set` fail with "file
exists", and nothing cleans it up. It also does not create the parent directory, and does not
fsync the directory after the rename (Unix).

**F6. `password::load` keeps leading/trailing whitespace on the line.** restic's
`--password-file` trims surrounding whitespace (to verify against restic). A plain file
whose password ends in a space then opens in hodd and not in restic, or the other way round.
It does not affect DPAPI files, but the plain format is what the interop tests use.

## G. Shared state and locking

**G1. `interrupt::{REQUESTED, DONE}` are process-global, never reset.** They are safe because
each process runs one backup. `commands::vss_test` calls `vss::release` without installing
the handler, so Ctrl-C in `vss-test` kills the process mid-COM. That is acceptable but
undocumented.

**G2. The run lock lives in `state_dir`, which defaults to the config file's directory.**
Correctness of "one run at a time" therefore rests on every invocation agreeing on the config
path. Two configs in different directories that point at the same repository and status file
run concurrently. Since status and journal are also under `state_dir` this mostly
self-separates, but the shared `status.file` override (`[status] file`) can make two runs
write one status. Mention for the config hunter.

**G3. Linux: no worker containment.** A crashed supervisor leaves the worker archiving and
committing into a repository whose journal will only learn of it by reconciliation. Tests
only, but `prctl(PR_SET_PDEATHSIG)` in the worker would make Linux match the Windows
guarantee and remove a test-only behavioural difference.

## H. Unbounded growth

- **H1.** The supervisor's reader uses `BufReader::lines()` on worker stdout: there is no line
  length cap. A runaway worker line (or C2 corruption) is buffered whole, then echoed whole
  into the log. The mpsc channel is unbounded too. The worker is trusted (same binary), so
  this is low risk. A cap on the line would also cap the echo.
- **H2.** `WorkerResult.warnings` is capped in hodd-source (`notes.warnings()`); errors in the
  worker are capped. The supervisor's own `warnings` vector is not capped (FilesNotToBackup
  skips, unreadable snapshot files: one per damaged file in the repository). `status.json`
  and the event log message (cut at 31,000 chars) grow with them.
- **H3.** `rest.rs` `write_bytes` copies the whole `BytesList` into one `Vec` (a pack, up to
  the pack size) per call. That is bounded by pack size, so it is a cost, not unbounded.

## I. Host assumptions and writes

- **I1.** The `no-start-after` check uses `ZonedDateTime::now()`, so the host's time zone.
  If jiff cannot determine the system zone, it falls back to UTC silently (jiff's documented
  behaviour). On such a host the maintenance window is shifted by the UTC offset and nothing
  says so. Log the zone used, or let config name the zone.
- **I2.** `Instant`-based deadline: on Linux `CLOCK_MONOTONIC` excludes suspend. Irrelevant
  for servers, but the deadline is "awake time", not wall time.
- **I3.** `contain` relies on nested job objects (Windows 8 / Server 2012+), because Task
  Scheduler already runs the task in a job. On an older host `AssignProcessToJobObject` fails,
  and the run is Fatal ("starting worker: ..."). That is a refusal, which is the right
  failure, but the message does not say why.
- **I4.** `files_not_to_backup` expands `%VAR%` from the **supervisor's** environment (SYSTEM's
  under the task, the admin's in a manual run). The same config then excludes different paths
  depending on who ran it. Design §4.1 accepts this; the status warnings do not say which
  environment was used.
- **I5.** `password::platform::SDDL` hard-codes SYSTEM plus BUILTIN\Administrators. That is
  fine, and it is defined once.
- **I6.** Tests: `rest_server.rs` locates binaries through
  `CARGO_MANIFEST_DIR/../../research/bin` (workspace layout, acceptable). It picks a free port
  by binding port 0 and dropping it before rest-server binds it, which is a TOCTOU race under
  parallel test load. Fix: rest-server `--listen 127.0.0.1:0` is not reportable, so retry on a
  bind failure. It also parses the port back out of the URL with `trim_start_matches`.
  `e2e.rs` uses `/bin/sh`, an external `kill`, and **inherits the developer's environment**:
  a shell with `HODD_FAKE_VSS` exported flips `vss_test_command`'s "22 on Linux" assertion and
  others. Fix: `env_clear()` (plus `PATH`) or explicit `env_remove` of `HODD_*` in `Env::hodd`.
  Tests write only to `tempfile` directories, so I saw no writes into ignored or other-owner
  locations.
- **I7.** The `rest.rs` unit-test servers spawn listener threads that never end (one per test).
  That is harmless in a test binary.

## J. Not load-bearing

- **J1.** `Job.privileges` (always the same two names) and `Job.cache_dir` as `Option`
  (always `Some`): see D2. Evidence: the only construction site is `supervisor::main`.
- **J2.** `#[serde(default)]` on `Job.repository_options`, `artifacts`, `privileges` and
  `dry_run`: this compatibility handling is for a job written by a different build, which C1
  says should be refused. Evidence: the only producer is the same binary.
- **J3.** `cfg!(windows)` in `worker::execute` (D3).
- **J4.** `pub` items used only inside their module: `rest::install_tls_provider` (called only
  from `client_with`) and `repo::classify` (called only in `repo::open`). Low cost, but each
  reads as an API.
- **J5.** `vss::Options` is `#[allow(dead_code)]` off Windows because the fake ignores it. The
  propagation of the soft-deadline budget into VSS create is therefore untested anywhere.
  Have the fake record `opts.timeout` in its log.
- **J6.** `LocalBackend` options `post-create-command` / `post-delete-command` (hodd-repo,
  reachable through `[repository] options` for a local repository): a second command-hook
  mechanism. It bypasses `hooks.rs`'s timeout, logging and status, and runs a command after
  every file written. Nothing in hodd documents or tests it. Unless it is wanted, strip it
  in the fork, and let B7's typed options refuse the keys.

## K. Other things noticed

- `supervisor::finish` promotes a status-write failure to `Fatal` only when the exit was
  `Ok`. A partial run whose status cannot be written still exits 3, while monitoring reads a
  stale file.
- `run_worker` in dry-run mode returns before the artifact checks, and `Exit::Partial`
  depends only on `error_count`. Blocked roots in a dry run are not partial, unlike a real
  run. That may be intentional, but it is undocumented.
- The `Msg::Started` meaning ("repository opened, walk starting") carries the
  `Commit::Unknown` decision. The worker sends it after reading the parent and before
  `archive`. Any future pre-walk failure that can still POST a snapshot must move it; a
  comment at the `send(&Msg::Started)` site saying so would protect it.
- `rest.rs` uses the deprecated ring provider (documented). The trust roots come from
  whatever `reqwest`'s feature set selects. Worth stating in design §9 which root store a
  Windows host uses, since a `ts.net` cert chain depends on it.
