# Design hunt: binary-reporting

Scope: `crates/hodd/src/{status,journal,eventlog,logging,units,rest,repo}.rs` and
`commands/report.rs`, plus the code they lead into: `commands.rs` (status and
snapshots commands), `supervisor.rs` (`main` preflight, `publish`, `publish_status`)
and `config.rs` (repository location).

The findings are ordered by how much each one would pay back.

---

## 1. The run outcome is three overlapping types, and the status record lets invalid combinations through

**Shape now.** `status::Commit` (`Committed | Not | Unknown`) and `journal::State`
(`Started | Committed | Not | Unknown`) are the same idea twice. `supervisor::publish`
converts one to the other with a hand-written match. `journal::Quality` is defined in
the journal but is mainly a status field (`Status.quality: Option<journal::Quality>`).
`Status` itself is a flat bag of fields:

- `exit_code: u8`
- `commit: Commit`
- `quality: Option<Quality>`
- `snapshot_id: Option<String>`
- `parent_id: Option<String>`
- `vss: Vss`
- `vss_release: Option<VssRelease>`
- `writers`
- `writer_findings`
- `cleanup`

Nothing in the type ties these together. Every one of the following is representable:

- `commit: Not` with a `snapshot_id`.
- `commit: Committed` with no `snapshot_id`.
- `quality: Some(..)` with no commit.
- `vss: Off` with a `vss_release` or writers.
- `exit_code: 0` with `commit: Unknown`.

`Entry` has the same problem. `is_good()` needs both `state == Committed` and
`quality == Complete`. `LastSuccess.snapshot_id` is an `Option`, so a "last success"
with no snapshot can exist.

`Status::new` takes six positional arguments, three of them `String`. The tests pass
`"a"` and `"b"` for timestamps. Every other field is assigned one by one in
`publish_status`.

**Cost.**
- The supervisor is the only place that keeps these consistent, and it does so through
  mutable fields (`self.commit`, `self.snapshot_id`, `self.quality`) that several message
  handlers update independently. For example, `Committed` with an id is set in two places
  around the worker-message handling.
- Every consumer has to re-derive what counts as a good run: `Entry::is_good`,
  `compact`'s `newest_good`, and `publish_status`'s `last_success`.
- `run_id`, `started`, `finished` and `time` are `String`. `status --max-age` therefore
  has to re-parse `last_success.time` at read time and can fail with a parse error
  (exit 1 through `anyhow`) on a file hodd wrote itself.

**Right shape.** One outcome type, owned by neither status nor journal (a small
`outcome.rs`):

```rust
enum Commit { Committed { snapshot: SnapshotId, quality: Quality }, Not, Unknown }
```

- The journal's `State` becomes `Started | Settled(Commit)`.
- `Status` embeds `Commit` and drops its separate `snapshot_id` and `quality`.
- VSS becomes `enum Vss { Off, Fallback{..}, Used { release, writers, findings } }`, so
  the release state exists only when a set did.
- Times are `jiff::Timestamp` (serde supports it) and ids are `RunId` / `Id`.
- `LastSuccess` carries a required snapshot id.
- Serde shapes can stay close to today's (tagged enums flatten fine). No compatibility
  is owed anyway.

**Reach.** `status.rs`, `journal.rs`, the supervisor's state fields and
`publish`/`publish_status`, `report::status`, and the e2e assertions on `status.json`.
This is a medium-sized rewrite, but it removes a class of bugs instead of guarding
against them.

---

## 2. The run history (what `last_success` and `unresolved_runs` mean) is worked out in the supervisor, not in the journal

**Shape now.** `journal.rs` returns raw material: `JournalRead { entries, warnings,
omitted_warnings, lines, repositories }`. `supervisor::publish_status` then applies the
real policy:

- whether the history is attributable (`repositories.len() == 1`, or a clean unbound
  journal);
- clearing the entries if not;
- finding the newest good entry for `last_success`;
- filtering the unresolved runs, minus the current one;
- choosing `repository_id`.

`Journal::compact` re-derives "newest good" and part of the attribution rule on its own
("an unbound journal with an unreadable line is left as it is"). The supervisor also
holds a copy of the entries (`self.entries`) and patches the current run's entry in
place after appending it (`publish`). The journal file and the in-memory list are two
sources of truth during a run.

