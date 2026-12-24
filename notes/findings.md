# Findings from the restic replacement research

Every lateral finding from the five reports in `notes/replace-restic/`, merged and ordered for
`orchestrate resolve swarm` to take from one by one. The reports hold 81 laterals. The coverage
table at the end maps each one to its entry.

The owner has ruled that all of these are taken at face value and queued. Nothing here was
filtered or downgraded. The reports came from reading source: nothing was built, run or
reproduced. The evidence line of each entry says what the implementer should check first.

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
  while working other entries; the coverage table does not list those.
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

Order: Part 1 can be worked now, live defects and data-loss risks first. Part 2 waits on new work.
Within each part, prerequisites come first. Several entries share a file, most often
`docs/maintenance.md`, `README.md` and `src/rest.rs`, and cannot run side by side.

# Part 1: can be worked now

## LAT-004 - Reconciliation cannot prove who wrote the only snapshot with a run's tag

**Sources:** prune L13, contract L4. **Evidence:** read in source; a forged snapshot was not tried.
**When:** waits on hodd's own server.

A run whose result was lost is looked up by its run tag. `published_snapshot` refuses every case where
the repository shows a conflict: an incomplete listing, several untouched snapshots with the tag, or a
rewritten copy whose original is missing. It cannot see a conflict that is gone. If the real snapshot
was forgotten before the next run and a client with the repository key wrote another with the same tag,
host and paths, that one is recorded as the run's snapshot and can become the parent.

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

## LAT-009 - Capture real metadata above backup roots

**Sources:** restore L3. **When:** now.

Replace the defaults from `ancestor_metadata` with real metadata for ancestors and volume roots.
Record whether a directory is real or synthesised (`research-restore.md` 2.2). Hodd's own restore
must never apply synthesised metadata to an existing directory.
**Footprint:** `repo/archiver/tree.rs`, `source/source.rs`, `source/roots.rs`,
`crates/hodd-repo/README.md`, `crates/hodd/tests/rest_server.rs`.
**Existing entries:** DES-017 proposes the same capture change.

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

## LAT-040 - A backup can leave finished packs out of the index for hours

**Sources:** contract L1. **Evidence:** the behaviour is confirmed. The lost reuse after a crash is
inferred.
**When:** now. hodd's prune is already designed for it.

The indexer saves its pending index after 5 minutes, but looks at the clock only when a pack is added.
If a backup finds nothing new to store, the last packs can stay unindexed for hours. If the process
then dies, the next backup cannot reuse them and uploads their data again. A normal end, and some
failures, do save the rest.

**Fix:** none proposed. For prune, the contract's barrier covers it, and an age limit on unindexed
packs would not (4.6). Filing note: a timer in the indexer would reduce the lost work.
**Footprint:** `repo/index/indexer.rs`, perhaps `repo/blob/packer.rs`.
**Existing entries:** HYG-006 notes the same age check.

## LAT-087 - A log write that fails partway glues the next line onto it

**Sources:** swarm work on log delivery. **Evidence:** read in source, not reproduced.
**When:** now.

The log writer writes each line with `write_all`. If part of a line reaches the file before the error (a full disk
that is then freed), the next line starts on the same text line, so its timestamp and run tag sit in the middle of
it. Status already reports the first failed write.

**Fix:** none proposed.
**Footprint:** `src/logging/delivery.rs`.

## LAT-089 - Indexes hodd already wrote hold a null length that restic's development tree refuses

**Sources:** swarm work on damaged reads (scout and implementer). **Evidence:** read in restic's source, not
reproduced.
**When:** before the restic on any host is upgraded past the pinned version. With the next entry, on the
index size limit, it decides when that can happen.

hodd wrote `"uncompressed_length":null` for uncompressed blobs (compression off, version 1 repositories, empty
blobs) until it began omitting the field. restic's `decodeJSONUint` in
`internal/repository/index/index_decode_go127.go` (commit 1f76eb6a2, used when built with go1.27) accepts only a
number. No tag in the local restic clone contains that commit, and the pinned 0.20.0 reads these indexes. Index
files are immutable, so existing ones stay as they are. If a release ships that decoder, a repository holding one
fails to load in it. rustic writes `null` too.

