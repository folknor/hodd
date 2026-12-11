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
`excludes::normalise` turns that into `**/Users/*/…`, which matches at any depth. On a file
server that keeps redirected folders under a share called `Users`, for example
`D:\Shares\Users\anna\AppData\Local\Temp`, those paths are excluded. The profile root is
also really `HKLM\…\ProfileList\ProfilesDirectory`. Proposed fix: resolve the profiles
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

## BUG-005 - A `.nobackup` marker in a root silently drops the root

`visit` skips glob excludes for roots (`!is_root`), but `list()` still applies
`excluded_by_marker` to them. A root containing the marker returns `Ok(None)`. The path
stays in `snap.paths`, and nothing warns and nothing errors. Decide whether roots are exempt
from all excludes or from none, state it, and pin it with a walk test. (hodd-source)

## BUG-006 - Each blocked root is reported three times

`ShadowWalk::dir` (`source.rs:322-335`) records `Notes::blocked_root` and also returns
`Err("root … is blocked")`. hodd-repo counts the `Err` in `error_count`, and the worker logs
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

## BUG-008 - Pre-1970 timestamps dropped silently

`sys/unix.rs:71-75` returns `None` for negative seconds, and `source.rs:216` drops any time
jiff rejects. The node then has no `mtime`, which changes parent matching for that file on
every run. Proposed fix: compute `UNIX_EPOCH - Duration`, and add a note when a time is
dropped. The hunter did not check the Windows `filetime_to_system_time` path. (hodd-source)

## BUG-009 - Run-level errors are truncated out of status by per-file errors

In `run_worker`, `self.errors.extend(r.errors)` adds up to `MAX_ERRORS` (20) worker errors.
Only after that come `root … was blocked`, `artifact … missing from the snapshot` and
`worker did not check every manifest artifact`, and `finish` then does
`truncate(MAX_ERRORS)` (`supervisor.rs:779`). A run with 20 unreadable files and a missing
SQL artifact exits 3 with a status that never mentions the artifact. Errors get no "N more"
line, although warnings do. The operator hunter reports the same mechanism as `MAX_ERRORS`
meaning two different things in the two processes. Proposed fix: keep run-level errors
separate (or first), cap only the per-file list, and use a bounded collection type with an
overflow count. Pin it with an e2e test. (hodd-run, hodd-operator)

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

## BUG-016 - Scheduled runs discard the hodd log