**Cost.**
- The attribution rule is the journal's invariant (its module doc defines it), but it is
  enforced partly in `compact` and partly in the supervisor. The two can drift: compact
  keeps an unbound damaged journal for one reason, and status refuses to attribute it
  for a slightly different one.
- None of this can be tested without a supervisor.
- `history_clean` and `repositories` travel as separate supervisor fields.

**Right shape.** The journal owns a `History` value built from one read:

```rust
enum Attribution { Bound(RepoId), Unbound, Unattributable }
struct History { attribution: Attribution, runs: Vec<Entry> }
```

It has methods `last_success()`, `unresolved(except: RunId)` and
`compaction_plan(listed, current)`.

- `append` updates the `History` it returns or holds, so the supervisor never patches a
  copy.
- `bind` and `confirm_binding` become transitions on `Attribution`.
- The supervisor then asks questions instead of computing answers.
- `JournalRead`'s diagnostics (warnings and the omitted count) stay as they are.

**Reach.** `journal.rs` and the supervisor's history fields: `entries`, `repositories`,
`history_clean`, `listed_runs` and the code around `check_binding`. Contained.

---

## 3. The event log message is produced by re-parsing serialized JSON, and a status-write failure takes a second serialization path

**Shape now.**
- `status::write` returns the pretty JSON text "for the event log".
- `eventlog::message` takes that string. If it is too long, it parses it back into a
  `serde_json::Value`, compacts it, and pops entries from the `"warnings"` and
  `"errors"` arrays by field name. Field names are matched as strings.
- When the status write fails, `publish_status` changes `st.exit_code`, pushes an error,
  and serializes again with `to_string_pretty` for the event.
- `write` takes `exit: Exit` separately from the JSON, which carries its own
  `exit_code`. Nothing ties the two together. The status-write-failure path has to keep
  them in step by hand (`st.exit_code = exit.code()`).

**Cost.**
- A rename of `errors` or `warnings` in `Status` silently disables truncation. No type
  error results, and only the oversized-message test would notice.
- The status-write path and the event-log path are fused (the writer returns bytes for a
  different sink). The "event agrees with the final exit" rule lives at the call site.

**Right shape.**
- `eventlog::write(&Status)`: it derives the id and level from the status's own exit and
  outcome, and truncates on the typed value (`st.errors.truncate(..)`, `st.warnings
  .truncate(..)`) before serializing compactly.
- `status::write` returns `()`.
- `publish_status` becomes: build the final `Status` (adjusted for a write failure),
  write the file, then emit the event from the same value.
- The "truncation does not redact" note at the top of `status.rs` belongs to the event
  log.

**Reach.** `eventlog.rs`, `status::write`'s signature, and the end of
`publish_status`. Small.

---

## 4. Two hand-rolled atomic-replace implementations sit side by side

**Shape now.** `status::write` and `Journal::replace` each:

1. sweep leftover temporaries by a prefix plus a `RunId` parse;
2. create a temp file with `create_new`;
3. write and `sync_all`;
4. call `hodd_repo::durable::replace_file`;
5. handle `ReplaceError::NotPublished` versus `NotDurable`;
6. remove the temp on failure.

The two copies differ in small ways that look accidental:

- The status sweep logs listing errors. The journal sweep swallows them
  (`let Ok(..) else return`, `.flatten()`).
- Status reports a failure to remove the temp. The journal ignores it (`_ =`).
- Status treats `NotDurable` as an error. The journal makes it configurable
  (`need_durable`).
- Status creates the directory. The journal assumes it exists.

The test `write_sweeps_only_its_own_leftover_temporaries` exists to prove that the two
prefixes do not collide with each other's temp files. That test exists only because
there are two of them.

**Cost.** Each fix to crash-safety has to be made twice. The journal already lags in
diagnostics.

**Right shape.** One `durable::publish(dir, target, bytes, Durability::{Required,
BestEffort}, temp_prefix)` that does the sweep, the temp, the sync and the replace.
Status adds its directory lock around the call; the journal relies on the run lock. It
can live in `hodd_repo::durable` next to `replace_file`, or in the binary. The repo
crate already owns `replace_file`, so putting `publish` there keeps the concept in one
place.

