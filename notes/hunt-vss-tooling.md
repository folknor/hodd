# Hunt: hodd-vss and the build/lint/interop tooling

Scope read in full: `crates/hodd-vss` (Cargo.toml, every file in `src/`, `src/win/`,
`src/win/sys/mod.rs`, and the parts of the generated `bindings.rs` the findings below touch),
`tests/windows.rs`, `tools/vss-bindgen` (lib, main, tests), `tools/lint-stub-ar.sh`,
`scripts/fetch-interop-bins.sh`, `brokkr.toml`, the workspace `Cargo.toml`. Followed out
of scope: `crates/hodd/src/vss.rs` (the glue), `crates/hodd/tests/rest_server.rs` (the
interop constants), `crates/hodd-source/src/reparse.rs`, `docs/design-vss.md`,
`docs/design.md` §9, `Cargo.lock`.

The project enforces very little mechanically today. It has a lint sweep (clippy for
`x86_64-pc-windows-msvc`), the `bindings_are_current` drift test, the restic interop test,
one cross-check unit test (`codes_match_generated_table`), and the upstream lint set
that only `hodd-repo` carries. `hodd-vss` and `vss-bindgen` have no `[lints]` section, and
there is no `[workspace.lints]`, no `clippy.toml`, and no `rustfmt.toml`. Most of the fixes
below can only be held by adding one of these.

---

## 1. One value, one owner

**1.1 windows-rs versions: the copies have already diverged.** The workspace pins
`windows-bindgen = "=0.103.1"` and `windows-core = "0.101.0"` (Cargo.lock agrees:
bindgen 0.103.1, core 0.101.0). `docs/design-vss.md` §2.1 and §8 say `=0.101.0` for both
and give the reason: "all windows-rs crates share the number". The checked-in
`bindings.rs` is therefore 0.103 generator output calling `windows_core::imp::*` macros
(`define_interface!`, `interface_hierarchy!`, `link!`) in a 0.101 runtime. `imp` is
windows-rs's private, unversioned surface, and nothing in the build ties generator and
runtime together. The lint sweep shows the result type-checks today. No build has linked or
run it (AGENTS.md: unproven until run on Windows). The design's other version claim, "Bindgen
0.101 needs Rust 1.95", now describes a version nobody uses.
*Enforcement:* yes. Add a test in `vss-bindgen` (or a brokkr check) that reads Cargo.lock
and asserts `windows-bindgen` and `windows-core` share a release number. Alternatively the
generator can stamp its own version into the generated header, and a hodd-vss unit test can
compare it with `windows_core`'s version through a `build.rs`-free `env!` route. That second
route is awkward. The lock check is the simpler one.

