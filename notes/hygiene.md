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

## HYG-001 - The state directory layout has no owner

The names inside `[backup] state-dir` are spelled by whichever module first needed each:
`config.rs` (`status.json`, `runs`, `cache`), `lock.rs` (`run.lock`), `journal.rs`
(`runs.jsonl`, `.runs.jsonl.tmp-`, and it derives the root from `lock.state_dir()` while
everything else uses `cfg.state_dir`), `status.rs` (`.hodd-status.` prefix, lock and temp
names), `password.rs` (`.hodd-password.tmp-`), `hooks.rs` (`<name>.log`,
`<name>.manifest.json` under `runs/<run_id>`). Nothing lists the layout, so config
validation cannot check against it (the clobbering defect in `bugs.md` follows from this).
Tooling restates it too: `backup-v1.py` reads `state/status.json`, `verify/fixture.rs`
forges a `state/status.json` to satisfy that script, `windows-e2e.ps1`, `windows-cache.ps1`
(`$state\cache\<id>\snapshots\xx\<id>`), `windows-lifecycle.ps1` and `server-smoke.ps1`
restate `status.json`, `runs` and the cache shape. Proposed: one `StateLayout` built from
`Config` that owns every name and temporary prefix and offers `reserved()`; a machine-readable
`check-config` output the scripts read; `mutate` takes the parent id as an argument.
Enforce: a textlint rule for the literals outside the layout module (same shape as the
`repository-layout-name-owner` rule); an e2e test comparing script reads with hodd's report.
(operator, tooling)

**Rec:** fix. The state directory is shared by hodd, the scheduled task and the scripts on
every server, so this is the root of several defects.

## HYG-002 - "Write temp, sweep leftovers, rename durably" is implemented four times

`backend.rs` `AtomicFile`/`write_atomically` (`<stem>-tmp-<hex>`, 128 retries, handle-based
`durable::publish_file`), `status::write` (logs `read_dir` and per-entry failures, reports a
failed temp removal in the chain), `Journal::replace` (silently ignores `read_dir` failure,
`.flatten()` hides per-entry errors, drops a failed removal), `password::store` (retries on
`AlreadyExists`, never sweeps, discards the removal error). Three naming schemes, three
randomness sources, three cleanup policies, two collision policies; the copies have
diverged. `durable.rs` carries two publish paths: hodd's three callers get the by-path
`replace_file`, which the module doc itself calls weaker on Windows than the handle-based
`publish_file` that only `AtomicFile` (crate-private) uses. Proposed: one public
`durable::publish(dir, prefix, bytes, options)` owning sweep, naming, cleanup and the
`NotPublished`/`NotDurable` split, with private-ACL creation for the password; delete the
by-path entry point. Enforce: do not export `replace_file`, or textlint `replace_file(`
outside `durable.rs`; a test that every temporary prefix is swept by its owner. The
password store's unswept secret leftovers are the crashed-password-store entry in
`hygiene-policy.md`. (operator, storage)

**Rec:** fix, together with that entry and HYG-001.

## HYG-003 - Three ancestor-sync loops with disagreeing cfg predicates

`local.rs` `write_file` (to the repository root on every write), `local.rs` `create` (every
ancestor to `/`), `lock.rs` `sync_ancestors` (every ancestor of the state directory).
`layout::sync_dir` is `cfg(unix)`, `durable::sync_dir` `cfg(not(windows))`, and `lock.rs` and
`journal.rs` wrap their calls in their own `#[cfg(not(windows))]`. The `write_file` loop stops
on `Path` equality, so a root spelled with `..` would fsync to `/` on every pack write.
`durable::sync_dir` maps an empty path to `.` and `replace_file` and `journal.rs` restate it
with `parent().unwrap_or_else(|| Path::new("."))`. Proposed: one `durable::sync_up_to(dir,
root)` with one cfg. `lock.rs` refusing a run when any ancestor up to `/` cannot be opened is
a host assumption (some CI sandboxes). (storage, supervisor)

## HYG-004 - The run's fixed bounds have no home and are not derived from each other

`REAP_TIMEOUT` 120 s, `HOOK_REAP_TIMEOUT` 5 s, `BACKSTOP_MARGIN_MINUTES` 30 (function-local),
`CLOSE_GRACE` 4 s and `CLOSE_RESERVE` 1 s (nested module in `platform.rs`), `CLOSE_POLL`,
`status::LOCK_WAIT` 5 s, `LOCK_RETRY`, `FRAME_MAX`, `QUEUE`, `ECHO` (function-local),
`MAX_STORED_PARENT_SNAPSHOT`, the 64 KiB and 16 MiB registry buffers, `KEPT_RUN_DIRS`,
`COMPACT_SLACK`, `eventlog::MAX_MESSAGE`, the REST backoff (1 s doubling to 60 s), across
five or more files. The margin's doc says it absorbs the reap bounds, but nothing derives it:
the hook reap is paid per timed-out hook, the hook count is configured, and `max-runtime` is
measured from after the lock and journal append while Task Scheduler counts from process
start. The reserve has already diverged from what it covers (the console-close defect in
`bugs.md`). Proposed: a `RunBounds` built once from config plus the fixed values, held by
`Run`, with a `validate()` carrying the cross-checks; compute the task margin from it.
Enforce: a test on `validate()`; textlint against `const .*: Duration` outside the module.
The README and `docs/` list none of the configurable defaults either (`cleanup-budget`,
`vss-cleanup-timeout`, REST options, hook timeout and `on-failure` defaults,
`password-format`, `event-log`), and `check-config` prints neither budgets nor REST options.
(supervisor, operator)

**Rec:** fix the derivation and the reserve; the documentation half goes with the
`check-config --json` item already in `todo.md`.

## HYG-005 - Repository size ceilings and buffer sizes scattered, with no single table

Storage: `MAX_STORED_CONFIG` 1 MiB and `MAX_BUFFERED_STREAM_FALLBACK` 64 MiB (`backend.rs`),
128 temp-name attempts inline, `MAX_DECODED_FILE` 16 GiB, `MAX_STORED_METADATA` 256 MiB,
`METADATA_DECODE_BUDGET` 512 MiB, function-local `MAX_INITIAL_CAPACITY` 1 MiB, the zstd trim
`8 << 20` inline, an 8 KiB read block inline (`decrypt.rs`), `STALE_TEMP_AGE` 24 h
(`layout.rs`), `CHUNK_SIZE` 8192 function-local and a 64 KiB buffer inline (`local.rs`), and
in hodd `MAX_STORED_PARENT_SNAPSHOT` 64 MiB (`worker.rs`), a second `MAX_INITIAL_CAPACITY`
spelled `1 << 20` and a 64 KiB chunk (`rest.rs`). Repository core adds `keyfile::constants`
and `configfile::constants` (both `pub(super)`, invisible in rustdoc) and the inline writer
scrypt parameters. Read ceilings are chosen per read site: config three times, keys under
two ceilings (`MAX_KEY_FILE_SIZE` 64 KiB on the `find_key` path, 256 MiB from
`stored_file_limit`), snapshots three ways (the divergence is in `bugs.md`). `units.rs` owns
`KIB`/`MIB` but most sites use shift literals, `ByteSize::kib` multiplies by a literal 1024,
and there are three typed constants for one MiB. Proposed: one `limits` module in hodd-repo
(stored ceiling per file type, decode ceilings, buffers, stale-temp age), re-exported for
hodd; `read_bounded(tpe, id, listed)` as the only bounded read, consulting the table, so no
call site passes a number. Enforce: textlint on `<< (10|20|30)` and `64 \* 1024` in
`crates/*/src` outside the module; `const MAX_` outside `limits.rs` in hodd-repo.
(storage, repocore)

**Rec:** fix, starting with the snapshot ceiling defect.

## HYG-006 - The pipeline's memory budget is spread over nine places

