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

## HYG-011 - Exit codes are restated and the classification differs per command

Residue: run the updated lifecycle, server smoke and E2E scripts on Windows. The lifecycle
assertions now read the named `exit_codes` from `check-config --json`. Each scheduler script
names the Windows task results locally so `ps/` can still ship on its own.
(supervisor, operator, tooling)

## HYG-013 - Diagnostic caps and samplers are chosen per site, and some are uncapped

`Diagnostics::MAX_WARNINGS` 50, `worker::MAX_FILE_ERRORS` 20, `worker::MAX_NOTE_SAMPLES` 5
(walk notes and changed files, one `NoteGroup::record`), `journal::WARNING_SAMPLE` 20, `ECHO`
200. `Diagnostics.errors` is uncapped, and `run_worker` pushes one error per missing
artifact, with the artifact count from hook manifests (also uncapped). `ErrorSample`,
`Diagnostics::warn` and `Msg::Warning` cap counts but not message length (a 32 KiB path or a
hostile manifest path is stored whole in status and the event log). The worker result scales
with artifact count and `FRAME_MAX` (32 MiB) discards a larger line, so the run degrades to
"no report" with nothing saying why. `render_warning` joins up to five full paths on one line.
Proposed: one `status::limits`; cap message lengths; derive the manifest cap from `FRAME_MAX`. (supervisor, operator, source)

## HYG-208 - Log delivery is synchronous on the backup's path

Every log call writes stderr and the run log inline. The worker's stderr is a pipe the
supervisor's relay thread drains, writing each line synchronously to its own stderr and then
the run log; a stalled sink stops the relay, the pipe fills, and the worker blocks inside a
`log::warn!` mid-archive. The supervisor's own logger blocks the same way, including while it
drains worker stdout. The relay's bounded tail after worker exit does not cover this. Per-entry
walk notes and per-file errors are now each logged, so a tree where every entry lacks a
readable security descriptor sends one line per entry through this path, where status keeps
only a count and samples. Proposed: a bounded nonblocking handoff on both sides of the pipe
(bounded in records and bytes), drop counts reported where delivery succeeds, counts and
samples for status kept regardless; a regression with a blocked sink while supervision still
reaches its deadline. (supervisor, operator)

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

The 2026-12-13 design hunt adds, from two scopes. `repo::RepoLocation { Rest(Url), Local(PathBuf)
}` and `repo::BackendOptions { Rest(RestOptions), Local(LocalOptions) }` are separate types, so
every use (`backends_with_read_warnings`, `probe`) matches the pair and carries a "repository
options do not match the repository backend" arm reachable only through a bug or a hand-crafted
worker job. Callers in `commands::snapshots` and `supervisor::main` pass `cfg.repository.url`
while `probe` and `init` use `cfg.repository_location`. The worker job sends `repository-url` (a
string) and `repository_options` separately, and the worker re-parses. REST URL validation is
split over three parses (`RepoLocation::parse` checks the scheme; `rest::normalise` checks it
again and adds the host check and trailing slash; `Endpoint::new` strips query and fragment and
moves userinfo into Basic Auth), so a URL can pass config load and fail at the first open.
Userinfo credentials live in a plain `String` logged nowhere today, guarded only by
`RepoLocation`'s custom `Debug`. `RepositoryConfig<O>` is generic only so the raw and validated
forms can share a struct, and the validated `Config.repository` then has `url` and `options` that
disagree with `repository_location` in type. Proposed: `enum Repo { Rest(RestTarget),
Local(PathBuf) }`, where `RestTarget` holds the normalised base URL, the extracted
`Authorization` (secret, zeroised, redacted `Debug`) and `RestOptions`, built once in config with
the whole REST validation and serialized as such into the worker job; `repo::open`, `probe` and
`backends` take `&Repo`; `redact` disappears because the target has no userinfo; separate raw and
validated config types. Reach: `repo.rs`, `rest.rs` (`normalise`/`Endpoint` move into the
constructor), `config.rs`, `protocol.rs`, the worker and supervisor call sites.
(binary-reporting, binary-control)

