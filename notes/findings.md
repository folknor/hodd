# Findings from the restic replacement research

Open findings for `orchestrate resolve swarm` to take from one by one. They started as the
lateral findings of the five reports in `notes/replace-restic/`, merged; later work adds its own.
The coverage table at the end maps each lateral of the reports to its entry. A number there with
no entry in this file has been resolved.

The owner has ruled that all of these are taken at face value and queued. Nothing is filtered or
downgraded. The five reports came from reading source: nothing was built, run or reproduced for
them. The evidence line of an entry says what is behind it.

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

**These are for the hodd that is running on the user's servers now.** Fixes keep existing configs, scheduled
tasks and repositories working. The plan for hodd's own server, check, prune and restore is on hold (see
`hodd-2.0.md`), so where an entry waits for one of them, first see whether the current version can have a fix
of its own.

How to read an entry:

- **Sources** name a report and its lateral number: `server`, `restore`, `prune` and `check` stand
  for `research-<name>.md`, and `contract` for `contract.md`. "Swarm work on" a subject names findings met
  while working other entries, and "upgrade review" a review of the commits it names; the coverage table
  lists neither.
- **Evidence.** Verified: read in source by the report's author. Confirmed: a second reader (codex)
  also found it in source. Corrected: the second reader changed the first draft, and the text here
  is the corrected version. Inferred: a conclusion nobody has tested.
- **When.** "Now" means it depends on nothing new. "Waits on" names the new work it needs, or that
  resolves it: hodd's own restore, check, repair, prune, copy or server.
- **Fix.** The report's proposal, or the contract's where `contract.md` supersedes the report
  (its section 11). Text marked "Filing note" was added while filing, not by a report.
- **Footprint** is the likely set of files. Paths starting `src/` are in `crates/hodd/`, `repo/` is
  `crates/hodd-repo/src/`, and `source/` is `crates/hodd-source/src/`. Files marked (new) do not
  exist yet.
- **Existing entries** are findings in other `notes/` files that cover related ground.

Order: Part 1 does not depend on new work, though an entry there may wait on an owner's decision or a
try on Windows, as its text says. Part 2 waits on new work. Within each part, entries are mostly in ID order.
Several entries share files, so compare footprints before running two side by side.

# Part 1: does not depend on new work

## LAT-009 - Capture real metadata above backup roots

**Sources:** restore L3. **When:** now.

Replace the defaults from `ancestor_metadata` with real metadata for ancestors and volume roots.
Record whether a directory is real or synthesised (`research-restore.md` 2.2). Hodd's own restore
must never apply synthesised metadata to an existing directory.
**Footprint:** `repo/archiver/tree.rs`, `source/source.rs`, `source/roots.rs`,
`crates/hodd-repo/README.md`, `crates/hodd/tests/rest_server.rs`.
**Existing entries:** DES-017 proposes the same capture change.

## LAT-038 - Index parsing may be slower than it needs to be

**Sources:** check L14. **Evidence:** inferred. Measure it before changing anything.
**When:** now.

`IndexBlob` uses `#[serde(flatten)]`, which buffers every entry while parsing. This may be a large part
of the time to load an index. Restic claims about 50 percent from a hand-written decoder (its pull
22221).

**Fix:** measure index loading, then replace the flatten if it pays.
**Footprint:** `repo/repofile/indexfile.rs`, `repo/blob.rs`.

## LAT-039 - Index entries in memory are 8 bytes larger than needed

**Sources:** check L12. **Evidence:** confirmed by arithmetic; the compiled layout was not measured.
**When:** now. Matters more once hodd's restore, check and prune keep more entries in memory.

`SortedEntry` stores its pack number as a `usize`. With a `u32` an entry is 48 bytes instead of 56,
which is 0.32 GB less for 40 million blobs held with full locations. Today only trees are.

**Fix:** use a `u32` pack number.
**Footprint:** `repo/index/binarysorted.rs`.

## LAT-091 - A mount folder's name can be taken from another directory if a parent becomes a junction

