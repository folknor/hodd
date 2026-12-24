# Check, repair, keys and copy: research report

Scope: what hodd must build to replace `restic check` and to gain repair, plus key management
and copy to a second repository.

**How far to trust this.** Everything comes from reading source, changelogs, commits and tests.
Nothing was built or run, and `interop-bin/` does not exist in this checkout, so what restic
"would report" is a prediction. An adversarial partner (codex) checked the draft against the same
source. Section 16 records what it confirmed, what changed and why.

| Mark | Meaning |
|---|---|
| **[C]** | Read in source by me and independently confirmed by the partner |
| **[X]** | My draft was wrong or too strong. The text here is the corrected version, agreed by both |
| **[V]** | Read in source by me only |
| **[I]** | Inference, or arithmetic from stated assumptions |

"restic 0.20.0" is the version the interop tests pin. "restic tip" is the clone's HEAD, which is
newer. Paths are relative to `research/restic`, `research/rustic_core/crates/core/src` or `crates/`.

## 1. The short version

1. **"Could not read" must never become "is damaged".** restic and rustic both turn read errors
   during repair into dropped index entries, deleted packs or emptied directories. hodd cannot
   tell the cases apart today either. Fix this before writing check. [C]
2. **A clean structure check does not make prune safe.** If two packs claim the same blob, prune
   may keep the bad copy and delete the good one. Whenever an operation removes a copy of a needed
   blob, a remaining copy must meet the verification rule in 4.2. [X]
3. **Separate three questions**: is everything the snapshots need listed and present; are the bytes
   still what was written; and were they ever readable, matching the index. The last answer can be
   reused while the pack still hashes correctly, under the conditions in 4.1. [X]
4. **Rotate reads with remembered progress**, in separate queues for new, due and failing packs. A
   single oldest-first queue can starve. With independent random 10% runs, about 35% is expected to
   be unread after ten. [X]
5. **Repair indexes and packs as one operation**, not one after the other: the old index may be the
   only description of a damaged pack. Then back up every host, which recreates whatever missing
   content still exists. Repair snapshots last. Quarantine; do not delete. [X]
6. **Edit trees as raw JSON.** hodd's node model drops unknown fields, rewrites timestamps and
   rejects a whole directory for one unknown node type. [C]
7. **One defect to fix now, independent of this project**: an upload from one host can make another
   host's backup fail at its index listing, with no retry (L1). [C]

## 2. What hodd has today

- `crates/hodd/src/maintenance.rs` runs `restic check` (optionally `--read-data`), then `forget` and
  `prune` as a preview or, with `--apply`, for real, followed by a second check. A verdict is an exit
  status plus restic's text. [C]
- hodd-repo has verified whole-file and blob reads, bounded decoding, streaming whole-file reads
  (`read_full_into`, `FileSink`), index streaming that reports unreadable files (`stream_all`,
  `ListedFile`), a pack header *encoder*, a packer, an index writer and `ScriptedBackend`. [V]
- `verify/storage.rs:read_index` already collects every location that active pack records describe. It
  skips marked packs and stops at an unreadable index. It is test infrastructure and too large for
  production, but a good reference to test against. [C]
- `Packer` does not consult the repository index; the archiver does that first. So it can already
  write a second copy of a blob, which salvage needs. [V]
- Missing: header decoder, data blob locations in memory, index replacement, durable deletion,
  tolerant listing, graph walk, snapshot rewrite, exclusion against backups. [V]

## 3. What restic and rustic do, and where they are wrong

### 3.1 restic check

Stages in `cmd_check.go:runCheck` [C]:

1. List snapshots and load every index (`Checker.LoadIndex`). An unreadable index ends the run
   there, so pack and tree damage goes unreported until it is repaired.
2. `Checker.Packs`: compare the pack sizes the index implies with the listing.
3. `Checker.Structure`: load every reachable tree once; check that data blobs are *in the index*.
4. `checkPackInner` for selected packs: verify each blob, the pack hash, and header against index.

Worth taking [C]:

- Orphaned packs, duplicate index entries and mixed packs are hints, not failures.
- `PackBlobsHash`, a digest over a pack's sorted blob list, separates a harmless duplicate index
  entry from a conflicting one.
- A failed pack is read twice. Success the second time is still reported.
- Errors are collected per attempt, so a failed download does not pollute the retry (issue-5467).

Gaps [C]:

| Gap | Source |
|---|---|
| A bad tree copy is hidden when another copy reads | `Repository.loadBlob` |
| For a compressed blob, a wrong nonzero `uncompressed_length` is never noticed if header and index agree. **Restore uses that number to place later chunks**, so a repository can pass a full check and restore a file wrongly | `packBlobIterator.Next`; `filerestorer.go:forEachBlob` |
| A tree with a node that will not decode **panics**: `checkTree` breaks out of the iterator, then `subtreesCollector` panics because it was not finished. Errors before the first node, and truncated JSON, take other paths. Still so at tip | `data/tree_stream.go` |
| A snapshot without a `tree` field is dereferenced as nil | `loadSnapshotTreeIDs` |
| File size against content is deliberately not checked (issue 1887) | `checkTree` |
| Unindexed packs are never read | `Checker.ReadPacks` |
| Key files are not checked, beyond finding one that opens | `runCheck` |
| Out-of-order or duplicate names pass in 0.20.0. Tip reports them (25751a585) | `checkTree` |
| `n/t` subsets use only the first ID byte: at most 256 groups, uneven unless `t` divides 256 | `selectPacksByBucket` |
| `x%` picks by pack count, not bytes, with no memory between runs | `selectRandomPacksByPercentage` |

### 3.2 rustic check

`commands/check.rs` is weaker and should not be ported. [C]

- **One unreadable tree empties the read selection.** `check_trees` returns on the first tree
  error, the caller substitutes an empty pack set, and `--read-data` then reads **no packs**.
- The pack holding a snapshot's root tree is not selected by itself. Only one copy of each blob
  counts, and packs without referenced blobs are skipped.
- `check_pack` stops at the first blob that fails authentication, and `unwrap`s decompression.
- Subsets by size keep a pack only while the budget is *greater* than its size. A small budget reads
  nothing, and **`100%` of a one-pack repository also reads nothing**.
- A subset such as `1/0` panics with a division by zero (`parse_n_m`).
- Named rotations follow the calendar, so a skipped run leaves a hole.

### 3.3 Repair, recover and copy hazards