**1.2 Interop release versions are spelled twice.** `scripts/fetch-interop-bins.sh` has
`restic=0.20.0` and `rest_server=0.15.0`. `crates/hodd/tests/rest_server.rs:20-21` has
`RESTIC = "restic_0.20.0_linux_amd64"` and
`REST_SERVER = "rest-server_0.15.0_linux_amd64/rest-server"`. The only thing keeping them in
step is a comment in each file. They agree today. The full file-name pattern (the
`_linux_amd64` suffix and the tarball's inner directory layout) is restated too, not only
the version number. If the versions drift, the result is not a wrong answer: the test
"fails when they are missing", so it fails loudly and points at a script that fetches the
wrong version.
*Enforcement:* yes. Put the versions in one file (e.g. `scripts/interop-versions` as
`KEY=value`), have the script source it, and have the test `include_str!` and parse it.
Then there is one owner and nothing to keep in step.

**1.3 The reparse-buffer layout is implemented twice.** `hodd-vss/src/path.rs:527`
(`parse_mount_reparse`) and `hodd-source/src/reparse.rs:87` both decode
`REPARSE_DATA_BUFFER` (offset 8/10 substitute fields, a 16-byte path start for mount
points). `IO_REPARSE_TAG_MOUNT_POINT` is defined three times: in the generated
`bindings.rs:45`, by hand in `hodd-source/src/reparse.rs:4` (`0xA000_0003`), and as a
literal in hodd-vss's test. hodd-source already depends on hodd-vss, so no cycle forces the
second copy. hodd-vss's parser is the narrower one (mount points only). hodd-source's also
handles symlinks.
*Enforcement:* structural. Keep one portable reparse decoder, most naturally in hodd-vss
`path` next to `nt_volume_name`, or in a tiny shared crate, and have both crates call it.
A text rule (grep for `0xA000_0003` / `sub_off` outside the owner) can hold it afterwards.

**1.4 Two binding stacks for the same Win32 calls.** hodd-vss generates its own
`CreateFileW`, `DeviceIoControl`, `FSCTL_GET_REPARSE_POINT`,
`MAXIMUM_REPARSE_DATA_BUFFER_SIZE` and `CloseHandle` through windows-bindgen/windows-core.
hodd-source and hodd import the same symbols from `windows-sys 0.101`. That gives two
definitions of `HANDLE`, two sets of constant types (the generated ones are `i32` and need
`as u32` at every call site in `volume.rs`, while windows-sys has them correctly typed), and
two places to audit for each API. The design records why hodd-vss avoids `windows`/`windows-sys`
("Runtime dependency: windows-core only"). That reason is about the published crate's footprint,
which pre-1.0 and unpublished it does not need. Either hodd-vss's non-COM calls move to
windows-sys (the workspace already pays for it), or the bindgen filter list becomes the
single source for all three crates. Both are viable. Today's split is the expensive option.
*Enforcement:* a dependency rule (e.g. `cargo deny`-style bans, or a brokkr text rule
banning `windows_sys::` in hodd-vss and the generated names elsewhere) once the owner is
chosen.

**1.5 HRESULTs restated by hand next to a generated table.** `error.rs::codes` hand-writes
`VSS_E_SNAPSHOT_SET_IN_PROGRESS` and `VSS_E_WRITERERROR_RETRYABLE`. These values are also in
`hresult_names.rs` and `bindings.rs`. `codes_match_generated_table` keeps the copies in step,
so this one is a copy with a keeper. It would be cheaper for the generator to emit named
portable constants (`pub(crate) const VSS_E_...: i32`) alongside `NAMES`, which deletes the
copy and the test. Also restated: `is_vss_error`'s range `0x8004_2300..0x8004_2500`, and two
unnamed magic HRESULTs, `0x8000_4003` (E_POINTER, `com.rs:170`) and `0x8000_4005` (E_FAIL,
`requester.rs:231`). Those two are not in the filter list, so `HResult`'s Display renders
them as bare hex to an operator. That is a fact today: `E_POINTER` and `E_FAIL` are absent
from `NAMES`.
*Enforcement:* generation plus a clippy `disallowed_macros`/text rule against `_u32 as i32`
HRESULT literals outside generated files.

**1.6 `VSS_WRITER_STATE` restated.** `types.rs::WriterState::from_raw` hard-codes 0..15.
The generated bindings carry `VSS_WS_*` with the same values (`bindings.rs:1360-1376`). The
values agree today, and no test compares them. Because the portable code cannot see
`bindings.rs`, this copy is forced by the portable/Windows boundary. The fix is the same as
1.5: have the generator emit a portable `(i32, &str)` table for `VSS_WS_*`, or add a
`cfg(windows)` unit test asserting each arm against `VSS_WS_*`. A Windows-only test would only
run on the VM.

**1.7 The filter list is copied wholesale into the design doc.** `docs/design-vss.md` §2.2
reproduces `FILTERS` and `generate()` as code. The doc copy already differs from the code:
the doc's `generate` calls `rustfmt(names)` with one argument, and its `.rustfmt("max_width=100")`
is a literal where the code uses `MAX_WIDTH`. It will drift with every filter change.
Following the CLAUDE.md rule, reword the doc to point at `tools/vss-bindgen/src/lib.rs`
instead of carrying the list.
*Enforcement:* removing the copy is the only hold. Nothing can check prose against code.

**1.8 Formatter settings restated.** `vss-bindgen` passes `--edition 2024` and
`max_width=100` to rustfmt. The edition is a second copy of `workspace.package.edition`.
`max_width=100` is rustfmt's default, and no `rustfmt.toml` exists, so the copy matches the
default only by coincidence. If someone adds a `rustfmt.toml` with another width,
`brokkr fmt` reformats `hresult_names.rs` (a normal module) and the drift test fails, with
no pointer to the cause. `bindings.rs` is reached only through `include!`, so `brokkr fmt`
never touches it. That asymmetry is not written down anywhere.
*Enforcement:* have `vss-bindgen` run rustfmt with the workspace's config (no `--config`,
`--edition` read from `env!("CARGO_PKG_EDITION")`-equivalent or the manifest), so there is one
owner.