**Fix:** none decided. Possible: report it to restic before a release, or rebuild the affected indexes with a
restic that still reads them (not tried). Keep restic at the pinned version until this is settled.
**Footprint:** `scripts/interop-versions.env`, `docs/maintenance.md`; perhaps `repo/repofile/indexfile.rs`.

## LAT-090 - hodd accepts indexes of twice the size restic's development tree will read

**Sources:** check L11, swarm work on the small items. **Evidence:** read in source.
**When:** before the restic on any host is upgraded past the pinned version, with the entry above.

`FileType::max_stored` allows 256 MiB for an index. restic 0.20.0 has no limit. Development commit 00b2f19c3 caps
indexes at 128 MiB (keys, locks and config at 1 MiB, snapshots uncapped). The comment at `max_stored` says so
already; the ceiling itself was left alone and is an open question.

Filing note: the indexer saves at `INDEX_BATCH_BLOB_THRESHOLD` (50,000 blobs), so by reading, the indexes hodd
writes stay far below 128 MiB. Check first whether this limit can affect any real repository at all, and so
whether it has any say in the upgrade.

**Fix:** none proposed. Filing note: lower the index ceiling, or record why it stays.
**Footprint:** `repo/backend.rs`, `repo/index/indexer.rs`.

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

## LAT-094 - A snapshot does not say which Windows directories were case-sensitive

**Sources:** swarm work on uncaptured content; `research-restore.md` 2.2 item 7. **Evidence:** read in source.
**When:** when hodd has its own restore, or if the user accepts the cost below.

NTFS has a case-sensitivity flag per directory. hodd does not read it, and the recorded names do not show it.
Snapshots taken until this changes lose it for good.

Not recorded for now: only a hodd generic attribute on those directories could hold it, stock restic would then ask
for an upgrade on every restore of such a snapshot, and it cannot set the flag. An absent attribute would have to
mean unknown, since older snapshots lack it too.
**Footprint:** `source/source.rs`, `source/sys/windows.rs`, `source/attributes.rs`.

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

## LAT-100 - `archive_with_parent_outcome` is left for two tests

**Sources:** swarm work on parent warnings (implementer). **Evidence:** read in source.
**When:** now, once nobody else is editing the two test files.

`Repository::archive_with_parent_outcome` only wraps `prepare_archive` and `PreparedArchive::run`, and drops the
parent's outcome on an error. Its callers are one test each in `rest_server.rs` and `restic_rewrite.rs`, and
neither uses the outcome.

**Fix:** call `Repository::archive` in both tests and delete the method.
**Footprint:** `repo/commands/backup.rs`, `crates/hodd/tests/rest_server.rs`,
`crates/hodd-repo/tests/restic_rewrite.rs`.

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

With VSS, the same goes for a backup root below such a directory, where hodd sees its cloud tag: the walk refuses
the root as an error (`passable_ancestor`), even if the root itself is all local. Where Windows hides the tag, the
root is read, and `enumerated_recall` queries the partly present parent for the root's name.

**Fix:** none decided. First find out whether Windows can list only the local entries.
**Footprint:** `source/reparse.rs`, `source/sys/windows.rs`, `source/source.rs`.

## LAT-107 - Maintenance leaves config temporaries, and the guide does not say so

**Sources:** swarm work on leftover uploads (implementer). **Evidence:** read in source.
**When:** now.

A killed write of the repository config by hodd leaves `config-tmp-<random>` in the repository root.
`LocalBackend::leftover_uploads` looks only where files other than the config are written. Its doc comment says so;
"Temporary files of interrupted uploads" in `docs/maintenance.md` names the directories covered and does not
mention the root file among those to delete by hand.

**Fix:** none proposed.
**Footprint:** `repo/backends/leftovers.rs`, `docs/maintenance.md`.

## LAT-108 - Nothing warns about names that differ only in case

**Sources:** swarm work on uncaptured content (implementer). **Evidence:** inferred from how Windows looks up names,
not run.
**When:** now.

A case-sensitive Windows directory, or a Linux one, can hold `A` and `a`. Restored with stock restic to an ordinary
case-insensitive Windows directory, one would be expected to replace the other. Neither the backup nor the restore
section of `README.md` says so.

