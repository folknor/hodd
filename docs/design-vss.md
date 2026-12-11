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

- Crate licence: `MIT OR Apache-2.0` (matches windows-rs; can go upstream into rustic).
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

- Generate **all** Windows bindings the crate uses (VSS, COM, file/volume APIs) with
  `windows-bindgen`. Runtime dependency: `windows-core` only. No `windows`, no
  `windows-sys`, no hand-written vtables.
- Versions: `windows-bindgen = "=0.101.0"`, `windows-core = "0.101.0"` (windows-rs release
  `101`, 2026-11-30; all windows-rs crates share the number). The cloned `main` under
  `research/` is 0.103.1-dev and has APIs 0.101 lacks (`write_diff`): read the tag, not the
  clone (`gh api repos/microsoft/windows-rs/contents/<path>?ref=101`).
- MSRV: `hodd-vss` declares `rust-version = "1.85"` (windows-core's). `windows-bindgen`
  0.101 needs 1.95; it lives only in the unpublished generator tool, which uses the
  workspace toolchain. The 1.85 claim is only true once a package-scoped Windows build
  with 1.85 has passed; until then leave `rust-version` at the toolchain in use.
- Generated code is **checked in** at `crates/hodd-vss/src/win/sys/bindings.rs`. No
  `build.rs`: the crate builds without bindgen, docs.rs works, binding changes show up in
  review. `Cargo.lock` is committed (pins bindgen's metadata dependencies).
- Start with the base `IVssBackupComponents` and `IVssAsync`; select `Ex2..4` methods only
  when a feature needs them.

### 2.2 Invocation

`tools/vss-bindgen/src/lib.rs`:

```rust
pub const FILTERS: &[&str] = &[
    // VSS requester
    "CreateVssBackupComponentsInternal",
    "VssFreeSnapshotPropertiesInternal",
    "IVssBackupComponents",
    "IVssAsync",
    "IVssExamineWriterMetadata::GetIdentity", // name-only otherwise (reached via signature)
    "VSS_SNAPSHOT_PROP",
    "VSS_OBJECT_TYPE",
    "VSS_BACKUP_TYPE",
    "VSS_SNAPSHOT_CONTEXT",
    "VSS_WRITER_STATE",
    "VSS_S_ASYNC_PENDING", "VSS_S_ASYNC_FINISHED", "VSS_S_ASYNC_CANCELLED",
    // VSS_E_* used by the name table and the retry/error classification. No wildcards in
    // bindgen filters: list them by name (restic's list in vss_windows.go is the checklist).
    "VSS_E_BAD_STATE", "VSS_E_UNEXPECTED", "VSS_E_PROVIDER_VETO", "VSS_E_OBJECT_NOT_FOUND",
    "VSS_E_VOLUME_NOT_SUPPORTED", "VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER",
    "VSS_E_UNEXPECTED_PROVIDER_ERROR", "VSS_E_MAXIMUM_NUMBER_OF_VOLUMES_REACHED",
    "VSS_E_FLUSH_WRITES_TIMEOUT", "VSS_E_HOLD_WRITES_TIMEOUT", "VSS_E_UNEXPECTED_WRITER_ERROR",
    "VSS_E_SNAPSHOT_SET_IN_PROGRESS", "VSS_E_MAXIMUM_NUMBER_OF_SNAPSHOTS_REACHED",
    "VSS_E_WRITER_INFRASTRUCTURE", "VSS_E_WRITER_NOT_RESPONDING", "VSS_E_INSUFFICIENT_STORAGE",
    "VSS_E_VOLUME_NOT_LOCAL", "VSS_E_WRITERERROR_INCONSISTENTSNAPSHOT",
    "VSS_E_WRITERERROR_OUTOFRESOURCES", "VSS_E_WRITERERROR_TIMEOUT",
    "VSS_E_WRITERERROR_RETRYABLE", "VSS_E_WRITERERROR_NONRETRYABLE",
    "VSS_E_WRITERERROR_RECOVERY_FAILED", "VSS_E_WRITERERROR_PARTIAL_FAILURE",
    "VSS_E_WRITER_STATUS_NOT_AVAILABLE", "VSS_E_UNSELECTED_VOLUME", "VSS_E_NOT_SUPPORTED",
    // COM
    "CoInitializeEx", "CoUninitialize", "CoInitializeSecurity",
    "COINIT_MULTITHREADED", "RPC_C_AUTHN_LEVEL_PKT_PRIVACY", "RPC_C_IMP_LEVEL_IDENTIFY",
    "EOAC_NONE", "RPC_E_TOO_LATE", "RPC_E_CHANGED_MODE", "E_ACCESSDENIED", "S_OK", "S_FALSE",
    // files and volumes
    "CreateFileW", "CloseHandle", "INVALID_HANDLE_VALUE", "OPEN_EXISTING",
    "FILE_SHARE_READ", "FILE_SHARE_WRITE", "FILE_SHARE_DELETE",
    "GetFileInformationByHandleEx", "FileAttributeTagInfo", "FILE_ATTRIBUTE_TAG_INFO",
    "FILE_ATTRIBUTE_REPARSE_POINT", "IO_REPARSE_TAG_MOUNT_POINT",
    "DeviceIoControl", "FSCTL_GET_REPARSE_POINT", "MAXIMUM_REPARSE_DATA_BUFFER_SIZE",
    "GetFinalPathNameByHandleW", "VOLUME_NAME_GUID", "FILE_FLAG_BACKUP_SEMANTICS",
    "FILE_FLAG_OPEN_REPARSE_POINT", "GetDriveTypeW", "DRIVE_REMOTE",
    "FindFirstVolumeMountPointW", "FindNextVolumeMountPointW", "FindVolumeMountPointClose",
    "GetVolumeNameForVolumeMountPointW", "ERROR_NO_MORE_FILES",
    // process
    "IsWow64Process2", "GetCurrentProcess", "IMAGE_FILE_MACHINE_UNKNOWN",
];

pub fn generate(bindings: &Path, names: &Path) {
    windows_bindgen::builder()
        .output(bindings)
        .filters(FILTERS)
        .rustfmt("max_width=100")
        .write(); // returns () in 0.101; panics on error
    check_formatted(bindings);                 // rustfmt --check, fails loudly
    std::fs::write(names, names_table(&read(bindings)));
    rustfmt(names);                            // so `brokkr fmt` leaves it alone
}
```

Metadata quirk: `DeleteSnapshots` and `IsVolumeSupported` declare their out parameters
`*const`; callers pass `(&raw mut x).cast_const()`.

Use qualified names (`Windows.Win32.Storage.Vss.VSS_E_BAD_STATE`) for any name bindgen
reports as ambiguous. Default (minimal) style, flat layout, as Microsoft's
`crates/samples/bindgen/vss_backup` (whose sequence stops at `SaveAsXML`: it proves the
constructor and `InitializeForBackup(&BSTR::new())`, nothing more).

- `tools/vss-bindgen/src/main.rs`: `generate("<workspace>/crates/hodd-vss/src/win/sys/bindings.rs")`.
- `tools/vss-bindgen/tests/current.rs` (`bindings_are_current`): generates into
  `env!("CARGO_TARGET_TMPDIR")/bindings.rs` and byte-compares with the committed file
  (normalising CRLF). Bindgen is pure Rust, so this runs on Linux in `brokkr check`.
  Bindgen silently leaves output unformatted if `rustfmt` fails, so after generating, the
  tool runs `rustfmt --edition 2024 --check --config max_width=100` on the output itself and
  fails on a non-zero exit: a formatter failure is reported directly, not as a spurious
  diff. There is no `rust-toolchain.toml`: the workspace uses the default toolchain (the
  only one here with the `x86_64-pc-windows-msvc` std installed); pinning a channel would
  break the lint sweep. Revisit if formatter drift between toolchains ever shows up as a
  spurious diff.
- Portable HRESULT names: the generator also writes `crates/hodd-vss/src/hresult_names.rs`
  (`pub(crate) const NAMES: &[(i32, &str)]`), produced by scanning the selected `VSS_E_*`,
  `VSS_S_*`, `E_*`, `RPC_E_*` constants plus `S_OK`/`S_FALSE` out of the freshly generated
  bindings text (statement-wise: rustfmt wraps long declarations), then rustfmt'd. It is
  portable (no Windows types), so `HResult`'s `Display` works on Linux, and the same drift
  test byte-compares it. Regenerate both with `brokkr run vss-bindgen`.
- `win/sys/mod.rs`: `#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals,
  dead_code, clippy::all)]` + `include!("bindings.rs")` (or `#[path]` module). Lint
  allowances stay on the generated module only; hand-written code gets full lints.

### 2.3 Building on Linux

Windows code is `#[cfg(windows)]`; `path`, `error`, `writer::decide` are portable. A
lint-only brokkr sweep checks the Windows code from Linux:

```toml
[[lint_sweep]]           # brokkr.toml
name = "windows-msvc"
packages = ["hodd-vss"]
target = "x86_64-pc-windows-msvc"
features = ["fault-injection"]   # lint the hooks too
```

Clippy runs it with `--all-targets`, so `tests/windows.rs` is linted as well. Windows-only
helpers in the portable modules (`plan`, parts of `path`) carry
`#[cfg_attr(not(windows), allow(dead_code))]`.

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

Budget: `deadline = Instant::now() + opts.timeout` (monotonic) for the whole create
including retries. Each async wait gets `min(opts.phase_timeout, deadline - now)`, clamped
below `INFINITE`; the budget is checked before every step. The budget is soft: synchronous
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

`complete(self)`:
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

`wait(async, op, phase_deadline) -> Result<WaitOutcome, Error>` where `phase_deadline =
min(now + phase_timeout, create_deadline)` is fixed *before* the initiating call and the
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
   to their real volume and are accepted.

`SourceRoot { original: Vec<u16> /* caller spelling */, volume: VolumeName, rel: Vec<u16> }`.
Snapshot creation is deduplicated by volume GUID, independent of how many roots or
spellings reach it.

### 6.2 Nested mounts

Planning is a worklist of *scopes* `(volume, rel)`: initially one per source root
(`(root.volume, root.rel)`). For each scope, enumerate `FindFirstVolumeMountPointW`/`Next`
on its volume (volume-relative mount folders; `ERROR_NO_MORE_FILES` = end, other errors
fail), and keep the folders under the scope's `rel`. Each kept folder is an *edge*; resolve
it with `GetVolumeNameForVolumeMountPointW(volume + folder)`. If the edge is crossable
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
child device path, so the walker never needs to open the parent-shadow entry.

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

- `parse` accepts `C:\...` and `\\?\C:\...` (the latter only stripped when what follows is a
  drive-absolute path). Rejects: relative, drive-relative (`C:x`, `C:`), UNC
  (`\\server\...`, `\\?\UNC\...`), `\\.\...`, `\\?\GLOBALROOT\...`, `\\?\Volume{...}` (v1), embedded
  NUL, forward slashes (`/`, no normalisation), `:` anywhere after the drive (alternate
  data streams), DOS device names as a component stem (`CON`, `PRN`, `AUX`, `NUL`,
  `COM0-9`, `LPT0-9`, also with an extension, case-insensitive), `.`/`..` components,
  empty components other than one trailing separator, components with trailing `.` or
  space (Win32 would rewrite them: ambiguous), control characters and `<>"|?*`
  (`InvalidChar`), and `\\?\` followed by anything but a drive-absolute path
  (`UnsupportedVerbatim`). After `parse`, a path has one meaning to
  both Win32 and the mapper.
- Spellings: the stored `original` is the parsed caller spelling without a trailing
  separator; the spelling used for the no-follow open in §6.1 is `\\?\` + that (so the
  root's last component is the one tested for a reparse point, with or without the
  caller's trailing `\`).
- Root match is component-wise, longest root wins. Drive letter: ASCII case fold. Other
  components: exact (the walker builds paths from the registered root spelling plus names
  it enumerated, so no folding is needed and case-sensitive directories stay correct).
- Shadow path = `device` (owned, one trailing `\`) + root `rel` + suffix; on crossing a
  mount folder within `rel`+suffix, continue in the child volume (or return `Blocked`).
- No reverse translation: the caller keeps the original path alongside the translated one
  for backup identity. (Reverse mapping through "the first alias" loses the spelling.)
- Device paths expire with the set; documented on `Resolution::Shadow`.

## 7. Public API

```rust
// lib.rs
pub mod path;                         // parse, ShadowMap, Resolution, PathError: portable
mod error;   pub use error::{Error, ErrorKind, CleanupIssue, HResult};
mod types;   pub use types::*;        // Guid, Phase, WriterState, WriterStatus, options: portable
mod writer;  pub use writer::{WriterPolicy, WriterSelector, OtherWriters, WriterFinding,
                              decide, Verdict};    // Verdict::warned_instances()
pub use path::BlockReason;
mod plan;                             // §6.2 planning over a Topology trait: portable, internal
#[cfg(feature = "fault-injection")] pub mod fault;   // test hooks (§10)
#[cfg(windows)] mod win;
#[cfg(windows)] pub use win::SnapshotSet;

#[non_exhaustive]
pub struct SnapshotOptions {
    pub com: ComSecurity,
    pub writers: WriterPolicy,
    pub timeout: Duration,             // 600 s
    pub phase_timeout: Duration,       // 180 s
    pub retries: u32,                  // 2
    pub unsupported: UnsupportedVolume,// Fail
    pub mounts: MountPolicy,           // Include
}
impl SnapshotOptions { pub fn new(com: ComSecurity, writers: WriterPolicy) -> Self; }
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
    pub fn complete(self) -> Completion;        // never "fails": outcomes are inside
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
}
#[non_exhaustive]
pub enum ErrorKind {
    AccessDenied, NotNative, NothingToSnapshot,
    InvalidPath(PathError),
    RootIsReparsePoint { root: PathBuf },
    NotLocal { root: PathBuf },
    MountCycle { volume: String },
    Win32 { op: &'static str, path: Option<PathBuf>, source: io::Error },
    VolumeNotSupported { volume: String },
    Com { op: &'static str, hr: HResult },
    Async { op: &'static str, call: &'static str, hr: HResult },
    Timeout { op: &'static str, cancel: Option<CancelResult> },
    Cancelled { op: &'static str },
    Writers { phase: Phase, findings: Vec<WriterFinding> },
    BadTimestamp { ticks: i64 },                // creation time not representable
    CleanupFailed,                              // abort() whose teardown had issues
    WorkerSpawn(io::Error), WorkerLost, WorkerPanicked,
}
impl ErrorKind { pub fn is_retryable(&self) -> bool; }   // §4.4
pub struct CleanupIssue { pub op: &'static str, pub hr: HResult, pub detail: Option<String> }
```

`thiserror` derives `Display`/`Error` for `ErrorKind` and `PathError`; `Error`'s `Display`
is hand-written (kind + attempt count + cleanup count) and its `source()` is the kind's
cause. `abort()` returns `Err` with kind `CleanupFailed` and the issues in `cleanup` when
teardown had problems.
`VolumePlan` stays internal in v0.1 (`for_paths` is the only entry point); exposing it for
reusable discovery is a later, additive change.

Privileges: the process must be an Administrator or Backup Operator. Reading through the
shadow is the caller's job: `FILE_FLAG_BACKUP_SEMANTICS` is needed to open directory
handles at all; bypassing file ACLs additionally needs the caller to enable
`SeBackupPrivilege`.

## 8. Cargo

```toml
# /Cargo.toml (virtual workspace; the `hodd` CLI crate joins under crates/)
[workspace]
resolver = "3"
members = ["crates/*", "tools/*"]
[workspace.package]
edition = "2024"
license = "MIT OR Apache-2.0"
[workspace.dependencies]   # thiserror, log, windows-core, windows-bindgen as below

# crates/hodd-vss/Cargo.toml
[package]
name = "hodd-vss"
version = "0.1.0"
edition.workspace = true
license.workspace = true
# rust-version: not declared until a 1.85 Windows build has passed (§2.1)
description = "Windows Volume Shadow Copy (VSS) requester: writer-coordinated snapshots"

[features]
fault-injection = []

[dependencies]
thiserror = "2"

[target.'cfg(windows)'.dependencies]
log = "0.4"               # only the Windows layer logs
windows-core = "0.101.0"

[package.metadata.docs.rs]
default-target = "x86_64-pc-windows-msvc"

# tools/vss-bindgen/Cargo.toml
[package]
name = "vss-bindgen"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
windows-bindgen = "=0.101.0"
```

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
  src/hresult_names.rs   generated, checked in                                portable
  src/fault.rs           fault-injection hooks (feature)                      portable
  src/win/mod.rs         SnapshotSet (handle, channel, Drop)
  src/win/sys/mod.rs     allow-lints + bindings include
  src/win/sys/bindings.rs  generated, checked in
  src/win/com.rs         ComGuard, security OnceLock, wait()
  src/win/worker.rs      thread body, command loop, abort path, cleanup state
  src/win/requester.rs   §4.1 steps, retry loop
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
  Planning (scope worklist, edge states, cycle → `MountCycle`) is a pure function over a
  fake mount table and is tested here too.
- `writer::decide`: per-phase healthy states, required missing at inventory, required
  missing from one phase's status, multi-instance class, `others: Fail/Warn`, unknown status.
- `HResult` display/fallback, `Guid` layout/format/parse, FILETIME conversion edge cases.
- `bindings_are_current`.
- Windows lint sweep (§2.3).

Windows, every test `#[ignore]`, run explicitly with `-- --ignored` on an elevated test VM
via `bin/win`, never first on a production server. Black-box cases live in
`tests/windows.rs`; the two fault-injection cases (after-Prepare failure, contention
between Start and DoSnapshotSet) use hooks behind a non-default `fault-injection` cargo
feature (integration tests link the normal library, so `#[cfg(test)]` hooks would be
invisible) and run as `--features fault-injection`. Assertions are about *this* attempt's
set id (`AbortBackup` issued, set absent via `IVssBackupComponents::Query` or `vssadmin
list shadows /shadow=`), not machine-wide writer state, which other VSS activity can change.
The mount fixture uses three distinct volumes (VHDXs the test attaches: C → V1 → V2).
- exclusive-open file (test holds it with share mode 0) read through its shadow path, content
  matches the frozen state, live file changed after snapshot is not visible;
- two-hop folder mount backed by a second volume (VHDX the test attaches) resolves to the
  child shadow;
- mount under a snapshotted parent with `MountPolicy::Block` → `Blocked`, nothing read live;
- failure injected after `PrepareForBackup` → `AbortBackup` ran for this attempt, its set
  is absent;
- `complete` → `Deletion.deleted == snapshots.len()`; Drop without finish → set gone after
  the worker exits;
- contention: a second requester held between `StartSnapshotSet` and `DoSnapshotSet`
  (fault-injection hook) → first retries, then succeeds or fails with attempts and
  `prior_failures` recorded;
- msdb check: after a create/complete on a SQL host fixture, record whether
  `msdb.dbo.backupset` gained a row (settles the open question in the introduction);
- on the configured VM fixture: inventory contains `System Writer` (fixture assertion,
  not a general truth).

## 11. Review record

First-draft errors corrected after codex review:
- `write_diff()` does not exist in windows-bindgen 0.101 (`write()` returns `()`); drift
  check compares a temp-dir generation instead. Bindgen 0.101 needs Rust 1.95.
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
- Whether a 1.85 toolchain really builds the crate on Windows (MSRV claim).
