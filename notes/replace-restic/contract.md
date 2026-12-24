# Contract between backups and maintenance

This is the one contract that `hodd serve` and `hodd maintenance` are built against. It settles the
contradictions between `research-prune.md` and `research-server.md`. Where they differ from this
document, this document wins; section 11 lists what is superseded.

**Marks.** [V]: I read it in source. [V+P]: the codex partner also confirmed it in source.
[I]: inferred. The server and the maintenance protocol do not exist yet, so every guarantee,
interleaving and crash table below is [I]. Nothing was built or run.

## 1. The decision in short

1. **Backups never wait for a maintenance run to end, and maintenance never needs the server to be
   idle.** There are no phases.
2. **The server is the only process that changes a served repository.** Maintenance reads packs from
   disk, holds the password, and asks the server to act over a local admin socket.
3. **Condemn, barrier, retire, purge.** A pack is first condemned: new backups may not reuse it. When
   every backup that was open at that moment has ended or been cut off, a run that has proved the pack
   unnecessary moves it to the trash. A later run proves it again and deletes it.
4. **Authority to delete lives in memory only.** It ends with the maintenance slot or the server.
   Nothing on disk ever says "finish this deletion".
5. **Sessions live in memory only.** A server start ends all of them. This replaces epochs, generations,
   durable admissions and the start-up lock handshake.
6. **One small state document per repository** holds everything durable.

| Word | Meaning |
|---|---|
| Session | One backup's permission to write, from before it loads the index until after its snapshot |
| Fence | End a session for good. Its later writes are refused |
| Batch | The packs condemned together. At most one is outstanding |
| Barrier set | The sessions that were open when the batch was condemned |
| Excluded pack | A pack new sessions must not reuse: condemned, retiring or damaged |
| Retire | Move from the repository to the trash |
| Purge | Delete from the trash |
| Slot | The exclusive right to run maintenance or an operator command |

Four properties of a pack are separate, and most mistakes come from mixing them up: whether it has a
**live name**, whether its bytes are **readable**, whether a live index **covers** it, and whether a new
backup may **reuse** it. A pack can be live, readable, covered and still excluded from reuse.

## 2. Guarantees

For a repository that starts out valid, whose writers are honest and whose disk keeps what it has synced:

- **G1.** Every published snapshot is fully restorable from live packs through live indexes, at every
  instant and after any crash.
- **G2.** No live index names a pack that maintenance has removed.
- **G3.** An acknowledged upload is durable. Only an authorised retirement or purge, or a rollback of the
  whole store, removes it.
- **G4.** Maintenance never closes the door to backups. It ends a session only if that session is in the
  barrier set and has either lapsed or passed the age cap. Short waits on single state changes remain.
  `adopt` and setting aside an index are rare operator actions that do end sessions.
- **G5.** Data is retired, and later purged, only on evidence gathered in the same run. For every blob the
  operation takes away that a live index still lists afterwards, at least one copy that stays has been read
  and hashed in that run, whether or not a snapshot uses the blob now.
- **G6.** A forgotten snapshot protects its data, and can be brought back, until its grace time ends.
- **G7.** A reader with an old listing can still read a retired object by id until the grace time, counted
  from retirement, ends.
- **G8.** Lost or doubtful coordination state stops destruction, not backups. An unresolved publication or
  failing storage also stops publishing (section 5.4).

**What is not guaranteed**

- Without an admitter (sections 7 and 9), a key holder can publish a false index. Maintenance still does
  not destroy existing good data because of it. But an honest host that resumes after a compromise may
  skip uploading data that a false entry claims to have. Before trusting such a repository again, run a
  full data verification, which marks bad packs as excluded, or start a new repository.
- The same warning applies after losing the state document, since the list of damaged packs goes with it.
- hodd's backup checks that a blob is listed, not that it is readable [V+P]. Damage that nobody has found
  yet can make a new snapshot unrestorable. Only regular data verification helps.
- Grace times are wall time on a trusted NAS clock.
- A disk can damage the remaining copy after the check.

## 3. State

### 3.1 Where each piece lives

The repository, its trash and its state document are on the **same filesystem**, with trash and state
beside the restic layout, not inside it.

| Piece | Where | If lost |
|---|---|---|
| Repository files | restic's layout | Data loss. Only filesystem snapshots or a second copy help |
| State document | One file per repository, replaced atomically and durably | The repository becomes **unadopted**: backups go on, every destructive operation is refused until an operator runs `adopt`. Receive times, holds and the damaged list are gone |
| Trash | `trash/snapshots/`, `trash/<batch>/{index,data}/` | Snapshots waiting to expire are lost, and with them G6. Stale readers fail |
| Sessions, leases, barrier set, what each session published | Server memory | By design. Every open backup fails and starts over |
| Slot, passed barriers, validated plans | Memory of the server and of the maintenance process | By design. The next run starts from the disk |
| Catalogue of live names per type | Server memory | Rebuilt at start |
| Diagnostic log | Ordinary log | Only troubleshooting |

The state document contains:

