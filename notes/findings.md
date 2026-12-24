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
  for `research-<name>.md`, and `contract` for `contract.md`.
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

## LAT-006 - The maintenance guide does not warn that restic's rewrites lose hodd's error counts

**Sources:** check L10. **Evidence:** confirmed; `restic rewrite` reproduced in a test.
**When:** now.

`restic repair snapshots`, `tag`, `rewrite` and `copy` write a new snapshot without `error_count` and
`unrepaired_trees`. hodd no longer takes such a copy for a complete backup or a parent, but
`docs/maintenance.md` recommends `repair snapshots` without saying what follows.

**Fix:** say there that hodd treats the copy's completeness as unknown, that an unfinished run with
only such a copy stays in `unresolved_runs`, that the next backup may read every file again, and that
removing the `hodd-run` tag or the snapshot before the next run makes hodd record that run as not
committed.
**Footprint:** `docs/maintenance.md`.

## LAT-007 - Capture Linux extended attributes

**Sources:** restore L6. **When:** now.

Capture Linux extended attributes in the existing `extended_attributes` field
(`research-restore.md` 2.2). Cover ACLs and file capabilities in walk and stock restic interop tests.
**Footprint:** `source/sys/unix.rs`, `source/sys/mod.rs`, `source/source.rs`,
`crates/hodd-source/tests/walk.rs`, `crates/hodd/tests/rest_server.rs`.

## LAT-008 - Mark entries whose content was not captured

**Sources:** restore L4. **When:** capture now, protection with hodd's own restore.

Distinguish a cloud placeholder recorded as empty from a genuine empty file. Record per entry
whether content was captured or why not (`research-restore.md` 2.2). Test stock restic handling
of the generic attribute in interop. Hodd's own restore must never replace a live file from an
entry marked as not captured.
**Footprint:** `source/source.rs`, `source/winattrs.rs`, `source/reparse.rs`,
`crates/hodd/tests/rest_server.rs`. The full coverage model also reaches
`repo/archiver.rs`, `repo/archiver/tree_archiver.rs` and `repo/repofile/snapshotfile.rs`.

## LAT-009 - Capture real metadata above backup roots

**Sources:** restore L3. **When:** now.

Replace the defaults from `ancestor_metadata` with real metadata for ancestors and volume roots.
Record whether a directory is real or synthesised (`research-restore.md` 2.2). Hodd's own restore
must never apply synthesised metadata to an existing directory.
**Footprint:** `repo/archiver/tree.rs`, `source/source.rs`, `source/roots.rs`,
`crates/hodd-repo/README.md`, `crates/hodd/tests/rest_server.rs`.
**Existing entries:** DES-017 proposes the same capture change.

## LAT-010 - Alternate data streams are dropped without a run note

**Sources:** restore L5. **Evidence:** verified; confirmed.
**When:** now. Storing large streams waits for a new format.

A file's alternate data streams on NTFS are not backed up, and the run does not say so.
`source.rs` mentions it in a comment, but the user sees nothing. `notes/todo.md` says the format has
no place for streams, but small ones would fit.

**Fix:** detect streams and raise a run note. Do not store them as `name:stream` files, and do not
hide blob ids in generic attributes: restic follows only file content, so its prune would delete those
blobs. Small inline streams are possible (`research-restore.md` 2.2). Whether to store them is an open
question for the owner. Correct the statement in `notes/todo.md`.
**Footprint:** `source/sys/windows.rs`, `source/sys/mod.rs`, `source/source.rs`,
`source/winattrs.rs`, `src/worker.rs`, `README.md`, `notes/todo.md`,
`crates/hodd-source/tests/walk_windows.rs`.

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

## LAT-014 - Extended attribute names are changed and their flags dropped on Windows

**Sources:** restore L15. **Evidence:** verified, corrected.
**When:** now.

`parse_full_ea` converts names that are not valid UTF-8 lossily, so two different names can become
one. It also discards the flags byte of each attribute. A restore cannot bring back the original
names or flags.

**Fix:** record the raw names and flags (`research-restore.md` 2.2). The lossy conversion matches what
Go's JSON encoder would do, so check what stock restic does with any new form, and cover it in the
interop test.
**Footprint:** `source/winattrs.rs`, `source/sys/windows.rs`, `repo/backend/node.rs`,
`crates/hodd-repo/tests/restic_windows_node.rs`.
**Existing entries:** DEF-033 (the EA read limit), DES-036 (where this encoding belongs).

## LAT-019 - A blob that arrives damaged is not downloaded again

