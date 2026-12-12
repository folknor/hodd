# Hygiene hunt: VSS requester (`crates/hodd-vss/`, `tools/vss-bindgen/`)

Read-only reading. Findings are grouped by the template's questions. Each one ends with whether the fix can be enforced, and by what.

## 1. One value, one owner

**1.1 The create budget defaults have one owner, and hodd routes around it with a sentinel.** `SnapshotOptions::new` (`types.rs`) sets `timeout` to 600 s, `phase_timeout` to 180 s and `retries` to 2. The field doc comments repeat each number ("Default 600 s", "Default 180 s", "Default 2"), so every default is written twice in the same file. hodd's `vss::Options::with_default_timeout` (`crates/hodd/src/vss.rs`) passes `Duration::MAX` to mean "use the library default". That works only because `with_timeout_cap` takes a `min`, and a comment ("The Windows provider takes the minimum of this cap and the library default") restates the library's rule in the caller. If the library ever changed `with_timeout_cap` to a plain set, `vss-test` would get an unbounded create budget and nothing would fail.
- Fix: give the defaults named constants with one doc comment each, and make the cap `Option<Duration>` so "no cap" can be expressed directly.
- Enforcement: the `Option` type makes the sentinel unrepresentable. The doc duplication can only be held by review; the better move is to drop the numbers from the field docs and point at the constants.

**1.2 Retry backoff constants live only in `retry.rs`.** `BACKOFF_MIN` is 5 s and `BACKOFF_SPREAD_MS` is 10 000. The doc comments spell "5-15 s" twice (`BACKOFF_SPREAD_MS` and `jittered_backoff`), and the test hard-codes the 5 s and 15 s edges. That is one owner plus prose copies, which will drift if anyone tunes the constants. Nothing outside the crate can see or set them (see 2.1).
- Enforcement: derive the prose from the constants (write "`BACKOFF_MIN`..`BACKOFF_MIN + spread`"), and have the test compute its expected edges from the constants.

**1.3 Every budget checkpoint writes its operation name twice.** The pattern `budget.check("SetContext")?; check("SetContext", unsafe { c.SetContext(..) })?;` repeats for InitializeForBackup, SetContext, SetBackupState, StartSnapshotSet, AddToSnapshotSet, GetWriterMetadataCount, GetWriterMetadata, GetIdentity, GetWriterStatusCount, GetWriterStatus and others, in `requester.rs` and `status.rs`. The two literals can already differ, and some do:
- `budget.check("GetSnapshotProperties")` guards `snapshot_properties`, which reports its own literal.
- `budget.check("DiscoverSourceRoot")` names no real call.
- `budget.check("FinishCreate")` names no real call.
- `budget.check("CreateFileW")` followed by `open_no_follow`, which builds its own `"CreateFileW"`.

A `call(budget, op, || unsafe {..})` helper that checks and then maps the HRESULT under one name would make the pair a single site.
- Enforcement: a textlint rule in `brokkr.toml` that rejects `budget.check(` outside `com.rs` once the helper exists.

**1.4 The three "portable" HRESULT constants are listed twice.** `tools/vss-bindgen/src/lib.rs::names_table` hard-codes `S_OK | VSS_E_SNAPSHOT_SET_IN_PROGRESS | VSS_E_WRITERERROR_RETRYABLE` in a `matches!`. `error.rs` imports exactly those names. To add one, both must be edited. The compiler catches a missing import, but not a constant that is exported and no longer used: `pub(crate) const` in a module with `#[allow]` hides dead code. Separately, `FILTERS` is a hand list of about 35 `VSS_E_*` names, and the name table can only name what `FILTERS` selected. The test `two_hop_mount_resolves_to_child_shadow` hand-spells `VSS_E_NESTED_VOLUME_LIMIT` as `0x8004_232C`, because it is not in `FILTERS`, so `HResult` Display prints it as bare hex.
- Fix: drive the portable export list from one constant in `vss_bindgen` (a `PORTABLE: &[&str]`), and add `VSS_E_NESTED_VOLUME_LIMIT` to `FILTERS`.
- Enforcement: the drift test `tools/vss-bindgen/tests/current.rs` already keeps the generated output current. A textlint rule rejecting `0x8004_2` and `0x80042` hex literals outside the generated files would route hand-spelled VSS codes through the table.

