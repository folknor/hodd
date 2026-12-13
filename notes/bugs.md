# Bugs

Defects turned up by hygiene hunts (an earlier six-scope hunt, and the eight-scope hunt of
2026-12-12 whose entries start at BUG-200). Hunt reports are work documents: an entry may
be wrong, and the fix pass verifies before acting. The raw reports are in git history
(`notes/hunt-*.md`, removed in the commits that filed them). **Rec:** lines are the
orchestrator's recommendation from the session's context, not a ruling.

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

## BUG-011 - A first Ctrl-C or console close waits out an in-flight REST request

The supervisor's REST work before the worker is now bounded by the soft deadline and
checks the interrupt flag between retries, and a second Ctrl-C is a hard stop. A request
already in flight is not cancellable, though: blocking reqwest runs it to its timeout (cut to
the remaining budget, at most the configured `timeout`). A first Ctrl-C therefore waits up
to that long, and a console close during it loses status. Fixing it needs cancellable HTTP
waits (async reqwest with a cancellation signal). The close path (reap, report, VSS
release, the 4 s grace and the repeat-Ctrl-C fallthrough) has not run on Windows.
(hodd-run)

## BUG-014 - Windows suspended-spawn containment is unproven

Workers and hooks are created suspended, assigned to a kill-on-close job, then resumed
(`platform::spawn_contained`); on Unix they lead a process group, tested for hook
descendants. None of the Windows side has run: the Toolhelp lookup and `ResumeThread` of the
primary thread, nested-job assignment under Task Scheduler, descendant termination with
pending I/O, and whether a supervisor killed between suspended creation and assignment
leaves the scheduled task `Running` (the suspended orphan stays in Task Scheduler's job) or
blocks its next trigger. (hodd-operator)

**Rec:** likely superseded. Workers (b9e3789) and hooks (9d957bd) are now created inside the
job with `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so there is no suspended window, and the Windows
workflow's lifecycle cases (hard kill right after creation, deadline, interrupt, for worker
and hooks) pass. What the runs did not prove is the Task Scheduler side: they used the
`-LogDirectory` wrapper, not the production action (see the CI task action entry in
`bugs-defect.md`). Verify and close.

## BUG-058 - Local repository writes are not made durable on Windows

Files `hodd-repo` publishes on Windows now go through a write-through rename
(`hodd_repo::durable`), but `layout::sync_dir` is still a no-op there, so nothing makes
durable: `LocalBackend::create`'s type and shard directories and the root's ancestors, a type
or shard directory a write creates lazily, and, on the `AlreadyExists` path, the entry of an
identical file another writer (possibly restic, without write-through) published, which the
local backend accepts and reports as written. Windows documents no directory-handle flush.
Documented candidates: an admin-only volume `FlushFileBuffers` (volume-wide, heavy per write),
or creating directories under a staging name and publishing them with a write-through
no-replace rename top-down from a durable ancestor (leaves pre-existing directories of unknown
provenance). Separately, the write-through rename passes an absolute path without the
long-path prefix, so a target past `MAX_PATH` relies on system long-path support. None of it
has run on Windows. (spar of the status write)

The 2026-12-12 hunt adds: the `\\?\` helpers in `hodd_vss::path` are unreachable from
hodd-repo because of the dependency direction, so fixing the long-path half here means a
small shared path crate both depend on. The Windows workflow's NTFS atomic-write tests pass,
but power-loss durability is still untested. (storage)

The 2026-12-13 design hunt adds: both the VSS and the source hunter propose a portable
`hodd-winpath` crate holding the path grammar, verbatim prefixing, reparse decoding and FILETIME
conversion, which hodd-vss, hodd-source and hodd-repo would all depend on; `durable.rs` would get
its long-path prefix from it for free (filed in `design.md`). (vss, source)

## BUG-057 - A rename between planning and the snapshot misses a planned mount

Exact matching stays (see `ShadowMap::resolve`). If an ancestor of a planned mount folder is
renamed between planning and the snapshot, the walker's spelling misses the edge. The mount is
then recorded as a link with a warning, and the child volume, although shadowed, is not walked.
A case-only rename can still pass `verify_edges`, because it opens the old spelling. One fix is
to re-spell the edge from the shadow handle in `verify_edges`. That needs `VOLUME_NAME_NT`
checked against the parent shadow's device, ancestor reparse points on the route ruled out, the
root's `rel` refreshed when the root itself was renamed, and duplicate keys rejected (in
`validate` too). A path renamed away needs rediscovery in the shadow, or file ids. Separately,
`mount_folders` normalizes every folder on the volume before the planner filters by scope, so a
folder outside the scope that fails to open fails planning. Discovering mounts by walking down
from the scope roots would avoid that. A Windows run to confirm the normalization is still
outstanding. (vss-tooling)

## BUG-093 - A root's ancestry can change into an unplanned reparse point unnoticed

`ShadowMap::resolve` now fails a root (`Blocked(MountChanged)`) when any mount edge of its
volume sits at or above its handle-derived `rel`. What no edge check can see is an
ancestor of a root (or the root itself) that became a junction, symlink or mount folder
after discovery when no scope planned it as an edge: the shadow path `device + rel` is
then followed by the OS in the snapshot to wherever the new reparse point leads. Catching
it needs shadow-path validation in hodd-vss (open `device + rel` in the shadow and check
it is not a reparse point and has the discovered file id), not more resolver logic.
(vss-tooling)

The 2026-12-12 hunt adds: hodd-source now walks a root's ancestors on the shadow top down,
opening each without following its final component and refusing a reparse point
(`check_shadow_ancestors`). That check treats any path not shaped like
`\\?\GLOBALROOT\Device\<name>\...` as live and skips itself, a shape hodd-vss owns and
hodd-source restates (see the Windows path grammar entry in `hygiene.md`). (source)

**Rec:** likely resolved by 563df71 except for the file-id half; verify on Windows, then
close or narrow this entry to the file-id comparison.

## BUG-200 - The parent snapshot ceiling disagrees between supervisor and worker

`MAX_STORED_METADATA` (256 MiB, `backend/decrypt.rs`) bounds snapshot writes and the
supervisor's listing (`SnapshotFile::list_all` reads with `u32::MAX`, clamped by
`stored_file_limit`). The worker loads the parent with its own `MAX_STORED_PARENT_SNAPSHOT`
(64 MiB, `crates/hodd/src/worker.rs`). So hodd writes a snapshot between 64 and 256 MiB that
the supervisor then picks as parent, and the worker refuses the same file and runs without a
parent: a full re-read with only a warning. `list_all` also ignores the listed size that
`stream_all` uses. Fix: one per-type ceiling in hodd-repo, no `limit` parameter on
`get_snapshot`, `list_all` bounded by the listed size; a test that anything the listing
accepts `get_snapshot` also reads. (storage, repocore)

**Rec:** fix. On a large file server a 64 MiB snapshot file is reachable, and a silent full
re-read every night is exactly the failure benchmarking would not show.

## BUG-201 - A status or password file can clobber the journal or run lock

`Config::parse` refuses status and password names under `.hodd-status.` but not
`[status] file = "runs.jsonl"` (every status write replaces the journal, losing unresolved
runs and the repository binding), `"run.lock"` (replaces the lock inode under a held lock), a
path under `runs/<id>` (deleted by `prune_run_dirs`) or under `cache/`, nor a
`password-file` equal to the status file (the first status write destroys the password). With
the default `state-dir` these are reachable from a config-relative path. Root cause: nobody
owns the full state layout (hygiene, state directory layout). (operator)

**Rec:** fix with the layout owner's `reserved()` list.

## BUG-202 - Per-file errors name the directory, not the file

In `Archiver::walk` a non-directory entry travels as `(directory, node, open)`.
`FileArchiver::process` knows this at one site (`p.file_size_changed(&path.join(..))`), but
every error site in the same function attaches `path` as is: "did not provide a reader",
"Failed to open source file", "Error while backing up" (wrapping every chunker read error).
`report_source_error` hands that to `Progress::error`, so status and the log name the
containing directory for an unreadable or locked file. `parent.rs`'s "unusable content
references" log line has the same defect. Fix: an `Other` payload struct with `dir` and
`fn file_path()`, and error helpers that take only the file path; a test on an open failure's
context. (pipeline)

**Rec:** fix first. On a Windows server the usual failure is one locked file among thousands,
and status must name it.

## BUG-203 - README shows a check-config form that does not exist

`README.md` shows `& $h check-config --config $c 'C:\some\path'   # is this path excluded?`.
The CLI takes `--test-path <path>` (`cli.rs`); a positional argument is a clap error (exit 2).
Enforce: a doc test running each `& $h ...` README line through clap's `try_parse_from`.
(operator)

**Rec:** fix the README now; the orchestrator wrote that line this session from memory.

The 2026-12-13 defect hunt adds: the README is the wrong side unless the argument was meant to be
positional, in which case the `--test-path` option should become one; the README form fails with a
clap usage error. (binary-reporting)

The 2026-12-13 design hunt adds: the binary-control and windows-scripts hunters both report the
same line and both judge the README wrong and the code right; clap rejects the positional with
exit 2. (binary-control, windows-scripts)

The 2026-12-13 verification hunt adds: `check_config_lists_matches` uses `--test-path` and so
cannot notice the README form; the README is never parsed by any test. A cheap guard would parse
every `& $h ...` line in the README with `Cli::try_parse_from`. (binary-control)

## BUG-204 - The console-close reserve does not cover the status lock wait

`platform.rs` keeps `CLOSE_RESERVE = 1 s` of `CLOSE_GRACE = 4 s` "for the journal and status
writes". After cleanup waits stop at `close_deadline` (`at + 3 s`), `publish_status` calls
`status::write`, which can wait up to `LOCK_WAIT = 5 s` for `.hodd-status.lock` (for example
while `hodd status` holds it). Windows ends the process about 5 s after the event, so the
status write is cut. The journal append (fsync of file and possibly directory) has no bound
at all. Fix: thread a deadline into `status::write` and the journal append. (supervisor)

## BUG-205 - Worker reap is not clamped to the run deadline

Config validation requires only `cleanup-budget < max-runtime`. The worker is stopped at the
soft deadline (`deadline - cleanup_budget`) and then reaped for up to `REAP_TIMEOUT` (120 s),
clamped only to the console close; VSS release and after hooks are clamped to `deadline()`.
With `cleanup-budget = "30s"` (valid), a stuck worker takes the run 90 s past `max-runtime`,
VSS release then gets an expired deadline and after hooks get zero, contradicting the
`max-runtime` doc. Fix: clamp the reap to `deadline()`, or validate `cleanup-budget >=
REAP_TIMEOUT + vss-cleanup-timeout` at load. (supervisor)

## BUG-206 - A configured tag with the run prefix may forge a run id

Two readings. The supervisor hunter: `supervisor.rs` drops a user tag equal to `HODD_TAG` but
does not filter tags starting with `RUN_TAG_PREFIX`, so a configured `hodd-run=<x>` attaches a
second run id that reconciliation (`run_id_of` over every tag), parent selection and journal
compaction would trust. The operator hunter: config validation already refuses "commas and
the run prefix" in tags. Fix either way: one `tags::is_reserved` in `protocol::tags`, applied
at config validation, with a test. (supervisor, operator)

**Rec:** check `config.rs` first; if the operator reading holds, this entry closes with a
comment at the supervisor's filter saying validation owns it.

## BUG-207 - The compression level is validated at init but not at open

`ConfigOptions::apply_unchecked` checks `compression_level_range()` and the v1 rule;
`ConfigFile::validate`, which `open` runs, only calls `zstd()`, which accepts any `i32`. So a
stored config with `"compression": 99` opens, and fails when the first blob is compressed,
hours into a backup, although the docs call `validate` the rule shared with init. Fix: move
the checks into `validate` and delete them from `apply`. (repocore)

The 2026-12-13 design hunt adds: the storage hunter calls it a concrete bug and says the doc's
claim is the right side; the first compressed write fails inside `zstd_encode_into`
(`Level::try_from`). Its shape proposal (parse the config once into a validated `RepoConfig`) is
recorded with the config-validation entry in `hygiene.md`. (repo-storage)

## BUG-208 - A hung VSS create can hold the supervisor past max-runtime

The create budget only gates entry into synchronous COM calls ("a hard cutoff requires a
process boundary"). The supervisor calls `vss::start` and `SnapshotSet::for_paths`
synchronously and blocks on `ready_rx.recv()` with no timeout, so a synchronous call that
hangs against a wedged provider (`IsVolumeSupported`, `GetSnapshotProperties`) hangs the
supervisor past `max-runtime`. The release path has a watchdog; create has none. Fix:
`for_paths` takes a hard deadline and uses `recv_timeout`, leaving the worker detached as
`Drop` does. (vss)

**Rec:** fix before production; Task Scheduler's backstop would then be the only bound, and it
kills without status.

## BUG-209 - The cache layer stores content under an id it does not hash to

`CachedBackend::write_bytes` writes to the store before checking the content hashes to `id`,
and checks only to decide whether to cache: a mismatch (a caller bug or memory corruption) is
logged "not caching" at warn while the wrong content is committed under that id. Fix: check
before the store write, as an error, in the layer that knows ids are content hashes.
(storage)

## BUG-210 - Hook names differing only in case share a log on Windows

Hook names are validated as `[A-Za-z0-9_-]` and deduplicated case-sensitively, so `SQL` and
`sql` map to the same `sql.log` and `sql.manifest.json` on NTFS and the second truncates the
first. Reserved device names (`con`, `nul`, `aux`, `prn`, `com1`, `lpt1`) also pass and become
`con.log`. Fix: compare case-insensitively and refuse device names. Unproven, Windows only.
(operator)

## BUG-211 - Retrying an interrupted init with a wrong password says the wrong thing

`init` resumes only with exactly one key, no index and no pack. `unwrap_master_key` returning
`Rejected` (wrong password) and `Unusable(problem)` both become "already holds keys files",
and the problem text is dropped, so an operator retrying with a mistyped password is told the
directory is not resumable. Fix: map `Rejected` to the wrong-password error and
`Unusable(problem)` to the message plus the problem. (repocore)

**Rec:** fix; this session made init resumable (5afcc7c), so this path is now live.

## BUG-212 - The event log overflow notice points at the wrong file

`eventlog::message` falls back to "Event status exceeds the size limit; see status.json". The
status file is configurable, so on a host that sets `[status] file` the notice names a file
that does not exist, and it drops `run_id`, `exit_code` and `host`. Fix: pass the status path
and keep the identifying fields. (operator)

The 2026-12-13 defect hunt adds: the notice is wrong in a second way when the status write
itself failed, because status.json is then the very thing that failed and the event is the only
surviving record. The same hunt filed the trimming order that drops the status-write failure line
first as its own defect. (binary-reporting)

## BUG-213 - FilesNotToBackup variables expand from SYSTEM's environment

`add_files_not_to_backup` expands `%VAR%` in FilesNotToBackup entries from the supervisor's
own environment. Under Task Scheduler as SYSTEM, `%USERPROFILE%` and `%APPDATA%` expand to the
systemprofile, so per-user entries exclude the wrong place or nothing, with no warning. A
non-UTF-8 value is treated as unset (`var`, not `var_os`). The machine variables also come
from two sources of host truth (the process environment and `exclude_host_paths`). Fix: a
decision (refuse per-user variables, or expand per profile from the profile list), then a
unit test against `hodd_source::fntb::to_globs`. (supervisor, source)

**Rec:** owner decision; expanding per profile matches how `user-caches` already multiplies by
profile.

## BUG-214 - One oversized FilesNotToBackup value fails all of them

`files_not_to_backup` breaks its loop on `ERROR_MORE_DATA` once the buffer reaches 16 MiB and
returns that as an error for the whole key, so the supervisor warns and skips every entry
rather than that one value. (supervisor)

## BUG-215 - A DPAPI password with surrounding whitespace will not open with restic

`password::load` trims surrounding whitespace for `plain` (restic semantics) but keeps it for
`dpapi` and takes only the first line; `read_new` strips only trailing CR and LF. A password
with leading or trailing spaces stored as DPAPI is used verbatim by hodd, while the same
password in a restic `--password-file` on the restore machine is trimmed, so the restore fails
with "wrong password". Fix: trim in `read_new` and refuse surrounding whitespace at
`password set`, or document it there. (operator)

**Rec:** fix by refusing; a restore that fails on the password is the worst time to find out.

The 2026-12-13 defect hunt adds: restic's `--password-file` and `RESTIC_PASSWORD_FILE` apply
`strings.TrimSpace`, which `trim_plain` mirrors, so a DPAPI repository is then openable only by
typing the password or through `RESTIC_PASSWORD`, neither of which the README describes. The
plain format has the mirror inconsistency: `password set` writes `" secret \n"` and `load` trims
it, so the key in use differs from the password the operator typed and keeps off the server. A
whitespace-only password passes `read_new`, is stored, and then fails every load as empty. DPAPI
also drops everything after the first line while plain keeps interior newlines (the
`PasswordFormat::Plain` doc in `config.rs`), so the formats disagree on what a password is.
Proposed: `read_new` refuses or trims surrounding whitespace, and both formats share one
normalisation matching restic's password-file reading. (binary-control)

## BUG-216 - hodd snapshots writes into the task's cache without the run lock

`snapshots` opens the repository with `cache_dir = <state-dir>/cache`. Run by an interactive
Administrator it writes cache files into SYSTEM's state directory with the admin's ownership,
racing a running backup's cache writes (no run lock is taken) and surviving the task's
cleanup; `init` uses no cache at all. With a config-relative default, `hodd snapshots
--config .\hodd.toml` from a checkout creates `./cache/`. Fix: no cache for `snapshots`, or a
per-user cache, never the task's directory without the lock. (operator)

The 2026-12-13 defect hunt adds: `server-smoke.ps1`'s CheckSystem step runs `hodd snapshots` as
SYSTEM against the production config, and the generated check-system.ps1 comment ("it only
reads") and the README ("lists snapshots to prove SYSTEM ...") describe it as read-only. It opens
the repository with `Some(cfg.cache_dir())`, so it writes or repairs the production cache under
the production state directory (`backend::cache` replaces damaged files, as `windows-cache.ps1`
shows). The repository is untouched and scheduled runs are SYSTEM anyway, so impact is low; the
wording should say it reads the repository, not that it only reads. (windows-scripts)

## BUG-217 - A dropped Unix ContainedChild leaves its process group running

On Windows `Group` has a `Drop` that closes the job and kills everything; on Unix it has none,
so a `ContainedChild` dropped without `stop()` (a panic between spawn and supervision, or a
future early return) leaves the group running. `PDEATHSIG` covers only the direct child and
only on the spawning thread's death. Fix: a Unix `Drop` that kills the group and does a
non-blocking `try_wait`; a test dropping a child holding `sleep`. (supervisor)

## BUG-218 - Supervisor panics after the worker started leave no status

`run_worker` uses `child.take_stdout().expect("piped")`, `fatal.expect("settled as failed")`
and `self.result.as_ref().expect("settled as reported")`; the last two rest on `settle` being
called with booleans matching two options. The output reader is spawned with `thread::spawn`
(panics if the OS refuses a thread), while the job writer beside it uses `Builder::spawn` and
handles the error. A panic there unwinds out of `backup_inner` after the worker may have
committed: no status, no journal end entry, and the VSS set dropped, which signals abort.
Fix: `Ending` variants carrying the values, `spawn_worker` returning the split stdio, and
`thread::spawn` in `disallowed-methods`. (supervisor)

## BUG-219 - A bench report write failure turns a committed backup fatal

With `bench-harness` on Linux, a failure writing `HODD_BENCH_WORKER_REPORT` after the snapshot
is committed returns `fatal(...)`, so status reports a fatal outcome for a run whose snapshot
exists; an empty variable value enables counting and then fails the write. Bench only, but a
measurement seam changes result semantics. Fix: log and continue, or report from the
supervisor. (supervisor, tooling)

## BUG-220 - Indexer::finalize does not reset

`finalize(&self)` saves but leaves `file` in place, so a second call re-uploads the same packs
as a second index file under a new id. One caller today. Fix: consume or reset. (pipeline)

## BUG-221 - A crossed mount the shadow map does not know asks for a bug report

`Resolved::Outside` from `ShadowMap` for a crossed mount becomes an `ErrorKind::Internal ...
ask_report()` entry. For a mount added after planning, "please report this bug" is the wrong
message; `resolve_mount` passes `Outside` through. (source)

## BUG-222 - A bad child name is reported against its parent directory

`ShadowWalk::next`'s single-component name check returns the error at `frame.original`, the
parent, so the archiver records an error against a directory that was itself fine. (source)

The 2026-12-13 defect hunt adds: the directory has already been emitted successfully, so status
and the journal attribute the error to the wrong path; tree building is unaffected because the
archiver only reports errors. (source)

## BUG-223 - A VSS set that was created but could not be handed over reports a clean abort

In hodd-vss `worker::run`, `ready.send(Ok(created)).is_err()` returns `Exit::Aborted(Ok(()))`
even when teardown logged issues. (vss)

The 2026-12-13 design hunt adds: `worker::run` returns the same `Exit::Aborted(Ok(()))` when the
command channel disconnects. The value is never observed (nobody joins in those paths), so `Exit`
could shrink to the two variants that are read. (vss)

## BUG-224 - fetch-interop-bins.sh cannot recover from a bad cached asset

The asset is downloaded only when absent, then verified; a truncated or tampered cached asset
fails every later run with "SHA-256 mismatch" until deleted by hand, and the message does not
say so. Fix: download into scratch and move after verifying, or delete and retry once.
(tooling)

The 2026-12-13 defect hunt adds: the `[ ! -f ... ]` test is what skips the fetch; it fails closed,
so this is not a correctness issue. (windows-scripts)

## BUG-225 - Windows CI scripts swallow or double-report setup failures

`windows-vss.ps1` runs the VSS tests after a failed VHDX setup, which then fail on the missing
`HODD_VSS_MOUNT_FIXTURE` with a bare `VarError`: two failures for one cause. `server-smoke.ps1`
and `windows-e2e.ps1` call `Get-WinEvent -ErrorAction SilentlyContinue`, so a malformed XPath
(a provider name with a quote, guarded only in smoke) yields an empty export with no message.
(tooling)