| Tool, function | Hazard |
|---|---|
| restic `repair snapshots` | A root tree that will not load **deletes the snapshot even without `--forget`**. `RewriteFailedTree` returns nil for `/`, and `filterAndReplaceSnapshot` removes "empty" snapshots without testing `forget`. Applies when the snapshot file itself loads. [C] |
| restic `RepairPacks` | Failed blob reads are logged and skipped, then the pack leaves the index and is deleted. If the file cannot be read at all, no backup copy is kept. A lasting disk or network fault can destroy good data. Some errors do abort the run. [C] |
| restic `RepairPacks` | Overlapping index entries, or an entry of 16 bytes or less, can abort the whole salvage instead of losing one range. [C] |
| restic `RepairIndex` | A pack chosen for re-reading whose header fails twice (`listPack` retries once) drops out of the index, whatever the cause. With an empty or unmounted `data/`, every entry goes. [C] A following prune often refuses because needed blobs are missing (`packInfoFromIndex`), but it treats unindexed packs as removable, so the danger is real once nothing visible needs them. [X] |
| restic `repair snapshots` | A file with lost chunks keeps its name with the remaining chunks joined: a plausible, wrong file. [C] |
| restic `recover` | An unreadable snapshot is a nil dereference. Roots are added in random map order to a builder that requires sorted names, so several roots can fail. It also runs `RepairIndex` first and inherits its hazards. [C] |
| rustic `repair_snapshots` | **Saves the new snapshot before the packer and indexer are finalized.** A crash between leaves a snapshot referring to trees that were never stored. Any tree read error becomes an empty directory. The library's `Default` deletes the originals; on the command line that needs `--delete`. [X] |
| rustic `repair_index` | Aborts on an unreadable index file, the case it is most needed for. Removes an old index before its packs are indexed again. [C] |
| restic and rustic `copy` | A data blob missing from the source index is silently skipped, and the snapshot is saved anyway. restic's own prune has the missing check (`keepBlobs.Len() != 0`). An unreadable *tree* does stop both. [C] |
| rustic `copy` | `BlobCopier::copy` never checks the plaintext against the blob ID, so bad content is sealed again under the old ID. [C] |

### 3.4 Regressions worth turning into hodd tests

| Bug | Test to write |
|---|---|
| Index rewrite took a second, different entry for a pack as a duplicate and lost blobs (restic issue-21820) | Split entry over two index files, rewrite, assert the union survives |
| `repair packs` could not salvage unindexed or partly indexed packs (pull-21827) | Salvage from index and from header |
| Unreadable packs were admitted to the index (restic c221cd06a; rustic 4e73846 wrote empty entries) | Never write a record without blobs |
| Repair continued after a failed replacement upload (restic c95ef18af) | A failed write forbids any removal |
| The bad entry was dropped but the change not recorded (rustic 213665e); sizes corrected but not saved (0937e42) | Repair twice; the second run is a no-op |
| Rebuild wrote one huge index (pull-5249) | Split, including oversized inputs |
| Older repair wrote `"nodes":null`, later rejected (issue-22092) | Read null, never write it |
| Header reader failed for packs of 587 to 590 bytes (issue-1633) | Sizes around the speculative tail read |
| An earlier attempt's errors leaked into the verdict (issue-5467) | `FileSink::restart` clears findings too |
| Tests that never applied their damage (aae1acf4d) | Assert the clean copy passes and the bytes changed |
| Subset check crashed on an empty repository (issue-3296) | Empty repository at every level |
| Listing cut at 1000 files (issue-1246); partly read listing accepted (rustic 5ac2afd) | Mass absence is an operational error |
| Whole-file identity not verified (rustic 086363d) | A file under another file's name is refused |
| Blob keyed without its type (rustic cae8b61) | Same plaintext stored as both tree and data |
| Hostile offsets overflowed or panicked (rustic f5b8fd6, 459bb53, d7e097c) | Every arithmetic path |
| zstd library corruption at max level (restic 0.16.x) | Why "was it ever readable" is its own question |

## 4. Checking: what each part proves and misses

The draft had four nested levels. They are better modelled as **separate dimensions**, because
storage hashing needs no password while the graph does. [X]

| Part | Reads | Proves | Misses |
|---|---|---|---|
| **Inventory** | Listings, config, all keys, indexes and snapshot files | Every *enumerated* metadata file passed the checks for its type. For keys not opened, that means stored bytes and envelope only. Every indexed pack is listed at the implied size. Index records are consistent | Files the listing omitted. Whether the index covers what snapshots need. Same-size damage in packs |
| **Graph** (default) | Inventory plus every reachable tree | Every enumerated snapshot can be walked, and every blob it needs, by type and ID, has an active, consistent record in a present pack of the right size | Rot in data packs, damaged headers, wrong offsets that sum correctly. Bad extra copies of trees, unless every copy is read. **It does not prove restorability** |
| **Stored bytes** | Whole packs, hash only, no password | The bytes match the pack's name: no rot, truncation or swapped file | Anything wrong before hashing (RAM, compressor, crypto). An index that disagrees with the pack |
| **Deep** | Whole packs, header, every blob | Each blob authenticates, has its stated length and hashes to its ID. The header matches the index | See below |

What **no** part proves, and the documentation should say:

- That a snapshot which should exist does exist. Neither tool notices a deleted snapshot file.
- That the source was read correctly, or that restore writes files correctly.
- That bytes came from the disk and not from a cache.
- That someone holding the key did not write well-formed nonsense.

### 4.1 When a deep pass can be reused [X]

My draft called it permanent. Counterexample: pack P passes; later a new index with wrong offsets for
P is written; P still hashes correctly. So store, with the pass, a **digest of the blob list rebuilt
from the header**, and the verifier version. A stored pass counts only if all of these hold:

- The whole pack hashes correctly now.
- Today's index record has the same digest.
- Repository, master key and format settings are the same, and the verifier version is compatible.
- The stored record itself is sound. Anything doubtful counts as "never verified".

### 4.2 What prune needs from check [X]

A complete graph with nothing unknown is necessary: refuse if any index or snapshot is unreadable,
any needed blob is missing or any read failed operationally. `SnapshotListing::is_complete` only
covers files the listing returned.

It is not sufficient. The agreed rule:

> For every needed blob that loses a location, at least one location in the *final* set was verified
> in this run: read exactly there, or its pack hashed in this run with a stored deep pass that
> meets 4.1.

- **Count every physical location being withdrawn**, including those in unindexed, marked and rejected
  packs. Otherwise the only good copy, sitting in an unindexed pack, is removed without triggering the
  rule while the indexed copy is bad. A pack whose contents cannot be established is not purged.
- One verified survivor is enough. If one fails, another in the final set may be tried, but credit
  only the location actually read. `index.rs:read_first` silently falls back, so it cannot be used.
- Repacked blobs count only after the *new* pack is read back.
- Removing a duplicate index *record* for the same location needs no read.
- The extra reads cover packs holding such survivors. In the worst case that is every pack.

restic's prune does not do this: `packInfoFromIndex` picks the surviving copy from pack usage alone.
**hodd's current maintenance is therefore exposed**, since its default pre-check does not read data. [C]

### 4.3 Running beside backups [X]

List snapshots first, then indexes, then packs. Writers publish in the opposite order (hodd:
`Archiver::run`; restic: design.rst, "Read and Write Ordering"), so an ordinary backup cannot make an
included snapshot look incomplete. This holds only if:

- **Listings are complete** and show files published earlier. A successful answer does not prove it.
- **Nothing is withdrawn meanwhile.** Repair and prune must be excluded, and also `forget`, `tag` and
  `rewrite`.