```
adopted            bool
history            never-published | published | unknown
sequence           counter for snapshot publications
snapshots[id]      run id?, principal?, receipt? {time, clock-suspect}, sequence, hold,
                   state: publishing | published | trashed(at) | purging
batch              null, or {id, packs, phase: condemned | retiring}
retired[]          {batch id, completed at?, state: retired | purging}
damaged[]          pack id, reason
clock              last trusted wall time, clock-suspect
```

"One document" is how the first version does it. The binding property is that each change listed in this
contract is one atomic, durable step, made through one owner in the server. Two writers that each read,
change and replace the file would lose each other's updates. The replacement must be durable, directory
sync included, before anything that depends on it happens.

**Rollback unit.** Repository, trash and state are restored together, with the server stopped. Restoring
the state document alone can lose a hold without any visible sign, so it requires `adopt`.

### 3.2 The rule for every durable phase

> A durable phase records what may already have happened. It never grants permission to destroy
> anything.

- `publishing`: the snapshot may have become visible.
- `trashed`: the snapshot's live name may still need removing.
- `retiring`: some of the batch may already have lost its index coverage or its live name.
- `purging`: some of the trash may already be gone.

## 4. Protocol

### 4.1 Server start

1. Take the exclusive lock on the repository and hold it for the life of the process. Offline maintenance
   and backups to a local path take the same lock.
2. Sync every repository directory, build the catalogue, and compare it with the state document.
3. Resolve interrupted snapshot steps (section 5.1). This is the only recovery that runs by itself.
4. Admit sessions. There are none left from before.

### 4.2 Sessions

1. **Open before load.** The client opens a session and gets the excluded packs in the reply. Only then
   does the worker load the index. Choosing the parent earlier is fine, because the worker checks every
   reuse against its own index [V+P].
2. Registering a session and reading the excluded list are one step with respect to condemnation. A
   session is either in the barrier set or has the batch in its list, never neither.
3. The client treats blobs that exist only in excluded packs as absent. It may still read their trees to
   compare with the parent. `extend_marked` and `get_marked_trees` already behave this way [V].
4. The lease is renewed by the supervisor and by each object request. A lapsed session may resume if
   nothing has fenced it. Safety never depends on the lease.
5. A session ends only by: a barrier request that finds it in the barrier set and lapsed or over the age
   cap; its own finish; a server start; an operator command that says so; having been lapsed for a day; or
   being lapsed when the principal's session limit would otherwise refuse a new backup.
6. A run id is never reused for a new attempt. The server accepts at most one snapshot per run id.

Suggested values [I]: lease 15 minutes, renewed every 3; age cap 24 hours, configurable, and above
`max-runtime` (6 hours by default [V]). They affect how soon space is freed, not safety.

### 4.3 Publishing a pack or an index

1. Check the session, then the declared size against the limits.
2. Receive into a server-owned temporary file, hash, compare with the name, sync the file.
3. Take a **permit**: check again that the session is live. This second check is the safety property. The
   first only saves work, and a slow body can outlive its session.
4. Link to the final name without replacing. Sync the directory. Add the name to the catalogue. Record it
   in the session. Release the permit. Answer 200.

Until step 4 is complete the object is neither listed nor readable, so nobody can depend on something a
power loss would remove. Fencing waits for permits already held.

**Maintenance uploads** use the same path. The slot takes the place of the session, both at the start and
at the permit.

**Client rules**, which the server cannot check because it has no key: a backup session indexes only packs
it uploaded itself; an index goes up only after its packs were acknowledged; the snapshot goes up after the
index is finalised. Today's backup follows this order and collects only packs it wrote [V+P]. Session
ownership and exclusive creation are new requirements. Maintenance indexes also cover other packs.

### 4.4 Publishing a snapshot

As above, with the permit held through all of this:

1. Write the record with state `publishing`, the receive time and the next sequence number.
2. Link and sync `snapshots/`.
3. Set the state to `published`. This is the commit.
4. Update the catalogue and the session. Release the permit. Answer 200.

### 4.5 What a backup upload is answered

In this order:

| Situation | Answer |
|---|---|
| Not authorised | 401 or 404 |
| No live session | 409 `session-ended`, always, even for an object that was stored |
| This session already published this object | 200 from session memory. Nothing is read, hashed or published |
| The same object is being uploaded by this session right now | Wait for that upload and give its answer |
| The name exists or is in the trash, from anyone else | 409 `exists` |
| A second snapshot in the session or run | 409 `already-committed` |
| Body does not match its name | 400 with a typed integrity reason |
| No space, over quota | 507 |

A 200 speaks about the original upload. It does not promise that the object is still live: an index may
have been replaced since. That is why a late retry can never bring anything back.

### 4.6 Condemning

Allowed only when no batch is outstanding. In one step, with session opening held for that moment: store
the batch, record the open sessions as its barrier set, then acknowledge. Condemning changes neither live
names nor coverage.

The batch may include unindexed packs, and packs that are missing but still named by an index. An unindexed
pack may belong to a running backup that has not uploaded its index yet, for any length of time: the
5-minute threshold is checked when the indexer has work, not by a timer [V+P]. The barrier covers this; an
age limit would not.

### 4.7 The barrier

Asked for within the slot, for the current batch. It fences sessions in the barrier set that are lapsed or
over the age cap, then answers `passed` or names the sessions that block it. It never passes while a
publication is unresolved. After a server start the set is empty, which is correct. A passed barrier is
valid for that batch in that slot only.

