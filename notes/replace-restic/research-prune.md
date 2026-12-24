# Forget, prune and the coordination that makes them safe

Research for replacing `restic forget` and `restic prune` in hodd.

**How claims are marked**

- [V]: I read it in source, a commit, a changelog or an issue.
- [V+P]: the codex partner also confirmed it by reading source.
- [I]: inferred. Every interleaving in this report is inferred from the proposed design; none was executed.

Nothing was run: no build, test, benchmark or reproduction. Memory figures are arithmetic from struct layouts. Clones are default-branch tips (restic `c1812b9fb`, rustic_core `0937e42`). Section 14 lists what the partner confirmed and what changed.

## 1. Recommendation

1. **Coordinate in the server, with sessions and fencing, not with lock files or clocks.** A backup opens a session before it loads the index. The server refuses uploads from a session it has fenced (permanently cut off). Prune deletes a pack only when no session that could have seen it as reusable can still publish.
2. **Condemn first, delete in a later run.** One run repacks, publishes the new copies and gives the server a *condemned* list of packs. New sessions do not deduplicate against them. A later run confirms the old sessions are gone, recomputes what is needed, spares any pack that is needed, and deletes the rest. Backups never wait.
3. **Keep condemned packs in the normal index until just before deletion.** rustic moves a marked pack out of the live index, so a racing snapshot may not be restorable until a later prune. hodd promises that stock restic can always restore, so the mark belongs in server state.
4. **An index entry is a claim, not proof.** Before deleting a pack, read and hash the surviving copy of every blob that another reusable pack also lists, including blobs no snapshot currently uses.
5. **Permission to delete dies with the maintenance process.** Do not write a deletion journal and replay it. After a crash, look at the disk and start the decision again.
6. **Decide retention by server receive time**, with a trash period. Today, forged backdated snapshots can remove years of history in one run.
7. **Run maintenance as a separate process on the NAS.** It needs the password; the network-facing server does not.
8. **Add a local admitter process** that holds the key and checks packs and indexes before they become visible. Without it, a client that holds the key can still publish a false index, and invariants 1 and 2 hold only for honest clients.
9. **Replace todo item M4** (lock files in hodd-repo) with sessions. Maintenance still takes one exclusive restic lock during its short public-change phase, to protect stock restic readers.

## 2. What exists today

- `crates/hodd/src/maintenance.rs` runs check, forget, prune and check through stock restic with `--no-cache`. Its `flock` on the repository directory excludes only other `hodd maintenance` runs [V].
- `systemd/hodd-maintenance.service` stops rest-server through `Conflicts=` and restarts it with `OnSuccess=` and `OnFailure=` [V].
- hodd-repo has no forget, prune or lock code, no lock type in `FileType`, and no pack header decoder [V].
- Backups deduplicate against the index loaded at the start, plus blobs written in the same run. There is no re-check before the snapshot is written [V+P].

### Stopping the server does not stop a backup [V+P]

A worker talks to the server only when it reads or writes repository files. When everything deduplicates, it can walk and hash for hours with few requests. `SharedIndexer::add` checks the 5-minute age only when a pack is added. So a backup can load its index, miss the whole maintenance window, and then upload a snapshot naming deleted packs.

`docs/maintenance.md` warns about this. `no-start-after` narrows the gap but does not close it, as DEF-042 says. This is the strongest argument for fencing at the server.

## 3. Comparison of the approaches

| | restic lock files | rustic two-phase | server sessions with condemnation |
|---|---|---|---|
| Backups during prune | No, exclusive lock | Yes | Yes |
| Safety rests on | Every client refreshing, client clocks, nobody deleting locks | No backup's index being older than `keep-marked` (23h default), and prune's clock | A server check at publication |
| Client asleep for hours | Cancels itself; relies on its own code running first | Unsafe past 23h | Upload refused if it was fenced; otherwise it resumes |
| Compromised append-only client | Can delete other clients' locks | Can upload index files containing marks | Cannot touch server state; can publish a false index unless there is an admitter |
| Always restorable by stock restic | Yes | No, racing snapshots wait for recovery | Yes |
| Two prunes at once | Excluded | Needed a dedicated fix (0.14), and has open issues | Excluded by a kernel lock |
| Needs our server | No | No | Yes, or offline mode |