**Sources:** restore L11. **Evidence:** verified, corrected.
**When:** now. hodd's own restore and dump need it too.

The REST retry covers transport failures. The check of the blob's id happens outside it, so a blob
damaged on the way counts as a bad copy at once. It is read again only if a duplicate index entry
happens to repeat the read. This applies to blobs that are not cached. Restic tries again.

**Fix:** read a copy a second time when its id check fails, before moving on. `research-check.md`
3.1 adds that restic reports the failure even if the second read succeeds.
**Footprint:** `repo/index.rs` (`read_first`), `repo/backend/decrypt.rs`
(`read_encrypted_partial`).

## LAT-032 - HTTP credentials sit in `hodd.toml`

**Sources:** server L12. **Evidence:** verified; confirmed.
**When:** now. hodd's own server will need it for its client tokens.

The user name and password for the server are part of the repository URL, so they are stored in the
config file in plain text. The repository password has its own file protected with DPAPI. Anyone who
can read the config can use the server as that client.

**Fix:** give server credentials the same treatment as the repository password.
**Footprint:** `src/config.rs`, `src/rest.rs`, `src/password.rs`, `src/cli.rs`, `src/commands.rs`,
`README.md`, `docs/windows-pilot.md`.

## LAT-034 - A zero uncompressed length makes a whole index file unreadable

**Sources:** check L13. **Evidence:** confirmed.
**When:** now.

hodd reads `uncompressed_length` as `Option<NonZeroU32>`, so the value 0 is a parse error for the
whole index file. An unreadable index stops every backup (LAT-045). Restic reads zero as "not
compressed". It never writes it, so this takes another tool or a hostile client.

**Fix:** none proposed. Filing note: read 0 as absent, as restic does.
**Footprint:** `repo/blob.rs` (`BlobLocation`), `repo/repofile/indexfile.rs`.

## LAT-035 - A truncated pack looks like a storage failure

**Sources:** check L7. **Evidence:** confirmed.
**When:** now. Needed before hodd's own check and repair.

Reading past the end of a file gives `ErrorKind::Backend`, the same as a failed disk or network. The
file may really be too short, or the index may be wrong. Check and repair must tell "could not read"
from "is damaged", or they may drop good data or miss real damage.

**Fix:** give it a result of its own. `research-check.md` section 15 lists the read outcomes to settle
first: verified, absent, wrong, unavailable and refused.
**Footprint:** `repo/backend.rs` (`check_range`, `read_file_range`), `repo/error.rs`,
`src/rest.rs`, `repo/backend/cache.rs`, `repo/backend/decrypt.rs`.
**Existing entries:** DES-006 proposes typed read errors.

## LAT-036 - Two snapshots with the same time compare as equal

**Sources:** prune L1. **Evidence:** verified; confirmed.
**When:** now. Needed before hodd's own retention.

`SnapshotFile` compares only `time` for equality and order. Two different snapshots with the same
timestamp are equal, and clients choose their timestamps. Retention code using this could mix up
snapshots and forget the wrong one.

**Fix:** use snapshot ids in all retention code. Filing note: removing the equality impl makes the
mistake impossible.
**Footprint:** `repo/repofile/snapshotfile.rs`, and callers that sort or compare snapshots.

## LAT-037 - Each local pack write lists `data/` and syncs up to four times

**Sources:** server L10. **Evidence:** verified; the partner confirmed it for shards that already
exist.
**When:** now. hodd's server will want the same code.

On every pack write, `ensure_shard_dir` lists `data/` to check the shard's spelling, and `write_file`
then syncs the file and each directory up to the repository root. This slows local repositories. It
does not affect correctness.

**Fix:** remember which shards have been checked. Filing note: the repeated directory sync also covers
a shard another writer created, as the comment in `write_file` says. Keep that property.
**Footprint:** `repo/backend/layout.rs`, `repo/backends/local.rs`, perhaps `repo/durable.rs`.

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

## LAT-041 - The comment on `max_stored` is out of date

**Sources:** check L11. **Evidence:** confirmed.
**When:** now.

The comment on `FileType::max_stored` says stock restic has no size limit for index and snapshot
files. Restic's current development version has 128 MiB for indexes, and 1 MiB for keys, locks and
config (commit 00b2f19c3). hodd allows 256 MiB for indexes, so it could write an index that a future
restic refuses.

