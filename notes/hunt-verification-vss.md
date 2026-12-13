# Verification hunt: vss

Scope: hodd-vss's unit and integration tests, tools/vss-bindgen's drift test, `crates/hodd/src/vss.rs`, `scripts/windows-vss.ps1`, the VSS-relevant parts of `scripts/windows-e2e.ps1` and `scripts/windows-sql.ps1`, and `.github/workflows/windows.yml`.

## What actually runs where

- **Linux (`brokkr check`)** runs the portable unit tests: plan, writer, retry, path, types, error. It also runs `hodd/src/vss.rs` tests and the `bindings_are_current` drift test. Everything under `src/win/`, `path::win_path`, `hodd::vss::win`, and all of `tests/windows.rs` is only clippy-checked.
- **Windows "Native workspace tests" step** (`cargo test --workspace --all-features`) runs the same portable tests again. There is not one `#[test]` under `src/win/` or in `path::win_path`, and every test in `tests/windows.rs` is `#[ignore]`. This step therefore proves no Windows-only VSS code. All it adds over Linux is "the portable tests also pass on MSVC", plus `bindings_are_current` under CRLF.
- **The only real VSS runs on Windows** are the four or five ignored tests driven by `windows-vss.ps1`, plus the single-volume, no-mount, `lenient` hodd backups in `windows-e2e.ps1`.
- **The workflow is `workflow_dispatch` only.** No push or PR ever runs it. Every "proven on Windows" claim (README "Testing on Windows", `notes/todo.md`) dates from the last time someone ran it by hand, and nothing marks that state as stale. A regression in `src/win/` goes unseen until someone remembers to dispatch the workflow. This is the largest gap: all of `#[cfg(windows)]` has a manually triggered proof at best.

## Findings

### 1. `two_hop_mount_resolves_to_child_shadow` passes without testing anything on the only runner it runs on

The test treats `VSS_E_NESTED_VOLUME_LIMIT` from `AddToSnapshotSet` as a pass: it prints `SKIP` and returns `Ok(())`. `notes/todo.md` records that the windows-2022 runner always gives that result for the C -> v1 -> v2 VHDX fixture. So the test is green on every run that has ever happened, and libtest reports it as "ok", not as ignored.

Everything it claims stays unproven on real VSS:
- the planner walking a child volume's topology;
- `verify_edges` against real reparse data;
- `resolve_path` crossing into a child shadow.

`windows-vss.ps1` also spends two diskpart cycles building the fixture, each with a 15 s sleep and an attach and detach. That is roughly a minute or more per run, bought for a guaranteed skip, and it is paid twice (see finding 3).

The `>= 3` snapshot count is also weaker than the name: one child is enough to prove a crossing, and three only proves that VSS added three volumes.

Recommendations:
- Make the skip visible as a failure, or as an explicit `ignored`-style outcome the script greps for.
- Use a one-hop fixture (C -> v1) that the runner can snapshot. One hop exercises every mount-crossing code path, because two hops is the same recursion in `plan::expand`. Keep two-hop for a real server.

### 2. `drop_without_finish_cleans_up` can pass vacuously

The test takes `set.snapshots()[0].device`, drops the set, and then passes as soon as `std::fs::metadata(&device)` returns any error. It never asserts that `metadata(&device)` *succeeds* before the drop. If the device path is not stat-able at all, the test passes on its first iteration with no cleanup proven. Reasons it might not be stat-able include the GLOBALROOT form, a missing privilege, or the trailing-backslash spelling.

`notes/todo.md` records half of this: the test accepts any error instead of not-found. The missing positive control is the other half and the more serious one.

Fix:
1. Assert that the device is readable before the drop. `exclusive_file_reads_frozen_content` already reads through the shadow, so a read is possible.
2. Then require `ERROR_FILE_NOT_FOUND` / `ERROR_PATH_NOT_FOUND`, or better, query VSS for the snapshot id (`GetSnapshotProperties` returning `VSS_E_OBJECT_NOT_FOUND`), the way `delete_set` itself verifies absence.