The partner and I also considered running the whole prune offline (today's model), and waiting for the barrier in the same run. The first is downtime. The second is useful as an urgent mode built on the same protocol.

### Lock files in detail

- `newLock` checks for conflicts, writes the lock, waits 200 ms and checks again. A lock is stale after 30 minutes. Refresh runs every 5 minutes, and a client normally gives up 7.5 minutes before staleness. It does not always cancel at that point: `tryRefreshStaleLock` and `refreshStaleLock` first try to recover the lock if its file still exists [V+P].
- History [V]:
  - Issue 2715 (0.15.0) is our sleeping-client case. A laptop sleeps, another host runs `unlock` and `prune`, and the laptop resumes and writes an incomplete snapshot. The fix makes the client cancel itself, using wall time because timers pause in standby.
  - Pull 1638 (0.8.3): a retry bug in `List()` let a backup succeed during prune.
  - Issue 2452 (0.13.0): refresh forgot its new lock file, so locks piled up.
  - Pull 4152 (0.15.1): strict handling then broke on empty lock files.
  - Issue 5005 (0.17.1): lock retry failed when a lock could not be loaded.
- rest-server's `deleteBlob` lets append-only clients delete anything under `locks/` [V+P]. A compromised client can remove the lock that protects a backup or a prune.
- `stale()` uses the timestamp inside the lock. A lock dated in the future never goes stale by age, so a hostile client can block maintenance until someone runs `unlock --remove-all` [I, from `lockHandle.stale`].

### rustic's two phases in detail

`prune.rs` marks a pack by moving it to `packs_to_delete` with a timestamp. A later prune deletes it if it is still unused and the mark is older than `keep_marked`. If a snapshot uses it, the pack goes to `packs_to_recover` and becomes live after another `keep_marked` [V].

What went wrong [V, histories not re-checked by the partner]:

- **rustic#1946, fixed by rustic_core#639 (0.14.0).** Prune 2 planned to recover a pack, a forget made it unused, prune 3 deleted it, and prune 2 wrote an index listing it as live. Later backups deduplicated against a missing pack.
- **#657, fixed by #664.** After an interrupted prune, a stale delete mark beat a live entry. The order is now recover, live, delete.
- **#697, open.** Opening the index or running `repair index` can drop a live entry when the same pack is also marked. `repair index` makes that permanent.
- **#659, fixed by #673.** A successful backup produced a snapshot that could not be restored until a later prune. `test_prune_parallel_to_backup` still comments out its checks because "the needed blob is marked for deletion here".
- **#662, fixed by #669.** Marks for unindexed packs were planned but never written.
- **rustic#2009, open.** A user reports repeated missing packs. The maintainer attributes much of it to check and repair misreading marks. It is not a proven prune bug, but it shows how marks in the index mislead other tools.

The reporter of #1946 suggested that a marked pack should never return to service, and that needed blobs should be copied out instead. hodd does not need that: maintenance is exclusive and condemned packs stay in the live index, so sparing a pack only removes it from the condemned list.

## 4. The protocol

### State

| State | Where | If lost or rolled back |
|---|---|---|
| Sessions | Server memory only | All invalid. Every writer is fenced at server start |
| Condemned list and epoch | Durable | Safe. Packs are condemned again behind a new barrier |
| Intended delete set | Memory of the maintenance process | Discarded, always |
| Diagnostic journal | Durable | Only troubleshooting information is lost |
| Trash, protected roots, holds | Durable | **Can lose protected history** |
| Receipts and publication inventory | Durable | **Can lead to wrong retention decisions** |

The last two rows need storage as durable as the repository. If that state is missing, stop deletion.

The **epoch** is an integer raised by each condemnation. A session remembers the epoch at which it was opened.

### Rules

1. **Open before load.** A client opens its session, receives the epoch and the do-not-reuse list (condemned and damaged packs), and only then lists and reads the index.
2. **Listed packs are not reusable.** Their blobs do not count for `has`. Their trees may still be read as parents.
3. **Every publication is checked against a live session, atomically with the final rename.** This covers packs, index files, snapshots, undo and imports. A fenced or unknown session gets a permanent error. Index files matter as much as snapshots: a late index naming a deleted pack would mislead every later backup.
4. **A session may index only packs it created.** Creation means exclusive creation of the final file; an existence check followed by a replacing rename is not enough. Finding an existing object grants no right, except for a retry by the same session. Rights end when the session closes or is fenced.
5. **Condemning is atomic.** The server stores the list and raised epoch durably, then acknowledges. Condemning a pack again always uses a new epoch.
6. **Barrier for epoch E.** Passed when every write session opened before E is closed or fenced. A session with a live lease blocks it. One whose lease has lapsed is fenced on the spot. A lapsed session that no barrier needed may resume.
7. **Age cap.** The server fences sessions past a maximum age, so a client cannot block pruning forever.
8. **One batch at a time.** While a condemned batch is outstanding, no new one is planned. If the barrier is blocked, leave the batch alone; retention can still proceed.
9. **Visible means durable.** The server hides a new object from listings *and* from direct reads by id until its directory sync has finished. Otherwise another backup could depend on an index that a power loss then removes. A retry must not skip an unfinished sync.
10. **A repeated request returns the original recorded result.** It does not publish again, so a late retry cannot bring back a forgotten snapshot or a retired index.
11. **Maintenance holds a kernel file lock for its whole life**, with no timeout. No helper process may keep permission to delete after it exits.
12. **A starting server tries that lock.** While maintenance holds it, the server serves reads but admits no write session. Without this rule, a server restarted with old state could offer pack P for reuse while maintenance is still deleting it. If maintenance loses its server connection, it finishes or stops, then releases the lock.

Suggested values: lease 15 minutes, renewed every 3; age cap 24 hours. `max-runtime` defaults to 6 hours [V]. These affect how soon prune proceeds, not whether it is safe.

### One maintenance run

1. Take the kernel lock and coordinate with the server.
2. Recover by inspecting the disk only. Request the barrier for the outstanding batch, if there is one.
3. Take an inventory cutoff: a publication sequence number, taken after the barrier. Then list snapshots and trash, then indexes, then packs, in that order.
4. Compare the listings with the server's records up to the cutoff. Decode the headers of unindexed packs and classify them.
5. Compute retention *without writing*. Walk every root, including trash and the snapshots about to be trashed. Validate everything. Apply the brakes (section 6).
6. If the barrier passed: decide which condemned packs to spare, verify the survivors, and prepare replacement index files privately.
7. If anything public will be removed, take the exclusive restic lock. List again, and stop on unexpected additions, removals or changes. Ordinary publications through the server are allowed.
8. Make the public changes in this order, then release the restic lock:
   1. Move forgotten snapshots to the trash, and expire old trash. Sync `snapshots/`.
   2. Publish the replacement index files. Sync `index/`.
   3. Remove the old index files that were read and replaced. Sync `index/`.
   4. Delete the packs. Sync the shard directories.
9. If no batch is outstanding: update the catalogue, plan, repack, read the new packs and indexes back, and condemn the old packs at a new epoch.
10. Record results. Release the kernel lock.

**Why snapshots are listed first.** A backup publishes its index before its snapshot, so any snapshot in the listing already has its index available. One that appears later can at worst cause a pack to be *condemned*, never deleted in that run. If a used blob is still missing from the index, stop and delete nothing.

**Sync `index/` and `snapshots/` before every pack deletion, even if this run removed nothing from them.** This guards against two failures in a row:

1. Run M1 removes an old index naming P and dies before syncing.
2. Run M2 sees no index naming P, skips the sync as unnecessary, and deletes P.
3. Power fails. The old index comes back, naming a pack that is gone.

`LocalBackend::write_file` already sets the precedent: it syncs even when the file exists.

### Choosing what to spare

- For every blob in a condemned pack that a reusable pack also lists, read and hash that other copy, **whether or not a snapshot uses the blob now**. The reason: P is good and Q is corrupt, and both list X, which was unused at the walk. A new backup deduplicates X against Q. P is deleted, and no good copy of X remains.
- If any check fails, spare the whole condemned pack, and record the bad pack as do-not-reuse with a durable reason.
- Repeat until the set is stable. Verification must cover the *final* set of survivors.
- A repacked copy counts as a survivor only once its pack and index are durable and have been read back.
- Keep packs spared because of damage out of ordinary optimisation until resolved. Otherwise each run condemns and spares them again.

### Unindexed packs

An unindexed pack may belong to a running backup, be debris, or hold the only good copy of a blob whose indexed copy is corrupt or whose index was lost.

- Decode the headers and treat these packs as recovery candidates.
- Not needed: condemn like any other pack, and delete after the barrier.
- Needed: sparing the pack does not make the data restorable, because no index names it. Stop destructive work and print a precise repair instruction. A separate repair command verifies the pack and publishes an index for it.
- Not decodable: report as damaged and offer quarantine.

### Why this is safe

1. Before condemnation, any writer may rely on P, and the barrier accounts for all of them.
2. After it, new writers cannot rely on P or publish an index naming it.
3. After the barrier, the walk sees every protected snapshot that could depend on P, and every overlapping reusable blob has a verified survivor.
4. Replacement coverage is durable before old coverage disappears, and old coverage is durably gone before packs are removed.
5. If a process dies, either maintenance is still alive and keeps a new server's writers out, or its permission to delete is gone and must be earned again.

Point 2 assumes clients respect the do-not-reuse list. The admitter enforces the index half of that. The remaining half, a client whose snapshot refers to data it was told not to use, damages only that client's own snapshot.

### The admitter

The server has no key, so it cannot tell whether an index is true. An admitter is a separate local process that holds the key and cannot be reached from the network. Before an object becomes visible it checks:

- the index entry names a pack created by the same session;
- the entry matches the decrypted pack header in full: offsets, lengths, types and ids;
- every blob decrypts, decompresses and hashes to its id;
- stock restic supports the format.

Final publication still goes through the live session check. Otherwise the admitter could finish an old upload after its session was fenced.

Checking a snapshot's complete contents at commit is *not* needed for prune safety.

Without an admitter, a compromised client can list a deleted or invented pack, and other clients of that repository would then skip uploading those blobs. That is possible today with any append-only server. Maintenance can detect it later, and one repository per host contains it.

## 5. Races and crashes

| Case | Result |
|---|---|
| Backup loads the index, prune condemns P, backup reuses P and finishes | The barrier waits; the walk sees the snapshot; P is spared. P was in the live index throughout |
| Same, but the client sleeps for 10 hours | The lease lapses and the next run fences it. On waking, its upload is refused and the run fails clearly |
| Client sleeps and no prune needed the barrier | The session resumes; nothing is lost |
| Connection lost for hours | Same as sleeping. By default each request makes up to 6 attempts of up to 600 s [V+P], so the client often fails first |
| Reply to an upload is lost | The retry gets the recorded result |
| Upload in flight when its session is fenced | Fencing waits for the publication or wins before it; both are covered |
| Backup starts while index files are being replaced | It may get a 404 for an old file. The client must list again and retry; `GlobalIndex::load` treats this as fatal today [V] |
| Backup reads a parent tree in P as P is deleted | It tries other copies, then re-reads the source. Slower, not unsafe |
| hodd restore holds an old index | On a missing pack, reload the index and retry. Read sessions can also delay deletion, up to the cap |
| Stock restore during public changes | Readers holding a lock are waited for. A `--no-lock` reader crossing that phase may need to restart |
| Two maintenance runs | The kernel lock excludes the second |
| Server restarts between barrier and deletion | It admits no writers until maintenance releases the lock |
| Server restarts with an older condemned list | P may be offered again. Safe, because the old permission to delete is gone |

### Crash at every step

| Crash point | State on disk | Next run |
|---|---|---|
| Before public changes | Nothing changed | Starts again |
| While trashing snapshots | Some in trash, all still roots | Retention is recomputed |
| Some replacement indexes written | Old indexes still cover everything | Rebuilds the catalogue |
| Some old indexes removed | Replacements cover every kept pack | Rebuilds the catalogue |
| All old indexes removed | Packs awaiting deletion are unindexed | Condemns them again |
| Some packs deleted | Leftovers are unindexed | Condemns them again |
| Packs deleted, list not updated | Condemned ids no longer exist | Drops ids absent from storage and index |
| Repack, before its index | Extra unindexed packs | Condemns them |
| Repack, after its index | Blobs in two places | Plan prefers packs made only of duplicates. restic needed `027cc6473` so interrupted repacks were not wasted |
| Before condemnation is durable | Nothing condemned | Replanned |
| After condemnation | Packs live, list durable | Normal state between runs |

**Deletes need explicit syncs.** `LocalBackend::remove` in hodd, restic's local `Remove` and rest-server's `deleteBlob` do not sync the directory after deleting [V+P].

## 6. Retention

### What to keep

- Only snapshots tagged `hodd` are candidates; all others are always roots.
- Mandatory keep-within, at least one keep-last, and last, daily, weekly, monthly and yearly counts.
- restic's extra rule: the oldest snapshot in a group is kept while a count is unfilled (`ApplyPolicy`) [V+P].
- Never empty a group. restic added this after a mistyped `--keep-tags` deleted everything (issue 4568) [V].
- Group by host, paths and a stable authenticated principal id, with one canonical form for the path set. Otherwise a client can put snapshots in another host's group.

### The attack that matters

Counts use client timestamps today, so a compromised client can:

- **Backdate.** Upload one snapshot stamped at the end of each past month. Each replaces the good one for its month. Good snapshots outside the window that only a count kept are lost **in a single run** [I].
- **Postdate.** `ApplyPolicy` excludes future snapshots only when choosing the window's anchor. They still use count slots [V+P]. Twelve future months use all twelve monthly slots.

### Use receive time

The server stamps each snapshot at publication, and buckets and the window use only that receipt. All forgeries then fall in the buckets of the day they arrived.

- Anchor the window at the group's newest *eligible receipt*, not at the current time. A host that stops backing up then keeps its history. Report such stale groups.
- What remains: an attacker owns new buckets from the moment of compromise. The policy limits how fast new buckets push out old history. It does **not** promise a minimum duration such as a year.
- Receipts never change, including on retry and undo.
- Check the clock when *assigning receipts* and before expiring trash. Use an increasing publication sequence as well. Refuse if the clock went backwards or jumped far ahead.

**Existing repositories.** rest-server's `saveBlob` sets no file times, so a file's mtime is roughly when its content was written, not when it was published [V+P]. Copying a repository can collapse all mtimes into one day, and counts would then remove most history. So:

- Seeding from mtime is an explicit operator import with a comparison report and approval.
- Snapshots without a trustworthy receipt are kept and left out of the counts. There is no automatic fallback to mtime.

### Trash

Forgetting moves a snapshot to hodd's state directory, where it stays a root for a grace period (suggest 14 days). In order:

1. Copy the bytes, verify the id, and sync the file and its directory.
2. Durably record the root, receipt and expiry.
3. Remove the original and sync `snapshots/`.

A missing trash directory or inventory stops all deletion. Undo and expiry are serialised with maintenance. Undo keeps the original receipt and adds an operator hold; otherwise the next run would forget the snapshot again.

### Further hardening

1. **Brakes.** Stop for confirmation on per-group and total counts, amount of history lost, bytes, and cumulative removals since the last approval. The cumulative limit catches many small runs. An approval applies to one specific plan.
2. **Set suspicious snapshots aside.** If client time is after receive time, or more than a day before it, keep the snapshot, leave it out of the counts and warn. hodd sets `time` when the backup starts, so some lag is normal.
3. **Prefer complete backups.** Partial snapshots can displace complete ones today. A client's own summary cannot prove completeness; hodd's journal, as used in `select_parent`, is the better model.
4. Optionally keep the first snapshot of each bucket as well as the last. A good early one then survives a compromise later in the month.

### Details that bit others

- Weekly buckets need ISO year and week. rustic used the calendar year until #722 [V].
- Compare every enclosing unit. rustic's minutely rule ignored the hour until #633 [V].
- State the bucket time zone. hodd writes UTC; I suggest the NAS zone, shown in the output.
- Oversized durations crashed restic until pull 22163 [V]. hodd caps the components of the keep-within *duration* at 65,535. Its *counts* are `u32` and have no such cap [V+P].
- Month subtraction differs between Go (rolls over) and jiff (clamps) [I].
- A failed snapshot deletion must be an error. restic returned success until issue 5233 [V].

## 7. Invariants and verification

### Invariants

1. Every published snapshot is fully readable from packs in the live index, at every instant and after any crash.
2. No index file names a pack that prune has deleted.
3. A pack is deleted only if it was condemned earlier, its barrier passed, and *this process* has shown it is not needed.
4. An incomplete listing, or an unreadable index, snapshot or tree, stops all deletion.
5. Maintenance removes only index files it has read itself.
6. Marks in repository files have no authority. `packs_to_delete`, `packs_to_recover` and `supersedes` are ignored when deciding.
7. A blob is identified by type and id together (rustic_core#730 shows what happens otherwise).
8. No permission to delete survives the process that earned it.

Invariants 1 and 2 hold against hostile key holders only with an admitter. A client can always publish a broken snapshot of its own data.

### Before deleting anything

| Check | Why |
|---|---|
| Listings are complete | rustic_core#682: an unreadable `snapshots/` listed as empty, and prune marked every pack. restic issue 4612 was similar with rclone. `RepoLayout::list` is strict, but **a missing directory lists as empty** [V]. A missing `snapshots/`, or no snapshots while packs exist, must stop the run |
| Listings match the server's publication records up to the cutoff | Defence in depth. It catches a listing that is partial but not empty |
| Every snapshot was read | `get_all_snapshots` succeeds with unreadable files set aside. Require `is_complete()` |
| All used blobs are indexed | restic `3ba19869b`: an approximate count could let missing data pass |
| Kept and repacked packs exist at the right size | Both tools stop on this. A missing pack with no used blobs is only dropped from the index |
| Overlapping survivors are read and hashed | Section 4 |
| Each repacked blob matches its id | restic `7042bafea`. rustic_core#676: rustic copies a wrong blob and deletes the source |
| Every planned blob was repacked | restic `d0590b784`, added after "a few cases in which a single blob went missing" |
| New packs and indexes are read back | Local, so cheap |
| Final check from real locations: every used blob is in the new index, in an existing pack that is not being deleted | Must not reuse the planner's own counts |

restic and rustic both choose which duplicate to keep from the index alone [V+P]. A client with the key could therefore get the only good copy deleted, even through an append-only server [I].

When index files disagree about a pack, trust the pack's decoded and verified header.

### Damaged data and hostile garbage

- **Missing or damaged, and needed:** stop, name the affected snapshots, delete nothing.
- **Help it heal:** put bad packs on the do-not-reuse list. Clients that still have the source data will upload it again.
- **Partly damaged:** copy out the intact blobs and keep the source pack.
- **Unreadable index or snapshot uploaded by a client:** maintenance rightly refuses to continue. Provide an operator command that quarantines a named file, using receipts to show who uploaded it.

### Dry run

- Run the same planner and stop before the first write. Take no lock and change no state.
- Apply retention first. Today's preview shows prune with all snapshots still present, as the docs say.
- Report snapshots with reasons; packs and bytes to condemn, delete, repack and spare; what blocks the barrier; and disk space needed.
- `--apply` plans again. If a brake needed approval, the approval is valid only for the plan it was given for.

## 8. Repacking and scale

### Heuristics

| Topic | restic tip | rustic | hodd |
|---|---|---|---|
| Unused allowed | 5% | 5% | 5%, as `p / (100 - p) * used`; reject 100 |
| Repack per run | Unlimited | 10% of repository | Limit by bytes, time and free space |
| Order | Trees and small packs first, then most wasteful | Trees first, then most wasteful | Same as restic |
| Tree packs | Always, if partly unused | Same | Same; keeps the walk fast |
| Small packs | Below 80% of the larger of 4 MiB and the 3rd percentile, and only with 10 or more | Size tolerance around a growing target | Fixed fraction of the target, 10 or more, only if merging yields a full pack |
| Uncompressed | Trees always, data on request | On request | Same as restic |

- hodd will steadily produce small packs: each run ends with a partial tree pack and a partial data pack, and packs older than 5 minutes are flushed at the next blob. Merging matters more here than for restic.
- restic's `max-unused` ignored duplicates until pull 5212, and `--max-repack-size=0` was ignored until pull 3591 [V]. Test both.
- Replace index files only when they change or several small ones can merge. rustic rewrote every index on every run until #687 [V].
- **Copy ciphertext, but verify first.** Decrypt, decompress and hash each blob, then write the original encrypted bytes. This avoids recompression. `RawPacker::add_raw` already accepts encrypted blobs. The new pack gets a new id because its header uses a fresh nonce; still assert that the id is not in the delete set.

### Disk space

- Repacked data exists twice until a later run deletes the old packs. Budget for the batch, a reserve and concurrent backups. Checking free space does not reserve it.
- When space is short, delete unused packs before repacking.
- On a full disk, stop. Recovery must not depend on being able to write a final record.
- Drop restic's `--unsafe-recover-no-free-space` and rustic's `early_delete_index`. Both remove the index before replacing it. A reserve file on the NAS is safer.

### Memory

One entry per *occurrence* in separate sorted arrays: id 32 bytes, pack number 4, stored length 4, plus one bit for used.

| Entries | Base arrays | Hypothetical index with full locations, 56 bytes each |
|---|---|---|
| 10 million | 0.4 GB | 0.56 GB |
| 50 million | 2.0 GB | 2.8 GB |

- These are floors, not budgets. They leave out duplicate lists, tree locations, repeated descriptions, verification state, buffers and sort peaks.
- 56 bytes is the size of `SortedEntry` [V+P, by arithmetic]. hodd's backup index is smaller, because it keeps only 32-byte ids for data blobs. rustic's prune plan needs over 100 bytes per blob [I].
- **Promise no NAS sizing before measuring.**
- Count entries first and allocate once. Read offsets again for repack sources rather than keeping them.
- Do not shorten ids: clients are untrusted.
- If memory proves too tight, split by the first hex digit and spill to disk.

### The walk

- It dominates. One rustic user measured 12:40 of a 14:41 dry run finding used blobs, cut to 0:33 mainly by reading only `type`, `content` and `subtree`, reusing decompressors and keeping pack files open (rustic_core#564) [V as reported].
- Read each distinct tree once. Keep the walk iterative and bounded in memory, because a hostile client can upload very deep or very large trees.
- Handle a directory without a subtree (#587) and an empty node list written as null (restic issue 22092).

## 9. Transition with stock restic and older hodd

**Once `hodd serve` owns a repository, stock restic may read it but not write, forget or prune.** Stock prune cannot see trash roots and would delete their data. Noticing that index files have vanished is useful as a diagnostic, but proves nothing about what else happened.

| Tool | Reading | Backup | Forget or prune |
|---|---|---|---|
| Stock restic, directly on the NAS | Supported | Not supported | **Never** |
| Stock restic through `hodd serve` | Supported; see the lock question below | Refused, no session | Refused |
| Older hodd through `hodd serve` | Safe | Refused, no session | Not applicable |
| Any client through rest-server beside online prune | Safe to read | **Unsafe** | Unsafe |
| rustic | Safe to read | Unsafe; assume no locks | Never |

- Online prune must refuse to run unless `hodd serve` is the only network path to the repository.
- **The restic lock exists for stock readers.** `runRestore` takes its read lock before finding the snapshot. Hold the exclusive lock from just before the first snapshot removal until the last pack deletion, and during any recovery that changes public files. Do expensive work first, so it stays short. Outside that phase, stock restic can start restoring any valid published snapshot.
- **Open question for the server researcher.** "No deletes over the network, including locks" conflicts with stock restic, which creates and deletes lock files. Decide whether stock restores over the network must work with locks, or only with `--no-lock`.
- **Existing rustic marks:** refuse such repositories, or treat marked packs as unindexed recovery candidates. There are no deployments, so refusing is simplest.
- **Local repositories** (`RepoTarget::Local`) bypass the server. Use a shared file lock for backups and an exclusive one for maintenance. That means no online prune there.

## 10. What prune needs from `hodd serve`

1. Open, renew and close sessions, returning the epoch and the do-not-reuse list.
2. A session check atomic with publication, for every publisher including the admitter.
3. Exclusive creation of packs, with ownership recorded per session.
4. Objects hidden until durable.
5. Durable epoch, condemned list, receipts, publication sequence and recorded results. Sessions stay in memory.
6. A distinct, permanent error for a fenced session. 409 and 410 already count as permanent in `permanent_status` [V+P].
7. No deletes of repository data over the network. Locks are the open question in section 9.
8. A local control socket for maintenance: condemn, request a barrier, take the inventory cutoff, read receipts, list sessions, undo and quarantine.
9. The startup rule: no write sessions while maintenance holds its lock.
10. A separate way to tell that the server is running. Offline maintenance must refuse when the server is alive but the socket does not answer.
11. Metrics: oldest session, barrier blockers, last completed prune.

The server itself needs no password. The admitter and maintenance do.

## 11. The format boundary

**Independent of restic's format, so it should survive a new one:** retention, sessions, epochs, condemned list, trash, planner, barrier, run order, preview.

**Format-specific:** index files, pack headers, references from trees, copying blobs, the restic lock.

Split the core into three parts. Pack summaries alone cannot prove coverage, because identical counts can hide different overlaps.

| Part | Input | Output |
|---|---|---|
| Planner | Pack summaries | Proposals; heuristics only |
| Validator | Real blob locations and verified survivors | A validated deletion set, or a refusal |
| Executor | Only a validated set | Ordered, synced changes |

| Existing API | Helps or hinders |
|---|---|
| `stream_all::<IndexFile>` | Helps. Index ids with contents, bounded memory, strict errors |
| `RepoLayout::list` | Helps, except that a missing directory lists as empty |
| `extend_marked`, `get_marked_trees` | Helps. This is the behaviour condemned packs need. They sit in the ordinary `packs` list, so `GlobalIndex::load` must split entries by the server's pack list *before* filling either collector |
| `Packer`, `SharedIndexer`, `Cancel` | Mostly reusable; repacking needs a path for blobs that are already encrypted |
| Reads that check ids, `read_first` | Helps. Survivor checks must bypass the cache and name a specific copy |
| `GlobalIndex` | Hinders. Data blobs keep only ids, so prune needs its own catalogue |
| `WriteBackend::remove` | Hinders. Not durable, fails if the file is gone, one at a time |
| `FileType` | Lacks the restic lock type |
| Pack headers | Encoder only; needs a decoder |
| `SnapshotFile` equality | Hinders. See L1 |

## 12. Tests

1. **Model test, first.** A small in-memory model that explores interleavings of two backups, maintenance, server restarts, crashes and power loss. It must separate *visible* from *durable* files, and *claimed* from *readable* locations. Expected results must not come from the real planner. Include:
   - an unused duplicate that becomes used during deletion;
   - an unindexed pack with the only good copy;
   - an index visible before its sync;
   - a server restart between barrier and walk, and with rolled-back state;
   - spare, reuse, then condemn again;
   - undo racing trash expiry;
   - an old retry after the object was retired;
   - a listing that is partial but not empty;
   - an unsynced index removal, then another run, then power loss;
   - a clock jump between runs;
   - a stock reader crossing an index replacement.
2. **Crash after every operation.** A recording backend logs each write, delete and sync. For every prefix, rebuild the repository, check it, run maintenance and check again. Also drop operations no sync covers. `ScriptedBackend` and `verify/storage.rs` are good starting points.
3. **Kill tests** on the real process at named points.
4. **Concurrent backup.** Pause a real backup after index load, after reuse, before index upload and before snapshot upload, and run full maintenance meanwhile. Expect a restorable snapshot or a refusal.
5. **Independent checker.** After each scenario, `restic check --read-data` and a restore of every kept snapshot, including *between* condemnation and deletion.
6. **Hostile client.** False duplicates, false contents for another pack, delete marks, backdated and postdated snapshots, garbage files, deep trees, sessions never closed.
7. **Retention.** Compare with `restic forget --dry-run --json` over generated histories with equal receive and client times. Add ISO week, DST and month-end cases.
8. **Upstream regressions.**
   - rustic: #1946, #657, #659, #662, #676, #682, #687, #697, #730, and `test_prune_marks_unindexed_packs_beside_a_single_small_index`.
   - restic: 4568, 4612, 5212.
   - restic, suggested by the partner: 1115 (index naming absent blobs), 2068 (load errors not propagated), 2674, 21820 (split pack descriptions).
9. **Scale.** Synthetic catalogues with 10 and 50 million entries, recording peak memory and time.

## 13. Order of work and ownership

**Settle first**

1. The protocol in section 4, with the model test.
2. Whether the admitter is built, and whether stock restores over the network use locks.
3. The session wire format and control socket, with the server researcher.
4. Receipt, publication sequence and trash formats.
5. Backend changes: durable batch delete, and deleting a missing file succeeds.
6. Catalogue, planner, validator and executor types.

**Then in parallel, with no shared files**

| Work | Files |
|---|---|
| Retention | `crates/hodd/src/retention.rs` (new) |
| Trash and receipts | `crates/hodd/src/trash.rs` (new) |
| Planner | `crates/hodd-repo/src/maintenance/plan.rs` (new) |
| Validator and survivor checks | `maintenance/validate.rs` (new) |
| Catalogue and index rewrite | `maintenance/catalogue.rs` (new) |
| Walk | `maintenance/reach.rs` (new) |
| Header decoder | `repofile/packfile.rs` |
| Repack | `maintenance/repack.rs` (new), `blob/packer.rs` |
| Server and admitter | `hodd serve` files, server researcher |
| Client sessions | `rest.rs`, `supervisor.rs`, `worker.rs`, `protocol.rs`, `index.rs` |
| Test harness | New test files |

Last, by one owner: the executor and run order, `maintenance.rs`, systemd units and docs. `check` should land before prune, which needs its verification code and shares the header decoder.

**Session owner in the client:** the supervisor opens the session just before starting the worker, renews it, passes the token in the job, and closes it after the worker is gone.

**Rollout:** offline mode first, with the same code and the server stopped. Then online condemnation with deletion disabled, comparing plans. Then deletion.

### Decisions for the owner

- Build the admitter now, or accept weaker guarantees against compromised clients at first?
- Trash grace period; I suggest 14 days.
- Should partial snapshots stop displacing complete ones?
- Should the server manage snapshot lineage, instead of grouping by host and paths?
- NAS memory available for maintenance, and expected blob count.
- Will several hosts ever share a repository?

## 14. Partner check

**Session:** `01a2a974-6c07-71d1-b8a1-26efc441d0dd` (codex, gpt-6.3-astra, `write-l4`). Three exchanges. The partner reported no edits, builds or tests, and the git tree was clean afterwards.

**Outcome:** consensus. Nothing remains disputed.

### Confirmed by the partner from source

- rest-server lets append-only clients delete locks, and sets no file times.
- `ApplyPolicy` lets future snapshots use count slots, and has the oldest-snapshot rule.
- restic and rustic choose surviving duplicates from the index alone.
- No directory sync after deletion in hodd, restic local or rest-server.
- hodd deduplicates only against its starting index and its own run. Stopping the server does not stop a backup. The 5-minute age is checked only during work.
- rustic loads the index before snapshots. restic deletes unindexed packs before repacking.
- `SnapshotFile` equality compares only time.
- REST defaults of 6 attempts and 600 s, which a budget can shorten; 409 and 410 are permanent.
- `SortedEntry` is 56 bytes by arithmetic.
- The rustic defects in L8 and L9.

### Confirmed design choices

Server sessions over the alternatives; condemned packs kept in the live index; one outstanding batch; survivor verification; receive-time retention with trash; the admitter; the lock span; fencing at server start; no stock writers or prune; no replayed deletions.

### Changed in my draft

| Draft | Now | Why |
|---|---|---|
| Verify survivors of *used* blobs | Verify every overlapping blob | An unused blob can become used through a corrupt copy while its good copy is being deleted |
| Trash first, then walk | Compute, walk, validate, then trash | "Stop and delete nothing" was false otherwise |
| Indexes listed before snapshots, with one retry | Snapshots first | Removes the race and the retry rule |
| New batch planned while one is blocked | One batch at a time | Epochs and survivors become ambiguous |
| Maintenance lease | Kernel lock for the process lifetime | A lease can expire while deletion continues |
| Durable sessions and an incarnation id | Sessions in memory, all fenced at start, start waits for maintenance | A server restarted with old state could offer a pack being deleted |
| Unindexed packs only condemned | Decoded as recovery candidates, with separate repair | They may hold the only good copy |
| "Sync after removals" | Sync before pack deletion even when this run removed nothing | The two-failure sequence in section 4 |
| New objects visible at rename | Hidden until synced | Another backup could depend on an index lost at power failure |
| Any session may index any pack | Only packs it created | Stops late or false claims about condemned packs |
| Repeat uploads succeed | Return the recorded result without publishing | A retry could restore a forgotten snapshot |
| False indexes only detected later | Admitter recommended | The server cannot read indexes |
| Restic lock "only during step 8", though the text took it before the walk | From first public removal to last pack deletion | The draft contradicted itself, and snapshot removal also affects readers |
| Stock prune allowed with the server stopped | Never | It cannot see trash roots |
| Window anchor not specified for receive time | Newest eligible receipt | Using the current time would age out idle hosts |
| "About a year" of protection | A rate limit, no duration promised | Twelve monthly slots do not guarantee a duration |
| Fall back to mtime if a receipt is missing | Keep and exclude from counts | mtime is not publication time |
| Planner decides from summaries | Planner, validator and executor | Summaries cannot prove coverage |
| Memory table read as a budget | Base arrays only | Several structures were left out |
| `hodd`'s parser caps counts at 65,535 | Only duration components | Counts are `u32` |
| restic always cancels after about 22 minutes | It first tries to recover the lock | `refreshStaleLock` |
| L7 covered all uploads | Only `write_bytes` | `write_new` already resolves lost replies |

### Where we disagreed and then agreed

- **A replayable deletion journal.** The partner proposed treating deletion as a recoverable transaction, and I first accepted. I then argued that every interrupted state can be safely re-evaluated from disk, while replay would keep an old decision alive after conditions change. The partner tested restart, crash and rollback cases and agreed to drop it.
- **Checking a snapshot's full contents at commit.** The partner proposed it, then agreed it is unnecessary for prune safety.
- **Publication inventory.** The partner first called its absence a protocol hole. I argued that a directory read must return entries present throughout. We agreed it is defence in depth, and still require it before deletion.

### Not checked by the partner

The issue histories of #1946, #657, #659, #662, #676, #682, #687, #697, #730 and rustic#2009. Those rest on my own reading.

## Lateral findings

**L1. `SnapshotFile` equality compares only `time`** [V+P]. Two different snapshots with the same timestamp are equal, and clients control timestamps. Use ids in all retention code.

**L2. Put DES-013 on hold.** It proposes removing the marked-pack read path as a rustic leftover. The dependency on rustic's on-disk marks can go, but condemned packs need the marked-tree behaviour.

**L3. One bad index file stops every backup.** `GlobalIndex::load` fails if any index is unreadable [V]. That is right for safety, but a faulty or compromised client can disable backups for the whole repository. The admitter prevents it; quarantine repairs it.

**L4. Local deletes are not durable** [V+P]. I found no hodd path that deletes from a store today, so this is harmless now, but it must be fixed before prune.

**L5. Leftover temporary files are never cleaned.** hodd's listing ignores them, and its README says local leftovers are not removed. rest-server can leave `<id>.rest-server-temp<n>` files if killed during an upload. Maintenance should remove old ones, tied to sessions rather than age alone.

**L6. `docs/maintenance.md` understates the retention risk.** It should say that backdated or postdated snapshots can displace history older than the window in one run.

**L7. A stored upload can be reported as failed** [V+P]. For uploads through `write_bytes` in `rest.rs` (packs, indexes and snapshots), a retry of something the server already stored gets 403 and surfaces as an error. `write_new` already handles this by reading back.

**L8. Possible data loss in rustic, traced in source but not reproduced** [V+P]. `PackInfo::from_pack` counts used blobs in a `u16`. A pack with exactly 65,536 used blobs wraps to zero in a build without overflow checks. `decide_unmarked_pack` then returns `MarkDelete` with no size check, and a later prune can delete the pack. hodd's packs stop at 10,000 blobs (`PACK_BLOB_LIMIT`), so only packs from other tools are affected. Use wide counters in hodd. Worth reporting upstream after a reproduction.

**L9. rustic divides by zero for a `max-unused` of 100%** [V+P, at the core API]. restic rejects 100.

**L10. rustic loads the index before listing snapshots** [V+P]. A backup finishing in between makes prune fail with a missing-blob error [I]. That fails safe, but frequent backups would make it common.

**L11. DEF-061 grows in importance.** `last_success` can name a pruned snapshot. Server receipts could answer the freshness question instead.

**L12. restic removes unindexed packs before it repacks** [V+P, `PrunePlan.Execute`]. If an index was lost, those packs may be the only copy of its data. restic is protected only when a used blob shows as missing first.

**L13. A forged snapshot can become a backup's parent.** `Supervisor::select_parent` picks a parent by a good *run-id tag*, host and paths, then newest client time. It does not require the snapshot id recorded in the journal [V]. A client with the key could forge a snapshot carrying a good run's tag. If its file metadata matches, the archiver may reuse the forged content references without reading the source [I]. Bind the parent to the exact committed snapshot id. This is a backup-correctness item, separate from prune.