**Fix:** none proposed.
**Footprint:** `README.md`, perhaps `source/source.rs`.
**Existing entries:** LAT-094 (which directories were case-sensitive), LAT-069.

## LAT-109 - Snapshots carry no username, uid or gid

**Sources:** swarm work on uncaptured content and on names (implementer and scout). **Evidence:** read in source.
**When:** now. It happens on every backup.

Stock restic fills `username`, `uid` and `gid` of a snapshot from the user that ran the backup. hodd's
`SnapshotOptions` has no setting for them and `SnapshotFile::from_options` leaves them empty. Whether that is
deliberate was not established. The names now recorded on Unix nodes are a different thing.

**Fix:** none proposed.
**Footprint:** `repo/repofile/snapshotfile.rs`, `src/worker.rs`, `src/supervisor.rs`.

## LAT-110 - The NAS cannot see whether a backup's artifact checks passed

**Sources:** swarm work on retention (implementer and its partner). **Evidence:** read in source.
**When:** now, on a host with a manifest hook.

The worker checks the manifest artifacts after the snapshot is written, and the result goes only to the journal and
`status.json` on the backup host. The snapshot's `hodd-artifact-checks` tag says only that there were checks, so
`hodd maintenance` treats every such snapshot as of unknown completeness and spares only the newest of them beyond
the policy. A run with no source errors but a missing or wrong-sized artifact, for example because an exclude covers
it, can then push out an earlier good one of the same day, week or month. `docs/maintenance.md` states the limit.

**Fix:** have the run leave the result where the NAS can read it, for example by checking the artifacts before the
snapshot is written.
**Footprint:** `src/worker.rs`, `src/maintenance/retention.rs`, `docs/maintenance.md`.

## LAT-111 - A killed worker takes its warning counts with it

**Sources:** swarm work on parent warnings (implementer). **Evidence:** read in source.
**When:** now. It takes such damage or notes in a run that is stopped at the deadline or on an interrupt.

The worker sends the per-kind summaries of walk notes and repository damage (`note_warnings`) and the counts of failed
parent tree lookups and rejected parent nodes only when the archive returns. A killed run has none of them in status.
The walk notes, changed files, wrong index lengths and undecodable parent trees are still in the run log line by
line. The two parent counts are nowhere, since the library writes those failures as `debug!`.

**Fix:** none proposed.
**Footprint:** `src/worker.rs` (`execute`, `parent_warnings`), `repo/archiver/parent.rs`.

## LAT-112 - A journal failure that the retry recovers from is only in the log

**Sources:** swarm work on the run journal (scout and implementer). **Evidence:** read in source, not run.
**When:** now. It takes a transient write failure of `runs.jsonl` at the end of a run.

When `record_outcome` fails to append and the second attempt in `publish` succeeds, one `log::warn!` line is the only
trace. Status has no warning about a state disk that failed a write, and the run also skips compaction.

**Fix:** none proposed.
**Footprint:** `src/supervisor.rs`.

## LAT-113 - Snapshots with the same time have no fixed order

**Sources:** swarm work on snapshot equality (implementer). **Evidence:** read in source.
**When:** now. It takes two snapshots with exactly the same time.

`select_parent` picks with `max_by_key` on the time, and `hodd snapshots` sorts by the time alone, so equal times come
out in the arbitrary order of the listing. Retention orders by time and then id. Either candidate is a valid parent,
and the listing prints both, so the only effect is a choice or an order that can differ from one call to the next.

**Fix:** order by time and then id in both places.
**Footprint:** `src/supervisor.rs` (`select_parent`), `src/commands.rs`.

## LAT-114 - A root's recall-on-open veto is lost without a word when its parent cannot be queried

**Sources:** swarm work on cloud roots (implementer and its spar partner). **Evidence:** read in source, not run.
**When:** now. It takes a root or crossed mount target that has only `FILE_ATTRIBUTE_RECALL_ON_OPEN`, under a parent
that denies listing or whose query fails. No provider is known to set that attribute alone.

