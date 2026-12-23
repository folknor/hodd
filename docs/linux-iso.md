# Linux recovery ISO

Use this for a one-shot backup that can restore a Linux host after disk loss.
The ISO contains a bootable Relax-and-Recover (ReaR) environment, the disk
layout and a compressed tar backup. Recovery recreates filesystems and
restores files. Free space, deleted files and raw disk sectors are outside
the backup. The ISO is independent of hodd's scheduled jobs, exclusions and
restic repository.

## Capture

1. Install ReaR (configuration based on 2.9), its distribution-specific ISO
   boot dependencies, xorriso including xorrisofs, GNU tar and gzip. Use a
   trusted root PATH. ReaR uses its normal system state and log directories.
   Avoid concurrent ReaR runs. Hodd supplies a private configuration directory
   in place of the host's usual ReaR configuration. ReaR runs unattended,
   without access to the terminal's input.
2. Mount a separate backup disk and check the mount before each run. Its
   filesystem must stay out of both ReaR's file backup and its disk layout,
   and the stored images must not be reachable through another captured path.
   By default ReaR leaves out filesystems mounted below `/mnt`, `/media` and
   `/run`, such as one at `/mnt/backup`. A disk mounted elsewhere can be
   captured along with its older images, and recovery can then repartition it.
3. Use a private, trusted Linux filesystem with hard links, mode bits and
   executable scratch space. Allow room for both the compressed archive and
   the ISO plus ReaR's working files. Use a directory path with only ASCII
   letters, digits, slash, dot, hyphen and underscore.
4. Stop writers or make application-consistent exports first. ReaR reads live
   files. Changes and unreadable files can produce warnings even on success.
5. Choose a fresh absolute filename and run as root.

```sh
sudo hodd iso --output /mnt/backup/server-2026-12-23.iso
```

Check ReaR's log under `/var/log/rear` for omissions and warnings. Compare
`/var/lib/rear/recovery/mountpoint_device` with the filesystems you need, and
check that the backup disk is absent there and commented out or absent in
`/var/lib/rear/layout/disklayout.conf`. ReaR selects local filesystems from
its recovery layout and applies its default exclusions. Check separate
volumes carefully, especially mounts under `/mnt`, `/media` and `/run`. Back
up network shares separately. Hodd excludes only its current staging
directory.

Hodd checks the `REAR-ISO` label and a bootable El Torito entry for the
firmware this host booted with, UEFI or BIOS. ReaR can omit the UEFI entry
when the EFI system partition is not mounted at `/boot/efi` or `/boot`. Hodd
then streams `/backup/backup.tar.gz` from the finished ISO through GNU tar
before publishing the file with mode 0600. Existing files are never replaced.
These checks cannot establish that the server will boot or that all needed
data was captured. Treat the unencrypted ISO as sensitive and keep a protected
copy off the host.

## Interrupting a capture

Ctrl-C or SIGTERM asks ReaR to stop and waits for its cleanup. After a single
signal, exit code 130 means nothing was published. A signal that arrives once
publication has started is ignored. A second signal ends hodd at once, also
with 130 and possibly after publication, and leaves ReaR to finish its cleanup
alone. Exit code 0 means the ISO was checked, published and synced to disk. If
only the final directory sync fails, hodd reports an error although the checked
ISO is already in place.

A failed or interrupted run can leave a `.hodd-*` directory beside the output.
Treat it as sensitive. Check for active processes and mounts inside it before
removing it.

## Test a restore

1. Use an isolated VM with networking disconnected, matching firmware mode
   and empty virtual disks at least as large as the originals. Attach only
   the test disks and the ISO as a virtual optical drive. Keep the ISO
   attached throughout recovery.
2. Boot from the ISO and select the interactive ReaR rescue system. Log in
   as root. Check disk identities and sizes with `lsblk`.
3. Run `rear recover`. **Recovery can erase the selected disks.** Review the
   layout and any suggested device mappings before proceeding. Stop if the
   target is uncertain. Keep any required disk encryption keys separately.
4. After successful recovery, detach the ISO and boot from the restored
   disks. Verify mounts, ownership, permissions, extended attributes,
   application data and services before relying on this backup. Keep the
   recovered host isolated while the original still has the same identity.

See the [ReaR configuration guide](https://relax-and-recover.org/rear-user-guide/basics/configuration.html)
for the embedded ISO backup method.