**Fix:** correct the comment. `research-check.md` 8.2 says to stay below restic's 128 MiB when writing
indexes.
**Footprint:** `repo/backend.rs`. If the limit for writing changes, also
`repo/backend/decrypt.rs` and `crates/hodd-repo/README.md`.

## LAT-043 - `hodd init` writes the key first, restic now writes the config first

**Sources:** restore L14, check L21. **Evidence:** verified and corrected in the restore report,
confirmed in the check report, which calls it "a difference to know about, not a bug".
**When:** now. hodd's own server resolves it.

Restic changed its order because two inits at the same time over REST could leave a stray key (issue
5717, commit 299171839). hodd writes the key first, and its resume of an interrupted init relies on
that. It documents that callers must run one init at a time, and lists the keys again afterwards. That
narrows the race without closing it.

**Fix:** none proposed. With hodd's server, repositories are created locally on the NAS (contract 6.3),
which removes the race. Filing note: until then, record the reason for hodd's order at the code.
**Footprint:** `repo/commands/init.rs`, `crates/hodd-repo/README.md`.

## LAT-044 - The todo list calls rustic's restore a starting point

**Sources:** restore L12. **Evidence:** verified; confirmed.
**When:** now.

The undecided item under M6 in `notes/todo.md` says "Upstream rustic's restore code is a starting
point". For Windows it is not: it restores times and no other Windows metadata. The report advises
against it as a base on any platform (`research-restore.md` section 6).

**Fix:** correct the item. The report takes restic's restorer as the model.
**Footprint:** `notes/todo.md`.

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
**When:** waits on hodd's own check. A note in the docs can come now.

A backup skips data that the index lists. Neither parent reuse nor new chunks read the stored copy. If
that copy is damaged, new snapshots refer to it as well and cannot be fully restored.

**Fix:** make regular data verification part of the product, since without an admitter nothing else
finds this. Damaged packs are then marked, so that backups upload the data again (contract 6.2,
`mark_damaged`). Until then, recommend regular runs with `--read-data`.
**Footprint:** hodd's check (new), hodd's server (new), `docs/maintenance.md`.

## LAT-047 - Nothing reliably notices a deleted snapshot

**Sources:** check L15. **Evidence:** corrected; agreed by both readers.
**When:** resolved by hodd's own server.

If a snapshot file disappears, no check fails. The hosts' journals could show some cases, but they
discard old history.

**Fix:** a separate record on the NAS of snapshots committed and retired. The contract's state document
is that record: a published snapshot without a file raises an alarm and stops destruction (contract 3.1
and 5.1).
**Footprint:** hodd's server (new).
**Existing entries:** DEF-061.

## LAT-048 - The last success can be a backup that no longer exists

**Sources:** prune L11. **Evidence:** the report names DEF-061 and gives no mark of its own.
**When:** resolved by hodd's own server. Matters more once hodd prunes.

`last_success` in the status can name a snapshot that has been pruned, so `status --max-age` counts a
backup that is gone as fresh.

**Fix:** answer the freshness question from the server's receipts. The contract's run query says whether
a run's snapshot is live, in the trash or absent (6.1). It does not say whether the backup was complete.
**Footprint:** `src/status.rs`, `src/supervisor.rs`, `src/journal.rs`; hodd's server (new).
**Existing entries:** DEF-061 describes the mechanism. Work the two together.

## LAT-049 - A backup whose snapshot was forgotten can be recorded as failed

**Sources:** contract L5. **Evidence:** the code is verified; the effect is inferred.
**When:** resolved by hodd's own server.

If a run is still unresolved when its snapshot is forgotten, `reconciled_entry` finds nothing in a
complete listing and records that the run committed nothing. In fact it did.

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

## LAT-053 - Temporary files left by killed uploads are never removed

**Sources:** prune L5. **Evidence:** no mark in the report. hodd-repo's README states the hodd half.
**When:** resolved by hodd's own server and store.

A process killed during an upload leaves a temporary file. hodd ignores such files in listings and never
deletes them from a local repository. rest-server can leave `<id>.rest-server-temp<n>` files. They take up
space forever.

**Fix:** the store keeps uploads in temporary files it owns and removes leftovers when it starts
(contract 4.3 and 5.2). A backup to a local path holds the exclusive lock for its whole run (6.4), so it
can clean up safely too. The report's link to sessions is no longer needed.
**Footprint:** hodd's server and store (new), `repo/backends/local.rs`, `repo/backend/layout.rs`,
`crates/hodd-repo/README.md`.
**Existing entries:** DEF-004 covers the local half. HYG-044 covers the cache's own cleanup.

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