### 4.8 One maintenance run

1. Take the slot.
2. If a batch is outstanding, ask for the barrier.
3. Ask for a **fresh inventory** (catalogue and state). It must be taken after the barrier answered: a
   session in the barrier set may have published a snapshot just before it ended. Then list from disk, in
   this order: snapshots and their trash, indexes, packs, and the trash of every batch that is outstanding
   or due for purging. Every name in the inventory must be on disk.
4. Compute retention without changing anything. Walk every root: published snapshots, trashed ones, those
   about to be forgotten, and snapshot files without a record.
5. Validate. Any unreadable root, index or tree, or a used blob without coverage, forbids retiring,
   forgetting and purging in this run. An interrupted batch may still be repaired by adding verified data
   (4.10). A later run, with a successful walk, may destroy again.
6. If the barrier passed: retire what can be proved unnecessary (4.9), or resolve an interrupted batch
   (4.10).
7. Apply forget decisions (4.11).
8. Purge what has expired (4.12).
9. If no batch is outstanding: ask for the inventory again, plan, repack, publish the new packs and
   indexes, read them back, and condemn the old packs.
10. Release the slot.

If the barrier is blocked, steps 7 and 8 still run and no new batch is made.

One walk per run is enough. Once the barrier has passed, a snapshot that arrives after the inventory comes
from a session that was told not to use the batch.

**Names on disk that the inventory lacks.** They are never evidence that data is safe. Something the
server is publishing right now is covered by the session rules; ask the server again to confirm that this
is what it is. Any other snapshot file without a record is a root. Any other difference stops destruction.

### 4.9 Retiring

**Proof, by maintenance:**

- Every blob a root uses remains covered after the operation, at a location that exists.
- For every blob `(type, id)` in the packs to retire that a live index will **still list after the whole
  operation**: read at least one of the copies that stay directly, and hash it. Used or not. Two packs that
  both leave do not vouch for each other. An unused blob whose every copy leaves needs no check. Take the pack's blobs from its header, or from the
  index entries if the pack is missing.
- If a check fails, spare the pack and record the bad copy as damaged. Repeat until the set is stable. This
  gives the **final set**.
- Replacement indexes keep **every** entry of every pack outside the final set, including spared packs of
  the batch and entries nobody uses now. A pack loses coverage only by being in a final set whose barrier
  has passed. A damaged or missing pack is no exception.
- Replacement indexes are published and read back before the command below.

**Command, executed by the server in fixed order.** It requires the slot, a barrier passed in this slot,
and packs that are in the *current* batch:

1. If the batch is `condemned`: shrink it to the final set and set it to `retiring`. The others are spared
   and may be reused by sessions that open later. If it is already `retiring`, nothing is dropped here; a
   pack then leaves only through `release` (4.10).
2. Create and sync the trash directories, including their parents.
3. Old indexes: link into the trash, sync, unlink. Sync `index/` and `snapshots/`, even if nothing was
   removed from them in this run.
4. Packs: link into the trash, sync, unlink, sync the shard. For a pack established as missing (4.10) there
   is no file to move; for one already in the trash, settle the names that exist. A file that disappears
   unexpectedly stops the command.
5. If every pack of the batch is resolved (4.10), clear the batch and add it to `retired` with the
   completion time, in one step.

The slot does not block uploads. Locks are held only around single catalogue and state changes, not for
the length of the command.

### 4.10 An interrupted retirement

The batch is still outstanding, its packs are still excluded, and no new batch can start. A batch never
grows, and its phase never returns to `condemned`. Each pack is judged by what is there now. Absence counts
only if complete listings show it, never because a lookup failed.

| Live name | Trash copy | Live coverage | Meaning |
|---|---|---|---|
| Yes | Any | Yes | Kept, once verified and released |
| Yes | Any | No | Unresolved: cover it, or retire it again |
| No | Yes | No | Retired |
| No | Yes | Yes | Broken: return it, or stop |
| No | No | Yes | Missing, report it. Its entries may be withdrawn through 4.9 if every blob the roots use stays covered elsewhere and the shared blobs were verified there. Otherwise stop |
| No | No | No | Missing, report it. Resolved if the walk succeeds |

- **Retire it again**: only after a fresh barrier and a fresh proof. A pack that already has both names is
  no error.
- **Keep it**: if it has no live name, `return_packs` links the trash file into its live shard without
  replacing, syncs the shard and any directories it created, and updates the catalogue before it answers.
  The trash name stays until the live name is durable. Verify the whole file, its header and its blobs. If
  no verified live index covers it, publish a **new** index built from the header; if an earlier attempt
  left a suitable one, use that. Read the index back. Then ask the server to `release` the pack, naming the
  index. The server checks that both are live now and that the pack is still in the batch.
- **Damaged in part**: copy the good blobs into a new pack and publish it. The damaged pack is never
  released for reuse. It may stay in the trash once nothing live refers to it.
- Releasing is one step with respect to session opening. From then on the pack is ordinary, and retiring it
  needs a new condemnation.