## HYG-027 - Repository ids in operator messages are the eight-character short form

`Id`'s `Display` writes the first 8 hex characters. Damage and read errors (`check_id`,
`check_at_most`, `check_range`, cache errors, `RecoveredRead`, every `decrypt.rs` error),
`init`'s "key ... published" and "repository ... created", "using parent", and the cache
eviction warning interpolate `{id}`; the less urgent `existing_file_conflict` and `parse_file`
use `to_hex()`, and `format_passed_over_keys` documents that full ids are needed to act.
Proposed: make `Display` the full hex with an explicit `.short()`. (storage, repocore)

**Rec:** fix; an operator resolving damage with stock restic needs the full id.

## HYG-029 - Cache and recovery events use two channels inconsistently

`report_cache_write_failure` logs and sends `CacheWriteFailed`; eviction failures in
`list_with_size`, `remove`, `to_indexed_ids`, the "not caching, id mismatch" event and
`remove_stale_in_root` only `warn!`; `CacheInitFailed` goes through the sink with a message,
`CacheWriteFailed` and `RestRetry` without one ("details are in the log").
`remove_not_in_list` aggregates `CacheRemovalErrors` only for the caller to flatten into one
line. The `backup-write-warnings` textlint covers `archiver/`, `blob/`, `indexer.rs`
and `diagnostics.rs` but not `backend/` or `repository.rs`, and the pipeline's significant parent
failures (could not load parent tree, marked copy, no subtree, unrepaired tree ids) took
`debug!` as the escape from it. Proposed: one rule (every sink variant carries its message
and producers never `warn!`, or the sink only counts); extend the rule's paths; a rule that
`debug!` in those files does not take `display_log()`. (storage, repocore, pipeline)

## HYG-035 - Upstream surface in hodd-repo that nothing uses

The mechanical answer an earlier hunt gave still applies: hodd-repo and hodd-source export
far more `pub` surface than hodd uses, so rustc's `dead_code` cannot see any of it; making
each crate's API `pub(crate)` wherever hodd does not import it lets the lint report the
rest. Found this time: `ConfigOptions` (none of its 12 setters has a production writer;
production only passes the default), `SnapshotOptions` fields `label`, `description`, `time`,
`delete_never`, `delete_after` and `SnapshotFile::must_delete`, `must_keep`, `remove_tags`,
`get_parents`, `RusticTime::parse`/`parse_utc`, `StringList::matches` (stale doc mentions
`merge` and `clap` features), `ParentOptions::ignore_ctime`/`ignore_inode` (never true in production),
`skip_if_unchanged` (one test), four archive entry points for one operation,
`repofile::MasterKey::new()`,
`Repository::get_tree` ("future restore"), `ErrorKind::ExternalCommand`/`Other`, the stale
`P` type parameter in docs and `TODO` markers; `RepositoryBackends` (a one-field wrapper
whose comment wrongly calls it test-only), `DryRunBackend`'s pass-through `dry_run: false`
arm, `Cache`'s wide `pub` surface, `ALL_FILE_TYPES` (holds four of five), `very_file`/
`very_data` typos; `GlobalIndex::only_full_trees` (no caller; the collector parameter is
always `new()`), `#[allow(missing_debug_implementations)]` on a type deriving `Debug`,
`TreeStackEmptyError` (public only to be discarded). `randomness.rs` holds test helpers with
an `eprintln!`. Proposed: delete or make
`pub(crate)`; test-only constructors where tests need them. (repocore, storage, pipeline)

**Rec:** delete. No deployments, no compatibility; `Repository::get_tree` waits on the restore
decision in `todo.md`, everything else can go now.

