# hodd: design

Backup tool for the Windows servers. Requirements: `~/Projects/mgmt/docs/backup-tool-research.md`
§3, option B in §7, deployment in §8. The VSS requester is designed separately in
[design-vss.md](design-vss.md) (`hodd-vss`); this document only uses its public API.

Guiding goal: **repositories stay restic format so restic can restore them.**

Every substantive decision here was argued with codex (read-only reviewer) over three
rounds; §13 records the disagreements and how they were resolved. File references point
into `research/` (rustic_core 0.14.0, restic, rest-server) unless they name a hodd crate.

## 1. Shape: a binary on its own fork of rustic_core

hodd is its own binary. Its repository layer is `crates/hodd-repo`, a hard fork of
`rustic_core` 0.14.0 plus `rustic_backend` 0.8.0's local backend (provenance in that
crate's README). The fork does not track upstream and nothing is offered back (owner's
ruling, 2026-12-11: upstream carries a large backlog of open issues, PRs and RUSTSEC
advisories). hodd is not a fork of rustic (the CLI), and not a shim that runs
restic/rustic. The extension points below were found in rustic_core and carried over.

The extension point, from the code:

- `Repository::archive(&self, opts: &BackupOptions, src: &R, snap: SnapshotFile,
  backup_paths: &[PathBuf])` (`rustic_core/crates/core/src/repository.rs:1711`) is public
  and generic over `R: ReadSource` (`backend.rs:549`). Present since 0.12 ("make backup
  generic over a ReadSource", #518).
- `ReadSource` has two methods: `size()` and `entries()`, an iterator of
  `RusticResult<ReadSourceEntry<Open>>`. `ReadSourceEntry { path, node, open }` has public
  fields. The source decides the **path recorded in the snapshot** (tree placement), the
  **`Node`** (name and metadata), and the **`ReadSourceOpen`** that yields a `Read`. So
  hodd can read `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN\...` and record
  `C:\...`, for any number of volumes. `--as-path` is not needed. It only supports one
  path and does a prefix rewrite (`archiver.rs:169`).
- `backup_paths` becomes `snapshot.paths` (used for parent grouping) and must be
  non-empty (core indexes `[0]`). hodd keeps `backup_paths`, entry paths and node names
  consistent.
- `Node`, `NodeType` and `Metadata` are public via `rustic_core::repofile`
  (`repofile.rs:157`).
- Drive prefixes become a top-level `C` tree node (`blob/tree.rs:440` `comp_to_osstr`).
  restic uses the same layout (`/C/Users/...`).
- Per-entry scan/read errors are counted, not fatal: `SnapshotSummary.error_count`
  (`report_source_error` in `archiver.rs`). Repository-side errors (a failed pack write)
  are fatal and stop the backup.
- `Credentials::password(&str)` is public, so a password decrypted in-process never
  touches argv, env or a plain file.

Why not the alternatives:

- **Shim:** restic already does VSS, Windows metadata and `--password-command`. That is
  option A, which runs today. A shim around rustic would still lose ACLs. hodd earns its
  maintenance cost through control of traversal, recorded paths, metadata, orchestration
  and status, and none of that is available from outside a child process.
- **Fork rustic (CLI):** we would carry its config/profile/TUI surface and rebase it
  forever. The core work (Windows source, generic attributes, locks) lives in the
  repository layer either way. The only CLI piece we want is hooks
  (`rustic/src/config/hooks.rs`, about 130 lines), and we reimplement it.
- **Depend on rustic_core from crates.io:** M1/M2 needed no core change, but M3 needs
  `generic_attributes` (§3) and M4 needs locks (§7). These were first carried as a
  `[patch.crates-io]` meant to go upstream; the core is now forked instead (above, §9).

## 2. Reading the source: `hodd-source`

hodd implements its own `ReadSource` (`ShadowSource`) instead of wrapping `LocalSource`,
because `LocalSource`:

- opens with plain `File::open` (`backend/ignore.rs:237`), so SeBackupPrivilege does not
  bypass DACLs;
- fills no Windows metadata (`backend/ignore/mapper.rs:249-277`: `None`/0 everywhere);
- matches excludes against the walked path (`ignore.rs:142`), which would be the shadow
  path, not `C:\...`;
- skips every depth-0 directory (`ignore.rs:311-314`), which loses the metadata of a
  subdirectory root;
- has an open type `OpenFile(PathBuf)` with a private field, so it can't be reused.

`ShadowSource`, its resolver interfaces and the open-handle representation are defined in
`crates/hodd-source/src/source.rs` and `crates/hodd-source/src/resolve.rs`; platform-specific
file operations live under `crates/hodd-source/src/sys/`. Those files own the current fields
and signatures.

The walker works in **original-path space**. It resolves each root and each mount point
through the `Resolver`; an entry the snapshot shows as an ordinary directory is read from
where its parent led, whatever the mapping says about its path. So a planned mount folder
replaced by a directory before the snapshot is backed up from the parent volume. Mount
crossing, skipped volumes and `Blocked` edges come from hodd-vss (`MountPolicy::{Include,
Block}`, design-vss.md §6.2). When the result for a mount point is `Blocked` at that mount
point, hodd records the mount folder as an empty directory, does not descend, and adds a
warning to status; a block that sits at an ancestor (an ordinary directory in the
snapshot) does not reach it. A `Blocked` root is an error that counts towards exit 3.
`Outside` can't happen for paths under a root and is treated as a bug.

A mount point below a root is crossed only through the resolver: when the verified shadow
mapping redirects its path, the walker stats the mapped shadow directory (it must be a
directory) and descends there, keeping the original path. The walker never opens the
reparse point's own target. A mount the mapping blocks is recorded as an empty directory
with its reparse attribute cleared and a status warning. On link fallback, a volume mount
folder gets a status warning that its contents were skipped. An ordinary junction falls
back to a link without a mount warning.

The walker accepts only local drive-absolute roots: a root with a device-namespace,
verbatim (`\\?\`) or UNC prefix is refused before it reaches the resolver, and a
directory entry that is not a single file-name component is an error. The archiver in
hodd-repo applies the same prefix guard to backup roots before they enter snapshot
metadata and to every source entry.

Every per-entry scan failure the walker yields carries the entry's logical
(original-path) location: hodd-repo's `ReadSourceError` makes the path a required field,
so the archiver's error report names the file without relying on optional error context.

**Iterator contract** (from `archiver/tree.rs:83-119` and `archiver/parent.rs`):
depth-first, each subtree contiguous, a directory before its descendants, logical paths
unique, siblings ordered by the same `OsStr`/`Path` comparison the parent cursor uses.
Traversal and parent lookup use this native sibling order; serialized trees are written
ordered by decoded name bytes, as restic orders them, and duplicate names are rejected.
Before a run, the supervisor rewrites each root to its on-disk casing
(`hodd_source::canonical_roots`): component by component it reads the directory entry's
own name (`FindFirstFileW` on the path so far, which reports a junction's own entry and
does not follow it) and takes that name when it differs from the configured one only in
letter case. From the first component whose lookup fails or whose on-disk name differs by
more than case (an 8.3 alias, say), the configured spelling is kept for the rest of the
path. Drive roots are left alone. The corrected list is re-sorted and checked for overlap
a second time, lexically and then by file id, because two roots that differed only in
case collapse to the same path. This one list is what VSS, the walker, hooks, parent
selection and `snapshot.paths` see; `vss-test` and `check-config` use it too, so a probe
matches a run. Because parent selection requires the same paths, a snapshot whose
recorded path spelling changes (a configured spelling corrected, or a directory renamed
in case) starts a new parent lineage: the first such run reads every file in full.
Consequences:

- Roots are parsed with hodd-vss's `path::parse` (rejects relative, UNC, ADS, DOS device
  names; drive letter case-folded, other components exact, so case-sensitive directories
  stay correct). **Overlapping roots are rejected**. A lexical check catches the obvious
  overlaps at config time. On Windows, at run time, the file id of every root and of its
  ancestors is compared (see "File identity" below), which catches aliases (junctions, mount folders,
  8.3 names) that string comparison can't see. Overlaps are never coalesced. As built:
  `hodd_source::check_aliases`, run by the supervisor before anything else; the ids come
  from opening each root and each ancestor with the OS resolving links (on Unix
  `stat`, so the check also runs, and is tested, on Linux with symlinks). A root's chain
  holds both its lexical ancestors (the configured path's parents) and the ancestors of
  its resolved path, so a root that is a link into another root is caught even when no
  configured parent refers to that root. When a root or one of its ancestors can't be
  resolved, the supervisor warns that the alias check for that root is incomplete;
  overlap detection uses whatever ids it did collect. An incomplete check is a warning,
  not an error. An alias is exit 1.
- A subdirectory root (`D:\Shares\Timpex`) is emitted as a dir entry before its children,
  so its ACL is kept. A drive root (`C:\`) is left to the synthesised `C` node. Test this
  representation explicitly. Like restic, volume roots get no generic attributes.
- Walk: an own recursive walker, not `ignore::WalkBuilder` (that walks one physical tree
  and can't switch volumes mid-walk through the resolver). It enumerates each directory
  through the opened-handle backend in `crates/hodd-source/src/sys/`, sorts names in the
  parent cursor's order, and applies exclusions to the **original** child path before
  descending or emitting. A selected root is exempt from glob, `if-present` marker and
  size exclusions; those exclusions apply to entries below it. `crates/hodd-source/src/source.rs`
  owns this policy.

**Reparse points.** Never followed. Windows reparse classification is based on handle
metadata; its implementation lives in `crates/hodd-source/src/sys/windows.rs`.

- `IO_REPARSE_TAG_SYMLINK` → `NodeType::Symlink` with the target;
- `IO_REPARSE_TAG_MOUNT_POINT` → the resolver controls crossing and blocking as above,
  except that a recall attribute on the mount point vetoes crossing: it is recorded as a
  link with a warning.
  On link fallback, the walker classifies a substitute name that names a volume GUID
  root as a volume mount folder and emits the warning. Both volume mount folders and
  ordinary junctions use the print name as the symlink target when available. Live reads
  always take the link fallback. How restic represents junctions has to be checked
  against a restic-made fixture before M3;
- data-transparent filter tags on a file (`IO_REPARSE_TAG_DEDUP` for Data Deduplication,
  `IO_REPARSE_TAG_WOF` for CompactOS/WIM backing) → a normal file node with the logical
  bytes. The content handle is opened as usual (no-follow), checked for the stat'ed id and
  the same tag, then reopened with `ReOpenFile` from that handle without
  `FILE_FLAG_OPEN_REPARSE_POINT` so the filter serves the data, and checked again. A
  reopen the filter cannot serve is a counted error, never a raw-stream read. Unproven
  until run on Windows: that both filters engage on that reopen, live and through the
  shadow, checked byte for byte against a conventional read of a nonzero fixture;
- cloud placeholders (`IO_REPARSE_TAG_CLOUD*`, or `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` /
  `RECALL_ON_OPEN`) → metadata only, content never opened (no hydration). This check is
  independent of the `onedrive` preset. A recall attribute vetoes any read, descent or
  mount crossing whatever the tag, and never authorises one. `RECALL_ON_DATA_ACCESS` and
  the tag are read from the entry's handle. `RECALL_ON_OPEN` is documented as reported by
  enumeration only, and on a handle the same bit is `FILE_ATTRIBUTE_EA`, so it is never
  read from a handle (nor recorded from one): it comes from the parent's
  `FileFullDirectoryInfo` record for a child, and from `FindFirstFileW` on the path for a
  root or a crossed mount's target (none for a volume root, and a failed lookup gives no
  veto). Metadata handles are opened with no-recall (`FILE_OPEN_NO_RECALL`,
  `FILE_FLAG_OPEN_NO_RECALL`). The veto is best effort: a recall state that appears after
  the stat is seen at the content or listing open only through the handle's tag and
  `RECALL_ON_DATA_ACCESS`, and those opens do not use no-recall, so the filters serve
  their bytes. Unproven until run on Windows: which enumeration and handle queries report
  which bit, on NTFS with an EA-bearing file and directory and under a cloud provider;
- any other tag → metadata only, with a warning.

"Metadata only" keeps the entry's kind. A file is a file node with empty content
(rustic_core requires content for file nodes). A directory is a directory node with no
children and is never listed: listing a cloud directory can make the provider populate
the namespace over the network, and an unknown tag's semantics are unknown. Each gets a
status warning, and a root that would be recorded this way is an error. Entries recorded
as a plain file or directory (filter-backed files, unread files and directories, blocked
mounts) drop
`FILE_ATTRIBUTE_REPARSE_POINT`, `OFFLINE`, `RECALL_*`, `PINNED` and `UNPINNED` from their
recorded attributes, since stock restic applies the recorded attributes on restore to an
object that has no reparse payload or provider.

**Live reads (no VSS) and races.** A shadow copy is immutable, so there is no TOCTOU
there. On a live volume a directory could be swapped for a junction between enumeration
and open. The earlier M1 live-read design relied on an open-reparse-point open and a file-id
comparison; a mismatch counted as an entry error. The full fix, M2
(before `vss = "preferred"` fallback is allowed in production), is handle-relative
traversal: each directory is opened by `NtCreateFile` relative to its validated parent
handle (`OBJECT_ATTRIBUTES.RootDirectory`, `FILE_OPEN_REPARSE_POINT`), its tag is checked
before descent, and files are opened relative to that handle.

As built (M2, `hodd-source/src/sys/windows.rs`): a walker frame holds its directory
handle (`FILE_LIST_DIRECTORY`, no-follow). Enumeration is
`GetFileInformationByHandleEx(FileFullDirectoryInfo)` on that handle (the buffer parser,
`dirinfo.rs`, is portable and tested on Linux; the struct offsets are checked at compile
time). Each child is stat'ed through its own `NtCreateFile` relative to the parent handle
(`FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT`, case-sensitive name). A child
directory is opened relative to the parent with `FILE_DIRECTORY_FILE` and must still have
the stat'ed file id and no reparse attribute, else it is a counted error and is not
descended. A directory opened by path (a root, or a crossed mount's target) is held to the
id of its path stat the same way; only a synthesised volume root has no stat and gets the
kind check alone. File content is opened relative to the parent handle (`FILE_NON_DIRECTORY_FILE`)
and id-checked as before; the opened handle must also classify as the stat did (a plain
file, or a file under the same filter tag), so a tag or recall attribute that appeared
after the stat is a counted error rather than a raw-stream read. Path opens remain for
roots and crossed mounts in a shadow copy; every other directory is read where its parent
led. The same walk is
used through the shadow, where it is merely cheaper. On Unix the `*_at` calls are
path-joins (std has no `openat`); Linux only runs tests.

**File identity** (`sys::FileId`, every id check above and the alias check): on Windows
the 64-bit volume serial and 128-bit file id of `FILE_ID_INFO`. The legacy 64-bit
`nFileIndex` is no identity on ReFS (ids it cannot map all come back as one value), so it
is used only where `FileIdInfo` is unsupported on a FAT or exFAT volume, which have no
128-bit id and whose index Microsoft documents as best effort; anywhere else a failed
query is an error. Ids of the two schemes never compare equal. Unproven until run on
Windows.

**Metadata filled** from the entry's open handle using the information queries listed in
[`windows.rs`](../crates/hodd-source/src/sys/windows.rs)'s module header.
`mtime`, `atime`, `ctime` = NTFS ChangeTime, `inode` = the file id where it fits 64 bits
(every NTFS id), else a fixed nonzero fold of its 128 bits (ReFS, whose low half is the
parent directory's and so shared by siblings), `size`, `mode`. The stat `size` is only
the `larger_than` exclusion's input and the chunker's capacity hint: a file node that is
read stores the number of bytes read as its size, as restic does, so a file that changed
after its stat or a filter that served another length never stores a size its content
lacks (no warning is raised for the difference yet; a matched parent node keeps its own
size). The
mode is Go's `os.FileMode` encoding, as restic stores it: file `0o666` (`0o444` if
mode is Go's `os.FileMode` encoding, as restic stores it: file `0o666` (`0o444` if
read-only), directory `ModeDir` (`1<<31`) | `0o777`, symlink `ModeSymlink` (`1<<27`) |
`0o777`. The node type (`dir`, `symlink`) is separate in rustic's `NodeType`. Check
against a restic-made fixture. restic on
Windows leaves inode 0 and sets ctime = mtime (`restic/internal/fs/stat_windows.go:21`);
hodd collects the real values so its own parent matching is sound (§6.2).
`device_id` = the volume serial of the file id. Parent matching compares it by plain
equality (zero included), so a path that now lands on another volume rereads its files
even when file ids and times coincide. This assumes a shadow copy reports its origin
volume's serial, stable across shadow sets; if it does not, every run rereads all
content (dedup still holds). Unproven until run on Windows: query the same untouched
file live and through two successive hodd shadows, and check the second backup skips
its read.

**Long paths:** all resolved read paths are `\\?\`-prefixed. Original paths are only names.

**Not backed up:**

- **Alternate data streams.** restic has no node format for them. Its metadata collectors
  skip ADS paths (`restic/internal/fs/node_windows.go:95`, `:345`). Requirement §3.1 says
  "ADS where needed". This is an **open requirements gap** (§12), not solved by format.
- **Hard links.** The walker records the platform file link count in the node, but does not
  preserve hard-link relationships as shared files. Link-count collection is defined by
  the platform stat code under `crates/hodd-source/src/sys/`.

## 3. Windows metadata: restic generic attributes

restic's node (`restic/internal/data/node.go:107-108`):

```go
ExtendedAttributes []ExtendedAttribute                      `json:"extended_attributes,omitempty"`
GenericAttributes  map[GenericAttributeType]json.RawMessage `json:"generic_attributes,omitempty"`
```

Windows keys (`internal/data/node_windows.go:12-25`). Each value is `json.Marshal` of a
non-nil field (`node.go:470-488`); absent attributes are omitted:

| key | Go type | JSON value |
|---|---|---|
| `windows.creation_time` | `*syscall.Filetime` | `{"LowDateTime":u32,"HighDateTime":u32}`: low/high words of the 64-bit FILETIME (100 ns since 1601 UTC). `0x0123456789abcdef` → `{"LowDateTime":2309737967,"HighDateTime":19088743}` |
| `windows.file_attributes` | `*uint32` | JSON number |
| `windows.security_descriptor` | `*[]byte` | standard padded base64 of the binary self-relative SD |

Collection rules (`internal/fs/node_windows.go:344-378`, `sd_windows.go:16-65`): nothing
for volume roots; SD only for files and dirs. restic first tries the high flag set
(owner, group, DACL, SACL, label, attribute, scope, backup, protected/unprotected
DACL/SACL). On a privilege error it falls back to the low set (no SACL) once and for the
rest of the process. Windows EAs go into
the ordinary `extended_attributes` list (`ea_windows.go`) as name plus base64 value.

**What rustic_core has:** `Metadata.extended_attributes` (`backend/node.rs:272`, same
name/base64 shape), so **EAs need no core change**. `Node` (`node.rs:79`) has **no**
`generic_attributes` and no catch-all. Serde drops the key on read and can't write it.

**Why this can't be done from outside:** the archiver serialises a typed `Tree` of `Node`s
before hashing and packing (`archiver/tree_archiver.rs:163-196`). The only external route
would be to rebuild, hash, encrypt and repack trees and publish a second snapshot, which
duplicates the storage pipeline. Rejected.

**Core change (M3, "node: preserve generic_attributes"):**

```rust
// hodd-repo backend/node.rs, on Node (not Metadata)
#[serde(default, deserialize_with = "deserialize_default_from_null",
        skip_serializing_if = "BTreeMap::is_empty")]