- A failed listing is a retry or "incomplete", never damage. rest-server's listing can fail merely
  because an upload finished (L1).
- Trees are held to graph rules only when reachable from a listed snapshot. A running backup may
  store a tree before the data it refers to. This matters if whole tree packs are read.
- An old unindexed pack is not called abandoned. The 5 minute limit is checked only when something is
  added, so it is not a deadline.

Check on the NAS should read the local file system: over REST the shard is not visible, so layout
faults cannot be found. A read-only file system snapshot would give a stable view where available.
Until exclusion exists, keep the offline requirement.

### 4.4 Findings beyond restic's

| Finding | Severity |
|---|---|
| One copy of a blob is bad, another reads | Degraded |
| Same blob with different plaintext lengths in different records | Error: restore could misplace data |
| File size differs from the sum of its chunks | Error if hodd wrote it, since `backup_reader` stores the length read. Warning for foreign snapshots |
| Names out of order, duplicated, empty, `.` or `..`, or containing `/` or NUL | Error. restic's restore rejects unordered names |
| Snapshot without a root, directory without a subtree, regular file without a content list, null IDs | Error, per node and only for the node type concerned |
| Unknown node type | "Unsupported" for that node; its siblings are still checked |
| Blob available only in a pack marked for deletion | Error: stock restic does not see it |
| Damaged key file | Warning. restic can abort on it before trying a good key. A key that merely needs another password is not damaged |
| Mixed pack | Note. Format version 2 forbids it, so hodd must never write one |
| Unindexed pack, leftover temporaries, foreign names | Note |
| Wrong or uppercase shard | Error if the pack is indexed, else a note |
| `data/` missing or empty while indexes name packs | Operational: is the volume mounted? |

Backslashes and names that Windows cannot store are legal in a foreign tree. Restore should judge
them, since it knows the target. Conflicting hard link groups are a reasonable later addition.

### 4.5 Results

A result carries requested and achieved coverage, findings with evidence, and completion state. Exit
codes are a summary of it: clean, damaged, **incomplete**, refused. Damage and incompleteness can both
be true and both must be shown. "Clean" must say what was covered. **Degraded exits as damaged**, so
that maintenance stops. Name the blobs known to have another readable copy, and do not imply that data
which was never read is fine.

## 5. Memory and IO at tens of millions of blobs

### 5.1 Sizes

From the type definitions, 64-bit. Compiler layout was not measured. [C]

| Structure | Bytes per blob | 10 M | 40 M | 100 M |
|---|---|---|---|---|
| hodd data IDs | 32 | 0.32 GB | 1.28 GB | 3.2 GB |
| IDs plus plaintext length | 36 | 0.36 GB | 1.44 GB | 3.6 GB |
| hodd `SortedEntry` | 56 | 0.56 GB | 2.24 GB | 5.6 GB |
| Same with a `u32` pack number | 48 | 0.48 GB | 1.92 GB | 4.8 GB |
| restic index entry plus buckets | 58 to 60 | 0.6 GB | 2.4 GB | 6 GB |

`IndexCollector` grows its `Vec`s by pushing, so peaks can be well above these figures. restic's one
byte per blob reference set does not apply to check: the set is created before the index loads, so
its entries land in an overflow map (`AssociatedSet.Set`). [X]

### 5.2 Structure: compact view plus a filtered pass

Three shapes were argued:

| Shape | For | Against |
|---|---|---|
| Full location table in memory | Simple | Largest; mostly unused by a clean check |
| Externally sorted catalogue on disk | Bounded memory, exact joins | Gigabytes of temporary data and sorting; a second representation |
| **Compact view plus filtered index pass** | Small; the index files already are a catalogue in pack order | Two index passes to build, and more when something is wrong |

The partner first preferred the second and then agreed to the third. **Building it takes two passes**,
because a blob may be admitted only once its pack's record and size have been checked: freeze the snapshot list, freeze
the index list, read the indexes into the pack table, list the packs, mark bad and conflicting ones, then
read the same index files again to collect IDs. [X] Contents:

1. **Pack table**, about 80 bytes per pack: ID, digest of the blob list, implied size, count, index
   file number, flags. 1.5 M packs is 120 MB. Conflicts need a side list.
2. **Data IDs with plaintext length**, 36 bytes. Admit an ID **only** from a consistent record whose
   pack is present at the right size. Otherwise a missing pack's claim would satisfy the graph.
3. **Tree entries** with all locations, a visited bit and a `u32` parent number each.
4. **An "index complete" flag.** If any index file was unreadable, an absent blob is *unknown*.

And one primitive, `locate(blobs or packs)`: stream the index files once and yield every matching
record with its source file. Conditions:

- It *streams* matches. One blob can have very many locations.
- It uses the index list frozen at the start. `stream_all` lists again on each call. Each pass reports
  its own completeness: a file that cannot be read this time rules out "no such record".
- It also returns rejected and marked records. Salvage needs them, and a missing blob must be explained
  as no record, bad record, marked only, pack missing or unknown.
- Copy or restore of most of a repository should load the full table instead, and drop the compact
  one, or both sit in memory (about 3.4 GB at 40 M blobs).

At 40 M blobs with 2% trees the compact view is about 1.6 GB. [I]

**A deep read needs no lookup**: take the blob list from the pack's own header, verify against it,
then compare its digest with the pack table.

### 5.3 Tree walk

Walk in waves: sort the frontier by pack and offset, merge neighbouring ranges, read, parse, collect
children. Mark trees when queued. One parent number reconstructs *one* example path. Finding every
affected file and snapshot needs a second walk, done only when there is damage. It must not skip trees
already seen, since a shared tree occurs in many places. Stream its output, as one lost tree can affect
millions of files. Below an unreadable tree the damage is unknown, not nil.

Reading every tree pack whole would verify metadata deeply on each run. Whether that is cheap enough
to be the default needs measuring, as do reader counts and faster ID lookup. [I]

### 5.4 Data reads

- Read and validate the header, then stream the body once, hashing and splitting by blob. The header
  and length seen in the stream must be **identical** to those read first. If not, report unstable
  reads; check may retry a few times, repair stops.
- Do not hold whole packs. Foreign ones may reach 4 GiB.
- Bound total memory, including declared plaintext sizes. Exceeding hodd's own limit is "refused",
  not damage.
- Bypass hodd's cache. Dropping page cache pages helps, but proves nothing about the disk.

## 6. Rotating data reads

| Scheme | Problem |
|---|---|
| Random share | Expected unread share after k runs is (1-p)^k: 35% after ten 10% runs, 1% after 44 |
| Fixed groups by ID | Bounded with a reliable schedule and no state, but a missed run leaves a hole |
| Calendar slot | The same, plus month and year boundaries |
| **Stored progress** | Needs a state file and a fair scheduler |

My draft claimed one oldest-first queue has no holes. That was wrong: a stream of new packs, or one
failing pack at the front, can take every run. [X] The agreed scheduler:

- **Two normal queues**: never deep-verified, in order of first sighting; and due, by oldest good read.
  After the retry share is set aside, each gets half the byte budget. Unused budget goes to the other. A pack whose deep pass became invalid
  rejoins the first queue.
- **Carry unused credit from run to run**, and start with the queue that is owed most. If a run has time
  for only one pack, always starting with new packs would starve the due ones.
- **Failures leave the normal queues.** Operational failures go to a small but guaranteed retry share
  with increasing delay, served by earliest next-attempt time so that no retry waits forever. The credit
  and oversized-pack rules apply to it too. Confirmed damage stays a standing finding with its own recheck schedule.
- **Always allow one pack to start**, charging any excess to the next run, or a pack larger than its
  share is never read. If a pack cannot finish within the time window, report that.
- Reorder for disk locality only within a small batch, and take batches in due order.

Let the operator set the goal, "everything re-read within 90 days". Example: 20 TB, weekly, is
1.56 TB per run, about 2.9 hours at 150 MB/s, before growth, retries and missed runs. Report whether
the goal is reachable. [I]

State per pack: ID 32, digest 32, last good read 8, last deep pass 8, verifier version and flags 8.
That is 88 bytes, or 132 MB for 1.5 M packs, with failure details and queue credit stored separately. A
pack without a deep pass uses that field for its **first-seen time**, which a flag must say; without it
the first queue cannot be rebuilt in order.

- Keep it on the NAS **outside the repository**. A client must not be able to claim packs verified.
- Key it by repository ID **and storage location**. A replica has the same ID but unread disks.
- Losing it only reduces claimed coverage. A *wrong* record is more serious, because 4.2 can rely on it
  when removing data: protect the file with a checksum and reject anything doubtful. It never justifies
  repair or removal by itself.
- Save with `TempFile::replace_durably`, with checkpoints.

Report on each run: never-verified bytes, overdue bytes, oldest good read, unresolved failures.

## 7. Pack header reader

Layout: blobs, the encrypted header, then its length as 4 bytes little-endian. That length is not
authenticated. Entries are 37 bytes (tags 0, 1) or 41 (tags 2, 3). [C]

Before decrypting:

- File at least **105 bytes**: one empty blob (32), header (32 + 37), length (4). [X]
- Header length at least 69, at most file size minus 4, at most 16 MiB. Check before allocating.
- Check the subtraction in a speculative tail read; rustic's `from_file` underflows on tiny files.
- Refuse a zero nonce.

After authentication:

- Known tags only. Entries consume the plaintext exactly. At least one entry.
- Stored length at least 32. For tags 2 and 3 a nonzero uncompressed length. None compressed in a
  version 1 repository. No null IDs.
- Add offsets in `u64`. **Stored lengths plus header plus 4 must equal the file size.** restic's
  `pack.List` does not check this.
- Do not reject short entries by using restic's writer limit `MaxHeaderEntries`, which assumes
  41-byte entries. 16 MiB holds about 453,000 short ones, about 22 MB in memory.
- Repeated blobs and mixed types are reported, not rejected.
- A size beyond hodd's `u32` API is "unsupported", not damage.

A valid header does not prove that it belongs to the file: it is not bound to the pack ID. Nor does a
matching file hash prove the header describes the body, since a faulty writer hashes its own mistake.
**So an unindexed pack must pass a deep read before it is adopted.** [X]

Keep the parser free of IO; "unreadable" is the caller's finding. Its reasons are bad framing, not
authentic, malformed, size mismatch and unsupported. **It must return an authenticated blob list together
with its faults, not only an error**: where the header survives, it gives salvage candidate ranges, each to
be verified on its own since bytes may have shifted. Whether the list is good enough to accept the pack is a separate answer. [X] Fuzz it: no panic,
and memory bounded by file size.

## 8. Repair

### 8.1 Rules

1. **Plan, then apply.** The plan names every file and what will be lost. Apply gathers its evidence
   again, with writers excluded. If that shows more loss or more removals, it stops and needs a new plan.
2. **Evidence.** A pack may be quarantined, after salvage, when two complete local reads give the *same*
   wrong hash, or when it hashes correctly but its contents are provably invalid. Differing reads mean
   unstable storage: stop. A bad range alone may be a wrong index, not a bad pack.
3. **Absent** means a complete listing lacks it, a direct lookup agrees, and no misplaced copy exists.
4. **Stop on implausible loss**: `data/` missing or empty, or many packs gone. An operator
   confirmation must not override doubt about whether the right volume is mounted.
5. **Quarantine, never delete.** Purging is a separate command.
6. **After a completed repair, a second run changes nothing.** After an interrupted one, it finishes.

### 8.2 Indexes and packs: one operation [X]

The draft had index repair first. But if a pack's header is destroyed, its old index record is the only
map of its contents, and must not be dropped before salvage. restic's guide says likewise: when check
suggests `repair packs`, use it *instead of* `repair index`.

1. Read outstanding quarantine manifests and all index records: active, marked and conflicting. Decide
   which packs are **suspect**: named by check's findings, conflicting, wrong size or unindexed. Read the
   headers of those. Finish what an earlier run left, and deep-read unindexed packs first, so that earlier
   salvage is adopted and not produced twice.
2. Try each candidate range on its own, accepting only plaintext that matches its ID. One bad range
   must not end the salvage.
3. For blobs still lost, look for other copies, including unindexed and marked packs.
4. Write salvage packs, sync file and directory, and read them back.
5. Write new index files, **sync file and directory, and read them back**. A read-back alone may come from
   the cache and does not survive a power loss. Check that the final set of index files, without the old
   ones, covers every kept and salvaged blob.
6. Durably write a manifest for each pack to be quarantined: reason, evidence, replacements.
7. Quarantine old index files. Sync that directory.
8. Quarantine the damaged packs.

| Pack state | Result |
|---|---|
| **Any finding from check, or suspicion here** | Never keep it unread. Deep read if it is available, then treat it as good, salvage, absent, unreadable or marked by the result |
| Present, one consistent record, right size | Keep the record without reading |
| Several equal records, otherwise as above | Keep one |
| Conflicting records, or wrong size | Deep read. If good, index from the header; else salvage |
| Unindexed, not marked and not in a manifest | Deep read, then adopt. If it fails, salvage its good needed blobs and leave the file |
| Marked | Keep the mark. A salvage source only |
| Absent | Remove from the active index; keep the old record in quarantine |
| Unreadable for operational reasons | Keep the record, exit incomplete, remove nothing that depends on it |

- Repair does not find rot in packs of the right size by itself. It needs check's list of suspects, or a
  full deep read. The operator should be told which one was used.
- **No general transaction journal is needed, but step 6 is.** Without it there is a losing crash point:
  the last index describing a pack is already in quarantine, the pack is not, and a rerun sees an
  unknown, unreadable, unindexed file. With manifests and preserved indexes the rerun can finish. [X]
- **Old index files must be kept whole in quarantine**, not merely noted. If part of a pack was
  unreadable today, they are the only map for a later attempt.