**Reach.** Two functions plus one shared helper.

---

## 5. Repository location and backend options are parallel enums matched pairwise at runtime, and the URL is carried as a string as well

**Shape now.**
- `repo::RepoLocation { Rest(Url), Local(PathBuf) }` and `repo::BackendOptions {
  Rest(RestOptions), Local(LocalOptions) }` are separate types.
- Every use (`backends_with_read_warnings`, `probe`) matches the pair and has a
  "repository options do not match the repository backend" arm. That arm can only be
  reached through a bug or a hand-crafted worker job.
- `Config` keeps both `repository.url: String` and `repository_location: RepoLocation`.
  `Config::load` rewrites the raw string when it resolves a relative local path, so
  that the two stay in step.
- `repo::open` takes the string and calls `RepoLocation::parse` again. Callers in
  `commands::snapshots` and in `supervisor::main` pass `cfg.repository.url`, while
  `probe` and `init` use `cfg.repository_location`.
- The worker job sends `repository-url` (a string) and `repository_options` separately,
  and the worker re-parses.
- REST URL validation is split across three parses:
  - `RepoLocation::parse` checks the scheme.
  - `rest::normalise` checks the scheme again, adds the host check and the trailing
    slash.
  - `Endpoint::new` strips the query and fragment and moves the userinfo into
    Basic Auth.
  A URL can therefore pass config load and fail at the first open.

**Cost.**
- Mismatch errors cannot happen in practice, but every caller has to handle them.
- One concept has two sources of truth.
- Userinfo credentials live in a plain `String` that is logged nowhere today. Nothing
  stops someone from logging it; only the custom `Debug` on `RepoLocation` hides it,
  and the `String` has no such guard.

**Right shape.**

```rust
enum Repo { Rest(RestTarget), Local(PathBuf) }
```

- `RestTarget` holds the normalised base URL, the extracted `Authorization` (secret,
  zeroised, redacted `Debug`) and `RestOptions`.
- It is built once in config, carrying the whole REST validation, and serialized as such
  into the worker job.
- `repo::open`, `probe` and `backends` take `&Repo`.
- `redact` disappears for the same reason: the target has no userinfo to redact.

**Reach.** `repo.rs`, `rest.rs` (`normalise`/`Endpoint` move into the constructor),
`config.rs`, `protocol.rs` (job fields), the worker and the supervisor call sites.
Medium.

---

## 6. The existence probe is a separate client stack rather than a backend capability, so the probe-then-open preflight builds everything twice

**Shape now.**
- `rest::probe_config` builds its own `Client` and `Endpoint` and runs its own HEAD with
  its own classification (`Probe::{Exists, Missing, Denied, Other}`).
- `RestBackend::list_with_size(FileType::Config)` runs the same HEAD on a different
  client and collapses everything except 404 into an error.
- The local probe in `repo.rs` builds a `LocalBackend` and lists `Config`.
- `supervisor::main` probes, then calls `repo::open`, which builds a new `RestBackend`:
  two more clients, the TLS provider check, the URL parse and the endpoint.
- `repo::probe` converts `Probe` into `(Exit, String)` and so carries exit-code policy.
  Exit-code mapping from errors is split between `repo::probe`'s arms and
  `repo::classify` (wrong password).

**Cost.**
- There are two definitions of "config exists" (`probe_config` and
  `list_with_size(Config)`) with different classification. A change to one (for
  example, treating 410 as missing) misses the other.
- The REST stack is built twice per run.
- Exit-code decisions are made inside the repository glue instead of where the run
  decides its outcome.

**Right shape.**
- Build the backend once and give it a classified probe, for example
  `fn probe(&self) -> Probe` on hodd's own backend enum, or a `ReadBackend` extension.
- `list_with_size(Config)` uses the same request and classification.
- `repo` returns a typed `OpenError { Missing, Denied(u16), WrongPassword, Other(..) }`,
  and the supervisor and commands map that to `Exit` in one place (an `impl
  From<&OpenError> for Exit` in `exit.rs`).
- `probe` then `open` becomes `Repo::connect(..) -> Backends`, `backends.probe()`, then
  `Repository::open(backends)`.