The 60 x 1 s poll is also a timing coupling. It encodes "the worker cleans up within a minute", and nothing documents that bound.

### 3. `failure_after_prepare_aborts` cannot see the failure it is named for

The fault fires after `PrepareForBackup` and before `DoSnapshotSet` (`win/requester.rs`). At that point `session.creation == NotAttempted`, so no shadow copy exists and `teardown` never calls `delete_set`. The test asserts only that:
- the error kind is the injected one, and
- `err.cleanup.is_empty()`, meaning `AbortBackup` returned success.

It does not prove that abort reached the writers. It cannot detect a leaked shadow either, because none can exist.

The teardown branches that matter are never exercised on Windows:
- **Failure after `DoSnapshotSet` (`Creation::Succeeded`).** Examples: a Snapshot-phase writer verdict, `verify_edges`, `GetSnapshotProperties`, `BadTimestamp`, `FinishCreate` budget. This is where `delete_set` runs inside `attempt` teardown.
- **Unresolved creation after a timeout.**
- **The retry loop's real teardown-then-retry**, which needs a retryable injected error.

The one fault hook covers the cheapest branch. If fault injection exists at all, it should be able to fail at each step boundary (after Prepare, after DoSnapshotSet, after properties) and inject `VSS_E_SNAPSHOT_SET_IN_PROGRESS` so the real retry path runs. Each test should then assert absence of the snapshot ids through VSS.

**Cost:** `windows-vss.ps1` runs `cargo test --test windows -- --ignored` twice, once without and once with `--features fault-injection`. The second run rebuilds hodd-vss and re-runs all four other ignored tests, which means three more real VSS sets and the nested-VHDX skip, just to add one test. Run the fault-injection binary with a name filter, or always build with the feature (it is inert unless set per request).

### 4. The Linux end-to-end VSS tests exercise a resolver that is never used on Windows

`hodd::vss::fake` hands the worker `ResolverSpec::Prefix`, a wire-protocol variant that exists only for the fake (`protocol.rs` says so). The real provider sends `ResolverSpec::Shadow { map: ShadowMap }`.

So `vss_modes_and_release` and the worker-hang tests in `crates/hodd/tests/e2e.rs` prove "the worker reads from a prefix-substituted directory". They do not prove anything about the path production uses:
- ShadowMap serde through the job;
- `validate` on decode;
- `Resolution::Blocked` handling;
- "never fall back to the live path";
- mount-edge classification in `hodd-source`.

`ShadowMap` and `resolve` are portable (`#[cfg(any(windows, test))]` plus serde). A fake that builds a real `ShadowMap` would cover the production resolver end to end on Linux. It would map a volume to a directory standing in for `\\?\GLOBALROOT\Device\...`, or the map would carry a test-only device prefix. That would let `ResolverSpec::Prefix` and `PrefixResolver` be deleted from the production protocol and source crate.

The Windows e2e does use `Shadow`, but only with:
- one root on C:;
- no mounts;
- no blocked edges;
- `MountPolicy::Include` and `UnsupportedVolume::Fail` defaults.

Blocked-mount and skipped-volume resolution is therefore proven only by path.rs unit tests against hand-built plans, never through the worker.

### 5. `hodd::vss::win` (status mapping, `ok` computation) is untested anywhere

`finished()` decides `Finished.ok`, which drives `vss_release` and `cleanup` in status.json:
- `Deleted` vs `Partial` vs `NotAttempted`;
- the `cleanup` issues;
- `StatusReport` rendering.

The same goes for the `Created` assembly: warnings from prior failures and skipped volumes, and the `phase_is_creation` writer filter. All of this is pure logic over portable `hodd_vss` types, yet it sits under `#[cfg(windows)]`, so Linux only lints it.

