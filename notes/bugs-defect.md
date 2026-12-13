# Defects

From the defect hunt of 2026-12-13: eight scopes (repo-storage, repo-pipeline, repo-verify,
source, vss, binary-control, binary-reporting, windows-scripts), one Opus hunter each. Hunt
reports are work documents: an entry may be wrong, and the fix pass verifies before acting.
The raw reports are in git history as `notes/hunt-<scope>.md`, removed in the commit that
filed this. Findings that repeat an entry in `bugs.md` are recorded there as addenda; entries
that had been filed as hygiene and are the same mechanism were moved here with their whole
account. Defects demonstrated by the design hunt of the same day (`design.md`) are filed here
too and say so. Sibling documents: `bugs.md`, `hygiene.md`, `hygiene-policy.md`,
`hygiene-values.md`, `design.md`.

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

## DEF-004 - Temporary files of killed writers accumulate in a local repository

`AtomicFile` names its temporaries `<id>-tmp-<random>` beside the target. A killed writer
leaves them behind; `remove_stale_cache_temps` cleans only the cache root, and in a local
repository (`LocalBackend`) nothing ever removes them. hodd's listing ignores them and stock
restic's backend layer skips names that are not ids, so restorability holds and no contract
breaks. The hunter flags it as a smell: unbounded garbage of up to one pack size per kill in
`data/`, relevant only to the local backend. (repo-storage)

The earlier hygiene account (growth bounded only by the input) adds: the leftovers are left
by design because restic shares the prefix, and nothing reports them; its proposal was a
report-not-delete check for repository temporaries. (pipeline, operator, repocore, source,
vss, storage, tooling)

## DEF-010 - Parent tree reads run inside the ordered_map input lock

`Parent::process`, including parent tree reads from the backend, runs inside the
`ordered_map` input lock, so every parent tree read stalls all file readers. On a slow NAS this
serialises the start of every directory. The hunter suggests prefetching parent trees in their
own stage. Not a claim break. (repo-pipeline)

## DEF-011 - Locks held across I/O: the indexer upload, the packer and the cache fill

The pipeline hunt reports that `Indexer::save` uploads the index file while holding the shared
indexer's write lock, blocking both pack writers for the duration of the upload. Not a claim
break, a throughput observation.

The earlier hygiene account of the same mechanism, moved here: `SharedIndexer::add` takes the
write lock and `Indexer::add` calls `save()` (a full index upload) inside it, so the other pack
writer blocks for the upload and a slow NAS stalls both; `finalize` does likewise. The
compression consumer holds `raw_packer.write()` across `save()`, which blocks on the
`sync_channel(1)` to the writer while the early-skip filter waits on `raw_packer.read()`; the
pack is also hashed under that lock. `CachedBackend` holds the per-id `KeyedLock` across the
whole store read, including REST retries and backoff, so a stalled fill blocks a remove of the
same pack. Proposed there: take the full `IndexFile` or pack out under the lock and upload or
send after releasing; give the filter its own copy of admitted ids; document `KeyedLock` as
held across network I/O. That entry's recommendation was to fix the indexer and packer locks
and measure with the pipeline bench, and to treat the `KeyedLock` part as a doc comment only.
(repo-pipeline; earlier hygiene: pipeline, storage)

## DEF-025 - Fixture::walk takes metadata from the manifest, not from stat

`Fixture::walk` takes all directory and file metadata from `fixture.json` instead of `stat`.
That matches the generator today, but a generator change to modes or mtimes not reflected in
the manifest would go unnoticed, because the verifier feeds those same nodes to the archiver.
(repo-verify)

The 2026-12-13 verification hunt adds: node metadata in the verifier is tautological. Its
`Source` hands the archiver the very `Node` values `Fixture::walk` built from `fixture.json`, and
`check_tree` expects those same nodes back; the verifier never touches hodd-source and never
stats anything. Mode, mtime and size go from the manifest back to the manifest (a stock restic
restore now proves restic reads them back as written); owner is set to the restoring user only so
that restore's lchown is a no-op; ctime, inode, ACLs and `generic_attributes` are never set, so
never checked. It proves the archiver does not mangle nodes it is handed, nothing about metadata
capture. (repo-verify)

## DEF-033 - The Windows EA read stops at 1 MiB