- An index file is retired only when *all* its records are carried over or resolved. An unreadable
  index file is not an empty one.
- **Salvage needs a lenient blob reader.** `read_encrypted_from_partial` rejects a blob whose stated
  length is wrong before its ID is ever checked, though the data may be perfect. Salvage should decode
  under its own limit, check the ID, and record the true length. Normal reads stay strict. [C]
- **Quarantine**: manifest first, then rename, then sync both directories. Give each item its own name:
  the same pack can be damaged, restored and damaged again.
- Until the end, conflicting records may exist and stock restic may misread them. Keep readers out.
  Afterwards a restic check can still fail over damaged snapshots that were kept.
- The 50,000-blob index size is a **target**, not a cap. A foreign pack may exceed it alone, and its
  record must not be split. [X] Stay below restic tip's 128 MiB index limit.
- With no header, no index record and no older copy of the index, do not guess at blob boundaries.
  Keep the file.

Prune needs the same index rewriter and removal steps, so build them once.

### 8.3 The backup in the middle

Confirmed in hodd's own code, not only in restic's guide [C]:

- `parent.rs:reusable_node` reuses a file only if the index has all its chunks. Otherwise it is read
  again.
- `file_archiver.rs:backup_reader` stores each chunk the index lacks.
- `tree_archiver.rs:backup_tree` checks the index even for unchanged trees.

Old snapshots heal when the *same* chunk or tree is stored again. The usual way is an unchanged file
backed up with the same chunking settings, but another file or host holding that chunk works too. A tree
must serialize to exactly the same bytes, which a rebuilt directory may not.

**While the index still claims a lost chunk, reading the file again does not help**, because
`has_data` suppresses the write. [C] New snapshots containing that chunk are damaged as well, unless
another copy reads. Report such findings as urgent and name the hosts. A useful addition is a set of
distrusted blobs that backup treats as absent, which allows healing before the index is touched. It must
apply in all three places above; in `has_data` alone, an unchanged file would still not be read. [I]

### 8.4 Snapshots

Only for what is still missing.

- **Raw editing**, for snapshot files as well as trees. Keep unknown fields, including those beside the
  node list. Leave untouched nodes byte-identical, and keep the tree ID if nothing changed.
- **Damaged file** [X]: replace it with an **empty file with a suffix**, such as `.hodd-damaged`.
  Joining the surviving chunks misleads even with a suffix, and leaving the file out is invisible to
  someone restoring with stock restic. Details that matter:
  - `content` is an empty list, not null, and size is 0.
  - **Give it its own hard link identity**: `links` 1 *and* an inode and device pair that no hard link
    group in the new snapshot uses. restic's restore links files by that pair, so a placeholder could
    empty an intact file, or receive its contents. Its second pass ignores `links`, and leaving the
    fields out makes them zero, which a real group may use.
  - Copy only plain metadata (times, owner). No alternate streams or other attributes that carry content.
    The original metadata goes into the loss manifest.
  - Keep name order, avoid collisions and respect name length limits.
- **Partial data** comes from the *original* snapshot through an explicit restore option. Fill a hole with
  zeros only if its length is known. After a hole of unknown length later offsets are unknown too, so
  export those chunks separately.
- **Damaged directory**: an empty one with the original metadata, listed as a loss. Only when the tree is
  proven lost. An unreadable, unsupported or oversized tree blocks this step.
- **Damaged root**: report only. Never remove the snapshot as a side effect.
- **Loss manifest**: machine-readable, tied to the new snapshot ID, stored outside the repository's
  own folders, and **written durably before the snapshot is published**.
- **New snapshot**: publish it once, after its packs and indexes are durable and its tree was verified,
  with its final tags. Set `original`, add `hodd-repaired`, drop `hodd-run=`.
- **Retire the original only on request**, and only after the published replacement file was synced, read
  back and matched. The plan must say that the surviving chunks of damaged files
  may then be pruned, unless prune is told to keep them.

While the damaged original stays, the repository is still damaged and check must say so. "The
replacement is good" and "the repository is clean" are separate results.

Finding unreferenced root trees can help after a lost snapshot file, but only yields candidates: a lost
root may be a subtree elsewhere, and time, host and paths are gone.

## 9. hodd's own marks

The tag `hodd-unrepaired-trees` says that some trees stayed unrepaired; `summary.unrepaired_trees` counts
them. Backup had not written these trees because the index listed them, then every live read failed, and
hodd had neither the rebuilt bytes nor a readable marked copy (`backup_tree`,
`repair_skipped_failures`). That is narrower than "a tree failed to read". [X]

- Check neither fails because of the mark nor skips the snapshot. It reports: marked and now intact;
  marked and damaged; or marked and **still unknown**.
- Do not rewrite a snapshot to clear a stale mark. That changes its ID.
- Repair leaves tag and count off a replacement only if its tree was verified *before* publishing.
- restic drops the count when it rewrites a snapshot but normally keeps the tag, unless told to change
  tags. The tag is the better signal, but its absence proves nothing. [C]
- Repaired and copied snapshots must not displace an intact one or count as a fresh backup. Dropping the
  run tag does not achieve that: `maintenance.rs` applies retention to everything tagged `hodd`. It needs
  its own rule before such snapshots exist. [X]

**Parents and reconciliation** [C]. `Supervisor::select_parent` matches by run tag, and
`reconciled_entry` takes the first snapshot carrying it. A repaired copy that keeps its tags can become
a parent, or be taken for the original.

- The journal already stores `snapshot_id`. **Require the parent to be exactly that snapshot.**
  Dropping the run tag is then only a second safeguard. [X]
- Two snapshots claiming one run should stay unresolved.

Marked packs: keep the distinction. They are neither available nor worthless. Repair preserves the
marks or refuses. Decide DES-013 together with prune.

## 10. Keys

Most parts exist: `KeyFile::generate`, `read_key_file`, `envelope_problem`, `unwrap_master_key`. [C]

- **List**: creation time, host, user, and whether the file is sound, untested with this password, or
  opened this repository. `FoundKey::id` exists only in tests today.
- **Add**: write, read *that exact file* back, unwrap it with the new password, open the config with
  the result. restic's `switchToNewKeyAndRemoveIfBroken` can succeed through a different key. `write_new`
  accepts an unknown read-back with a warning, which is not enough here (L16).
- **Remove**: by full ID, never the key in use, only after another key was proven to work by exact ID
  *and* through a fresh ordinary open. Two
  simultaneous removals could each rely on the other key, so key changes must exclude each other.
- **Change password**: add, verify, update every host, verify, remove. Separate commands matter more
  than a combined one.
- An append-only rest-server refuses key removal. Do it on the NAS, or report "new key works, old key
  still valid".
- **A new password does not revoke access.** The master key stays the same. After a compromise the
  answer is a new repository with its own master key, filled by the independent copy in section 11.
- hodd tries only the first 16 keys listed, so **adding a 17th can lock out an existing host at once**.
  Refuse it, unless every host opens by key ID.