**Sources:** swarm work on VSS mounts (the implementer's partner). **Evidence:** read in source, not run.
**When:** now. The rewrite of mount crossing (BUG-057) left this path as it was.

`normalized_mount_folder` opens the enumerated mount folder by its whole path, and only the last component is
opened without following a reparse point. If a directory above it is replaced by a junction to elsewhere on the
same volume between enumeration and open, the open can succeed on another directory, and the planner takes that
directory's name for the mount folder. It needs a namespace change inside the planning window and a matching
entry at the junction's target. The walk crosses mounts by the target it meets in the shadow, so no wrong volume is crossed,
but the real mount can be filtered out of the scope and not shadowed. The handling of folders that cannot be
opened goes top-down and stops at reparse points; the path that succeeds does not.

**Fix:** none proposed.
**Footprint:** `crates/hodd-vss/src/win/volume.rs`.
**Existing entries:** BUG-057.

## LAT-097 - An older hodd drops newer journal fields when it compacts

**Sources:** swarm work on the run journal (scout). **Evidence:** read in source, not run.
**When:** now.

The journal reader accepts unknown fields on an entry and compaction rewrites entries from the parsed struct,
so a rolled-back `hodd.exe` silently loses whatever a newer build added. A build from before the format version
rule also skips a state it does not know and later drops the line.

Filing note: check first against the module doc of `journal.rs`, which accepts the loss on purpose for optional
fields and requires a format version for a new state or a changed meaning. Builds older than that rule cannot
be changed.

**Fix:** none proposed.
**Footprint:** `src/journal.rs`.

## LAT-098 - The README says hodd is not ready for production use

**Sources:** swarm work on the run journal (scout). **Evidence:** read in `README.md` and `AGENTS.md`.
**When:** now.

`README.md` says "Not ready for production use." while `AGENTS.md` says hodd runs on live servers. Which of the
two should give way is the owner's call.

**Fix:** none proposed.
**Footprint:** `README.md`.

## LAT-101 - A mount stored under an alias of its volume's name is not crossed

**Sources:** swarm work on VSS mounts (implementer). **Evidence:** read in source and in Microsoft's
documentation, not seen on a machine.
**When:** now.

Windows can give one volume several volume GUID paths. `GetVolumeNameForVolumeMountPointW` returns the first in
the mount manager's cache, while a mount's reparse point keeps the name it was created with. Planning captures
the volume under the first and the walk looks it up by the second, so nothing matches and the run warns that
the target's contents were not read. It takes a volume with more than one GUID path and a mount made under a
name that is not the first. Planned-folder matching, which mount crossing used before, did not cross it either.

**Fix:** none decided. Possible: record during planning which stored names led to which volume.
**Footprint:** `crates/hodd-vss/src/win/volume.rs`, `crates/hodd-vss/src/path.rs`.
**Existing entries:** BUG-057.

## LAT-104 - Local files in a partly present cloud directory are not backed up or named

**Sources:** swarm work on cloud files (the implementer's residual). **Evidence:** read in source, not run.
**When:** waits on a try on a Windows machine with a cloud provider.

A cloud directory with a recall attribute, meaning some of its entries exist only at the provider, is recorded as
an empty directory with a warning and the `hodd.content_not_captured` mark. Files below it that are local,
including ones never uploaded, are not backed up and are not named one by one. Listing the directory could make the
provider fetch entries.

With `vss = "required"`, the same goes for a backup root below such a directory, where hodd sees its cloud tag: the walk
refuses the root as an error (`classify_ancestor`), even if the root itself is all local. With `preferred`, the
snapshot set is refused instead and every root is read live. Where Windows hides the tag, the
root is read, and `enumerated_recall` queries the partly present parent for the root's name.

**Fix:** none decided. First find out whether Windows can list only the local entries.
**Footprint:** `source/reparse.rs`, `source/sys/windows.rs`, `source/source.rs`.

## LAT-114 - A root's recall-on-open veto is lost without a word when its parent cannot be queried

**Sources:** swarm work on cloud roots (implementer and its spar partner). **Evidence:** read in source, not run.
**When:** now. It takes a root or crossed mount target that has only `FILE_ATTRIBUTE_RECALL_ON_OPEN`, under a parent
that denies listing or whose query fails. No provider is known to set that attribute alone.

`enumerated_recall` asks `FindFirstFileW` for the root's entry in its parent and answers false when that fails. Only
enumeration reports the attribute, so the root is then listed or read as local, with no warning. The same hint is not
looked up for the ancestors of a shadow root (`classify_ancestor`). Since roots below cloud directories are accepted
under VSS, this parent query is also reached for a cloud-tagged root under an untagged parent that has a recall
attribute, which was refused at discovery before.

**Fix:** none decided. Making the failure an error would fail roots that are read today, because `FindFirstFileW` has
no backup intent. A warning would not have that cost.
**Footprint:** `source/sys/windows.rs`, `source/reparse.rs`.

## LAT-115 - The test config guard does not see through links and other aliases

**Sources:** swarm work on the test login and config paths (implementer). **Evidence:** read in source, not run.
**When:** now. It takes an output path that reaches production's files through a link, junction or other alias.

`derive-test-config` refuses an output where either config's files are in the way of the other's, but paths are compared
as text (`state::normalize` is lexical). An alias into production's cache, run directories or state files passes.

**Fix:** none proposed.
**Footprint:** `src/state.rs`, `src/config.rs`.

## LAT-117 - A console close can still be cut short of its last steps

**Sources:** swarm work on interrupts (scout). **Evidence:** read in source, not run.
**When:** now.

A Ctrl-C or Ctrl-Break that arrives after a console close counts as a repeated interrupt, since the close is already
recorded. The handler then ends the process at once, during close cleanup and possibly before the status is written.
Separately, the event log write still follows the status inside the close grace, so a slow journal retry or event log
can lose the event when Windows ends the process. Compaction and run directory pruning are already left to the next
run.

**Fix:** none proposed.
**Footprint:** `src/interrupt.rs` (`request`, `on_console`), `src/supervisor.rs` (`publish_status`).

## LAT-121 - The content-defined chunker rebuilds its tables for every file

**Sources:** swarm work on interop coverage (implementer). **Evidence:** measured in a debug build only, about 1 ms per
file with three reader threads loaded. The release cost was not measured.
**When:** now. It takes a first backup, or any backup that reads many small files.

`RabinChunkIter::new` calls `Rabin64::new_with_polynom`, which computes two tables of 256 entries, one with 63
polynomial reductions per entry. `file_archiver.rs` makes one chunk iterator for each file it reads, also for a file
shorter than the minimum chunk, which is never hashed. The tables depend only on the repository's polynomial.

**Fix:** build the tables once per repository or archive and share them. Measure a release build first.
**Footprint:** `repo/chunker/rabin.rs`, `repo/chunker/rolling.rs`, `repo/archiver/file_archiver.rs`.

## LAT-122 - hodd records a link count for directories and named pipes, restic does not

**Sources:** swarm work on interop coverage (implementer). **Evidence:** found by comparing every node field with stock
restic 0.20.0 on Linux; `hodd_records_the_nodes_stock_restic_records` in `crates/hodd/tests/rest_server.rs` asserts the
difference. Sockets were not compared.
**When:** now.

`node()` in `source/source.rs` stores `links` for every type, restic for files, symlinks and devices only. A
directory's tree id therefore differs from the one restic would store, so the first stock backup into a hodd repository
stores such trees again. Restores were not affected in the tests.

Filing note: the work that found it recorded it as a known difference and did not change it. Leaving the count out
changes the tree ids of the next backup once, with no effect on reuse of file content.

**Fix:** none decided.
**Footprint:** `source/source.rs`, `crates/hodd/tests/rest_server.rs`.

## LAT-123 - An empty configured volume root leaves no node in the snapshot

**Sources:** swarm work on ancestor metadata (scout). **Evidence:** read in source, not run.
**When:** now. It takes a configured root that is a volume root and is empty, or has every entry excluded.

`dir` emits no item for a volume root, which has no stat, and `TreeIterator` only makes ancestors of items, so the
snapshot tree would have nothing at all for that root.

**Fix:** none proposed.
**Footprint:** `source/source.rs`, `repo/archiver/tree.rs`.
**Existing entries:** LAT-009.

## LAT-125 - A run without a worker result reports a summary of zeros

**Sources:** swarm work on run results (scout). **Evidence:** read in source, not run.
**When:** now. It takes a worker that ends without sending its result.

`publish_status` takes the result with `unwrap_or_default()`, so status shows a summary of all zeros, no artifacts
and no file error samples, even when the snapshot was committed with real counts.

Filing note: the warning counts no longer depend on the result, since the worker sends them as they change. The
summary and the file error samples still do.

**Fix:** none proposed.
**Footprint:** `src/supervisor.rs`.

## LAT-126 - A state disk fault at the end of a run can show only in the log

**Sources:** swarm work on the run journal (scout). **Evidence:** read in source.
**When:** now. It takes a status write that is not durable, or a failed journal compaction.

`status::write` returns success on `ReplaceError::NotDurable` after one `log::warn!`, and a failed compaction is also
only a `log::warn!`, after status is written. Neither reaches `status.json` or the event.

Filing note: the code documents both as deliberate. Check those reasons first.

**Fix:** none proposed.
**Footprint:** `src/status.rs`, `src/supervisor.rs`.

## LAT-127 - The pipeline's input lock also covers the source walk

**Sources:** swarm work on index and parent performance (scout). **Evidence:** read in source; the cost was not
measured.
**When:** now.

No readahead sits before `ordered_map`, so the walk itself (`src.entries()`, attribute and stream collection,
`TreeIterator`) runs under its input lock, not only the parent tree reads. A slow source directory stalls workers
asking for their next file.

**Fix:** none proposed.
**Footprint:** `repo/archiver.rs`, `repo/pipeline.rs`.
**Existing entries:** DEF-010 names only the parent tree reads.

## LAT-129 - A backup drops VSS release messages when the release counts as ok

**Sources:** swarm work on VSS diagnostics (scout). **Evidence:** read in source, not run.
**When:** now. It takes a writer status that cannot be read after BackupComplete.

`release_vss` in the supervisor records `Finished.messages` only if `!f.ok`. `finished()` adds "after BackupComplete:
writer status unavailable" while leaving `ok` true, so a backup loses that message. `image` logs all messages.

**Fix:** none proposed.
**Footprint:** `src/supervisor.rs` (`release_vss`), `src/vss.rs`.
**Existing entries:** HYG-050.

## LAT-130 - The COM security warning is lost when snapshot creation fails

**Sources:** swarm work on VSS diagnostics (scout). **Evidence:** read in source, not run.
**When:** now. It takes COM security already set by the process and a failed create.

The VSS worker collects "writer callbacks may fail with access-denied events" into `warnings`, which
`requester::create` attaches only to a successful result. On a failed create, the case it would explain, it is neither
returned nor logged.

**Fix:** none proposed.
**Footprint:** `crates/hodd-vss/src/win/worker.rs`, `crates/hodd-vss/src/win/requester.rs`.
**Existing entries:** HYG-050.

## LAT-134 - A console close can leave a false journal warning and no upkeep

**Sources:** upgrade review of 0b9ecf0 to 3016f7e. **Evidence:** read in commits, not run.
**When:** now. It takes a console close or a Task Scheduler stop.

In a closing console the second try at the journal append comes after the status, so status can say the outcome cannot
be confirmed in the journal although the retry then succeeds. A host whose runs all end in a console close never
compacts its journal or prunes run directories, which are left to the next ordinary end.

**Fix:** none proposed.
**Footprint:** `src/supervisor.rs`.
**Existing entries:** LAT-117, VER-222.

## LAT-135 - What a given-up repository step does afterwards is not in status

**Sources:** upgrade review of 0b9ecf0 to 3016f7e. **Evidence:** read in commits, not run.
**When:** now. It takes a repository that does not answer before the worker starts.

The supervisor stops waiting for the probe, open or listing and the thread goes on until the process ends. Warnings it
raises then are in the run log but not in `status.json`. The time budget is only checked for REST, so a listing of a
local or share repository goes on regardless; it only reads. The run lock is released shortly before the process ends,
so a next run could for a moment share the cache with it.

**Fix:** none proposed.
**Footprint:** `src/supervisor.rs`, `src/repo.rs`.
**Existing entries:** BUG-011.

## LAT-136 - A failed look-up of an artifact is reported as a missing file

**Sources:** swarm work on artifact results (the implementer's spar partner). **Evidence:** read in source, not run.
**When:** now. It takes a store that stops answering right after the snapshot was saved.

After the commit the worker reloads the index and reads each manifest file's entry back from the snapshot
(`check_artifacts` in `src/worker.rs`). If the index cannot be reloaded or a tree cannot be read, the artifacts get
`in_snapshot: false`, and `Run::judge` writes "artifact X missing from the snapshot: could not reload the repository
index: ...". The partial verdict is right, since hooks that delete a stage act on it, but the word "missing" is not:
the snapshot's own count can say that the file is there.

**Fix:** say that the file could not be verified when the look-up failed, and keep "missing" for confirmed absence.
Keep the partial verdict.
**Footprint:** `src/worker.rs`, `src/supervisor.rs`; `status.json` carries the artifact fields.

## LAT-137 - A stopped backup that cannot save its index says so only at debug level

**Sources:** swarm work on unindexed packs (the implementer's spar partner). **Evidence:** read in source, not run.
**When:** now. It takes a backup stopped by an error, a deadline or an interrupt whose final index save then fails.

`PreparedArchive::run` saves the index of the packs already written when the walk or a later step fails. A failure of
that save goes to `log::debug!` alone, and the run reports the first error. The next backup then uploads those packs'
blobs again, and nothing at the default level says why.

Filing note: `brokkr.toml` bans `warn!` in the archiver, so a report has to go through `BackupDiagnostics`.

**Fix:** none proposed.
**Footprint:** `repo/archiver.rs`, `repo/diagnostics.rs`, `src/worker.rs`.
**Existing entries:** HYG-210.

## LAT-138 - Yesterday's dump can pass the artifact check

**Sources:** upgrade review follow-up. **Evidence:** read in source, not run.
**When:** now. A hook leaves an old dump or another file of the promised size at the promised path.

`ExpectedFiles::saw` and `check_artifacts` both accept a regular file of that size there. Neither checks
which dump it is. With no other errors the backup counts as complete for retention too.

**Fix:** none proposed.
**Footprint:** `repo/archiver/expected.rs`, `src/worker.rs`.
**Existing entries:** LAT-062.

## LAT-139 - A queued upload counts as stored

**Sources:** upgrade review follow-up. **Evidence:** read in source, not run.
**When:** now, behind a proxy that answers 202 Accepted and later loses the upload.

`Reply::acknowledged` accepts every 2xx. For `Publication::Bytes`, `publish` takes that reply without
reading back the file. A lost pack can leave a successful backup with missing data. Rest-server itself
answers 200.

**Fix:** none proposed.
**Footprint:** `src/rest.rs`.

## LAT-140 - Linux owner names can vary between backups

**Sources:** upgrade review 3, finding 7. **Evidence:** read in source, not run.
**When:** now, with many owners and a slow account directory.

One walk waits 60 seconds in total for user and group lookups. Where time runs out can change each
night. Numeric ids stay, but names can disappear and return, changing directory metadata and causing
repeated warnings.

**Fix:** none proposed.
**Footprint:** `crates/hodd-source/src/sys/owners.rs`.

## LAT-141 - Console close can falsely report an incomplete run log

**Sources:** WIN-TESTS. **Evidence:** status and uploaded logs from Windows run 51694045963.
**When:** now, on console close, logoff or shutdown while an after hook runs.

In both `cleanup-close` and `cleanup-interrupt-close`, status warned that one line was still
unwritten. Each uploaded `hodd.log` held every line, including that warning and the final record.
The hook warning came in the same millisecond. The cleanup hook had used up the close deadline,
so `Delivery::loss` gave `settle` no time to confirm delivery of that line.

**Fix:** none proposed.
**Footprint:** `crates/hodd/src/logging/delivery.rs`.

# Part 2: waits on, or resolved by, new work

## LAT-004 - Reconciliation cannot prove who wrote the only snapshot with a run's tag

**Sources:** prune L13, contract L4. **Evidence:** read in source; a forged snapshot was not tried.
**When:** waits on hodd's own server.

A run that never recorded its snapshot id is looked up by its run tag. `published_snapshot` refuses every
case where the repository shows a conflict: an incomplete listing, several untouched snapshots with the
tag, or a rewritten copy whose original is missing. It cannot see a conflict that is gone. If the real
snapshot was forgotten before the next run and a client with the repository key wrote another with the
same tag, host and paths, that one is recorded as the run's snapshot and, if it shows itself as complete,
can become the parent.

**Fix:** use the run query of hodd's server, which returns the exact id (contract 6.1).
**Footprint:** `src/supervisor.rs`; hodd's server (new).
**Existing entries:** DES-050 (where these rules live), LAT-049.

## LAT-008 - A snapshot does not say whether a directory is complete

**Sources:** restore L4. **When:** with hodd's own restore.

An entry recorded empty without being read now carries `hodd.content_not_captured`. Entries that
are missing from a directory, because they were excluded or failed to read, leave no trace in it.
Record that a directory's membership is complete, bound to its subtree id, and the same for the root
in a snapshot field (`research-restore.md` 2.2). A mark on every directory would make stock restic
warn on every restore, so this waits until hodd restores by itself. Hodd's own restore must never
replace a live file, or delete below a live directory, from an entry marked as not captured. Absence
of the mark means unknown.
**Footprint:** `repo/archiver.rs`, `repo/archiver/tree_archiver.rs`,
`repo/repofile/snapshotfile.rs`.

## LAT-012 - A snapshot does not say whether a link was a junction or a symlink

**Sources:** restore L2. **Evidence:** verified.
**When:** when hodd has its own restore, or if the user accepts the cost below.

A junction and a directory symlink to the same target give the same node. The raw substitute name
and the symlink's relative flag are not recorded either. The target itself is right, and
`windows.file_attributes` still tells a directory link from a file link. Snapshots taken until this
changes lose the difference for good.

Not recorded for now: the node format has no field for it, extra generic attributes make stock restic
ask for an upgrade on every restore, and restic recreates both kinds as symlinks whatever is recorded.
The reason is stated at `parse_link`, and the README's restore section tells the operator.
**Footprint:** `source/reparse.rs`, `source/source.rs`, `source/winattrs.rs`.

## LAT-045 - hodd cannot set an unreadable index file aside itself

**Sources:** restore L10, prune L3, contract L3. **Evidence:** verified in all three; confirmed.
**When:** waits on hodd's own repair, under the contract's rules.

One index file that is damaged, or uploaded by a faulty or hostile client, stops all backups to that
repository, on purpose. Today the way out is stock restic by hand, as `docs/maintenance.md` describes.

**Fix:** a repair command that sets the file aside. The contract leaves it out of the first version
and says it should follow soon. Setting an index aside must end all sessions first and mark the
repository as unadopted, because it may take coverage from good packs (contract 6.4). An admitter,
which would prevent such uploads, is not in the first version.
**Footprint:** hodd's repair (new), hodd's server (new), `src/cli.rs`, `docs/maintenance.md`.
`repo/index.rs` keeps its strict behaviour.

## LAT-046 - Backups trust the index without reading the stored data

**Sources:** contract L2. **Evidence:** verified; confirmed.
**When:** waits on hodd's own check.

A backup skips data that the index lists. Neither parent reuse nor new chunks read the stored copy. If
that copy is damaged, new snapshots refer to it as well and cannot be fully restored.

**Fix:** make regular data verification part of the product, since without an admitter nothing else
finds this. Damaged packs are then marked, so that backups upload the data again (contract 6.2,
`mark_damaged`).
**Footprint:** hodd's check (new), hodd's server (new).

## LAT-047 - Nothing reliably notices a deleted snapshot

**Sources:** check L15. **Evidence:** corrected; agreed by both readers.
**When:** resolved by hodd's own server.

If a snapshot file disappears, no check fails. The hosts' journals could show some cases, but they
discard old history.

**Fix:** a separate record on the NAS of snapshots committed and retired. The contract's state document
is that record: a published snapshot without a file raises an alarm and stops destruction (contract 3.1
and 5.1).
**Footprint:** hodd's server (new).
**Existing entries:** LAT-048.

## LAT-048 - A forgotten backup counts as fresh until the next run lists the repository

**Sources:** prune L11. **Evidence:** read in source.
**When:** resolved by hodd's own server. Matters more once hodd prunes.

A run with a complete snapshot listing passes over a complete backup whose snapshot is gone, and the
journal remembers it. `status` itself works offline. So if the last complete backup is forgotten after the
last such run, `status --max-age` counts it as fresh until a run lists the repository again.

**Fix:** answer the freshness question from the server's receipts. The contract's run query says whether
a run's snapshot is live, in the trash or absent (6.1). It does not say whether the backup was complete.
**Footprint:** `src/status.rs`, `src/commands.rs`; hodd's server (new).

## LAT-049 - A forgotten backup is recorded as not committed if its run never recorded the outcome

**Sources:** contract L5. **Evidence:** the code is verified; the effect is inferred.
**When:** resolved by hodd's own server.

The outcome is journaled once the snapshot set is released, before the after hooks. If the run is killed
between the snapshot's upload and that point, or the journal cannot be written, and the snapshot is
forgotten before the next run, `reconciled_entry` finds nothing in a complete listing and records `not`
with `reconciled`. In fact the run committed.

**Fix:** use the run query, which still finds the snapshot while it is in the trash (contract 6.1).
**Footprint:** `src/supervisor.rs`; hodd's server (new). Do it with the second half of LAT-004.

## LAT-050 - An upload damaged on the way is not sent again

**Sources:** server L6. **Evidence:** verified. The report does not list it among the findings its
partner confirmed.
**When:** waits on hodd's own server.

rest-server answers 400 when the content does not match its name. hodd treats every 400 as permanent,
so one damaged transfer fails the backup. A plain 400 does not say whether a retry would help.

**Fix:** hodd's server answers 400 with a typed integrity reason (contract 4.5), and the client retries
on that reason only. Do not retry every 400.
**Footprint:** `src/rest.rs`; hodd's server (new).

## LAT-051 - A full quota on rest-server looks like a passing fault

**Sources:** server L7. **Evidence:** verified; confirmed.
**When:** resolved by hodd's own server.

When rest-server passes its quota in the middle of an upload, it answers 500 instead of 507. hodd
retries a 500, so a full server costs all the retries and gives a misleading error.

**Fix:** hodd's server answers 507 for no space and over quota (contract 4.5) and reserves the declared
size before it accepts the body. hodd already treats 507 as permanent.
**Footprint:** hodd's server (new).

## LAT-052 - A missing type directory fails hodd's listing over REST

**Sources:** server L8. **Evidence:** verified; confirmed.
**When:** resolved by hodd's own server.

If a directory such as `snapshots/` does not exist on the server, the listing answers 404. restic reads
that as empty and hodd as an error.

**Fix:** hodd's server lists a missing directory as `[]`, but only when answering a reader. For its own
start and for maintenance it is an error (contract 11.2). Do not make the client read 404 as empty:
rest-server also sends 404 for a directory that has files, when an upload is renamed while it lists.
`src/rest.rs` retries a listing's 404 for that reason and then fails.
**Footprint:** hodd's server (new). `src/rest.rs` keeps its behaviour.

## LAT-054 - The server report contradicts itself on when a session is cut off

**Sources:** contract L7. **Evidence:** the contract's reading of the report.
**When:** resolved by building hodd's own server to the contract.

`research-server.md` refuses sessions that are older than any change, but also waits until no session is
left before it changes anything. An implementer who follows it would cut off long backups for no reason.

**Fix:** build section 4 of `contract.md`. Maintenance ends a session only if it was open when the packs
were condemned and has lapsed or passed the age cap. There are no epochs and no waiting phases.
Sections 6.4 and 6.5 of the server report are replaced entirely.
**Footprint:** hodd's server (new).

## LAT-055 - The marked-pack read path must not be removed

**Sources:** prune L2, contract L6. **Evidence:** the contract verified it in source.
**When:** decided. The change itself waits on hodd's own server sessions.

DES-013 proposes to delete the code that reads directories from packs marked for deletion, as a leftover
from rustic. hodd's prune needs that behaviour: a client must treat packs excluded by the server as
absent, but may still read their trees as parents.

**Fix:** keep `extend_marked` and `get_marked_trees`, and feed them from the server's list of excluded
packs. `GlobalIndex::load` must split entries by that list before it fills either collection. Reading
rustic's own marks from index files can go. Do not work DES-013 as written.
**Footprint:** `repo/index.rs`, `repo/index/binarysorted.rs`, `repo/repository.rs`, `src/protocol.rs`,
`src/worker.rs`, `notes/design.md`.
**Existing entries:** DES-013.

## LAT-056 - Deleting a local repository file is not safe against power loss

**Sources:** prune L4, check L4. **Evidence:** the code is verified and confirmed. The effect after a
power loss is inferred.
**When:** resolved by hodd's own store. Must be in place before prune and repair.

`LocalBackend::remove` deletes a file without syncing its directory, while writes do sync. After a power
loss, packs may be gone while the old indexes that name them are back. The only files hodd deletes from
a repository today are leftover temporaries, in maintenance and not through `remove`, so it does no harm
yet.

**Fix:** the store does all removing: link into the trash, sync, unlink, sync, with every directory synced
in a fixed order (contract 4.9). The backend's own durable delete, proposed in the prune report, is not
needed. Filing note: remove `remove` from `LocalBackend` or document it as not durable, so nobody uses it.
**Footprint:** hodd's store (new), `repo/backends/local.rs`.
**Existing entries:** DES-003 proposes to drop `remove`. BUG-058 covers directory syncs on Windows.

## LAT-057 - hodd's own server, prune and repair need the guard against missing directories

**Sources:** check L5. **Evidence:** confirmed.
**When:** waits on hodd's own prune, repair and server. Must be in place before they remove anything.

`RepoLayout::list` returns an empty list when a type directory does not exist. `hodd maintenance` guards
restic's prune against that with `has_snapshots`, but restic lists again itself, so a volume that goes away
in between is not caught. hodd's own prune can check the same listing that it deletes by.

**Fix:** for the server's start and for its maintenance, a missing directory is an error (contract 11.2).
"Packs but no snapshots" also stops destruction unless nothing was ever published (6.3).
**Footprint:** `repo/backend/layout.rs`, `repo/backends/local.rs`; hodd's store and prune (new).

## LAT-058 - The strict listing stops at some damage and ignores the rest

**Sources:** check L6. **Evidence:** confirmed.
**When:** waits on hodd's own check.

A pack in the wrong shard, an uppercase shard name or a file over 4 GiB ends the whole listing with an
error. Other odd names are silently ignored. Backups need this strictness, but a check should report both
kinds and go on.

**Fix:** a second listing that returns files together with what was wrong. The strict one stays for
backups.
**Footprint:** `repo/backend/layout.rs`, `repo/backends/local.rs`; hodd's check (new).

## LAT-059 - Rewriting a snapshot would lose fields

**Sources:** check L3. **Evidence:** confirmed. Harmless while hodd only creates snapshots.
**When:** waits on hodd's own repair. Must be in place before anything rewrites snapshots.

`SnapshotFile` has no field for restic's `excludes` and drops fields it does not know. Reading a snapshot
and writing it back would lose them.

**Fix:** edit snapshots and trees as raw JSON, keeping unknown fields (`research-check.md` 8.4).
**Footprint:** `repo/repofile/snapshotfile.rs`; hodd's repair and copy (new).

## LAT-060 - An upload that could not be read back is accepted with a warning

**Sources:** check L16. **Evidence:** confirmed. The report calls it reasonable for backups.
**When:** waits on hodd's own key removal, repair and prune.

If the server confirms an upload but reading it back fails, `write_new` logs a warning and carries on
(`ReadBack::Unknown`). That is too weak if the next step deletes the old key, index or pack that the new
file replaces.

**Fix:** before removing anything, require that the replacement was read back and is correct. For a new
key, read that exact file and open the config with it (`research-check.md` section 10). The contract also
requires replacement indexes to be read back first (4.9).
**Footprint:** `src/rest.rs`, `repo/backend.rs`, `repo/repofile/keyfile.rs`; hodd's key commands,
repair and prune (new).

## LAT-061 - Verification of written data can be switched off

**Sources:** check L17. **Evidence:** confirmed.
**When:** waits on hodd's own repair and copy.

The repository setting `extra_verify` can be false, and hodd then does not check data after compressing
and encrypting it. When on, it checks the prepared bytes, not the stored file. Repair and copy may replace
the only good copy, so they must not rely on it.

**Fix:** repair and copy always verify, whatever the setting, and read the stored result back.
**Footprint:** `repo/backend/decrypt.rs`, `repo/repofile/configfile.rs`; hodd's repair and copy (new).

## LAT-062 - The artifact check does not look at content

**Sources:** restore L25. **Evidence:** found by the partner. The report's author did not mark it as
checked.
**When:** waits on the content reader that hodd's own restore needs.

After a backup, `check_artifacts` confirms that each file a hook promised, such as an SQL backup, is in
the snapshot as a regular file of the declared size. It does not read the content, so a damaged stored
copy passes.

**Fix:** read the content through the new reader and check it.
**Footprint:** `src/worker.rs`, `repo/repository.rs`; the content reader (new).

## LAT-063 - restic and rustic have repair and copy bugs that hodd must not repeat

**Sources:** check L19. **Evidence:** confirmed in source at both current development versions, under the
conditions in `research-check.md` 3.3. Not reproduced. Reproduce before reporting upstream.
**When:** waits on hodd's own check, repair and copy, as regression tests for them.

The most serious:

- restic `repair snapshots` deletes a snapshot whose root directory will not load, even without
  `--forget`.
- restic `repair packs` deletes packs it could not read.
- `copy` in both tools skips a missing data blob and saves an incomplete snapshot anyway.
- rustic saves a repaired snapshot before the data it refers to.
- rustic `check --read-data` reads nothing at all after one bad tree.

**Fix:** follow the repair rules in `research-check.md` section 8, and write the tests in its sections 3.4
and 14. The maintenance guide warns operators until then.
**Footprint:** tests for hodd's check, repair and copy (new), `crates/hodd-test-fixture/src/`.

## LAT-064 - restic's prune deletes unindexed packs before it repacks

**Sources:** prune L12. **Evidence:** verified; confirmed in `PrunePlan.Execute`.
**When:** waits on hodd's own prune. Until then `hodd maintenance --apply` runs restic's.

If an index file was lost, the packs it listed may hold the only copy of their data. restic removes them
early. It is protected only when a needed blob shows as missing first.

**Fix:** hodd's prune treats an unindexed pack like any other: it is condemned first and retired in a later
run after proof (contract 4.6 and 4.9). If the data is needed, prune stops and asks for a repair.
**Footprint:** hodd's prune and its tests (new).

## LAT-065 - rustic loads the index before it lists snapshots

**Sources:** prune L10. **Evidence:** the order is confirmed; the failure is inferred.
**When:** waits on hodd's own prune, as a rule and a test.

If a backup finishes between the two steps, rustic's prune sees a snapshot whose data is not in its index
and fails. That is safe, but with frequent backups it would happen often.

**Fix:** list snapshots first, then indexes, then packs, after the barrier and a fresh inventory (contract
4.8). Test it with a backup that finishes between the steps.
**Footprint:** hodd's prune and its tests (new).

## LAT-066 - rustic can lose a pack with exactly 65,536 used blobs

**Sources:** prune L8. **Evidence:** verified and confirmed in source, not reproduced. Worth reporting
upstream after a reproduction.
**When:** waits on hodd's own prune, as a rule and a test.

rustic counts a pack's used blobs in 16 bits. At 65,536 the count becomes zero in a build without overflow
checks, the pack looks unused and is marked for deletion. hodd's packs stop at 10,000 blobs
(`PACK_BLOB_LIMIT`), so only packs written by other tools are affected.

**Fix:** use wide counters in hodd's prune, and test this exact count.
**Footprint:** hodd's prune and its tests (new).

## LAT-067 - rustic divides by zero when all unused space is allowed

**Sources:** prune L9. **Evidence:** verified and confirmed, at the core API.
**When:** waits on hodd's own prune, as a rule and a test.

A `max-unused` of 100 percent leads to a division by zero in rustic. restic rejects the value.

**Fix:** reject 100, and compute the allowance as `p / (100 - p) * used` (`research-prune.md` section 8).
**Footprint:** hodd's prune planner and its options (new).

## LAT-068 - rustic's restore writes through hard links

**Sources:** restore L21. **Evidence:** inferred; the partner agreed.
**When:** waits on hodd's own restore, as a rule and a test.

Writing over an existing file in place also changes every other name of the same file, perhaps outside the
part being restored.

**Fix:** write to a private staging directory and rename into place. Change metadata in place only when the
file is known to have one name (`research-restore.md` 4.4 and 4.5).
**Footprint:** hodd's restore and its tests (new).

## LAT-069 - rustic's `--delete` can remove a file that differs only in case

**Sources:** restore L23. **Evidence:** inferred; the partner agreed.
**When:** waits on hodd's own restore, as a rule and a test.

On a file system that ignores case, the snapshot has `Foo` and the disk shows `foo`. rustic takes `foo` for
an extra file and can delete it.

**Fix:** compare names by the destination's own rules (`research-restore.md` 4.12).
**Footprint:** hodd's restore and its tests (new).

## LAT-070 - rustic's dry run creates the restore directory

**Sources:** restore L28. **Evidence:** found by the partner, then verified.
**When:** waits on hodd's own restore, as a rule and a test.

A dry run should change nothing, but rustic creates the destination directory.

**Fix:** a dry run in hodd must not touch the destination (`research-restore.md` 4.3).
**Footprint:** hodd's restore and its tests (new).

## LAT-071 - rustic writes wrong device numbers to tar

**Sources:** restore L22. **Evidence:** verified, corrected.
**When:** waits on hodd's own dump, as a rule and a test.

The major number of a device is always 0 in rustic's tar output. Reversing the shift would not fix it:
Linux device numbers need proper decoding.

**Fix:** decode both numbers correctly in hodd's dump, and test with a large device number.
**Footprint:** hodd's dump and its tests (new).

## LAT-072 - Documents that go stale when check, prune and repair land

**Sources:** check L18. **Evidence:** confirmed.
**When:** with hodd's own check, prune and repair, in the same commits.

- `crates/hodd-repo/README.md`: "Stock restic handles restore and maintenance".
- The start of `docs/maintenance.md`: "The command uses stock restic".
- The premise of DES-013 in `notes/design.md`, that hodd leaves prune to restic (LAT-055).
- The check and prune items in `notes/todo.md`.

**Fix:** revise each when its feature lands.
**Footprint:** `crates/hodd-repo/README.md`, `docs/maintenance.md`, `notes/design.md`, `notes/todo.md`.

## LAT-073 - Documents and scripts that go stale when restore lands

**Sources:** restore L13. **Evidence:** verified; confirmed.
**When:** with hodd's own restore, in the same commits.

To revise: `crates/hodd-repo/README.md`, the comment on `Repository::get_tree`,
`passed_over_keys_warning`, `docs/windows-pilot.md`, `ps/server-smoke.ps1`, `scripts/windows-e2e.ps1` and
`scripts/windows-sql.ps1`. They describe or use stock restic for restoring.

**Fix:** revise them, but keep a stock restic restore in the tests, since it proves the repository format.
**Footprint:** the files above, with `repo/repository.rs` for the first comment and `src/repo.rs` for the
second.

## LAT-094 - A snapshot does not say which Windows directories were case-sensitive

**Sources:** swarm work on uncaptured content; `research-restore.md` 2.2 item 7. **Evidence:** read in source.
**When:** when hodd has its own restore, or if the user accepts the cost below.

NTFS has a case-sensitivity flag per directory. hodd does not read it, and the recorded names do not show it.
Snapshots taken until this changes lose it for good.

Not recorded for now: only a hodd generic attribute on those directories could hold it, stock restic would then ask
for an upgrade on every restore of such a snapshot, and it cannot set the flag. An absent attribute would have to
mean unknown, since older snapshots lack it too.
**Footprint:** `source/source.rs`, `source/sys/windows.rs`, `source/attributes.rs`.

# Coverage

All 81 laterals. Bold marks an entry that merges several.

| Report | Lateral to entry |
|---|---|
| research-server.md (12) | L1: 005. L2: 021. L3: 020. L4: 022. L5: **003**. L6: 050. L7: 051. L8: 052. L9: 033. L10: 037. L11: 001. L12: 032 |
| research-restore.md (28), L1 to L14 | L1: 011. L2: 012. L3: 009. L4: 008. L5: 010. L6: 007. L7: **015**. L8: 016. L9: 017. L10: **045**. L11: 019. L12: 044. L13: 073. L14: **043** |
| research-restore.md, L15 to L28 | L15: 014. L16: 028. L17: 026. L18: 029. L19: 030. L20: 031. L21: 068. L22: 071. L23: 069. L24: 018. L25: 062. L26: 013. L27: 027. L28: 070 |
| research-prune.md (13) | L1: 036. L2: **055**. L3: **045**. L4: **056**. L5: 053. L6: 023. L7: **003**. L8: 066. L9: 067. L10: 065. L11: 048. L12: 064. L13: **004** |
| research-check.md (21) | L1: 002. L2: **015**. L3: 059. L4: **056**. L5: 057. L6: 058. L7: 035. L8: 024. L9: 042. L10: 006. L11: 041. L12: 039. L13: 034. L14: 038. L15: 047. L16: 060. L17: 061. L18: 072. L19: 063. L20: 025. L21: **043** |
| contract.md (7) | L1: 040. L2: 046. L3: **045**. L4: **004**. L5: 049. L6: **055**. L7: 054 |