**1.9 Regeneration command spelled two ways.** The drift test message says
`brokkr run -p vss-bindgen`. design-vss §2.2 says `brokkr run vss-bindgen`. I could not
verify which form brokkr accepts. At most one is right.

**1.10 `BACKSLASH` defined three times** (`path.rs:5`, `plan.rs:7`, `volume.rs:18`). There
are also two near-identical component splitters: `plan.rs::split_components` and
`volume.rs::split_volume_path`'s tail. Small, but they belong in `path`.
*Enforcement:* make them `pub(crate)` in `path` and have a text rule forbid
`b'\\' as u16` elsewhere in the crate.

**1.11 The Linux brokkr sweep restates the package list.** `brokkr.toml`'s
`packages = ["hodd-vss", "hodd-repo", "hodd-source", "hodd"]` is every member except
`vss-bindgen`, and that holds only by hand. A new Windows-bearing crate is not linted until
someone remembers to add it. design-vss §2.3 still shows `packages = ["hodd-vss"]` and
`features = ["fault-injection"]`, while the real values are four packages and
`hodd-vss/fault-injection`, so the doc copy has diverged.
*Enforcement:* if brokkr supports exclusion (`--workspace --exclude vss-bindgen`), use it.
Otherwise this is a manual list and should say so.

---

## 2. Values nobody can find, change, or trust

**2.1 Requester tunables are scattered, and some cannot be injected.** The full set of
knobs for this crate is:
- `SnapshotOptions::new` (`types.rs:241`): timeout 600 s, phase 180 s, retries 2. These are
  findable.
- `requester.rs:38` `jitter_backoff`: 5-15 s, hard-coded. It is not in `SnapshotOptions`, has
  no injection point, and draws randomness from `RandomState`. Any test of the retry path
  must wait 5-15 s per retry. This is why the contention test the design lists in §10 is
  costly, and it does not exist yet.
- `worker.rs:127` `complete()` budget: `phase_timeout`, applied twice (once for
  `BackupComplete`, again freshly for the post-complete `GatherWriterStatus`). `timeout` is
  ignored here. The finish phase can therefore take 2 x phase_timeout plus `DeleteSnapshots`,
  and the code says this nowhere. hodd separately bounds the same operation with its own
  `vss-cleanup-timeout` (`hodd/src/vss.rs::release`). Two owners bound one wall-clock phase
  without knowing about each other: if `vss-cleanup-timeout` < 2 x phase, hodd gives up on a
  worker that is still within its own budget.
- Buffer sizes in `volume.rs`: `512` (initial final-path buffer, grows), `64`
  (`GetVolumeNameForVolumeMountPointW`, relies on the fixed 49-char GUID name), and
  `MOUNT_BUF = 32_768`.
- `tests/windows.rs`: a 60 x 1 s poll for drop cleanup.
Nothing lists these. The fix is to put the backoff range (and a seedable jitter source) in
`SnapshotOptions`, or in a `Tuning` struct beside it, and to give `complete` an explicit
budget that hodd passes in. hodd's outer bound should then be derived from that budget, not
configured independently.
*Enforcement:* make `SnapshotOptions` the only place durations are constructed in the
crate. A text rule can forbid `Duration::from_` outside `types.rs` and tests.