`enumerated_recall` asks `FindFirstFileW` for the root's entry in its parent and answers false when that fails. Only
enumeration reports the attribute, so the root is then listed or read as local, with no warning. The same hint is not
looked up for the ancestors of a shadow root (`passable_ancestor`). Since roots below cloud directories are accepted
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

## LAT-116 - `derive-test-config` creates its output directory with inherited permissions

**Sources:** swarm work on the test login and config paths (scout). **Evidence:** read in source.
**When:** now.

The command makes the directory with `std::fs::create_dir_all`, not `platform::create_private_dir_all`, before it
checks that it is empty. The config file in it is private, but the directory takes whatever it inherits, and
`password set` then writes the test password file there.

**Fix:** none proposed.
**Footprint:** `src/commands.rs` (`derive_test_config`).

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

## LAT-118 - The README's exit table does not say that a scheduler stop can record exit 1

**Sources:** swarm work on interrupts (scout). **Evidence:** the Windows Server 2022 time limit test recorded in the
pilot guide and in `interrupt.rs`.
**When:** now.

The table gives 130 for "console close". Task Scheduler's time limit stop delivers a console close, and when the worker
dies before the supervisor sees it, the status records exit 1. `docs/windows-pilot.md` and the module doc of
`interrupt.rs` say so, the README does not.

**Fix:** say it under the README's exit codes.
**Footprint:** `README.md`.

## LAT-119 - The README's account of a link as a backup path holds only for live reads

**Sources:** swarm work on cloud roots (scout). **Evidence:** read in source, not run.
**When:** now.

"Configure" says that a backup path that is a symlink, junction or volume mount is recorded as an error. With
`vss = "required"`, discovery refuses it and the whole run exits 22. With `preferred`, the one root fails the snapshot
set and every root is read live, and the walker then records the link root as an error.

**Fix:** describe all three modes, or change what VSS does with a link root.
**Footprint:** `README.md`, `vss/win/volume.rs`.

## LAT-120 - rest-server neither removes a failed config upload nor syncs a good one

**Sources:** swarm work on snapshot equality and init (scout). **Evidence:** read in the source of the clone in
`research/rest-server`, which is newer than the pinned release. The pinned release was not checked, nothing was
reproduced.
**When:** now. It takes a failure or power loss during `init`.

`saveConfig` creates the config exclusively and, if copying the body fails, answers 500 and leaves the partial file, so
later uploads get 403 and the repository has a config that cannot be read. It also never calls `syncFile`, unlike
`saveBlob`. hodd takes an acknowledged config as stored without reading it back, and the doc of `publish` says that
rest-server syncs a file before its 2xx, which does not hold for the config.

**Fix:** none proposed. Check the pinned release first.
**Footprint:** `src/rest.rs` (`publish`).

# Part 2: waits on, or resolved by, new work

## LAT-045 - One unreadable index file stops every backup

**Sources:** restore L10, prune L3, contract L3. **Evidence:** verified in all three; confirmed.
**When:** waits on hodd's own repair, under the contract's rules.

`GlobalIndex::load` fails if any listed index cannot be read from the server or the cache. One damaged
file, or one uploaded by a faulty or hostile client, stops all backups to that repository. Listing
snapshots still works. Refusing is right for safety, but there is no way out.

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
loss, packs may be gone while the old indexes that name them are back. No hodd code deletes from a
repository today, so it does no harm yet.

**Fix:** the store does all removing: link into the trash, sync, unlink, sync, with every directory synced
in a fixed order (contract 4.9). The backend's own durable delete, proposed in the prune report, is not
needed. Filing note: remove `remove` from `LocalBackend` or document it as not durable, so nobody uses it.
**Footprint:** hodd's store (new), `repo/backends/local.rs`.
**Existing entries:** DES-003 proposes to drop `remove`. BUG-058 covers directory syncs on Windows.

## LAT-057 - A missing local directory lists as empty

**Sources:** check L5. **Evidence:** confirmed.
**When:** waits on hodd's own prune, repair and server. Must be in place before they remove anything.

`RepoLayout::list` returns an empty list when a type directory does not exist. That is right for a new
repository. For prune or repair, an unmounted volume would look like a repository without snapshots or
packs, and everything could be deleted.

**Fix:** for the server's start and for maintenance, a missing directory is an error (contract 11.2).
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