On Windows it runs only on the happy path: `Assert-Backup` checks `vss_release == 'completed'`. A `Partial` deletion, or a `NotAttempted` treated as ok, would never be seen. Move `finished` and the `Created` builder out of `mod win`, taking `Completion`, `&[WriterStatus]` and so on, and unit-test them on Linux. `Completion`, `DeletionOutcome` and `CleanupIssue` are all constructible there.

### 6. The fake provider hand-spells a production format

`FakeSpec` `Mode::Fail` returns the finding `"writer \`Fake Writer\` failed-at-freeze at snapshot"`, a copy of `WriterFinding::Failed`'s `Display` output. The e2e test only counts findings (`len() == 1`), so drift costs nothing today. Still, the fake mirrors a format instead of producing it.

Build a real `hodd_vss::WriterFinding::Failed(...)` and render it with `Failure::from_error`. The fake would then exercise the real `from_error` mapping, which today only the `writer_error_names_the_missing_writer` unit test covers.

### 7. The SQL job does not assert what the docs say it proves

The README says `-f sql=true` will "test the SQL hook and VSS writer". `notes/todo.md` goes further: "hodd does not disturb the backup history or log chain".

- **`measure msdb history across a hook-free VSS COPY backup` never asserts the delta.** It logs `before/after/delta` to a file and passes whatever the value. If hodd ever wrote a non-COPY or component-mode backup that SQL records, this test would stay green. Assert `delta == 0`, and if history does appear, assert `is_copy_only = 1` on it.
- **The writer check proves participation, not policy.** The config is `vss-writers = "lenient"` (writer failures become warnings), and no run uses a list policy such as `["SqlServerWriter"]` or the class GUID. The required-selector path (`WriterSelector::Name`/`Class` matching a real inventory, `MissingSelector` at `Phase::Inventory`) is proven only by `writer.rs` unit tests on fabricated identities. Neither is the README's own example default, `strict` (`others: Fail`). Whether `strict` even passes on a stock Server 2022 box is unknown.
- **The restore and `DBCC CHECKDB` step proves the hook's native `.bak`, not VSS.** The database's live `.mdf` sits under the SQL default data directory, not under the backed-up root. The script only checks that it is on the same *volume*, which is enough to pull SqlServerWriter into the set but means the VSS-captured database file is never restored or checked. That matches the todo's conclusion (restore from the `.bak`), but "test the VSS writer" in the README oversells it. Reword it to "SQL Writer participates and reports healthy", or put the data file under the root and attach the restored `.mdf` for `CHECKDB`.

### 8. `exclusive_file_reads_frozen_content` and the e2e locked-file case prove different things than their pairing suggests

The crate test is good: it changes the file after the snapshot and reads the old content from the shadow.

The e2e "hodd backup while a source file is locked" never changes the file after the snapshot. It proves only that a share-mode-0 file is readable through hodd's real backup. A worker that silently read live files would fail that case for other reasons (sharing violation), so it is not vacuous. But it does not prove point-in-time content through the whole hodd pipeline, which is the claim `notes/todo.md` makes ("VSS backup with a locked file"). Have a hook or a timed writer modify `locked.txt` through the held handle after the snapshot, then compare the restored content to the pre-snapshot bytes.

### 9. Integration tests share state and rely on the script for ordering

- `temp_root()` is one shared directory in `CARGO_TARGET_TMPDIR` for every test.
- The tests need `--test-threads=1`, but only `windows-vss.ps1` passes it; the test file does not enforce it. Run without it, parallel sets collide on `VSS_E_SNAPSHOT_SET_IN_PROGRESS`. That error is *retryable*, so the tests would slow down by 5-15 s backoffs instead of failing, which hides the coupling.
- `exclusive_file_reads_frozen_content` leaves `locked.txt` rewritten. It is harmless because the next run rewrites it, but it is shared mutable state.

Use a per-test directory and a process-wide mutex inside the test file.

### 10. `inventory_contains_system_writer` is a fixture assertion