`parallelism.rs` claims to be the memory and NAS-load story, then defers ("Trees and pack
assembly have their own sizing"). The knobs: the stage widths (`parallelism.rs`),
`MAX_BACKUP_CHUNK` 64 MiB (`chunker.rs`), pack `MAX_COUNT` 10 000 and `MAX_AGE` 5 min and
`PackSizeLimit::MAX` 4076 MiB (`packer.rs`, read again by `configfile.rs` and restated in its
prose), the writer queue length `1` as a bare argument (restated as a literal in the bench
report, and the bench's cancel gate `>= 2` depends on it), the `sync_channel(0)` handoffs,
`MAX_SKIPPED_TREE_BYTES` 64 MiB, index `MAX_COUNT` 50 000 and `MAX_AGE` 5 min (`indexer.rs`),
config pack and chunk defaults. The two `MAX_AGE`s are one decision split in two (their sum
is the work a crash can lose before an index lands); the two `MAX_COUNT`s share a name.
In-flight pack memory (one assembling, one queued, one writing per packer, with the target
size growing with the repository) is not stated next to the budget. `chunk_len_zeroes`
derives the zero-chunk length from the raw config while the chunker uses the validated
`ChunkerParams`. Proposed: one `pipeline::budget` module owning all of it, the memory
equation written once, a test computing worst-case in-flight bytes against a stated ceiling;
`PACK_WRITER_QUEUE` named and read by the bench; `chunk_len_zeroes` a `ChunkerParams` method.
(pipeline, tooling)

**Rec:** fix; the benches from this session can check the equation against measured peaks.

## HYG-007 - Source walker buffers and limits are function-local literals

`MAX_NOTE_SAMPLES` 5, the `read_dir` buffer `vec![0u64; 8192]`, the EA query start 1024 and
cap `1 << 20` as locals, `final_path` 512 units, `legacy_id_volume`'s `[0u16; 64]` and the
`["FAT", "FAT32", "exFAT"]` allowlist, the glob nesting limit `100` as a bare literal, and
`OBJECT_ATTRIBUTES.Length` falling back to `unwrap_or(48)` (the x64 size, wrong elsewhere;
a const size assertion would replace it). None can be injected, so the multi-batch `read_dir`
path and the EA doubling path only run on Windows with real large directories or EA sets.
(source)

## HYG-008 - Tooling timeouts and sizes are bare literals with implicit relations

Lifecycle harness (`Wait-Ready` 20 s, 30 ms poll, `Assert-Exit` 25 s, `Assert-Reaped` 5 s,
fixture max-runtime 14 s/45 s, cleanup 2 s, hook timeouts 10 s/35 s, an uncommented load of
2048 excludes of 500 characters), e2e (240 s outer, 6 min scheduled poll, 50 x 200 ms
readiness, 120 s/60 s downloads, `+1000` ms event window), smoke (2 min task, 135 s poll,
24 h event window), cache reader 30 s/10 s, VSS DiskPart 15 s and 1024 MB VHDX, workflow
60/45 min, verifier watchdog 60 s and gates, bench gates and sizes. Relations such as
`Assert-Exit` exceeding max-runtime plus cleanup are not written down; a wrong one shows as a
flaky CI run. The backup bench writes `max-runtime = "15m"` and `benches.toml` sets
`deadline = 900` for the whole bench including preparation, so the two race. Proposed: named
variables at the top of each script with relations as expressions; pass max-runtime into
`prepare` derived from the deadline minus a margin. (tooling)

**Rec:** fix the bench deadline race; the rest when the scripts get a shared module (HYG-046).

## HYG-009 - The 100 ms poll fallback has four owners

`platform.rs` `wait_ready` (Unix without pidfd, and the third-target branch), `vss.rs`
`CLOSE_POLL`, `rest.rs` `SLICE`. All exist because some wait cannot be woken by the
interrupt `Wake`; the `vss.rs` and `rest.rs` polls exist only because publishing the close
deadline does not notify it. If it did (`on_console` already calls `notify()`), those two
could go and one named constant in `platform` would remain. Enforce: textlint against
`Duration::from_millis\(` outside a named `const` in `crates/hodd/src`. (supervisor)

## HYG-010 - Deadline arithmetic is done in several currencies

`supervise_with_output` takes `(start, limit)`, `terminate_and_reap` a `Duration` from its own
`now` clamped to the close deadline, `vss::release` a `Duration` plus `Option<Instant>`
clamped inside a poll, `hooks::run` a supervisor-computed `budget`, `rest::Budget::new(Instant)`,
`wait_ready` a `remaining`. Each re-derives "min(own bound, run deadline, close deadline)"
differently: the worker reap omits the run deadline (defect in `bugs.md`), the hook reap
omits it, VSS includes it, REST uses the soft deadline. The hook reap message
("unconfirmed after {HOOK_REAP_TIMEOUT:?}") is wrong when the close deadline cut the wait,
while the worker path distinguishes the two, and they format durations differently. The
VSS side splits the "COM can hang" policy: `SnapshotSet::drop` refuses to join, but
`complete` and `abort` join unbounded, so hodd wraps them in a second helper thread
(`vss::release_until`), while the library's `complete(deadline)` takes a deadline it does not
apply to the join. REST backoff interruptibility depends on whether a `Budget` is present, so
worker-side retries sleep up to 60 s uninterruptibly. Proposed: one `Deadline` value
(`Instant` plus a cutoff reason) with `min`, `remaining`, `with_close`, passed to every wait;
`Unconfirmed::TimedOut { waited, cut_by_close }` rendered once; `complete`/`abort` return on
deadline themselves via `recv_timeout`, deleting hodd's helper thread. Enforce: signatures.
(supervisor, operator, vss)

**Rec:** fix; it is what makes `max-runtime` true.

## HYG-011 - Exit codes are restated and the classification differs per command

`Exit::classification` owns the table, but the Unix second-signal path hard-codes
`libc::_exit(130)`; `windows-lifecycle.ps1` asserts 20, 21, 130 and 0 as literals;
`server-smoke.ps1` and `windows-e2e.ps1` restate Task Scheduler's `0x41301`/`0x41303`. No
operator-facing table exists (README or `docs/`), although the task's `LastTaskResult` is
this number. `backup` maps a definitive 404 to exit 10 and 401/403 to a named message,
`snapshots` knows only `WrongPassword` (a missing repository is exit 1), `init` maps
everything to exit 1. `status --max-age` exits 1 for stale, unreadable, unparsable config,
no success yet, future timestamp and unsupported version alike. A `no-start-after` refusal
exits 1 (Fatal) like a real failure. `eventlog` maps `Interrupted` to `Outcome::Failed`, so
`always-after` hooks see `HODD_RESULT=failed` and event 1002 for an interrupt. The hook tests
pass result values (`committed`, `success`) that `Outcome::hook_result` never produces, and
the vocabulary is not exported to PowerShell the way the `ENV_HODD_*` names are. Proposed:
`Exit::code` as `const fn` used by `_exit`; one `classify_open(err) -> Exit` used wherever a
repository is opened or created; a `check-config --exit-codes` export the scripts read by
name; distinct codes for stale and for policy refusals. (supervisor, operator, tooling)

**Rec:** fix. Distinct status exit codes are already on `todo.md`; this widens it.

## HYG-012 - Version strings, and a release check that guards nothing

`protocol::RELEASE = env!("CARGO_PKG_VERSION")`, the worker's `format!("hodd {}", ...)`
stamped into every snapshot as `command` and `program_version`, and clap's `version`. They
cannot diverge, but the snapshot stamp's format is a repository-format decision made in the
worker. The supervisor-worker `RELEASE` check compares `"0.1.0" == "0.1.0"` on every run;
the skew it means to catch (a binary replaced mid-run) is a rebuild of the same version,
which its comment admits it cannot see. `VERSION = 6` is the hand-bumped one. Proposed:
replace `RELEASE` with a build identifier (hash of the executable's sources, or a build
nonce) or delete it; one `const fn` for the snapshot stamp. Enforce: textlint against
`env!\("CARGO_PKG_VERSION"\)` outside `protocol.rs`. (supervisor)

**Rec:** replace with a build id before rollout; once servers are upgraded in place
(`todo.md`, compatibility once deployed) a binary swapped under a running task is real.

## HYG-013 - Diagnostic caps and samplers are chosen per site, and some are uncapped

`Diagnostics::MAX_WARNINGS` 50, `worker::MAX_FILE_ERRORS` 20, `MAX_CHANGED_FILE_SAMPLES` 5,
`journal::WARNING_SAMPLE` 20, `ECHO` 200, `source::MAX_NOTE_SAMPLES` 5. The worker's
`file_size_changed` hand-builds the same `WalkNoteGroup` that `Notes::warn` builds, with its
own 5. `Diagnostics.errors` is uncapped, and `run_worker` pushes one error per missing
artifact, with the artifact count from hook manifests (also uncapped). `ErrorSample`,
`Diagnostics::warn` and `Msg::Warning` cap counts but not message length (a 32 KiB path or a
hostile manifest path is stored whole in status and the event log). The worker result scales
with artifact count and `FRAME_MAX` (32 MiB) discards a larger line, so the run degrades to
"no report" with nothing saying why. `render_warning` joins up to five full paths on one line.
Proposed: one `status::limits`; `WalkNoteGroup::record` as the only push with one limit;
cap message lengths; derive the manifest cap from `FRAME_MAX`. (supervisor, operator, source)

## HYG-014 - Test seams compiled into the production binary, read late with three rules

`HODD_FAKE_WORKER_HANG` (compared to a point name; a typo silently never hangs),
`HODD_FAKE_WORKER_MARKER` (an empty value is a silently failing write), `HODD_BENCH_WORKER_REPORT`
(read twice, `is_some()`, so empty counts as set and the worker then fails after commit; the
defect is in `bugs.md`), `HODD_FAKE_VSS*` (empty is an error, but only when `vss::system()` is
first called, after the repository open, listing, reconciliation and before-snapshot hooks).
None is read once at startup, and the worker-side ones cannot be validated by the
supervisor. `vss::fake` is `cfg(not(windows))`, so on a Linux host `HODD_FAKE_VSS=ok` makes
`vss = "required"` succeed with live reads and records `vss: "used"`. `ResolverSpec::Prefix`
(documented "test and fake resolver", "never produced on Windows") is part of the production
protocol and a Windows worker honours it, accepting an arbitrary path remap from its job.
`e2e.rs` spells the names about 20 times. Proposed: one `test_seams` module reading every
`HODD_FAKE_*`/`HODD_BENCH_*` once in `main` (unset off, empty and unknown refused), behind a
`test-seams` cargo feature that brokkr enables for the e2e build; gate `ResolverSpec::Prefix`
the same way. Enforce: textlint `env::var(_os)?\("HODD_` outside the module; `hooks.rs`'s
`ENV_HODD_*` constants are the model. (supervisor, operator, source, tooling)

**Rec:** fix with a feature, the same way `windows-test-worker` already gates the hang seam
on Windows; a production binary should not take a path remap or fake VSS from its environment.

## HYG-015 - Host path and privilege reads swallow their errors

`exclude_host_paths`, `profile_list_value` and `system_windows_directory` turn every registry
failure into `None`; `profile_image_paths` stops at the first enumeration error, silently
truncating the profile roots exclusions hang off; the warning names neither directory nor
error. `enable_privileges` returns only the failed names, so "the account lacks
SeBackupPrivilege" and "the API failed" read the same. In hodd-source, `ExcludeHostPaths`
entries failing `local_directory` or `parse` are dropped inside `profile_glob_roots`, and the
supervisor's `lost_host_patterns` rebuilds part of that knowledge from outside with stand-in
paths, never for profile image paths, so a relocated profile silently loses its user-caches
and onedrive patterns. These reads happen mid-run, after the repository open, and
`check-config` does not exercise them. Proposed: `Result`-returning reads carrying the OS
error; `ExcludeSet::compile` returns the dropped host paths as `fntb::to_globs` returns its
`skipped`. (supervisor, source)

## HYG-016 - The log has no home, no timestamp and no consistent run id

Per-file errors and the "N more file errors not shown, see the log" status text point at the
stderr log, which the default registration (`hodd.exe` directly) discards and the
`-LogDirectory` wrapper truncates each run. Lines carry `hodd[pid]` but no timestamp, so a
log cannot be lined up with `status.json`, the event log or the NAS. About half the
supervisor lines prefix `run {id}:` by hand; the rest (`parent snapshot`, `snapshot saved`,
hooks, VSS release, FilesNotToBackup, REST retries, relayed worker warnings) do not, and the
worker's lines carry a pid that appears nowhere else. Walk notes keep five samples and are
never logged item by item, contradicting the worker's rule that "the log is the only full
record". `-v` is documented as "more log output (repeat for debug)" but is debug, `-vv`
trace; the noise floor covers only `hodd_repo`, so `-v` floods with reqwest, rustls and
hyper output (and at trace, whether dependencies log header values depends on their
versions). Proposed: a log file hodd owns per run (`<state>/runs/<run-id>/hodd.log`, worker
stderr piped into it, pruned with the run directories), a UTC timestamp and a run context set
once in the logger, a filter table owned by `logging`, a `NoteSink` that logs every note.
Enforce: textlint against `"run \{` in log format strings once the logger owns it.
(supervisor, operator, source)

**Rec:** fix; this is the "per-run log file" item in `todo.md`, and on a production server it
is the difference between a diagnosable failure and none.

## HYG-017 - One channel, three conventions for worker output

The worker's `fatal()` logs and sends `Msg::Fatal`, and the supervisor logs it again, so every
fatal appears twice under two pids; warnings appear once; per-file errors are logged by the
worker only. `read_worker_output` reports a read error through `send`, but an over-long line
and an unreadable line are only logged, so status shows a partial or unknown outcome with no
warning explaining why. A controlled stop is `warn` in the log and an error in status;
per-file errors are `warn` in the log and errors in status; status write failure is `error`,
journal compaction failure `warn`, a journal temp cleanup failure silent. Proposed: the worker
logs nothing it also sends; `read_worker_output` routes its discards through `send`.
`worker::send` swallows write errors without a trace after `started`, so a dead reader leaves
the worker archiving for hours with every message dropped; log the first failure once.
(supervisor, operator)

## HYG-018 - Direct stdout writes slip past the clippy ban

`clippy.toml` bans `print!`/`println!` because worker stdout carries the protocol, and its own
comment admits `writeln!(io::stdout())` gets through. Writers: `worker::send_checked` (the
legitimate one), `commands/report.rs` (the operator channel), `hodd-bench`, and `verify.rs`
progress lines inside hodd-repo, the crate the worker links (in the hodd binary whenever
features unify, see HYG-047). `hodd-verify` writes RUN/PASS to stdout and FAIL to stderr.
Proposed: `std::io::stdout` in `disallowed-methods` with `#[expect]` at the sanctioned sites;
verify returns observations in the case result. (supervisor, operator, tooling)

## HYG-019 - Refusals before status are invisible to monitoring

A held run lock (exit 11), a `no-start-after` refusal, a config parse failure, a run id
generation failure, and IO errors creating or syncing the state directory all return before
any status write or event. For a broken state directory that means a server silently stops
backing up while status keeps saying the last success, and with `event-log = true` the
Application log is silent on exactly those nights. Proposed: a pre-run failure path that
writes the event (it needs no state directory) and a minimal status when the status directory
is writable. Enforce: an e2e test with an unwritable state directory. (supervisor, operator)

**Rec:** fix; already in `todo.md` ("emit an event for refusals"), this hunt adds the broken
state directory case.

## HYG-020 - Enum and value spellings owned twice

`status::Commit`, `status::Cleanup`, `journal::State`, `journal::Quality` derive serde
`kebab-case` and also hand-write `Display` with the same strings; `hooks::phase(HookWhen)`
likewise; `Commit` and `State` share `committed`/`not`/`unknown` as separate enums. The
`"-"` for an absent quality is spelled in `report::status` and the supervisor's final line.
hodd-vss owns status spellings for hodd's `status.json` under two conventions (`WriterState`
kebab-case, `Phase` lowercase, `BlockReason` PascalCase, which also reaches operators as
`"volume {v} not snapshotted: {r}"`). hodd-source turns `BlockReason` and `EntryClass` into
status text through `Debug` (`MountChanged at C:\Data\M`, a reparse tag in decimal).
`decrypt.rs` and `cache.rs` format one subject as `{tpe:?},{id}` and `{tpe}:{id}`. Proposed:
derive `Display` from serde (or the reverse); hodd's `status` module owns the status
spellings and maps from library enums; `Display` impls for the source enums. Enforce: a test
per enum that `to_string()` equals the serde value; textlint `:?}` in `format!` in
`crates/hodd-source/src`. (operator, vss, source, storage)

## HYG-021 - Defaults and margins restated in scripts and prose

`config::default_path` is restated as `register-task.ps1`'s `$Config` default (and `$Exe`),
the one value the script does not ask hodd for. `register-task.ps1`'s header says
"max-runtime + 30 min" while hodd owns the margin; `PackSizeLimit`'s "4076 MiB" and the VSS
"5-15 s", "Default 600 s/180 s/2" doc comments restate constants. `register-task.ps1`
defaults `$TaskPath = '\hodd\'` and `windows-e2e.ps1` relies on that by not passing it.
`Application` is spelled by `register-task.ps1`, `server-smoke.ps1` and `windows-e2e.ps1`
while Rust names the log only in prose. Proposed: reword prose to name the owner; the script
asks hodd for the default config path; pass `-TaskPath` explicitly; `check-config
--event-source` prints source and log. (operator, tooling, pipeline, vss)

## HYG-022 - REST option names restated

`DEFAULT_RETRY`/`DEFAULT_TIMEOUT` are owned by `rest.rs`, but the `retry` grammar lives in
`config::resolve_backend_options`, and the option names are restated in `RawRestOptions`,
`RestOptions` (serialized to the worker) and the `RepositoryConfig::options` doc comment.
Error context for `timeout` and `http-connect-timeout` omits the value while the retry branch
includes it. Enforce: a test that a table with every `RestOptions` field round-trips.
(operator)

## HYG-023 - The repository location is held twice and its scheme spelled by several owners

`Config.repository.url` (a string, rewritten in `parse` to `local:<dir>`) and
`Config.repository_location` (parsed) describe one value; `snapshots` and the supervisor pass
the string to `repo::open`, which parses it again. `LocalBackend::location()` writes
`"local:" + path` (lossily, so a non-UTF-8 path does not round-trip), `repo.rs` strips
`"local:"`, `config.rs` formats it, `rest.rs` writes `"rest:"`. `LocalBackend::new` takes a
`str`, so non-UTF-8 repository paths are unrepresentable on Unix. `repo::options(cache_dir)`
restates `RepositoryOptions::default().cache_dir(...)`. Proposed: keep only `RepoLocation`
with `Display` and parse in one place; `repo::open(&RepoLocation)`; `LocalBackend::new(impl
Into<PathBuf>)`. Enforce: the type plus a round-trip test. (operator, storage, repocore)

## HYG-024 - check-config validates less than the first backup will

Not checked by `check-config`: VSS writer names (a typo surfaces at the first scheduled run
as exit 22), hook programs (deliberately not checked; a warning would still help), whether
the state and status directories are creatable and writable by the task account,
`vss-cleanup-timeout` against `cleanup-budget`, hook `timeout` against `max-runtime` (silently
clamped), the TLS trust the task account will see. `[repository] host` is rejected only when
blank and is neither trimmed nor lower-cased while the machine-name fallback is, so `host =
"DB "` selects a different parent chain; an empty tag is accepted. `server-smoke.ps1` scrapes
the human report by regex to find the status file, and its `Get-TestProfile` re-parses the
config with regexes, allow-lists the tables and drops `[repository.options]`, so a production
config needing REST options yields a broken test config. Proposed: `check-config --json`
with every effective value; derive test configs through hodd's own parser; canonicalize or
refuse a non-canonical host. (operator, tooling)

**Rec:** fix; `check-config --json` is already in `todo.md`, and the smoke script should
consume it.

## HYG-025 - Every subcommand needs a fully valid config

`status`, `snapshots` and `password set` call `Config::load`, which validates roots, compiles
excludes and resolves hooks. A config edit that breaks an exclude makes the monitoring check
`hodd status --max-age 24h` fail with exit 1, indistinguishable from stale. Proposed: a
lighter `Config::locate` for commands that need only the status path or repository and
password. Enforce: a test that `status` succeeds with an invalid `[exclude]`. (operator)

## HYG-026 - Ambient dependencies with no injection point

`Parallelism::get()` is a process global from `available_parallelism()`: no test can run the
archiver, packers or enumerations at a chosen width, `verify.rs` branches on it, `decrypt.rs`
tests read the value under test from the global, and there is no operator override when the
host misreports (container quotas, processor groups). The clock: `Archiver::new` takes
`started` but reads `now_utc()` and `Instant::now()` itself; `FileWriterHandle::process`,
`BasicPacker` and `Indexer` read the clock (so neither age flush has a test);
`SnapshotFile`/`SnapshotSummary` read it inside `Default`, so any `..Default::default()`
reads the clock; `layout::remove_stale_in_root` reads `SystemTime::now()`;
`requester::create` hard-wires `Instant::now()`, `RandomState` jitter and
`thread::sleep`, so a Windows test hitting `VSS_E_SNAPSHOT_SET_IN_PROGRESS` waits out real
5-15 s backoffs. The REST backoff, `status::LOCK_WAIT`, `HOOK_REAP_TIMEOUT`, `KEPT_RUN_DIRS`
and `COMPACT_SLACK` make tests wait or loop. The scrypt writer cost is inline, so every test
through `Repository::init` runs a real 128 MiB scrypt, and the keyfile tests duplicate
`generate` to avoid it. `hooks::run` reads `vars_os()` at spawn, and `hooks::prune_run_dirs`
orders by directory mtime. `SnapshotFile::from_options` reads a `description_from` file in the
library (nothing sets it). `Backtrace::capture()` on every `RusticError` consults
`RUST_BACKTRACE` and prints a developer hint into operator text, for expected outcomes too.
Proposed: build `Parallelism` at open and hand it in (delete `get()`); a `Clock`;
`KeyOptions::scrypt_cost` validated against the reader limits; injectable waits; prune by
journal order; capture backtraces only for `ask_report`. (pipeline, storage, repocore, vss,
operator)

**Rec:** `Parallelism` injection and the scrypt cost first: both also cut test time and the
first gives an operator override.

## HYG-027 - Repository ids in operator messages are the eight-character short form

`Id`'s `Display` writes the first 8 hex characters. Damage and read errors (`check_id`,
`check_at_most`, `check_range`, cache errors, `RecoveredRead`, every `decrypt.rs` error),
`init`'s "key ... published" and "repository ... created", "using parent", and the cache
eviction warning interpolate `{id}`; the less urgent `existing_file_conflict` and `parse_file`
use `to_hex()`, and `format_passed_over_keys` documents that full ids are needed to act.
Proposed: make `Display` the full hex with an explicit `.short()`. (storage, repocore)

