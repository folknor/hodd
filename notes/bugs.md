# Bugs

Defects turned up by the hygiene hunt (six scopes, one Opus hunter each). Hunt reports
are work documents: an entry may be wrong, and the fix pass verifies before acting. The
raw reports are in git history (`notes/hunt-*.md`, removed in the commit that filed this).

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

## BUG-001 - Unknown reparse tags back up as empty files (Data Deduplication, WOF, HSM)

`reparse::classify` maps every tag other than symlink, mount point and cloud to
`ReparseClass::Other`. `sys/windows.rs:297` turns that into `Kind::MetadataOnly`, and
`source.rs:388-392` writes it as an empty file node. The unit test uses `0x8000_0013`
(`IO_REPARSE_TAG_DEDUP`) as its example of "Other" (`reparse.rs:201`). On a file server with
Data Deduplication most large files carry that tag. `IO_REPARSE_TAG_WOF` (CompactOS),
`APPEXECLINK`, `HSM*` and `WCI*` behave the same way. For dedup and WOF the filter driver
serves the data on an ordinary read. Past 100 entries the warning shrinks to a count in the
capped `Notes`. Proposed fix: an allow-list of data-transparent tags that are read as normal
files, pinned by a `classify` table test. Whether a dedup file reads correctly with
`FILE_OPEN_REPARSE_POINT`, which every open passes, needs proving on Windows. (hodd-source)

## BUG-002 - Cloud-tagged and unknown-tag directories are stored as file nodes

In `stat_basic` (`windows.rs:293-304`), `ReparseClass::Placeholder` always gets
`ModeKind::File`. An `Other` directory gets `ModeKind::Dir`, but both become
`Kind::MetadataOnly`, which `source.rs:392` writes as `NodeType::File`. The result is a
`"type":"file"` node with `ModeDir|0o777`, which restic never writes. A hydrated OneDrive
folder keeps its cloud tag, so with Files-On-Demand the whole tree, local content included,
is stored as empty files. Design §2 does not cover placeholder or unknown-tag directories.
Proposed fix: carry "is directory" through `Kind`, or descend into cloud directories. Move
the `(attrs, tag) -> (Kind, ModeKind)` mapping into a portable function next to `classify`
so that Linux can test it. (hodd-source)

## BUG-003 - `Users\*` presets and FNTB `$UserProfile$` match at any depth

`USER_CACHES`/`ONEDRIVE` and FNTB's `$UserProfile$` produce a relative `Users\*`.
`excludes::normalise` turns that into `**/Users/*/...`, which matches at any depth. On a file
server that keeps redirected folders under a share called `Users`, for example
`D:\Shares\Users\anna\AppData\Local\Temp`, those paths are excluded. The profile root is
also really `HKLM\...\ProfileList\ProfilesDirectory`. Proposed fix: resolve the profiles
directory (and `%SystemRoot%`, see HOST entries) once in the supervisor and pass both to
`ExcludeSet::compile`. (hodd-source)

## BUG-004 - FNTB user-scope variables expand to SYSTEM's profile

`fntb::to_globs(&values, |name| std::env::var(name).ok())` (`supervisor.rs:296`) expands
`%UserProfile%`, `%TEMP%` and `%LocalAppData%` from the supervisor's environment. Under the
task that is SYSTEM's `systemprofile`, and in a manual run it is the admin's. Those entries
therefore become wrong exclusions instead of being skipped, and the same config excludes
different paths depending on who ran it. Windows' own backup expands these per user.
Proposed fix: expand only machine-scope variables (`SystemRoot`, `windir`, `SystemDrive`,
`ProgramData`, `ProgramFiles*`) and skip the rest with a warning, pinned by a unit test
whose lookup panics on user-scope names. The run hunter also noted that status does not say
which environment was used, and that design §4.1 accepts the behaviour. (hodd-source,
hodd-run)

## BUG-005 - Design does not state that roots are exempt from every exclude

The code now exempts selected roots from glob, marker and size excludes, while still applying
those rules to the entries below a root, and a walk test pins it. `docs/design.md` §2 does not
yet say this policy covers all three kinds of exclude. (hodd-source)

## BUG-006 - Each blocked root is reported three times

`ShadowWalk::dir` (`source.rs:322-335`) records `Notes::blocked_root` and also returns
`Err("root ... is blocked")`. hodd-repo counts the `Err` in `error_count`, and the worker logs
and stores it. Then `supervisor.rs:672-675` adds `root {root} was blocked` from
`blocked_roots`. Status lists the same event twice in `errors`, in two wordings, and
`error_count` includes it as well. Proposed fix: one channel, through a single `WalkEvent`
enum. (hodd-source)