pub generic_attributes: BTreeMap<String, Box<serde_json::value::RawValue>>,
```

- `RawValue` keeps each value's tokens as restic wrote them (the enclosing map is
  re-serialised). `serde_json::Value` would normalise unknown values. `RawValue` is not
  `Eq`/`Ord`, so `Node`'s derived `PartialEq/Ord` become manual impls that compare the
  map as `(key, raw str)` lexically. `null` and absent both mean empty.
- Opaque to the core: no Windows knowledge there.
- Without it, upstream rustic silently **drops** restic's Windows attributes in any
  command that deserialises and re-serialises trees (rewrite, repair, merge). `copy`
  copies tree blobs by id and is unaffected (`commands/copy.rs:118-168`).

**hodd side** (`hodd-source::winattrs`, pure Rust, tested on Linux):

```rust
pub struct WindowsAttributes {
    pub creation_time: Option<u64>,           // raw FILETIME
    pub file_attributes: Option<u32>,
    pub security_descriptor: Option<Vec<u8>>, // self-relative
}
impl WindowsAttributes {
    pub fn to_generic(&self) -> BTreeMap<String, Box<RawValue>>;
    pub fn from_generic(m: &BTreeMap<String, Box<RawValue>>) -> Result<(Self, Vec<String> /* unknown keys */)>;
}
```

`hodd-source::win::meta` (cfg(windows)) collects them: a metadata handle opened with
`READ_CONTROL | ACCESS_SYSTEM_SECURITY` (needs SeSecurityPrivilege) plus
`FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`, `GetSecurityInfo` high-first
with restic's fallback (counted in status, since a SACL-less backup should be visible), attributes and creation time from
`FILE_BASIC_INFO`, EAs via `NtQueryEaFile` (port of restic's `ea_windows.go`, BSD-2,
attributed).

**As built (M3):**

- Core change (in `hodd-repo`; first carried as a patch on rustic_core): the field above, placed
  between `meta` and `content`, which is where restic writes it, so a restic file or dir
  node re-encodes byte for byte (symlinks don't: rustic writes `linktarget` right after
  `type`, as before). Manual `PartialEq/Eq/PartialOrd/Ord` in field order. The insta
  snapshots of `archiver/tree.rs` gain the field; `serde_json` gets `raw_value`.
- Codec: `hodd_source::winattrs` (`WindowsAttributes::{to_generic, from_generic}` as
  sketched; `from_generic` errors only on a malformed known key, `null` counts as absent),
  plus `parse_full_ea` for the `NtQueryEaFile` buffer. rustic_core does not export its
  `ExtendedAttribute` type, so EAs are put into `Metadata::extended_attributes` by
  deserialising the restic JSON shape.
- Collection: in `hodd-source/src/sys/windows.rs`, not a separate `win::meta`. The stat
  handle itself (path open or `NtCreateFile` relative to the parent, both with backup
  intent) is opened with `FILE_READ_ATTRIBUTES | FILE_READ_EA | READ_CONTROL |
  ACCESS_SYSTEM_SECURITY`. `ERROR_PRIVILEGE_NOT_HELD` drops `ACCESS_SYSTEM_SECURITY` for
  the rest of the process (one status warning); `ERROR_ACCESS_DENIED` retries without it
  for that entry only (restic's removable-media workaround); a second access denial falls
  back to `FILE_READ_ATTRIBUTES` with a warning and no SD/EAs. `GetSecurityInfo` on that
  handle uses restic's high flag set, or the low set without the SACL. Creation time and
  attributes come from the `FILE_BASIC_INFO` the stat already reads. SD and EAs are taken
  for files, dirs and metadata-only entries (file or directory nodes), not for links, as
  restic.
- Deviation from restic: an SD or EA read failure is a status warning and the node is
  stored without it. restic fails the entry instead.
- The handles that open a directory for listing are opened for identity only and carry
  no metadata; the node's metadata comes from the stat handle.
- On Unix, nodes carry no generic attributes and no xattrs.
- Tests: codec and EA parser (unit, Linux); `hodd-source/tests/restic_windows_node.rs`
  decodes a restic-format tree fixture built from restic's own test SDs and re-encodes
  it byte for byte, except that node times come back as the same instant in UTC (hodd-repo
  writes node and index times in UTC, so tree bytes do not depend on the host's zone);
  the interop test checks that restic 0.20 lists and `cat tree`s hodd's trees.

**Restore** of these attributes: restic (`nodeRestoreGenericAttributes`,
`node_windows.go:191`) works as soon as the trees carry them. M3's acceptance gate is a
restic restore on Windows that reproduces DACL/SACL/owner, attributes, creation time and
EAs. A hodd restore that applies them is M6; `hodd-repo` carries no restore code, so M6
builds it, including the full index of data blob locations a restore reads through.

## 4. Configuration

One TOML file, default `C:\ProgramData\hodd\hodd.toml`. The ACL on the file and the
directory is SYSTEM + Administrators full control, inheritance off, set by the install
script. Keys are kebab-case like rustic.

```toml
[repository]
url = "rest:https://speilegg.<tailnet>.ts.net:8000/db/"
password-file = 'C:\ProgramData\hodd\repo-password.dpapi'
password-format = "dpapi"          # dpapi (default) | plain (restic text file; the tests use it)
host = "db"                        # snapshot hostname; default: machine host name, lower-case