**2.2 `ShadowMap::validate` is opt-in.** The doc says a deserialised map "must pass
`validate` before `resolve`", and that `resolve` panics on bad indices. Nothing forces the
call. `Deserialize` hands out a `ShadowMap` directly. Whether hodd's worker calls
`validate` is the glue hunter's question. Here the point is that the type allows the unsafe
order.
*Enforcement:* a type. Deserialize through `#[serde(try_from = "RawShadowMap")]`, which
runs `validate`, so an unvalidated map cannot be represented. `validate` also returns
`Result<(), String>`, an ad hoc error type. Make it an enum.

**2.3 The fault-injection hooks are process-global statics read at the moment of use.**
`fault.rs` uses `AtomicBool`/`AtomicU64` statics. Integration tests run in parallel by
default. `failure_after_prepare_aborts` flips the global, so any other `windows.rs` test
creating a set at the same time also fails after Prepare. That is a test-only race, but it
will show up on the VM as a flaky test unrelated to its own assertion. See also 7.2.
*Enforcement:* route the hooks through `SnapshotOptions` (a `#[cfg(feature)]` field) instead
of statics. That is structural.

**2.4 `HODD_VSS_MOUNT_FIXTURE` unset makes a test pass, not skip.**
`two_hop_mount_resolves_to_child_shadow` `return`s when the variable is unset, so the run
reports it as passed. The module doc says such tests "are skipped". A VM run without the
fixture silently claims mount coverage it does not have.
*Enforcement:* panic with "fixture not configured" under `--ignored`, or print and use the
libtest-mimic/nextest skip convention. Either can be held by a test.

---

## 3. One channel, one implementation

**3.1 The crate has no operator-facing text for its own types, so hodd invents it.**
`WriterFinding`, `WriterSelector`, `WriterState`, `BlockReason`, `StatusReport` and
`DeletionOutcome` have no `Display`. hodd's `vss.rs` builds it: `finding_text`,
`selector_text`, `state_name` (which derives kebab-case by parsing `format!("{s:?}")`, so a
rename of a Debug variant changes operator output and the status JSON), and `error_text`.
`ErrorKind::Writers`'s own Display is "writer check failed at prepare: 2 finding(s)", which
names no writer. The subjects exist only after hodd appends them. Two sites already print
`BlockReason` with `{r:?}` in operator text (`hodd/src/vss.rs:341`: "volume ... not
snapshotted: VolumeUnsupported").
The owner of these words should be hodd-vss. Give each type a `Display`, and make
`ErrorKind::Writers` Display list the findings.
*Enforcement:* a clippy rule against `{:?}` in strings that reach status/log is not
expressible directly. `Display` impls plus a `state_name`-free glue are structural, and a
unit test can pin the strings.

**3.2 `Error`'s Display drops the OS error.** `ErrorKind::Win32 { op, path, source }`
displays as "CreateFileW failed for C:\Data". The `io::Error` is only reachable via
`source()`. hodd's `error_text` calls `e.to_string()` and never walks the source chain, so
an operator sees "GetFinalPathNameByHandleW failed for D:\x" with no "Access is denied (os
error 5)". The same holds for `WorkerSpawn`. This is the most actionable missing context in
the crate.
*Enforcement:* either put `{source}` in the Win32 message, or make the consumer render the
chain (an `error_chain` helper shared by hodd). A unit test on the rendered string can hold
it.

**3.3 Log lines without the identifier someone would act on.** `worker.rs` logs
"VSS cleanup: {issue}" and "VSS cleanup after drop: {issue}". `status.rs` logs
"{op} failed". `com.rs` logs "{op}: timed out; Cancel returned ...". None carries the
snapshot set id. Two hodd runs, or a detached Drop worker finishing after the next set was
created, cannot be told apart in the log, and the set id is what `vssadmin list shadows
/set=` needs. hodd logs each shadow copy's id and device but never the set id either.
*Enforcement:* not mechanically. A `log` target or a span-like prefix carried by `Session`
would make it structural.