- Adding verified data needs the slot, but no successful walk. Otherwise the damage that calls for the
  repair would also forbid it. For this, maintenance uses its own full view of the packs, not the filtered
  index a backup sees.
- The batch completes when every pack is kept and released, retired, or resolved as missing.

`return_packs` also works for a batch that is retired or purging, for example after a wrong retirement or
when a purge check fails. First make sure no live index names the pack, or mark it as damaged until it has
been verified. Old index files are never put back: they may name packs that have since been purged, or carry
entries that were corrected later.

A trash file is identified by batch, type and id, since the same pack can be in the trash of two batches. A
trash name is redundant only when the live name is durable. Clean-up removes that batch's trash name and
never a live name.

### 4.11 Forget, undo, hold

- **Forget**: link into `trash/snapshots/`, sync, set `trashed` with the time, unlink, sync `snapshots/`.
- **Undo**: link back, sync, set `published` and the hold in one step, unlink the trash name, sync. The
  receipt does not change.
- **Hold**: neither forgotten nor purged until released. It can also be set on a snapshot in the trash.
- Forgetting needs no barrier. A backup whose parent is forgotten uses blobs that still exist.

### 4.12 Purge

- **Snapshots**: grace expired, not held, clock trusted, and this run's validation succeeded. Set `purging`,
  unlink, sync, drop the record. The packs only it used may be condemned by a later run.
- **Retired batches**: grace expired, clock trusted, this run's walk succeeded, and the blob check of 4.9
  repeated against what is live now. The blobs come from the headers of the packs still in this batch's
  trash. Then set `purging`, unlink the entries of this batch only, sync, drop the batch.
- If a check fails, keep the batch, mark the bad copy, and report. That does not stop other batches or a
  new condemnation.
- After a crash during a purge, what is left is proved again before anything more is deleted. A `purging`
  snapshot still on disk is still a root.

### 4.13 Reads

- Listings come from the catalogue, captured at one moment. A directory scan could miss both an old index
  and its replacement.
- GET, HEAD and ranges fall back to the trash when the name is not live. Listings never show trash.
- Looking up a name and opening the file must fit together: the pack may be retired in between. Open while
  the name cannot change, or look it up again when the file is gone. An I/O error on a name that is still
  live stays an error.
- Reads need no session. There are no read pins, no locks and no reload logic in the client. After the
  grace time the reader gets a clean error and must list again.
- Maintenance never counts trash as coverage.

### 4.14 The slot

`begin` takes the slot for that connection, and the commands that follow run inside it. One slot at a time,
for maintenance and for every operator command that changes something. It belongs to the operation inside
the server, not to the socket: if the client disconnects, the slot is released only when the accepted
command has ended.

A new slot inherits nothing. The client must discard lists, barriers and proofs from an earlier one. The
server cannot see where a plan came from; it enforces the slot, the barrier and the current batch.

### 4.15 Clock

- Receive time is the wall time at publication. The sequence number gives the order.
- If the clock goes backwards, or is implausibly far ahead of the last trusted time, set `clock-suspect` for
  the repository. The last trusted time then stops advancing, so a restart cannot hide the jump. Forget and
  purge refuse until an operator confirms, which sets a new trusted time.
- Receipts issued meanwhile are marked, kept, not counted by retention and never used as its anchor.
  Confirming the clock does not make them trusted. A receipt later than now is treated the same way.
- A batch retired, or a snapshot forgotten, before the clock is trusted again starts its grace time at the
  confirmation.

## 5. Crashes and races

### 5.1 Snapshot steps

| Found at start | Action |
|---|---|
| `publishing`, file present | Verify its id, sync, set `published` |
| `publishing`, file surely absent | Remove the record |
| `published`, both names | Remove the trash name |
| `trashed`, both names | Remove the live name |
| `purging`, file still there | Keep it as a root. A later run decides again |
| `purging`, no file | Drop the record |
| `published` or `trashed`, and the only file is in the other place | Keep the file, alarm, no destruction |
| `published` or `trashed`, no file | Alarm, no destruction |
| File without a record | Keep it, never count it, protect its data, alarm |

An error while looking is never "absent".

### 5.2 Pack and index steps

| Crash point | On disk | Next run |
|---|---|---|
| During an upload | A temporary file, or an unacknowledged object | Temporaries are removed at start. A complete file is an ordinary unindexed pack or live index |
| Repack, before its index | Extra unindexed packs | May be condemned |
| Repack, after its index | Blobs in two packs | Planned again |
| Before the condemnation is stored | Nothing | Planned again |
| After it is stored | Packs live, list durable | Normal state between runs |
| Replacement indexes published, nothing removed | Double coverage | Planned again |
| Some old indexes removed | Replacements cover every kept pack | 4.10 |
| All old indexes removed, some packs moved | Packs unindexed or in the trash | 4.10 |
| All packs moved, batch not yet closed | All in the trash | 4.10, the batch completes. Grace starts then |
| Pack returned, before its index | Live, not covered, excluded | 4.10 |
| Pack returned and indexed, before release | Live, covered, excluded | 4.10 |
| During a purge | Part of the trash gone | 4.12 |

### 5.3 Races