- Reuse `password.rs` to reject passwords that restic would alter.

## 11. Copy to a second repository

Two different products [X]:

| | Replica | Independent copy |
|---|---|---|
| Repository ID, master key, snapshot IDs | Same | Different |
| Work | Copy config, keys, packs, indexes and snapshots, with hash checks | Walk, decrypt, verify, seal again |
| Protects against | Losing the NAS | Also a stolen source master key |
| Needs | A rule so deletions and key changes do not follow blindly | Its own keys, access and retention |

Neither proves that the source content was right. If the same administrator access controls both ends, one
destructive action can hit both. A replica needs care with order: *choose* files as in 4.3 (snapshots,
indexes, packs) but *publish* them the other way round, and test a fresh open at the target.

For offsite protection the independent copy is the better goal. A replica is the cheaper start. Both can
wait until check and restore exist.

For the independent copy:

- **Verify the target before publishing**: every blob the new snapshot needs must be present there,
  *including those skipped as already there*. A damaged target copy would otherwise pass. [X]
- A blob missing at the source is acceptable if the target has a verified copy; else fail that snapshot.
  For a tree, continue the walk from the target's copy.
- Check each blob against its ID. Copy tree bytes unchanged.
- In the snapshot itself, drop `hodd-run=` and `parent`, and set the retention class of section 9.
- Reuse compressed data only if the target format allows it. Version 1 does not.
- Recognise finished work by a record of source repository, source snapshot, settings and the *target*
  snapshot ID. Before skipping, check that the target snapshot still exists *and still has everything it
  needs*; if not, copy the missing parts again. `original` plus tree, time and paths is
  not unique enough.
- Matching chunker settings are not needed for copying, only so that later direct backups deduplicate.
  They cover more than the polynomial (`ChunkerParams::from_config`).

## 12. Take, change, drop

| | Items |
|---|---|
| **Take** | restic's hints against errors, blob-list digest, header compared with index, second read, salvage from index and header, publish before remove; rustic's exact header size check |
| **Change** | Typed outcomes; continue after a bad index; read every tree copy; compare stated lengths; stored rotation; reusable deep passes; survivor verification; one index-and-pack repair; quarantine; raw edits; visible empty placeholders; exact parent identity |
| **Drop** | restic's flags and text, snapshot-filtered checks, temporary check cache, `n/t` and `%` syntax, hot/cold and warmup (refuse such repositories), command hints as output, empty passwords, debug byte repair |
| **Keep internally** | Reachability accounting (for prune), single-snapshot verification (for repair), optional labels on keys |

## 13. The format boundary

| Layer | Knows |
|---|---|
| Policy (`hodd`) | Budgets, goals, reports, retention, and the *meaning* of `hodd-` tags |
| Engines (`hodd-repo`) | Pack, blob, tree, snapshot, reference, finding |
| Format | Framing, encryption, JSON names, how an ID proves content |
| Storage | Listing, reading, durable writes and removal, exclusion |

Operations the format should offer: describe a pack; verify a pack by hash or deeply; stream index
records with their source; seal and publish; list a tree's references; edit a tree without loss.

What helps [V]: `RepoConfig::parse`, `FileType::max_stored`, `BackendFile`, `BlobLocation`,
`read_full_into`, `ListedFile`, and one place for the header encoder.

What hinders:

- `get_ids(Data, ..)` returns empty instead of "not supported" (DES-018). A check built on it would
  draw the wrong conclusion. Make it a separate type. [C]
- Callers branch on `ErrorKind` and codes (DES-006). Failures of range, authentication, decoding and
  identity need to stay distinct, together with the claim that failed.
- `IndexPack::pack_size` trusts a stored size override. Check must compute its own. [C]
- `u32` sizes; "pack ID is the file's SHA-256" assumed throughout; `Packer` tied to the backup's
  `Cancel` (DES-010); tree models that lose foreign fields.

For the new format, from this angle: bind the header to its pack, authenticate its length, let blobs
be found without header or index, and make a deleted snapshot detectable.

## 14. Stock restic as a test-only checker

1. **Clean data**: every undamaged repository a test harness produces passes both checkers.
2. **Damage matrix**: one mutation, compare verdict *classes*. Every difference is listed with a reason.
3. **Repair proof**: where full repair and retirement of the damaged originals are possible,
   `restic check --read-data` passes afterwards and `restic restore` returns the intact files exactly.
   Where repair is partial or refused, assert that nothing was lost and the findings remain.

- `Restic::run` turns failure into an error. Add a variant that returns status and output.
- **Judge by exit status, not `num_errors`**: a damaged snapshot file does not increment it, and the
  command then sets 1. A restic panic is a checker failure, not a verdict.
- The draft's rule "whatever restic rejects, hodd must reject" is withdrawn. Each mutation states its
  expected result; random mutations only flag disagreements for a human. [X]
- Fixtures must not use the production decoder to decide what they damaged.
- With no deployments there is no reason to run both checkers in production. [X]

Predicted verdicts for 0.20.0, assuming a local repository, one mutation and no accidental second copy.
The restic columns were traced by both of us. The hodd columns are proposals. Packs are indexed, and rows
4, 7 to 9, 12, 17 and 18 concern *data* packs; the same change to a reachable tree fails earlier.

| # | Mutation | restic default | restic read-data | hodd graph | hodd deep |
|---|---|---|---|---|---|
| 1 | None; empty repository | pass | pass | pass | pass |
| 2 | Delete a needed data pack | error | error | error | error |
| 3 | Truncate or extend a pack; empty it | error | error | error | error |
| 4 | Flip a bit in a data blob | **pass** | error | pass | error |
| 5 | Flip a bit in a tree, only copy | error | error | error | error |
| 6 | Same, good copy in another indexed pack | **pass** | error | **degraded** | degraded |
| 7 | Flip a bit in a data pack's header or length | **pass** | error | pass | error |
| 8 | Other bytes of equal size under a pack's name | **pass** | error | pass | error |
| 9 | Data pack moved to the wrong shard | **pass** | error | **error** | error |
| 10 | Delete a uniquely needed index file | error | error | error | error |
| 11 | Damage an index file | error, stops | error, stops | error, **continues** | error |
| 12 | Exchange the IDs of two equal-length entries | **pass** | error | pass | error |
| 13 | Only reorder the entries in the JSON | pass | pass | pass | pass |
| 14 | Omit one of several blobs from a record | error | error | error | error |
| 15 | Same record in two index files | pass, hint | pass, hint | note | note |
| 16 | A record split over two index files | error | error | error | error |
| 17 | Compressed chunk of a hodd-written file: wrong nonzero uncompressed length, file size unchanged, index only | **pass** | error | **error** (file size check) | error |
| 18 | Same, index and header | **pass** | **pass** | **error** (file size check) | **error** |
| 19 | Damage a snapshot file | error | error | error | error |
| 20 | Delete a snapshot file | pass | pass | pass | pass |
| 21 | Unindexed intact pack | pass, hint | pass, hint | note | note |
| 22 | Mixed pack | pass, hint | pass, hint | note | note |
| 23 | Chunk ID that exists only as a tree, or the reverse | error | error | error | error |
| 24 | Same plaintext as both tree and data | pass | pass | pass | pass |
| 25 | Missing or null subtree, all-zero ID in `content` or `subtree`, `content` null, unknown type | error | error | error | error |
| 26 | `"content":[null]`, or another node that will not decode | **panic** | panic | error | error |
| 27 | Readable snapshot with `tree` missing or null | **panic** | panic | error | error |
| 28 | `"nodes":null` | pass | pass | pass, note | pass, note |
| 29 | Names out of order or duplicated | **pass** (tip: error) | pass | **error** | error |
| 30 | File size disagrees with chunks | **pass** | pass | **error or warning** | same |
| 31 | Blob only in a marked pack | error | error | error | error |
| 32 | Extra key file: bad JSON or wrong hash | depends on listing order | same | warning | warning |
| 33 | Junk names in `data/` | pass | pass | note | note |