**3.4 The same event is reported through two channels.** A retried attempt is
`log::warn!`ed inside hodd-vss (`requester.rs:74`) and also pushed into hodd's
`warnings` from `prior_failures` (`hodd/src/vss.rs:336`). That is defensible (log versus
status), but the text differs, and the hodd-vss log line has no set id (see 3.3).

**3.5 Level inconsistency within `wait`.** The initiating call, `Wait` and `QueryStatus`
results are logged at `debug`. A phase timeout, and the `QueryStatus` after `Cancel`, are
logged at `warn`, although the timeout also becomes an `Error` the caller reports. That
means every timeout is reported twice, once at warn level with no set id. A failed
`Free*` call is `warn` only (log-only by design, `status.rs:36`).

**3.6 `CleanupIssue` for `DeleteSnapshots` is built in two places with different detail.**
`Session::teardown` includes "first undeleted {guid}". `complete()` (`worker.rs:171`) only
has "deleted {n}". `AbortBackup` issues are also built twice (`teardown` and the `abort`
closure in `complete`). Make it one constructor.

---

## 4. Errors

**4.1 Worker panics shed their payload.** `SnapshotSet::finish`/`for_paths` map
`join() -> Err(payload)` to `ErrorKind::WorkerPanicked` and drop the payload. The panic
message, for example `expect("session already torn down")`, is what someone would need.
Downcast `&str`/`String` into the error.

**4.2 `for_paths` joins the worker on a failed create.** `win/mod.rs:66` (`let _ =
worker.join()`). The design's rationale for not joining in `Drop` is "a join can hang in
COM". On this path, `attempt()` has already run teardown (AbortBackup/DeleteSnapshots) on
the worker before reporting, so the join is normally quick. But `ComGuard`'s drop
(`CoUninitialize`) and a `Session` dropped in a panic-unwind still run before the thread
exits. The soft-budget caveat covers this, but the asymmetry with `Drop` is not noted.

**4.3 Retry skipped for lack of budget is silent.** In `create`, when
`Instant::now() + backoff >= deadline`, the retryable error is returned as is. The error
does not say a retry was possible and was skipped for time. An operator sees a
`SNAPSHOT_SET_IN_PROGRESS` failure "after 1 attempts" and cannot tell whether retries were
off or the budget was gone.

**4.4 `SECURITY` OnceLock caches failures forever.** `com.rs:53` stores the first
`CoInitializeSecurity` HRESULT. If that call fails with something transient, every later
`LocalRequester` create in the process returns the same error, and the error does not say
it is cached. hodd creates once per process, so this is latent. It is a rule that holds
because of today's call pattern.

**4.5 Remaining panics are on internal invariants**, not caller input (`expect("finished
once")` and `expect("checked above")` in `resolve`). The exception is
`ShadowMap::resolve` on a deserialised unvalidated map, which panics on input another
process controls (see 2.2).

---

## 5. Policy invented per call site

**5.1 Time budgets are built in three places with three rules.** `create` uses
`deadline = now + timeout, phase = phase_timeout`. `complete` builds
`Budget { deadline: now + phase, phase }` twice. The `Drop`/abort path has no budget at all.
hodd's glue clamps `phase_timeout.min(timeout)` itself (`hodd/src/vss.rs:330`), which
restates a rule (phase ≤ whole) that `SnapshotOptions` should enforce.
*Enforcement:* a `Budget` constructor that is the only way to get one. Make `SnapshotOptions`
fields private, with a validating setter (or a builder), so phase > timeout cannot be
represented.