**Rec:** fix; an operator resolving damage with stock restic needs the full id.

## HYG-028 - display_log drops context and truncates the source chain

`RusticError::display_log`, which every hodd site uses, renders only context entries the
template names; others (the decrypt and encrypt `nonce`, for example) are lost on the
operator path. It and `Display` print only two levels of source, so the innermost cause of a
deep chain (an io error inside reqwest inside `RusticError`) is lost. `Key::decrypt_secret`'s
"MAC check failed" never names the file, and the config path adds only "Reading the
repository config failed." with no id or location: exactly what a wrong master key produces.
hodd's `repo::open` returns `(Exit, String)`, flattening chains at the boundary. Proposed:
`display_log` appends unused context as `key=value` (it already computes `used`) and iterates
the chain; a typed `OpenError`. Enforce: the existing `guidance_placeholders` test harness.
(repocore, operator)

## HYG-029 - Cache and recovery events use two channels inconsistently

`report_cache_write_failure` logs and sends `CacheWriteFailed`; eviction failures in
`list_with_size`, `remove`, `to_indexed_ids`, the "not caching, id mismatch" event and
`remove_stale_in_root` only `warn!`; `CacheInitFailed` goes through the sink with a message,
`CacheWriteFailed` and `RestRetry` without one ("details are in the log").
`remove_not_in_list` aggregates `CacheRemovalErrors` only for the caller to flatten into one
line. The `backup-write-warnings` textlint covers `archiver/`, `blob/` and `indexer.rs` but
not `backend/`, `repository.rs` or `progress.rs`, and the pipeline's significant parent
failures (could not load parent tree, marked copy, no subtree, unrepaired tree ids) took
`debug!` as the escape from it. Proposed: one rule (every sink variant carries its message
and producers never `warn!`, or the sink only counts); extend the rule's paths; a rule that
`debug!` in those files does not take `display_log()`. (storage, repocore, pipeline)