**1.5 The fault-injection op string is a matching contract with two copies.** `requester.rs` emits `com_err("fault-injection: after PrepareForBackup", E_FAIL)`, and `tests/windows.rs` matches on the same literal. A dedicated `ErrorKind::Injected { point }` (feature-gated) would remove the string.
- Enforcement: the type.

**1.6 Status spellings for hodd's `status.json` are owned by the library, under two conventions.** `types.rs` says "These spellings are used in hodd's status.json" for `WriterState` Display (kebab-case), and `Phase` Display is lower-case. `BlockReason` Display is PascalCase (`MountPolicy`). It is pinned to its serde form by a test, and hodd prints it to operators through `"volume {v} not snapshotted: {r}"` and the shadow resolver. So one operator-facing surface carries two spelling conventions. The `status.json` wire contract lives in a crate that does not own `status.json`.
- Fix: hodd's `status` module should own the spellings, mapping from the enums. Otherwise the library should at least use one convention.
- Enforcement: a serde round-trip or snapshot test in hodd over every variant (the existing `block_reason_display_matches_serde` test shows the pattern).

**1.7 Thread names.** `"hodd-vss"` (worker) and hodd's `"vss-release"` are each spelled once. This is minor, noted only for completeness. No enforcement is needed.

## 2. Values nobody can find, change, or trust

**2.1 Most of the tunables are unreachable from configuration, and several knobs have had one value in production since they were added.** hodd calls only `SnapshotOptions::new(LocalRequester, writers).with_timeout_cap(..)` (`crates/hodd/src/vss.rs`). The following are never called outside the crate's own tests:
- `with_timeout`
- `with_phase_timeout`
- `with_retries`
- `with_unsupported`
- `with_mounts`

So in production, `phase_timeout` is always 180 s, `retries` is always 2, `UnsupportedVolume` is always `Fail` and `MountPolicy` is always `Include`. `UnsupportedVolume::Skip`, `MountPolicy::Block`, `BlockReason::{MountPolicy, VolumeSkipped, VolumeUnsupported}` as reachable outcomes, `SnapshotSet::skipped()` and hodd's `"volume {v} not snapshotted"` warning are all live code that no deployment can reach. Nothing lists the VSS tunables in one place: the defaults are in `types.rs` and `retry.rs`, the budget mechanics are in `com.rs`, and hodd's `vss-cleanup-timeout` is in `config.rs`. `ComSecurity::HostManaged` is used only by a unit test, and hodd always passes `LocalRequester`.
- Decide per knob. Either expose it in `config.rs` (as `vss-phase-timeout`, `vss-retries`, `vss-unsupported-volumes` and `vss-mounts`, validated at load), or delete it with its branches and tests. Each path is test-proven only (`plan.rs` tests). See 10.1.
- Enforcement: none mechanical for "is this knob reachable". The `#[cfg_attr(not(windows), allow(dead_code))]` pattern in hodd already hides such facts.

**2.2 The retry sleep and the clock have no injection point at the requester level.** `retry::run` takes its clock, jitter and sleep as closures, which is good, and is tested on Linux. But `requester::create` hard-wires `std::thread::sleep`, `RandomState` jitter and `Budget::new` (which calls `Instant::now()`). A Windows integration test that hits `VSS_E_SNAPSHOT_SET_IN_PROGRESS` must wait out a real 5-15 s backoff per retry. No test drives `create` with a fake. See 6.1.