For row 18, use a compressed chunk with another after it, and also restore the file: the content
should come out wrong although restic's check passes. Add a variant whose file size is adjusted to match,
which only hodd's deep read finds. In rows 26 and 27 nothing in restic recovers the panic: it happens in
a worker goroutine, before any data is read. Rows 12 to 18 and 22 to 31 need a writer that can
produce unusual or wrong but authentic data; keep it in the test fixture.

Also needed, without restic:

- **Read faults**: once, permanent, permission denied, short, vanished. A lasting fault gives incomplete,
  never damaged, and nothing that depends on it is removed. A fault that a retry clears leaves a note.
- **Crash injection**: stop at the Nth write or removal for every N; also acknowledged but lost, and
  stored but unacknowledged. Everything readable before must stay readable, and a rerun must converge.
  This is the most valuable repair test and serves prune too. It does not prove power-loss safety,
  which needs a storage layer that separates visible from durable.
- **Survivor test**: good and bad copies of one blob; no operation may keep only the bad one.
- **Reused deep pass**: a new, wrong index after a pass must be caught.
- **Scheduler**: endless new packs, a failing pack at the front, a pack larger than its share.
- **Healing**: lose a chunk, repair, back up again, restore the *old* snapshot.
- restic's `checker-test-repo` and rustic's `repo-*.tar.gz` hold old and damaged repositories that
  hodd's writer cannot produce.

## 15. What to settle first, and parallel lanes

### Settle first

1. **Read outcome**: verified (and what was verified), absent, wrong (which check, which claim),
   unavailable (cause), refused (unsupported or over a limit). Retry history, cancellation and uncertain
   *writes* are separate.
2. **Listing** that returns files plus anomalies, and the finding and result types.
3. **Exclusion**: who may run beside whom, including `forget` and key changes. Shared with prune;
   relates to DEF-042.
4. **Index view**: compact view, `locate`, digest definition (type, ID, offset, both lengths, versioned).
   Agree it with restore.
5. **Durable publication and removal**, with quarantine. See L4.

### Lanes

| Lane | Owns | Starts |
|---|---|---|
| A. Header parser, pure | `repofile/packfile.rs` | now, returning blob list *and* faults (section 7) |
| B. Rotation scheduler, pure, clock passed in | `hodd/src/scrub.rs` | now, with the state and credit rules of section 6 |
| C. Key envelopes: make, unwrap, verify | `commands/key.rs`, part of `keyfile.rs` | now; listing after 2; add and remove after 3 and 5 |
| D. Damage fixtures, restic predictions | `hodd-test-fixture`, new tests | now; hodd verdicts after 2 |
| E. Inventory, index view, `locate` | `check/inventory.rs`, `index/packs.rs` | after 1, 2, 4 |
| F. Graph walker and lossless tree reader | `graph.rs`, `check/graph.rs` | after 1, 2, 4 |
| G. Pack verifier and salvage reader | `check/pack.rs` | after A, 1, 4 |
| H. Index rewriter, quarantine | `index/rewrite.rs`, `quarantine.rs` | after 3, 4, 5 |
| I. Index and pack repair | `repair/storage.rs` | after E, G, H |
| J. Snapshot repair | `repair/snapshots.rs` | after E, F, 3, 5 and the retention rule |
| K. Copy | `copy.rs` | after C, E, F, G, 3, 5 and the retention rule |

A to D need no other lane, but they do need their semantics fixed as noted, not only type names.
`lib.rs`, `cli.rs`, `exit.rs` and `maintenance.rs` are shared: the orchestrator should own those edits.
The draft's dependency list was too short. [X]

Order of delivery: inventory and graph; deep read and rotation, with restore tested against the same
index view; keys; repair; then prune with the survivor rule; copy last.

## 16. What the partner checked

Codex, profile `write-l4`. Session: **`01a2a976-12dd-7b53-843c-3112457b7bd4`** (four rounds: draft review,
argument, review of the rewritten text, and a re-read of the corrected parts). It read hodd, restic at 0.20.0 and tip, rustic and rest-server. It ran no
builds or tests.

**Confirmed**: the upstream hazards in 3.3 and check gaps in 3.1 and 3.2, with the conditions now stated
there; the size arithmetic; the header rules; raw editing; the parent and reconciliation hazards; the
healing mechanism in hodd's code; most predictions for restic 0.20.0; most lateral findings. Proposed
hodd verdicts and designs are judgements, not facts that source can confirm.

**Changed**:

| Draft claim | Why it fell |
|---|---|
| A clean graph makes prune safe | Two copies, one bad: prune may keep the bad one |
| A deep pass is permanent | A later index can be wrong while the pack is unchanged |
| Oldest-first rotation has no holes | New or failing packs can take every run |
| Repair the index, then packs | The old index may be the only map of a damaged pack |
| Four nested levels | Hashing needs no password, the graph does |
| Check is safe beside anything but repair and prune | `forget`, `tag` and `rewrite` withdraw files too, and listings can fail |
| Hash an unindexed pack, then adopt it | A faulty writer hashes its own mistake; needs a deep read |
| 50,000 blobs as an index cap | One foreign pack can exceed it, and must not be split |
| Keep surviving chunks under a suffix | Still misleading; now an empty placeholder |
| Dropping the run tag protects parents | The journal's exact snapshot ID is stronger |
| Journals can detect deleted snapshots | `Journal::compact` drops that history |
| The next prune destroys packs lost from the index | It often refuses first |
| restic's check uses one byte per blob for references | The set is built before the index loads |
| Whatever restic rejects, hodd must reject | That would copy its bugs and panics |
| Run both checkers in production for a while | There are no deployments |
| Smallest pack is 73 bytes | It is 105 with one blob |

**Changed again when it reviewed the rewritten text**:

