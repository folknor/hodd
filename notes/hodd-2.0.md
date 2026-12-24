# hodd 2.0: what has been discussed

Written down on 2026-12-24 from a conversation between the user and the orchestrating agent. **Nothing here is
decided**, designed or built. Each part says what the user said and what the agent proposed. Silence from the
user is not agreement.

## Two tracks

What the user said:

- hodd is running on their servers now, and they want it working properly as soon as possible. Bugs in the
  current code should be fixed for the next version, whatever 2.0 keeps. `findings.md` lists them.
- They have to think about 2.0. No design work starts until they say so.

Consequences for the current version, from the agent:

- Fixes keep existing configs, scheduled tasks, repositories and snapshots working. The research was told
  that there were no deployments, so distrust any fix in it that relies on that.
- Several entries in `findings.md` wait for a new server, store, check, prune or restore. Where the current
  version can have its own fix, it gets one. For example, a lost reply to an upload can be settled by
  reading the file back.
- `pinky.md` and `replace-restic/contract.md` are on hold. They improve restic's design and never question
  it. Parts may still be useful.

## Goals

What the user said:

- hodd should implement everything itself instead of depending on external tools. They named replacing restic's
  commands and services as step one.
- They see no reason to stay on restic's model.

## The pipe

The user's picture: I have a bucket and the end of a pipe. I pour the water in. Where does the water go? They
see no reason for it to work any other way.

What the agent takes from it, proposed as the principle: machines pour, and hodd on the NAS owns everything past
the opening. A client has a login for its own pipe. It never sees a repository, a repository password, an index
or a pack. Whether machines share storage is an internal detail of the server.

Arguments for restic's way that did not survive:

- **Not trusting the server.** Restic is built for storage you do not trust. This is the user's own NAS, and the
  plan already gave the maintenance job there the password.
- **Bandwidth.** The client can still send fingerprints first and only the data that is missing. The server must
  only skip what that same machine sent before, or one machine could learn what another has.
- **Exposure of the key.** The agent called this a remaining cost and was wrong. Today every client holds the
  password. With the pipe it never leaves the NAS. Clients can encrypt to the storage process, so a front process
  need not see readable data either.

What follows: clients cannot forge an index, plant a pack or block each other, and most of the machinery that
coordinates backups with prune has no reason to exist.

## Images instead of files

An Acronis backup copies the used blocks of a volume. Restic copies files and the metadata it knows about. The
file approach is why hodd misses things such as alternate data streams, junctions and ancestor metadata.

Proposed by the agent, being considered by the user:

- Back up volumes as images, by copying blocks. Whatever is on the volume comes along, whether hodd understands it
  or not.
- Store them in pieces, identical data once, with every backup standing on its own. No chain of increments.
- Prove a backup by mounting the image and comparing files, or by booting it in a virtual machine. That replaces
  stock restic as the independent check.

From the user: leaving files out of an image is not a limitation, since hodd writes the image. With copied blocks
this means finding the blocks a file occupies and skipping them. The file still appears in the image, so hodd must
record that its contents were left out.

Open:

- **What changed since last night.** Acronis has its own Windows driver that tracks changed blocks. The user did not
  know this and wants to think about it. Without a driver, hodd can read all used blocks every time, which is simple
  and cannot miss a change, or use the NTFS change journal to learn which files changed and look there. The agent
  suggests starting with reading everything and measuring it on the real servers.
- Getting single files out of an image means reading NTFS, or mounting the image.
- What Linux machines do.
- How the current backups and their history are carried over, or kept readable.

## Keys and the second copy

- **Recovery password in Bitwarden.** Suggested by the user, who has a cloud account at bitwarden.com. The agent
  proposed the rest: it is a separate password from the one the NAS uses to run unattended. hodd never talks to Bitwarden. Setup makes
  the user paste the password back and proves that it opens the data, status says so until that is done, and a yearly
  reminder repeats the test. The restore steps and the location of the second copy are stored beside it.
- **Second copy offsite.** The user answered "B3?", which the agent read as Backblaze B2. **Not confirmed.** The data is
  encrypted before it leaves the NAS.

## Defaults proposed for 2.0

Listed to the user by the agent. They did not comment on them. Some may change with images.

- "Stored" is said once per backup: all of it is on disk, survives a power cut and can be restored, and anything left
  out is named. Checkpoints on the way are progress and not a promise.
- A dropped connection or a server restart resumes where it was.
- If the NAS cannot be reached, retry within the backup's time limit, then fail loudly.
- One command on the NAS creates a login for a new machine.
- A machine can read only its own backups. On the NAS, anything can be restored.
- Forgotten backups and removed data can be recovered for 30 days.
- An incomplete backup never displaces a complete one.
- Everything is read again at least every 90 days, with a warning when that is overdue.
- Restore neither overwrites nor deletes unless asked, and restores the original permissions.

## The NAS

speilegg, read over ssh on 2026-12-24. The user describes it as not particularly fast, but no slog.

- Ryzen 5 5600G, 6 cores and 12 threads, with SHA and AES instructions. 62 GiB of memory, about 22 available. 2.5 Gbit/s
  network port. Debian.
- Pool `speilelg`: raidz2 over five hard disks, 25 TB free, no separate log device. The dataset
  `speilelg/backup/restic` held 227 GB.
- The agent expects synchronous writes to be the bottleneck and not the processor. Nothing was measured.