**5.2 Free-on-exit guards are written three ways.** `status.rs::with_free` is a generic
guard. `requester.rs::snapshot_properties` has a local `Free` struct. `volume.rs` has a
local `Find` struct and a `Handle` struct. Consolidating them is not the point. What
differs between them is the failure policy: `with_free` logs a free failure at warn,
`Handle`/`Find` ignore it with `let _ =`, and `VssFreeSnapshotPropertiesInternal` returns
nothing. That is fine, but each site invented its own rule.

**5.3 Out-of-range wire/storage values.** `WriterState::from_raw` maps unknown values to
`Other(i32)`, which is good. `HResult` falls back to hex, which is good. `Guid::from_str`
rejects bad input, which is good. `filetime_to_system_time` returns `None`, which is good.
This part of the crate is consistent.

---

## 6. Ambient dependencies

- The clock: `Instant::now()` inside `Budget::phase_deadline`, `millis_until`,
  `create`'s deadline and `complete`. Nothing can inject it, so a timeout test must wait.
- Randomness: `RandomState::new().build_hasher().finish()` for jitter (`requester.rs:39`).
  It is clever and dependency-free, but cannot be seeded.
- Sleeping: `std::thread::sleep(backoff)` and the fault-injection hold.
- Process-wide COM security (`CoInitializeSecurity`) is mutated from inside a library. That
  is by design (§3), but it is the most ambient effect in the crate. Any later COM user in
  hodd's process inherits the requester's profile.
All of these are in `cfg(windows)` code that only runs on the VM. Injecting a
`Clock`/`Sleep` pair through the worker would let the retry and budget logic (pure apart from
these) move into a portable, Linux-tested module, like `plan` and `writer` already did.
That is the structural payoff. The retry loop's decision logic (`is_retryable`, attempts
against `retries`, backoff against the deadline) is currently untested anywhere.

---

## 7. Shared state and locking

**7.1 `SECURITY: OnceLock<i32>`.** Its safety is structural (OnceLock), but see 4.4 for
its semantics.

**7.2 Fault statics are shared between concurrently running tests** (2.3). The only
ordering that makes them safe is "tests run one at a time", and nothing requests that
(there is no `--test-threads=1` anywhere).

**7.3 The Session/teardown invariant has two writers.** `complete()` disarms the session
by writing `prepare_attempted = false; creation = Failed` so that `teardown` skips
AbortBackup and DeleteSnapshots. That works, but it encodes "already deleted" by claiming
creation `Failed`, which is false. A future reader of `Creation::Failed` in teardown (e.g.
for logging) would misreport. Give `Creation` (or `Session`) a `Disarmed`/`Deleted` state
instead.

---

## 8. Unbounded growth

Nothing significant. `prior_failures` is bounded by `retries`. The `Vec::with_capacity(count)`
calls take counts from VSS (`GetWriterMetadataCount`/`GetWriterStatusCount`), which come
from the OS, not the network. `from_pwstr` walks to NUL on OS-provided strings. The
`GetFinalPathNameByHandleW` loop grows to the size the OS asks for. `Error` nests
`prior_failures: Vec<Error>`, and each nested error can carry its own `prior_failures`. In
practice that is one level deep.

---

## 9. Secrets or personal data in diagnostics

None found. Paths and writer names reach logs and status. That is intended, and on a
file server those are the data owner's own names.

---

## 10. Code that is no longer load-bearing

- **`fault::set_hold_after_start` and `hold_after_start`.** No caller anywhere (grep:
  only the definition). The contention test it exists for (design §10) was never written.
  The hold also sleeps outside the budget check. Either write the test or delete both.
- **`sys/mod.rs` allows `unused_qualifications` and `clippy::pedantic`.** Nothing in
  `hodd-vss` enables either: there is no `[lints]` table, no workspace lints, and no
  `#![warn]`. These allows are inert unless brokkr passes `-W clippy::pedantic` on its own
  command line, which I could not see from the repo. If it does not, they are dead.