## HYG-030 - "Progress" is really a diagnostics channel with silent defaults

The only production `ProgressBars`/`RusticProgress` implementor is hodd's
`BackupDiagnostics`, which no-ops `set_length`, `set_title`, `inc`, `finish` and returns
`is_hidden() = true`; it consumes only `error` and `file_size_changed`, whose trait defaults
`warn!` directly, the escape past the `backup-write-warnings` rule. `ProgressType`,
`progress_counter`/`progress_bytes`, every prefix string, `HiddenProgress`, `is_hidden` and
`set_title` exist only for `NoProgressBars`, which logs prefixes at `info!` (an empty line for
`""`) and an unattributed "finished.". The default error format (`"error: {during} {item}:
{message}"`) and the worker's (`"{during} {i}: {message}"`) already differ. Proposed: replace
the pair with a `BackupDiagnostics` sink trait without default bodies and a `NullDiagnostics`
for tests; delete the counter and bytes machinery. Library `info!` lines ("password is
correct", "using cache at", init's two lines) need a decision on whether hodd-repo may write
operator-level output at all. (repocore)

**Rec:** fix; rip and tear applies, and nothing outside tests uses the rest.

## HYG-031 - Hex encoding four times, and RunId parsing defines "ours"

`hex::encode`/`decode_into`, `Id::to_hex` and `Id::shard_from_byte` (each re-implementing
nibble-to-digit), and `RunId`'s own parser with its own table. `Id` parsing accepts upper case
and `RunId` refuses it (deliberate, undocumented). hodd's journal, status, hooks and password
code decide whether a temp file or run directory is hodd's own, and so deletable, by
`parse::<RunId>().is_ok()`, which accepts any lowercase UUID-shaped name without checking the
v4 version and variant bits that `random()` sets. Proposed: one `hex::encode_into`/
`decode_into_lower`; check version and variant in `from_str`; one ownership helper (prefix
plus id) instead of four sites. Enforce: textlint `DIGITS[` outside `hex.rs`; a test that a
v1 or v7 UUID does not parse. (repocore)

## HYG-032 - Master key rules and types owned in several places

Restic's validity rule (no part all zero) is implemented in `Key::validate` and again in
`MasterKey::key`, which also owns the length check `Key::from_keys` relies on. `Key::from_slice`
and `Key::from_keys` are `pub` and panic on wrong lengths. The 64-byte length is spelled as
`AeadKey`, in `Credentials::master_key(&[u8; 64])`, `Key::copy_bytes_to`, and across the crate
boundary in `hodd::protocol::MasterKey` with its visitor's `65` and text. Two public types are
named `MasterKey` (the key-file JSON shape and the 64 wiped bytes for the worker), each with a
hand-written redacting `Debug`, while `Secret<T>` exists for that. `CryptoKey::decrypt_data`
returns plaintext out of `Zeroizing` into a plain `Vec`; nothing says when to use
`decrypt_secret`. Proposed: `pub const MASTER_KEY_LEN` and `MasterKeyBytes`, array-typed
constructors, one validity function, rename the repofile type (`KeyFilePayload`), protocol
type wraps `Secret`; name the decrypt contract. (repocore)

## HYG-033 - Repository config versions and values validated at use, not at open

Supported config versions are spelled three times (`apply_unchecked`'s `1..=2`,
`ConfigFile::zstd`'s match arms, `init`'s `ConfigFile::new(2, ...)`). `ConfigFile::validate`
covers hot flag, version, polynomial and chunker, but not the compression level (the defect
is in `bugs.md`), pack sizes, grow factors or size limits, first read by `PackSizer` during
the backup, so a config written by another tool fails or silently clamps hours in.
`ConfigOptions::checked_size` reports caller input as `ErrorKind::Internal`. Proposed:
`SUPPORTED_VERSIONS` and `INIT_VERSION` constants; `validate` builds every derived parameter
object, as it already does with `ChunkerParams`. Enforce: a test that any config `validate`
accepts constructs every derived object. (repocore)

## HYG-034 - Wire and status types are the same types, and carry compatibility shims

`Job`, `ResolverSpec`, `Artifact`, `WorkerResult` and `Msg` deny unknown fields; `Summary` and
`ArtifactCheck`, nested inside, do not, so a skewed worker's new summary field is accepted
and dropped. `Summary.unrepaired_trees` and `ArtifactCheck.problem` are `#[serde(default)]`
"for older status.json", which also makes them optional on the wire. `Job.repository` is
renamed `repository-url` "so legacy workers reject the job", which `VERSION` already does;
`hooks.rs` keeps the log path in a diagnostic string "for status v1". In hodd-repo,
`RepositoryOptionsSerde` preserves options "accepted before the cache became a single choice"
and nothing (de)serializes `RepositoryOptions`; `BackupOptions` and `ParentOptions` derive
serde that nothing uses. Hook manifests have no `deny_unknown_fields` and no version, and
`sql-backup.ps1` writes `kind` and `db` that nothing reads. Proposed: separate wire types
from status types (status ones owned by `status.rs`), deny unknown fields on every wire type,
delete the shims and unused serde, a `HookStatus.log` field. Enforce: a test that every
`Deserialize` type in `protocol` refuses an extra field. (supervisor, operator, repocore,
tooling)

**Rec:** fix before rollout. Today AGENTS.md allows breaking all of it; once servers run hodd,
these become the versioned contracts `todo.md` calls for, and they should start clean.

## HYG-035 - Upstream surface in hodd-repo that nothing uses

The mechanical answer an earlier hunt gave still applies: hodd-repo and hodd-source export
far more `pub` surface than hodd uses, so rustc's `dead_code` cannot see any of it; making
each crate's API `pub(crate)` wherever hodd does not import it lets the lint report the
rest. Found this time: `ConfigOptions` (13 of 14 setters have no production writer; the downgrade check cannot
fire), `SnapshotOptions` fields `label`, `description`, `description_from`, `time`,
`delete_never`, `delete_after` and `SnapshotFile::must_delete`, `must_keep`, `remove_tags`,
`get_parents`, `RusticTime::parse`/`parse_utc`, `StringList::matches` (stale doc mentions
`merge` and `clap` features), config fields `min/max_packsize_tolerate_percent` and
`append_only` "kept for compatibility" though hodd never rewrites a foreign config,
`ParentOptions::ignore_ctime`/`ignore_inode` (never true in production),
`skip_if_unchanged` (one test), four archive entry points for one operation,
`max_compression_level`/`compression_level_range` re-exports, `repofile::MasterKey::new()`,
`Repository::get_tree` ("future restore"), `ErrorKind::ExternalCommand`/`Other`, the stale
`P` type parameter in docs and `TODO` markers; `RepositoryBackends` (a one-field wrapper
whose comment wrongly calls it test-only), `DryRunBackend`'s pass-through `dry_run: false`
arm, `Cache`'s wide `pub` surface, `ALL_FILE_TYPES` (holds four of five), `very_file`/
`very_data` typos; `GlobalIndex::only_full_trees` (no caller; the collector parameter is
always `new()`), `#[allow(missing_debug_implementations)]` on a type deriving `Debug`,
`TreeStackEmptyError` (public only to be discarded). `randomness.rs` holds test helpers with
an `eprintln!`. `ConfigFile` derives `Default` (version 0, zero id). Proposed: delete or make
`pub(crate)`; test-only constructors where tests need them. (repocore, storage, pipeline)

**Rec:** delete. No deployments, no compatibility; `Repository::get_tree` waits on the restore
decision in `todo.md`, everything else can go now.

## HYG-036 - VSS options no deployment can reach

hodd calls only `SnapshotOptions::new(LocalRequester, writers).with_timeout_cap(..)`.
`with_timeout`, `with_phase_timeout`, `with_retries`, `with_unsupported`, `with_mounts` have no
caller outside the crate's tests, so in production `phase_timeout` is 180 s, `retries` 2,
`UnsupportedVolume` `Fail`, `MountPolicy` `Include`; `UnsupportedVolume::Skip`,
`MountPolicy::Block`, the `BlockReason`s they produce, `SnapshotSet::skipped()` and hodd's
"volume not snapshotted" warning are unreachable; `ComSecurity::HostManaged` is used by one
unit test. `CancelResult::Finished` is never constructed; `Verdict::warned_instances`,
`writer::decide` and `Verdict` exports are unused by hodd; `ShadowMap::resolve_path` and
`ResolvedPath` are used only by `tests/windows.rs`. hodd's `Options::with_default_timeout`
passes `Duration::MAX` as "no cap", relying on the library taking a `min`. Proposed: per
knob, expose it in `config.rs` validated at load or delete it with its branches; make the cap
`Option<Duration>`. (vss, operator)

**Rec:** delete the unreachable knobs; expose `vss-retries` only if a real server shows
`VSS_E_SNAPSHOT_SET_IN_PROGRESS` contention.

## HYG-037 - Platform code for targets hodd never builds, and naming shims

`platform.rs` carries `cfg(not(any(unix, windows)))` variants of `Wake`, `ProcessWait`,
`wait_ready`, `prepare`, `exited_unreaped`, `Group`, `Registration`, and a non-Linux Unix
path; no lint sweep compiles a third target, so they are never type-checked. `interrupt.rs`
re-exports `platform::interrupt_handler` items under short names that `platform` exports
under prefixed names (three names per function). `ContainedChild::supervise` is a thin
wrapper over `supervise_with_output` used only by hooks. Unix `create_private_dir_all` is plain
`create_dir_all` with umask permissions, while the name promises the Windows protected-DACL
semantics. `hodd-bench` lives in `crates/hodd/src/bin/` but uses only `hodd_repo::bench`, so it
pulls in hodd's dependencies through a forwarding feature, and takes `scenario: String`
instead of a clap `ValueEnum`. Proposed: delete the third-target branches and add
`compile_error!` for other targets; move `interrupt_handler` into `interrupt.rs`; fold the two
supervise functions; `DirBuilder::mode(0o700)` or rename; move `hodd-bench` to `tools/`.
(supervisor, tooling)

**Rec:** delete the third-target code; hodd targets Windows and Linux only.

## HYG-038 - Interrupt state is safe by call order

`on_console` writes `CLOSE_AT` before `request(CLOSING)`; when the request comes back
`Inactive` it returns with `CLOSE_AT` left set, and only `done()` clears it. `install()`
stores `ACTIVE` before `register()`, so a signal in that window is taken with no handler to
wake. The handler's condvar shares the `CLOSE_AT` mutex with `close_deadline()` readers in
tight loops. `WAKE` is one socket pair or event per process and is cleared by whoever waits,
so a second waiter would consume the first's wakeup. `done()` clearing `requested()` is a
read-then-reset that callers (`hooks::run`, `vss_test`) must order by comment. Proposed: state
and close offset in one `AtomicU64`; `WAKE` private to `platform` and documented
single-consumer; `interrupt::take()`. (supervisor, operator)

## HYG-039 - Windows child handle inheritance is not limited to the three stdio handles

`win::spawn_in_job` duplicates the stdio handles as inheritable and calls
`CreateProcessW(bInheritHandles = TRUE)` without `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
`lock_spawn` serialises hodd's own spawns, but std's `Command::spawn` (any dependency) has its
own lock, so any other inheritable handle at that moment leaks into the worker and hooks. A
hook that starts a long-lived service holding the worker's stdout write end would make the
supervisor's reader join wait on it. Latent while the supervisor serialises worker and hooks.
Proposed: add `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` with exactly the three handles (the
attribute list is already built for the job list); the lock then becomes unnecessary.
(supervisor)

**Rec:** fix; it is one more attribute on the list this session added, and hooks are operator
code.

## HYG-040 - The worker inherits the whole environment while hooks get an allowlist

Unix `Command` inherits by default, and Windows `spawn_worker` passes a null environment
block. Nothing puts a secret in the environment today (the password comes from a file), but a
future secret variable would reach the worker and anything it starts, which the hook
allowlist was built to prevent. Proposed: an allowlisted worker environment using the
machinery in `hooks.rs`. (supervisor)

## HYG-041 - Locks held across I/O and blocking sends

`SharedIndexer::add` takes the write lock and `Indexer::add` calls `save()` (a full index
upload) inside it, so the other pack writer blocks for the upload and a slow NAS stalls both;
`finalize` likewise. The compression consumer holds `raw_packer.write()` across `save()`,
which blocks on the `sync_channel(1)` to the writer while the early-skip filter waits on
`raw_packer.read()`; the pack is also hashed under the lock. `CachedBackend` holds the
per-id `KeyedLock` across the whole store read including REST retries and backoff, so a
stalled fill blocks a remove of the same pack. Proposed: take the full `IndexFile` or pack out
under the lock and upload or send after releasing; give the filter its own admitted-ids copy;
document `KeyedLock` as held across network I/O. (pipeline, storage)

**Rec:** fix the indexer and packer locks and measure with the pipeline bench; the
`KeyedLock` one is a doc comment (no action otherwise).

## HYG-042 - The walk's nesting invariant has two writers

`Parent::stack` and `TreeArchiver::stack` both push on `NewTree` and pop on `EndTree`,
separated by the parallel `ordered_map`; they agree only because the map preserves order and
the `filter_map` after it drops only `Other` items, a property of `FileArchiver::process`'s
body. Each reports underflow differently: `Parent::finish_dir`'s `TreeStackEmptyError` is
discarded by its only caller and replaced with a fresh Internal error, `TreeArchiver` has a
third wording. The parent cursor walks forward only, relying on hodd-source emitting siblings
in the same `OsStr` order `load_parent_tree` sorts by, a contract stated only in comments in
two crates (if either changes, every file silently becomes new and is reread). hodd-source's
queued `Dir` handles are bounded by hodd-repo's read-ahead window, a constant this crate does
not name. Proposed: split tree markers out before the map; derive both stacks' depth once; a
debug assertion that names arrive in non-decreasing order. (pipeline, source)

## HYG-043 - Growth bounded only by the input

`BasicPacker::ids` (one id per new blob for the whole backup), `TreeArchiver::skipped`,
`LiveReadFailures` marked bytes. `Journal::compact` keeps every unresolved run, so an
unreachable repository for weeks grows the journal and `status.unresolved_runs`, which is not
truncated before the event log and eventually tips it into the overflow notice.
`read_manifest`, `password::read_file`, `read_line_zeroizing` and `journal::latest` read
operator-controlled files with no cap. `SnapshotFile::list_all` holds every snapshot (each up
to 256 MiB) read by several threads, and `SnapshotListing.unreadable` holds an error with a
backtrace per bad file. `find_key` tries every key file, each costing up to a second of
scrypt, so thousands of well-formed foreign keys turn an open into hours. hodd-source frames
hold each active ancestor's whole sorted listing, and exclude patterns multiply by profile
count on a terminal server, deduplicated with O(n^2) `contains`. VSS-supplied counts size
`Vec::with_capacity` directly. Temp files in a local repository are never removed (by design,
restic shares the prefix) and nothing reports them; cache directories per repository id grow
forever; `TestDir` leaves directories when a process is killed; `server-smoke.ps1` leaves a
`ProgramData\hodd-smoke-<guid>` per run with DPAPI copies of the test password;
`fetch-interop-bins.sh` keeps every old asset. Proposed per item: caps with a counted
overflow, `take(limit)` reads, a key-file or scrypt-work cap per open, `count.min(..)`
capacities, a report-not-delete check for repository temps, smoke cleanup on success.
(pipeline, operator, repocore, source, vss, storage, tooling)

## HYG-044 - Stale-temp cleanup degrades silently

`remove_stale_cache_temps` returns silently when `CleanupDir::root` fails: on Linux it needs
`openat2` (5.6+), `/proc` and no symlink anywhere in the absolute cache path (`/home` as a
symlink is common), and on Windows every ancestor must open exclusively. On Windows it pins
every ancestor with read-only sharing, which can fail or block other services. Off Linux and
Windows it is a no-op, while `write_atomically`'s doc says the cache evicts leftovers without
qualification. Linux could use the fd directly instead of `/proc` paths. Proposed: report a
skip; use `openat`/`unlinkat`/`fdopendir`. The CI run showed the refusal of junctions and
symlinks works on Windows. (storage)

## HYG-045 - Three case-folding rules for one filesystem

Excludes fold ASCII only (`match_key`, `Matcher`, `excluded_by_marker`), root casing uses
Unicode `to_uppercase`/`to_lowercase` per character, hodd-vss path matching folds ASCII, and
`hooks::component_key` lower-cases with Unicode; none is NTFS's upcase table. So `D:\Økt\*`
does not exclude `D:\økt\x` on Windows (under-exclusion), excludes fold case on
case-sensitive Linux (over-exclusion), the manifest-within-roots check can disagree with the
filesystem for non-ASCII roots, and hook names are deduplicated case-sensitively (the log
collision is in `bugs.md`). Proposed: one `fold` owner in hodd-vss and textlint routing.
(source, operator)

**Rec:** owner decision on Unicode folding; the cheap step is one owner, with the rule chosen
once.

## HYG-046 - Windows path grammar spelled in several places

The volume GUID validator exists in `reparse.rs` (after a lossy `String::from_utf16`, so a lone
surrogate reports "not a volume mount") and in `hodd_vss::path::split_volume_path`; the NT
`\??\` prefix is built in `nt_volume_name`, `parse_link` and `is_volume_root`, and the
`verbatim-prefix-owner` rule's pattern catches only the Win32 spelling. "Is this a
drive-absolute root" is decided by `parse_roots` (hodd-vss grammar), `ShadowWalk::root` (std
`Prefix`) and `LiveResolver::resolve`, which disagree on ADS colons, DOS device names and
trailing dots; `ShadowSource::new` documents that roots come from `parse_roots` but takes a
`Vec<PathBuf>` from `canonical_roots`, and the worker never rechecks. `local_directory`
restates part of `parse`, and only profile image paths get the full rule. Drive offsets are
integer literals after the helper says yes (`[2..]`, `[..2]`, `len() > 3`).
`check_shadow_ancestors` assumes shadow paths look like `\\?\GLOBALROOT\Device\<name>\...`
and treats anything else as live, a shape hodd-vss owns. Win32 and NT error conversion is
respelled (`i32::try_from(code).unwrap_or(i32::MAX)` three times, `RtlNtStatusToDosError`
twice, inline `raw_os_error() ==`), and an unmapped NTSTATUS becomes error 317 with the
original value lost. Proposed: `is_volume_name`, `strip_nt_prefix`, `split_drive` and
`is_shadow_device_path` in `hodd_vss::path`; a `Roots` newtype (sorted, non-overlapping,
validating `Deserialize`) consumed by `ShadowSource::new`; `nt_error`/`win32_error` helpers
keeping the NTSTATUS in hex. Enforce: widen the textlint rules to `\??\` and the offsets.
(source)

## HYG-047 - Tests run only with every feature on, and test scratch lives in Cargo's directory

`brokkr test` and the workflow run `--all-features`; with feature unification `hodd-repo` is
then built with `bench-harness` and `verify-pipelines` for every test, including the `hodd`
binary the e2e tests spawn. Under `bench-harness` the pack writer loop and every pipeline
item take a different code path (`Work` wrappers touching a global). The shipped
configuration is compiled by the shipped lint sweep and the release build, but its tests run
only in the e2e script's three filtered `cargo test -p hodd-repo --lib` calls. The bench and
verify `cfg` arms inside `walk`, `Packer::new`, `Actor` and `ordered_map`'s signature mean
every pipeline change is written twice. `hodd-test-fixture` roots all scratch at
`OUT_DIR.ancestors().nth(3)/fixtures`, inside Cargo's build output (`cargo clean` destroys it
mid-run, and Cargo's `build-dir` split moves it), bakes the build host's path into binaries
via `env!("OUT_DIR")`, and its textlint rule does not cover `tools/**/*.rs`. `verify.rs`'s
probes are `thread_local!` but the hooks run on whatever thread the archiver uses.
Proposed: a test sweep without features in `brokkr check`; zero-cost instrumentation types
present in both builds (one code path, a no-op `Work`); a project-owned scratch root.
(tooling, pipeline)

**Rec:** add the no-feature sweep now. The scratch root is an owner decision; the project rule
is that data lives in the project, so a gitignored directory hodd-test-fixture owns fits it.

## HYG-048 - The PowerShell scripts have no shared module and no lint

`ps/smoke-compare.ps1` is the only shared code. Each script has its own case runner, PASS and
FAIL format and native-call wrapper with different `$LASTEXITCODE` and stream handling; e2e
dot-sources the compare module twice. The restic path mapping (`C:\x` to `/C/x`) is written
five times (smoke uses `--iinclude`, sql `--include`, none handles UNC or verbatim), and the
scheduled-task run-and-poll loop twice with its comment copied word for word and unrelated
timeouts. Nine generators hand-write config TOML, two by `.Replace()` on an existing config,
which silently does nothing if quoting changes. The interop pins file is parsed by three
parsers with different rules (the Rust one would read `0.20.0\r` from a CRLF checkout), each
restating asset names, and release verification exists twice (shell with `gh`, PowerShell
unauthenticated). The SQL Chocolatey pin lives inline in `windows-sql.ps1`, outside the pins
file. Operator text is scraped as an interface: the `check-config` report by regex, the debug
line `worker: running job for run` (also in `e2e.rs`), `using no cache`, and `verify.rs`
matching `"has no parent directory"`. The empty-repository fixture's password lives only in
`backup-v1.py`, and the Python generator restates the repository layout outside the textlint
rule that exists for it. Bench vocabulary (scenarios, the `cycles` bound, `small-v1`'s file
limit, verify `CASES` against `run_case` arms) is spelled in TOML, Lua and Rust; `nested-v1.json`
equals `pipeline-v1.json` apart from its name, the nesting being decided by matching the
recipe string. Textlint covers only `*.rs`, and nothing parses or lints the PowerShell, so a
syntax error in `register-task.ps1` or `sql-backup.ps1` surfaces only in a dispatched Windows
run. Proposed: one `ps/hodd-test.psm1` (case runner, native invocation, task polling, path
mapping, status reading); a strict pins grammar plus the SQL pin in the file; a
`pwsh` parse step and PSScriptAnalyzer in `brokkr check`, `actionlint` on the workflow, and
textlint `paths` extended to `ps/`, `scripts/`, `hooks/` and `benches/**/*.py`; `nested` in the
fixture JSON; the fixture password in its JSON. (tooling)

**Rec:** the parse and lint step first (a pinned `actionlint` is already in `interop-bin/`, and
`pwsh` is available here); the shared module next.

## HYG-049 - VSS checkpoints pair an operation name with a separate check

`budget.check("SetContext")?; check("SetContext", unsafe { .. })?` repeats for every requester
call, and some pairs differ (`GetSnapshotProperties`, `DiscoverSourceRoot` and `FinishCreate`
name no real call, `CreateFileW` is spelled twice). The portable HRESULT list is hard-coded in
`vss-bindgen`'s `names_table` and again as imports in `error.rs`; `FILTERS` is a hand list,
and `VSS_E_NESTED_VOLUME_LIMIT` is missing from it, so the two-hop test hand-spells
`0x8004_232C` and `HResult` prints bare hex. The fault-injection op string is matched as a
literal by the tests. `E_ACCESSDENIED` is classified as `AccessDenied` only from
`CreateVssBackupComponentsInternal`, not from `InitializeForBackup` or
`GatherWriterMetadata` where a non-Backup-Operator usually fails. Buffer growth is written
two ways (`query_final_path` grows, `mount_folders` and `mount_target` use fixed buffers).
Proposed: a `call(budget, op, || ..)` helper; one `PORTABLE` list in `vss_bindgen`; add the
nested-volume code to `FILTERS`; `ErrorKind::Injected`; classify access denied in `check`.
Enforce: textlint `budget.check(` outside `com.rs` and VSS hex literals outside generated
files. (vss)

**Rec:** fix; add `VSS_E_NESTED_VOLUME_LIMIT` to `FILTERS` now, since the CI run reports it.

## HYG-050 - VSS diagnostics are strings, unlogged or without their subject

`Created.warnings` is `Vec<String>` assembled at the site (COM security, mount-edge text),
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

## HYG-051 - VSS session state and COM security rest on call order

`Session`'s `prepare_attempted` and `creation` are written inside `run_async` closures, after
the outcome in `steps`, and by hand in `worker::complete`, which sets `creation = Failed` to
mean "already deleted", overloading a state that elsewhere means "VSS said creation failed".
`SnapshotSet` holds commands and worker as `Option`s only because `Drop` and `finish` share
fields. `Session::components()` panics with `.expect("session already torn down")`. `com::SECURITY`
caches the first `CoInitializeSecurity` result forever, grounded in "one VSS set per process",
so a long-running mode would never retry and `HostManaged` then `LocalRequester` returns a
result that never ran. Proposed: `Creation::Deleted` or an explicit teardown plan;
`ManuallyDrop` or an inner type; `components()` returning `Option`; a security proof token
from an init call in `main`. Enforce: `clippy::expect_used` in the workspace deny set (also
catches the supervisor's). (vss, supervisor)

## HYG-052 - vss-bindgen and the Windows tests assume their host

The generator needs `rustfmt` on `PATH` (panics otherwise), hard-codes `--edition 2024` (a
second copy of the workspace edition), finds the root by `.nth(2)` ancestors of
`CARGO_MANIFEST_DIR`, and emits `as i32` casts that need a `cast_possible_wrap` allow
(`.cast_signed()` would retire it). The `DeleteSnapshots` and `IsVolumeSupported` out pointers
are cast `*mut` to `*const` because the binding declares them `*const`; a bindgen bump that
fixes the signature would leave stale casts. The Windows integration tests share one fixture
directory, never clean it, and run in parallel on the same volume, so they contend for
`VSS_E_SNAPSHOT_SET_IN_PROGRESS`; `HODD_VSS_MOUNT_FIXTURE` is required with `?` (a missing
variable fails) while the same test skips on the nested-volume limit, and `windows-vss.ps1`
runs the tests even after VHDX setup failed. Its header still mentions a SQL fixture the file
does not have (the design-docs entry in `hygiene-values.md` covers the same line). Proposed: read the edition from the manifest; per-test
subdirectories and `--test-threads=1`; skip consistently. (vss, tooling)

## HYG-053 - Secrets and personal data on diagnostic paths

URL redaction is applied per site: `repo::probe` and `write_new` use `rest::redact`,
`rest::retry` logs reqwest's `Display` (safe only because `Endpoint::new` moved userinfo to a
header), and `Repository.name` is `location()`, which strips userinfo by a different mechanism.
`read_key_file` quotes serde errors that can include a key file's `hostname` and `username`
into the passed-over warning in status. `read_worker_output` echoes 200 characters of any
unreadable worker stdout line, the one unfiltered path from linked crates into diagnostics.
The event log, enabled by one boolean, gets host labels, artifact paths and sampled source
paths (user profile paths especially, given the presets), and is readable by more principals
than `C:\ProgramData\hodd`; `status.rs` documents it, the README does not. The smoke zip
contains up to 24 h of events and status and is meant for tickets, with no warning.
`windows-e2e.ps1` puts the repository password in `$env:RESTIC_PASSWORD` for the rest of the
process. Proposed: one redaction rule for every URL in a log, with a capturing-logger test
on `https://user:pw@host/`; line and column only for key-file serde errors; a README note on
the event log; `--password-file` in e2e. A config test refusing URL userinfo was proposed;
whether config already refuses it was not checked. (operator, repocore, supervisor, source,
vss, tooling)

**Rec:** fix the redaction rule and the README note. If the tailnet-only option in `todo.md`
is adopted, the URL half shrinks.

## HYG-054 - Errors with the wrong kind, stale doctrine and stale docs

`KeyFile::generate` reports a scrypt output-length failure as `ErrorKind::Key` ("check the key
file and password") on the writer path; `key_file` reports JSON serialization as
`InputOutput`; `config_id`'s "more than one config file" and "no repository config file" are
`Configuration`, not repository damage. `Repository::new`/`new_with_progress` cannot fail but
return `RusticResult` with stale upstream error docs. `error.rs`'s module doc prescribes
`ArchiverErrorKind` and `TreeErrorKind`, which no longer exist. Stale `# Panics` sections on
`FileArchiver::finalize` and `TreeArchiver::finalize`, `backup_tree`'s error docs and
`// TODO: Add more errors!`, the `Archiver::index` field doc copied from `be`, `TODO: add
documentation` markers, `Cache::remove`'s trace copied from `write_bytes`. The Unix
`password_os` error tells an operator to use `plain` "for tests". The supervisor's `Run.roots`
comment says "filled in by `main`" meaning `Run::main`. `register-task.ps1` and
`sql-backup.ps1` headers still say "unproven until run on Windows / a SQL host", which the
Windows workflow now runs. The `hodd-verify` README says scratch lives under `target/verify`
(it is `target/<profile>/fixtures`) and asks for Python 3.11 without the verifier ever
running the generator's `preflight`. AGENTS.md says `brokkr test` always passes `--release`,
while `brokkr.toml` sets `[test] debug = true`. (repocore, pipeline, storage, supervisor,
tooling)

**Rec:** fix all; they are read as contract. AGENTS.md is the stale side of the last one
(the owner set `debug = true` this session). For the script headers, the CI runs used the
`-LogDirectory` wrapper (HYG-055), so reword to what was proven rather than dropping the
caveat.

## HYG-055 - CI registers a different task action from production

`register-task.ps1 -LogDirectory` replaces the action with a pwsh wrapper that runs
`Start-Process hodd.exe -Wait` with redirection. CI uses it, so the shipped action
(`hodd.exe` directly) is the one never registered and run. Whether Task Scheduler's
`ExecutionTimeLimit` termination reaches `hodd.exe` through the wrapper's separate process
tree is unproven; if it does not, the next run finds the lock held (exit 11) until the orphan
finishes. The wrapper's log files are fixed names truncated each run. `register-task.ps1`
registers the task before the event source, so a refusal at source creation leaves a
half-configured host. Proposed: a CI case registering the production action; register the
event source first. (supervisor, tooling)

**Rec:** add the production-action case to the workflow; once the per-run log file exists
(HYG-016) the wrapper can go entirely.

## HYG-056 - Storage read, range and directory policies written per backend

`LocalBackend::read_full_at_most`, `Cache::read_full_at_most` and the REST client each
implement "check metadata length, `take(limit + 1)`, check again", differently.
`read_partial` is the same sequence twice. Directory creation differs between local
`write_file` (`create_dir`, never the root), cache (`create_dir_all`) and local `create`.
Idempotent duplicate writes read the whole existing file back to compare, in `local.rs`
`check_existing_file` and in REST `check_existing`, with different buffer sizes.
`has_entry_named` reads the entire shard directory on every pack write into an existing shard.
Proposed: `read_at_most`, a range helper and one directory rule in `backend.rs`; measure the
shard scan with the backup bench. (storage)

## HYG-057 - Nodes and dry run degrade silently

`node.rs` `name_bytes` falls back to escaped bytes when unescaping fails and Windows `name()`
returns the stored name when WTF-8 decoding fails, so a damaged name sorts and restores under
its escaped spelling with nothing logged; `NodeErrorKind` carries a cloned `Chars` iterator of
the name. `DryRunBackend::hash_write_full` returns `Id::default()`, and the worker must know to
guard the snapshot id with `!job.dry_run`; returning the real hash would remove the case.
`ConfigFile::extra_verify()` defaults to true and nothing sets it, so every blob is
decrypted and decompressed again after writing, undocumented in hodd's README.
`AtomicFile::commit` relies on ownership flow for the documented "remove before syncing the
directory" order. (storage)

## HYG-058 - Source walker events recorded once, inconsistently or not at all

Directories pruned by `if-present` or a glob and files dropped by `larger-than` leave no
count or sample (an `if-present` marker can silently drop a department's data). `if_present`
names are never validated (empty, separators) and non-UTF-8 entries are skipped by the marker
check without saying so; `larger_than = 0` excludes every non-empty file. Of three
timestamp-loss paths only one is reported (negative creation times and unconvertible
FILETIMEs are dropped silently). Walk-note headlines live in `worker.rs` and details in
`source.rs`, and have diverged: "volume mount folders not read" is also raised for recall-vetoed
junctions, blocked junctions below a mount and unresolvable paths. The `FilesNotToBackup`
origin label is spelled in three places. `escape_glob` and `fntb::escape` are two escape
policies meeting in one compile. Entry errors name the original path but not the read path
(shadow or live). Glob errors show the normalised pattern without its origin or position, and
the supervisor compiles the set N+3 times to find bad FNTB entries because `compile` stops at
the first. Duplicate tree node names abort the whole backup, unlike every other per-entry
source problem. Proposed: counts and samples for exclusion effects; validate `if_present`;
one timestamp helper; headlines next to details or split kinds; an `Origin` enum; one escape
with a parameter; `io_error(original, read, ..)`; `compile` returning every bad pattern;
per-directory refusal for duplicate names. (source, pipeline, supervisor)

**Rec:** fix the exclusion-effect counts first; silently excluded data is the failure an
operator would least expect from a backup tool.

## HYG-059 - Small one-offs

- `ByteSize::kib`/`mib` are `const fn` with unchecked multiplication; `ByteSize`'s `Display`
  indexes a hand-maintained array (repocore).
- `PackSizer::add_size` panics on overflow in debug; `saturating_add` would match the rest
  (pipeline).
- `pipeline::ordered_map` asserts `workers > 0`, held by arithmetic in `for_cores`;
  `NonZeroUsize` would hold it by type (pipeline).
- `Parent` uses `InvalidInput` for an entry with no parent directory, only reachable for a
  non-directory root hodd-source cannot emit (pipeline).
- `Repository::open_with_read_warnings` decrypts the config twice (repocore).
- `KeyFile::generate` writes no `created`, so restic's `key list` shows none (repocore).
- `SnapshotFile`'s `PartialEq` and `Ord` compare only `time` (upstream, documented) (repocore).
- `config_framing` runs twice per open (repocore).
- Duplicate `POLY` test constant; scrypt test parameters spelled twice (repocore).
- The archiver and tree archiver tests hand-build pack paths, each needing a textlint
  exception (pipeline).
- `Wake::notify` treats any non-`EINTR` write error as "already pending" (supervisor).
- `files_not_to_backup` reallocates its 16 MiB-capable buffers per value (supervisor).
- `HookCommand::new` re-checks an empty program with different wording (operator).
- `RawConfig.version` decodes the version a second time; `Config.version` can only be 1
  (operator).
- `report::vss_release` maps `Cutoff::RunDeadline` to the cleanup timeout's seconds (operator).
- `rest::write_bytes` copies the whole `BytesList` into one `Vec` per POST (operator).
- `Dir(Arc<DirInner { handle }>)`, `sys::Names`, `pub mod` used as test visibility,
  `Kind::MetadataOnly("unknown file type")` on Unix, textlint `except` entries keyed to exact
  source lines (source).
- `ScriptedBackend::with_call_count` asserts at most, never exactly (storage).
- `tools/notes_drop.py` uses locale encoding and its section regex would cut at a `## ` inside
  a fenced block (tooling).
- The workflow pins actions by tag and takes the image's Rust toolchain (no
  `rust-toolchain.toml`) (tooling).
- `bench/pipeline.rs` hard-codes the bench source root twice; `bench/edges.rs`'s global state
  makes `run_pipeline` single-use and its `Ticket` subtractions are unchecked (tooling).
