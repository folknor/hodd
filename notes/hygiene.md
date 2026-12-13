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

The 2026-12-13 design hunt adds: `lock::RunLock` carries the canonical state directory and
`Journal::new(&mut lock)` uses it, while `cfg.state_dir`, `cfg.run_dir()`, `cfg.cache_dir()` and
`cfg.status_file` (defaulted from the uncanonicalized state directory) use the configured
spelling, so two spellings of the state directory are live in one run. Proposed: make the lock's
resolved path the only source for every state path, a `StateDir` type returned by `acquire`.
(binary-control)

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

The 2026-12-13 design hunt adds, from two scopes. Storage: `hodd_repo::durable` (`replace_file`,
`sync_dir`, `ReplaceError`) is used by the binary for `status.json`, the journal, the password file
and the run lock, each hand-rolling the temp file (`File::create_new`, write, sync,
`replace_file(&tmp, path)`, remove on error), while hodd-repo's `AtomicFile` in `backend.rs` does
the same better (random name, drop removes, by-handle Windows publish through `ReOpenFile`, so the
file published is the one written); so `durable.rs` has two Windows publish paths,
`win::replace_by_path` (reopens by name) and `win::publish` (by handle), and the binary's files get
the weaker one. `RunId` (UUID v4 run identifiers, a binary-protocol concept) lives in hodd-repo's
`randomness.rs` and is re-exported only for the binary, so hodd-repo is acting as the binary's
filesystem utility library. Proposed shape: a small workspace crate (for example `hodd-fs`)
owning `AtomicFile` (create, write, commit with replace or no-replace, drop removes), the
directory sync chain and the Windows write-through publish, used by hodd-repo's local backend and
cache and by the binary's status, journal and password writers; `RunId` moves to the binary or to
that crate. Reach: small to medium (`durable.rs`, `backend.rs` `AtomicFile`, `layout.rs`
`sync_dir`, four binary modules). Reporting: `status::write` and `Journal::replace` each sweep
leftovers by prefix plus a `RunId` parse, create with `create_new`, write and `sync_all`, call
`replace_file`, handle `NotPublished` versus `NotDurable`, and remove the temp on failure, and
differ in ways that look accidental (status logs listing errors, the journal swallows them with
`let Ok(..) else return` and `.flatten()`; status reports a failed temp removal, the journal
ignores it with `_ =`; status treats `NotDurable` as an error, the journal makes it configurable
via `need_durable`; status creates the directory, the journal assumes it exists). The test
`write_sweeps_only_its_own_leftover_temporaries` exists only because there are two prefixes. Each
crash-safety fix has to be made twice, and the journal already lags in diagnostics. Proposed
there: one `durable::publish(dir, target, bytes, Durability::{Required, BestEffort},
temp_prefix)` doing sweep, temp, sync and replace, with status adding its directory lock around
the call and the journal relying on the run lock, living in `hodd_repo::durable` beside
`replace_file` (or in the binary). (repo-storage, binary-reporting)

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

The 2026-12-13 design hunt adds: the read ceilings are one policy with five homes
(`MAX_STORED_CONFIG` and `MAX_BUFFERED_STREAM_FALLBACK` in `backend.rs`; `MAX_STORED_METADATA`,
`MAX_DECODED_FILE` and `stored_file_limit()` in `decrypt.rs`; `MAX_KEY_FILE_SIZE` in `keyfile.rs`;
the per-call `limit` passed to `get_snapshot`). `read_listed` and `MetadataBudget::read` both
apply `limit.min(stored_file_limit(..))`, and writes check the same table in `hash_write_full` and
`save_file`. A per-kind ceiling belongs on the file-kind type (`FileKind::max_stored()`), applied
once inside the vault's read and write (the storage-stack entry in `design.md`), with callers
passing only the tighter listing size. (repo-storage)

## HYG-006 - The pipeline's memory budget is spread over nine places