**2.3 A hung create is bounded only by "soft" checkpoints.** The create budget gates entry into synchronous calls, and `com.rs` says plainly that "a hard cutoff requires a process boundary". hodd's supervisor calls `vss::start`, then `SnapshotSet::for_paths`, synchronously on its own thread and blocks on `ready_rx.recv()` with no timeout (`win/mod.rs`). A synchronous COM call that hangs (for example `IsVolumeSupported` or `GetSnapshotProperties` against a wedged provider) therefore hangs the supervisor past `max-runtime`. The release path has a watchdog thread (`vss::release_until`); the create path does not. This is a fact about the shape, not a prediction: there is no code path that returns from `for_paths` while a sync call is outstanding.
- Fix: make `for_paths` take a hard deadline and use `recv_timeout`. On expiry, drop the channels (the detached worker is then the same backstop as `Drop`) and return a `Timeout` error.
- Enforcement: a signature that requires a deadline.

## 3. One channel, one implementation

**3.1 The library returns three different kinds of diagnostic, plus `log`.**
- `Created.warnings: Vec<String>` comes from the COM security warning (`com::security`) and the mount-edge verification text (`volume::verify_edges`, which builds a long sentence with `format!`).
- `writer_warnings: Vec<WriterFinding>` is typed.
- `CleanupIssue` is typed.
- `log::warn!` and `log::debug!` are used directly in `com.rs`, `status.rs` and `worker.rs`.

The string warnings are operator text assembled at the site in a library that does not own operator output. hodd copies them verbatim into `warnings` and appends more ad-hoc strings (`"VSS attempt failed and was retried: {e}"`, `"volume {v} not snapshotted: {r}"`).
- Fix: replace `warnings: Vec<String>` with a typed `CreateWarning` enum (`ComSecurityPreset`, `MountNotCrossed { folder, found, expected }`), and let hodd's diagnostics own the wording.
- Enforcement: the type. A textlint rule could also ban `format!` pushes into a `warnings` vector in `crates/hodd-vss/src/win/`.

**3.2 Log levels are inconsistent within one wait.** In `com::wait`, the initiating call, `Wait` and `QueryStatus` are `debug!`, and the timeout and Cancel result are `debug!` ("returned and reported by the caller"). The follow-up `QueryStatus` after Cancel is `warn!` even though its comment says "Logged only; never changes the outcome". So a timeout produces one warn-level line with no set id or volume, followed by the caller's report of the same timeout.

**3.3 Cleanup log lines name no subject.** These lines carry the op and HRESULT but not the set id or the snapshot ids, which are exactly what an operator needs to run `vssadmin delete shadows /shadow=..`:
- `Session::drop` logs `"VSS cleanup: {issue}"`.
- `run` logs `"VSS cleanup: {issue}"` and `"VSS cleanup after drop: {issue}"`.
- `with_free` logs `"{op} failed: {hr}"`.

`CleanupIssue.detail` includes the first undeleted id only for `DeleteSnapshots`.
- Fix: put `set_id` into `CleanupIssue` (or into the log line).
- Enforcement: a field in `CleanupIssue` makes it structural.

**3.4 Significant events with no log.** Not logged anywhere in the crate:
- a successful create (set id and attempts); hodd logs the per-snapshot line itself;
- the start and end of the abort path;
- the explicit `DeleteSnapshots` outcome when it succeeds.

When the handle is dropped, a successful teardown produces nothing at all, so a drop-path cleanup cannot be told apart from no cleanup. Tolerable, given that hodd reports completions, but the drop path (`Err(_)` in `worker::run`) is exactly the one with no caller left.

**3.5 `Error` Display can produce very long single lines.** `Error`'s Display concatenates the kind, attempts, the budget note, every cleanup issue and every earlier attempt. Each earlier attempt is rendered with its own Display, including that attempt's cleanup issues. With the defaults (two retries and an abort per attempt), one line can carry three full error chains. hodd puts this into `Failure.message` and into a supervisor warning line. Structured fields already exist (`attempts`, `prior_failures`, `cleanup`). Let the caller render them as separate lines, and keep Display to the kind plus counts.

## 4. Errors

**4.1 A failed `FreeWriterMetadata` or `FreeWriterStatus` is swallowed into the log.** `status::with_free` logs a failed free and returns the gather result. A failed free leaves requester state (VSS documents that a later gather can fail with `VSS_E_BAD_STATE`), and the cause never reaches `Created`, `Completion` or `CleanupIssue`. It should become a `CleanupIssue` on the result.