| Second version | Why it fell |
|---|---|
| Repair keeps a pack with one good record and the right size | It would keep a pack that check had just found rotten |
| No crash point needs a record | One does: the last index is retired, the pack not yet. Manifests now come first |
| The survivor rule looks at indexed copies | The only good copy may be in an unindexed pack |
| Two queues with equal byte shares are fair | Not if each run has time for one pack. Credit now carries over |
| A placeholder without inode and device is safe | Missing fields become zero, which a real link group may use |
| The compact view needs one index pass | It needs two: packs must be judged before blobs are admitted |
| The header parser returns a list or an error | Salvage needs the list from a faulty pack |
| hodd's graph check passes matrix rows 17 and 18 | Its own file size check would catch them |

**Partner positions withdrawn or narrowed after argument**:

| Its position | Outcome |
|---|---|
| Externally sorted catalogue as the foundation | Withdrawn: a filtered index pass answers every query found |
| Mandatory transaction journal for repair | Withdrawn, provided old indexes are kept and a manifest per item is written first |
| Fifteen read outcomes | Reduced to five with causes |
| Leave damaged files out | Accepted the visible placeholder, and added the hard link hazard |
| Windows name checks in check | Moved to restore |
| Two identical wrong reads are not enough to act on | Accepted for quarantine after salvage, never for deletion |

**Still disputed**: no position is held against the other. In the last round the partner objected to three
mechanisms and I accepted each with the remedy it proposed: retries needed a fair order among themselves;
new packs and indexes must be synced as well as read back before anything old is withdrawn; and a
finished copy must be re-checked, not only found. It also corrected smaller points in 4.5, 5.2, 7, 8.2,
8.4, 11 and matrix row 17. **It has not re-read these final edits.** It agreed that none of them changes
the overall design. **Unsettled for lack of measurement**: whether reading all tree
packs should be the default, how many parallel readers help, how much faster ID lookup would be, and
the cost of L14.

## Lateral findings

### hodd

- **L1. Another host's upload can fail a backup without a retry.** [C] rest-server writes a temporary
  file into the directory it lists, then renames it. `listBlobsV2` reads the directory, then asks for
  each file's size. If the rename falls between, the size lookup fails and `fileAccessError` answers
  **404** for the whole listing. In hodd, `permanent_status` treats a 404 as final, so
  `list_with_size` gives up at once.
  - Index listing in `to_indexed_ids`: the **backup fails**. Snapshot listing: a warning and no parent.
    Key listing: the open fails.
  - Same code in the pinned rest-server v0.15.0. Not reproduced; how often it happens is unknown. It
    needs any upload into a directory while it is being listed, on a file system where the size takes a
    separate lookup (Go on Linux does one). Two overlapping backups are enough.
  - Fix: retry a 404 on *directory listings* only. Never read it as empty, and leave 404 for single
    files final.
- **L2. One unknown node type makes a whole directory unreadable.** `NodeType` is a closed enum and
  `Tree::from_json` parses all nodes at once. restic 0.17.1 wrote `irregular` nodes (pull-5057). A repair
  that took this for a lost directory would discard all its siblings. [C]
- **L3. Rewriting a snapshot would lose fields.** `SnapshotFile` lacks restic's `excludes` and drops
  unknown fields. Harmless while hodd only creates snapshots. [C]
- **L4. `LocalBackend::remove` does not sync the directory**, while writes do. After a power loss, packs
  may be gone while old indexes naming them are back. [C] code, effect [I]
- **L5. A missing type directory lists as empty.** Right for a new repository, dangerous for repair and
  prune. [C]
- **L6. Strict listing stops at layout damage** (wrong or uppercase shard, file over 4 GiB). Other odd
  names are silently ignored. Check needs both as findings. [C]
- **L7. A range past the end of a file is `ErrorKind::Backend`**, so a truncated pack looks like a
  backend fault. The cause can also be a wrong index. [C]
- **L8. A damaged snapshot blocks maintenance as long as the damage lasts.** The first check fails, so
  `forget` never runs, so the snapshot never ages out. Refusing is right, but `docs/maintenance.md`
  gives no way forward. [C]
- **L9. `--read-data --apply` reads surviving packs twice**, on top of prune's reads. The docs do say
  "during each check". [C]
- **L10. restic's `repair snapshots`, `tag` and `rewrite` break hodd's bookkeeping.** `error_count` and
  `unrepaired_trees` are lost. If the run tag survives, the run is still unresolved and no failure tag
  remains, a partial snapshot reconciles as complete. The NAS freshness idea in `notes/todo.md` has the same weakness. [C]
- **L11. The comment on `FileType::max_stored` is going stale.** It says stock restic has no ceiling on
  index files. Tip has 128 MiB for indexes and 1 MiB for keys, locks and config (00b2f19c3); hodd allows
  256 MiB for indexes. [C]
- **L12. `SortedEntry` spends 8 extra bytes per entry** on a `usize` pack number: 56 against 48. [C]
- **L13. `"uncompressed_length":0` makes a whole index file unreadable** (`Option<NonZeroU32>`). restic
  reads zero as uncompressed, but never writes it. [C]
- **L14. `IndexBlob` uses `#[serde(flatten)]`**, which buffers each entry. Possibly a large part of index
  load time. restic claims about 50% from a hand-written decoder (pull-22221). Needs measuring. [I]
- **L15. Nothing reliably detects a deleted snapshot.** Host journals could reveal some cases but discard
  history. Full detection would take a separate record on the NAS of snapshots committed and retired. Related to DEF-061. [X]
- **L16. `write_new` accepts an upload it could not read back**, with a warning (`ReadBack::Unknown`).
  Reasonable for backups, too weak before removing a key, index or pack. [C]
- **L17. `extra_verify` can be switched off**, and it verifies the prepared bytes, not the stored file.
  Repair and copy should always verify, whatever the setting. [C]
- **L18. Documents this work makes stale**: hodd-repo's README ("Stock restic handles restore and
  maintenance"), the start of `docs/maintenance.md`, DES-013's premise, and the check and prune items in
  `notes/todo.md`. [C]

### restic and rustic

- **L19.** The hazards in 3.3 are visible in source at both tips, under the conditions given there.
  Reproduce them before reporting upstream. Most
  serious: restic deleting a snapshot whose root will not load; restic deleting packs it could not read;
  both copies saving incomplete snapshots; rustic saving a repaired snapshot before its data; and
  rustic's `--read-data` reading nothing after one bad tree. [C]
- **L20.** Until hodd has its own repair, an operator following restic's advice on the NAS is exposed.
  `docs/maintenance.md` could say: copy the repository first, rule out disk and mount faults, use
  `repair snapshots --dry-run`, and do not treat leaving out `--forget` as safe. [C]
- **L21.** restic tip writes the config before the key during `init`, because simultaneous inits left
  stray keys (299171839). hodd writes the key first and its resume logic relies on that. A difference to
  know about, not a bug. [C]

## Open decisions

1. Does hodd's prune use pack marks? That decides DES-013 and what repair must preserve.
2. Is the second repository meant as a replica, an independent copy, or both?
3. Where on the NAS do rotation state, loss manifests and quarantine live, and who may purge?
4. What is the re-read goal in days, and how should missing it raise an alarm?
