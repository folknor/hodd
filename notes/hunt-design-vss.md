# Design hunt: vss

Scope: `crates/hodd-vss` (portable half and `win/`), `tools/vss-bindgen`, `crates/hodd/src/vss.rs`,
followed out into `hodd-source` (resolve, roots, reparse, sys/windows) and the supervisor's
`start_vss` / `release_vss` and `vss-test`. Everything under `cfg(windows)` below is argued from
the code only; none of it has been run.

Findings are ordered roughly by payoff.

---

## 1. hodd-vss is two crates fused: a Win32 path library and a VSS requester

**Shape now.** `hodd_vss::path` holds the path grammar (`parse`, `ParsedPath`, `PathError`,
`has_drive_prefix`, `is_drive_absolute`, `verbatim_disk_path`), the reparse-buffer decoder
(`parse_reparse_link`, `IO_REPARSE_TAG_*`), and the `ShadowMap`. `types.rs` holds
`filetime_to_system_time`. hodd-source imports all of these for reasons that have nothing to do
with VSS: `fntb.rs` and `excludes.rs` use the drive-prefix helpers, `reparse.rs` decodes every
reparse point the walker meets with `parse_reparse_link`, `sys/windows.rs` converts every file
time with `filetime_to_system_time` and verbatim-prefixes every open with `verbatim_disk_path`,
`roots.rs` validates config roots with `parse`. Meanwhile `hodd-repo/src/durable.rs` carries a
comment admitting it lacks the long-path prefix helper because "the path-prefix helpers live in
`hodd_vss::path`, which this crate does not depend on" - a known long-path limitation that
exists purely because the helper sits in the wrong crate.

**Cost.** The walker's whole notion of "what is a valid Windows path" and "how do I read a
reparse buffer" is owned by the snapshot requester. On Windows, hodd-source pulls
`windows-core` and the generated COM bindings just to get a UTF-16 drive-letter check. Anyone
changing the path grammar for the walker (it is used for walker paths, not only roots - see
`parse` doc: "source root or walker path") is editing the VSS crate, and the VSS crate's root
grammar (`VolumeGuid` refused "in v1", `GlobalRoot` refused) is silently also the walker's and
the exclude compiler's grammar. hodd-repo cannot share it at all.

**Right shape.** Split out a small portable crate (say `hodd-winpath`) with no Windows
dependencies: `ParsedPath`/`parse`/`PathError`, verbatim prefixing, drive-prefix predicates,
reparse buffer decoding, FILETIME conversion, the ASCII-case helpers, `split_volume_path`.
hodd-vss, hodd-source and hodd-repo all depend on it. hodd-vss keeps the requester, planning,
writer policy and the `ShadowMap`. hodd-source then depends on hodd-vss only for the
`ShadowMap` type (see finding 2 for whether even that should stay). Reach: mechanical moves
across three crates, import churn, no behaviour change; durable.rs gets its long-path fix for
free.

---

## 2. The `ShadowMap` is a contract between two crates owned by one of them, and its answer is re-derived by the consumer

**Shape now.** `ShadowMap::resolve` returns `Resolution::Blocked { mount, reason }`. The only
consumer, `hodd-source/src/resolve.rs`, then needs to know whether the block sits *at* the
queried path or at an ancestor (`Resolved::Blocked::at_entry`). It reconstructs that by counting
backslash-separated names in both strings (`depth(&mount) == depth(&wide)`), with a special case
to skip the `?` of a verbatim prefix. It also renders `reason` with `{reason:?}` into a
`String`, throwing away the enum. Separately, `win_path::ResolvedPath` / `resolve_path` is a
second, `PathBuf` flavoured copy of `Resolution` that only `tests/windows.rs` uses. Then
hodd-source's `Resolved` is a third shape of the same answer.

**Cost.** The map knows exactly how many components it consumed when it hit the edge (it
computes `consumed` and `rel_len`), but forgets it and makes the walker re-derive the fact from
spelling. That re-derivation is fragile in the way the comment admits (it depends on `mount`
differing from the query only in drive-letter case, and on the verbatim `?` rule). Three types
for one answer, one of them test-only. The stringly `reason` means status and journal can
never branch on why something was blocked.

