# Hunt: crates/hodd-source

Scope: the whole hodd-source crate (walk, resolver, roots, excludes, FilesNotToBackup,
reparse classification, mode, winattrs, sys/unix, sys/windows), followed into
hodd-repo's archiver (`archiver.rs`, `archiver/file_archiver.rs`, `archiver/parent.rs`)
and the supervisor's FilesNotToBackup plumbing (`crates/hodd/src/supervisor.rs`).

Findings are ordered by severity. Each names the claim it breaks.

---

## 1. Unix setuid, setgid and sticky bits are stored as raw octal bits, not Go `FileMode` bits

Where: `sys/unix.rs`, `lstat`: `let perm = m.mode() & 0o7777;` then `mode: go_type | perm`.

Claim broken: `mode.rs` says it is "Go `os.FileMode` encoding, as restic stores `mode`",
and `Stat::mode` is documented as "Go `os.FileMode` encoding". The central contract is
that a repository restores with stock restic.

Go's `FileMode` has no meaning for bits 9 to 11 (`0o7000`). Go maps `S_ISUID` to
`ModeSetuid` (`1 << 23`), `S_ISGID` to `ModeSetgid` (`1 << 22`) and `S_ISVTX` to
`ModeSticky` (`1 << 20`). restic stores `fi.Mode()`, so a setuid binary is
`0o4755` in POSIX terms but `ModeSetuid | 0o755` in a restic node. hodd writes
`0o4755` as a raw number. On restore, restic calls `os.Chmod(path, mode)`. Go's
`syscallMode` keeps only `Perm()` (`0o777`) plus the three Go flag bits, so hodd's raw
`0o4000`, `0o2000` and `0o1000` are silently dropped:

- setuid and setgid executables restore without the bits;
- sticky directories (`/tmp`-like shared dirs) restore without the sticky bit;
- setgid directories (group inheritance) lose it;
- `restic ls -l` and `restic diff` show modes that differ from a stock restic
  snapshot of the same tree.

Fix: translate `S_ISUID`, `S_ISGID` and `S_ISVTX` into Go's flag bits, mask `perm`
to `0o777`, and add a test with a setuid file and a sticky directory checked against
restic's encoding (the interop test could prove it end to end with `restic restore`).
Only Linux runs are affected (the Windows mode is synthesized), but Linux runs are
described as supported.

---

## 2. A crossed mount folder is recorded with the target volume root's metadata

Where: `source.rs`, `ShadowWalk::mount`: for `Resolved::Read(read)` the node's `Stat`
is replaced by `self.stat(&original, read, None)`, a stat of the mapped shadow volume's
root, and `dir()` emits that as the node at the mount folder's original path.

Claim broken: the walker's module doc says the walker "switches volumes while retaining
the original paths". It also says Windows metadata is attached "from the handles it
opened" and encoded "exactly as restic does". The node at `C:\Data\M` should describe
the mount folder `M`. Instead it carries another object's metadata:

- `windows.file_attributes` of a volume root. These normally include `HIDDEN | SYSTEM`
  (0x16 on a root). Stock restic hands the mask to `SetFileAttributes` on restore, so
  the restored `M` becomes a hidden system folder.
- `windows.security_descriptor` of the target volume root (its DACL and owner), not
  the mount folder's. A restore puts the volume root's ACL on `M`.
- `windows.creation_time`, mtime and ctime of the target root.

The blocked branch (`st.blocked_mount()`) keeps the mount folder's own stat, but that
stat was taken as a `MountPoint`, so `stat_full` read no SD and no EAs for it
(`with_sd` excludes `MountPoint`). A blocked mount is then restored as an ordinary
directory with only an inherited ACL. This also breaks "Windows ACLs" in the project
description: a directory node is supposed to carry its ACL.

Fix: always build the node from the mount folder's own handle, and read its SD and EAs
even when it is a mount point that will be emitted as a directory. Use the target
volume's root only as the place to list from (identity-checked as it is now).

---

## 3. FilesNotToBackup non-recursive wildcards prune whole subdirectory trees

Where: `fntb.rs`, `entry_to_globs`, together with the walker's pruning
(`ShadowWalk::visit`: `is_excluded` runs on directories as well as files, and an
excluded directory is never descended).

Claim broken: the `fntb.rs` module doc says only `/s` means "and in all
subdirectories". It maps `dir\*.tmp` to `dir\*.tmp` with the note "`*` does not cross a
separator", and maps `dir\*` / `dir\*.*` without `/s` to `dir\*` with the same intent.
The Microsoft semantics it cites describe file names in that directory.

The glob also matches *directories* directly in `dir`. The walker excludes and prunes
them, so `dir\*` (no `/s`) removes every subdirectory of `dir` and everything below it.
That is exactly the recursive exclusion that `/s` is supposed to opt into. Likewise
`dir\*.tmp` prunes a subdirectory named `x.tmp` with its whole subtree, and
`dir\**\*.tmp` (the `/s` form) prunes every directory anywhere below whose name ends in
`.tmp`. The same applies to `$UserProfile$` entries, which expand to every profile.