`extended_attributes` stops doubling its buffer at 1 MiB and then turns
`STATUS_BUFFER_OVERFLOW` into an error. NTFS caps EAs at 64 KiB, so this is unreachable on NTFS;
on ReFS or another filesystem it is a warning, not silent loss. The hunter considers it fine as
is. (source)

## DEF-034 - Walker frames hold each ancestor's whole sorted listing

As documented, each active ancestor `Frame` keeps its whole sorted listing, so a single directory
with millions of entries is held fully in memory, twice over during the sort. The source hunter
notes this is documented as a choice, not a defect. (source)

The earlier hygiene account (growth bounded only by the input) listed the same thing: hodd-source
frames hold each active ancestor's whole sorted listing; its proposal for that list was caps
with a counted overflow. (pipeline, operator, repocore, source, vss, storage, tooling)

## DEF-035 - Parent matching across a reparse-class change depends on unproven filter bytes

A file that moves between `File` and `FilterFile` (for example when dedup optimises it) keeps
its size and mtime and is matched to the parent's content. That is correct because the logical
bytes are the same, but it depends on the filter serving identical bytes, which `sys/windows.rs`
calls unproven until run on Windows. (source)

## DEF-041 - Post-complete writer statuses are rarely seen near the deadline

In `complete`, `Budget::until(deadline)` sets the per-phase limit equal to the whole budget, so a
slow BackupComplete can consume all of it and the following writer-status gather is then always
`Unavailable`. This matches the documented "both share the remaining time", so the hunter does
not call it a defect, but post-complete writer statuses are rarely seen near the deadline. (vss)

## DEF-042 - no-start-after does not keep a backup out of the prune window

Admission now refuses (exit 23) when `max-runtime` plus the task margin reaches the
`no-start-after` window. What remains: synchronous work after the deadline (reaps, after hooks,
status writes) can still outlast that allowance, so admission alone does not make a prune inside
the window exclusive of a backup. Closing it needs prune to check that no backup is running, or
a shared exclusion between backup and prune (repository locks hodd does not take). (binary-control)

## DEF-048 - Refusals before status reach neither status.json nor the event log

Claims broken: `StatusConfig::event_log` in `config.rs` ("Windows event log entry per run") and
the README ("Details of each run are in status.json and the Application event log"). A run refused
by the held run lock (exit 11), by the maintenance window (exit 23), or by a lock or run-id failure
writes neither status nor an event, deliberately per the comment in `backup_inner`. On a
scheduled box the only trace that tonight's backup refused to start because the window check
fired is Task Scheduler's last-result code. The control hunter calls the code's intent clear and
defensible (do not clobber the last status) and the "per run" doc claim the wrong side; at
minimum the event log, append-only and clobbering nothing, could take a line for refusals.
(binary-control)

The earlier hygiene account of the same mechanism, moved here: a held run lock (exit 11), a
`no-start-after` refusal, a config parse failure, a run id generation failure, and IO errors
creating or syncing the state directory all return before any status write or event. For a broken
state directory that means a server silently stops backing up while status keeps reporting the
last success, and with `event-log = true` the Application log is silent on exactly those nights.
Proposed there: a pre-run failure path that writes the event (it needs no state directory) and a
minimal status when the status directory is writable; enforce with an e2e test using an
unwritable state directory. Its recommendation was to fix, noting the item is already in
`todo.md` ("emit an event for refusals") and that the hunt added the broken state directory case.
(binary-control; earlier hygiene: supervisor, operator)

The 2026-12-13 design hunt adds: a run refused at admission still rewrites `status.json` with
the previous `last_success` carried over through the journal, so freshness keeps working; a run
that never gets that far (for example the config fails to load in the task) writes no status and
no event, and only `status --max-age` notices, and only once the window lapses. The `eventlog.rs`
module doc ("Runs that return before publishing status send no event") is true but hides this
case, which deserves a line in the README's monitoring section. (binary-reporting)

## DEF-052 - Parent selection and reconciliation disagree about the host

`select_parent` filters on `Some(&s.hostname) == self.host.as_ref()` (`self.host` is `None` only
when the run already failed, which is fine), but `reconcile` matches run tags regardless of host.
A snapshot carrying this state directory's run tag but another host is reconciled as this run's
commit. Only reachable with hand-edited tags. (binary-control)