The 2026-12-13 design hunt adds, from two scopes. Storage: `RusticTime::parse`, the
snapshot-option setters and similar parsing helpers in `repofile.rs` serve the removed
snapshot-selection syntax and are worth an unused-code sweep. Pipeline: `ParentOptions` says
itself that `skip_if_unchanged`, `ignore_ctime` and `ignore_inode` are "deliberately retained
because tests exercise distinct behaviors"; the worker never sets them, yet they thread through
`BackupOptions`, `backup.rs`, `Parent::new` and `is_parent`, and `skip_if_unchanged` produces the
snapshot-with-null-id case callers must know about. If hodd's policy is fixed, the options should
be fixed and the tests should test that policy; an option no product path sets is an untested
product path waiting to happen (the null-id snapshot returned as success is exactly that).
`BackupOptions` then collapses to `dry_run`, which is itself a backend wrapper (`DryRunBackend`)
threaded as the `BE` type through every packer and could be a flag on the final write stage.
(repo-storage, repo-pipeline)

The 2026-12-13 verification hunt adds: nothing in `crates/hodd` sets `skip_if_unchanged`,
`ignore_ctime` or `ignore_inode` (`worker.rs` uses `BackupOptions::default().dry_run(..)`), yet
`parent.rs::is_parent_compares_inodes_unless_ignored` and `is_parent_compares_ctime_unless_ignored`
spend half their cases on the `true` branch, and
`archiver.rs::a_parent_whose_root_cannot_be_read_is_not_the_parent` sets `skip_if_unchanged =
true`, so its central assertion ("saved, not skipped") is about a mode production never runs; the
part that matters to hodd (the unreadable parent root is not recorded as `parent`, the root is
rewritten) would hold without the flag. Proposed: delete the three options and the skip branch in
the archiver, and reduce the tests to the production configuration. (repo-pipeline)

## HYG-043 - Growth bounded only by the input

`BasicPacker::ids` (one id per new blob for the whole backup), `TreeArchiver::skipped`,
`LiveReadFailures` marked bytes. `Journal::compact` keeps every unresolved run, so an
unreachable repository for weeks grows the journal and `status.unresolved_runs`, which is not
truncated before the event log and eventually tips it into the overflow notice.
Uncapped reads of administrator-provisioned files are ruled correct (hodd bounds what the
repository server sends, not local files or stdin); `config.rs` and `password.rs` say so at
the read, while `hooks.rs` `read_manifest` and `journal.rs` `latest` still owe the same comment.
`SnapshotFile::list_all` retains every parsed snapshot and decodes several at once outside the
index decode budget (each read is bounded by its listed size and the snapshot stored-size
ceiling), and `SnapshotListing.unreadable` holds an error with a
backtrace per bad file. `find_key` tries every key file, each costing up to a second of
scrypt, so thousands of well-formed foreign keys turn an open into hours. Exclude patterns
multiply by profile count on a terminal server, deduplicated with O(n^2) `contains`.
VSS-supplied counts size `Vec::with_capacity` directly. Cache directories per repository id grow
forever; `TestDir` leaves directories when a process is killed; `server-smoke.ps1` leaves a
`ProgramData\hodd-smoke-<guid>` per run with DPAPI copies of the test password;
`fetch-interop-bins.sh` keeps every old asset. Proposed per item: caps with a counted
overflow, `take(limit)` reads, a key-file or scrypt-work cap per open, `count.min(..)`
capacities, smoke cleanup on success. The walker's frame listings and the local repository's
leftover temporaries, once listed here, are in `bugs-defect.md`.
(pipeline, operator, repocore, source, vss, storage, tooling)

The 2026-12-13 verification hunt adds: the verifier's `supervise` creates the `TestDir` in the
parent and kills the child on watchdog timeout, and cleanup still happens because the parent owns
the drop; but a panicking parent, or a `brokkr` kill of the parent, leaves
`data/test-scratch/<pid>-N` behind with no sweep of stale entries. Minor. (repo-verify)

## HYG-048 - The PowerShell scripts have no shared module and no lint