Fix: give globs a "files only" flag (carried from FilesNotToBackup, and arguably for
user globs too) that the walker checks only for non-directory entries. Or emit
directory-safe patterns and test against a tree that has both a file and a
subdirectory matching the wildcard.

The same mismatch exists in the documented user-glob semantics. `excludes.rs` says "The
walker prunes excluded directories", which is consistent for user globs. The only
contradiction is with the FilesNotToBackup mapping, whose source has
file-name-only semantics.

---

## 4. A root that is a junction or symlink is silently backed up as a link

Where: `source.rs`, `root` then `visit` then `visit_stat`, with `is_root = true`:
`Kind::MountPoint` skips resolution (`!is_root && ...`). A non-volume junction then
falls through to `(NodeType::from_link(target), None)` with no note at all. A
`Kind::Symlink` root (Linux, or a Windows symlink root under live reads) is also
recorded as just a link.

Claim broken: the walker's own rule for roots, stated twice in `visit_stat`: "An
explicit root that cannot be listed is not a backup of it" (`OpaqueDir`) and "An
explicit root whose content is not read is not a backup of it" (`MetadataOnly`). Both
of those are entry errors. A configured root that is a junction, say
`D:\Shares\Timpex -> E:\Timpex`, yields a snapshot with one symlink node and zero
errors. The run reports success while backing up none of the data. Only a *volume*
mount gets even a `BlockedMount` warning.

The comment in `root()` assumes VSS discovery refuses reparse-point roots. That covers
`vss = required`, but not live reads (`vss = off`, the `preferred` fallback, `--no-vss`)
or Linux.

Fix: make a link root an entry error, like the other unread-root cases. Alternatively,
if following a root link is wanted, resolve it explicitly and say so in the docs.

---

## 5. Windows-shaped roots are accepted on Linux and walked as cwd-relative paths

Where: `roots.rs`, `parse_one`: on `RootGrammar::WindowsOrUnix`, any string not
starting with `/` goes through `hodd_vss::path::parse`, which yields
`PathBuf::from("C:\\data")`. On Linux that is a *relative* single-component path.
`ShadowWalk::root` validates the drive prefix only under `#[cfg(windows)]`, and
`LiveResolver` returns the path unchanged off Windows.

Claim broken: the `roots.rs` doc says "Off Windows, absolute Unix paths are also
accepted so the walker can be tested on Linux". `parse_roots` presents the result as
validated roots. On a Linux run, `C:\data` is either stat'ed relative to the worker's
cwd (backing up whatever is there, under a relative snapshot path) or fails as
NotFound. Either way it is not rejected at config time. `original.parent()` of
`C:\` on Linux is `Some("")`, so the volume-root branch is not taken either.

Fix: on a non-Windows host, reject Windows-shaped roots in `parse_roots` (or convert
nothing and require `/`).

---

## Smaller observations and smells

- **Entry-name validation error lands on the parent's path.** In `ShadowWalk::next`, a
  listing entry that is not a single `Normal` component produces `failed(&frame.original, ...)`.
  The error names the directory, which has already been emitted successfully, rather
  than the bad entry, so the status and journal attribute it to the wrong path. That is
  harmless to tree building (the archiver only reports errors), but misleading.

- **`PrefixResolver::block` doc vs walker.** It says a block on an ordinary directory
  "has no effect there". That is true of the walker. However, `check-config`-style
  tooling that asks the resolver directly would see a block that the walk ignores.
  Not a defect today, just a trap.

- **Glob with a trailing separator never matches.** `D:\Timpex\Temp\` normalises to
  `d:/timpex/temp/`, whose final literal is `/`, and no walked path ends in `/`. This is
  silently a no-op exclude. `check-config` would show it compiled. It is consistent with
  globset, but nothing warns. This is a usability gap, not a defect against a stated
  claim.

- **Windows EA read cap.** `extended_attributes` stops doubling at 1 MiB and then turns
  `STATUS_BUFFER_OVERFLOW` into an error. NTFS caps EAs at 64 KiB, so this is
  unreachable on NTFS. On ReFS or another filesystem it is a warning, not silent loss.
  Fine as is.

- **`Frame` memory.** As documented, each active ancestor keeps its whole sorted
  listing. A single directory with millions of entries is held fully in memory twice
  over during sort. This is documented as a choice, not a defect.

- **Parent matching across a reparse-class change.** A file that moves between `File`
  and `FilterFile` (for example when dedup optimises it) keeps the same size and mtime
  and is matched to the parent's content. That is correct because the logical bytes
  are the same. Noted only because it depends on the filter serving identical bytes,
  which is "unproven until run on Windows" per `sys/windows.rs`.

No defects found in: `dirinfo` and `le_cursor` bounds, `parse_full_ea`,
`winattrs::to_generic` encoding, `reparse::classify` and `PROVIDER_STATE` masking,
`FileId::inode` folding, SACL fallback reporting, the identity checks between stat and
open on both platforms, the size-limit and marker exemptions for roots, and archiver
handling of stat-vs-read size drift (`file_archiver.rs` stores the bytes actually
read).