| Race | Outcome |
|---|---|
| A backup loaded the index, then P is condemned, and the backup reuses P | It is in the barrier set. The walk sees its snapshot. P goes only if its data stays available elsewhere |
| The same, but the client sleeps for 10 hours | Lapsed. The next barrier fences it and its next write gets 409 |
| The client sleeps and no barrier needed it | It resumes, unless it has been reclaimed after a day |
| An upload passes the first check, then its session is fenced | The second check refuses it, or it finished before the barrier passed |
| A pack is uploaded, condemned as unindexed, then indexed by its session | The session is in the barrier set. The later inventory has the index |
| A backup opens during condemnation | Either in the barrier set or it has the list |
| A barrier-set session commits just before the barrier passes | The inventory is taken afterwards and has the snapshot |
| A new backup reuses X from Q while P, which also has X, is retired | A staying copy of X was read in that run. The replacement index keeps X in Q even if nobody used it |
| The staying copy goes bad between retirement and purge | The purge check fails and P stays in the trash |
| A backup lists the indexes, then one is replaced | It reads the old one from the trash. The retired packs it names are on the session's list |
| Maintenance dies during a command | The server finishes that command, then frees the slot |
| The server dies during a command | Nobody continues. New sessions start with the batch excluded |
| A late retry after the snapshot was forgotten | 200 from memory or 409. Nothing is published |
| The repository is rolled back while a client was running | The server was stopped, so its session is gone |
| A pack is released, then an old plan asks to retire it | Refused. It is not in the current batch |
| Undo, hold, adopt or repair during maintenance | They wait for the slot |

### 5.4 Storage errors on a running server

A failure before anything durable was written or linked only fails that upload.

Once a `publishing` record or a link may exist, the outcome must be settled. If the server can do that at
once, for example by removing the record after a failed link, it does. If it cannot, or if it does not know
whether the state document was replaced, it stops all publishing, barriers and destruction for that
repository until the steps of 4.1 have run again. Reading goes on.

Reserve real space for the state document. Maintenance is admitted below the free-space floor that refuses
backups, and its repacking must budget for the trash.

## 6. Interfaces

### 6.1 Sessions, over HTTP

| Request | Reply |
|---|---|
| `POST /.hodd/v1/repos/<r>/sessions` `{run_id, max_runtime_secs}` | `{session, lease_secs, excluded_packs}` |
| `POST .../sessions/<s>/renew` | `ok` or 409 `session-ended` with the reason |
| `POST .../sessions/<s>/finish` | `{snapshot or null}`, after uploads in progress have ended |
| `GET .../runs/<run_id>` | see below |

Object requests carry the session in a header. `excluded_packs` may be large; it can be a separate
download as long as its content is fixed at opening.

| Run answer | Meaning |
|---|---|
| `committed` | The snapshot id, its receive time if known, and whether it is live or in the trash |
| `open` | A session or an unresolved upload can still commit |
| `absent` | No snapshot of this run is in the repository, and nothing is under way |
| `unknown` | The repository is unadopted |

`absent` describes the present. It is also the answer after a rollback or a purge, and that is what the
client needs to know. `committed` says nothing about the rest of the backup run, such as the artifact check.

**Client side.** The supervisor opens the session just before it starts the worker, renews it, passes it in
the job, and finishes it once the worker has gone. A 409 already ends the retries in `rest.rs` [V+P], so
the run fails with a clear reason and the next one starts clean. A dry run needs no session.

### 6.2 Admin socket

| Command | Effect |
|---|---|
| `begin` | Takes the slot (4.14) |
| `inventory` | Catalogue and state at one moment. May be repeated |
| `upload` | Packs and indexes, through the code in 4.3 |
| `condemn {packs}` | 4.6 |
| `barrier {batch}` | 4.7 |
| `retire {batch, packs, old_indexes}` | 4.9 |
| `return_packs {batch, packs}`, `release {pack, index}` | 4.10 |
| `mark_damaged {packs, reason}` | Excluded from reuse at once. Existing coverage stays |
| `forget`, `undo`, `hold`, `release_hold` | 4.11 |
| `purge {snapshots or batch}` | 4.12 |
| `adopt` | 6.3 |
| `confirm_clock` | 4.15 |
| `status` | Needs no slot. Sessions, what blocks the barrier, batch, trash, last run |

There is no staging directory. The server writes the bytes it receives, so no other process holds a
writable handle to a published file. Maintenance needs only read access to the repository and its trash.

### 6.3 Starting and adopting a repository

- `hodd` initialises a repository locally on the NAS. It starts adopted, with `history: never-published`.
  Keys and config are never writable over the network.
- "Packs but no snapshots" stops destruction, unless `history` is `never-published`. That value changes to
  `published` in the same step in which the first snapshot becomes `published`, recovery included, and never
  comes back. A `publishing` record that is not settled prevents destruction. A recreated document says
  `unknown`.
- `adopt` is for a repository from elsewhere or one that lost its state. It lets no session open, ends the
  existing ones and waits for held permits before it takes its inventory, and admits sessions again only
  when the new state is in place.
- It requires every snapshot, live or in the trash, to be readable. It records unknown ones without a
  receipt (kept, never counted) and without a run id. Unknown trash gets a fresh grace time. Trustworthy
  records are kept.
