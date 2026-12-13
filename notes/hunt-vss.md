# Hunt: vss

Scope: crates/hodd-vss (plan, writer, retry, path, types, error, win/*), tools/vss-bindgen,
crates/hodd/src/vss.rs and the supervisor's use of it. Everything under cfg windows is
reasoned from the code and the Win32/VSS documentation only; none of it has been run.

## Findings

### 1. `complete()` calls AbortBackup after a repository commit, and status still says "completed"

Claim broken: the supervisor's own rule in `release_vss` (crates/hodd/src/supervisor.rs):
"SnapshotSet::drop would signal AbortBackup, the wrong operation after a repository
commit", which is why it `mem::forget`s the set rather than drop it. Also the
`VssRelease::Completed` value it then writes to status.json.

What the code does: `worker::complete` (crates/hodd-vss/src/win/worker.rs) takes the abort
path in two cases after the caller has committed:

- `run_async` returns `Err` before the initiating call, which is exactly what happens when
  the deadline has already passed (`Budget::phase_deadline` returns `Timeout`). hodd's
  `vss::release` documents and tests this case deliberately ("the helper is started even
  when the deadline has already passed: a completion handed an expired deadline skips
  BackupComplete but still releases the set"). The supervisor passes
  `Some(self.deadline())`, the max-runtime deadline, so any backup that commits close to
  max-runtime gets AbortBackup, not BackupComplete.
- BackupComplete's async status is a definite failure or cancellation.

In both cases `release_vss` still records `VssRelease::Completed`, because it decides from
`committed`, not from what the worker did; only a generic warning (`Finished.ok == false`)
reaches the diagnostics. So writers (e.g. SQL Writer with a COPY backup) are told the
backup was aborted while status.json says the release completed.

Which side is wrong: the code and comments disagree with each other. Either AbortBackup after
a commit is acceptable (then the supervisor comment, and the `mem::forget` reasoning, are
wrong and should say "process exit and abort are equivalent here"), or it is not (then
`complete` must never abort and should just delete and release on these paths). Whichever
is chosen, the status value should come from the `Completion` (notify result) rather than
from `committed`, for example a distinct "aborted after commit" or "completion not
delivered" value.

### 2. `native_only` does not reject x64 emulation on ARM64, contrary to its comment

Claim broken: the comment on `native_only` (worker.rs): "Reject all emulation, including
x64 on ARM64."

What the code does: it rejects only when `IsWow64Process2` reports a non-`UNKNOWN`
process machine. That is the WOW64 case (32-bit on 64-bit). An x64 process emulated on
ARM64 is not a WOW64 process: `IsWow64Process2` returns `IMAGE_FILE_MACHINE_UNKNOWN` for
`pProcessMachine` and `IMAGE_FILE_MACHINE_ARM64` for `pNativeMachine`. The `native` value
is read and ignored. So an x64 hodd on ARM64 Windows passes the check and runs the VSS
requester emulated.

Fix: also compare `native` against the machine the binary was compiled for (AMD64 for
x86_64, ARM64 for aarch64) and fail with `NotNative` on mismatch. Or, if emulation is
acceptable, drop the claim from the comment. The code is the likelier wrong side, since
the comment states a project requirement.

### 3. A mount below a directory whose name `parse` rejects is never crossed

Claim broken: `MountPolicy::Include` (the default, used by hodd) promises that volumes
mounted below a source root are snapshotted and read through the shadow. The comment on
`RESERVED` in crates/hodd-vss/src/path.rs also says source opens use `\\?\` and shadow
results use GLOBALROOT, "which bypass Win32's DOS-device path parsing", i.e. that these
names are harmless.

What the code does: the walker (crates/hodd-source/src/source.rs) calls the resolver at
every mount point it meets, passing the original path built from enumerated names.
`ShadowMap::resolve` starts with `parse()`, which rejects components that are legal on
NTFS and do occur on disk: `aux.c`, `con.txt`, `com1.log` and `nul` stems, and names with
a trailing dot or space (creatable through `\\?\`). For a mount point at or below such a
directory, `resolve` returns `PathError`; the `ShadowMap` resolver in
crates/hodd-source/src/resolve.rs maps that to `Blocked { at_entry: false }`, and the walker
records the mount folder as a link. The mounted volume, though planned, added to the set,
snapshotted and verified by `verify_edges`, is not read. The only trace is the "path not
resolvable" reason on that entry.

The same rejection fails a whole root whose configured path contains such a component,
which is a reasonable refusal at config time. For walker paths it is not: the resolver
only needs to split on `\` and compare components; it never hands the string to Win32
parsing. Fix: have the walker-path entry into `resolve` use a lenient split (drive prefix,
`\`-separated non-empty components, no `.`/`..`) and keep the strict `parse` for
configured roots only.

## Smaller observations

- `status::inventory` silently `continue`s when `GetWriterMetadata` succeeds but returns no
  `IVssExamineWriterMetadata`. Under `strict` that writer vanishes from the inventory, so a
  later absence from a phase status is never reported as `MissingInstance`. A null out
  pointer on S_OK is unlikely, but skipping it without a finding is the quiet direction;
  treating it as a `Com` error (E_POINTER) would match how `run_async` handles a missing
  `IVssAsync`.
- `retry::run` retries after an attempt whose teardown left `CleanupIssue`s (for example a
  partial `DeleteSnapshots`). The issues travel inside `prior_failures`, and hodd renders
  those with `Display` only ("VSS attempt failed and was retried: {e}"); if `Error`'s
  `Display` omits `cleanup`, a leftover shadow from an earlier attempt is not reported
  while the set is alive. Worth checking `Error`'s `Display` and either including cleanup
  or reporting it separately.
- In `complete`, `Budget::until(deadline)` sets the per-phase limit equal to the whole
  budget, so a slow BackupComplete can consume all of it and the subsequent writer-status
  gather is always `Unavailable`. This matches the documented "both share the remaining
  time", so it is not a defect, but it means post-complete writer statuses are rarely seen
  near the deadline.

## Checked and found consistent

- Abort arming: `prepare_attempted` is set inside the initiating closure, so an expired
  budget before Prepare leaves abort unarmed, as documented. `creation` is likewise set
  before DoSnapshotSet and refined from the wait outcome; unresolved outcomes still attempt
  deletion.
- `complete` disarms the session before the final teardown, so no AbortBackup follows a
  confirmed BackupComplete.
- `delete_set` accepts `VSS_E_OBJECT_NOT_FOUND` only after verifying every snapshot ID is
  gone, and never for an unresolved creation.
- COM: the guard outlives every interface on the worker thread; `CoInitializeSecurity` runs
  once per process with `RPC_E_TOO_LATE` reported as a warning.
- Bindings: `DeleteSnapshots` and `IsVolumeSupported` declare `BOOL` out/in parameters as
  `*const`; the call sites pass pointers derived from `&raw mut`, so the writes are sound.
  `SetBackupState` uses C++ `bool`, matching the header.
- Writer policy mapping (strict, lenient, list) in crates/hodd/src/vss.rs matches its doc
  and `writer::decide`; Complete-phase findings are warnings only, as documented.
- Plan: overlapping mount folders, cycles and diamonds are handled as documented; a root
  at or below a planned edge fails as `MountChanged`.