**Reach.** `rest.rs` (`probe_config` folds into `RestBackend`), `repo.rs`, and the
supervisor preflight. Pairs naturally with finding 5.

---

## 7. `rest.rs` is a repository backend living in the binary, and it reads the binary's process-global interrupt flag

**Shape now.**
- `rest.rs` (about 2000 lines, most of them hardening against hostile replies) implements
  `hodd_repo::ReadBackend`/`WriteBackend` and uses `hodd_repo` internals such as
  `check_at_most`, `check_existing`, `FILE_TOO_LARGE` and `RepositoryWarning::RestRetry`.
- The local backend, the other implementation of the same traits, lives in
  `hodd_repo::backends`.
- `retry` and `backoff` call `crate::interrupt::requested()` directly whenever a
  `Budget` is present. "Budget present" therefore doubles as "interruptible".
- `Budget` is a supervisor concept (the soft deadline before the worker) defined in the
  transport module. The supervisor imports `crate::rest::Budget` for its own preflight
  logic (`preflight_stopped`).

**Cost.**
- The repository crate's backend contract (what `write_new` must prove, bounded reads,
  the `FileSink::restart` semantics) is implemented and tested across a crate boundary.
  The tests that pin that contract for REST live in the binary, away from the trait
  they test.
- The transport cannot be reused or tested without the binary's global interrupt state.
- Interruptibility is tied to having a deadline. That is right for the supervisor and
  accidental for everything else: `snapshots` runs with no budget and so with
  uninterruptible backoff sleeps of up to 60 s, which is tolerable only because Ctrl-C
  kills the process.

**Right shape.**
- Move the REST backend into `hodd-repo::backends::rest`, or into a `hodd-rest` crate
  if the reqwest and rustls dependencies should stay out of hodd-repo.
- Replace the global read with a `Cancel` handle (deadline plus a cancel flag) passed
  into the backend. Today's `Budget` is half of that already.
- The binary supplies a `Cancel` wired to `interrupt`.
- `RestOptions` stays a plain config struct.

**Reach.** A file move, `Budget` becomes a `Cancel` type in the backend crate, and the
call sites in `repo.rs` and the supervisor change. The README for hodd-repo records the
fork; the REST adaptation note at the top of `rest.rs` moves with it.

---

## 8. `status` (the monitoring command) depends on a full config load and its `--max-age` logic is inline in dispatch

**Shape now.**
- `commands::status` calls `Config::load`, which validates the whole configuration
  (repository URL parse, backend options, hooks, excludes, reserved names). It does
  this only to learn `status_file`.
- The freshness policy (missing `last_success`, a future timestamp, an age comparison)
  is a block in `commands.rs`. The missing-`last_success` branch returns exit 1 with no
  message at all. The future-time branch logs one.
- A `last_success.time` that fails to parse is an `anyhow` error: exit 1, after the
  report has already printed.
- `status --max-age` ignores the last run's own outcome. That matches the stated design
  ("last complete backup"), but the status is also produced by refusals. A run refused
  at admission still rewrites `status.json` with the previous `last_success` carried
  over through the journal, so freshness keeps working. A run that never gets that far
  (for example, the config fails to load in the task) writes no status and no event. In
  that case only `--max-age` notices, and only once the window lapses.

**Cost.**
- A config edit that breaks validation also breaks the monitoring check that should
  report on the last good run. The two failures look the same (exit 1).
- The freshness rule cannot be unit-tested without a config file and the wall clock.

**Right shape.**
- A pure `status::freshness(&Status, now, max) -> Freshness { Fresh, Stale(age), Never,
  Future }` in `status.rs`, rendered by `report`, with each non-fresh case logged.
- `status` should locate the status file with a minimal config read (only the `[status]`
  table), or accept a `--status-file` path, so that monitoring does not inherit every
  other validation rule.
- With typed timestamps (finding 1), the parse failure goes away.

**Reach.** `commands.rs`, `status.rs`, a small config accessor. Small.

---

## 9. `commands/report.rs` is a grab-bag that also decides exit codes

**Shape now.**
- `report.rs` renders `status` and `snapshots`, and also `check_config`,
  `task_time_limit`, `event_source`, `vss_created`, `vss_failure` and `vss_release`.
