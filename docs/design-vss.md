# hodd-vss: design

A Windows VSS *requester* crate. It creates a writer-coordinated (`VSS_CTX_BACKUP`,
`VSS_BT_COPY`, non-component mode) shadow copy set of the volumes that hold a list of
source roots, resolves original paths to shadow paths, reports writer status, and tears
the set down. It reads no file data itself. Background and requirements:
`~/Projects/mgmt/docs/backup-tool-research.md` §3, §5, §6.

What it promises: a writer-coordinated filesystem snapshot of the selected volumes. It
does not promise application-level backups: no component selection, so VSS-based database
restore is not offered, and SQL Writer's copy-only semantics are documented for component
mode only. `VSS_BT_COPY` is the requester's *declared* backup type; whether SQL Server
still writes msdb backup-history rows in non-component mode is not guaranteed (check on
the first Windows run). Native
`BACKUP DATABASE ... WITH COPY_ONLY` stays the database recovery path (research §7).

Decisions were argued with codex (several rounds, sessions recorded by hrafnar); §11 lists
where the first draft was wrong and what is still open.

Support matrix for v0.1: native x86_64 Windows Server 2019 and 2022 (the deployment).
Other Windows versions and aarch64 are untested, not refused.

## 1. Licence and provenance

- Crate licence: `MIT OR Apache-2.0` (matches windows-rs).
- restic `internal/fs/vss_windows.go` (BSD-2-Clause) may be ported. If code is taken (not
  only ideas), carry restic's full BSD-2 notice (copyright, conditions, disclaimer) in
  `crates/hodd-vss/NOTICE` and reference it from the crate README. Preferred: build the
  HRESULT name table from the generated metadata constants (§2.2), which needs no port.
- mapache, pbsgui (GPL-3.0), voltpods (AGPL), Fenrir (no licence): read for behaviour only.
  Nothing may be copied or closely paraphrased from them.

## 2. Bindings

### 2.1 Strategy

`IVssBackupComponents` is not in the `windows` crate but is in the Win32 metadata bundled
with `windows-bindgen` (checked: `Windows.Win32.winmd` contains `IVssBackupComponents`,
`IVssBackupComponentsEx2..4`, `IVssAsync`, `CreateVssBackupComponentsInternal`,
`VssFreeSnapshotPropertiesInternal`, `VSS_SNAPSHOT_PROP`, `VSS_WRITER_STATE`, the
`VSS_E_*`/`VSS_S_ASYNC_*` constants, and every Win32 helper used below). Decision:

- Generate the requester's VSS and COM surface (the VSS interfaces, the `vssapi.dll` and
  `ole32.dll` entry points, the HRESULT constants) with `windows-bindgen`, whose runtime
  is `windows-core`. No `windows` crate, no hand-written vtables.
- Plain Win32 calls (file, volume and process APIs) come from `windows-sys`, as in every
  other crate of the workspace: one declaration and one `HANDLE` per call across the
  workspace, with the constants typed as the SDK types them. The `generated-imports` text
  rule in `brokkr.toml` fails a generated import from any other DLL.
- Dependency versions and generation inputs are owned by the workspace and package
  manifests. The research clone is a reference only; use the selected generator and its
  checked-in output as the API authority.
- The crate does not claim an MSRV until a package-scoped Windows build has passed; its
  manifest is the source of truth for any declaration. The generator is a separate host
  tool, so its requirements are maintained with that tool and the workspace.