`logging.rs` writes only to stderr. Task Scheduler does not capture it, and the worker
inherits that stderr. Every log line of a scheduled run goes nowhere, so the only record is
`status.json` (the last run, 20 errors) and one event. Refusals before status is written
(`no-start-after`, lock held, config load failure) leave no trace at all, not even an event.
Log lines also have no timestamp and no run id. Proposed fix: the supervisor writes
`<run_dir>/hodd.log` (tee stderr and pipe the worker's stderr into it), with RFC 3339 times
and the run id, plus an event for pre-status refusals. Pin it with an e2e test.
(hodd-operator, hodd-run)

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
instead of the string. A test with `"😀".repeat(...)` pins it. (hodd-operator)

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

## BUG-021 - `sql-backup.ps1` needs PowerShell 7 but does not say so, and its cleanup can discard good work

`-Encoding utf8NoBOM` requires PS 6+. Under 5.1 the script throws at the very end, after
every backup has run, so no manifest is written and the hook fails. There is no
`#Requires -Version 7.0`, and `register-task.ps1` targets 5.1. The success-path
`Remove-Item *.bak.partial` deletes partial files of any run, including one still being
written by a killed earlier run's server-side BACKUP (BUG-014). The sharing violation throws
under `ErrorActionPreference = 'Stop'`, after the backups succeeded and before the manifest
is written. (hodd-operator)

## BUG-022 - REST retry treats 408 and 429 as permanent

`impl Transient for reqwest::Error`: `s.is_client_error() || s == 507`. A rate-limiting
proxy then fails the run on the first 429. Proposed fix: an explicit status table with a
unit test per code. (hodd-run)

## BUG-023 - `hodd password set` echoes the password on Linux

The `password.rs` Unix `echo_off` comment says "No termios without libc", but `libc` is a
`cfg(unix)` dependency (`interrupt.rs` uses it). Input is echoed. (hodd-run)

## BUG-024 - `password::load` does not trim whitespace like restic

restic's `--password-file` trims surrounding whitespace. A plain password file with a
trailing space then opens in one tool and not in the other. Plain files are the format the
interop tests use. (hodd-run)

## BUG-025 - `password::store` temp file collides with a crashed earlier run's

The temp name is `.{name}.tmp-{pid}` with `create_new`. A file left by a crash whose pid is
later reused makes `password set` fail with "file exists", and nothing cleans it up. The
function also does not create the parent directory or fsync the directory after the rename
(Unix). (hodd-run)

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

## BUG-028 - The cache creates shards that its own listing refuses

`cache.rs:787-800` uses `create_dir_all`, which follows links and accepts an uppercase shard.
The strict listing at `cache.rs:567` then refuses that shard, which disables
`remove_not_in_list` for the type until someone fixes the directory by hand. On NTFS that
can happen through case-insensitivity. Proposed fix: the cache uses `ensure_shard_dir`.
(repo-storage)

## BUG-029 - One undeletable cache file stops the purge for its type

`Cache::remove_not_in_list` (`cache.rs:582-598`) returns at the first failed `remove`, and
the caller only warns. A file held open by antivirus stops eviction of every later id.
Proposed fix: attempt every removal and collect the errors. (repo-storage)

## BUG-030 - u32 arithmetic on index data can overflow

`packfile.rs:152-158` (`length + ENTRY_LEN`) and the `pack_size` fold (`:185-189`) add `u32`
values read from index files. That panics in debug builds and wraps in release (no
`overflow-checks`). `binarysorted.rs:216` widens to u64 only after the addition. Proposed
fix: compute in u64, or `checked_add` and refuse the entry, held by
`clippy::arithmetic_side_effects` on `repofile/` and `index/`. (repo-storage)

## BUG-031 - `IndexBlob`'s `Eq` and `Ord` disagree

`IndexBlob` derives `PartialEq`/`Eq` over all fields but orders by location only
(`indexfile.rs:124-166`). Two blobs at one location with different ids are unequal yet
compare `Equal`, which breaks what `BTreeSet` and `sort`+`dedup` rely on. (repo-storage)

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

## BUG-038 - `win32_err` reads the last error after allocating

`win32_err` builds `path: Some(to_path(path))` before `source: io::Error::last_os_error()`.
Struct fields evaluate in source order, and nothing guarantees the allocation leaves the
last error alone. Proposed fix: capture `last_os_error()` first. (vss-tooling)

## BUG-039 - windows-bindgen 0.103 output runs against windows-core 0.101

The workspace pins `windows-bindgen = "=0.103.1"` and `windows-core = "0.101.0"`, and
Cargo.lock agrees. `bindings.rs` calls `windows_core::imp::*` macros, which are a private,
unversioned surface. design-vss §2.1/§8 say both are `=0.101.0` "because all windows-rs
crates share the number", and the Rust-1.95 note refers to a version nobody uses. The code
type-checks in the lint sweep but has never been linked or run. Proposed fix: a check that
both crates share a release number. (vss-tooling)

## BUG-040 - Unset `HODD_VSS_MOUNT_FIXTURE` makes a test pass instead of skip

`two_hop_mount_resolves_to_child_shadow` returns early, so it counts as passed, while the
module doc says such tests are skipped. A VM run without the fixture claims mount coverage
it does not have. (vss-tooling)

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

## BUG-046 - `ShadowMap::resolve` panics on an unvalidated deserialised map

The map must pass `validate` before `resolve`, which otherwise panics on bad indices, but
`Deserialize` hands out a `ShadowMap` directly and nothing forces the call. The map comes
from another process (the job). Proposed fix: `#[serde(try_from = "RawShadowMap")]`, which
runs `validate`. (vss-tooling)
