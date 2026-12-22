# Boot a copy of a Windows server in Hyper-V

Run once from an elevated console on the source server. Give each image a new
name in an existing private local NTFS directory, preferably on another disk.
Use ASCII directory names for DiskPart and avoid square brackets in the path.

```powershell
hodd image --output 'E:\Images\server.vhdx' --exclude '\Custom\Nested\OneDrive*' --exclude '*.bak'
```

The output is a standalone dynamic GPT disk for a Generation 2 VM. It contains
Windows and files from C: only. Other volumes, the source EFI and recovery
partitions and the VM configuration are outside this operation. Keep separate
backups of application data and excluded files. The command uses its own
exclusions, independent of scheduled backups and the restic repository.

## Requirements and space

- Use x64 Windows Server with Windows installed at `C:\Windows`, VSS writers
  healthy, and the Hyper-V guest storage drivers available in Windows.
- Install x64 PowerShell 7.2 or later at `%ProgramFiles%\PowerShell\7\pwsh.exe`.
  The source needs the Windows Storage module, DISM with extended attribute
  support, DiskPart, reg and BCDBoot. Leave two drive letters free.
- Allow space for a temporary compressed WIM and the populated VHDX together,
  plus VSS changes while the source stays online. The virtual disk capacity
  is the C: volume size rounded up to MiB plus 1 GiB. Previous images stored
  on C: can become part of the next capture. Exclude their directory explicitly.
- Protect the destination and its parent directories against untrusted access.
  Both the staging files and disk can contain credentials and private data.
  Source BitLocker protection does not transfer to the image.

## What gets left out

The capture omits PST and OST files anywhere and names starting with
`OneDrive` directly under each profile directory in `C:\Users`. This includes
`OneDrive - Company`. Use `--exclude` for relocated profiles, renamed sync
folders and nested or custom sync roots. Standard DISM exclusions cover paging,
hibernation, system volume information and the offline files cache. The
root recycle bin is also omitted.

Each additional `--exclude` supplies one
[DISM exclusion](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/dism-configuration-list-and-wimscriptini-files-winnext?view=windows-11).
Use backslashes and omit the drive. A leading backslash anchors a pattern to
the volume root, as in `\Data\Exports`. Use `*.bak` to match a filename
across directories. Keep wildcards in the last path component. Excluding
system files can prevent startup.

## Capture and recovery

Hodd captures a writer-coordinated VSS snapshot into a WIM, applies it to a
new NTFS partition and clears the copy's persistent drive mappings so Windows
can assign C: on first boot. BCDBoot creates a new UEFI boot environment.
Hodd checks for boot files and detaches the disk before publishing it without
overwriting an existing file. An interruption can leave a `.hodd-<guid>`
directory beside the output. Check for a loaded `HKLM\Hodd_<id>` hive and
an attached staging disk before cleaning up. Remove only resources identified
as belonging to the interrupted run.

Boot a **copy** of the VHDX as the first and only disk on a new Hyper-V
Generation 2 VM. Disconnect its network adapters before power-on. The guest
retains the server's identity, services and scheduled jobs. Verify startup,
logon, C: and required applications in isolation before planning recovery.
Hardware-specific drivers, TPM-bound keys and services requiring other disks
can affect recovery.

## Disposable VM smoke test

The backend has mock tests in `pwsh -NoProfile -File scripts/test-image.ps1`.
A real Windows capture and boot are still required to verify the result.
On a disposable source with an empty E:\Images directory, run as administrator:

```powershell
$files = @(
    'Users\ImageTest\OneDrive\omit.txt',
    'Users\ImageTest\OneDrive - Company\omit.txt',
    'Custom\Nested\OneDrive - Team\omit.txt',
    'ImageTest\nested\omit.PST',
    'ImageTest\omit.ost',
    'ImageTest\omit.bak',
    'ImageTest\keep.txt',
    'ImageTest\OneDriveSetup.exe'
)
foreach ($file in $files) {
    New-Item -ItemType File -Path "C:\$file" -Force -Value 'image test'
}
hodd image --output 'E:\Images\server.vhdx' --exclude '\Custom\Nested\OneDrive*' --exclude '*.bak'
if ($LASTEXITCODE) { throw 'Capture failed' }
```

Repeat the image command with the same name and verify it fails without
changing the disk. Boot a copy as above. In the guest check that both
`keep.txt` and the test `OneDriveSetup.exe` contain the marker and that all
six `omit` files are absent. Verify the original files remain on the source.