`ps/smoke-compare.ps1` is the only shared code. Each script has its own case runner, PASS and
FAIL format and native-call wrapper with different `$LASTEXITCODE` and stream handling; e2e
dot-sources the compare module twice. The restic path mapping (`C:\x` to `/C/x`) is written
five times (smoke uses `--iinclude`, sql `--include`, none handles UNC or verbatim), and the
scheduled-task run-and-poll loop twice with its comment copied word for word and unrelated
timeouts. Generators hand-write config TOML (e2e renders its base config and both variants from one
function, lifecycle its own; the smoke derives through `hodd derive-test-config`), and SQL
appends its hook table by `Add-Content`, checked afterwards through `check-config --json`. The interop pins file is parsed by three
parsers with different rules (shell, PowerShell and `hodd_test_fixture::interop`), each
restating asset names, and release verification exists twice (shell with `gh`, PowerShell
unauthenticated). The SQL Chocolatey pin lives inline in `windows-sql.ps1`, outside the pins
file. Operator text is scraped as an interface: the debug
line `worker: running job for run` (also in `e2e.rs`), `using no cache`, and `verify.rs`
matching `"has no parent directory"`. The empty-repository fixture's password lives only in
`backup-v1.py`, and the Python generator restates the repository layout outside the textlint
rule that exists for it. Bench vocabulary (scenarios, the `cycles` bound, `small-v1`'s file
limit, verify `CASES` against `run_case` arms) is spelled in TOML, Lua and Rust; `nested-v1.json`
equals `pipeline-v1.json` apart from its name, the nesting being decided by matching the
recipe string. Textlint covers `scripts/` and `ps/` only with two tripwires (spelled state
names, config text patched by `-Raw).Replace(`), and nothing parses or lints the PowerShell, so a
syntax error in `register-task.ps1` or `sql-backup.ps1` surfaces only in a dispatched Windows
run. Proposed: one `ps/hodd-test.psm1` (case runner, native invocation, task polling, path
mapping, status reading, the `check-config --json` helper now in `scripts/hodd-facts.ps1` that
`ps/server-smoke.ps1` still copies); a strict pins grammar plus the SQL pin in the file; a
`pwsh` parse step and PSScriptAnalyzer in `brokkr check`, `actionlint` on the workflow, and
textlint `paths` extended to `hooks/` and `benches/**/*.py`; `nested` in the
fixture JSON; the fixture password in its JSON. (tooling)

**Rec:** the parse and lint step first (a pinned `actionlint` is already in `interop-bin/`, and
`pwsh` is available here); the shared module next.

The 2026-12-13 design hunt adds, from two scopes. Windows-scripts: `windows-e2e.ps1` dot-sources
`windows-sql.ps1` and `windows-cache.ps1`, which read and write `$url`, `$password`, `$source`,
`$state`, `$root`, `$config`, `$backup`, `$restic`, `$repoRoot`, `$script:hoddInvocation` and the
`Test-Case`/`Invoke-Hodd` helpers implicitly; `windows-cache.ps1` reconstructs a stderr filename
from `$script:hoddInvocation` and the `Invoke-LoggedHodd` naming format; `windows-sql.ps1` sets
`RESTIC_PASSWORD` in the process environment; test order is load-bearing (cache cases need
`$backup` from an earlier case, restore cases need `$restoredSource`). No file states its inputs,
a rename in one breaks another silently (a `$null` under non-strict mode, since these scripts do
not `Set-StrictMode`), and a failed case cascades into "No X" failures later. Proposed: a module
(`scripts/HoddTest.psm1`) holding `Test-Case`, `Invoke-LoggedHodd` (returning the log paths
instead of making callers recompute them), `Get-ReleaseTool`, `ConvertTo-ResticPath` and config
writing, with the SQL and cache suites as functions taking an explicit context object (`url`,
`exe`, `root`, `state`, `config`, `snapshot`), `Set-StrictMode -Version 3` as the shipped scripts
already do, and `smoke-compare.ps1` folded in. `windows-cache.ps1` and the junction case in
`windows-e2e.ps1` derive configs by `String.Replace` on exact literals such as `"paths =
['$source']"` and `"'repo-password.dpapi'"`, so a formatting change makes the replace a no-op and
the test runs against the wrong state directory. The interop pins: the two fetchers (Linux
`fetch-interop-bins.sh` with `gh release download` and an awk checksum match, Windows
`Get-ReleaseTool` with `Invoke-WebRequest` and a regex match, the `.env` read by
`ConvertFrom-StringData`) are the same function written twice, and the env file format is
constrained by being both POSIX-sourced and `ConvertFrom-StringData`-parsed (no quotes, no
comments after values), which nothing states; the hunter would leave it but state the constraint
in the file's header, or have the Windows job use `gh`. Repo-verify: verify's `run_case` decides
sizes by matching case-name strings in three separate `if`/`matches!` blocks (file count, pack
size, compression) after already mapping the name to `Fault`, so a case added to `CASES` but not
to the `match` fails only at run time; a `Case` struct table (name, fault, count, pack KiB,
compression, extra checks) would make `CASES` and the dispatch one thing. The bench scenario names
are written three times (`benches.toml` `choices`, `Scenario::parse`, `bench-contracts.lua`), and
the fixture `recipe` is dispatched in Rust (`"pipeline-v1" => false, "nested-v1" => true`), so a
new fixture JSON needs a code change; the layout should be a field of the fixture.
(windows-scripts, repo-verify)