- **`ParsedPath::drive_root`, `verbatim`, `nt_volume_name`, `wide_eq_ascii_ci`,
  `parse_mount_reparse`, `EdgeCheck`, `ShadowMap::from_plan` and friends** carry
  `#[cfg_attr(not(windows), allow(dead_code))]`. They are live on Windows, so they are not
  dead. But the attribute is a hand-maintained list that will outlive any of them being
  removed on Windows too, because Linux never warns and the sweep lints only with the
  feature set noted in 11.4.
- **`Exit::Failed`** is constructed but only matched as `Ok(_)` → `WorkerLost`. It is not
  dead, but `Exit::Aborted(Ok(()))` on the "ready receiver gone" path has the same effect.
- **`error.rs::codes`** is only needed because the generator does not emit named consts
  (1.5).
- **`names_table`'s `value.ends_with("_u32") || value.ends_with("u32")`.** The first test
  is subsumed by the second.
- **design-vss.md text describing absent artefacts:** `crates/hodd-vss/NOTICE` ("only if
  restic code is ported"; none was, so this is fine as a conditional), `bin/win` (§10; no
  such path in this repo), the msdb, contention and VHDX-attach tests (§10; not in
  `tests/windows.rs`), and §2.1 "`hodd-vss` declares `rust-version = "1.85"`". The last
  contradicts the same section's next sentence, §8, and Cargo.toml, all of which say it is
  not declared. design.md §9 lists a top-level `tests/` and `hooks/systemstate.ps1`, neither
  of which exists, and jiff `0.2.46` where the workspace has `1.1.1`. These are out of
  scope but were found while following the version question.

---

## 11. Host assumptions and writes outside owned locations

**11.1 `brokkr.toml` hard-codes this checkout's absolute path.**
`AR_x86_64_pc_windows_msvc = "/home/folk/Programs/hodd/tools/lint-stub-ar.sh"`. A second
checkout, another user, or a moved tree runs the sweep with the AR pointing into a
different tree, or at nothing. With nothing there, cc-rs fails in zstd-sys/ring build
scripts with an error that says nothing about the stub. With a stale copy elsewhere, it
silently uses whatever that file is. `CC_... = "true"` also assumes a `true` binary on
`PATH`, which holds on any Unix.
*Fix:* if brokkr can expand a project-root variable, use it. Otherwise have brokkr resolve
`env` values relative to `brokkr.toml`. If neither is possible, this is a forced
duplication of "where the repo is" and should say so in the comment.

**11.2 `fetch-interop-bins.sh` assumes linux/amd64 and writes into `research/`.** It
downloads only `*_linux_amd64` assets. On an aarch64 Linux host or a macOS laptop it fetches
binaries that cannot execute, and the interop test, which "runs in every `brokkr check`",
fails with an exec error rather than a clear refusal. It does not verify checksums (restic
publishes `SHA256SUMS`): what `gh` downloads is trusted as is.
`research/` is declared (AGENTS.md, workspace `exclude`) as "cloned reference sources".
`research/bin/` is a second, different use of the same ignored directory: a test-fixture
cache that is written by a script and read by a test. The project has sanctioned this
(AGENTS.md names `research/bin/`), so the write is not a stray. But anyone who cleans
`research/` to re-clone references deletes the interop binaries and breaks `brokkr check`,
because one ignored folder has two owners. A dedicated ignored directory (e.g.
`.interop-bins/` or `target`-independent `scripts/.cache/`), named in `.gitignore` with its
own comment, would give it one owner.
*Enforcement:* the arch check can be a test precondition (`cfg!(target_arch)` →
explicit failure text). The checksum check belongs in the script.

**11.3 `vss-bindgen` depends on the host's `rustfmt` on `PATH`.** It runs whatever rustfmt
is first on `PATH`. design-vss explains why the toolchain is not pinned. As a result, a
formatter version difference shows up as `bindings_are_current` failing in
`brokkr check`, which is on every check, not just when bindings change. The design accepts
this ("revisit if drift shows up"). Recording it here as an assumption: the default
toolchain's rustfmt equals whatever rustfmt last generated the file.
`workspace_root()` uses `env!("CARGO_MANIFEST_DIR")`, which bakes the build host's path into
the binary. That is fine for `brokkr run`, and would be wrong for a prebuilt binary run
elsewhere.

