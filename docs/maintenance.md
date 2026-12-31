# Repository maintenance on a Linux NAS

Run `hodd maintenance` on the machine that stores the repository directory. The
command uses stock restic for retention, prune and integrity checks. Install
restic 0.20.0, the release used by hodd's interoperability tests, and read
[Before you install another restic release](#before-you-install-another-restic-release)
before you change it. Supply the
absolute path to one repository directory, which contains restic's `config`
file. Maintenance needs write access, including to the repository's lock
directory, and the repository password in a file.

Stop rest-server and suspend any other access to that repository for the entire
run, including previews. Wait for all in-flight backups to exit and prevent new
backup starts until maintenance finishes. Clients
using rest-server will lose access to all repositories it serves until the
server restarts. Schedule the service outside backup and restore windows.

Two things keep prune from deleting data that a backup still relies on, and you need both:

- Each backup holds a restic lock in the repository. Every restic command that maintenance
  runs refuses to start beside it. That covers a client that is suspended or cut off: its
  lock stays, and it could resume after the window with an index from before the prune.
- Stopping the server ends uploads that it had already received from a client that has since
  died or released its lock.

So a lock that blocks maintenance is a reason to look for its holder, not to remove it
([how](#restic-reports-a-repository-lock)). Versions of hodd from before the lock take none. If one of them
backs up to the repository, a suspended or unreachable client counts as an in-flight backup that
nothing shows. Then do not use `--apply` unless you can confirm that every backup process has exited.

Keep upload verification enabled. In rest-server 0.15.0 two uploads can both
pass the existence check before either renames its file into place. Even with
`--append-only`, the second rename can replace the first upload on Linux.
With `--no-verify-upload`, the replacement can contain different bytes under
the same hash.

On a shared rest-server, require authentication and enable `--private-repos`
alongside `--append-only`. Assign each host its own user and repository
password. For example, user `db` can access `/db/` and its subdirectories.
Without that restriction other clients can read and add repository files.
Use the corresponding local directory on the NAS for maintenance.

## Before the first timer run after an upgrade

Suspend the timer and [run a preview by hand](#preview-and-apply) for each repository
before the timer fires. Keep rest-server stopped for the entire timed preview, including
the full read. The preview must not overlap with the backup window.

```sh
time hodd maintenance --read-data --repository /srv/restic/repo --password-file /path/to/password
```

Leave off `--apply`. This exercises the same full check and retention preview.
Check the logged restic version and retention decisions on stderr. Hodd warns
and continues with other versions, but their retention output may fail to parse.
Allow extra time for prune and the final check before enabling deletion.

For installed units, carry over the socket settings in
[Install the systemd timer](#install-the-systemd-timer) and set the service timeout
and any drop-in limits to [fit the run into the window](#fit-the-run-into-the-window).
The samples allow 2 h 30 min per command or 30 min with the five-repository
drop-in. Check the combined downtime against every client's schedule, reload
systemd with `sudo systemctl daemon-reload` and restart the timer.

## Before you install another restic release

Restic's development version, not yet released when this was written, refuses two kinds of
index file that restic 0.20.0 reads. The first depends on the build, and is refused when restic
is built with Go 1.27:

- Older versions of hodd wrote `"uncompressed_length":null` for data stored without
  compression. That is all data in a repository of format version 1 or with compression
  turned off. `hodd init` creates neither.
- An index file over 128 MiB. Hodd does not write any that large, but another tool might
  have.

With such an index, `check`, `prune`, `backup` and `restore` of that restic fail while they load
the index and change nothing, and restic 0.20.0 can still use the repository. Do not run
`repair index` with the newer restic to get past the error. It would treat those index files as
damaged.

Before you install a newer restic on the NAS or on a computer you restore with, stop the
server as for maintenance, make sure that the whole repository is mounted, and look at every
index with restic 0.20.0, in an empty directory outside the repository:

```sh
export RESTIC_REPOSITORY=/srv/restic/repo RESTIC_PASSWORD_FILE=/path/to/password
restic list index > ids && wc -l ids && ls "$RESTIC_REPOSITORY/index" | wc -l
while read -r id; do
  restic cat index "$id" < /dev/null > index.json || { echo "FAILED at $id"; break; }
  grep -Eq '"uncompressed_length"[[:space:]]*:[[:space:]]*null' index.json && echo "null in $id"
done < ids
find "$RESTIC_REPOSITORY/index/" -type f -size +128M
```

The two counts must be the same and nothing may fail, or the result means nothing. If no
index is printed, the repository is ready. Otherwise make a complete copy, and rebuild the
index of the copy with restic 0.20.0. This reads the header of every pack:

```sh
restic -r /path/to/working-copy repair index --read-all-packs
restic -r /path/to/working-copy --no-cache check --read-data
```

Look at the indexes of the copy in the same way and test a restore from it before it takes the
place of the repository. Look again if an older hodd has written to the repository since.

## Preview and apply

Stop the server with `sudo systemctl stop rest-server.service`. If the NAS
also has `rest-server.socket`, name both units in the same command, or the next
connection starts the server again. Run the following as the account with
repository access. That account must also be able to read the supplied password
file.

```sh
hodd maintenance --repository /srv/restic/repo --password-file /path/to/password
```

With `--apply` or `--read-data`, hodd tries the retention plan before the first check.
A stale lock or an unreadable snapshot file can stop the run here under
`snapshot retention`. Nothing has been deleted yet. After the integrity
check succeeds, it plans snapshot retention again and reports the result. It shows
what a prune could reclaim from the current repository, with
all snapshots still present. Pass `--apply` to remove
[leftover temporary files](#temporary-files-of-interrupted-uploads), forget
snapshots, prune unreferenced data and check integrity again. A failed step exits nonzero and
prevents subsequent steps. With `--apply`, the first check reads all pack data.
If a step fails after retention or prune has begun, earlier changes can already
be on disk. Start the server again with
`sudo systemctl start rest-server.service` once maintenance exits, and check
that the socket unit is active again if you use one.

### Missing directories and missing snapshots

If the volume with `snapshots/` is not mounted, restic sees a repository without snapshots.
Its check passes, and its prune would delete all data. Maintenance, previews included,
therefore fails if `keys/`, `snapshots/`, `index/` or `data/` is missing, or if there is data
but no snapshot. It looks at the start and again right before prune. Restic then lists the
files itself, so keep the volumes mounted until maintenance has ended.

If just one snapshot disappears while others remain, the check can still pass.
It checks the snapshots present and has no independent record of which should
exist. The backup hosts keep limited journal history. To detect unexpected
losses, keep a separate list of snapshot IDs and compare it with the repository
and the snapshots deliberately removed or rewritten.

A repository whose first backup was interrupted can also have data and no snapshot. Maintenance
then fails until a backup finishes, and that backup can use the data already indexed. In a unit
with several repositories, the ones after it are skipped for as long, so add a repository to the
unit once it has a backup. If you deleted all snapshots on purpose, run `restic prune`
yourself.

### Temporary files of interrupted uploads

A power loss or a killed process can leave the temporary file of an upload in the
repository, up to the size of a pack. Restic's prune does not remove these. The
preview reports their number and size, and `--apply` removes them after the first
check, before retention. A file that cannot be removed is a warning, not a failed step.

This covers files in `data/`, `index/`, `snapshots/`, `keys/` and `locks/` that
have not been written for 24 hours and are named as rest-server, restic or hodd name
them: a 64-digit file ID followed by `.rest-server-temp` and up to 19 decimal digits,
or by `-tmp-` and either up to 19 decimal digits or 32 hexadecimal digits. Do not
give files of your own such names, also where one of these directories is a link.

Maintenance skips the repository root. If a local config write was interrupted,
check that the repository has a valid `config` before deleting any
`config-tmp-<32 hexadecimal digits>` by hand while the repository is idle.

The command exists only on Linux. In a repository on another system, or for
`-tmp-` files with six random characters from early hodd versions, delete the files
by hand while nothing uses the repository.

## Retention on an append-only server

Retention considers snapshots tagged `hodd`, grouped by hostname and paths.
By default, hodd keeps every snapshot within 30 days of the newest non-future
snapshot in each group. Restic keeps future-dated snapshots outside this
calculation. The defaults also keep the latest 7 snapshots, 14 daily, 8 weekly
and 12 monthly snapshots. A snapshot matching any rule survives. Use
`--keep-last`, `--keep-daily`,
`--keep-weekly`, `--keep-monthly` and `--keep-yearly` to set counts. Zero disables
a period, except `--keep-last` must be at least one. Untagged snapshots and
snapshots tagged only by other tools are outside the retention policy. Prune
reclaims unused storage across the repository and accounts for all remaining
snapshots.

Restic applies this policy without knowing which snapshots are partial. Hodd then
keeps some of the snapshots that restic would forget, so that a partial snapshot
does not push out a complete one:

- the last complete snapshot of each host and path group, however many partial ones
  follow it
- the last complete snapshot of each day, week, month and year that the counts keep

Partial snapshots still use up `--keep-last` and the counts, so a period with only
partial snapshots can push the oldest period out. The report names each snapshot of
the policy, whether it is complete, and why it is kept.

Hodd goes by what the snapshot itself shows. A snapshot counts as partial if it records
source errors, trees that could not be repaired, a failed manifest hook or files of a hook
manifest that are not in it. For some snapshots nothing on the NAS shows whether they are
complete: backups with artifact checks from a hodd that did not record the result yet,
snapshots that restic rewrote, and snapshots made with restic. If the newest of these is newer than the last complete
snapshot, or there is no complete one, hodd keeps it too, for the group and for each
period. Older ones of this kind can be forgotten, even if the newest one turns out to be
bad.

After a backup, the host also looks the manifest's files up through the repository's index and
directory trees. It can use its cached copies of those and does not read the content of the
files, so this does not test whether the server can return them. If only the look-up fails,
for example because the server stopped answering, the host reports the backup as
`partial`, but the NAS counts it as complete. Retention trusts the counts that the
backup wrote into the snapshot. If the look-up failed because a pack is missing or damaged, the
check before retention stops maintenance. The counts say that files with the right path and
size are in the snapshot, not that a hook delivered the right ones.

If restic's plan does not name the same snapshots that hodd finds, or gives no snapshot of
a group the reason hodd expects for a period, the step fails before anything is forgotten.

The time window is mandatory. Set `--keep-within` to a positive restic duration
such as `30d` (default) or `1m7d` (one month and seven days). Units are years
(`y`), months (`m`), days (`d`) and hours (`h`).

A compromised append-only client can backdate snapshots to the end of each
month to displace genuine monthly copies in the same group. Future dates
can also consume monthly slots. If forged snapshots satisfy the count and
calendar rules, **one maintenance run can forget and prune good history
outside the window**. Restic measures the window from snapshot timestamps.
Check the NAS clock, investigate unexpected timestamps or spikes in snapshot
counts and suspend automatic deletion if a client may be compromised. See
[restic's guidance for append-only mode](https://restic.readthedocs.io/en/stable/060_forget.html#security-considerations-in-append-only-mode).

## Remove a file from existing snapshots

To take a file out of the history, such as a secret backed up by mistake, first
exclude it in the backup host's config, or the next backup stores it again. Then
rewrite the snapshots with restic on the NAS, with the server stopped and all
backups finished as for maintenance:

```sh
restic -r /srv/restic/repo rewrite --dry-run --exclude '/C/Users/x/secret.txt'
restic -r /srv/restic/repo rewrite --forget --exclude '/C/Users/x/secret.txt'
restic -r /srv/restic/repo prune
```

This covers every snapshot in the repository. Append snapshot IDs to limit it. With
`--forget`, restic deletes each original once its replacement is saved. The data
goes with the prune, unless another file has the same content. A secret that was
in a backup should be changed all the same.

Restic refuses snapshots from older versions of hodd with `cannot encode tree at
"/" without losing information`. Those need a conversion first:

```sh
restic -r /srv/restic/repo repair snapshots --forget ID
```

Convert only snapshots that pass a check, since the command also removes what it
cannot read. It prints the ID of the converted snapshot, which `rewrite` accepts.
Without `--forget` the original stays, and the file with it.

If you replace the backup's parent, the next backup reads every file again.
Each run repeats that work until one complete backup finishes. Allow enough
`max-runtime` for the full read and cleanup within the backup window. If the
limit cuts each run short, `status --max-age` can go stale while the last
complete backup ages.

Hodd treats a rewritten or converted snapshot as described under
[A snapshot fails the initial check](#a-snapshot-fails-the-initial-check).

## Integrity checks

Schedule regular previews with `--read-data`. Backups trust the index and can
reuse damaged data without reading it, even when chunking a file again.
Several snapshots can then depend on the same unreadable data.

With `--apply`, the check before retention always reads and verifies every pack
that the index names. When data is stored twice, restic's prune chooses which copy
to keep without reading either. A damaged copy, or one forged by a client,
could otherwise survive while the good one is deleted. Maintenance stops
before changing anything if this check finds a bad pack.

Restic can delete unindexed packs before repacking. If you suspect a lost
index, stop automatic maintenance and preserve the repository before another
`--apply`. An unindexed pack can hold a recoverable copy that the check never
read. See [Backups fail on an index file](#backups-fail-on-an-index-file).

The check in a preview and the check after prune validate repository structure and
pack presence. `--read-data` makes them read every pack too. After prune, that
verifies all surviving packs, including those prune just wrote, before the
server returns. It can report damage but cannot undo a prune.

| Options | Full reads of the repository |
|---|---|
| none (preview) | none |
| `--read-data` | one |
| `--apply` | one, before retention |
| `--apply --read-data` | two, before retention and after prune |

Prune also reads the packs it rewrites. Rest-server is offline for all of this,
so allow for the full reads in the maintenance window. A timer that used `--apply`
without `--read-data` under an earlier hodd takes longer after the upgrade.

`--restic` selects an executable when restic is outside the account's PATH.

Restic writes temporary packs during prune. If the NAS has little temporary
space, set `Environment=TMPDIR=/path/to/scratch` under `[Service]` in a systemd
drop-in. Choose a writable directory with enough space outside the repository.
Hodd passes only `PATH` and `TMPDIR` to restic.

## If maintenance fails

The systemd unit starts rest-server again after a failure, as it does after success.
This is on purpose: otherwise every backup would fail until someone noticed. It also means
that backups go on writing to a repository that may be damaged. A backup can succeed and
still depend on damaged data that it reused, so do not take a new backup as proof that
the repository is good. After a run by hand, the server stays stopped until you start it.

When you find a failed run:

1. Suspend the timer with `sudo systemctl disable --now hodd-maintenance.timer`.
2. Read `journalctl -u hodd-maintenance.service`. It shows which repository and which step
   failed. Save the output. Commands before the failed one have done their work, and those
   after it did not run. In the failed repository no snapshot was forgotten if the first
   check or the retention plan failed. After a later failure, some may be gone.
3. If you can tell that the repository is not the cause, for example because the time limit
   was too short and the journal shows no errors, correct the cause and enable the timer
   again. The server can keep running, and the next full read starts with a trial plan. If a lock is
   left, see [below](#restic-reports-a-repository-lock).
4. Otherwise stop the server with `sudo systemctl stop rest-server.service`, and name
   `rest-server.socket` too if you use it. Every repository on this server is then
   offline. Bar new backups on the hosts and confirm that running ones have ended,
   suspended hosts included. Check the NAS mount, disk health and I/O logs, and resolve
   storage faults first.
5. Preserve a complete offline copy of the repository as it is now, with the backups made
   since the failure, before changing anything. They may hold the only copy of newer files,
   so do not simply return to an older copy. Work on a separate writable copy.

Start the server again when the repository passes a check. Enable the timer after
reviewing a preview.

### Restic reports a repository lock

A backup that is still running holds a lock, and a power loss, a forced termination or a server
that was unreachable at the end can leave one behind. A shared lock (`"exclusive": false`) blocks every
later check, and an exclusive one, which restic's own commands take, also blocks backups (hodd
exits 24).

Before you look at the locks, stop rest-server and the maintenance timer, and leave them stopped
until the end. Otherwise a backup can add its lock after you looked, and you would remove it unseen. Stopping
the server also ends whatever it had still received from a process that is gone. Then list
the locks in the repository that maintenance or the backup refused:

```sh
restic -r /srv/restic/repo --no-lock list locks
restic -r /srv/restic/repo --no-lock cat lock ID
```

The lock of a hodd backup has the user name `hodd-run=` followed by the run ID, which is also the
name of the run's log directory on that host. `hostname` is the machine's own name, not the
`host` setting, and `pid` the process.

The age of a lock proves nothing. A host that was suspended or a virtual machine that was paused during a
backup goes on when it wakes. If its lock is gone and a prune has run, it adds an index and a snapshot
that name deleted data. Hodd notices that afterwards and reports the backup as partial, but the
repository is then damaged. So before you remove a lock:

1. Find the host and make sure that this process is gone and cannot come back: it has exited,
   or the machine has been restarted since. Think of paused, saved and copied virtual machines, whose copies
   can hold the same backup in progress. For an exclusive lock, do the same with the restic process.
2. If you cannot account for the holder, leave the lock and keep maintenance suspended.
3. Do this for every lock in the list, since the next command can remove any of them.
4. Run `restic -r /srv/restic/repo unlock`. It removes locks that were not refreshed for 30 minutes,
   and those of processes that are gone if the lock is from this machine. It does not check
   that a holder elsewhere is gone. Locks that restic cannot read
   need `unlock --remove-all`, and then no other lock may be in use.
5. Run a preview, and start the server again.

Do not run `restic unlock` from a timer or a script.

### A known password stops working

An append-only client can upload extra files to `keys/`. Hodd stops after
16 candidates and can report that files went untried. Restic normally tries
up to 20. Both can miss the valid key. Record trusted key filenames off the
NAS while the repository is healthy. Compare with a trusted inventory or
backup. Try a known good full filename first with the repository password:

```sh
restic -r /path/to/working-copy --key-hint "$key_id" key list
```

Set `key_id` to the trusted filename before running this command. Move only
confirmed spurious files outside the working repository. Preserve every
legitimate key, including keys for other passwords. If uncertain, recover
the key inventory from a trusted backup. Test normal access without the hint
and investigate the client before restoring its access.

### A snapshot fails the initial check

Maintenance stops before forget, so waiting for the snapshot to age out
cannot clear the failure. Retry the check on healthy storage. Recover missing
or damaged files from a known good backup where possible. Review any repair
suggestions on the working copy first:

```sh
restic -r /path/to/working-copy repair snapshots --dry-run
```

Restic commands that write replacement snapshots (`repair snapshots`, `tag`,
`rewrite` and `copy`) drop hodd's error counts. Hodd treats completeness as
unknown and may read every file again on the next backup. An unfinished run
with only a rewritten snapshot stays in `unresolved_runs` until a later lookup
finds a newer commit in the journal or the current backup commits, unless
the unfinished run itself had already recorded its commit. Either way it is
then closed without a quality. If the run never recorded its commit and you
delete its last snapshot or remove its last `hodd-run` tag before the next run,
hodd records it as `not` once it gets a complete listing.

Even without `--forget`, an actual snapshot repair can delete a snapshot
whose root tree cannot be loaded. `repair packs` can delete packs after a
read failure. If a file refers to a chunk missing from the source index,
`restic copy` can save the snapshot without the chunk. Keep the original for
recovery and review any lost paths and snapshots before accepting a repair.
Run `restic check --read-data` against
the recovered repository, test restores and review a fresh maintenance
preview before resuming automatic deletion.

### Backups fail on an index file

A backup needs every index file. If one cannot be used, every backup to the repository fails
with `Index file ID cannot be used`. If the file on the NAS is damaged, the first check of
maintenance fails too, and restic cannot restore until the index is repaired. `hodd
snapshots` still works. Hodd does not go on without the file, since it would store again
whatever only that file lists.

Stop the server and all backups, and look at the repository on the NAS:

```sh
restic -r /srv/restic/repo --no-cache check
```

If the check passes, the file on the NAS is readable. Try a backup again. If hodd still
refuses the same file with code C010, look at the size of that file on the NAS. If it is over the
256 MiB that hodd reads, rebuild the index as below, but with `repair index
--read-all-packs`. In any other case look for the fault
between the NAS and the backup host first, such as a proxy or bad memory.

If the check reports the file, follow the steps under
[If maintenance fails](#if-maintenance-fails) first: make sure that all of the repository is
mounted and the storage is sound, and keep a complete copy. An index repaired while `data/` is missing
loses all its entries. Then repair the working copy:

```sh
restic -r /path/to/working-copy repair index
restic -r /path/to/working-copy --no-cache check --read-data
```

Restic deletes the index files it cannot read, and reads the packs that no other index lists or
that have another size than listed. It leaves out packs it cannot read, and a later prune can
delete those, so do not run
maintenance with `--apply` until the check passes and a test restore is good. If the
damage did not come from the storage, find out which client wrote the file.

### `hodd init` fails and the repository has a partial config

Rest-server 0.15.0 writes `config` directly under its name and does not sync it. If the upload
breaks off, or the NAS loses power soon after, a partial or empty `config` can stay behind.
Further uploads of it get HTTP 403, and the next `hodd init` says that the repository
already holds `config` files. An append-only client cannot remove it.

Stop everything that writes to the repository and look at it on the server. Check first that
all of it is mounted, since a missing volume makes a used repository look new.

- If you know that this was the first `hodd init` for it, and `snapshots/`, `index/` and
  `data/` hold no files, keep a copy of the directory, move `config` out of the repository and
  run `hodd init` again with the same password. Hodd goes on with the key file that the first
  attempt left in `keys/`. If there is more than one key file, use a new, empty path for the
  repository instead.
- If it holds backups, or you are not sure, do not create a new `config`. Together with a new
  key it can make the existing backups unreadable. Restore the original `config` from a good
  copy of this repository.

### A backup warns about chunk lengths in the index

The warning "files that restic may restore wrongly" means that the repository index
has a wrong or conflicting length for data those files use. Restic places the rest of
a file by these lengths, so a restored file can have data at the wrong offset. Other
snapshots that share the data are affected too. The run log names every such
file the backup read, with its first affected blob.

Keep the source files and suspend the maintenance timer. On the working copy, rebuild
the index from the pack headers:

```sh
restic -r /path/to/working-copy repair index --read-all-packs
```

This helps if only the index is wrong. If a pack header has the same wrong length,
the rebuilt index has it too. A check that passes does not rule that out. Restore
the named files and compare them with the originals before resuming deletion. If they
still differ, recover the data from a known good backup or back up the source to a
new repository.

### A backup warns about a parent tree that could not be decoded

Hodd read the directory's tree from the previous snapshot and its content matched its
ID, but it was not a tree hodd understands. The backup read that directory from the
source instead. The older snapshot can be unusable at that directory: restore it from
there with restic to find out. Another copy of the tree has the same content, so
repairing the index or the packs does not help. Keep the tree ID and the error from the
run log if restic can restore it, since hodd should then have read it too.

## Install the systemd timer

The units in `systemd/` require systemd 249 or later and assume the NAS uses
`rest-server.service` with the `rest-server` user and group. Edit the unit before
installing if the rest-server unit name, account, repository path or binary
paths differ. Update all references to `rest-server.service` if its name differs.
The unit also stops `rest-server.socket`, which upstream's example uses to start the
server on demand. If your socket unit has another name, change it in `Conflicts=`,
`After=` and `ExecStartPre=` together. After maintenance only the service is
started, so a socket-activated service needs `Requires=` on its socket, as
upstream's has. The NAS needs no socket unit.
Update both the command and `RequiresMountsFor` for a different repository path.
Set the calendar in the timer to your usual maintenance window in the NAS time
zone. The sample runs a preview at 04:00 on Sundays.

Install the repository password as a root-owned file with mode 0600 at
`/etc/hodd/repository-password`. systemd supplies it to the maintenance service
as a credential. Install the units before enabling the timer.

```sh
sudo install -m 0644 systemd/hodd-maintenance.service systemd/hodd-maintenance.timer /etc/systemd/system/
```

Upgrading hodd does not change installed units. A unit installed before it named
`rest-server.socket` can be interrupted by a client connection if that socket
is active. Carry the change over by hand if you have edited the unit, then run
`sudo systemctl daemon-reload`.

### Several repositories in one offline window

Use one service and one timer for all repositories on the same rest-server.
The optional [drop-in](../systemd/extra-repositories.conf) extends the main
service's `/srv/restic/repo` with `/srv/restic/repo-2` through `/srv/restic/repo-5`.
Install a separate root-owned password file with mode 0600 for each additional
repository, from `/etc/hodd/repo-2-password` through `/etc/hodd/repo-5-password`.
For fewer repositories, remove each unused path from `RequiresMountsFor` and
delete its `LoadCredential` and `ExecStart` lines before installation.
To add more, include each path in `RequiresMountsFor` and repeat the
`LoadCredential` and `ExecStart` pair with a unique credential name. Match the
name after `%d/` to the name before the colon in `LoadCredential`. Each command
uses its own password file. All commands in the unit can access all loaded
credentials, so group only repositories under the same administration.

```sh
sudo install -Dm 0644 systemd/extra-repositories.conf /etc/systemd/system/hodd-maintenance.service.d/extra-repositories.conf
```

The `Type=oneshot` service runs the commands in order, with rest-server
stopped throughout. The first failed command fails the unit and skips the
remaining repositories. Changes already made persist. Separate timers for
the same server could restart it while another repository is still pruning.
Allow time for the combined run. The drop-in lowers the time limit of each command
to 30 minutes, as described below.

### Fit the run into the window

`no-start-after` only keeps backups from starting in the window. It does not know how
long maintenance takes. If maintenance outlasts the window, backups start while
rest-server is stopped, and they fail. The other way round, a backup that is still running at the
start of the window makes maintenance fail at its first check, because of its lock.

The unit therefore has a time limit, `TimeoutStartSec`. It applies to each command, not
to the whole run. The sample allows 2 hours 30 minutes for one repository, or 30 minutes
for each of five, in a window of three hours. At the limit systemd stops restic, marks
the unit failed and starts rest-server again. Restic gets `TimeoutStopSec` to finish and
remove its lock. Later commands in the unit do not run.

Set the limit for your window and repositories. Take the length of the window, subtract
`TimeoutStopSec` and some time for stopping and starting rest-server, and divide the rest
by the number of `ExecStart` commands. The limit makes an overrun unlikely, but does not
rule it out: a late start or a slow shutdown also uses up the window.

Then check that each command fits. `--apply` and `--read-data` read the whole repository,
which takes hours for a large one. Time a run by hand first, and start it outside the unit,
since the limit also applies to `systemctl start`. If the limit is too short, every run is
cut off and nothing is ever pruned, so watch for the failed unit. A longer window is then
the only fix.

A stopped prune leaves a repository that restic and hodd can use, and the next run
starts with a check. But a time limit can also be reached because a disk is failing. Read
the journal of the unit after each timeout. If it shows errors, or systemd had to kill
restic, stop rest-server again and follow [If maintenance fails](#if-maintenance-fails).

A unit installed earlier has `TimeoutStartSec=infinity` and keeps it until you change it.

### Preview and schedule

The maintenance service stops the configured rest-server unit before starting
restic and requests that systemd start it again on completion or failure.
Keep other rest-server instances and direct repository access out of the window.
Starting the rest-server service or socket manually during maintenance
interrupts the maintenance service. The service is for a rest-server instance
that should be running between maintenance windows. After all clients have stopped, preview the
installed configuration and review the output for each repository.

```sh
sudo systemctl daemon-reload
sudo systemctl start hodd-maintenance.service
sudo journalctl -u hodd-maintenance.service
```

Convert the NAS timer window to each backup host's system time zone for
`no-start-after`. Allow for dates when daylight saving offsets differ.

To apply maintenance on the timer, first arrange for all backup clients to
finish prior runs and bar new starts for the whole window. The timer does not
check this. A backup that is not finished holds its lock, and maintenance then fails. After reviewing the
preview, append `--apply` to each desired `ExecStart` in the installed service
and drop-in. Commands without it continue to preview. Each can have its own
retention and verification options.

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now hodd-maintenance.timer
```

Check upcoming runs with `systemctl list-timers hodd-maintenance.timer`.
Each hodd invocation prints its repository path in the journal before checks
begin. If systemd cannot bring rest-server back, inspect
`systemctl status rest-server.service` and its journal.