The 2026-12-13 verification hunt adds: `windows-e2e.ps1` and `server-smoke.ps1` each carry their
own copy of the SYSTEM scheduled-task polling loop, with the same `0x41301`/`0x41303` workaround
and slightly different timeouts; a shared helper next to `smoke-compare.ps1` would keep them from
drifting. (windows-scripts)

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

## HYG-059 - Small one-offs

- `ByteSize::kib`/`mib` are `const fn` with unchecked multiplication; `ByteSize`'s `Display`
  indexes a hand-maintained array (repocore).
- `pipeline::ordered_map` asserts `workers > 0`, held by arithmetic in `for_cores`;
  `NonZeroUsize` would hold it by type (pipeline).
- `Parent` uses `InvalidInput` for an entry with no parent directory, only reachable for a
  non-directory root hodd-source cannot emit (pipeline).
- `Repository::open_with_read_warnings` decrypts the config twice (repocore).
- `KeyFile::generate` writes no `created`, so restic's `key list` shows none (repocore).
- `SnapshotFile`'s `PartialEq` and `Ord` compare only `time` (upstream, documented) (repocore).
- `config_framing` runs twice per open (repocore).
- Duplicate `POLY` test constant (repocore).
- The archiver and tree archiver tests hand-build pack paths, each needing a textlint
  exception (pipeline).
- `Wake::notify` treats any non-`EINTR` write error as "already pending" (supervisor).
- `files_not_to_backup` reallocates its 16 MiB-capable buffers per value (supervisor).
- `HookCommand::new` re-checks an empty program with different wording (operator).
- `RawConfig.version` decodes the version a second time; `Config.version` can only be 1
  (operator).
- `rest::write_bytes` copies the whole `BytesList` into one `Vec` per POST (operator).
- `Dir(Arc<DirInner { handle }>)`, `sys::Names`, `pub mod` used as test visibility,
  `Kind::MetadataOnly("unknown file type")` on Unix, textlint `except` entries keyed to exact
  source lines (source).
- `ScriptedBackend::with_call_count` asserts at most, never exactly (storage).
- `tools/notes_drop.py` uses locale encoding and its section regex would cut at a `## ` inside
  a fenced block (tooling).
- The workflow pins actions by tag and takes the image's Rust toolchain (no
  `rust-toolchain.toml`) (tooling).
- `bench/pipeline.rs` hard-codes the bench source root twice; `bench/edges.rs`'s ticket
  subtractions are unchecked (tooling).

The 2026-12-13 design hunt adds: `KeyFile::generate` writes `username: None` as well as `created:
None`, where restic fills both in; harmless, but a choice worth making deliberately
(repo-storage). `Config.version` is stored and never needed after the version gate
(binary-control).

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

## HYG-017 - Worker-side log severity and a deaf supervisor

Supervisor controlled stops now log at error level, matching status. In the worker, per-file
errors still log at warn while status counts them as errors, and a worker whose protocol write to
the supervisor failed keeps archiving with every later report dropped; stopping it needs an
archive-aware cancel from the worker side. (supervisor, operator)