[backup]
paths = ['C:\', 'D:\Shares\Timpex']
vss = "required"                   # required | preferred | off
vss-writers = "strict"             # strict | lenient | ["SqlServerWriter", ...]  -> hodd_vss::WriterPolicy
max-runtime = "6h"                 # whole run, including hooks and cleanup
cleanup-budget = "15m"             # reserved inside max-runtime
vss-cleanup-timeout = "5m"         # bound on complete()/abort()
no-start-after = "04:00-07:00"     # maintenance window on speilegg: refuse to start inside it (local time)
tags = ["hodd"]                    # "hodd" and "hodd-run=<uuid>" are always added

[exclude]
presets = ["windows-system", "user-caches", "onedrive", "pst", "sql-data"]
globs = ['D:\Timpex\Temp\**']
if-present = [".nobackup"]
larger-than = "50GiB"

[[hook]]
name = "sql-copy-only"
when = "before-snapshot"           # before-snapshot | after-success | always-after
command = ['C:\Program Files\PowerShell\7\pwsh.exe', '-NoProfile', '-NonInteractive',
           '-File', 'C:\ProgramData\hodd\hooks\sql-backup.ps1']
timeout = "1h"
on-failure = "abort"               # abort | warn
manifest = true                    # hook writes $HODD_MANIFEST: exact files it produced this run

[status]
file = 'C:\ProgramData\hodd\status.json'
event-log = true
```

- Snapshot host: `[repository] host` if set (an empty value is a load error), else the
  machine's physical DNS host name, lower-cased: on Windows
  `GetComputerNameExW(ComputerNamePhysicalDnsHostname)`, the name stock restic records
  (not the NetBIOS `COMPUTERNAME`, truncated to 15 characters, nor the DNS name a
  cluster node can report as the cluster's), on Linux the kernel host name. Parsing never
  reads it; `backup`, `init` and `check-config` resolve it. A name that cannot be read
  or is empty fails them rather than becoming a placeholder, because the host selects the
  parent chain (§6.2 step 5). A backup that fails this way ends after its journal start,
  with `"host": null` in its status, as does a run refused against the registered task
  limit, which is decided before the lookup (§6.5).
- Exclude globs are Windows paths. They are matched case-insensitively against the
  original path with `globset` after normalising `\` → `/`. Matching is pure string code,
  so it is tested on Linux.
- Commands are argv arrays, never shell strings, and must hold no secrets (event 4688 logs
  argv). The program (the first element) must be non-empty; an empty command is a load
  error, and a loaded hook always has a program to start. A hook starts from a cleared environment: only an allowlist of the supervisor's
  variables is passed through (the list lives in `crates/hodd/src/hooks.rs`), plus
  `HODD_RUN_ID`, `HODD_PHASE` and `HODD_RESULT`, and `HODD_MANIFEST` only for a hook with
  `manifest = true`; never the password. `HODD_RESULT` is set but empty for
  before-snapshot hooks; after hooks get the run's outcome as one of `ok`, `partial`,
  `failed` or `timeout` (`Outcome::hook_result` in `crates/hodd/src/exit.rs`). A hook runs with its run directory
  (`<state-dir>\runs\<run_id>`) as working directory, and `HODD_MANIFEST` is an absolute
  path. Each hook runs in its own process group (§6.1: a kill-on-close job on Windows,
  a process group on Unix), killed when the hook exits or is stopped, so processes it
  starts end with it. Work already handed to a service, such as a SQL Server backup, is
  not cancelled. A hook is bounded by the smaller of
  its timeout and what is left of the run; after a kill hodd waits a short, fixed grace
  for the exit, which can run past that remaining budget. Hook failures are logged by the
  supervisor at the severity the phase and `on-failure` give them.
- Manifest: a hook with `manifest = true` writes JSON `{"run_id": "...", "files":
  [{"path": "C:\\HoddStage\\sql\\Timpex.bak", "size": 123, "kind": "sql", "db":
  "Timpex"}]}` to `HODD_MANIFEST`. The hook knows which databases it was meant to back up,
  so a missing database is the hook's failure, not something a glob would notice. A
  missing or wrong-`run_id` manifest counts as a hook failure, as does an artifact path
  that is relative or that lies outside every configured backup root (compared
  component by component, case-insensitively on Windows; a path with `..` is refused).
  A stale manifest left from an earlier run is removed before the hook starts; if that
  fails, the hook is not started and counts as failed under its `on-failure` policy.
- Only `before-snapshot` hooks may set `manifest = true`; on an after hook it is a load
  error. Artifacts are checked by the worker in the committed snapshot (§5), which no
  file written after the snapshot can be in.
- `hodd check-config` validates the config, checks that the password file can be read
  under the calling account (it reads the bytes but does not decrypt or use them), prints
  the compiled excludes and tests given paths against them. It resolves the host
  directories (§4.1) as a backup on the same host would, so the host-rooted preset
  patterns it shows are the run's. Hooks are listed by name, phase, program, argument
  count and timeout; argument values are not printed. `--task-time-limit [--task-max-runtime DURATION]`
  instead prints the scheduled task's limit in whole minutes (§6.5), and
  `--event-source` prints the event log source name (§6.4); both print a single line for
  scripts.
- Glob anchoring: a pattern with a drive (`D:\...`) or a leading separator is absolute;
  any other pattern matches at any depth (`pagefile.sys` = `**\pagefile.sys`). `*` stops
  at a separator, `**` does not.
- Keys beyond the example: `[repository.options]` (backend-specific, string values: a
  `rest:` repository takes `timeout`, `http-connect-timeout` and `retry`; a local one
  takes `post-create-command` and `post-delete-command`; the accepted keys are defined in
  `crates/hodd/src/config.rs`). They are parsed into typed options at load, and an
  unknown key, a key of the other backend or a bad value is a load error naming
  `[repository.options]` and the key. `[backup] state-dir` (default: the config file's
  directory; holds `run.lock`, `runs.jsonl`, `runs\<run_id>\` hook logs and manifests,
  and the repository cache). Hook directories are disposable: at the
  end of each run hodd keeps the 30 run-id directories with the newest modification time
  (the current run's always among them) and removes the rest, so a hook must not keep
  anything it needs later in its working directory. A hook log has no size cap.
  A state directory serves exactly one repository: its journal is bound to the
  repository id the first open finds (§6.2 step 2), and a run whose repository has
  another id is refused (exit 1). Configs for different repositories need different
  state directories. `[status] file` defaults to `<state-dir>\status.json`. Status
  writes are serialised by the run lock in the state directory, so two configs that set
  the same explicit `[status] file` must share one state directory, and therefore one
  repository; configs with different state directories must not share a status file.
  File names beginning with `.hodd-status.` (any case) are reserved in a status file's
  directory for the status lock and temporaries (§6.4); config load refuses a `[status]
  file` or `password-file` named so.
- Relative paths resolve against the directory of the config file, not the working
  directory: `password-file`, `state-dir`, `[status] file`, a local repository `url`, and
  a hook executable written with a separator (`.\hooks\x.exe`). A rooted path without a
  drive (`\x`) is refused. A bare hook program name (`pwsh`) is left to the platform's
  executable search. Hook arguments after the program pass verbatim, never resolved.
- `[repository] url` is validated at load: `rest:` needs an `http` or `https` URL, any
  other scheme is refused, and anything else is a local path (`local:` takes any path).
- Durations (`max-runtime`, `cleanup-budget`, `vss-cleanup-timeout`, hook `timeout`) must
  be greater than zero.
- Operator-adjustable runtime settings are typed hodd config keys, checked at load, and
  nothing else is a setting. Every other limit (reap and close bounds, poll intervals,
  retry backoff, buffer sizes, caps on samples, warnings and allocations, pack and index
  flush thresholds, the parallelism caps) is a fixed value beside the code that enforces
  it, not gathered into a per-crate tunables struct that no caller varies. Equal values
  with independent reasons stay separate; paths that enforce one invariant share one
  check. A caller's deadline travels with the operation it governs. Injecting clocks or
  sleeps for tests is a separate concern from where a limit lives.

### 4.1 Presets (compiled in)

Some presets are **host-rooted**: their patterns hang off a directory of the host, which
the supervisor resolves before sending the rules in the job (`host_paths`): the system
root (the machine Windows directory), the default profiles directory (the expanded
`ProfileList\ProfilesDirectory` value) and the expanded `ProfileImagePath` of every SID
entry under `ProfileList`. Profile patterns are anchored one level below the default
directory (`<profiles directory>\*\...`) and, for each relocated profile that does not
sit directly in it, at that profile's own directory, literally. Only local
drive-absolute directories are used; a profile path that is not one is ignored. When the
system root or the default profiles directory is unavailable (and always off Windows) the
patterns that depend on it are omitted, and on Windows the run warns, per preset, how
many were dropped. That check looks at the directory itself, so anchors from relocated
profiles cannot hide the loss. An unreadable `ProfileList` or `ProfileImagePath` value
leaves the profile out without a warning of its own. The preset lists themselves live in
`crates/hodd-source/src/excludes.rs`.

The supervisor validates the job's complete exclusion rules (config rules plus host
inputs) before handing them over, and the worker validates them again when it decodes
the job, keeping the compiled matcher for the walk. A config whose rules do not compile
is a load error; job rules that fail validation stop the run.

- `windows-system`: the volume-level system entries (the paging, hibernation and swap
  files, the recycle bin and `System Volume Information`; the list is `WINDOWS_SYSTEM` in
  `excludes.rs`), matched only at the root of a drive (`?:\name`), so a same-named entry
  deeper in a tree, such as a copied `pagefile.sys` in a share, is backed up. Also
  `Installer`, `WinSxS`,
  `SoftwareDistribution\Download`, `Temp` under the system root. On Windows also the
  entries of `HKLM\SYSTEM\CurrentControlSet\Control\BackupRestore\FilesNotToBackup`, read
  at run time by the supervisor and sent in the job as `system_globs`. Mapping
  (`hodd-source/src/fntb.rs`, pure and tested on Linux): only machine-scope variables on
  an allowlist are expanded (`%SystemRoot%` and `%windir%` from the resolved system root,
  the rest from the supervisor's environment; the list is in `fntb.rs`); a user-scope,
  unknown or unavailable variable skips the entry with a warning, and so does an entry
  that is not valid UTF-16 (it is never decoded lossily, so a replacement character
  cannot become part of a glob); `dir\* /s` and
  `dir\*.* /s` → `dir\**` (the directory itself stays, empty); `dir\*.x /s` →
  `dir\**\*.x`; `*.*` and a final component of stars only (`**`) → `*`, which matches
  one level: a matched subdirectory is excluded whole (the walk prunes it), but nothing
  matches deeper on its own. Only `/s` recurses. A driveless `\x` → `?:\x` (every
  volume); `$UserProfile$\x` → `<profiles directory>\*\x` plus `<relocated profile>\x`
  for each relocated profile above (skipped with a warning when there is no profile
  anchor at all); `[ ] { }` escaped. Wildcards (`*`, `?`) are
  allowed only in the final component; an entry with one in a directory component is
  skipped with a warning. The converted entries are first validated together; only if
  that set fails is each entry checked on its own, and an entry whose glob doesn't
  compile is skipped with a warning in status. `hodd check-config` does not read the
  registry value, so these globs are not in its output.
- `user-caches`: under each profile anchor, `AppData\Local\Temp`,
  Chrome/Edge/Firefox cache dirs, `INetCache`, Office file cache.
- `onedrive`: `OneDrive*` under each profile anchor.
- `pst`: `**\*.pst`, `**\*.ost`.
- `sql-data`: `**\*.mdf`, `**\*.ndf`, `**\*.ldf` (taken as native backups by the hook).

## 5. Hooks: SQL and system state

Hooks are scripts in `hooks/` (deployed to `C:\ProgramData\hodd\hooks\`), not built-in
code. They differ per host, and the owner reviews PowerShell anyway (Sol review).

- **SQL** (`sql-backup.ps1`): per database, `BACKUP DATABASE ... TO DISK =
  '<stage>\<db>.<run_id>.bak.partial' WITH COPY_ONLY, CHECKSUM, INIT` (plus `COMPRESSION`
  where the edition has it), then `RESTORE VERIFYONLY ... WITH CHECKSUM`, then rename to
  `<db>.bak` and write the manifest. The script owns cleanup and retention behavior; see
  `hooks/sql-backup.ps1` for its current rules. A failed hook can't leave a stale
  `.bak` that looks current: after commit, the worker looks up every manifest path in the
  **committed snapshot tree** (`Repository::node_from_snapshot_and_path`) and requires a regular-file node with the manifest's size.
  Otherwise the result is partial (exit 3). Verify
  per instance that the hook's login (SYSTEM → `NT AUTHORITY\SYSTEM`) is sysadmin and that
  the SQL service account can write the stage folder. Benchmark the daily full-copy churn
  at about 100 Mbit/s (dedup helps less on compressed backups).
- **System state** (DCs, `systemstate.ps1`): `wbadmin start systemstatebackup
  -backupTarget:<vol>: -quiet`. Record the version id (`wbadmin get versions`) in hook
  output. The whole `WindowsImageBackup` layout on the target is captured. Restore must be
  proven: restore that folder to a scratch VM's volume, then `wbadmin get versions
  -backupTarget` finds it and system-state recovery works (DSRM). Note: wbadmin refuses
  some targets (critical volumes) without `AllowSSBToAnyVolume`; the target volume is
  decided per DC.
- Both hooks run **before** hodd's own VSS snapshot (they take their own consistency
  points), serially, and never concurrently with option A's restic task during
  coexistence (staggered schedules).

## 6. Running

### 6.1 Process model: supervisor + worker

`hodd backup` is the **supervisor**. It owns the config, the run lock, hooks, the VSS
`SnapshotSet`, the deadline and the single status writer. The archive runs in a
**worker** child (`hodd worker`, same exe, hidden subcommand):

- Job on the worker's stdin (JSON): repository url, master key, roots as
  original roots plus the serialised resolver state (the snapshot devices and mount
  edges from `SnapshotSet::map()`, or "live"), serialisable exclude rules (compiled in
  the worker),
  tags incl. `hodd-run=<uuid>`, explicit parent id, the supervisor's log verbosity, and a
  required cache path. The job carries a protocol version and the hodd release; a worker
  refuses a job whose version or release differs from its own, and unknown or missing
  fields fail parsing (`crates/hodd/src/protocol.rs`). The worker owns its privilege list
  (§6.5); it is not in the job.
  The supervisor's open with the password is the run's only one: it recovers the
  repository master key, and the job carries that key instead of the password, so every key
  derivation of a run (one per candidate key file the search tries) happens in that
  open, the worker never sees the password, and passed-over key
  files are reported once (to status). The worker opens with the key: no key files, no
  KDF; it still reads and authenticates the config. The supervisor's open is the run's
  password check: a key file removed or broken after it cannot stop the run. The key is
  a stronger secret than the password (it needs no key file and survives key rotation),
  so it gets the password's handling: it goes through the anonymous pipe, never argv or
  env, as exactly 64 bytes (a JSON array), is redacted in the job's debug output, and the
  job is not `Clone`; the supervisor's serialised job, the worker's read buffer and the
  job's key are wiped when dropped (`zeroize`; copies a growing buffer leaves behind are
  not, nor are hodd-repo's in-memory copies of the key). A worker never reports a wrong
  password: a worker `fatal` ends the run as a plain failure (exit 1), or as
  partial once a commit was recorded. A job that fails to parse
  is reported by error category
  and position only, never with serde's text, which can quote the input. Repository
  options travel already typed and validated (the `BackendOptions` of §4), not as
  key/value strings. As built (M2): the
  resolver is `{"kind":"live"}`, `{"kind":"shadow","map":...}` (the `ShadowMap` itself,
  serialised through hodd-vss's optional `serde` feature; deserialising it runs
  `ShadowMap::validate`, so a job with an inconsistent map is refused) or
  `{"kind":"prefix",...}` (only the Linux test provider, §6.2).
- The worker writes newline-delimited JSON progress and a final result (snapshot id,
  summary, errors, warnings) to stdout. The supervisor drains it concurrently, through a
  queue of 8 decoded messages that, when full, stalls the reader and so the worker's
  writes; each poll handles at most a queue's worth before checking the clock and
  interrupts. A line over 32 MiB is discarded like an unreadable line (the report is then
  incomplete: a missing `started` proves nothing) and reading resumes at the next line;
  the result, whose size follows the manifest's artifact count, is the only line that
  can approach it. A warning
  that must survive a run ending without a final result (privileges that could not be
  enabled, reported before the repository is opened) goes out at once as its own
  `warning` message; warnings only known at the end (walk notes, the parent warning)
  ride in the result. If the archive itself fails, the worker sends the parent warning
  and the walk notes gathered so far as `warning` messages before its `fatal` message,
  so they reach status without a result. Repository events go out as
  `repository-warning` messages as they occur.
- The worker is put in a Job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The job
  handle is not inheritable, so the worker can't outlive a crashed supervisor. Hooks get
  the same job. std has no stable way to pass `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so the
  child is spawned with std's `Command` and `CREATE_SUSPENDED`, assigned with
  `AssignProcessToJobObject`, and only then has its primary thread resumed: it runs no
  code outside the job. A supervisor crash between creation and assignment leaves a
  suspended process holding its executable image and inherited handles; that residue is
  accepted over reimplementing std's launch path (quoting, environment, stdio) as a raw
  `CreateProcessW`. On Unix the child leads a new process group, killed with `SIGKILL`
  before the child is reaped; a descendant that leaves the group, or a supervisor crash,
  escapes it.
- `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN` is in the system-wide device
  namespace. A same-token child can read it while the supervisor keeps the
  `IVssBackupComponents` alive. To be verified in a real scheduled SYSTEM run (M2
  acceptance).

Why a child: on timeout the process that notifies VSS, runs always-after hooks and writes
status has to survive the archive being stopped. The archiver stops itself only on its
own fatal errors (a failed pack write, see `crates/hodd-repo/README.md`), never on
request. Cancelling from outside by ending the iterator early is **rejected**: EOF adds no
error and the archiver would save a snapshot that looks complete. (The archiver's own
stop is safe because the recorded error, not the EOF, decides the result.)

### 6.2 Run sequence

1. Acquire the run lock (`<state-dir>\run.lock`, exclusive open; held → exit 11),
   creating the state directory if missing. Once the lock is held, a Unix build syncs
   every ancestor of the resolved state directory up to the root, on every run (an
   earlier run may have created it and crashed before it was durable), and refuses the
   run if a sync fails; a symlink on the configured path must already be durable. Windows
   documents no directory flush, so there the state directory and its path must be
   durably provisioned before the first run. Refuse to start inside the configured maintenance cutoff (`[backup]
   no-start-after`, a daily time window, checked for **every** entry point, manual runs
   included). The window is evaluated in the system time zone, and the log records the
   zoned time used (local time, UTC offset and zone) under the run id. If the system zone
   cannot be determined, the check uses UTC and logs a warning saying so. Generate the
   run id and append it to `<state-dir>\runs.jsonl`
   (state `started`) **before** anything else. The append syncs the file, not the
   state directory, so a power loss can still erase a newly created journal, and this
   `started` with it, until step 2 binds the journal or confirms its binding; a
   successful bind or confirmation makes the record durable before anything that can
   publish a snapshot (hooks before the snapshot, VSS, the worker). An early failure may
   still run `always-after` before that point. This journal, not `status.json`, is the
   record of unresolved runs. The journal is read straight after that append, so every
   status the run writes, including one for a run that fails before it reaches the
   repository, carries `last_success`, `unresolved_runs` and the journal's bound
   `repository_id` from it (before the open, that binding is unverified). After
   publishing status, a run whose history read and appends all succeeded compacts the
   journal once enough lines are droppable: a fresh read is rewritten (synced temp,
   durable replace) with the binding first, then the latest entry of every unresolved
   run and of the committed-complete runs, in first-appearance order; superseded lines,
   runs resolved `not` or partial, and unreadable lines go. When the run's snapshot
   listing was complete, a committed-complete run whose `hodd-run=` tag it did not show
   is dropped too (no snapshot is left to be a parent), except the newest one (it is
   `last_success`) and the current run (the listing predates it); without a complete
   listing all are kept. An unbound journal with an unreadable line is never compacted
   (see step 2).
2. Bind, then reconcile. The journal is bound to one repository by a record
   `{"repository":"<id>"}` naming the repository config id, kept inside `runs.jsonl` so
   the two are lost or restored together. Straight after the open, before the listing:
   a bound journal whose id differs from the opened repository's refuses the run (exit
   1, the error names both ids), as does one naming several ids (whose history status
   then omits); an unbound journal is bound to the opened repository before anything
   else, since every entry it holds is from a run that never got past an open and so
   never reached a worker. The binding is written as the journal's first line (a
   durable rewrite, once), so a journal cut short keeps all of its binding or none of
   its runs. A rewrite can be visible while its directory sync failed, and a crash can
   still undo it, so a run that finds its repository's binding already in place syncs the
   state directory before relying on it, and refuses the run if that sync fails (on
   Windows the journal is only replaced by write-through rename, so there is nothing to
   sync; the state directory's own entry is durable per step 1). A journal written
   before bindings existed is not recognised as foreign: clear the state directory of an
   older build. An unbound journal that could not be read, or that had an unreadable line
   (possibly its lost binding), binds nothing, publishes no history in status and refuses
   the run until it is repaired or cleared. The worker receives the bound id and refuses to back up if its own open of
   the URL finds another. Then every journal entry still in `started` or `unknown` (a hard kill leaves
   `started`) is looked up by its exact `hodd-run=<id>` tag. A match is recorded as
   commit evidence only (`committed`, quality read from that snapshot's `summary`). No
   match with a successful lookup → `not`. Lookup failure → stays unresolved for the next
   run. A snapshot file that is read but damaged (fails its id check, decryption or
   parsing) is left out of the listing with a status warning naming it, and makes the
   lookup incomplete: matches still resolve, but no run becomes `not`, since its snapshot
   may be the damaged file. Parent selection (step 5) uses the readable snapshots. A file
   that cannot be read at all fails the whole listing. Resolved entries feed
   `last_success`.
3. `before-snapshot` hooks, each with its own timeout.
4. VSS: `SnapshotSet::for_paths(paths, opts)` (`vss = required` → failure is exit 22;
   `preferred` → live reads, `vss: "fallback"` in status).
5. Parent selection: the newest snapshot with tag `hodd`, a `hodd-run=` tag that the
   journal knows as committed-complete, the same host and the same `paths`, found by hodd
   itself. The plain `hodd` tag alone is no provenance, since anyone can tag a restic
   snapshot that way. The worker reads that exact id (`Repository::get_snapshot`) before
   it reports `started` and archives with `Repository::archive_with_parent_outcome`,
   passing that parent, or none if none was chosen. The read is bounded by a stored-size
   ceiling far above any real snapshot file (`MAX_STORED_PARENT_SNAPSHOT` in
   `crates/hodd/src/worker.rs`). If the parent cannot be read then, the backup runs
   without one and the result carries a warning naming the parent and the reason. The
   archive returns, next to the snapshot, a typed outcome of loading the parent: if the
   snapshot reads but its root tree does not, the archive runs without a parent and
   records none (`parent_id` is null), and the result carries a warning naming the parent
   and the cause. Either way quality is unaffected. Recovery below the root is counted in
   the snapshot summary and reported as warnings that leave quality alone: parent tree
   lookups that could not use a live copy (including ones recovered from a marked pack),
   and parent nodes not reused because a subtree or file content reference was missing or
   unusable. Tree references the backup could not repair are a different matter: they
   are an error and make the run partial (below). **Never** a restic-made snapshot: restic on Windows records
   inode 0 and ctime = mtime, and hodd-repo's `Parent::is_parent`
   treats inode 0 as a wildcard, which could reuse stale content. `skip_if_unchanged =
   false`, so every successful run publishes its run tag. hodd-repo has no parent
   selection of its own.
6. Spawn the worker; wait until it exits or until `deadline - cleanup-budget`. A soft
   deadline already past when VSS creation (step 4) or the worker start is due skips that
   step: the run records the deadline error and goes through the normal cleanup and status
   path with exit 20.
7. On the soft deadline: `TerminateProcess(worker)`, then wait (bounded, 2 min) for it to
   exit. The worker may have published the snapshot and died before reporting, so
   `commit` follows the worker-ending rule in the M1 notes below (usually `unknown`).
   If it still hasn't exited after 2 min (pending I/O), hodd does **not** release VSS. It writes status `timeout` with `cleanup = "worker-stuck"`, skips
   to step 10, and exits 20. The supervisor closes the worker's job handle before that
   wait, so the job's kill-on-close is already in effect, and the non-persistent VSS set
   goes when the last reference is released (design-vss.md §3.4 backstop). The same
   applies whenever the worker's exit cannot be confirmed: a failed wait, or a failed job
   assignment or job hand-off at start (the child is then killed and waited for with the
   same bound). The supervisor treats the worker as unconfirmed from the moment it tries
   to spawn it until it holds proof of the direct child's exit; this is enough because the
   worker reads every shadow path itself and starts no processes.
8. VSS: `complete()` if the worker reported a committed snapshot, else `abort()`. Both
   join the VSS worker thread, which can hang in COM, so the supervisor calls them on a
   helper thread and waits at most `vss-cleanup-timeout` (default 5 min), and never past
   the run's `max-runtime` deadline, whichever comes first. On expiry it
   records `cleanup = "vss-unfinished"` and carries on. Process exit is the backstop.
9. Worker-side, before reporting: verify the manifest files in the committed snapshot's
   tree (§5). A dry run commits nothing and checks no artifacts.
10. `after-success` hooks (if committed), then `always-after` hooks, inside the remaining
    cleanup budget.
11. Write status and the event log entry, then exit.

The scheduled task's `ExecutionTimeLimit` = max-runtime + 30 min is the outer backstop
(Task Scheduler kills the tree; the job object takes the worker with it). The margin is
best-effort slack for what no deadline cuts; a run refuses at admission when its config
outgrew the registered limit (§6.5).

As built (M1):

- A held lock (exit 11) and a start inside `no-start-after` (exit 1) return before the
  journal entry and leave `status.json` untouched, since another run owns it or nothing
  ran. Every later failure writes status.
- The worker sends `committed` the moment `archive` returns, before the manifest check,
  so a crash afterwards still counts as committed (partial); a final result naming the
  snapshot counts too. Every worker ending (failure, no report, deadline, Ctrl-C) uses one
  rule: `commit = not` needs proof that no snapshot can exist, which is a dry run or a
  worker output read and decoded to its end without `started`. The worker writes
  `started` before the archive and stops if it cannot. Anything else is `commit = unknown`
  (the snapshot POST may have landed).
- The manifest check reloads the whole index on the worker's open repository: the index
  loaded before the backup does not know the new trees, and the archive saved its index
  files before the snapshot.
- Reads that recover through another indexed pack copy or through the store after an
  unusable cache copy add a warning to status. The worker sends these as they happen,
  including during the manifest check. The supervisor also records recoveries from its
  own repository reads.
- If a configured repository cache fails to initialise, the repository emits a
  `CacheInitFailed` warning with the cache path and cause and opens without a cache.
  The supervisor records the warning in `status.json`. The supervisor and worker each open
  the repository, so the warning can appear more than once in a run.
  Backup quality is unaffected.
- Best-effort repository cache write failures and scheduled REST retries each add one
  warning with a run-wide count when nonzero. The counts include the supervisor's
  repository probe and reads, the worker's backup and manifest check, and events
  received before a worker is stopped. Details for each event stay in the log.
  Repository warnings leave backup quality unchanged.
- Reconciliation takes `quality` from the found snapshot alone: complete only if its
  `summary.error_count` and `summary.unrepaired_trees` are zero and it lacks the
  `hodd-unrepaired-trees` tag. The artifact check of a hard-killed run is not repeated.
- A backup whose tree still references trees it could not repair (hodd-repo README)
  reports the count in `summary.unrepaired_trees` with an error and is partial (exit 3),
  dry runs included.
- `after-success` / `always-after` hook failures only set `cleanup = "warnings"`; they
  cannot undo a commit, so `on-failure` matters only for `before-snapshot` hooks.
- Snapshot ids in status and the journal are full 64-hex ids (rustic's `Id` `Display`
  is the 8-character short form, which M1 recorded by mistake).
- Journal damage (a malformed line, such as a torn write, or one that is not UTF-8) is a
  status warning naming the line number (the first 20; further ones are counted, §6.4);
  the readable entries are still used for
  reconciliation, parent selection and the status history fields once the journal is
  bound. In a journal with no binding the damaged line may be the binding, so the run
  refuses after its open and the journal is left uncompacted (§6.2 step 2). A journal
  that cannot be read at all gives no history, with a warning, and refuses the run
  after its open. In a bound journal the next compaction drops the damaged lines, so the
  warning does not repeat after it.
- Walk notes (blocked mount folders, metadata-only entries, unreadable security
  descriptors or EAs, omitted timestamps, ...) are reported per kind: one status warning
  each, with the full count and a few sample paths. The dropped-SACL note is run-level
  and carries no path. hodd keeps restic's fallback to the low set per walk rather than
  per process, and records the switch on the walk itself, so the note is reported even
  when the stat that triggered it fails or its entry is dropped.

As built (M2):

- Step 4 and step 8 go through a small `Provider` / `ShadowSet` pair
  (`crates/hodd/src/vss.rs`), so the mode semantics and the release are tested on Linux.
  `off` (or `--no-vss`) never creates a set. `required`: a failed set is exit 22, status
  `vss_release = "failed"` with the fatal writer findings. `preferred`: a failed set is a
  warning, live reads, `vss: "fallback"`. The create budget is
  `min(hodd-vss's 600 s, time left to the soft deadline)`. On Windows the provider is
  `SnapshotSet::for_paths` with `ComSecurity::LocalRequester`; elsewhere it is a test
  fake driven by `HODD_FAKE_VSS` (`ok` / `fail` / `hang`), `HODD_FAKE_VSS_SHADOW` and
  `HODD_FAKE_VSS_LOG`, not compiled on Windows. Without `HODD_FAKE_VSS` it reports "VSS is
  only available on Windows"; an empty or unknown value fails the create with a message
  naming the accepted values. Likewise test-only and not compiled on Windows:
  `HODD_FAKE_WORKER_HANG` (`before-started` / `after-started`) makes the worker sleep at
  that point until killed, creating the file `HODD_FAKE_WORKER_MARKER` names first.
- `vss-writers`: `strict` = no named writer, every writer must be healthy
  (`others: Fail`); `lenient` = unhealthy writers are warnings (`others: Warn`); a list =
  those writers required (by name, or by class id when the entry is a GUID), others warn.
- The set is released after the worker has exited or been killed and reaped, for every
  exit path after step 4 (worker failure, deadline, Ctrl-C), before the after hooks:
  `complete()` only if the worker reported `committed` (so never for a dry run), else
  `abort()`, on a helper thread bounded by `vss-cleanup-timeout` and the run's
  `max-runtime` deadline, whichever is earlier (the status warning names which ended an
  unfinished wait). One deadline is taken before the helper starts, which is started
  even when that deadline has already passed (an expired completion skips
  `BackupComplete` but still releases the set); the supervisor waits for the remaining time to it, and
  `complete(deadline)` receives it as its whole finish budget, so hodd-vss's own
  asynchronous waits end by then too and no limit from the create (whose budget was cut
  to the time left in the run) shortens them (design-vss.md §4.2). A console close cuts
  only the supervisor's wait, not the deadline already handed over. `vss-cleanup-timeout` stays
  hodd's watchdog: synchronous COM calls can still outlast it. Expiry:
  `vss_release = "unfinished"`, `cleanup = "vss-unfinished"`, the exit code is unchanged
  (a committed run stays 0/3). The same `unfinished` outcome covers a release whose
  helper thread could not be started: dropping the set signals abort, but nothing
  confirms that it finished, and a warning says so. A stuck worker: the set is leaked on purpose
  (`std::mem::forget`, so `SnapshotSet`'s `Drop` does not signal abort),
  `vss_release = "left"`.
- Ctrl-C (exit 130): the supervisor installs `SetConsoleCtrlHandler` (Windows) or
  SIGINT/SIGTERM handlers (Unix) when `hodd backup` starts and removes them, restoring
  the previous handling, when it returns (`interrupt.rs`, over the OS code in
  `platform.rs`); the worker installs none. The handlers only set a flag. The supervisor
  checks it between steps, while a hook runs (the hook is killed), between REST retries
  before the worker (the same retries also end at the soft deadline, every request's
  timeout is cut to what is left of it, and the run then exits 20) and while the worker
  runs (the worker is killed and reaped exactly as on the deadline). Then VSS is released
  as above, after hooks are skipped (a warning says so), status and the journal are
  written, exit 130. `commit` follows the same worker-ending rule as the deadline
  (M1 notes): `not` only for a dry run or a fully read report without `started`. A
  request already in flight is not interrupted: it runs to its (cut) timeout. A second Ctrl-C/SIGINT/SIGTERM is a hard
  stop: `_exit(130)` on Unix, where on Linux the worker and hook leaders carry a
  parent-death `SIGKILL`; on Windows a second Ctrl-C/Break goes to the system's default
  handler, which ends the process with its own exit code. Either way the journal entry
  stays `started`, as for any hard kill.
  An interrupt only makes the exit 130 while it can still stop the backup: between steps
  before the worker starts, when handing the job to the worker fails with an interrupt
  pending (the same Ctrl-C may have killed it; by policy, not proof), when the supervisor
  stops the worker for it (that stop wins even over a result already read), or when the
  worker dies without a result while one is pending. A result already read defeats only
  that last inference. Once `main` has returned the run's ending, a late interrupt (during the VSS release or the after hooks) leaves the exit as
  it was, whatever the release outcome: a committed run stays 0/3, and `commit` and
  `snapshot_id` say what exists. In either phase an interrupt starts no further hook: an
  interrupt observed before a hook is launched skips that hook with a warning (`hook <name>
  not run: interrupted`), not recorded as a failed hook; a running hook is killed and recorded as failed.
  Console close/logoff/shutdown: Windows ends the process a few seconds after the event,
  and hodd's handler holds it at most 4 s. Every cleanup wait (worker reap, reading the
  worker's report, VSS release) ends 1 s before that, no further hook starts, and if no
  time is left for the release the set is left to process exit (`vss_release = "left"`),
  so the journal and status are still written. A close during a stalled REST request or
  VSS creation still loses them. Task Scheduler's "End" and the
  `ExecutionTimeLimit` kill the process without notice: that remains a hard kill (journal
  `started`, reconciled next run; job object takes the worker; process exit releases VSS).

### 6.3 Exit codes

restic-compatible where restic defines a code (`restic/cmd/restic/main.go:260-277`):

| code | meaning |
|---|---|
| 0 | snapshot committed, complete |
| 1 | fatal; `commit` = `not` or `unknown` (a snapshot POST can fail client-side after the server stored it) |
| 3 | committed but partial: `error_count > 0`, unrepaired tree references, a configured root missing or `Blocked`, a manifest file missing from the tree, or SD collection fell back to the low set |
| 10 | repository does not exist: a definitive 404 for `config` from hodd's own REST probe (§7), or a local repository whose listing holds no `config` file (a listing that fails is 1). rustic_backend maps any non-success to "missing" (`rustic_backend/src/rest.rs:235-249`) |
| 11 | hodd's **local** run lock held (restic uses 11 for a repository lock) |
| 12 | no key matches the password |
| 20 | deadline hit; `commit` may be `unknown` |
| 21 | a hook with `on-failure = "abort"` failed |
| 22 | `vss = "required"` and the snapshot set failed |
| 130 | interrupted (Ctrl-C, console close, SIGINT/SIGTERM); a task stopped by Task Scheduler is killed without notice and leaves no exit code of its own (§6.2 as built) |

### 6.4 Status

`status.json` is written atomically (synced temp in the same dir, renamed over the old file
with POSIX replace semantics on a write-through handle, so a reader holding the old file open
does not block it and NTFS flushes the rename) by the supervisor only. Each write holds the
directory's status lock, `.hodd-status.lock` (persistent, waited for up to 5 s or until a
console close's deadline, else the write fails), from before its temp
`.hodd-status.tmp-<uuid>` exists until it is renamed or removed; under that lock it first
removes every such temp, since none can belong to a live writer. A sweep failure is only
logged:

```json
{"version":1,"host":"db","run_id":"...","started":"...","finished":"...","exit_code":0,
 "commit":"committed|not|unknown","quality":"complete|partial|null",
 "cleanup":"ok|warnings|vss-unfinished|worker-stuck",
 "snapshot_id":"...","parent_id":"...","vss":"used|fallback|off",
 "writers":[{"name":"SqlServerWriter","state":"stable"}],
 "summary":{"files_new":0,"files_changed":0,"data_added":0,"error_count":0},
 "errors":[],
 "warnings":[],
 "hooks":[{"name":"sql-copy-only","ok":true,"secs":42}],
 "artifacts":[{"path":"C:\\HoddStage\\sql\\Timpex.bak","in_snapshot":true}],
 "unresolved_runs":[],
 "last_success":{"time":"...","snapshot_id":"..."},
 "repository_id":"..."}
```

`repository_id` is the repository the state directory's journal is bound to (§6.2
step 2), which `unresolved_runs` and `last_success` belong to; `null` until the first
open binds it.

`hodd status` accepts schema version 1 and rejects unsupported versions before reading
the status fields. Within version 1, readers ignore extra fields and accept omission of
fields defined as optional or defaulted.

`errors` lists all run-level diagnostics first, followed by up to 20 worker scan/read
messages. If any worker messages were omitted, the final entry is
`N more file errors not shown`. The array may therefore contain more than 20 entries.

`warnings` keeps the first 50 run warnings (all are logged); if more were recorded, the
next entry is `N more warnings not shown. See the log for details.`, followed by
`N more unreadable journal lines not described.` and the cache-write and REST-retry
count lines when nonzero. A journal read describes its first 20 unreadable lines and
only counts the rest, in the log as in status.

VSS adds `vss_release` (`completed` | `aborted` | `unfinished` | `left` |
`failed`, omitted when there is no release outcome to report), `writers` entries with
`phase` (`prepare`, `snapshot`, `complete`), `failure` (HRESULT name when not `S_OK`)
and `consistency_unverified`, and
`writer_findings` (one line per finding: the non-fatal ones of a used set, or the fatal
ones of a failed set). Cleanup retains the most severe outcome in increasing order:
`ok`, `warnings`, `vss-unfinished`, `worker-stuck`. Problems of `complete()` /
`abort()` (failed `BackupComplete`, shadow copies left) contribute `warnings` to cleanup.

`last_success` moves only for `commit = committed` and `quality = complete`. Its `time`
is the journal time of that run: when a run recorded its own commit, or, for a run
reconciled later (step 2), the snapshot's own time rather than the time of discovery, so
a hard-killed run found days later does not look fresh. `--max-age` measures age from
that time. `hodd status --json [--max-age 24h]` prints the file for an external
management-side freshness check; that check is maintained outside this repository. For
a valid invocation `hodd status` exits 0 or 1: 1 when the config or status file cannot
be read, or when `--max-age` is given and the last complete backup is missing, older,
or dated in the future (a clock that went backwards, or a snapshot stamped ahead: its
freshness is unknown, so the check fails with an error naming the time). Arguments clap
refuses (an unknown flag, a `--max-age` that is not a duration) exit 2 before any of
that.

The **authoritative** freshness check runs on speilegg against the repository, because a
compromised host can fake its own status file. `restic snapshots --json` drops rustic's
`summary.error_count` (restic's `SnapshotSummary` has no such field,
`restic/internal/data/snapshot.go:37`), so the check reads the **raw** snapshot file
(`restic cat snapshot <id>`) and checks that `summary.error_count` is absent or 0
(rustic_core omits it when zero, so a missing field means a clean run, but a missing
`summary` does not), likewise `summary.unrepaired_trees` with no `hodd-unrepaired-trees`
tag, the `hodd-run` tag,
and that the expected artifacts exist in the tree (`restic ls <id> <path>`). The
expected-artifact list per host lives in the check's config on the management side, not
on the host.

Event log (M2): source `hodd`, Application log, one event per run (1000 ok, 1001 partial,
1002 failed, 1003 timeout) with the status JSON as the message, collected by whistle.
As built: written after `status.json` when `[status] event-log = true`, reusing the JSON
text that status write serialized (it is serialized again only when that write failed
and the payload had to change, below), levels
information / warning / error, interrupted runs are 1002; runs that return before status
(lock held, maintenance window) write no event either. The message is bounded in UTF-16
code units, below `ReportEventW`'s per-string limit. An oversized status is shortened by
dropping whole `warnings` entries, then whole `errors` entries, the latest first, so it
stays valid JSON; if the other fields alone exceed the bound, the message is a short JSON
notice pointing to `status.json`. If writing `status.json` fails after an otherwise
successful run, the exit becomes 1 and the event is 1002, and its payload carries that
exit code and the write error, so the event agrees with the process exit; after hooks
have already run by then and saw the earlier result. The source name is
`eventlog::SOURCE`; `hodd check-config --event-source` prints it, and
`ps/register-task.ps1` asks for it that way and registers it in the Application log with
`New-EventLog`, whose default message file prints the insertion string for any id. A
source of that name already registered under another log makes the script fail rather
than leave hodd's events in that log.

#### Personal data in backup reports

- `status.json` reports the snapshot host label (§4). Its default is the
  lower-case machine host name. Artifact checks include paths and problem text. Warnings
  and errors can include sampled source paths, hook executable or log paths, and
  operating system and repository error text. Names embedded in paths and messages
  can identify users. The status has no separate account-name, hook argv, hook
  output, or repository-password field.
- When enabled, the Windows Application log receives the same fields subject to the
  message size limit above. The event supplies no user SID. Treat the insertion string
  as visible to Application log readers and to whistle where it collects hodd events.
  The size limit does not redact paths or error text. Whistle's downstream handling is
  outside hodd.
- Hook stdout and stderr go to the per-run hook log. Hook failures can report its
  path and an error chain. `check-config` prints each hook's program and the number
  of arguments, never the argument values. Hodd passes the repository master key, not
  the password, to the worker over stdin and passes neither to hooks.
- Hodd snapshots record the same host label, backup roots and tree entry names,
  which can include user names. They leave snapshot-level username empty and store
  the hodd version string as the summary command. Hodd supplies these options
  explicitly; the repository library has no hostname or process argv defaults and
  leaves an unset one empty. Snapshot metadata does not copy hook argv, report diagnostics or the
  repository password. Files included by the backup rules retain their contents.

### 6.5 Privileges and task

- Scheduled task as SYSTEM (`RunLevel` is meaningless for SYSTEM, so it isn't relied
  on), created by a `ps/` script (Sol review), with explicit settings:
  `MultipleInstancesPolicy = IgnoreNew`, `StartWhenAvailable = false` (no catch-up start
  that could land in the maintenance window), `ExecutionTimeLimit` = max-runtime + 30 min,
  `DisallowStartIfOnBatteries = false`. Lifetime guarantees come from the job object and
  the `no-start-after` check (§6.2 step 1), not from task settings. The worker tries to
  enable SeBackupPrivilege and SeSecurityPrivilege (`AdjustTokenPrivileges`) before
  opening the repository; the names it could not enable reach status as a warning.
  As built: `ps/register-task.ps1 -At 22:00 [-Exe ...] [-Config ...] [-MaxRuntime 6h]`
  (Windows PowerShell 5.1, elevated). It validates the config and takes the task limit
  from `hodd check-config --task-time-limit` (whole minutes, rounded up, including the
  backstop margin). `-MaxRuntime` is passed on as `--task-max-runtime` and only changes
  that limit: the run itself still stops at the config's `max-runtime`, so a value below
  it is refused (the task would kill runs the config allows). The limit is fixed at
  registration, while `backup` rereads the config every run, so a config edit does not
  reach the task: after raising `max-runtime`, the script is re-run unless the registered
  limit still covers the new value plus the margin (the human `check-config` report
  prints the limit required; it does not read the task). Lowering `max-runtime` leaves
  the old, looser backstop in place. The script puts the same minute count on the task's
  command line (`backup --task-time-limit-minutes N`), and a run started with it checks
  it at admission: after the lock, `no-start-after` and the `started` append, before the
  host lookup, the roots, hooks, the repository, VSS or the worker, a run whose
  config needs more than N (the same rounded value `check-config` prints) refuses with
  exit 1, an error naming both values and the re-registration step, and a status written
  with its history (`commit = "not"`, `last_success` kept). It runs no hooks, not even
  `always-after`: they are budgeted to the `max-runtime` the task cannot hold. Runs
  without the flag (manual runs, a task registered before it) are unchecked, and an
  `ExecutionTimeLimit` edited by hand can disagree with the argument; re-running the
  script restores the pair. The check is on the configured budget; config loading, the
  lock and the journal append come before the `max-runtime` clock starts and also fall
  inside the margin. check-config also reads
  the password file, so it must exist before the script runs. The script resolves `-Exe`
  and `-Config` to absolute paths of existing files and registers the task under
  `\hodd\` with the settings above, that absolute exe, and `backup --config "<absolute
  path>" --task-time-limit-minutes N` as the only arguments, and registers the event
  source (§6.4).
- The 30-minute margin is outer slack, not a cleanup budget: `cleanup-budget` sits inside
  `max-runtime`, and every configured wait of the run ends by `max-runtime` (the VSS
  release wait is cut there, §6.2 step 8; after hooks get the time left to it). What the
  margin absorbs is best effort: fixed bounds that do not follow the run deadline (the
  worker reap of up to 120 s after a stop, up to 5 s of reap per after hook killed at its
  limit), reading out the worker's remaining output after its exit is confirmed (no time
  bound outside a console close), synchronous work that cannot be cut
  (a COM call outlasting its deadline in the detached release helper no longer holds the
  supervisor, but one in the supervisor's own thread would), and the journal, status,
  event and housekeeping writes. A Task Scheduler kill past it loses what had not run: a
  kill before the final journal append leaves `started` for the next run to reconcile; a
  kill after it but before the status write leaves the previous status in place; a later
  one loses only the event or housekeeping.
- Acceptance: enumeration, metadata and reads under SYSTEM on a deny-ACL fixture
  (Everyone: deny on a folder). The privileged open has to cover the directory walk too,
  not just content reads.

## 7. Repository, server and maintenance

- One repository per host on speilegg's rest-server, `--append-only --private-repos`
  (per-host user, so a host can't even read another host's repo; the URL alone is not
  isolation). The server's append-only behavior is described by rest-server. When a lost
  reply is followed by a duplicate-write response, hodd's `write_new` reads the file back
  and accepts matching bytes. Other outcome classes are defined in
  `crates/hodd/src/rest.rs`; the integration scenario is maintained in
  `crates/hodd/tests/rest_server.rs`.
- Repository-missing classification: rustic_backend's config probe throws the HTTP status
  away (`rest.rs:235-249`). Before opening, hodd's supervisor makes its own `HEAD
  <url>/config` with the same credentials and classifies 404 → exit 10, 401/403 → 1,
  other → 1. Transient failures (timeouts, connection errors, retryable statuses) are
  retried under the repository's retry policy (`[repository] options` `retry`) before
  they are classified. The race between that probe and the open only matters if the repo is
  deleted in between, which append-only rules out.
- **hodd-repo (like rustic_core) writes no lock files** (`backend.rs:50`: `FileType` has no lock variant).
  So restic's prune can't see a hodd backup, and a backup that runs during prune can
  dedup against blobs prune is deleting, which leaves a snapshot pointing at missing data.
  Until M4:
  - speilegg maintenance (`forget --prune`, `check --read-data-subset`) runs only in a
    fixed window that starts after every host's latest possible deadline plus margin;
  - the maintenance script stops rest-server gracefully (it drains on SIGTERM,
    `rest-server/cmd/rest-server/main.go:228`), waits for it to exit, runs restic locally
    on the dataset, then starts rest-server again. A client that survived the outage with
    an index loaded before prune is the residual risk; max-runtime plus the task's
    "do not start a new instance / don't run late" settings close it.
- **M4:** restic-compatible locks in hodd-repo (`FileType::Lock`, create/refresh/remove,
  honour exclusive locks), so the window becomes defence in depth.
- Prune/forget/check run on speilegg with restic (or rustic) and credentials that never
  touch Windows.

## 8. Passwords and keys

- The repository password is a DPAPI blob (`CryptProtectData`, `CRYPTPROTECT_LOCAL_MACHINE |
  CRYPTPROTECT_UI_FORBIDDEN`, no entropy, since a constant entropy adds no secret) at
  `password-file`.
- `hodd password set` reads the password from stdin or a console prompt (never argv) and
  writes the blob to a temp file that **already has** the SYSTEM/Administrators-only ACL,
  then renames it into place.
- Why machine scope: anyone who can read the blob can decrypt it, so the ACL is the
  boundary. Only admins can read it, and an admin can become SYSTEM anyway, so
  SYSTEM-user scope would add nothing and would make provisioning over SSH (an admin
  user, not SYSTEM) awkward.
- Protection against a compromised host comes from append-only + private repos + ZFS
  snapshots, not from keeping the password secret. Each host has its own repository and
  its own restic key (`key add`). The owner's key is never on a host. Separate keys
  unlock the same master key, so they separate credentials, not data.

## 9. Workspace and dependencies

Workspace membership, dependency versions and features are defined in the root
`Cargo.toml` and member manifests; `Cargo.lock` records the resolved dependency versions.
This design does not duplicate those inventories. The `hodd-repo` fork's
provenance is recorded in its README. Excludes stay next to path translation in
`hodd-source`, where original-path semantics are defined. The pure `winattrs` codec remains
separate from Windows-only collection; move it only if a restore or another consumer needs
it.

hodd-vss gained an optional `serde` feature (Serialize/Deserialize on `ShadowMap` and
`BlockReason`/`EdgeState`, plus `ShadowMap::validate`), which hodd enables to send the map
to its worker. Without the feature hodd-vss's dependencies are unchanged.

**Why hodd has its own REST backend.** rustic_backend's `rest` feature turns on reqwest's
`rustls` feature, which in reqwest 0.13 selects aws-lc-rs. aws-lc-sys's build script
compiles C against Windows headers, so the `windows-msvc` lint sweep (clippy from Linux)
can't build it. `crates/hodd/src/rest.rs` is rustic_backend's `rest.rs` adapted
(Apache-2.0 OR MIT, attributed): blocking reqwest, a plain retry loop, rustls with ring
(deprecated in rustls 0.23.48 only for lacking post-quantum key exchange). It also
carries the config probe that keeps the HTTP status (§7). Unlike restic, a range read
takes only a `206` whose `Content-Range` is the requested range, with no content coding,
and reads at most one byte past the range: a server or proxy that ignores `Range` fails
the read instead of sending the whole pack. A whole-file read takes only a `200` with no
content coding whose body matches its `Content-Length`, reading at most one byte past
that length or past a ceiling without one. The ceiling is the size the file's listing
gave where one preceded the read (loading all indexes or snapshots), and a
`Content-Length` above it is refused unread; elsewhere it is 4 GiB, the largest file a
repository's `u32` sizes can address. A listed size is a ceiling, not an expected size,
and comes from the same server, so it catches a reply inconsistent with the listing, not
a server that lies consistently. On top of that, hodd-repo bounds every buffered
whole-file read itself: exact reads take the ceiling their caller passes (the config,
the parent snapshot), index and snapshot enumeration caps each stored file at 256 MiB
whatever its listed size, a key file has its own small ceiling, and metadata saves check
the applicable ceiling before publishing. A backend without its own streaming whole-file
read falls back to buffering, bounded at 64 MiB; the local and REST backends stream.
Cache admission is typed: checked range reads and buffered writes name the file they
touch as a `BackendFile` (index, snapshot, key, config, or a pack with the blob type it
holds), and only indexes, snapshots and tree packs fill the cache; data packs, keys and
the config never do. A buffered whole-pack read carries no blob type, so it reuses a
cached copy only after verifying its id and never admits a new one. Streaming whole
reads and unchecked range reads bypass the cache, and a removal evicts any copy the
cache may hold. As in restic, a successful index load evicts every pack that was cached
before the load and that no index file names (live or prune-marked), so packs a prune
deleted do not stay forever; it is best effort and only costs cache hits. Directories of
other repository ids under the cache root are never removed. A cache miss on a tree pack streams the whole pack
through its hash into a temporary cache file and keeps only the requested range in
memory, so a fill costs the range, not the pack; whole files that are returned
(indexes, snapshots, keys, config) are still held whole. The readback after `write_new` compares
the body with what was written as it arrives instead of buffering it. A directory
listing takes the same reply rules and the same 4 GiB ceiling, and is parsed as it
arrives, so memory follows the entries kept rather than the body; strings over 4 KiB and
nesting deeper than 128 are refused, which bounds the parser's scratch space. hodd-repo's zstd-sys and
ring still compile C in build scripts; the lint sweep stubs the target C compiler and
archiver (`tools/lint-stub-ar.sh`, see `brokkr.toml`), which is sound because a lint
sweep never links. A real Windows build uses MSVC.

**Windows TLS trust.** Hodd installs ring as the rustls crypto provider. Reqwest's
`rustls-no-provider` feature still enables `rustls-platform-verifier`. With hodd's
REST client defaults, the verifier calls Windows CryptoAPI with the default
`HCCE_CURRENT_USER` chain engine. The `ts.net` server certificate must chain to
a root trusted by Windows under the account running hodd, including when the
scheduled task runs as SYSTEM.

**The fork.** M3 first carried `generic_attributes` as a `[patch.crates-io]` on
rustic_core 0.14.0, meant to go upstream. hodd now owns that code as `crates/hodd-repo`
and depends on neither `rustic_core` nor `rustic_backend`: no patch, no gitignored
source tree, and the lock resolves no package of either name. The crate keeps upstream's
licence files and lint set; its README records the upstream commit and every change made
since. Stock restic must still read what it writes: the interop test (`rest_server.rs`)
is the proof after any change to it.

## 10. CLI

```
hodd backup        [--config PATH] [--dry-run] [--no-vss] [--task-time-limit-minutes N]
                                                              # the scheduled run (supervisor)
hodd status        [--config PATH] [--json] [--max-age 24h]
hodd password set  [--config PATH]                            # stdin/console -> DPAPI blob
hodd init          [--config PATH]                            # owner only: init repo
hodd snapshots     [--config PATH] [--json]                   # convenience listing
hodd check-config  [--config PATH] [--test-path P ...]        # parse, show excludes, test paths
hodd check-config  [--config PATH] --task-time-limit [--task-max-runtime DURATION]
                                                              # print the task limit in minutes
hodd vss-test      [--config PATH]                            # create + abort a set, print writers
hodd worker                                                   # hidden; job on stdin
```

`vss-test` as built: uses the configured roots and `vss-writers` policy, prints the
shadow map, writer statuses, findings and warnings on stdout, then aborts the set. Exit
0, 22 if creation failed, 1 if the abort reported problems or did not return within
`vss-cleanup-timeout`. A failed creation prints its writer findings and the failure
summary on stderr (through the logger), so they stay together when stdout is redirected,
and still exits 22. `vss-test` honours interrupts like `hodd backup` (§6.2): it installs
the handler before creating the set, so Ctrl-C does not end the process with the set
held; the set is still released, the handler is removed on every exit path, and an
interrupt is then reported with exit 130. On a console close the abort wait ends at the
same close deadline as `hodd backup`'s release; a close while the shadow map is being
printed to a stalled stdout can still end the process before the abort is signalled.

Restore: restic (or rustic) until M6.

## 11. Milestones (build order)

1. **M1: live pilot on one host.** hodd-source with live reads (identity roots),
   excludes and presets, DPAPI password, supervisor and worker, deadline, run lock, status
   and exit codes, one SQL COPY_ONLY hook with its manifest checked in the committed
   snapshot, parent selection. Runs as a SYSTEM task into a **disposable** append-only
   repository next to option A. Acceptance: two runs (the second incremental); deny-ACL
   fixture readable; `restic check`; `restic restore` of one file and of the `.bak`;
   restore the `.bak` into a scratch SQL instance and run `DBCC CHECKDB`. Basic restic
   interop is proven here, not later.

   Built so far: `hodd-source` (ShadowSource, excludes and presets, roots, reparse
   parsing, Windows walk), `hodd` (config, supervisor and worker, journal, reconciliation,
   parent selection, hooks with manifest check, status, exit codes, run lock, DPAPI,
   privileges, job object, own REST backend), `hooks/sql-backup.ps1`. Tested on Linux
   end to end against a local repository (`crates/hodd/tests/e2e.rs`); the rest-server +
   restic interop and lost-reply tests are `crates/hodd/tests/rest_server.rs`, run in
   every check on Linux x86_64 against the release binaries in `interop-bin/`. Also built: Ctrl-C handling (exit 130),
   `FilesNotToBackup`, the run-time root alias check, `ps/register-task.ps1`. Everything
   under `cfg(windows)` is unproven until run on the scratch VM.
2. **M2: VSS and event log.** hodd-vss wired in (`required|preferred|off`, writer policy,
   writers in status), and handle-relative live traversal (§2) before `preferred`
   fallback is allowed in production. Acceptance: open files read from the shadow copy in a real
   scheduled SYSTEM worker child; Event Log entries seen by whistle.

   Built so far (unproven on Windows): the supervisor's VSS step and release (§6.2 as
   built), the shadow resolver in the job, writers and findings in status, the event log,
   handle-relative traversal (§2), `hodd vss-test`. The ordering, fallback and exit codes
   are tested on Linux through the fake provider.
3. **M3: Windows metadata.** `generic_attributes` on the core's `Node`, the
   winattrs codec, SD/attributes/creation time/EA collection. Acceptance gate: `restic
   restore` on Windows reproduces owner, DACL, SACL, attributes, creation time and EAs on
   the deny-ACL and attribute fixtures. Built (§3 "As built"); the Windows acceptance run
   is still open.
4. **M4: locks.** restic-compatible locks in hodd-repo. The maintenance
   window stays as defence in depth.
5. **M5: rollout.** Production repository per host, db → hsv-db → DCs (system state hook)
   → frafjord. Option A and Acronis stay until a whole-server restore from speilegg to a
   scratch VM has succeeded.
6. **M6: hodd restore** applying generic attributes (built new in `hodd-repo`).

## 12. Testable on Linux

Linux's `PathBuf` doesn't parse drive prefixes (`C:` is a normal component there). So
everything Windows-path-shaped is tested as strings/UTF-16 through hodd-vss's portable
`path` module and hodd's own string matchers. The supervisor's OS side has no trait and
no injected context: `crates/hodd/src/platform.rs` is the one OS
module, with a `cfg(windows)` and a Unix variant of each call (process containment and
supervision, privileges, registry and host-path lookups, the event log, DPAPI and private files, terminal echo, the
interrupt handler). It holds all of the binary's unsafe code: the crate denies
`unsafe_code` and only that module allows it. The lock is std's `File::try_lock` on both,
and the Linux tests spawn the real binary as supervisor and worker. The supervisor's
decisions are pure functions over observed facts, unit-tested (the commit rule, the VSS
release rule, the task time limit, the maintenance window); the run itself reads the
clock, run id, environment, worker executable, VSS provider and interrupt state at the
sites that act on them, and its wiring is tested end to end with the environment-selected
fakes (§6.2).

- Config parsing, presets, exclude matching on Windows path strings.
- Root parsing and lexical overlap rejection (expected: rejected); hodd-vss `ShadowMap`
  (its own tests).
- winattrs codec: golden JSON taken from a **restic-produced** Windows snapshot (one-time
  fixture made on Windows with restic, then committed), plus round-trip and the FILETIME
  example above.
- ShadowSource with a test `Resolver` that maps `/orig/...` to a fixture dir: the snapshot
  records the original paths; iterator ordering with empty dirs, odd names, a `Blocked`
  subdirectory.
- End-to-end: worker plus supervisor (the Unix `platform.rs` variants) against `rest-server
  --append-only --no-auth` on localhost (the fixture tests interop, not the per-host
  users of production's `--private-repos`), then `restic check`, `restic ls`,
  `restic restore`, `restic cat snapshot` (run tag, `error_count`), and a
  parent/incremental run. Lost-reply handling is owned by `crates/hodd/src/rest.rs`: an
  uncertain `write_new` (the files written once at init or key creation; the list is in
  `rest.rs`) is read back and compared there. Everything written through `write_bytes`,
  snapshot files included, has no readback; a lost reply to the snapshot write leaves
  `commit = unknown`, and the next run's reconciliation (§6.2 step 2) finds the
  snapshot by its run tag. The integration scenario is maintained in
  `crates/hodd/tests/rest_server.rs`.
- Supervisor VSS behaviour (modes, `complete` only after commit, `abort` otherwise, the
  bounded release, `vss-test`) through the Linux fake provider; Ctrl-C (SIGINT during a
  hook → 130 with status); the root alias check with symlinks.
- Not on Linux, on a Windows Server 2022 scratch VM instead: the drive-tree layout (`/C/...`),
  VSS, DPAPI, privileges, SD/EA collection, reparse handling, job objects, the production
  supervisor, the event log, the SYSTEM task.

## 13. Review record (codex)

Round 1 (draft) → round 2 (resolutions) → round 3 (process model, parent, patch, layout).

| # | codex objection | resolution |
|---|---|---|
| 1 | Shim dismissal overstated: restic already does VSS, metadata, password-command | Agreed; the justification is now control of traversal/paths/metadata/orchestration (§1) |
| 2 | Iterator contract stricter than "sorted roots"; overlapping roots break it; skipping depth 0 loses root ACLs; `follow_links(false)` isn't a reparse policy | Overlaps rejected; subdirectory roots emitted; reparse policy and swap check (§2) |
| 3 | `copy` doesn't drop generic attrs (copies blobs by id); RawValue needs explicit Eq/Ord and null handling | Claim corrected; manual Eq/Ord, null = empty (§3) |
| 4 | `process::exit` watchdog skips cleanup, VSS completion, always-after hooks; commit can be ambiguous | Supervisor + worker child, cleanup budget, run-id tag reconciliation (§6) |
| 5 | Aborting VSS while the worker still runs causes counted read errors → misleading partial snapshot | Worker is terminated and reaped **before** VSS release (§6.2 step 7-8) |
| 6 | Exit 1 = "no snapshot" unsafe; 401/403 look like "repo missing" in rustic_backend; 11/12/130 semantics | `commit` field, own 404 classification, 11 documented as local lock (§6.3) |
| 7 | rustic_core writes no locks: restic prune can't see hodd | Maintenance window + rest-server stopped during prune; M4 upstream locks (§7) |
| 8 | restic Windows snapshots have inode 0, ctime = mtime → unsafe as parents | Explicit hodd-only parent passed to `Repository::archive`, none otherwise (§6.2) |
| 9 | DPAPI machine scope: any reader decrypts; constant entropy is no secret | Kept machine scope (ACL is the boundary, admins can be SYSTEM anyway); entropy dropped; ACL set before rename (§8) |
| 10 | M1 too big; interop proof belonged earlier; `.bak` must be in the **committed** snapshot; VERIFYONLY ≠ CHECKDB | M1 shrunk, interop + CHECKDB in M1 acceptance, event log to M2, ACL round-trip gates M3 (§11) |
| 11 | `[patch]` must yield one rustic_core for both crates | Pin by rev, commit lock, check the tree; since superseded by the fork (§9) |

Round 4 (final pass over the rewritten doc) raised: lexical normalisation can't see
aliases; ancestor-swap on live reads; use hodd-vss's `resolve`/`MountPolicy` names and
bound `complete`/`abort`; Go mode bits and SD access rights; a glob + mtime can't prove
fresh artifacts; restic's `snapshots --json` hides `error_count`; `running` status
erases unknown commits; `hodd` tag isn't provenance; SYSTEM ignores RunLevel; rustic's
REST backend treats a duplicate POST's 403 as an error; Linux `PathBuf` can't parse drive
prefixes. All were adopted (§2, §3, §5, §6, §7, §12).

Every recorded disagreement was resolved by adopting codex's point or by an argued
compromise (#9). The round-4 additions were not argued further. They are **unverified
design**, to be proven by their milestones' acceptance tests: handle-relative traversal,
manifest checks, the run journal, junction/mode encoding against a restic fixture, and
VSS cleanup bounds. The points left open are owner decisions (§14).

## 14. Open questions (owner)

- **ADS:** which data, if any, needs alternate data streams (requirement §3.1)? restic's
  format has no place for them. Options: accept the loss, or store them as extra
  `file:stream` nodes that restic would restore as odd-named files (breaks the "restic
  restores it faithfully" goal).
- SQL: full `COPY_ONLY` daily vs. adding differentials, given churn at about 100 Mbit/s.
- wbadmin target volume per DC (critical-volume restriction).
- The maintenance window's times versus each host's schedule and max-runtime.
- Whether `hodd init` should exist at all, or repos are created only from plantasjen with
  restic.