- It never recreates a batch, a passed barrier or any permission to delete. Leftovers of an interrupted
  retirement are classified by the table in 4.10. A broken combination is not recorded as retired.
- A document created while unadopted says so, and stays unadopted across restarts and new backups. A valid
  file is not proof of a complete history.

### 6.4 Rules for work outside this contract

| Work | Must respect |
|---|---|
| Retention | Only proposes snapshots to forget |
| Check | Only reads the repository. Marking a pack as damaged is a separate command that needs the slot. A missing pack must be looked up again before it is reported |
| Repair | May add verified packs and indexes at any time with the slot. Withdraws coverage only through a batch |
| Setting aside an unreadable index | Ends all sessions first and sets the repository to unadopted, because it may take coverage from good packs |
| Setting aside an unreadable snapshot | Destruction stays off until it is repaired or the operator explicitly gives it up |
| Backup to a local path | Holds the exclusive lock for the whole run and uses the same store code. No online maintenance there |

## 7. The contradictions named in the assignment

Each decision was argued with the partner until both agreed.

| Subject | Decision | Why the other side lost |
|---|---|---|
| **Waiting backups or not** | Prune: no phases, two steps | The phase machine makes new backups wait for the longest running one. If maintenance's own time runs out first, it gives up and has to try again, possibly every time |
| **Who is refused after a change** | Prune: only the barrier set, and only if a barrier needs it. No epoch number at all | Refusing every older session ends long backups for index rewrites that took nothing from them. It is also mostly redundant in the server's own design, where running backups have drained before anything is applied. The server report is right that a rewrite must not harm older views: the coverage rule in 4.9 does that |
| **Permission to delete** | Prune: dies with the process | A replayed decision rests on old evidence. The disk that caused the crash may also have damaged the copy that was verified before it. Replay then deletes the good one; a new check spares it |
| **Sessions after a restart** | Prune: memory only | Restore a filesystem snapshot and a durable admission comes back with it. The client continues with packs in memory that the restore removed, and publishes a broken snapshot. The cost is that a restart fails running backups; packs already indexed are reused by the next run |
| **Trash** | Server: for everything retired. Prune: check before deleting, now also before purge | Deleting packs directly leaves nothing to recover from if new prune code is wrong. The trash also keeps old readers working. But a grace time is not proof: the remaining copy can rot meanwhile, so the purge repeats the check |
| **Exclusive restic lock** | Server: none | The lock only protected stock readers, and stock restic is now a test-time checker. The trash covers stale reads. `restore`, `check`, `snapshots`, `ls`, `dump`, `find` and `stats` honour `--no-lock` [V+P]. The checker lists packs separately from indexes [V+P], so tests run it while nothing is being retired |
| **Stock prune** | Prune: never on a hodd repository | It takes its roots from `snapshots/` only, so it cannot see trashed ones and deletes their data. It also chooses the copy to keep from index entries without reading it [V+P]. Without deployments, nothing needs a transition period |
| **Admitter** | Not in the first version | Existing data is protected by reading the remaining copies. An admitter would decrypt and check every upload on the NAS, in one more process that holds the key and handles data chosen by clients. What is lost without it is stated in section 2. One backup client per repository is therefore a rule, not a recommendation |
| **Repeated upload** | Prune's meaning, with less machinery: session first, then session memory | Hashing the stored file answers a question that only comes up in the session that wrote it. After a restart that session is gone, and the run query answers what matters. No receipts for packs and indexes |
| **Receive time and age** | Prune: wall time and a sequence number, with a stop when the clock looks wrong | Retention needs calendar dates, so the wall clock must be guarded anyway. The server report is right that this proves no minimum age: many small jumps across restarts would shorten a grace time. That is accepted and stated |

## 8. Contradictions the assignment did not name

| # | Subject | Decision |
|---|---|---|
| K1 | Who changes files: maintenance (prune) or the server | The server. This removes prune's rule that a starting server must wait for the maintenance lock |
| K2 | A maintenance lock or a server lock | One lock, held by whoever owns the store. Maintenance exclusion is the slot |
| K3 | Survivors: every shared blob (prune) or only required ones (server) | Every shared blob |
| K4 | Receipts for every object (server) or mainly snapshots (prune) | Snapshots only. The catalogue proves what is there now. Provenance per pack is dropped |
| K5 | Minimum age before deletion (server) or the barrier (prune) | The barrier. An age says nothing about who still depends on a pack |
| K6 | Snapshot file without a record: stop the service, or keep it uncounted | Keep, protect, alarm |
| K7 | A session may index only its own packs (prune), but the server cannot read indexes | A client rule. Only an admitter could enforce it |
| K8 | Lost state: stop deletion, or stop the repository | Stop destruction, continue backups |
| K9 | Old listings: read pins (server) or reload on 404 (prune) | Neither. Trash fallback with a time limit |
| K10 | Importing receive times from mtime after approval, or "imported at T" | Neither. No receipt, kept, not counted |
| K11 | Moving to trash: copy (prune) or move (server) | Link, sync, unlink, sync. At no moment without a name |
| K12 | Init through a special session (server) | Local init on the NAS |
| K13 | Forget inside the exclusive phase, or on its own | On its own, no barrier |
| K14 | Lease 5 or 15 minutes | 15. It is not a safety value |