**4.2 `Session::components()` panics: `.expect("session already torn down")`.** It is reachable only through a programming error today, because `complete` calls `components()` before `teardown`. But it is an `expect` in production code on a path that unwinds inside the COM worker, and the workspace rule ("in a function returning Result... not even `.expect()`") is dodged only because `components()` returns a bare value. Making it `Option` or `Result` (or making `Session` hold the interface by value and consuming it) removes the panic.
- Enforcement: `clippy::expect_used = "deny"` is not in the workspace lint set. Adding it would catch this crate-wide (tests can `#[allow]`).

**4.3 `E_ACCESSDENIED` is classified only at one call.** `attempt` maps `E_ACCESSDENIED` from `CreateVssBackupComponentsInternal` to `ErrorKind::AccessDenied` with an actionable message. The same HRESULT from `InitializeForBackup` or `GatherWriterMetadata` (the usual place a non-Backup-Operator fails) becomes a generic `Com { op, hr }`. One classification rule, applied at one site.
- Fix: classify in `check` and `com_err`.

**4.4 `ShadowMap::validate` returns `String`.** The error is a string, and hodd-side deserialization turns it into a serde error. That is acceptable at a wire boundary, but it is the only untyped error in an otherwise typed crate.

**4.5 Discovery hides the first error in the UNC fallback.** `volume::discover` handles a failing `VOLUME_NAME_GUID` query by querying `VOLUME_NAME_DOS`. When that second query itself fails, its error is discarded (`is_ok_and`) and the first error is returned. That is reasonable, but undocumented.

## 5. Policy invented per call site

**5.1 Two layers own the "COM can hang, do not join" policy.** `SnapshotSet::Drop` refuses to join because "a join can hang in COM". But `SnapshotSet::complete` and `abort` do join, with no bound. So hodd's `vss::release_until` wraps them in a second helper thread with its own deadline, `CLOSE_POLL` loop and `Unfinished` outcome. The hang-bounding policy is half in the library and half in its one caller, and the library's `complete(deadline)` already takes a deadline that it does not apply to the join.
- Fix: have `complete` and `abort` return on deadline themselves (with `recv_timeout` on a result channel instead of `join`, leaving the worker detached as `Drop` does), and delete hodd's helper thread.
- Enforcement: a signature that requires a deadline on both.

**5.2 The budget checkpoint and the HRESULT check are two hand-paired calls** (see 1.3). Any new requester call can skip the checkpoint silently.
- Enforcement: the combined helper, plus a textlint rule.

**5.3 Buffer growth is written two ways.** `query_final_path` grows its buffer in a loop. `mount_folders` and `mount_target` use fixed buffers (`MOUNT_BUF`, `VOLUME_NAME_BUF`) with no handling of `ERROR_FILENAME_EXCED_RANGE` or `ERROR_MORE_DATA`. A mount folder path longer than 32 767 characters is impossible in practice. A shared "call with growing buffer" helper would remove the second style.