The comment admits this. It proves the runner image has a System Writer. It does not prove that hodd's inventory parsing is correct, for example that names decode and that instance and class ids are not NIL or swapped. Assert structural properties instead: non-empty, ids non-NIL, instance ids unique. Then it tests hodd rather than the image.

### 11. The release tests are timing-tolerant by design, at a small cost

The `release_*` tests in `hodd/src/vss.rs` use real threads and 200-500 ms deadlines, and every "hang" helper sleeps 30 s on a leaked thread. The assertions are loose (`< 5 s`). The "already expired run deadline" case accepts either `Completed` or `Unfinished`, so it proves only "does not hang and dispatches". That is honest, but weaker than the comment's "still dispatches the release", which the following deadline poll does check.

`release_until` already injects `close`. Injecting the clock as well would make these deterministic and instant. This is low priority.

### 12. `bindings_are_current` runs windows-bindgen and rustfmt on every `brokkr check`

It regenerates from Win32 metadata and shells out to `rustfmt` twice per run, on Linux and again in the Windows native step. The check is valuable, but it only changes when `FILTERS`, the windows-bindgen pin or rustfmt change.

- **Cost:** it could be a dedicated CI step, or gated on those inputs. This is minor.
- **Edge:** it depends on `rustfmt` from PATH matching the toolchain that formatted the checked-in file. A rustfmt upgrade makes it fail with "stale" even though the bindings are semantically identical. That is coupling to the host environment.

`hresult_names.rs` has no tests of its own, but it is fully covered by this drift test. `notes/hygiene.md` already records that `VSS_E_NESTED_VOLUME_LIMIT` is missing from `FILTERS`, which forces the two-hop test to hand-spell the HRESULT.

### 13. Planner fake and real topology diverge in comparison semantics

`FakeTopo` matches volumes and folders exactly, while `Plan::volume_index` matches volume names ASCII case-insensitively. `overlapping_folders_fail_and_duplicates_coalesce` asserts that `M\` and `m\` are two distinct edges. On NTFS (case-insensitive by default) they are the same directory, and the real `normalized_mount_folder` reads the handle's spelling, so this case would only arise on case-sensitive directories. The test is correct about the planner's exact-component rule. It just does not reflect any topology the Windows CI produces, and `LiveTopology` (`win/volume.rs`), which does the normalization, has no test at all.

`normalized_mount_preserves_scope_and_case_sensitive_siblings` covers only the pure `mount_folder_components` helper, not the handle-based path.

### 14. Nothing runs the retry loop's real sleep or teardown

`retry.rs` tests are thorough on decisions, using a fake clock and scripted results. On Windows no test ever triggers a retryable error (see 3), so a few things are unproven:
- the real composition in `requester::create`: jitter from `RandomState`, `std::thread::sleep`, and the claim that "attempt has fully torn down its requester before returning";
- `Error.attempts` / `prior_failures` surfacing as hodd warnings.

The second could be checked with an injected retryable fault and a status assertion.

## Cross-cutting recommendations

1. Run `windows.yml` on push to main, or at least on changes under `crates/hodd-vss`, `crates/hodd/src/vss.rs`, `crates/hodd-source` and `scripts/windows-*`. Otherwise every Windows-only proof decays silently.
2. Replace the Linux fake's `Prefix` resolver with a real `ShadowMap` pointing at stand-in directories. This deletes a production protocol variant that exists only for tests, and moves resolver coverage onto the production path.
3. Pull every pure function out of `#[cfg(windows)]` modules (`hodd::vss::win::finished`, the `Created` assembly, `LiveTopology`'s normalization behind a trait) so that Linux unit tests cover it. What stays under `cfg(windows)` should be thin FFI.
4. Turn fault injection into per-step injection with retryable and non-retryable codes. Assert shadow absence through VSS, not through `fs::metadata`.
5. Fix the documents: README's "test the ... VSS writer" and `notes/todo.md`'s "does not disturb the backup history" should either be asserted by the SQL script or reworded. The code (script) is the weaker side here: the claim is reasonable, so add the assertion.