**11.4 The Windows production feature set is never linted.** The sweep sets
`features = ["hodd-vss/fault-injection"]`, and with `hodd` in the same invocation, feature
unification also turns on `hodd-vss/serde`. So hodd-vss is linted on Windows only as
`serde + fault-injection`. The shipped configuration (`serde`, no `fault-injection`) and
the bare crate are never linted for the Windows target. An unused import or variable that
exists only when `fault-injection` is off, such as `com_err` in `requester.rs` if the fault
arm were its only user, would not be caught. Add a second sweep entry without the feature.
*Enforcement:* yes, it is one more `[[lint_sweep]]`.

**11.5 Production code assumptions on the Windows host** (each detected or refused, unless
noted):
- Native process: detected (`IsWow64Process2`) and refused. Good.
- Administrator/Backup Operator: detected via `E_ACCESSDENIED` from the constructor.
  Good.
- Local volumes: `GetDriveTypeW(DRIVE_REMOTE)` on the drive letter only. A root such as
  `C:\mnt\share` whose ancestor is a junction or symlink to a remote path resolves through
  `GetFinalPathNameByHandleW(VOLUME_NAME_GUID)`. That call fails for a remote target, so the
  root is refused with a Win32 error, not with `NotLocal`. That is a refusal, but with the
  wrong kind and (see 3.2) no OS error text.
- Volume GUID name length: `mount_target`'s 64-unit buffer assumes the fixed 49-char form.
  On overflow the API fails and the result is a refusal, not a wrong answer.
- `GetLastError` read after allocation: `win32_err` builds `path: Some(to_path(path))`
  before `source: io::Error::last_os_error()` (struct fields evaluate in source order).
  `to_path` allocates, and on Windows the allocator does not normally touch the last error
  on success, but nothing guarantees it. Capture `last_os_error()` first. This is a cheap
  fix, and the bad case is a silent wrong error code.
- Case: volume GUID names are compared ASCII-case-insensitively, and path components
  exactly (design decision §6.3, documented).
- `tests/windows.rs` writes its fixture under `CARGO_TARGET_TMPDIR/vss-fixture`. That is
  Cargo's sanctioned per-target temp dir, the right place. The fixture is never removed,
  which is harmless.

---

## Other things noticed

- **`complete()` ignores `opts.timeout`.** The only bound is `phase_timeout`, applied twice
  (2.1). With hodd's clamp, phase ≤ the run's soft deadline, so the finish phase can run up
  to 2 x that.
- **`Budget::check("IsVolumeSupported")`** runs once before the whole planning pass. That
  pass makes an arbitrary number of synchronous `IsVolumeSupported` calls and mount
  enumerations, none budget-checked. This is soft by design, but planning is the step most
  likely to grow with the host.
- **`verify_edges` warnings embed shadow device paths**
  (`\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN\...`). The operator needs the original
  path (the mount folder as the operator spelled it), which the map has but does not use
  here.
- **The `Verdict` reconstruction at `requester.rs:289`** builds a fake `Verdict` just to call
  `warned_instances`. `warned_instances` wants to be a free function over
  `&[WriterFinding]`.
- **`hresult_names` lookup is a linear scan per Display.** This is irrelevant at 35
  entries and noted only because the table is sorted by name, not value, so a binary
  search would need a re-sort.
- **The reserved DOS name list** omits `CONIN$`, `CONOUT$` and the superscript-digit
  `COM¹`-`COM³`/`LPT¹`-`LPT³` forms that Win32 also treats as devices. These are minor, but
  the parser's stated promise is "one meaning to both Win32 and the mapper".
- **`volume.rs` has a portable pure function (`split_volume_path`) whose only test is
  inside the `cfg(windows)` module**, so it never runs on Linux. Moving it into `path`
  would put it under `brokkr check`.