`parallelism.rs` claims to be the memory and NAS-load story, then defers ("Trees and pack
assembly have their own sizing"). The knobs: the stage widths (`parallelism.rs`),
`MAX_BACKUP_CHUNK` 64 MiB (`chunker.rs`), pack `MAX_COUNT` 10 000 and `MAX_AGE` 5 min and
`PackSizeLimit::MAX` 4076 MiB (`packer.rs`, read again by `configfile.rs` and restated in its
prose), the writer queue length `1` as a bare argument (its restatement in the bench report is
in `bugs-defect.md`), the `sync_channel(0)` handoffs,
`MAX_SKIPPED_TREE_BYTES` 64 MiB, index `MAX_COUNT` 50 000 and `MAX_AGE` 5 min (`indexer.rs`),
config pack and chunk defaults. The two `MAX_AGE`s are one decision split in two (their sum
is the work a crash can lose before an index lands); the two `MAX_COUNT`s share a name.
In-flight pack memory (one assembling, one queued, one writing per packer, with the target
size growing with the repository) is not stated next to the budget. `chunk_len_zeroes`
derives the zero-chunk length from the raw config while the chunker uses the validated
`ChunkerParams`. Proposed: one `pipeline::budget` module owning all of it, the memory
equation written once, a test computing worst-case in-flight bytes against a stated ceiling;
`chunk_len_zeroes` a `ChunkerParams` method.
(pipeline, tooling)

**Rec:** fix; the benches from this session can check the equation against measured peaks.

The 2026-12-13 design hunt adds: `Indexer` flushes by count or 5-minute age, checked only on
`add`; with `MAX_AGE` on both packer and indexer, a slow backup can leave written packs unindexed
for up to the pack age plus the index age, and those packs are invisible to restic if the process
dies (orphan packs, not corruption). The hunter calls it fine for the contract but worth knowing.
(repo-pipeline)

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

The 2026-12-13 design hunt adds, from the VSS scope. Release: `SnapshotSet` owns a worker thread
(needed for COM MTA confinement), and its `complete`/`abort` send a command and then `join()` the
worker, unbounded, although the library's own `Drop` says "Do not join: a join can hang in COM".
hodd's `vss::release` therefore spawns a second thread (`vss-release`) only to call the blocking
`complete`/`abort` so the supervisor can `recv_timeout` on it; that thread is why
`Release::SpawnFailed` exists, why the deadline is threaded into two places, and why
`Release::Unfinished` leaves a helper thread behind. Separately, `SnapshotSet::drop` means abort,
the wrong operation after a repository commit, so the supervisor `std::mem::forget`s the `Box<dyn
ShadowSet>` to keep the worker blocked on `recv` and the set alive until process exit; that works
only because leaking the `Sender` happens to keep the worker parked, nothing in either type says
so, and a refactor that wraps the set in an `Arc` or adds a `Drop` to `Real` would silently turn
"leave it alive" into "AbortBackup after commit". Proposed: `complete(deadline) ->
Result<Completion, Unfinished>` and `abort(deadline)`, sending the command plus a reply channel
and `recv_timeout`-ing on the reply, with the worker detached and never joined on the hot path,
and an explicit, documented `SnapshotSet::leave(self)` (keep the set until process exit, never
abort) instead of `mem::forget`; hodd's `release_until` then loses its helper thread,
`SpawnFailed` disappears, and the close-deadline poll loop becomes a loop over the reply channel.
Reach: `win/mod.rs`, `worker.rs`, hodd `vss.rs`, supervisor `release_vss`, the `ShadowSet` trait.
Time currencies: the supervisor computes `timeout = soft_deadline - now` and passes a `Duration`
into create; `vss-test` passes `Duration::MAX` as a sentinel (`with_default_timeout`) the library
`min`s against its 600 s default; the library rebuilds an `Instant`-based `Budget` inside the
worker after COM setup, so thread spawn and COM init are outside the budget; `complete` takes an
`Instant` and `Budget::until` converts back; hodd's release clamps a `Duration::MAX`-like timeout
to "a year from now". Two conventions for one concept, a sentinel, and a budget start that
silently excludes setup time; each conversion is where a "close deadline versus cap" bug hides.
Proposed: deadlines are `Instant` everywhere (`for_paths(roots, deadline, policy)`,
`complete(deadline)`), the library's default becomes `min(deadline, now + 600s)` computed at the
call before spawning, and per-phase limits are a constant fraction or the remaining time. Reach:
`types.rs`, `com.rs` `Budget`, hodd `vss.rs` `Options`. (vss)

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

The 2026-12-13 design hunt adds: `Exit::Fatal` covers both "error" and "monitoring check failed",
since `status --max-age` returns it for a stale backup, so monitoring cannot tell "status
unreadable" from "too old". On the interrupt mapping the two hunts read differently: this entry
says `always-after` hooks see `HODD_RESULT=failed` for an interrupt; the design hunt's control
hunter says `Exit::Interrupted -> Outcome::Failed` is never observed, because after hooks are
skipped on interrupt, so it is dead mapping that still reads like a contract. (binary-control)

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

The 2026-12-13 design hunt adds: `VERSION` and `RELEASE` must both match, but the worker is always
`current_exe()` of the same build, so `RELEASE` equality makes `VERSION` redundant, and neither
catches a same-version rebuild. Keep one gate, ideally a build id embedded at compile time.
(binary-control)

The 2026-12-13 verification hunt adds: `job_roundtrip_and_required_fields` and the `msg_*` tests
prove `deny_unknown_fields` and required fields, but nothing tests what the supervisor and worker
do when `protocol_version` or `release` mismatch, the scenario the fields exist for (an exe
replaced mid-run, per the README's "Upgrade" section). (binary-control)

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

The 2026-12-13 design hunt adds, from three scopes. VSS: on non-Windows `vss::system()` returns
`fake::FakeSpec::from_env()` (`HODD_FAKE_VSS`, `HODD_FAKE_VSS_SHADOW`, `HODD_FAKE_VSS_LOG`), so a
real Linux deployment can be told to read the first root from an arbitrary directory and append to
an arbitrary file while the run is labelled `vss: "used"`; on Linux the honest answer to `vss =
"required"` is "VSS unavailable", which the unset case already gives. Proposed: gate the fake
behind a cargo feature the e2e tests enable (or a hidden CLI flag only the harness passes), so the
default Linux provider is a constant "unavailable"; reach hodd `vss.rs` and the e2e build
configuration. Binary-control: `worker::fake_hang` (`HODD_FAKE_WORKER_HANG`/`_MARKER`) is active in
every non-Windows build, release included, and gated on Windows only by `windows-test-worker`.
These exist because the supervisor reads its collaborators from ambient state; with an injected
`Env` (the supervisor-phases entry in `design.md`) the e2e tests could build a supervisor with fake
providers and the production binary would carry no environment-triggered behaviour; if the e2e
tests must keep driving a real binary, put every fake behind one cargo feature on every platform.
Source: `ResolverSpec::Prefix` and `AnyResolver::Prefix` put a test fake into the production worker
protocol, and the "first non-Outside wins" composition for multiple prefixes lives in `worker.rs`
rather than with `PrefixResolver`; a `PrefixResolver` that takes the list itself (or a cfg-gated
test-only spec) keeps fake behaviour out of the production dispatch. hodd-source's `lib.rs` also
re-exports `PrefixResolver` as public API beside the production resolvers. (vss, binary-control,
source)

The 2026-12-13 verification hunt adds: Linux is a supported runtime per the README, and on a Linux
host `HODD_FAKE_VSS=ok hodd backup` with `vss = "required"` reports `vss: used`, a `"Fake Writer"`
and `vss_release: completed` in status.json and the journal, so a stray environment variable makes
a production run claim snapshot consistency it never had, and `HODD_FAKE_VSS_SHADOW` can redirect
the first root to another directory while the snapshot records the original path. The asymmetry
(seams gated on Windows, always on elsewhere) is why Windows needed a feature flag and a second
build for the lifecycle cases, so the two OSes test different binary shapes (the lifecycle-binary
entry in `verification.md`). Proposed: one mechanism on every OS, either a cargo feature only tests
enable (build the e2e binary with it, as the Windows lifecycle step already does) or a test-only
hidden flag the supervisor refuses unless built with it. The vss hunter separately proposes
replacing the fake's `Prefix` resolver with a real `ShadowMap` over stand-in directories, which
deletes the test-only protocol variant (filed in `verification.md`). (binary-control, vss)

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

The 2026-12-13 design hunt adds: `logging.rs` hard-codes a target filter holding `hodd_repo` at
warn unless debug is on, a fork-era remedy for rustic's chatty `info!`; since the fork is now
hodd's own code, demoting those log calls in hodd-repo would remove the special case. `logging.rs`
also uses the log level as process-global state to talk to the worker: `verbosity()` maps
`log::max_level()` back to a count, presumably to forward it; passing the parsed verbosity
explicitly would be clearer. (binary-reporting)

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

The 2026-12-13 design hunt adds: `server-smoke.ps1`'s `Get-TestProfile` splits the production TOML
by regex on table headers, refuses multiline strings and any table outside a hard-coded list, and
extracts `url` by regex; `New-BackupConfig` copies the `[backup]` body with `state-dir` and
`no-start-after` lines removed by regex, splices exclusion globs into the first `globs = [` in
`[exclude]`, and writes its own `[repository]`. `[repository]` keys other than `url` are dropped,
including `host`, so with the README's `host = "db"` the smoke DryRun and FullBackup snapshot under
a different host than production and do not exercise the production host resolution or parent
lineage they claim to mirror. A `globs` array spanning lines, or with a comment or formatting the
regex does not expect, gets the private paths spliced in wrongly or produces a second `globs` key.
Any config key renamed in Rust silently breaks the projection. The production-endpoint guard
compares hosts and paths only for `rest:http(s)` URLs. Proposed: hodd owns config derivation,
either per-run overrides on `backup` (`--repository-url`, `--password-file`, `--state-dir`,
`--status-file`, `--no-hooks`, `--extra-exclude`, `--ignore-window`) applied to the typed `Config`
after load, or `hodd config derive --repository-url ... --state-dir ... > smoke.toml`
round-tripping through the real parser and serializer; the smoke script never reads TOML, and the
endpoint guard compares normalized URLs in Rust for every backend type. Reach: `config.rs`,
`cli.rs`, `server-smoke.ps1`, `windows-cache.ps1`, `windows-e2e.ps1`. (windows-scripts)

## HYG-025 - Every subcommand needs a fully valid config

`status`, `snapshots` and `password set` call `Config::load`, which validates roots, compiles
excludes and resolves hooks. A config edit that breaks an exclude makes the monitoring check
`hodd status --max-age 24h` fail with exit 1, indistinguishable from stale. Proposed: a
lighter `Config::locate` for commands that need only the status path or repository and
password. Enforce: a test that `status` succeeds with an invalid `[exclude]`. (operator)

The 2026-12-13 design hunt adds: `commands::status` validates the whole configuration (URL
parse, backend options, hooks, excludes, reserved names) only to learn `status_file`. The
freshness policy (missing `last_success`, a future timestamp, the age comparison) is a block
inline in `commands.rs`; the missing-`last_success` branch returns exit 1 with no message while
the future-time branch logs one, and a `last_success.time` that fails to parse is an `anyhow`
error, exit 1 after the report has already printed. The freshness rule cannot be unit-tested
without a config file and the wall clock. Proposed: a pure `status::freshness(&Status, now, max)
-> Freshness { Fresh, Stale(age), Never, Future }` in `status.rs`, rendered by `report`, with each
non-fresh case logged; locate the status file with a minimal config read (only `[status]`) or a
`--status-file` path; typed timestamps remove the parse failure. The README says only "Details of
each run are in `status.json` and the Application event log" and does not state the `--max-age`
semantics, which the doc comment on `commands::status` defines precisely ("exit 1 if the status
file is unreadable or if `--max-age` is set and the last complete backup is missing, too old, or
dated in the future"); the code is right, and the README should carry that contract, since
monitoring integrators rely on it. (binary-reporting)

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

The 2026-12-13 design hunt adds: `Parallelism::get()` is a global `OnceLock` read deep inside
`Packer::new` and `Archiver::walk`, so tests cannot vary worker counts per backup; passing it in
would make stage-count tests possible without a process per configuration. The `parallelism.rs`
doc also documents `metadata_reads`, an index-loading concern, in the pipeline's parallelism
module. (repo-pipeline)

The 2026-12-13 verification hunt adds, from four scopes. Repo-pipeline: every archiver-level test
goes through `Parallelism::get()`, so window sizes in `assert_backup_stops`'s bound and which
stage ordering occurs depend on the machine, and the 1-core and 2-core configurations (the small
Windows servers hodd targets) are exercised only on such hosts; `Parallelism::for_cores` is unit
tested, but no archive test can pin it. Thread a `Parallelism` into `archive` (or a test override)
and run the pipeline tests at 1, 2 and 4 cores. Repo-storage: the `keyfile()` test helper
re-implements `KeyFile::generate` (salt, `Key::derive`, `seal_master_key`, the struct fields,
`kdf: "scrypt"`) only for cheap scrypt parameters, so every key-file test except the init tests
exercises the helper's output, not the writer's; a bug in `generate` (n computed wrong, a field
omitted, the `created` format) is seen by no keyfile.rs test, the init tests round-trip only
through hodd's own reader, and the restic cross-check is the interop test alone. `generate`
hard-codes `Params::new(17, 8, 1)`, so `init_key_write_failure_leaves_no_config_and_can_be_retried`,
`interrupted_init_resumes_with_the_published_key` (which also calls `key_file` directly) and
`init_then_open_with_the_password` each run one or two 128 MiB derivations, plus one for the
wrong-password attempt, markedly slow in a debug profile, and the same cost recurs in every hodd
e2e test that inits a repository (and, per the binary-control hunter, on every hodd invocation's
open). Proposed: a params argument or `cfg(test)` cost knob on `generate`, deleting the helper so
tests and production build key files with one function; one test keeps production parameters,
ideally by asserting n, r and p of the written file rather than paying for them.
Binary-reporting: `status.rs::write_waits_for_the_status_lock_and_then_fails` sleeps the full
`LOCK_WAIT` (5 s) on every run to prove a loop gives up; make the wait a parameter of an inner
function (or a `cfg(test)` constant) and test with 100 ms. VSS: the `release_*` tests in
`hodd/src/vss.rs` use real threads and 200 to 500 ms deadlines, every hang helper sleeps 30 s on a
leaked thread, and the assertions are loose (`< 5 s`); the "already expired run deadline" case
accepts `Completed` or `Unfinished`, proving only "does not hang and dispatches", weaker than the
comment's "still dispatches the release" (which the following deadline poll does check).
`release_until` already injects `close`; injecting the clock too would make them deterministic and
instant. Low priority. (repo-pipeline, repo-storage, binary-reporting, vss)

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

The 2026-12-13 design hunt adds: per-entry source errors (`Progress::error`) and size-changed
warnings (`Progress::file_size_changed`) are reported through the progress-bar trait, and hodd's
worker implementation (`worker.rs`) is where they become status warnings, so the one consumer uses
the progress type for its diagnostics and ignores the progress; the trait still carries
`set_length`, `set_title`, `is_hidden`, `ProgressBars`, `ProgressType`, `NoProgress` and
`HiddenProgress`, mostly rustic CLI furniture, and hodd has no progress bar. Proposed: a
`BackupEvents` sink trait (source error, file changed while read, maybe bytes processed) that the
worker implements, dropping the progress-bar abstraction from the pipeline (index loading's
`set_title` is the other user and can log). Reach: `progress.rs`, `archiver.rs`,
`file_archiver.rs`, `index.rs`, `repository.rs`, the hodd worker. (repo-pipeline)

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

The 2026-12-13 design hunt adds: the public `MasterKey`/`Mac` in `keyfile.rs` (with
`MasterKey::new`) shares a name with the binary's `protocol::MasterKey`; the repofile one only
needs to be a private wire struct. (repo-storage)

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

The 2026-12-13 design hunt adds: `ConfigFile` is validated, not parsed. It is the raw serde
struct with every tunable an `Option`, and the getters (`zstd()`, `chunker()`, `chunk_size()`,
`packsize()`, `extra_verify()`) re-derive the defaults on every call. `validate` builds
`ChunkerParams::from_config` and throws it away, and archive setup builds it again ("validated
once at archive setup"). `DecryptBackend::new` is fallible only because it calls `config.zstd()?`
again after `validate` passed. `ConfigOptions` mirrors every field with a `set_` prefix and
handles downgrades ("Downgrading config version is unsupported"), the shape of rustic's `config`
rewrite command, while hodd uses it once, at init, on a fresh config. `has_same_chunker` looks like
a remnant of rustic's `copy` command with no caller the hunter found. Proposed shape: keep
`ConfigFile` as the byte-faithful wire struct (including the unknown and compatibility fields such
as `append_only`, `is_hot` and the tolerate percents) and parse it once into a validated
`RepoConfig { version, id, compression: Option<Level>, chunker: ChunkerParams, pack sizing,
extra_verify }`; `open` and `init` produce `RepoConfig`, and the codec, chunker and packer take its
typed fields; `ConfigOptions` becomes an init builder producing a `ConfigFile` that must pass the
same parse, so "the one rule" is enforced by construction and `validate` cannot drift from
`ConfigOptions`. Reach: medium (`configfile.rs`, `config.rs`, `decrypt.rs`, the chunker and packer
construction sites, `repository.rs`). The compression-level defect is in `bugs.md`. (repo-storage)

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

The 2026-12-13 design hunt adds, from two scopes. Binary-control lists the same leftovers (the
`repository-url` rename "so legacy workers reject the job", `#[serde(default)]` on
`ArtifactCheck.problem` and `Summary.unrepaired_trees` "where older reports can omit the field",
and `hooks.rs`'s "Keep the log path in the existing diagnostic string for status v1") as
contradicting the no-compatibility invariant; they should go, together with the status reading
that needs them. Windows-scripts: `HookStatus.error` embeds the log path in a free string, and a
`log` field would be cleaner since nothing needs the v1 shape; the hook manifest's `kind` and
`db` are part of what the hook promises but hodd discards them, so they never reach `status.json`,
a missing artifact is reported by path only, and the per-database outcome the hook knows is lost.
Either the fields mean something (carry `kind`/`db`, or a free-form `label`, through to
`ArtifactCheck` and `status.json`) or the hook should not emit them; set `deny_unknown_fields` on
the manifest so the contract is explicit. (binary-control, windows-scripts)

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

The 2026-12-13 design hunt adds: the knobs reach all the way through, into
`BlockReason::{MountPolicy, VolumeSkipped, VolumeUnsupported}` in the serialized map,
`PlannedVolume::skip_reason`, `Plan::skipped`, `SnapshotSet::skipped`, the `NothingToSnapshot`
error (reachable only under `Skip`), the `skip_reason` field on every `VolumeEntry`, and the
`device.is_none()` branches in `resolve`; roughly a third of the planner and resolver branches
serve configurations that cannot occur in production, and being tested on Linux makes them look
load-bearing while they widen the serialized contract, the error enum and the status vocabulary. A
skipped volume, in a tool whose contract is everything under the roots, is a policy decision to
make deliberately in config if ever. If deleted: `VolumeEntry.device` becomes non-optional for
every volume in the map except blocked-edge children (which need not be in the map at all),
`BlockReason` shrinks to `MountChanged`, `Plan::skipped`, `SnapshotSet::skipped` and
`NothingToSnapshot` go, `ComSecurity` collapses to the one-time call (hodd is the host), and
`retries` and `phase_timeout` become constants; otherwise expose `vss-mounts` /
`vss-unsupported-volumes` in config and document them. Reach: `types.rs`, `plan.rs`, `path.rs`,
`requester.rs`, hodd `vss.rs`, and a simpler wire form for the map. (vss)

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

The 2026-12-13 design hunt adds: `crates/hodd/src/bin/hodd-bench.rs` is 23 lines calling only
`hodd_repo::bench::run_pipeline`; it sits in hodd because brokkr's bench definition needs a binary
target and hodd already forwards a `bench-harness` feature. Building it compiles and links the
whole hodd dependency graph (CLI, Windows bindings on Windows, REST client), and it forces
`run_pipeline` and its JSON report to be public library API. Proposed: a `[[bin]]`/`[[example]]` of
hodd-repo (requiring the bench feature until the instrumentation seam removes it) or a
`tools/hodd-bench` crate; with an observer seam, the binary owns the synthetic source, sink and
JSON report and the library exposes only the observer trait. The CLI-bench half
(`HODD_BENCH_WORKER_REPORT` in `worker.rs`, global source counters enabled by env var) is in the
right crate but has the same global-state shape, and its counters (`file_opens`, `chunks`,
`chunk_bytes`) are close to what `SnapshotSummary` already counts (`total_files_processed`,
`total_bytes_processed`), while the Python `summarize` recomputes expected opens itself; the
hunter asks whether file opens belong in the summary or diagnostics permanently, which would
remove that feature path. (repo-verify)

The 2026-12-13 verification hunt adds: building the pipeline bench builds the `hodd` binary crate
with `bench-harness`, and the `hodd` crate carries a `required-features` bin entry for it; moving
it next to `hodd-verify` under `tools/` would make the dependency direction honest. (repo-verify)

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

## HYG-040 - The worker inherits the whole environment while hooks get an allowlist

Unix `Command` inherits by default, and Windows `spawn_worker` passes a null environment
block. Nothing puts a secret in the environment today (the password comes from a file), but a
future secret variable would reach the worker and anything it starts, which the hook
allowlist was built to prevent. Proposed: an allowlisted worker environment using the
machinery in `hooks.rs`. (supervisor)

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

The 2026-12-13 design hunt adds: the two stacks (Parent's frame stack and TreeArchiver's tree
stack) advance in lockstep on the same events and could be one frame type holding the parent cursor
and the tree under construction, at the cost of moving tree assembly before the file readers or
carrying a frame id. The order contract has three parties: hodd-source sorts siblings by
`OsString` (`names.sort()`), `Parent::p_node`'s forward cursor requires that order and
`load_parent_tree` re-sorts parent trees into it, `TreeIterator` needs path-prefix nesting order,
and `sort_tree_nodes` re-sorts into restic's decoded-name-byte order before serializing. A source
emitting out of order does not fail; parent matching silently degrades to "new file" (full
re-read) for everything after the first inversion. The hunter offers asserting the order at the
stage boundary (compare with the previous sibling) or having `Parent` look up by name in a map or
binary search so it stops depending on source order, which also removes the re-sort in
`load_parent_tree`, and prefers the latter: the cursor is an optimization that turned into a
contract. (repo-pipeline)

## HYG-043 - Growth bounded only by the input

`BasicPacker::ids` (one id per new blob for the whole backup), `TreeArchiver::skipped`,
`LiveReadFailures` marked bytes. `Journal::compact` keeps every unresolved run, so an
unreachable repository for weeks grows the journal and `status.unresolved_runs`, which is not
truncated before the event log and eventually tips it into the overflow notice.
`read_manifest`, `password::read_file`, `read_line_zeroizing` and `journal::latest` read
operator-controlled files with no cap. `SnapshotFile::list_all` holds every snapshot (each up
to 256 MiB) read by several threads, and `SnapshotListing.unreadable` holds an error with a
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
`target/<profile>/fixtures/<pid>-N` behind with no sweep of stale entries. Minor. (repo-verify)

## HYG-044 - Stale-temp cleanup degrades silently

`remove_stale_cache_temps` returns silently when `CleanupDir::root` fails: on Linux it needs
`openat2` (5.6+), `/proc` and no symlink anywhere in the absolute cache path (`/home` as a
symlink is common), and on Windows every ancestor must open exclusively. On Windows it pins
every ancestor with read-only sharing, which can fail or block other services. Off Linux and
Windows it is a no-op, while `write_atomically`'s doc says the cache evicts leftovers without
qualification. Linux could use the fd directly instead of `/proc` paths. Proposed: report a
skip; use `openat`/`unlinkat`/`fdopendir`. The CI run showed the refusal of junctions and
symlinks works on Windows. (storage)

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

The 2026-12-13 design hunt adds, from two scopes. Source: roots are validated by convention at
four hops. `config.rs` calls `parse_roots` (lexical, sorted, non-overlapping) at load;
`validated_roots` calls `canonical_roots` (on-disk casing, re-sort) and `check_aliases` (lexical
overlap again, then id chains) at run time; the result goes over the protocol in `Job.roots`; the
worker passes it both to `ShadowSource::new` and separately to `archive_with_parent_outcome(...,
&job.roots)`; `ShadowWalk::root` re-validates the drive-absolute shape on Windows.
`canonical_roots` on Windows silently returns the input unchanged when `parse` fails, relying on
the earlier hop; it sorts after re-casing, and `check_aliases` is the only overlap check after it,
correct but dependent on call order in `config.rs`. The sorted, non-overlapping invariant
hodd-repo's tree builder needs is held by a comment; two lists that must be identical (source
roots and snapshot paths) are passed separately; the Windows-only check in `root()` is dead on
every valid path and is the only defence against a skipped hop. Proposed: the `Roots` newtype
constructed only by `parse_roots`, consumed and re-emitted by `canonical`/`check_aliases`, with
serde for the protocol (deserialisation revalidates, like `ValidatedExcludes`); `ShadowSource::new`
takes `Roots`; hodd-repo takes the snapshot paths from the source (`ReadSource::roots()`), so they
cannot diverge; the check in `root()` becomes a debug assertion. Reach: `roots.rs`, `source.rs`,
`config.rs`, `protocol.rs`, `worker.rs`, hodd-repo `ReadSource`/`archive_with_parent_outcome`.
Binary-control: `Config.roots` holds the lexical form and each consumer (supervisor `main`,
`check_config`, `vss_test`) must remember to call `validated_roots`; that step touches the
filesystem and cannot happen at parse time, which argues for a separate `ValidatedRoots` type that
VSS, the job and the hooks' `within_roots` accept, not for passing `Vec<PathBuf>` and trusting
callers. (source, binary-control)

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

The 2026-12-13 design hunt adds: production code carries two unrelated observation channels.
`verify-pipelines` is a `thread_local!` `ACTIVE: Option<Arc<Probe>>` read by `verify::tree_item`
(from `tree_archiver.rs`), `walk_finished` and `archive_returning` (from `archiver.rs`).
`bench-harness` is a process-global `OnceLock<Mutex<Measurements>>` in `bench/edges.rs` plus
`OnceLock<SourceCounters>` in `bench.rs`, fed by `track`, `Work::yielded`, `Work::consume`,
`joined`, `cancel_recorded`, `cancel_observed`, `file_opened` and `chunk_read` from `archiver.rs`,
`file_archiver.rs`, `blob/packer.rs` and `pipeline.rs`. The bench channel changes production types
and signatures: `Pipeline::ordered_map` gains a cfg'd `yielded: fn(T) -> T` parameter, so every
caller and every unit test in `pipeline.rs` writes a cfg'd `identity` at the call site; `packer.rs`
defines `type WriterLoad` twice under opposite cfgs and has a cfg'd struct field; paired
`cfg(not(feature))`/`cfg(feature)` blocks surround the same expression in several places. Two
compile configurations of the pipeline with different signatures mean the Windows lint sweeps and
clippy must cover both or one rots, and each new stage must thread both kinds of hook. The
verify thread-local works only because the tree assembler and archive return run on the thread
that called `archive`; move tree assembly onto a pipeline thread and the probe goes silent (most
cases would fail loudly, but `check_order` and the walk-finished bookkeeping would fail for the
wrong reason). The bench globals can be enabled once per process (`edges::enable` errors on the
second call), the only reason `hodd-bench` must be a single-run binary. Proposed: one observer
seam owned by the pipeline and passed in, not ambient: an `Arc<dyn ArchiveObserver>` (or a
generic parameter defaulting to a no-op type) on `Archiver`/`Pipeline`, with methods for the
events both harnesses need (item submitted, started, completed, yielded and dropped per stage,
walk finished, tree item handed to the assembler, cancel recorded and observed, stage joined, file
opened, chunk read). The no-op impl inlines away, so hooks are unconditional: no features, no cfg
on signatures, `ordered_map` always takes its yield callback (identity by default). Verify's
`Probe` and bench's `Measurements` become two implementations, and because the observer is passed
per archive both harnesses can run many archives per process and the thread-affinity trap
disappears. Reach: `pipeline.rs`, `packer.rs`, `archiver.rs`, `tree_archiver.rs`,
`file_archiver.rs`; large but mechanical, deleting more cfg than it adds code. (repo-verify)

The 2026-12-13 verification hunt adds, from two scopes. Repo-verify: `bench-harness` changes
types and control flow in the production pipeline (`WriterLoad = Work<PackLoad>`, the
`item.run(..)` wrappers, the `yielded` hooks in `ordered_map`), and `verify-pipelines` adds
`archive_returning`, which injects a secondary `cancel.fail` into the real Cancel. Since the
Windows workflow runs `cargo test --workspace --all-features` and `brokkr test` defaults to
`--all-features`, the Windows test run exercises the instrumented archiver and packer, not the
shipped build; the `windows-msvc-shipped` lint sweep lints the shipped feature set but never runs
it. The backup bench (`target = "hodd"`, `features = ["bench-harness"]`) times a binary whose
pipeline types differ from the shipped one; the cost is small (`sink()` returns `None` unless
`edges::enable()` ran) but not zero. Its structural suggestion matches the observer seam above:
one always-compiled observer type parameter or trait object with a no-op default, so tests, lints
and benches exercise one pipeline and the verifier can live as an ordinary integration test.
Repo-pipeline: the hooks are thread-local no-ops when inactive, so behaviour should match, but the
configuration under test is not the shipped one, and at least one test run without those features
would remove the doubt; `verify::tree_item` relies on the tree archiver running on the thread that
called `archive` (thread-local `ACTIVE`), and if that moves to a pipeline worker the handoffs go
silently empty and only the length check in `check_order` notices. (repo-verify, repo-pipeline)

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

The 2026-12-13 design hunt adds: vss-bindgen derives the portable HRESULT table by text-scraping
its own Rust output. `names_table` splits the generated `bindings.rs` on `;`, looks for `pub const
NAME:` and `HRESULT(`, and hard-codes which three names (`S_OK`,
`VSS_E_SNAPSHOT_SET_IN_PROGRESS`, `VSS_E_WRITERERROR_RETRYABLE`) are also exported as named
constants; the `VSS_WS_*` values are scraped the same way; `FILTERS` mixes bindings hodd calls with
constants it only wants names for. A `windows-bindgen` formatting change (a different cast
spelling than `as _`, a const emitted as a typed newtype) breaks the scraper silently or noisily,
caught by the drift test only after the fact; adding a constant the portable code needs means
editing a `matches!` inside the generator, far from the code that needs it. Proposed: drive both
outputs from one declared list (`EXPORTED: &[&str]` next to `FILTERS`) and read values from the
Win32 metadata (the `windows-metadata` crate bindgen already depends on) instead of formatted
Rust. The hunter ranks it lower than its other findings: it works today and the drift test guards
it. (vss)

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
`SnapshotSet` holds commands and worker as `Option`s only because `Drop` and `finish` share
fields. `Session::components()` panics with `.expect("session already torn down")`. `com::SECURITY`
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

The 2026-12-13 verification hunt adds, two items. Shared state: `temp_root()` is one shared
directory in `CARGO_TARGET_TMPDIR` for every test; the tests need `--test-threads=1`, which only
`windows-vss.ps1` passes and the test file does not enforce. Run without it, parallel sets collide
on `VSS_E_SNAPSHOT_SET_IN_PROGRESS`, which is retryable, so the tests slow down by 5 to 15 s
backoffs instead of failing, hiding the coupling. `exclusive_file_reads_frozen_content` leaves
`locked.txt` rewritten (harmless, the next run rewrites it, but shared mutable state). Proposed: a
per-test directory and a process-wide mutex inside the test file. Drift test:
`bindings_are_current` regenerates from Win32 metadata and shells out to `rustfmt` twice on every
`brokkr check`, on Linux and again in the Windows native step, though its inputs change only with
`FILTERS`, the windows-bindgen pin or rustfmt; it could be a dedicated CI step or gated on those
inputs (minor). It also depends on `rustfmt` from PATH matching the toolchain that formatted the
checked-in file, so a rustfmt upgrade fails it as "stale" with semantically identical bindings.
`hresult_names.rs` has no tests of its own but is fully covered by the drift test. (vss)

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
Windows workflow now runs. AGENTS.md says `brokkr test` always passes `--release`,
while `brokkr.toml` sets `[test] debug = true`. (repocore, pipeline, storage, supervisor,
tooling)

**Rec:** fix all; they are read as contract. AGENTS.md is the stale side of the last one
(the owner set `debug = true` this session). For the script headers, the CI runs used the
`-LogDirectory` wrapper (the CI task action entry in `bugs-defect.md`), so reword to what was proven rather than dropping the
caveat.

The 2026-12-13 design hunt adds: the storage hunter also finds the `error.rs` module doc stale (it
prescribes local error types for `pub(crate)` functions and nothing in the crate follows it) and
asks to rewrite or delete it; its design account of error codes used as control flow is in
`design.md`. (repo-storage)

The 2026-12-13 verification hunt adds, on the two script headers. `ps/register-task.ps1` ends
with "Unproven until run on Windows."; CI now runs it, but only the `-LogDirectory` wrapper branch,
so the comment is wrong for that branch and still right for the shipped one; "the direct-exe action
is not exercised by CI" is accurate and won't drift. `hooks/sql-backup.ps1` says "Unproven until
run on a SQL host."; the SQL job proves the happy path on Express (an explicit `-Databases`, no
compression, a successful VERIFYONLY) and never exercises default database selection, the
`COMPRESSION` branch (non-Express), `Test-StatementEnded`, `Remove-OwnPartial`, the sysadmin
refusal, or the manifest's negative path (the worker's size and type check in its header comment),
which is where the most intricate logic in the file sits. Reword the comment, and if the failure
path matters add a SQL-job case, for example a backup to a stage the service account cannot write,
asserting no partial is left, or `-Databases` pointing at an offline database. (windows-scripts)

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

The 2026-12-13 design hunt adds: `Notes` is `Arc<Mutex<BTreeMap<..>>>`, cloned out of
`ShadowSource` before the walk and read after; the walk is a single-threaded iterator, and the
mutex exists only because the handle is taken before the iterator moves into hodd-repo. Detail
strings are written in `source.rs` and headlines in `worker.rs` `render_notes`, and `worker.rs`
reimplements the same count-plus-five-samples logic for `changed_files` on its own
`Arc<Mutex<WalkNoteGroup>>` (the sampler duplication is also HYG-013's subject). The SACL-dropped
warning travels sys (`SdPolicy` atomics) to source (`take_sacl_dropped`) to winattrs
(`WindowsMetadataNote::SaclDropped`) to Notes, three hops for one boolean with an atomic swap
protocol to avoid losing it. Proposed: a small `Samples<K>` accumulator (count plus capped
samples) used by the walk and the worker; `WalkNoteKind` owns its headline text next to its
detail text; `SdPolicy` becomes plain walk state that emits the note itself when it flips, given
the notes sink. Whether the sink is a mutex or is handed back at the end depends on hodd-repo's
API: if `archive_with_parent_outcome` returned the source (or its iterator), the lock would be
unnecessary. Reach: `source.rs`, sys, `winattrs.rs`, `worker.rs`. (source)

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

The 2026-12-13 design hunt adds: `KeyFile::generate` writes `username: None` as well as `created:
None`, where restic fills both in; harmless, but a choice worth making deliberately
(repo-storage). `Config.version` is stored and never needed after the version gate
(binary-control).