## 9. First version and later

**First version**

- Lock, start-up sync, catalogue, state document.
- Sessions, permits, barrier, run query.
- Condemn, retire, `return_packs`, release, purge.
- Forget, undo, hold.
- Trash for all types with fallback on reads.
- Clock check. `adopt`. Local init.
- Offline mode, which is the same store code in the maintenance process.
- A model test of sections 4 and 5 before the real code: two backups, maintenance, server restart, power
  loss, rollback. Files must be modelled as visible, durable, covered and reusable separately.

**Later, without redesign**

- Admitter, before the link in 4.3. It must check index entries too, not only new packs: a false index can
  name an existing pack.
- Waiting for the barrier within the same run.
- Read pins, a history of the inventory (from the day it is added), import of receive times.
- Repair and quarantine commands under the rules of 6.4.
- An automatic second attempt after a fenced session.

**Later, and changes a guarantee or needs its own proof**

- Emptying the trash before the grace time when space is short. This shortens G7, so it must be the
  operator's explicit choice.
- Keeping sessions across a server restart. Writing them to disk brings the rollback case back. A direct
  hand-over from the old process to the new one may work.

**Dropped:** epochs, generations, phases, durable admissions, a durable decision to apply, a retention
clock, receipts for packs and indexes, a staging directory, restic locks in production, restoring old index
files.

## 10. Decisions for the user

| # | Decision | Recommendation |
|---|---|---|
| U1 | No admitter at first, so the promise after a compromised client is narrower | Accept, with one backup client per repository enforced by the server |
| U2 | Grace time for forgotten snapshots | 14 days |
| U3 | Grace time for retired packs. It costs disk space | 7 days. With successful daily runs, space comes back about 23 days after forgetting at the earliest |
| U4 | A server restart fails running backups | Accept. Restart outside the backup window |
| U5 | New repositories are created on the NAS, not from the Windows host | Accept. The server needs an entry for the host there anyway |
| U6 | Age cap for sessions that block a barrier | 24 hours. Raise it before a first full backup that takes longer |

## 11. Statements that are now superseded

General rule: the commands, state, recovery and authority described here take precedence everywhere in both
reports.

### 11.1 research-prune.md

| Place | Now |
|---|---|
| 1.8, "The admitter" in 4 | Not in the first version. The limit it describes in 7, that hostile key holders are not covered without one, remains true |
| 1.9, run steps 7 and 8, 9 | No restic lock, no second listing under it. The inventory and the session rules replace both |
| 4 "State", and the epoch in rules 1, 5 and 6 | The barrier set. Rules 2 and 3 stay |
| Rule 4 | Exclusive creation stays. "Only packs it created" is enforced by the client only |
| Rule 8 | Stays. Clarified: a batch waiting to be purged does not count |
| Rule 10 | The result is kept in session memory, not across sessions |
| Rules 11 and 12, and the race rows about the kernel lock | The slot and the server's lock |
| Run step 3, publication sequence for all objects | The inventory |
| Run step 8 | Order: retire, then forget, then purge. Packs go to the trash, by the server |
| Crash table: "drops ids absent from storage and index", "condemns them again" | A condemned pack may be in the trash, and the batch stays outstanding. See 4.10 |
| 5, reload after a 404 | The trash covers it for the grace time |
| 6, moving to trash, undo, expiry, seeding from mtime | 4.11 and 4.12. Seeding is later |
| 7, comparison with publication records; quarantine | The inventory. Quarantine is later, under 6.4 |
| 8, "delete unused packs before repacking" when space is short | Only within condemnation, grace and proof |
| 9, shared lock for local backups | Exclusive |
| 10.1, 10.3, 10.5, 10.8, 10.9 | Sections 3, 4 and 6 here. 10.7 stays, and its question about locks is answered: none |
| 11, the restic lock type and the durable delete in the backend | Not needed. The store does the removing |
| 13, executor files and roll-out order | Removing files belongs to the store, online and offline |
| L4, L7 | Solved by the store and by session memory |

**Still valid:** retention in 6 (receive time, newest eligible receipt as anchor, brakes); the checks in 7;
unindexed packs in 4; repacking and memory in 8; the planner and validator split in 11; the test scenarios in
12, with expectations changed to this contract; the source findings in the lateral section.

### 11.2 research-server.md