## HYG-025 - A malformed last_success time still fails status

`status`, `snapshots` and `password set` now load only the config fields they use. `LastSuccess.time`
is still a string, so a malformed value makes `status --max-age` exit 1 rather than being refused
when the status is written; typing it removes that path. (operator, binary-reporting)

## HYG-009 - The VSS close poll remains

The platform and REST 100 ms poll fallbacks are gone (one named `CHILD_EXIT_POLL` for Linux
without pidfd, a broadcast `RETRY_WAKE` for REST backoff). `vss.rs` keeps `CLOSE_POLL` for the
create and release waits, because both library waits use `recv_timeout` and the platform wake
cannot interrupt them. Removing it needs VSS completion readiness waited on together with console
close, or close-aware cancellation in the library wait APIs, keeping the deadline tie behaviour.
(supervisor)

## HYG-042 - Two stacks still share the walk's nesting markers

Parent now looks nodes up by name, so parent matching no longer depends on source sibling order.
What remains: `Parent`'s frame stack and the tree archiver's stack still consume the same
directory markers on opposite sides of the file readers, relying on the ordered map and file
processing passing both markers through, with separate underflow messages; and hodd-source's
queued directory handles are bounded by a hodd-repo read-ahead it does not name. One shared frame
identity, or tree assembly before the readers, would make it one owner; both change the pipeline
handoff. (pipeline, source)

## HYG-020 - Two spellings still shared across types

Status enums now declare serde and `Display` spellings together in one macro. Two pairs remain:
status `Commit` and journal `State` each declare `committed`, `not` and `unknown` (a test checks
they agree; one settled-state type that also models `Started` would make it one owner), and the
hook phase is spelled both on `HookWhen` in `config.rs` and in the `config_json.rs` static-string
contract. (operator, vss, source)

## HYG-006 - The pipeline memory budget is unmeasured

`parallelism/budget.rs` now owns the in-flight memory equation and a test against a stated
ceiling. It is workload-specific (serialized trees have no size ceiling, and a cap would refuse
backups stock restic accepts) and has not been checked against measured peaks: a bench that
stalls the ordered head and the pack writers and records payload bytes per stage, pack bytes in
assembly, queue and write, retained skipped-tree bytes, pending index entries and peak RSS would
validate it. The packer and index five-minute age checks are admission-driven, so idle time and
slow I/O can push index publication past ten minutes. (pipeline, tooling)

## HYG-012 - The worker gate cannot tell a same-version rebuild

The worker now greets with the package version before reading stdin, and the supervisor checks it
before sending any job bytes, so a mismatched child never receives the master key. What it cannot
catch is the skew the entry was about: a binary replaced at `current_exe()`'s path between the
supervisor's start and the worker spawn, usually a rebuild of the same version. Ruled out: any
rustc wrapping in hodd.

The mechanism to use is brokkr's `[cargo_env]` (`brokkr man config cargo_env`): a project script
computes a content-exact source identity per cargo invocation, brokkr sets it on cargo, and a
`crates/hodd` build script embeds it with `cargo::rerun-if-env-changed`, so hodd recompiles only
when the identity changes. Equal identities mean the same source, so a same-source rebuild passes
harmlessly and any source change is refused. A plain `cargo` (rust-analyzer, or CI's Windows
`cargo build` unless it goes through brokkr) never sets the variable, so the build script must
treat it as absent and the gate falls back to the package version there; whether CI's Windows
build should go through brokkr to get the identity is part of the work. Lessons from mogwai, which
did the same (bz mogwai#18): read the identity only at the executable entry point, with a
textlint guard keeping it out of the libraries, so a changed identity recompiles the binary and
not every consumer; and give the `[cargo_env]` entry an `if_exists` on its script, so `--commit`
builds of older commits see it absent instead of failing. A `[cargo_env]` name may
not start with `CARGO`, `RUST`, `BROKKR_`, `LD_`, and a cargo config `[env]` entry for the same
name is refused. (supervisor)