- `vss_release` returns `Result<Exit>`: the renderer decides the command's exit code
  from the `Release` variant.
- `vss_failure` writes to the log, not stdout, so the module is not even uniformly
  "stdout rendering".
- `task_time_limit_minutes` is imported from `supervisor` into a renderer. It is
  scheduling arithmetic shared by `check-config` and the supervisor, which puts it in
  the wrong home in either.

**Cost.** Small, but the place a reader looks for "why did vss-test exit 1" is the
printing code.

**Right shape.**
- The commands decide `Exit` and `report` only formats.
- The VSS rendering can sit with the vss-test command.
- `task_time_limit_minutes` moves next to `max_runtime` in config, or to a scheduling
  module.

**Reach.** Small.

---

## 10. Smaller shape notes

- **`Status.version` is private while every other field is public.** `Status::new` is
  the only way to set it, and that is why the constructor exists with six positional
  arguments. A `Default`-less builder, or a struct literal with `version` set by
  `write`, would be cleaner. `write` could stamp the version at serialization time
  (a `#[serde(serialize_with)]` constant), and the field would no longer exist on the
  in-memory value.
- **`WriterStatus.state` and `phase` are `String` with documented closed sets**
  (`prepare | snapshot | complete`). They are produced by `vss.rs` (which imports
  `status::WriterStatus`, so status types flow *into* the VSS layer) and rendered by
  `report::vss_created`. An enum owned by `vss` (or by `hodd-vss`), with `status`
  embedding it, would put the dependency the right way round. Today the reporting module
  defines a VSS domain type.
- **`hooks.rs` imports `status::HookStatus` in the same way.** The status module is
  acting as the shared domain-type module for hooks, VSS and protocol (`Summary`,
  `ArtifactCheck` come from `protocol`). Either name it as such (`model.rs`) or let each
  domain own its type and let `status` compose them.
- **`logging.rs` has a hard-coded target filter for `hodd_repo`.** It holds `hodd_repo`
  at warn level unless debug is on. That is a fork-era remedy for rustic's chatty
  `info!`. Since the fork is now hodd's own code, demoting those log calls in
  `hodd-repo` would remove the special case.
- **`logging.rs` uses the log level as process-global state to talk to the worker.**
  `verbosity()` maps `log::max_level()` back to a count, presumably to forward it to the
  worker. Passing the parsed verbosity value explicitly would be clearer.
- **`units.rs` holds config value parsers.** `parse_duration` is also used by the CLI,
  where `cli.rs` wraps it into `SignedDuration`. `TimeWindow::contains(hour, minute)`
  takes loose integers. It could take a `jiff::civil::Time` and let the type carry the
  range checks. This is minor and the module is otherwise fine.
- **`eventlog::write` on non-Windows only logs at debug level.** `cfg.event_log` can
  still be set on Linux with no effect. Config load could reject or warn on it, so the
  setting cannot silently do nothing.
- **Status lock versus run lock.** `status.rs` takes a directory lock with a 5 s wait
  that also respects the console-close deadline. The only writer is the supervisor,
  which already holds the run lock. The status lock exists only for status files shared
  between state directories (separate configs pointing at one status directory). That
  is a legitimate case, but nothing documents it outside the module comment, and the
  config-side check (`is_reserved_name`) is the only other trace of it. If one status
  file per state directory were enforced instead (status lives under the state
  directory, or two configs may not share a status directory), the lock, the temp
  sweep's lock-based safety argument and the reserved-prefix check in config could all
  go.

---

## Code versus documents

- The README says only "Details of each run are in `status.json` and the Application
  event log". It does not state the `--max-age` semantics. The doc comment on
  `commands::status` defines them precisely ("exit 1 if the status file is unreadable or
  if `--max-age` is set and the last complete backup is missing, too old, or dated in
  the future"). The code is right; the README should carry that contract, since it is
  what monitoring integrators rely on.
- The `eventlog.rs` module doc says "Runs that return before publishing status send no
  event". This is true, but it hides the case from finding 8: a config that fails to
  load in the scheduled task leaves no event and no status update. That deserves a line
  in the README's monitoring section.