| Place | Now |
|---|---|
| Conclusions 4, 6 and 9; invariants 1 to 4 | Receipts for snapshots only; sessions by barrier; no life with stock prune; the guarantees in 2. Invariant 5 stays |
| 2, rows Records, Coordination, Admin socket, and trash in Store | Sections 3, 4, 6 and 9 here |
| 5.1, attribution and quarantine of bad objects | No provenance for packs and indexes. Quarantine is later |
| 5.2, receive order per pack, minimum age | Reading the remaining copies, and the barrier |
| 5.3, records for every object, retention clock | 3.1 and 4.15 |
| 5.4, init session and its states | Local init. The limit on keys and the sealing idea stay |
| 6.1, "asks the server to delete" | Stays, with 4.9 as its form |
| 6.2, `wait`, `kind`, `epoch`, object history in the run query, pinned read for the checker | 6.1 |
| 6.3, role `init` | Gone |
| 6.4 and 6.5 | Replaced entirely |
| 7.1, repeated upload; stale session or wrong phase; `?create=true`; config upload | 4.5. No network init and no config writes |
| 7.1, missing directory lists as `[]` | Only as an answer to a reader. For the server's own start and for maintenance it is an error |
| 7.2, phase check in step 1, receive record in 5, recovery in 6 | 4.3 and 5.4 |
| 7.5, catalogue built from records | Built from the disk, compared with the state document |
| 7.6, an upload cut by a restart is retried | The retry gets 409. Socket activation still helps readers and new sessions |
| 7.6, age of the last completed backup | The server only knows the last committed snapshot |
| 8 and 9, receive log, config writes, init session | Dropped. The boundary itself stays |
| 10.1 items 0, 4 ("as of") and 5; `phase.rs`, `journal/` | Sections 3, 4 and 9 here |

**Still valid, where independent of the above:** transport, HTTP framing, authentication and separation of
repositories, resource limits, deadlines, strict listings and filesystem checks, deployment advice, the
server without a key, and no delete on the network.

## 12. Evidence and partner

**Partner session:** `01a2a986-6e24-7de3-ac34-c0448a02a592` (codex, `write-l4`), five exchanges. It was told
to change nothing and reported that it changed nothing. The last two exchanges reviewed this text. In the
fifth it agreed with sections 3 to 6 given four corrections, which are included.

**Verified in source by both** [V+P]

- hodd walks the source and builds trees bottom up. A matching parent directory does not skip the walk. Every
  reused data id passes `has_data`, and a tree is skipped only if its id is listed. These checks are about
  the list, not the bytes.
- Every pack in an index was acknowledged before the index is uploaded. The snapshot follows successful
  finalisation of the index. A failed backup may still publish an index.
- The supervisor lists snapshots and picks the parent before hooks and VSS. The worker loads the index at its
  own start, and again for the artifact check.
- `permanent_status` treats 409 as permanent. `write_bytes` does not read back.
- `LocalBackend::remove` does not sync. On Unix, `TempFile::commit` syncs the file and leaves the directory to
  the caller.
- restic (tip, and 0.20.0 read by the partner): `check` reads indexes and lists packs separately; the
  `--no-lock` commands above; duplicate selection and roots in `prune`.

**What the partner changed in my proposal**

| Proposed | Now | Why |
|---|---|---|
| Purge after grace and a complete walk | The blob check is repeated | The walk does not read data blobs, and an unused blob may be reused |
| Replacement indexes cover what is needed | They keep every entry outside the final set | A running backup may rely on an entry no snapshot uses |
| Staging directory with hard links | The server writes the bytes | Another process could still change a published file |
| Slot tied to the connection | Tied to the operation | Two maintenance runs could overlap after a disconnect |
| Only in-flight names in memory | Full catalogue | A directory scan can miss an old index and its replacement |
| Restore a whole batch with its old indexes | `return_packs` and new indexes | Old indexes may name packs purged since |
| Finish or narrow an interrupted batch | Resolve pack by pack | A spared pack may already have lost its coverage |
| `purging` completes itself | Never | That is replay under another name |
| Inventory delivered when the slot is taken | Taken after the barrier | A snapshot committed in between would be missed |
| New state after a loss is normal state | `unadopted` is durable | One backup would have enabled deletion again |
| Receive time never decreases | Observed wall time | One wrong jump would have shifted every later receipt |
| Quarantine command | Left out; rules in 6.4 | It can take coverage from good packs |

**What the partner gave up:** a reload loop in the client, a separate retention clock, and a negative answer
to the run query that also covers the past.

**Remaining disagreement:** none.

## Lateral findings

**L1. A backup may leave a pack unindexed for hours** [V+P]. The 5-minute threshold is checked only when the
indexer has work. Finalisation flushes the rest, also after some failures. If the process dies first, the
next backup cannot reuse those packs [I].

**L2. Deduplication trusts the list** [V+P]. Neither parent reuse nor new chunks read the stored blob. Without
an admitter, regular data verification is a necessary part of the product.

**L3. One unreadable index can stop every backup** [V+P]. `GlobalIndex::load` fails if it cannot read a listed
index from the backend or the cache. Leaving quarantine out of the first version keeps this as it is today.
A repair command should follow soon.

**L4. Reconciliation relies on a tag the client wrote** [V]. `reconciled_entry` and `select_parent` match host
and run tag. The run query gives the exact snapshot id; both should use it. This extends L13 of
`research-prune.md`.

**L5. A forgotten snapshot can look like a failed run** [V code, I effect]. If a run is still unresolved when
its snapshot is forgotten, `reconciled_entry` records `not` from a complete listing. The run query avoids
this while the snapshot is in the trash.

**L6. The marked-pack read path must stay** [V]. The client needs it for excluded packs. That answers the open
question about DES-013 in `research-check.md`. Reading rustic's own marks from index files can go.

**L7. The server report contradicts itself on the fence.** It refuses sessions older than any change, but also
waits until none are left before it changes anything.