## BUG-007 - The alias check runs without backup privileges and silently skips roots

`check_aliases` (`roots.rs:57-67`) runs in the supervisor and logs any root it cannot
resolve at debug, then skips it. `SeBackupPrivilege` is enabled only in the worker
(`worker.rs:103`). A root or ancestor whose ACL denies the account therefore disables the
overlap protection for that root, with no warning. The doc claims "the walk reports it", but
the walk reports only missing roots. Proposed fix: enable the privileges before the check,
or return the skipped roots and have the supervisor warn. (hodd-source)

## BUG-010 - `try_wait` error breaks the worker loop without killing the worker

`run_worker`: `Err(e) => { self.error(...); break; }` leaves `stuck = false` and the child
running. `reader.join()` then blocks with no deadline and no interrupt check, and
`release_vss` runs with `worker_stuck == false`. Nothing proved the worker exited, which
breaks the step-7 invariant "never release while the worker may still read". Proposed fix:
treat the error as a stop (kill, bounded reap, mark stuck). See POL entries for the
`WorkerGone` token. (hodd-run)

## BUG-011 - The supervisor can overrun max-runtime without bound, and Ctrl-C cannot stop it

Before the worker starts, `repo::probe`, `repo::open` and `get_all_snapshots` run over REST.
Each request goes through `retry`: 6 attempts × 600 s client timeout + 31 s of backoff, about
61 minutes per request, with a blocking `thread::sleep` between attempts. A NAS that accepts
connections and then stalls holds the supervisor far past the soft deadline. SIGINT only sets
a flag nobody reads there, and there is no second-signal escalation, so repeated Ctrl-C does
nothing. The only bound is Task Scheduler's hard kill, with no status written. Proposed fix:
a budget derived from the soft deadline, passed to `RestBackend`; `retry` checks the deadline
and the interrupt flag before each sleep; a second interrupt exits. (hodd-run)

## BUG-012 - `start_vss` creates a shadow set after the soft deadline has passed

`timeout = (soft_deadline - now).max(1s)`. If before-snapshot hooks used up the budget,
writers are still frozen with a 1 s create budget, and a worker is spawned only to be killed
on the first poll. Proposed fix: check `now >= soft_deadline` before step 4 and before step 6
and return `Exit::Timeout`. (hodd-run)

## BUG-013 - Console close/shutdown grace (4 s) is shorter than the VSS release bound

`interrupt.rs` (Windows) waits at most 4 s for `done()`. After an interrupt the supervisor
kills and reaps the worker, then calls `release_vss`, which is bounded by
`vss-cleanup-timeout` (default 5 min). On close, logoff or shutdown the process is therefore
terminated mid-release and status is never written. Proposed fix: the handler records the
event class, and a pure "budget for stop reason" function shortens or skips the release.
(hodd-run)

## BUG-014 - Hook timeouts can hang the supervisor forever, and kill only the direct child

`hooks::run` calls `kill()` and then an unbounded `wait()` (`hooks.rs:97,102`). A hook that
ignores `TerminateProcess` because of pending I/O hangs the supervisor past both the deadline
and the task backstop. `kill()` also ends only `pwsh.exe`. Grandchildren (`sqlcmd`, and
`wbadmin` once it exists) survive and keep the inherited log handle. SQL Server's server-side
`BACKUP DATABASE` keeps writing `<db>.<runId>.bak.partial`. The worker is in a job object,
but hooks are not. Proposed fix: a shared supervised-child helper with a bounded reap, and
`platform::contain` for hooks. (hodd-operator)

## BUG-015 - Relative config paths resolve against the cwd

Relative `state-dir`, `password-file`, `[status] file` and hook `command[0]`/args resolve
against the process cwd, which is `C:\Windows\System32` under Task Scheduler. With
`--config hodd.toml`, `path.parent()` is empty and the state dir becomes `"."`. State, lock,
journal and cache then follow the operator's current directory. Two manual runs from
different directories get two locks and lose mutual exclusion with the scheduled run. Hooks
also inherit cwd, so a relative write lands in System32. Proposed fix: canonicalise the
config path and resolve every relative path against its directory (or refuse relative
paths), and set the hook `current_dir(run_dir)`. (hodd-operator)

## BUG-017 - Worker verbosity is not propagated

`spawn_worker` runs `<exe> worker` with no `-v` (`supervisor.rs:500-501`), so `hodd -vv
backup` gives debug output from the supervisor only. The archiver and the REST retries, both
in the worker, stay at info. Proposed fix: carry the level in the `Job`, and assert a worker
debug line in e2e. (hodd-operator, hodd-run)