**Right shape.** `Resolution::Blocked { mount, reason, at_entry: bool }` (or `depth`) computed
inside `resolve`, delete `ResolvedPath`/`resolve_path` (the test can convert), and have
hodd-source's `Resolved::Blocked` carry `BlockReason` (behind a source-owned enum if hodd-source
should not name a VSS type). Better still, invert ownership: define the resolver result type in
hodd-source (it is the walker's contract: read here / do not descend / outside) and have
`ShadowMap` produce it directly, so there is one type. Reach: path.rs resolve, resolve.rs,
tests/windows.rs.

---

## 3. Root identity is discovered three times, in two crates, with three algorithms

**Shape now.**
- `hodd-source/src/roots.rs` parses config roots with `hodd_vss::path::parse`, corrects casing
  (`canonical_spelling`), and detects aliases by file-id chains (`check_aliases`).
- `SnapshotSet::for_paths` takes `&[impl AsRef<Path>]`, re-encodes to UTF-16 and runs `parse`
  again on the worker thread.
- `win/volume.rs::discover` opens each root no-follow, rejects reparse roots and remote drives,
  and derives (volume GUID, rel) from `GetFinalPathNameByHandleW`.
- `ShadowMap::resolve` parses every walker query again and re-selects the root by longest
  matching original on every call.

**Cost.** Each layer has its own idea of "the root": hodd-source's alias detection uses file
ids, hodd-vss's uses handle-derived volume paths, and the map uses textual originals. They agree
only by convention. A root that hodd-source canonicalised to one spelling and hodd-vss
discovered under another produces a map whose `original` components do not match what the
walker queries, and the symptom is `Resolution::Outside` ("treated as a bug") at run time. The
reparse-root and remote-drive checks live only in the VSS path, so `vss = "off"` and `preferred`
fallback runs never perform them.

**Right shape.** One root-discovery step, run once in the supervisor before VSS mode is
decided, producing a `DiscoveredRoot { original: ParsedPath, volume, rel, file_id }` list. The
alias check, the reparse/remote checks, and the VSS planner all consume that list;
`SnapshotSet::for_paths` takes `&[DiscoveredRoot]` (or the planner's `SourceRoot`) instead of
raw paths. The discovery code is Win32, not COM, so it belongs with the path crate of finding 1
or in hodd-source, not in the requester. Caveat to keep: hodd-vss currently re-discovers inside
the worker after COM setup, immediately before planning, which narrows the window for a
namespace change. A single discovery plus the existing post-snapshot edge verification
(`verify_edges`) and the root-at-mount check in `resolve` is enough to keep that safety.

---

## 4. The library carries a policy surface its only consumer never touches

**Shape now.** `SnapshotOptions` exposes `MountPolicy::{Include, Block}`,
`UnsupportedVolume::{Fail, Skip}`, `ComSecurity::{LocalRequester, HostManaged}`, `retries`,
`phase_timeout`, `with_timeout` and `with_timeout_cap`. hodd sets only the writer policy and
`with_timeout_cap`; config has no key for mounts, unsupported volumes, retries or COM security.
Grep shows `Block`, `Skip` and `HostManaged` used only in unit tests. Yet these knobs reach all
the way through: `BlockReason::{MountPolicy, VolumeSkipped, VolumeUnsupported}` exist in the
serialized map, `PlannedVolume::skip_reason`, `Plan::skipped`, `SnapshotSet::skipped`, the
"volume not snapshotted" warning in hodd's provider, the `NothingToSnapshot` error (reachable
only under `Skip`), the `skip_reason` field on every `VolumeEntry`, and the
`device.is_none()` branches in `resolve`.

**Cost.** Roughly a third of the planner and resolver branches serve configurations that
cannot occur in production. They are tested on Linux, which makes them look load-bearing, but
they widen the serialized contract, the error enum and the status vocabulary. A skipped volume
in a backup tool whose contract is "everything under the roots" is a policy decision that
should be made deliberately in config if ever, not latent in a library default.

**Right shape.** Decide: either expose `vss-mounts` / `vss-unsupported-volumes` in config (and
then document them), or delete the variants. If deleted: `VolumeEntry.device` becomes
non-optional for every volume in the map except blocked-edge children (which need not be in the
map at all), `BlockReason` shrinks to `MountChanged`, `Plan::skipped` and
`SnapshotSet::skipped` go, and `NothingToSnapshot` goes. `ComSecurity` collapses to the
one-time call (hodd is the host). `retries` and `phase_timeout` become constants. The library
then describes what hodd does, which matches the project rule that there is one consumer and no
compatibility to keep. Reach: types.rs, plan.rs, path.rs, requester.rs, hodd vss.rs, and a
simpler wire form for the map.

---

## 5. The release path stacks two threads to get one timeout, and leaks to avoid a wrong Drop

**Shape now.** `SnapshotSet` owns a worker thread (needed: COM MTA confinement). Its
`complete`/`abort` send a command and then `join()` the worker, unbounded. Because that join
can hang in COM, hodd's `vss::release` spawns a *second* thread (`vss-release`) whose only job is
to call the blocking `complete`/`abort` so the supervisor can `recv_timeout` on it. This second
thread is the reason `Release::SpawnFailed` exists, the reason the deadline is threaded into
two places, and the reason `Release::Unfinished` leaves a helper thread behind. Separately,
`SnapshotSet::drop` means "abort", which is the wrong operation after a repository commit, so
the supervisor uses `std::mem::forget(set)` on the `Box<dyn ShadowSet>` to keep the worker
blocked forever on `recv` and the set alive until process exit. That works only because
leaking the `Sender` happens to keep the worker parked; nothing in either type says so.

**Cost.** Two layers each solve half of "bounded, non-joining release". The library's own
documentation already says the join can hang ("Do not join: a join can hang in COM" in
`Drop`), yet its happy path joins. The `forget` idiom is a correctness-critical behaviour
expressed as a leak; a refactor that, say, wraps the set in an `Arc` or adds a Drop to `Real`
would silently turn "leave it alive" into "AbortBackup after commit".

**Right shape.** Make the library's finish API bounded and explicit:
`complete(deadline) -> Result<Completion, Unfinished>` and `abort(deadline)`, implemented by
sending the command plus a reply channel and `recv_timeout`-ing on the reply; the worker is
detached, never joined on the hot path. Add an explicit `SnapshotSet::leave(self)` (documented:
keep the set until process exit, never abort) instead of `mem::forget`. Then hodd's
`release_until` loses its helper thread, `SpawnFailed` disappears, and the close-deadline poll
loop becomes a loop over the reply channel. Reach: win/mod.rs, worker.rs, hodd vss.rs,
supervisor `release_vss`, and the `ShadowSet` trait.

---

## 6. `Session` cleanup state lets invalid states be written, and `complete` writes one on purpose

**Shape now.** `Session` tracks obligations with `components: Option<_>`,
`prepare_attempted: bool`, and `creation: Creation { NotAttempted, Unresolved, Succeeded,
Failed }`. `teardown` derives "should I AbortBackup" from the bool and "should I DeleteSnapshots"
from `creation`. `worker::complete` disarms the session by setting `prepare_attempted = false`
and `creation = Creation::Failed` - i.e. it records that creation *failed* after a successful
snapshot, purely so `teardown` skips deletion it already did. `delete_set` meanwhile reads
`creation == Succeeded` to decide whether `VSS_E_OBJECT_NOT_FOUND` is acceptable.

**Cost.** `Creation` means "what happened to DoSnapshotSet" in one place and "is deletion still
owed" in another; overloading it is exactly how a later change makes `delete_set`'s
not-found leniency or teardown's skip wrong. Two independent flags plus an Option allow
combinations no sequence produces (e.g. `creation = Succeeded` with `prepare_attempted =
false`). This is the code that decides whether shadow copies leak on the server, and it is
only clippy-checked.

**Right shape.** Model the obligations, not the history: `Obligations { abort: bool, delete:
Delete { None, Owed { verify_absence: bool } } }`, or a typestate (`Started`, `Prepared`,
`Created`, `Finished`) where each transition consumes the previous state and `Drop` on each
does the right cleanup. `complete` then transitions to `Finished` rather than lying about
creation. Because the state machine is pure, it can be made portable and unit-tested on Linux
against a fake `IVssBackupComponents` trait, the same way `plan` is tested against
`FakeTopology` and `retry` against scripted attempts. Reach: worker.rs, requester.rs.

---

## 7. The requester sequence is not testable off Windows, though everything around it is

**Shape now.** Planning (`Topology` trait), retry, and writer verdicts are portable and tested.
`requester::steps` - the ordering of InitializeForBackup, inventory, plan, StartSnapshotSet,
AddToSnapshotSet, Prepare (arming abort), status check, DoSnapshotSet (arming deletion), status
check, properties, edge verification - and `worker::complete` call COM directly.

**Cost.** The parts with the most failure paths (which cleanup is armed at which step, what a
timed-out Prepare leaves, whether a writer-verdict failure after DoSnapshotSet deletes the set)
are exactly the parts with no tests that run. `tests/windows.rs` has one fault hook
(`fail_after_prepare`), compiled behind a feature into the production crate.

**Right shape.** Put a narrow trait over the requester calls hodd actually makes (about a dozen
methods, returning `HResult` and `WaitOutcome`), implement it for `IVssBackupComponents` in
`win/`, and move `steps`, `complete`, `teardown` and `delete_set` into portable code generic over
that trait. A scripted fake then replaces the `fault-injection` feature entirely and covers every
arming point on Linux. `com::wait`'s outcome classification is likewise pure over three HRESULTs
and can move with it. Reach: most of `win/requester.rs`, `win/worker.rs`, `win/com.rs`, `fault.rs`
deleted.

---

## 8. Writer verdicts are computed, then partially recomputed and stamped back on

**Shape now.** `decide` returns `Verdict { fatal, warnings }` of `WriterFinding`. The requester
applies it twice through `apply_status` and once inline for `Phase::Inventory` (a duplicate of
`apply_status` with `NotCollected`). After both phases it calls `warned_instances` to collect
GUIDs from the warnings and mutates each `WriterStatus.consistency_unverified`. Both a public
`Verdict::warned_instances` and a crate `warned_instances` exist. `WriterStatus` therefore has a
field that is false when gathered and only becomes meaningful after a later pass. hodd then
filters `set.writers()` through `phase_is_creation`, although `writers()` only ever holds Prepare
and Snapshot statuses (inventory never yields statuses, Complete comes back separately), so the
filter is a no-op. `raw_state` duplicates what `WriterState::Other(i32)` already carries.

**Cost.** Small, but it is the typical "re-derive the same thing in several places" shape: the
fact "this writer's data may be inconsistent" is known inside `decide` and reconstructed by GUID
lookup outside it. `decide` and `Verdict` are public API no consumer outside the crate calls.

**Right shape.** `decide` returns annotated statuses (status plus its finding, if any) along with
the fatal list; `consistency_unverified` is set where the decision is made, or dropped from
`WriterStatus` and derived by status.json from the finding. Make `decide`/`Verdict` crate-private,
drop `raw_state`, `phase_is_creation`, and the inline Inventory branch. Reach: writer.rs,
requester.rs, hodd vss.rs.

---

## 9. hodd's `vss.rs` flattens structured results into strings at the boundary

**Shape now.** `vss::Created` carries `findings: Vec<String>`, `warnings: Vec<String>`;
`Failure` carries `message: String`, `findings: Vec<String>`; `Finished` carries
`ok: bool, messages: Vec<String>`; `writer_status` stringifies `state`, `phase` and `failure`.
The `Snapshot` list (volume, shadow id, device, creation time) is logged at info in the Windows
provider and then dropped. Consequently `vss-test` can only show the shadow map as a JSON dump
of `u16` arrays (`report::vss_created`), and `Finished::ok` is a hand-computed conjunction
(`notify.is_ok() && deleted && cleanup.is_empty()`) that the supervisor turns into
`Cleanup::Warnings`.

**Cost.** Anything that wants to act on VSS outcomes (exit codes, status.json fields, an event
log category per cause, a retry decision in the supervisor) has to parse English. The shadow
device per volume, the one fact an operator debugging a VSS run wants from `vss-test`, is not in
the result type at all. The fake provider mirrors the strings, so tests assert on text.

**Right shape.** Keep the structure to the edge where it is rendered: `Created` carries
`Vec<Snapshot>` and typed findings; `Finished` carries `Completion`-shaped data (notify result,
deletion outcome, cleanup issues) and computes `ok()` as a method. Since the provider trait
exists only so the supervisor's mode logic runs on Linux, its types can be hodd-vss's portable
types directly (they are already portable). Render to strings in `status`/`report` only. Give
`ShadowMap` a human `Display` (root -> volume -> device, edges with state) for `vss-test`.
Reach: hodd vss.rs, report.rs, supervisor.

---

## 10. Time is passed as a `Duration` into create and as an `Instant` into complete

**Shape now.** The supervisor computes `timeout = soft_deadline - now`, passes a `Duration`;
`vss-test` passes `Duration::MAX` as a sentinel (`with_default_timeout`) that the library
`min`s against its own 600 s default; the library rebuilds an `Instant`-based `Budget` from it
inside the worker after COM setup (so thread spawn and COM init are outside the budget).
`complete` instead takes an `Instant`, and `Budget::until` converts it back. hodd's release
clamps a `Duration::MAX`-like timeout to "a year from now".

**Cost.** Two conventions for one concept, a sentinel value, and a budget start point that
silently excludes setup time. Each conversion is where a "close deadline vs. cap" bug hides.

**Right shape.** Deadlines are `Instant` everywhere: `for_paths(roots, deadline, policy)` and
`complete(deadline)`; the library's defaults become `min(deadline, now + 600s)` computed at the
call, before spawning. Per-phase limits are a constant fraction or the remaining time. Reach:
types.rs, com.rs `Budget`, hodd vss.rs `Options`.

---

## 11. The Linux fake provider is compiled into the production binary and driven by environment variables

**Shape now.** On non-Windows, `vss::system()` returns `fake::FakeSpec::from_env()`, reading
`HODD_FAKE_VSS`, `HODD_FAKE_VSS_SHADOW` and `HODD_FAKE_VSS_LOG`. It is not test-gated: a real
Linux deployment of hodd honours these variables, can be told to read the first root from an
arbitrary directory (`HODD_FAKE_VSS_SHADOW`), and to append to an arbitrary file.

**Cost.** Test plumbing as production behaviour; a stray environment variable changes what a
backup reads while still labelling the run `vss: "used"`. On Linux the honest answer to `vss =
"required"` is "VSS unavailable", and that is what the unset case does - the rest is only for
the end-to-end tests.

**Right shape.** Gate the fake behind a cargo feature the e2e tests enable (or a hidden CLI
flag that only the test harness passes), so the default Linux build's provider is a constant
"unavailable". Reach: hodd vss.rs, the e2e test build configuration.

---

## 12. vss-bindgen derives the portable HRESULT table by text-scraping its own Rust output

**Shape now.** `names_table` splits the generated `bindings.rs` on `;`, looks for
`pub const NAME:` and `HRESULT(`, and hard-codes which three names (`S_OK`,
`VSS_E_SNAPSHOT_SET_IN_PROGRESS`, `VSS_E_WRITERERROR_RETRYABLE`) are exported as named constants
besides appearing in the table. The `VSS_WS_*` values are scraped the same way. The FILTERS
list mixes "bindings we call" with "constants we only want names for".

**Cost.** A `windows-bindgen` formatting change (e.g. a different cast spelling than `as _`, a
const emitted as a typed newtype) breaks the scraper silently or noisily; the drift test
catches it only after the fact. Adding a constant the portable code needs means editing a
`matches!` inside the generator. The coupling "portable code needs constant X" is expressed in
the generator, far from the code that needs it.

**Right shape.** Drive both outputs from one declared list in the generator (`EXPORTED: &[&str]`
next to `FILTERS`), and read values from the Win32 metadata (`windows-metadata` crate, which
bindgen already depends on) instead of from formatted Rust. Lower priority than the rest: it
works today and is guarded by the drift test.

---

## Lateral observations

- **`ShadowMap` wire form.** Every component is serialized as a JSON array of `u16`. It is
  lossless and validated on deserialize (good), but makes the job file and `vss-test` output
  unreadable. A WTF-8 / escaped-string encoding of each component would be equally lossless.
- **`SnapshotSet::for_paths` re-parses after the caller already parsed.** If finding 3 is not
  taken, at least take `&[ParsedPath]` so the two crates cannot disagree on grammar.
- **`edge_spellings` re-implements `resolve`'s root selection and prefix walk** to recover the
  operator spelling of a mount for one warning message. It is a second traversal that must
  stay in lockstep with `resolve` (its own comment says so). Recording the operator spelling on
  the edge during planning (the planner walks from roots and knows it) removes the twin.
- **`security()` caches the first `CoInitializeSecurity` result in a process-wide `OnceLock`**,
  including a failure, with a comment that hodd creates one set per process. That is true today;
  if a second set per process ever appears (say a retry at the supervisor level), the cached
  failure is replayed. Moving the call into hodd's `main` (hodd is the COM host) makes the
  invariant structural, and removes `ComSecurity` (see finding 4).
- **`worker::run` returns `Exit::Aborted(Ok(()))` when the ready send fails** (caller gone)
  and when the command channel disconnects, even though teardown issues were only logged. The
  value is never observed (nobody joins in those paths), so `Exit` could shrink to the two
  variants that are read.
- **`Error` carries `attempts`, `prior_failures` and `retry_skipped_for_budget` on every error,**
  including errors that never went through the retry loop (cleanup errors, worker-lost). A
  `CreateError { last: Error, history: RetryHistory }` returned only from `for_paths` would keep
  retry bookkeeping out of the general error type.
- **Doc of record gap.** README.md says almost nothing about VSS behaviour (only the
  `vss = "required"` config line); the crate-level doc in `hodd-vss/src/lib.rs` is the real
  specification of the walker contract. That contract binds hodd-source, so it belongs in
  `reference/` (or the crate README), not only in a rustdoc header. Here the code is right and
  the documents are missing.
