# Image the Windows OS volume

For one-shot capture and disk assembly, run once from an elevated console on
the source server. Give each image a new
name in an existing private local NTFS directory, preferably on another disk.
Use ASCII directory names for DiskPart and avoid square brackets in the path.

```powershell
hodd image --output 'E:\Images\server.vhdx' --exclude '\Custom\Nested\OneDrive*' --exclude '*.bak'
```

The output is a standalone dynamic GPT disk for a UEFI VM. It contains
Windows and files from C: only. Other volumes, the source EFI and recovery
partitions and the VM configuration are outside this operation. Keep separate
backups of application data and excluded files. The command uses its own
exclusions, independent of scheduled backups and the restic repository.

## Capture on a server with limited space

Use two elevated sessions. On the source, write a compressed WIM directly to
a private SMB share outside the restic repository. Use a unique filename.

```powershell
hodd image capture --output '\\nas\images\server.wim' --exclude '*.bak'
```

The source still needs space for VSS changes and DISM scratch files. Neither
the WIM nor the virtual disk is staged on C:. The account needs permission to
create, rename and delete files in the destination directory. An interruption
can leave a `.hodd-<guid>.wim` on the share and a `.hodd-<guid>` directory in
`%ProgramData%` containing a link to the shadow. Never follow that link during
cleanup. Check the capture exit code before using the published file.

On a separate Windows helper with read access to the trusted WIM, build the
disk on local NTFS. This step uses index 1 and takes no snapshot. It also
accepts a local WIM if you have already transferred the file.

```powershell
hodd image build --input '\\nas\images\server.wim' --output 'E:\Images\server.vhdx' --size-gib 256
```

Choose the virtual capacity for the expanded files, boot partitions and free
space for Windows. The example uses 256 GiB. The compressed size cannot tell
you how much space Windows needs. The helper leaves the WIM intact. Protect
completed images from changes by the source account before using them.

## Requirements and space

- Use x64 Windows Server and x64 PowerShell 7.2 or later installed at
  `%ProgramFiles%\PowerShell\7\pwsh.exe`. Use a DISM version supporting the
  captured Windows version and extended attributes on both machines.
- Capture needs healthy VSS writers and Windows at `C:\Windows`. Disk assembly
  needs the Windows Storage module, DiskPart, reg, BCDBoot and two free drive
  letters. Use an existing private ASCII directory for the VHDX.
- For one-shot imaging, allow space for the compressed WIM and populated VHDX
  together, plus VSS changes. The virtual capacity is the C: volume size
  rounded up to MiB plus 1 GiB. Exclude previous images stored on C:.
- Protect the share, staging files and disks against unauthorized reads and
  writes. Use separate access from the append-only backup service. These
  images can contain credentials. Source BitLocker protection does not transfer.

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

The storage driver for the target controller must start at boot. Hodd does
not change which drivers start. For Hyper-V, boot a **copy** of the VHDX
as the first and only disk on a new Hyper-V
Generation 2 VM. Disconnect its network adapters before power-on. The guest
retains the server's identity, services and scheduled jobs. Verify startup,
logon, C: and required applications in isolation before planning recovery.
Hardware-specific drivers, TPM-bound keys and services requiring other disks
can affect recovery.

## Isolated KVM boot trial

For a source already running on KVM, record its disk controller and bus before
capture. VirtIO SCSI and VirtIO block need different Windows drivers. Match the
source configuration for the first trial. Converting a disk does not install
or enable drivers. A working KVM guest may lack a boot-enabled Hyper-V storage
driver.

With the VHDX detached and protected from changes, create a disposable copy
on a trusted Linux host. Use a fresh private directory. Check the exit status
of [qemu-img](https://www.qemu.org/docs/master/tools/qemu-img.html) before
continuing.

```sh
mkdir -m 700 boot-test &&
  qemu-img convert -p -f vhdx -O qcow2 server.vhdx boot-test/server.qcow2 &&
  qemu-img compare -f vhdx -F qcow2 server.vhdx boot-test/server.qcow2
```

1. Create a new x86-64 guest with UEFI (OVMF), a fresh variable store and
   no network adapters. Attach only the qcow2 copy, using the recorded
   controller and bus. Allow the VM account access only to the test copy.
2. Boot from the new EFI partition. Record firmware settings, disk controller
   and any startup errors. If Windows cannot access its boot device, check the
   controller and boot driver before changing anything in the guest.
3. Verify console logon, Windows on C:, required applications and the markers
   below. Record the results and keep the guest isolated through shutdown.
   A successful disk comparison alone does not demonstrate bootability.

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