## DEF-053 - The run's fixed bounds have no home and the task margin is not derived from them

`task_time_limit_minutes`' 30-minute margin assumes every wait ends by `max-runtime`; the
worker's reap and the reading of its last output now do. After hooks are stopped at
`max-runtime`, but each one killed there may take `HOOK_REAP_TIMEOUT` (5 s) more. With many
after hooks the margin is still ample, so the hunter reports no defect, only that the margin is
a hard-coded constant with no check. (binary-control)

The earlier hygiene account of the same mechanism, moved here: `REAP_TIMEOUT` 120 s,
`HOOK_REAP_TIMEOUT` 5 s, `BACKSTOP_MARGIN_MINUTES` 30 (function-local), `CLOSE_GRACE` 4 s and
`CLOSE_RESERVE` 1 s (nested module in `platform.rs`), `CLOSE_POLL`, `status::LOCK_WAIT` 5 s,
`LOCK_RETRY`, `FRAME_MAX`, `QUEUE`, `ECHO` (function-local), the
64 KiB and 16 MiB registry buffers, `KEPT_RUN_DIRS`, `COMPACT_SLACK`, `eventlog::MAX_MESSAGE` and
the REST backoff (1 s doubling to 60 s) sit across five or more files. The margin's doc says it
absorbs the reap bounds, but nothing derives it: the hook reap is paid per timed-out hook, the
hook count is configured, and `max-runtime` is measured from after the lock and journal append
while Task Scheduler counts from process start. The reserve has already diverged from what it
covers (the console-close defect in `bugs.md`). Proposed there: a `RunBounds` built once from
config plus the fixed values, held by `Run`, with a `validate()` carrying the cross-checks, and
the task margin computed from it; enforce with a test on `validate()` and textlint against `const
.*: Duration` outside the module. It added that the README and `docs/` list none of the
configurable defaults (`cleanup-budget`, `vss-cleanup-timeout`, REST options, hook timeout and
`on-failure` defaults, `password-format`, `event-log`); `check-config --json` now reports every
effective value, but nothing documents the defaults. Its recommendation was to fix the
derivation and the reserve, and to document the defaults. (binary-control;
earlier hygiene: supervisor, operator)

## DEF-060 - status --max-age stays green for a repository nobody is backing up to

If the config is pointed at a different repository, every run is refused at the binding check, and
each refused run's status.json still carries `last_success` from the old journal binding (the
entries are attributable to one binding), so `--max-age` stays green until the old success ages
out. `repository_id` is in status.json but `status` compares it with nothing. The doc on
`repository_id` hints at this ("reports this binding unverified"), so it may be intended; the
README's "fails unless a complete backup is under 24h old" reads stronger. Flagged by the hunter
as not clearly a defect. (binary-reporting)

## DEF-061 - last_success can name a snapshot that has been pruned

Journal compaction with a complete listing deliberately keeps the newest good run even when it is
not in the listing, so `last_success` can name a snapshot stock restic has pruned, and `--max-age`
counts a backup that no longer exists as fresh. Nothing claims otherwise explicitly, but
`LastSuccess`'s "Discovery of an old snapshot must not make it look fresh" is in the same spirit.
Flagged as not clearly a defect. (binary-reporting)

## DEF-063 - last_success.time may not be the newest good time

`Journal::latest` picks the newest good run by first-appearance order, and `publish_status` uses
the same order for `last_success`. A run whose `started` line is older but whose commit was
reconciled later sorts by its start: correct for lineage, but `last_success.time` may then not be
the maximum time among good entries. Harmless while runs are serialised by the run lock.
(binary-reporting)

## DEF-064 - A failed final journal append leaves status claiming a success the journal lacks

In `publish`, when the final journal append fails, `last_success` in status.json is computed from
in-memory entries that include this run, so status.json claims a success the journal does not
hold. The next run reconciles it from the `started` line and the run tag, so it self-heals, but in
between the two records disagree. (binary-reporting)

## DEF-066 - Event message sizing measures the pretty JSON first

`eventlog::message` measures the pretty JSON first and then the compact JSON. The pretty form
always loses, so the first check only saves a parse for small statuses; the trimming arithmetic is
done on the compact form, which is what is sent. Noted as fine by the hunter. (binary-reporting)