**5.4 Validation of values coming out of VSS is uneven.** These are checked:
- `GetSnapshotProperties` timestamps (`BadTimestamp`);
- device trailing `\`;
- the GUID shape in `split_volume_path`.

These are not:
- `GetWriterStatus` state values: unknown ones become `WriterState::Other(i32)`, and `healthy` treats `Other` as unhealthy. That is the right answer, but by accident of the `_` arm, not a stated rule.
- `count` from `GetWriterMetadataCount`, used for `Vec::with_capacity(count as usize)`. See 8.1.

## 6. Ambient dependencies

**6.1 The clock, randomness and sleep are reached directly in `requester::create`:**
- `Budget::new` calls `Instant::now()`;
- `RandomState::new().build_hasher().finish()` provides the jitter;
- `std::thread::sleep` does the sleep.

`Budget::until` and `millis_until` also call `Instant::now()`. `retry::run` shows the injected shape already exists; `create` should accept a `Clock` or `Sleeper` (or take the budget and sleeper as parameters) so the retry path is testable end to end.

**6.2 `CoInitializeSecurity` is cached process-wide in a `static OnceLock`.** `com::SECURITY` keeps the first result forever. Its comment is grounded in a caller fact ("hodd's command path creates one VSS set per process"), so a library invariant rests on how the binary happens to be used today. hodd's long-running modes (a scheduler loop or a service) would never retry a transient failure. Under `HostManaged` followed by `LocalRequester` in the same process, the second call returns the cached result without having run.
- Fix: the host should own the choice once, at startup, and pass a proof token. For example, `ComSecurity::LocalRequester` could be produced by a `hodd_vss::init_com_security()` that hodd calls in `main`.

## 7. Shared state and locking

**7.1 `Session`'s arm flags have two writers, and correctness depends on order.** `prepare_attempted` and `creation` are written:
- inside closures passed to `run_async`, before the initiating call;
- after the outcome, in `steps`;
- by hand in `worker::complete`, which disarms with `prepare_attempted = false; creation = Creation::Failed` so that the final `teardown()` only releases.

Setting `creation = Failed` to mean "already deleted" overloads a state that elsewhere means "VSS said creation failed". Any future reader of `creation` after completion gets the wrong fact. A `Creation::Deleted` state, or making `teardown` consume an explicit `Teardown { abort, delete }`, would make it structural.

**7.2 `SnapshotSet` holds the commands and the worker as `Option`s** so that `finish` can take them; `WorkerLost` covers the "already taken" case, which consuming methods make impossible. Benign, but the `Option`s exist only because `Drop` and `finish` share fields. Using `ManuallyDrop` or splitting `Drop` into an inner type would let the types say it.

## 8. Unbounded growth

**8.1 VSS-supplied counts size allocations directly.** `Vec::with_capacity(count as usize)` uses counts from `GetWriterMetadataCount` and `GetWriterStatusCount`. A misbehaving provider or writer returning a huge count turns into an immediate allocation abort, not an error. The per-item loop is bounded by budget checks, but the capacity is not. Cap the capacity (for example `count.min(1024)`) and let the vector grow.

**8.2 Fixture directories.** Nothing else in the crate grows without bound. The Windows tests' fixture directory `CARGO_TARGET_TMPDIR/vss-fixture` is shared by all five tests and never cleaned (see 11.3).

## 9. Secrets or personal data

No secrets pass through this crate. Writer names, volume GUIDs, mount folder paths and source root paths reach logs and status. Source root paths are operator-chosen and may contain user names (`C:\Users\<name>`). This is acceptable for a backup tool, but worth one sentence in the status and journal docs. Nothing to enforce.

## 10. Code that is no longer load-bearing

**10.1 The production-unreachable options** (see 2.1): `with_timeout`, `with_phase_timeout`, `with_retries`, `with_unsupported`, `with_mounts`, `UnsupportedVolume::Skip`, `MountPolicy::Block`, `ComSecurity::HostManaged`, and hodd's skipped-volume warning. What tells me they are dead: a workspace-wide search finds no caller outside `crates/hodd-vss` tests and `types.rs` itself. The decision belongs to the owner (expose or delete). Do not keep them as "presumed future".

**10.2 `CancelResult::Finished` is never constructed.** `com::wait` returns `WaitOutcome::Finished` when Cancel reports `VSS_S_ASYNC_FINISHED`, so that variant, its doc ("only reported when contradictory") and its Display arm are dead. What tells me: the only `CancelResult::` constructors are in `com::wait` (`Cancelled`, `AlreadyCancelled`, `OperationFailed`, `Unknown`).

**10.3 `Verdict::warned_instances` (pub) is used only by a unit test.** The requester calls the free function `writer::warned_instances`. Also `pub use writer::decide` and `Verdict` are exported, but hodd uses neither.

**10.4 `ShadowMap::resolve_path` and `ResolvedPath` are used only by `tests/windows.rs`.** hodd-source calls `resolve` on UTF-16 directly. These are a test convenience exported as public API.

**10.5 `ParsedPath::verbatim_ancestors`.** It is used by hodd-source (`sys/windows.rs`), so it is live.

**10.6 `Exit::Failed` carries no data.** When `for_paths` receives `Ok(Err(e))`, it joins and discards the `Exit`. Harmless.

**10.7 The `#[allow(clippy::cast_possible_wrap)]` on `mod hresult_names` in `lib.rs` exists only because the generator writes `0x8004_xxxx_u32 as i32`.** The generator could emit `0x8004_xxxx_u32.cast_signed()` (stable since 1.87, which the crate already relies on), which retires the allow.
- Enforcement: the drift test keeps it once changed.