## BUG-018 - Event-log truncation counts chars against a UTF-16 limit and emits invalid JSON

`eventlog::message` compares `chars().count()` with 31,000, but the `ReportEventW` limit is
in UTF-16 units. A message of non-BMP characters goes over the limit, the call fails, and
the failure is logged to stderr, which nobody sees (BUG-016). The truncated message is also
invalid JSON for whistle. Proposed fix: count `encode_utf16()`, and trim `errors`/`warnings`
instead of the string. A test with `"<4-byte emoji>".repeat(...)` pins it. (hodd-operator)

## BUG-019 - Reconciled runs report reconciliation time as `last_success.time`

`Entry::new` stamps `now`. A run that committed days ago but is reconciled today gets
today's time, so `status --max-age` reports it as fresh. Proposed fix: take the time from the
snapshot (`s.time`) when reconciling. A future-dated `last_success` (clock skew) also gives a
negative age, which passes the check. (hodd-operator)

## BUG-020 - `register-task.ps1` misreads `[backup]` with a trailing comment

The header regex `'^\s*\[(.+?)\]\s*$'` fails on `[backup] # comment`. `max-runtime` is then
not read, and the 6h default is used silently. When `max-runtime` exceeds 5h30m, the task's
ExecutionTimeLimit then kills hodd before hodd's own deadline. The PS TOML reader also misses
dotted keys, inline tables and literal strings. Proposed fix (also VAL entry): the script
asks `hodd check-config` for the effective value. (hodd-operator)

## BUG-021 - Design still promises that `sql-backup.ps1` deletes old partial files

The script now carries `#Requires -Version 7.0` and no longer deletes `*.bak.partial` on
success. A killed hook may leave SQL Server still writing one, so stale partials are kept for
manual cleanup. `docs/design.md` (around the hook description, "delete older ones") still
promises the deletion. Either the design is reworded, or a safe deletion rule is found, such
as deleting only partials older than any possible running backup. (hodd-operator)

## BUG-024 - Plain password files with invalid UTF-8 are rejected, while restic accepts them

Whitespace trimming, BOM stripping and UTF-16 decoding now match restic. hodd still rejects a
plain password file containing invalid UTF-8 bytes, which restic passes through as raw bytes,
because hodd's password API is `String`. Such a repository opens in restic and not in hodd.
(hodd-run)

## BUG-026 - `spawn_worker` leaves the child running when the job write fails (Linux)

After `contain` succeeds, a failed `serde_json::to_vec` or `write_all` returns `Err` without
killing or waiting on the child. On Windows the dropped job guard kills it. On Linux it is
left running or as a zombie. No worker containment on Linux in general
(`prctl(PR_SET_PDEATHSIG)`) is the related gap. (hodd-run)

## BUG-027 - Local probe calls an unreadable repository "missing"

`crates/hodd/src/repo.rs:43` uses `local.join("config").is_file()`. Permission denied, I/O
errors and a directory named `config` all become `Exit::RepoMissing` (exit 10). The backend's
rule (`local.rs:213-245`) reports those as errors. Proposed fix: probe through
`LocalBackend::list(FileType::Config)`, with a test against an unreadable root.
(repo-storage)

## BUG-032 - On Windows, names with unpaired surrogates collapse to the same node name