## DEF-214 - A second interrupt on Windows exits outside the exit code table

The README exit table promises 130 (`interrupted`) for Ctrl-C, console close, SIGINT or SIGTERM,
and says a second interrupt "ends the process at once with 130 on Unix". On Windows the
`crates/hodd/src/interrupt.rs` module doc says a second request falls to "the system's default
Ctrl-C handling", which ends the process with the system's own Ctrl-C exit status
(`STATUS_CONTROL_C_EXIT`), not 130, and publishes nothing. The scheduled task's last result and
any monitoring keyed on `check-config --json`'s `exit_codes` then see a code hodd never declares
in `exit.rs`. Either make the Windows hard stop exit with the table's interrupted code, as the
Unix path does with `_exit(130)` in `platform.rs`, or state in the README table what a Windows
hard stop reports. Windows behaviour here is unproven (lint-checked only). (operator)

## DEF-071 - The task time limit backstop and its registration are unrun on Windows

`register-task.ps1` now creates the event source before the task, and `windows-e2e.ps1` gained a
config path with a space, an outgrown-registration refusal case and a scheduled backstop case (a
one-minute `ExecutionTimeLimit` the run outlives, then reconciliation on the next trigger). None
of it has run on Windows yet. The quote and trailing-backslash branches of
`Quote-WindowsCommandLineArgument` stay unexercised, because registration resolves the config
argument to a Windows file path first. (windows-scripts)

## DEF-072 - The PowerShell 7.2 floor is declared but unproven

Every script and the SQL hook now declare `#Requires -Version 7.2`. CI runs 7.4, so 7.2 itself is
never exercised; the smoke and e2e stderr redirections rely on 7.2 behaviour. (windows-scripts)

## DEF-219 - Artifact checks are not replayed on reconciliation, and an empty manifest passes

A run lost after a valid manifest reaches the worker can be reconciled as complete even if its
artifact check would have failed, because reconciliation does not replay those checks. And a
valid manifest with `files: []` is accepted, so a manifest hook can produce no checks at all while
the run reports its artifacts verified. (found while making a failed required manifest partial)

## DEF-220 - A concurrent spawn outside hodd's paths can inherit its stdio duplicates

Windows worker and hook spawns now pass an explicit three-handle list, and the spawn lock that
serialised hodd's two paths is gone. Another spawn in the process that asks for unrestricted
inheritance (std's `Command::spawn` in any dependency) at that moment could still pick up the
temporary inheritable stdio duplicates. (found while adding the handle list)

## DEF-094 - Directories hodd creates on Windows are not made durable

Status, password, lock and repository writes now share one ancestor sync on Unix. On Windows,
directories `password set` or the status write create can still be lost in a crash, since the
write-through rename covers only the file and Windows documents no directory flush; the README
now says to provision those directories beforehand. (found with the shared temporary-file writer)

## DEF-069 - Artifact path resolution is unproven on Windows

`windows-sql.ps1` now passes a differently cased `-Stage` for the root and a directory below it
and checks the exact recorded path, and `server-smoke.ps1` restores with `--include`. None of it
has run on Windows yet, and short-name and link spellings of `-Stage` are still not exercised.
(windows-scripts)

## DEF-077 - The SQL history assertion has not run, and SYSTEM stays unproven

`windows-sql.ps1` now asserts the snapshot adds no msdb backup history row, or exactly one with
`is_copy_only = 1`. The assertion has not run on Windows yet, log-chain continuity is not
checked, and the hook still runs as the runner's admin, so the SYSTEM-must-be-sysadmin path is
unproven. (vss, windows-scripts)

## DEF-225 - The worker's cleared environment drops TLS trust and diagnostic overrides

On Unix the worker now starts from `env_clear()` with only `PATH`, `TMPDIR`, the proxy variables
and (under hodd-test) the worker seams. `SSL_CERT_FILE` and `SSL_CERT_DIR` no longer reach it, so
a REST repository behind a private CA that the supervisor reaches through those overrides may
fail in the worker; `RUST_LOG`, `RUST_BACKTRACE` and coverage variables such as
`LLVM_PROFILE_FILE` are dropped too. Check which of these the TLS stack hodd builds actually
reads, and allow those into `hooks::worker_environment()` if any. (found reviewing the worker
environment allowlist)