## 11. Where production code assumes it runs, and what it touches

**11.1 The requester assumes a native x64 process and refuses otherwise** (`native_only`, `NotNative`). This is detected, not assumed. That is good.

**11.2 vss-bindgen assumes its host.**
- It assumes `rustfmt` on `PATH`. A missing `rustfmt` panics with "run rustfmt".
- It hard-codes `--edition 2024`, a second copy of `[workspace.package] edition`.
- It finds the workspace root by `CARGO_MANIFEST_DIR` ancestors `.nth(2)`, a layout assumption that is held only by the drift test.
- `generate` writes into the checkout's `crates/hodd-vss/src/`, which is intended.

The drift test writes its scratch output into `CARGO_TARGET_TMPDIR`, which Cargo provides for exactly that. Fine.
- Enforcement: read the edition from `cargo metadata` or from the workspace manifest. The drift test then catches an edition bump.

**11.3 The Windows integration test fixtures share one directory.** All tests use `CARGO_TARGET_TMPDIR/vss-fixture` (a Cargo-owned test scratch area, which is fine) and never clean it. All of them snapshot the same directory. Under the default parallel test runner, `exclusive_file_reads_frozen_content` holds `locked.txt` exclusively while other tests snapshot the same volume at once. They then contend for `VSS_E_SNAPSHOT_SET_IN_PROGRESS` and wait out real backoffs (2.2). `HODD_VSS_MOUNT_FIXTURE` is read with `std::env::var(..)?`, so a missing variable fails the test instead of skipping it. That is inconsistent with the `VSS_E_NESTED_VOLUME_LIMIT` skip in the same test.
- Fix: give each test its own subdirectory, and run the file with `--test-threads=1` (documented in the module header) or with a process-wide mutex.

**11.4 `GetDriveTypeW(drive_root)` uses the drive letter of the caller's spelling.** A `subst` or a drive that a service account cannot see would be classified by the session namespace of the hodd process. Running as SYSTEM under Task Scheduler sees a different DOS device map than an interactive admin. Discovery then relies on the handle path, which is correct, but the `NotLocal` early check could pass or fail differently per account. This is a silent difference, not a refusal. Worth a sentence in the `discover` doc comment.

**11.5 `Created` timestamps are converted with `filetime_to_system_time`, which assumes UTC ticks.** This is correct for VSS. Nothing about locale or timezone is assumed elsewhere.

## Surprises and lateral findings

- **The `DeleteSnapshots` out pointers are cast `*mut` to `*const`.** In `delete_set` and `IsVolumeSupported`, the comment says "the binding declares them `*const`". This is a metadata bug in windows-bindgen's view of `vsbackup.h`. Writing through a `*const` the callee writes to is sound at the FFI boundary, but worth a regression note in `FILTERS` or the generator, so a bindgen bump that fixes the signature does not leave stale casts.
- **The comments in `complete` and on `SnapshotSet::complete` agree** that an expired deadline still deletes the set. hodd's `release` comment restates the same rule. That is a third copy of one rule (see 5.1).
- **Error-path teardown for a successful-but-unsent set goes unreported.** In `worker::run`, `ready.send(Ok(created)).is_err()` returns `Exit::Aborted(Ok(()))` even if teardown logged issues, so the exit value claims a clean abort.