- Generated code is **checked in** at `crates/hodd-vss/src/win/sys/bindings.rs`. No
  `build.rs`: the crate builds without bindgen, docs.rs works, binding changes show up in
  review. `Cargo.lock` is committed (pins bindgen's metadata dependencies).
- Start with the base `IVssBackupComponents` and `IVssAsync`; select `Ex2..4` methods only
  when a feature needs them.

### 2.2 Invocation

The filters and formatting choices are defined in `tools/vss-bindgen/src/lib.rs`; the
currentness check lives in `tools/vss-bindgen/tests/current.rs`. Generated files are
checked in with hodd-vss. Regenerate them with `brokkr run vss-bindgen`; the generator
formats its output with the workspace rustfmt settings and fails if rustfmt does.

Besides the HRESULT name table, the generator writes into `src/hresult_names.rs` the
named constants portable code compares against (writer states and the few HRESULTs it
tests for by name), taken from the same metadata, so portable code never repeats a
numeric value from the bindings. The table refers to those constants where they exist.
Which names get a constant is chosen in `names_table` in the generator.

Metadata quirk: `DeleteSnapshots` and `IsVolumeSupported` declare their out parameters
`*const`; callers pass `(&raw mut x).cast_const()`.

Use qualified names for metadata names the generator reports as ambiguous. Keep the current
selected names, output layout and formatting behavior in the generator implementation.

### 2.3 Building on Linux

Windows code is `#[cfg(windows)]`; `path`, `error`, `writer::decide`, `plan` and the
`retry` loop are portable. The
lint-only brokkr sweep checks Windows code from Linux; its package, feature and target
settings are maintained in `brokkr.toml`. It does not run that code.

Clippy runs it with `--all-targets`, so `tests/windows.rs` is linted as well. Helpers in
the portable modules that only the requester uses (`plan`, `retry`, parts of `path`) are compiled
on Windows or for tests only (`#[cfg(any(windows, test))]`), so their Linux unit tests
still run while a non-test Linux build does not carry them as dead code.

Needs `rustup target add x86_64-pc-windows-msvc`. clippy/rustdoc do not link, so no MSVC
linker or import libraries are needed (`windows-link` uses `raw-dylib` anyway). The
generator test stays on the host target. A native Windows build/run (§10) is still
required to prove DLL exports and COM behaviour. `[package.metadata.docs.rs]
default-target = "x86_64-pc-windows-msvc"` so the requester API is documented.

## 3. Threading and COM

All COM work runs on **one dedicated worker thread** per `SnapshotSet`, spawned by
`create`. The public handle holds no COM pointers: it holds the results (plain data), a
command `Sender`, and the `JoinHandle`. This lets STA or non-COM host threads (tokio) use
the crate and confines requester, async objects and teardown to one thread.

Worker start:

1. Native-only runtime policy (a project decision, broader than VSS's documented
   restriction on 32-bit requesters): `IsWow64Process2(GetCurrentProcess(), &mut proc,
   &mut native)`. Call failure → `ErrorKind::Win32 { op: "IsWow64Process2" }`; `proc !=
   IMAGE_FILE_MACHINE_UNKNOWN` (running under any WOW layer, including x64 emulation on
   ARM64) → `ErrorKind::NotNative`. Native x64 and native aarch64 are accepted (aarch64
   untested). Static import floor: Windows 10 / Server 2016 version 1709; the project's
   floor is Server 2019 anyway.
2. `CoInitializeEx(None, COINIT_MULTITHREADED)`. `S_OK` and `S_FALSE` are both balanced by
   `CoUninitialize` in a guard that drops after every interface is released.
   `RPC_E_CHANGED_MODE` (cannot happen on our fresh thread) → error.
3. COM security, per `SnapshotOptions::com` (no default; the caller must choose):
   - `ComSecurity::LocalRequester`: `CoInitializeSecurity(null SD, -1, None, None,
     RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_IMP_LEVEL_IDENTIFY, None, EOAC_NONE, None)`,
     Microsoft's documented profile for a requester on local volumes. Process-wide, so
     done at most once per process through a `static OnceLock<HRESULT>`, run on the
     COM-initialised worker before the requester is created. `S_OK` → ok;
     `RPC_E_TOO_LATE` → warning "COM security already fixed by the process; policy
     unknown" (writer callbacks may then fail with access-denied events); other → error.
   - `ComSecurity::HostManaged`: do nothing; the host already called it.
   - No remote-share preset (`IMPERSONATE` + static cloaking, restic's choice) until a
     need appears.

## 4. Requester sequence

### 4.1 Create

Budget: `deadline = Instant::now() + opts.timeout()` (monotonic) for the whole create
including retries. Each async wait gets `min(opts.phase_timeout(), deadline - now)`,
clamped below `INFINITE`; the budget is checked before every step, including each
synchronous writer-metadata and writer-status call. The budget is soft: synchronous
calls, `Cancel` and cleanup can overrun it. A caller that needs a hard deadline must put
the requester in a child process.

Cleanup state lives in a worker-owned guard (`struct Session { components, set_id,
prepare_attempted: bool, creation: Creation }` with a `Drop` that runs the abort path if
not disarmed), so an unwind after Prepare still reaches abort and release.
`enum Creation { NotAttempted, Unresolved, Succeeded, Failed }`: set to `Unresolved`
*before* calling `DoSnapshotSet`; `Succeeded` only when the wait outcome is `Finished`;
`Failed` only when `QueryStatus` (or `Cancel`) reported a definite operation failure HRESULT
or `VSS_S_ASYNC_CANCELLED`; every ambiguous result (`Wait`/`QueryStatus` call failure,
unknown `Cancel` result, contradictory results) leaves it `Unresolved`.

| # | Call | On failure |
|---|---|---|
| 1 | `CreateVssBackupComponentsInternal(&mut p)` → `IVssBackupComponents::from_raw` | `E_ACCESSDENIED` → `ErrorKind::AccessDenied`; else `Com` |
| 2 | `InitializeForBackup(&BSTR::new())` | release |
| 3 | `SetContext(VSS_CTX_BACKUP)` (the default; explicit for intent) | release |
| 4 | `SetBackupState(false, false, VSS_BT_COPY, false)` | release |
| 5 | `GatherWriterMetadata` → `wait` | release |
| 6 | Inventory: `GetWriterMetadataCount`; per i `GetWriterMetadata(i, &instance_id, &examine)` → `examine.GetIdentity(...)` (instance id, class id, name) → drop `examine`; then `FreeWriterMetadata`. `writer::check_inventory(policy)`: every required selector must match ≥1 instance | release; `ErrorKind::Writers { phase: Inventory }` |
| 7 | Per volume (§6 plan): `IsVolumeSupported(GUID_NULL, vol, &mut supported)`. COM failure → error; `false` → `Unsupported` per `opts.unsupported` | release |
| 8 | Plan empty (none requested, or all skipped) → `ErrorKind::NothingToSnapshot` | release |
| 9 | `StartSnapshotSet(&mut set_id)` | `VSS_E_SNAPSHOT_SET_IN_PROGRESS` → retry (§4.4); else release |
| 10 | Per volume `AddToSnapshotSet(vol, GUID_NULL, &mut snap_id)` | release (no abort: writers have seen no Prepare yet) |
| 11 | `prepare_attempted = true`; `PrepareForBackup` → `wait` | abort path |
| 12 | `check_status(Phase::Prepare)` | abort path |
| 13 | `creation = Unresolved`; `DoSnapshotSet` → `wait` → `creation` per the rules above | abort path |
| 14 | `check_status(Phase::Snapshot)` | abort path |
| 15 | Per snapshot **id** (not set id): `GetSnapshotProperties(snap_id, &mut prop)`; copy `m_pwszSnapshotDeviceObject` into an owned `Vec<u16>` + `\` and `m_tsCreationTimestamp` (100 ns ticks since 1601 UTC, checked conversion to `SystemTime`); `VssFreeSnapshotPropertiesInternal(&mut prop)` in a guard | abort path |

`IVssExamineWriterMetadata::GetIdentity` is selected explicitly in the filter list: bindgen
emits interfaces reached only through signatures as name-only declarations.

Then the worker sends `Ok(CreateResult)` to the caller and blocks on the command channel.

**Abort path** (any failure with `prepare_attempted`, `abort()`, `Drop`, or a disconnected
channel): `AbortBackup()` (even if VSS may already have sent Abort to writers); then if
`creation != NotAttempted && != Failed`: `DeleteSnapshots(set_id, VSS_OBJECT_SNAPSHOT_SET,
TRUE, &mut deleted, &mut nondeleted)`; then release the requester; then CoUninitialize.
Errors here become `CleanupIssue`s attached to the primary error, never replace it.

### 4.2 Finish

The caller signals completion **after its backup is committed to the destination**, not
after reading.

`complete(self, deadline)`: steps 1 and 2 share one finish budget that ends at the
caller's `deadline` and nothing else (hodd passes its release watchdog's). It reads none of
the create options: the create's `timeout` is often capped by the time left in the
caller's run, and the per-operation `phase_timeout` would cancel `BackupComplete` while
the caller still allows it time. Each step may use all of the budget that is left, so a
slow `BackupComplete` can leave nothing for step 2. The budget is soft like the create
budget: it sizes waits and gates starting a step; synchronous calls, `Cancel` and teardown
can overrun it. An expired finish budget can skip writer-status collection (step 2
reports it unavailable); deletion and release (steps 3-4) still run. A deadline already
past when the worker receives the command never starts `BackupComplete`: step 1 reports
`Timeout { op: "BackupComplete", cancel: None }` and takes the definite-failure path
(`AbortBackup`, then 3-4). The caller's commit stands; writers just never hear of it.

1. `BackupComplete` → `wait`. Three outcomes:
   - `Finished`: go to 2.
   - definite failure (`Failed`, `Cancelled`, or the call itself failed): best-effort
     `AbortBackup`, skip 2, go to 3.
   - `TimedOut`/`Ambiguous`: no further writer calls (no abort, no status), go to 3.
2. `check_status(Phase::Complete)`: diagnostics only, never fatal (also advances writer
   session state on old Windows). Its result is `StatusReport::Collected(Vec<..>)` or
   `StatusReport::Unavailable(Error)`, never an empty list standing in for a failure.
3. `DeleteSnapshots(set_id, VSS_OBJECT_SNAPSHOT_SET, TRUE, ...)`: explicit, so a leftover
   shadow (diff area on a server) shows up in the report. Deletion is sequential and stops
   at the first failure even with `TRUE`: record HRESULT, `deleted` count, first undeleted
   id. Never send `AbortBackup` because deletion failed after a confirmed `BackupComplete`.
4. Release (the backstop: `VSS_CTX_BACKUP` sets are auto-release), CoUninitialize, join.

A failed `BackupComplete` call or wait still runs steps 3-4. Result: `Completion`
(§7) carrying `notify: Result<(), Error>`, writer statuses, and `cleanup`.

`abort(self)`: send Abort, join, return the abort-path result.

`Drop` (neither called): send Abort and **do not join** (a join can hang in COM, also
while unwinding). The worker cleans up on its own; a dropped `Sender` is treated as Abort.
With no caller left to receive them, the detached worker logs cleanup issues with
`log::warn!`.
Documented: Drop cleanup may finish after the handle is gone, and process exit is the
last backstop (it releases the requester, which deletes the auto-release set).

### 4.3 Waiting on `IVssAsync`

`wait(async, op, phase_deadline) -> Result<WaitOutcome, Error>` where `phase_deadline`
is fixed *before* the initiating call: `min(now + phase_timeout, budget_deadline)` for
the create budget in §4.1, `budget_deadline` alone for the finish budget in §4.2. The
wait gets `phase_deadline - now` (clamped below `INFINITE`). If the budget is already gone
before a step starts, the step is not started: `Timeout { op, cancel: None }`.

`enum WaitOutcome { Finished, Failed(HResult) /* definite */, Cancelled,
TimedOut { cancel: CancelResult }, Ambiguous { call: &'static str, hr: HResult } }`
`enum CancelResult { Cancelled /* S_OK */, AlreadyCancelled /* VSS_S_ASYNC_CANCELLED */,
Finished /* VSS_S_ASYNC_FINISHED */, OperationFailed(HResult), Unknown(HResult) }`

1. `hr = async.Wait(ms)`; call failure → `Ambiguous { call: "Wait" }`.
2. `async.QueryStatus(&mut status, null)`; call failure → `Ambiguous { call: "QueryStatus" }`.
3. `status`:
   - `VSS_S_ASYNC_FINISHED` → `Finished`.
   - `VSS_S_ASYNC_CANCELLED` → `Cancelled`.
   - failure HRESULT → `Failed(status)`.
   - `VSS_S_ASYNC_PENDING` (budget hit) → `c = async.Cancel()`:
     - `VSS_S_ASYNC_FINISHED`: the operation won the race → `Finished` (continue, still
       subject to the remaining create budget);
     - `S_OK` → `TimedOut { Cancelled }`; `VSS_S_ASYNC_CANCELLED` → `TimedOut {
       AlreadyCancelled }`; a failure HRESULT that is a VSS operation error →
       `TimedOut { OperationFailed(hr) }`; anything else → `TimedOut { Unknown(hr) }`.
       Then one follow-up `QueryStatus` is logged (never changes the outcome: FINISHED
       after `S_OK` is contradictory and stays a timeout).
   - any other success code (none is documented) → `Ambiguous { call: "QueryStatus" }`.
4. The `IVssAsync` is released in a guard.

Mapping to errors: `Failed` → `Async { op, call: "operation", hr }`; `Cancelled` →
`Cancelled { op }`; `TimedOut` → `Timeout { op, cancel: Some(..) }`; `Ambiguous` →
`Async { op, call, hr }`. An outstanding operation after `TimedOut`/`Ambiguous` is not
waited on again: the worker goes straight to the abort path / release (VSS serialises the
calls internally; release is the final settlement).

Logged distinctly: initiating call HRESULT, `Wait` HRESULT, `QueryStatus` HRESULT, the
operation status.

### 4.4 Retry

The whole create is retried with a fresh requester object, only after the previous
attempt's teardown has finished, within the same `deadline`, up to `opts.retries`
(starting value 2), with 5-15 s jittered backoff, when:

- `VSS_E_SNAPSHOT_SET_IN_PROGRESS` (another requester is between Start and DoSnapshotSet);
- every blocking writer failure is `VSS_E_WRITERERROR_RETRYABLE`.

Not retried: `VSS_E_WRITER_NOT_RESPONDING` (Microsoft groups it with serious writer
failures), everything else. Attempt count and prior failures are in the result/error.
A retry is also skipped when its backoff would use up the remaining budget, or when the
budget is gone once the backoff has been slept (the sleep overran it); the error is then
the last real failure and says so (`Error::retry_skipped_for_budget`), so a retryable
failure that was not retried can be told from one that ran out of attempts. The attempt
count counts attempts started, at most `retries + 1`. The loop is the portable
`src/retry.rs` (`run`), handed the attempt, the budget's remaining time, the jitter and the
sleep by the requester, so its decisions are tested on Linux.

Starting values: `phase_timeout = 180 s`, `timeout = 600 s`. Configurable. VSS's own 60 s
(application freeze) and 10 s (provider commit) windows bound the freeze, not the whole
requester run.

## 5. Writers

`check_status(phase)`: `GatherWriterStatus` → `wait` → `GetWriterStatusCount` → per i
`GetWriterStatus(i, &instance_id, &writer_id, &name: BSTR, &state, &failure)` →
`FreeWriterStatus` in a guard that runs even if reading one record fails. A failed status
gather means writer health is *unknown*: that is a failure for required writers and for
`others: Fail`.

Policy (no default; hodd's config decides before the run which writers matter on which
host):

```rust
pub struct WriterPolicy { pub required: Vec<WriterSelector>, pub others: OtherWriters }
pub enum WriterSelector { Class(Guid), Name(String) }   // e.g. SQL Writer class id, "NTDS"
pub enum OtherWriters { Fail, Warn }
```

Evaluation is a pure function, unit-tested on Linux:
`fn decide(policy: &WriterPolicy, phase: Phase, inventory: &[WriterIdentity],
statuses: &StatusReport) -> Verdict { fatal: Vec<WriterFinding>, warnings: Vec<WriterFinding> }`

```rust
pub enum WriterFinding {
    MissingSelector(WriterSelector),                       // no inventory match
    MissingInstance { identity: WriterIdentity, phase: Phase }, // inventoried, absent from status
    Failed(WriterStatus),                                  // failed/unknown state or failure HR
    StatusUnavailable { phase: Phase, error: String },     // GatherWriterStatus failed
}
```

- A required selector must match ≥1 instance in the inventory and every matched instance
  (by instance id) must appear healthy in each phase's status; missing = failed.
- Healthy states per phase: `STABLE` always; `WAITING_FOR_FREEZE` after Prepare;
  `WAITING_FOR_BACKUP_COMPLETE` after Snapshot. After Complete: `STABLE` and
  `WAITING_FOR_BACKUP_COMPLETE` are healthy, failed/unknown states are still *reported* as
  `Failed` findings, but only as warnings (data is committed). `UNKNOWN`, `FAILED_AT_*`, or
  `failure != S_OK` = failed. Raw state and HRESULT are kept.
- Inventory/Prepare/Snapshot: a finding about a required writer is fatal. A finding about
  another writer is fatal with `others: Fail`, a warning with `others: Warn`.
  `StatusUnavailable` follows the same rule, applied to every required writer (all fatal
  if any are required) and to `others`. Fatal → abort path, `ErrorKind::Writers { phase,
  findings }`. With only warnings the set is returned *degraded*: affected writers carry
  `consistency_unverified = true`.
- An inventoried writer that is not required and is absent from a phase's status is a
  `MissingInstance` finding under the `others` rule. `StatusReport::NotCollected` at a
  non-inventory phase is treated like `Unavailable`.
- A failed VSS *operation* (`PrepareForBackup`, `DoSnapshotSet` ...) always fails create,
  whatever the policy; only writer findings are subject to it.

## 6. Volumes and paths

### 6.1 Source roots (discovery, Windows)

For each caller-supplied root (absolute, validated by `path::parse`, §6.3):

1. `CreateFileW(root, 0, FILE_SHARE_READ|WRITE|DELETE, OPEN_EXISTING,
   FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)`.
2. `GetFileInformationByHandleEx(FileAttributeTagInfo)`: the root itself a reparse point
   (junction, symlink, mount folder named directly) → `ErrorKind::RootIsReparsePoint`;
   v1 tells the caller to name the target. Ancestors (`C:\junction\dir`) are resolved by
   the OS; the handle-derived location is authoritative, which is accepted.
3. `GetFinalPathNameByHandleW(VOLUME_NAME_GUID)` → `\\?\Volume{g}\rel`. Split into the
   volume GUID path and volume-relative `rel`. No lexical alias derivation
   (`GetVolumePathNameW` is not used: for `W:\Alias\a` with `W:\Alias` → `C:\Data` it
   returns `C:\` and the prefix substitution is wrong).
4. Remote/UNC/mapped drives: rejected at parse (UNC) or by `GetDriveTypeW` on the original
   drive (`DRIVE_REMOTE`) → `ErrorKind::NotLocal`. `subst` drives resolve through step 3
   to their real volume and are accepted. A local root can still resolve through a remote
   target (an ancestor that is a symlink to a share): step 3 then fails with a Win32
   error, because a share has no volume GUID. Discovery falls back to the opened handle's
   DOS path (`GetFinalPathNameByHandleW(VOLUME_NAME_DOS | FILE_NAME_OPENED)`, the opened
   name so the query does not ask the SMB server to normalize it); if that is an
   extended UNC path (`\\?\UNC\...`) the root is `ErrorKind::NotLocal`. When the fallback
   fails or yields anything else, the original Win32 error from step 3 is returned.

`SourceRoot { original: Vec<u16> /* caller spelling */, volume: VolumeName, rel: Vec<u16> }`.
Snapshot creation is deduplicated by volume GUID, independent of how many roots or
spellings reach it.

### 6.2 Nested mounts

Planning is a worklist of *scopes* `(volume, rel)`: initially one per source root
(`(root.volume, root.rel)`). For each scope, enumerate `FindFirstVolumeMountPointW`/`Next`
on its volume (volume-relative mount folders; `ERROR_NO_MORE_FILES` = end, other errors
fail). Open each enumerated folder without following its final reparse point and query the
handle's normalized volume GUID path. Strip the trailing separator before opening and require
the normalized path to name a folder on the parent volume. An open or normalization error
fails planning. A volume's normalized folders must be prefix-free: a repeated folder is
coalesced, and a folder strictly below another one fails planning with
`ErrorKind::OverlappingMounts`. A stable NTFS topology cannot produce that (a mount reparse
point needs an empty directory, and a folder below a mount lies on the child volume); the
likely cause is the topology changing under enumeration. Keep the normalized folders under the scope's `rel` using exact component
matching so a case-sensitive sibling stays distinct. Each kept folder is an *edge*. Resolve its
target with `GetVolumeNameForVolumeMountPointW(volume + folder)`. If the edge is crossable
(below), the child volume is probed with `IsVolumeSupported` *before* expanding it, and a
supported child adds the scope `(child, "")` (its whole root) to the worklist. So two-hop
mounts are found through the child's own scope, and volumes reachable only through a
blocked or skipped edge are never added. A back-edge (child already on the current
ancestry path) is a plan failure, `ErrorKind::MountCycle` (it cannot occur on a sane
system and silently blocking it would hide data). Mount enumeration happens after step 5
and probing is step 7 of §4.1, done per scope. Per `opts.mounts`:

- `MountPolicy::Include` (default): reachable child volumes are added to the plan; the edge
  is crossable.
- `MountPolicy::Block`: the edge is blocked; resolution under it returns `Blocked`.

An edge whose child is skipped (unsupported, `UnsupportedVolume::Skip`) is also blocked
(`BlockReason::VolumeUnsupported`; a skipped *root* volume reports `VolumeSkipped`).
Planning lives in the portable `src/plan.rs` as a pure function over a `Topology` trait
(mount folders, mount target, `IsVolumeSupported`); the Windows layer implements it on the
live system and the requester.
A child already snapshotted through another root is reused, but the edge's own state still
decides. A source root whose own volume is skipped is not in the map: `resolve` returns
`Blocked { mount: <the root>, reason: VolumeSkipped }` for paths under it (never
`Outside`, which would invite a live read).

Mount enumeration sees the *live* topology, so the crate verifies each crossable edge
**in the parent shadow** during create (after step 15, Windows layer, not the caller):
open `parent_device + folder` with `FILE_FLAG_BACKUP_SEMANTICS |
FILE_FLAG_OPEN_REPARSE_POINT`, `DeviceIoControl(FSCTL_GET_REPARSE_POINT)`, require tag
`IO_REPARSE_TAG_MOUNT_POINT` with a substitute name equal to the expected child
`\??\Volume{g}\`. Missing, changed or unrecognised → the edge becomes
`Blocked(MountChanged)` (warning). Verification is complete before `create` returns, i.e.
before any descendant can be opened. `resolve` at or below a crossable edge returns the
child device path. The walker opens the parent-shadow entry without following the reparse
point to classify it before it descends into the mapped child device. An entry that is an
ordinary directory in the parent shadow (no reparse point; the planned mount was replaced)
is read from the parent shadow, not through the map: the blocked edge only stops a
crossing.

The portable decoder in `hodd-vss::path` bounds both name ranges by the declared
`ReparseDataLength` and returns raw UTF-16 names and any symbolic-link flags.
VSS compares the raw substitute name for mount verification. The source walker uses
the same decoder and prefers the print name when it records a link.

Remaining caller contract (crate docs): reparse points *other* than verified mount edges
are stored as links and never followed in the shadow.

### 6.3 Translation (`path.rs`, portable)

Operates on UTF-16 (`&[u16]`) so ill-formed names round-trip; `&Path` wrappers under
`cfg(windows)`. Tested on Linux with inputs built from `str`.

```rust
pub fn parse(p: &[u16]) -> Result<ParsedPath, PathError>;
pub struct ShadowMap { roots: Vec<RootEntry>, volumes: Vec<VolumeEntry> }
struct RootEntry   { original: Vec<Vec<u16>> /* components */, volume: usize, rel: Vec<Vec<u16>> }
struct VolumeEntry { name: Vec<u16>, device: Option<Vec<u16>> /* None = skipped */,
                     mounts: Vec<(Vec<Vec<u16>>, usize, EdgeState)> }
pub enum EdgeState { Crossable, Blocked(BlockReason) }
pub enum Resolution {
    Shadow(Vec<u16>),                                // \\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN\...
    Blocked { mount: Vec<u16>, reason: BlockReason },// caller must not descend
    Outside,                                         // under no source root
}
pub enum BlockReason { MountPolicy, VolumeSkipped, VolumeUnsupported, MountChanged }
impl ShadowMap {
    pub fn resolve(&self, original: &[u16]) -> Result<Resolution, PathError>;
}
#[cfg(windows)] impl ShadowMap {
    pub fn resolve_path(&self, p: &Path) -> Result<ResolvedPath, PathError>; // PathBuf variants
}
```

Rules:

- The accepted root forms, normalization rules and rejection cases are defined by
  `crates/hodd-vss/src/path.rs`. The parser rejects ambiguous forms such as relative, UNC,
  device-namespace and ADS paths, along with trailing dots or spaces. Its reserved-name
  policy is deliberately narrower than Win32's full DOS-device recognition: source opens
  use extended paths and shadow results use GLOBALROOT paths, which bypass DOS-device
  parsing. Keep the exact names and normalization details with the parser implementation.
- Spellings: the stored `original` is the parsed caller spelling without a trailing
  separator; the spelling used for the no-follow open in §6.1 is `\\?\` + that (so the
  root's last component is the one tested for a reparse point, with or without the
  caller's trailing `\`).
- Root match is component-wise, longest root wins. Drive letter: ASCII case fold. Other
  components: exact (the walker builds paths from the registered root spelling plus names
  it enumerated, so no folding is needed and case-sensitive directories stay correct).
- Shadow path = `device` (owned, one trailing `\`) + root `rel` + suffix; on crossing a
  mount folder within the suffix, continue in the child volume (or return `Blocked`).
  A mount folder of the root's volume at or above `rel` is never crossed: `rel` came from
  the root's handle, so such an edge (planned by another scope sharing the volume's edge
  table) means the namespace changed after discovery. The root and every path that selects
  it resolve to `Blocked(MountChanged)` at the root, as discovery would have refused a
  root that is a mount folder. Operator spellings of edges (`edge_spellings`) follow the
  same rule and credit an edge only to a root `resolve` would select for that spelling. A new ancestor
  reparse point that no scope planned as an edge is not caught here.
  A volume's mount folders are prefix-free (planning and `validate`, which deserialisation
  runs, reject overlap), so each hop has at most one matching edge: from the same starting
  root, a stateless lookup takes the edge the walk crossed. (Roots may overlap in a map, and
  the longest one wins; the walker's own roots never overlap.)
- No reverse translation: the caller keeps the original path alongside the translated one
  for backup identity. (Reverse mapping through "the first alias" loses the spelling.)
- Device paths expire with the set; documented on `Resolution::Shadow`.
- With the `serde` feature, deserialising a `ShadowMap` runs `ShadowMap::validate` and
  fails on an inconsistent map, so `resolve` never indexes out of range on one that came
  from another process.

## 7. Public API

```rust
// lib.rs
pub mod path;                         // parse, ShadowMap, Resolution, PathError: portable
mod error;   pub use error::{Error, ErrorKind, CleanupIssue, HResult};
mod types;   pub use types::*;        // Guid, Phase, WriterState, WriterStatus, options: portable
mod writer;  pub use writer::{WriterPolicy, WriterSelector, OtherWriters, WriterFinding,
                              decide, Verdict};    // Verdict::warned_instances()
pub use path::BlockReason;
#[cfg(any(windows, test))] mod plan;  // §6.2 planning over a Topology trait: internal
#[cfg(feature = "fault-injection")] pub mod fault;   // test hooks (§10)
#[cfg(windows)] mod win;
#[cfg(windows)] pub use win::SnapshotSet;

pub struct SnapshotOptions { /* private: com, writers, timeout (600 s), phase_timeout
    (180 s), retries (2), unsupported (Fail), mounts (Include), and with the
    fault-injection feature fault_injection (off, §10) */ }
impl SnapshotOptions {
    pub fn new(com: ComSecurity, writers: WriterPolicy) -> Self;
    // Builders consume and return Self.
    pub fn with_timeout_cap(self, cap: Duration) -> Self;   // min(current, cap)
    pub fn with_timeout(self, timeout: Duration) -> Self;
    pub fn with_phase_timeout(self, phase_timeout: Duration) -> Self;
    pub fn with_retries(self, retries: u32) -> Self;
    pub fn with_unsupported(self, u: UnsupportedVolume) -> Self;
    pub fn with_mounts(self, m: MountPolicy) -> Self;
    // Getters; phase_timeout() is capped by timeout(). Both bound the create only.
    pub fn timeout(&self) -> Duration;
    pub fn phase_timeout(&self) -> Duration;
    pub fn com(&self) -> ComSecurity;
    pub fn writers(&self) -> &WriterPolicy;
    pub fn retries(&self) -> u32;
    pub fn unsupported(&self) -> UnsupportedVolume;
    pub fn mounts(&self) -> MountPolicy;
}
// The source (crates/hodd-vss/src/types.rs) owns the exact list, including the
// fault-injection builder and getter.
pub enum ComSecurity { LocalRequester, HostManaged }
pub enum UnsupportedVolume { Fail, Skip }
pub enum MountPolicy { Include, Block }

pub struct Snapshot {
    pub volume: String,                // \\?\Volume{...}\
    pub snapshot_id: Guid,
    pub device: PathBuf,               // \\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN\
    pub created: SystemTime,
}
pub struct WriterIdentity { pub instance_id: Guid, pub class_id: Guid, pub name: String }
pub struct WriterStatus {
    pub phase: Phase, pub identity: WriterIdentity,
    pub state: WriterState, pub raw_state: i32, pub failure: HResult,
    pub consistency_unverified: bool,
}
pub enum Phase { Inventory, Prepare, Snapshot, Complete }
pub enum WriterState { Stable, WaitingForFreeze, WaitingForThaw, WaitingForPostSnapshot,
    WaitingForBackupComplete, FailedAtIdentify, FailedAtPrepareBackup, FailedAtPrepareSnapshot,
    FailedAtFreeze, FailedAtThaw, FailedAtPostSnapshot, FailedAtBackupComplete,
    FailedAtPreRestore, FailedAtPostRestore, FailedAtBackupShutdown, Unknown, Other(i32) }

/// GUID in Windows memory layout (Data1..3 little-endian); Display = canonical
/// lowercase `{xxxxxxxx-xxxx-...}`; FromStr accepts with or without braces.
pub struct Guid { pub data1: u32, pub data2: u16, pub data3: u16, pub data4: [u8; 8] }
/// Display: `VSS_E_BAD_STATE (0x80042301)`, unknown names fall back to hex.
pub struct HResult(pub i32);

impl SnapshotSet {                     // Send + Sync: shared access is read-only
    pub fn for_paths(roots: &[impl AsRef<Path>], opts: &SnapshotOptions) -> Result<Self, Error>;
    pub fn set_id(&self) -> Guid;
    pub fn snapshots(&self) -> &[Snapshot];
    pub fn skipped(&self) -> &[(String, BlockReason)];
    pub fn map(&self) -> &path::ShadowMap;
    pub fn inventory(&self) -> &[WriterIdentity];
    pub fn writers(&self) -> &[WriterStatus];   // Prepare + Snapshot statuses
    pub fn writer_warnings(&self) -> &[WriterFinding];
    pub fn warnings(&self) -> &[String];
    pub fn attempts(&self) -> u32;
    pub fn prior_failures(&self) -> &[Error];   // failed attempts that were retried
    pub fn complete(self, deadline: Instant) -> Completion;  // never "fails"; finish budget (§4.2)
    pub fn abort(self) -> Result<(), Error>;
}
pub struct Completion {
    pub notify: Result<(), Error>,              // BackupComplete call/wait
    pub writers: StatusReport,                  // Phase::Complete
    pub deletion: DeletionOutcome,
    pub cleanup: Vec<CleanupIssue>,
}
pub enum StatusReport { NotCollected, Collected(Vec<WriterStatus>), Unavailable(Error) }
pub enum DeletionOutcome {
    Deleted { deleted: i32 },
    Partial { hr: HResult, deleted: i32, first_undeleted: Option<Guid> },
    NotAttempted,                               // e.g. worker lost/panicked before deleting
}

pub struct Error {
    pub kind: ErrorKind, pub cleanup: Vec<CleanupIssue>,
    pub attempts: u32, pub prior_failures: Vec<Error>,
    pub retry_skipped_for_budget: bool,         // §4.4
}
#[non_exhaustive]
pub enum ErrorKind {
    AccessDenied, NotNative, NothingToSnapshot,
    InvalidPath(PathError),
    RootIsReparsePoint { root: PathBuf },
    NotLocal { root: PathBuf },
    MountCycle { volume: String },
    OverlappingMounts { volume: String, folders: Box<(String, String)> }, // outer, inner
    Win32 { op: &'static str, path: Option<PathBuf>, source: io::Error },
    VolumeNotSupported { volume: String },
    Com { op: &'static str, hr: HResult },
    Async { op: &'static str, call: &'static str, hr: HResult },
    Timeout { op: &'static str, cancel: Option<CancelResult> },
    Cancelled { op: &'static str },
    Writers { phase: Phase, findings: Vec<WriterFinding> },
    BadTimestamp { ticks: i64 },                // creation time not representable
    CleanupFailed,                              // abort() whose teardown had issues
    WorkerSpawn(io::Error), WorkerLost,
    WorkerPanicked { message: String },         // the panic payload's text
}
impl ErrorKind { pub fn is_retryable(&self) -> bool; }   // §4.4
pub struct CleanupIssue { pub op: &'static str, pub hr: HResult, pub detail: Option<String> }
```

`thiserror` derives `Display`/`Error` for `ErrorKind` and `PathError`; `Error`'s `Display`
is hand-written (kind + attempt count + a skipped retry + cleanup count) and its
`source()` is the kind's cause. A worker thread that panics is reported with its panic
message (`WorkerPanicked`); when the panic follows a create failure that is already being
returned, it is logged instead. `abort()` returns `Err` with kind `CleanupFailed` and the issues in `cleanup` when
teardown had problems.
The options' fields are private so their invariants (a phase limit within the create
budget, a retry count whose attempt total fits) hold; callers use the builders.
Fault injection is a field of `SnapshotOptions` that exists only with the
`fault-injection` feature, so it applies to the one request (including its retries) made
with those options; there is no process-global fault state.
`VolumePlan` stays internal in v0.1 (`for_paths` is the only entry point); exposing it for
reusable discovery is a later, additive change.

Privileges: the process must be an Administrator or Backup Operator. Reading through the
shadow is the caller's job: `FILE_FLAG_BACKUP_SEMANTICS` is needed to open directory
handles at all; bypassing file ACLs additionally needs the caller to enable
`SeBackupPrivilege`.

## 8. Cargo

Workspace membership, package metadata, dependency versions and features are maintained
in the root `Cargo.toml` and member manifests. hodd-vss package metadata is in
`crates/hodd-vss/Cargo.toml`; the generator is a separate package under
`tools/vss-bindgen`. Use those files for exact declarations.

## 9. Module layout

```
crates/hodd-vss/
  NOTICE                 only if restic code is ported
  src/lib.rs             re-exports, crate docs (walker contract §6.2)
  src/types.rs           Guid, Phase, WriterState, WriterStatus, options     portable
  src/error.rs           Error, ErrorKind, CleanupIssue, HResult + name table portable
  src/path.rs            parse, ShadowMap, Resolution, reparse-buffer parsing portable
  src/plan.rs            scope worklist, Topology trait, fake-topology tests  portable
  src/writer.rs          WriterPolicy, decide()                               portable
  src/retry.rs           §4.4 retry loop and backoff range                    portable
  src/hresult_names.rs   generated, checked in                                portable
  src/fault.rs           fault-injection hooks (feature)                      portable
  src/win/mod.rs         SnapshotSet (handle, channel, Drop)
  src/win/sys/mod.rs     allow-lints + bindings include
  src/win/sys/bindings.rs  generated, checked in
  src/win/com.rs         ComGuard, security OnceLock, wait()
  src/win/worker.rs      thread body, command loop, abort path, cleanup state
  src/win/requester.rs   §4.1 steps, drives retry::run
  src/win/status.rs      inventory + check_status (calls writer::decide)
  src/win/volume.rs      §6.1/§6.2 discovery, wide-string helpers
  tests/windows.rs       #![cfg(windows)] integration tests
tools/vss-bindgen/
  src/lib.rs  src/main.rs  tests/current.rs
```

## 10. Tests

Linux (`brokkr check`):
- `path`: every accepted/rejected form in §6.3, longest match, drive-letter folding,
  exact non-drive components, trailing separator, mount crossing, `Blocked`, `Outside`,
  nested two-hop mount, skipped source root → `Blocked`, junction/mount root spelled with
  and without trailing `\` (parse level), every rejected spelling (`/`, `:` stream, `CON`).
  Planning (scope worklist, edge states, cycle → `MountCycle`, overlapping folders → `OverlappingMounts`) is a pure function over a
  fake mount table and is tested here too.
- `writer::decide`: per-phase healthy states, required missing at inventory, required
  missing from one phase's status, multi-instance class, `others: Fail/Warn`, unknown status.
- `retry::run` over scripted attempts and a fake budget: first success, success after
  retries, non-retryable stop, terminal failure kept out of the prior list, the
  `retries + 1` bound, a backoff equal to the remaining budget skipped, a sleep that
  overruns the budget; the 5-15 s backoff range.
- `HResult` display/fallback, `Guid` layout/format/parse, FILETIME conversion edge cases.
- `bindings_are_current`.
- Windows lint sweep (§2.3).

Windows-only integration coverage is defined by `crates/hodd-vss/tests/windows.rs`. The
tests are ignored, require an elevated disposable VM, and declare their fixture
requirements alongside the cases. This section describes current automated coverage only;
scenarios not present in that source are not claimed as implemented. Tests that inject
faults set them on the `SnapshotOptions` of their own request (`fault-injection`
feature), so one test's faults cannot leak into another running in the same process.

## 11. Review record

First-draft errors corrected after codex review:
- `write_diff()` does not exist in windows-bindgen 0.101 (`write()` returns `()`); drift
  check compares a temp-dir generation instead. The generator needs whatever Rust
  version its pinned release declares (`rust-version` in its manifest); the workspace
  pins the generator and `windows-core` to the same release.
- `VSS_E_*` wildcard in the filter list: bindgen has no wildcards.
- `GatherWriterStatus` right after metadata cannot see writers that failed Identify (they
  drop out); replaced by a metadata inventory.
- Abort was armed at `AddToSnapshotSet`; the writer-abort boundary is `PrepareForBackup`.
- `DoSnapshotSet` failure does not guarantee the set is gone; tri-state creation tracking.
- `VSS_E_WRITER_NOT_RESPONDING` is not retryable.
- `GetVolumePathNameW` prefix substitution is wrong through junction aliases; replaced by
  handle-based `GetFinalPathNameByHandleW(VOLUME_NAME_GUID)`.
- ASCII folding of folder components and reverse translation removed.
- `CoInitializeSecurity` defaulting to a process-wide mutation with dynamic cloaking
  (attributed to vshadow without verification) replaced by an explicit choice and
  Microsoft's local-requester profile (`IDENTIFY`, `EOAC_NONE`).
- `Drop` joining the worker could hang; Drop now signals only.
- Universal `Strict` writer default replaced by an explicit `required` + `others` policy.

Round 3 (final read of the rewrite) found and fixed: an unfounded msdb guarantee;
missing filter symbols (`S_OK`, `IMAGE_FILE_MACHINE_UNKNOWN`, `DRIVE_REMOTE`, share flags,
`IVssExamineWriterMetadata::GetIdentity` ...) and no portable source for HRESULT names;
an unpinned formatter; a WOW64 guard broader than its rationale (now an explicit
native-only policy); creation state not set on every branch and no unwind guard; no
defined transitions when `BackupComplete` fails; writer findings that could not represent
missing or unavailable writers; two-hop mount reachability and skipped roots; the walker
being unable to verify mounts (now verified by the crate via `FSCTL_GET_REPARSE_POINT`);
ambiguous Win32 spellings accepted by the parser; `#[cfg(test)]` hooks invisible to
integration tests.

Resolved arguments (my position held, codex agreed): explicit `DeleteSnapshots` on clean
completion for reporting; refuse a root that is itself a reparse point in v1 while
accepting OS resolution of ancestors.

Open / unverified, to settle on the first Windows run:
- Whether SQL Server writes msdb backup history in non-component `VSS_BT_COPY` mode.
- Whether an outstanding async operation after a timeout settles cleanly on release
  alone (§4.3 assumes so; not documented by Microsoft).
- Whether the toolchain targeted for the eventual MSRV builds the crate on Windows.