`escape_filename` under `cfg(windows)` is a lossy identity: an unpaired UTF-16 surrogate
becomes U+FFFD, so two such names in one directory produce the same node name.
`NodeType::from_link` is lossy the same way (`node.rs:220-230`). The Windows path has no
test, because the test module is `cfg(not(windows))`, while Linux tests exercise escaping
that production never runs. Proposed fix: decide the Windows encoding deliberately (match
restic's Windows client), and make it a portable, tested function. (repo-storage)

## BUG-033 - A snapshot with unrepaired trees is reported as success

`archiver.rs:358` publishes a snapshot whose tree references trees that every live read
failed on, with no replacement, and only `warn!`s "run a repository check". It is not in
`SnapshotSummary` or in the result, so the supervisor reports success and nothing marks the
snapshot. Proposed fix: an `unrepaired_trees` count (and a tag) carried to status.
(repo-datapath)

## BUG-034 - Privilege enable failure never reaches status

`worker::execute` logs `could not enable SeBackupPrivilege` at warn and carries on. A host
where SYSTEM lacks the privilege degrades into per-file access errors, or unnoticed skipped
trees. The line exists only in stderr (BUG-016). It belongs in `WorkerResult.warnings`.
(hodd-run)

## BUG-035 - Journal read failure silently disables reconciliation and parent selection

In `main`, a failing `journal.latest()` is a `log::warn!` followed by an empty list.
Reconciliation does nothing, parent selection finds no good run (a full re-read), and
`last_success` comes out null with no reason in status. A failed reconcile append is also
warn-only. Both belong in `self.warnings`. (hodd-run)

## BUG-036 - `status --max-age` is parsed after the status is printed

`commands.rs:91`: `--max-age 24` (no unit) prints the whole status and then exits 1, which
looks the same as "backup too old". Proposed fix: `value_parser = parse_duration` so clap
refuses it with exit 2. (hodd-operator)

## BUG-037 - `status::write` leaks pid-named temp files

If `rename` fails (on Windows a reader holding `status.json` without `FILE_SHARE_DELETE`
makes `MoveFileExW` fail), `.status.json.tmp-<pid>` is left behind and accumulates. The
parent directory is not fsynced either. (hodd-operator)

## BUG-039 - windows-bindgen 0.103 output runs against windows-core 0.101

The workspace pins `windows-bindgen = "=0.103.1"` and `windows-core = "0.101.0"`, and
Cargo.lock agrees. `bindings.rs` calls `windows_core::imp::*` macros, which are a private,
unversioned surface. design-vss §2.1/§8 say both are `=0.101.0` "because all windows-rs
crates share the number", and the Rust-1.95 note refers to a version nobody uses. The code
type-checks in the lint sweep but has never been linked or run. Proposed fix: a check that
both crates share a release number. (vss-tooling)

## BUG-041 - Fault-injection statics race between parallel Windows tests

`fault.rs` toggles process-global atomics. `failure_after_prepare_aborts` flips one while
other `windows.rs` tests may be creating sets at the same moment, and nothing sets
`--test-threads=1`. Proposed fix: route the hooks through a feature-gated `SnapshotOptions`
field. (vss-tooling)

## BUG-042 - e2e tests inherit the developer's `HODD_*` environment

`Env::hodd` does not clear the environment. A shell with `HODD_FAKE_VSS` exported flips
`vss_test_command`'s "22 on Linux" assertion, among others. Proposed fix: `env_clear()` plus
`PATH`, or `env_remove` of `HODD_*`. `rest_server.rs` also picks a port by binding and
dropping port 0, which races under parallel load. (hodd-run)

## BUG-043 - Mount folders inside a root are never crossed, even under VSS

`ReparseClass::MountPoint` and the `Kind::Symlink` docs say M2 lets the resolver cross
verified mount folders. The walker stats a child mount point as `Symlink` and records it,
and never asks the resolver about it, so under `MountPolicy::Include` a mount folder inside a
root is always a symlink node. Either the doc claim is stale or crossing is not wired. The
hunter did not check this against `ShadowMap`. (hodd-source)

## BUG-044 - `apply_config` resets an explicit `extra_verify = false`

`apply_unchecked` ends with `config.extra_verify = self.set_extra_verify;` unconditionally.
Applying an option set without `set_extra_verify` turns `false` into `None`, which means
true, and forces a config rewrite. This is latent because hodd never calls `apply_config`
(see DEAD entries). (repo-datapath)

## BUG-045 - `as_path` with several roots panics

`archiver.rs:226` `strip_prefix(backup_path).unwrap()` panics for any entry not under
`backup_paths[0]`. `commands/backup.rs:163` `&backup_paths[0]` panics on an empty slice, and
`archiver.rs:236` `expect`s a parent. hodd never sets `as_path` and always passes roots, so
this is latent (see DEAD entries). Proposed fix: a `NonEmpty` root list, and refuse `as_path`
with more than one root. (repo-datapath)

## BUG-047 - `BlobLocation`'s `Eq` and `Ord` disagree

`BlobLocation` (`crates/hodd-repo/src/blob.rs`, around line 103) orders by offset only while
its `Eq` compares every field. That is the same contract break that was just fixed for
`IndexBlob`. `IndexBlob` no longer relies on it, because it compares location fields directly,
but any other sort, dedup or `BTreeSet` use of `BlobLocation` does. (wave-1 lateral finding)

## BUG-046 - `ShadowMap::resolve` panics on an unvalidated deserialised map

The map must pass `validate` before `resolve`, which otherwise panics on bad indices, but
`Deserialize` hands out a `ShadowMap` directly and nothing forces the call. The map comes
from another process (the job). Proposed fix: `#[serde(try_from = "RawShadowMap")]`, which
runs `validate`. (vss-tooling)
