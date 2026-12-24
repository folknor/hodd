# Research: restore, ls, dump, find, diff

Scope: what hodd must build for these surfaces, what restic and rustic learned the hard
way, and what hodd should take, change or drop.

## How to read this

Everything comes from reading source, tests, changelogs and git history. Nothing was built or
run. No Windows behaviour was observed.

Evidence marks:

- **[V]** verified in source or changelog.
- **[I]** inferred from source plus knowledge of an operating system API. Test before relying
  on it.

Partner marks, from the review described in section 12:

- **[P]** the codex partner checked it and confirmed it.
- **[P*]** my first draft was wrong or too strong, and the text here is the corrected version.
- **[P+]** the partner found it. I then checked it myself where the mark is `[P+, V]`.
- No partner mark: the partner gave no specific verdict.

Paths starting `internal/`, `cmd/` or `changelog/` are in `research/restic`. rustic paths are in
the clones under `research/`. hodd paths are relative to the repository root. The restic clone is
ahead of the pinned 0.20.0; "unreleased" items are not in the binary the interop tests use.

## 1. Summary

1. **hodd cannot read file content back today [V, P].** The index keeps data blobs as ids only,
   without pack locations. Restore and dump wait for that. `ls`, `find` and structural `diff` do
   not, because tree blobs are readable now.
2. **Take restic's restorer as the model, and rustic's code as neither model nor base [P].**
   Restic orders reads by pack, tries other copies and isolates most errors per file. rustic's
   useful parts are ideas: comparing a destination with a snapshot, and grouped `find`.
3. **Represent unknown information explicitly [P+].** This is the central correction from the
   review. Today a file that was not read looks like an empty file, an unread directory looks
   empty, and an uncaptured attribute looks absent. Most destructive restore failures start
   there. Capture must record what it did not capture.
4. **A stock restic restore of a hodd snapshot over a live Linux tree can remove ACLs and file
   capabilities [V, P+].** See L6. The documentation should warn about it now.
5. **Publish files through a private staging directory and a rename, using handle-relative
   operations throughout [P].** Verify by reading back, and count every metadata failure.
6. **Refuse deletion of extras for any snapshot without positive coverage information [P\*].** No
   snapshot made so far has it.
7. **Dependency order:** capture markers, content reader and walker; then `ls`, `find`, `diff` and
   `dump`; then restore to an empty target; then restore over existing files; then deletion.

## 2. What hodd records today

Sources: `crates/hodd-source/src/source.rs` (`node`, `ShadowWalk`), `sys/windows.rs`
(`stat_full`, `open_meta`, `security_descriptor`, `extended_attributes`), `sys/unix.rs` (`lstat`),
`winattrs.rs`, `reparse.rs`, `mode.rs`, and `crates/hodd-repo/src/archiver/tree.rs`
(`ancestor_metadata`). All rows are [V].

| Item | Windows | Linux | Partner |
|---|---|---|---|
| Content and size | Files that could be read; size 0 for metadata-only files | Files that could be read | [P*] |
| mtime | yes | yes | [P] |
| ctime | ChangeTime | yes | [P] |
| Creation time | `windows.creation_time` | no | [P] |
| atime | copy of mtime | copy of mtime | [P] |
| Mode | synthesised; directories and symlinks 0777 | Go mode with setuid, setgid, sticky | [P] |
| Owner and group | in the security descriptor (SD) | numeric ids only, no names | [P] |
| DACL, label, attribute and scope ACEs | requested; may fail per entry; never for links | n/a | [P*] |
| SACL | when the handle allows it | n/a | [P*] |
| xattrs, POSIX ACLs, capabilities | n/a | **no** | [P] |
| Extended attributes (EAs) | yes; names lossy, flags discarded | n/a | [P*] |
| File attributes | yes; provider bits removed only for some entry kinds | n/a | [P*] |
| Alternate data streams | **no** | n/a | [P] |
| Link target | encoding kept, but target choice and prefix are wrong | raw bytes | [P*] |
| Directory or file symlink | from the directory attribute bit | n/a | [P] |
| Junction or symlink | **not distinguished** | n/a | [P] |
| Hard links | device, inode, link count; 128-bit ids folded to 64 | same | [P] |
| Sparse layout | attribute only | nothing | [P] |
| Devices, fifos, sockets | n/a | yes; rdev for devices | [P] |
| Volume root metadata | **no** | **no** | [P] |
| Ancestors of a root | **synthesised, unmarked** | **synthesised, unmarked** | [P] |
| Unpaired surrogates, raw bytes in names | yes, but root paths must be Unicode | same | [P*] |
| Case-sensitive directory flag, short names, object ids, inode flags | no | no | [P] |

### 2.1 Details that matter

- **Synthesised ancestors [V, P].** For root `C:\Data\Shares`, the nodes `C` and `Data` have mode
  0755, the effective uid and gid on Unix, no times and no SD. Nothing marks them.
- **Omissions are mostly silent [V, P\*].** Exclusions, marker and size exclusions, cloud entries,
  blocked mounts and access failures give walk notes, not always source errors. A snapshot with
  `error_count` 0 can still be incomplete. `SnapshotFile` has no excludes field, unlike restic's.
- **Mounts [P+].** A mount can be kept as a link, crossed, or flattened to an empty directory. For
  a crossed mount, the target volume root's metadata is lost.
- **Links [V, P+].** Links never carry an SD or EAs, so recording the link kind alone does not make
  them complete.
- **SACL loss can be silent [V, P+].** In `open_meta`, an access-denied result on the first open
  falls back to low access without a `SaclDropped` note. Only the missing-privilege case warns.
- **Hard links [P\*].** Names are processed separately, so a live capture can record different
  content for two names of one file. Content may also come from the parent without a read.
- **Junctions [I, P\*].** SMB clients evaluate symlinks themselves, and policy can forbid it, while
  the server resolves junctions. A junction in a share restored as a symlink may stop working.
- **EFS [I, P\*].** Files encrypted for other users will generally fail to read, unless a recovery
  key applies. If one is read, the snapshot holds plaintext with the encrypted attribute set.

### 2.2 Capture changes to make first

Unknown generic attributes make restic warn once and continue (`internal/data/node.go`) [V], so
these can be additive. Cover each new key in the interop test.

1. **Coverage [P+; settled].** Record these as separate facts:
   - Immediate membership of this directory is complete. Positive form; absence means unknown.
     Bind it to the subtree id it certifies. Restic's `RewriteTree` replaces the subtree of a node
     but keeps its other attributes, so an unbound marker would outlive a filtered tree [V].
   - Root membership is complete. The root has no node, so this goes in a new snapshot field bound
     to the root tree id. Restic drops unknown snapshot fields on rewrite, which safely gives
     "unknown" [V].
   - This entry's content was captured, or why not.
   - Each metadata family was captured, absent, or unknown.
   - This directory is real or synthesised.

   The place to set the marker is `TreeArchiver::add` at `EndTree`, where file results have settled,
   and `finalize` for the root. `archiver.rs::walk` currently drops scan errors before that point,
   so omissions must become events in the pipeline.
2. Linux xattrs in the existing `extended_attributes` field, and user and group names.
3. Real metadata for ancestors and volume roots.
4. Link kind, substitute target and relative flag; also SD and EAs of links.
5. Raw EA names and flags.
6. Alternate data streams: detect them and raise a run note. **Do not store them as `name:stream`
   files [P+], and do not hide blob ids in generic attributes [V, P].** Restic's `FindUsedBlobs`
   follows only file content, so stock prune would delete those blobs. Small inline streams are
   possible. Large ones wait for the new format.
7. The source platform and naming rules, so a reader need not guess from path shapes [P+].
8. The full 128-bit file id. Useful, but not a gate for restore.
9. **Keep writing atime [V, P\*].** I first proposed omitting it. Restic's field is not optional, and
   a missing value becomes the zero time that causes L3.

## 3. hodd-repo: what helps, what hinders

### Helps [V, P]

- `Repository::{open_with_read_warnings, get_snapshot, get_all_snapshots, get_tree,
  node_from_snapshot_and_path}`, with `crates/hodd/src/commands.rs::snapshots` as a model for a
  read-only command.
- Blob ids are checked, other live copies are tried and recovery is reported.
- REST ranged reads insist on 206 and retry transient failures.
- With a cache, a cold tree pack miss fetches the whole pack, which suits walking.

### Hinders

| Problem | Where | Partner |
|---|---|---|
| No data blob locations | `IndexCollector::new` | [P] |
| No public content API, no coalesced reads | `Repository` | [P] |
| Corrupt download of an uncached blob is not refetched | id check is outside the REST retry | [P] |
| One unreadable index file fails the index load | `GlobalIndex::load` | [P] |
| Blobs in packs marked for deletion are not available to a normal read | `GlobalIndex::load` | [P+, V] |
| Damage anywhere in a tree pack rejects an intact tree in it, when cached | `CachedBackend::read_partial_checked` | [P+, V] |
| No order, duplicate or destination-safety checks on names | `Tree::from_json` | [P*] |
| One undecodable name loses the whole tree on Windows | `deserialize_node_name` | [P] |
| Unknown node type loses the whole tree | `NodeType` | [P] |
| Path lookup is host-dependent, takes the first match, does not check for a directory | `Tree::node_from_path` | [P+] |
| No general snapshot selector; `latest` could skip unreadable snapshots silently | `SnapshotFile::list_all` | [P+] |
| Snapshot equality compares time only | `SnapshotFile::eq` | [P+] |
| Decompression bound comes from the index's own claim | `read_encrypted_from_partial` | [P+] |
| Whole tree decoded into memory | `Tree::from_json` | [P+] |
| No repository locks | documented in `backend.rs` | [P] |

A full index costs about 56 bytes per data blob against 32 for ids only, before overheads [I, P].
A selective restore can walk first, then keep locations only for wanted ids.

On Linux, `C:\x` is one path component, so a Windows snapshot cannot be addressed naturally from
a Linux recovery machine.

### Proposed boundary

Restore sees snapshots, trees and content by blob id. The internal modules are not public today,
but `lib.rs` also exports backend and blob types, so the boundary has to be designed [P*].

- **Bulk reads: push [P].** The caller submits a request and receives verified blobs in the
  engine's order. Coalescing, retry, fallback, decryption and parallelism stay behind it.
- **Dump: an ordered reader** with bounded lookahead in file order. Reordering the push stream could
  need the whole file in memory [P+].
- **Lengths** must distinguish known, missing and contradictory. Two index entries for one blob can
  claim different lengths [P+].

Contract [P+]: each requested id gets exactly one outcome; offsets use checked arithmetic and
must sum to the file size; repository failures are separate from sink failures; queues are bounded;
cancellation works while one blob is being written to many places.

Memory [P+; settled]: account in bytes for encrypted ranges, decoded blobs, queued writes, open
files and tree blobs across all workers. A single file node can hold a huge content list, so budget
for it or decode it incrementally. Apply an independent ceiling before trusting a declared length.

## 4. Restore design

Unless marked otherwise, this section is the position both sides agreed on.

### 4.1 Selection

- Snapshot by id prefix or `latest` with host, path and tag filters. Ambiguity is an error, and so
  is `latest` when unreadable snapshots could hide a newer one, unless the user accepts it.
- A subtree path in `C:\Users\x`, `C:/Users/x` or `/C/Users/x` form on every host.
- Includes and excludes in one pattern language with backup. The current engine is unsafe for
  Linux: `excludes.rs::match_key` folds ASCII case and turns every backslash into a slash, though a
  backslash is a legal Linux name byte [P+].
- Validate patterns before opening the repository (restic pull-3819) [V, P].
- An include that matches nothing is an error. Restic exits 0 [V, P].

### 4.2 Destination

- Require a target. The default and recommended path is a **new or empty** target.
- Restoring to original locations is an explicit mode mapping `C` to `C:\`. It must not follow
  from the target happening to be a root.
- No built-in directory swap. An administrator can rename a finished tree into place. hodd does
  not promise that nobody can reach restored files before the end: on Windows most users may bypass
  traverse checks, so a private root does not hide predictable names below it [I, P*].

### 4.3 Two walks, or three with deletion

No complete stored plan is needed. Trees are cached, so walking again is cheap.

1. **Preflight walk.** Validate, compare with the destination, find conflicts, build the hard link
   table, and print the dry run. It promises only what it could see at that moment.
2. **Execution walk.** Create directories with restrictive access and the right storage policy,
   fetch content in byte-bounded windows, publish entries. Recheck each entry against the
   destination, and create absent entries without replacing.
3. **Final walk.** Delete extras if asked and permitted, then finalise directories in post-order.
   Without deletion it only finalises directories.

If the final walk fails, new directories may be left with restrictive access. The report must
name that state, and a rerun repairs it.

A dry run must not touch the destination. rustic's creates the target directory [V, P+].

### 4.4 Publishing files

Shapes considered: in place as restic does; a temporary beside the target; staging the whole tree.
**Chosen: a private staging directory on the target volume, then a handle-relative rename.** My
draft put temporaries beside their targets, which was not safe enough [P*].

1. The staging directory is 0700, or has a protected DACL for SYSTEM and Administrators. Names are
   random.
2. Set storage state explicitly, since a staged file inherits from the staging directory and not
   from its real parent. That covers compression, encryption, Linux default ACLs and labels.
3. Write blobs. Blocks reused from an existing local file are hashed as they are copied.
4. Apply and read back metadata, then rename.

Why staging must be private: after `fchown`, the recorded owner could rewrite a reachable
temporary before root applies setgid or a capability. Root would then approve tampered content.

On Windows, keep the handle open without write sharing until after the rename. Sharing modes do not
block changes to the SD or attributes, but anyone allowed by the final DACL could make those a
moment later anyway. A temporary closed between windows keeps its private descriptor.

Guarantees to document separately:

- Failure before publication leaves the old file intact.
- Failure after publication leaves the restored file, with a named finalisation failure.
- A hard link group can be interrupted halfway; the report says which names were published.
- A rename is not proof of durability. `durable.rs::ReplaceError` already separates these. Sync once
  at the end, not once per file.

Large in-place rewrites (VHDX, database files) can be a later explicit mode that admits the
original can be damaged.

**Problems in restic's in-place approach:**

- A file whose download failed can still get its final size and mtime (L16) [I, P].
- On Windows its protection for hard-linked files does not work: `extendedStat` never fills in the
  link count [V, P+]. My draft wrongly credited it with that protection.
- On Windows `O_NOFOLLOW` is removed before the content open [V, P+].

### 4.5 Metadata-only changes

If content already matches but metadata differs, changing the existing file also changes every
other name linked to it, perhaps outside the selection. Restic does this even on Unix [P+]. Change
in place only when the link count is known to be 1. Otherwise copy locally and replace.

### 4.6 Content engine

Take from restic (`filerestorer.go`, `repository.go::streamPack`) [V, P]:

- Order packs by first use. Use per-pack maps for files with over 25 blobs.
- Merge ranges, splitting at 32 MiB and at gaps over 1 MiB.
- Try other copies of a failed blob, and retry downloads (issue-3439).
- Buffer a range before writing. Writing one blob to very many places while the download was open
  caused timeouts (pull-4626).

Isolate errors per file as a goal. Restic does not fully achieve it: an unknown blob id aborts the
whole content phase [P*]. rustic opens the file for each write; keep a bounded handle cache instead
[V, P].

### 4.7 Windows metadata

- **Security descriptors.** The contract is the resulting semantics, checked by reading back:
  owner, group, ACE order, masks and flags, inherited against explicit, protected and
  auto-inherited state, absent against NULL against empty DACL, SACL, labels and resource
  attributes. `NtSetSecurityObject` on a handle is the first candidate, `SetSecurityInfo` the
  fallback. My draft treated the first as proven verbatim; nothing read establishes that [P*].
- **Do not touch unselected children.** `SetSecurityInfo` on a directory can propagate to existing
  children [I, P+]. `SetNamedSecurityInfo` is out, being path-based.
- **Restic's history.** 0.19 fixed inherited ACEs restored as explicit (pull-5465). Its tests mainly
  check the protection bit [P*]. On low privilege it writes the DACL and attribute ACEs and drops
  owner, group and SACL [P*]. hodd must report what was not applied.
- **Option: inherit from the new parent.** Publish with the private descriptor and apply inheritance
  afterwards. A failure then leaves a file too restricted, never too open.
- **Order.** Storage state, data, EAs, SD, rename, then times and attributes again on the same
  handle, because a rename may alter ChangeTime [I].
- **EFS.** `EncryptFile` takes a path, and re-encrypting as the service does not restore the
  original user's access. Fail the entry by default; recover plaintext only on request, and check
  the resulting encryption state, since a parent directory can impose one [P*]. True EFS backup
  needs the raw encrypted-file API and is a separate item.
- **Compression and encryption exclude each other on NTFS [I, P+].** Resolve conflicts before
  writing data.
- **Directories need two phases [P+].** Storage inheritance and case sensitivity before children;
  security and times after.
- **Links.** Restic sets creation time without the reparse flag, so it can change the target
  (L19) [I, P].
- **Existing EAs and attributes** are removed only if the snapshot says "captured and absent".

### 4.8 Linux metadata

- Order in staging: chown, xattrs and ACLs, mode, capabilities, times. ACLs and mode affect each
  other, so set and verify them together [P+].
- If ownership fails, do not apply setuid, setgid or capabilities.
- Numeric ids by default. By-name only once names are recorded, never falling back to 0. Restic had
  that bug (issue-22178) [V, P]. rustic did not: it falls back to recorded ids, although its warning
  says UID 0 [V, P*].
- Never chmod through a symlink; rustic fixed that in #650 [V, P*].
- Decide on ownership from actual rights, not euid alone. Restic hides permission errors for any
  non-root user [V, P].
- Fifos do not need root. Devices need `CAP_MKNOD` [P*]. Skip sockets and report them.

### 4.9 Links and hard links

- Create symlinks with the recorded directory bit. Go guesses from the target and defaults to a file
  if the target is missing [V, P].
- Restore a junction as a junction once capture records it. Do not recreate volume mounts by
  default; create a directory and report the target.
- Preflight builds a spillable table per (device_id, inode) within one snapshot: a digest of content
  and shared metadata, selected names, agreement. Link only if the ids are non-zero, the recorded
  count is above 1, and content and **all** shared metadata agree. Otherwise restore separate files
  and report it [P*].
- Metadata unknown on both members is not agreement. More names than the recorded count is a
  contradiction; fewer is normal.
- The digest needs a canonical form. `Node::cmp` compares raw attribute JSON [P+].
- Build a group in staging, publish its names, then finalise once.
- Replace an existing name through a temporary link and a rename. Unlink-then-link, my first
  proposal, loses the old file if the second step fails [P*].
- Verify both ways: linked names share an object, and independent files do not [P+].

### 4.10 Sparse files

Detect zero runs in content for files whose source was sparse, or on request. Set the final length
explicitly so trailing zeros survive. A fresh staged file avoids rustic's bug of skipping zeros over
old data (#704) [V, P].

### 4.11 Existing files

| Mode | Behaviour |
|---|---|
| default | Refuse if preflight sees an existing selected non-directory |
| skip | Keep existing entries, including existing directories' metadata |
| replace | Hash existing content, compare metadata, replace what differs |

My draft also had a mode that trusted size and mtime. It is gone [P*]. `if-newer` is dropped.

- Type changes are conflicts. Restic's `--overwrite never` still removes a file where a directory is
  needed [V, P+].
- Never write through a destination link. Restic replaces such links since 0.17.0 [V, P*].
- Never apply synthesised metadata to an existing directory.
- Never replace a live file from a node whose content is marked uncaptured. In old snapshots, treat
  an empty node over a non-empty file as a conflict.
- **Named streams [P+].** Replacing a file destroys its alternate streams. Enumerate them first. Any
  uncaptured stream, or a failure to enumerate, is a conflict unless the user chose to discard
  streams.

### 4.12 Deleting extras

Rules:

- Explicit opt-in, inside a stated destination scope, whatever the repository claims.
- Only in directories with a valid coverage marker. **Refuse all unmarked snapshots.** My draft's
  fallback, refusing when errors were recorded, was unsafe because omissions often leave no
  error [P*].
- Only after every preceding step succeeded: content, security, links and requested verification.
- The contract is the destination as it is at execution. The dry run is advisory.
- Keep and report extras that look newer than the start of the run. This is best effort: a file
  moved in can carry old times.
- Delete by handle, never across a mount or through a link. A protected descendant protects its
  ancestors.
- Compare names by the destination's own rules.

Restic lessons [V]: issue-22181 disabled deletion for unloadable trees, but an out-of-order entry
is still skipped without disabling it, so its live counterpart can be deleted [P+]. rustic deletes
while planning, before any content arrives [P].

### 4.13 Resume

**Rerunning is resuming.** It reconciles the destination with the snapshot again and does not
continue the old run. No journal is needed. Existing content is hashed, never trusted by size and
mtime [P*].

Clean up only inside a staging directory proven to be hodd's by owner, marker file and a held lock,
working on that opened directory. Refuse unexpected contents. A name prefix alone proves
nothing [P*].

Restarting an interrupted large file from the beginning is accepted.

### 4.14 Verification

- Blob ids are checked before writing.
- An optional pass rereads content and compares metadata, links and the set of names. Restic
  verifies content only, and skips files it did not track [V, P].
- An immediate reread proves what the system returns, not that data survives power loss [I, P].
- Share this code with comparison of a snapshot against a live path.

### 4.15 Failures and exit status

Use the numbers in `exit.rs`: 0 complete, 3 finished with entry failures, 1 not run or stopped, 130
interrupted. The restore meanings extend its documented contract [P*].

- Recorded metadata that was not applied is a failure unless the user opted out. Restic exited 0 on
  errors until 0.12.0 (issue-3166) and on metadata errors until 0.17.1 (pull-4958) [V, P].
- An unreadable subtree is one failure; continue. A full disk or lost repository stops the run.
- Report counts per kind, the failed paths, unfinished directories and partial link groups, with a
  JSON form. Quote control characters.

### 4.16 Privileges

| Privilege | For | Without it |
|---|---|---|
| SeRestorePrivilege | Writing past ACLs, setting any owner | Refuse, unless security restore is dropped |
| SeSecurityPrivilege | SACL | Report once |
| SeCreateSymbolicLinkPrivilege | Symlinks; developer mode is another route | Report in preflight |
| SeBackupPrivilege | Reading existing files | Conflicts |

Enable them before any file access (restic pull-5424) [V, P]. `platform::enable_privileges` is
generic [V]. SeTakeOwnership should be unnecessary with SeRestore [I, P].

### 4.17 Hostile or damaged trees

A compromised client holds the repository key and can write any tree, while restores run as SYSTEM
or root.

- Reject empty names, `.`, `..`, `/` and NUL. Require strictly increasing byte order and a subtree id
  for directories. Restic's 0.20.0 fix for an escape through duplicate names (issue-22180) skips the
  offending entries [V, P].
- For Windows, also reject `\`, `:`, reserved characters, device names, and trailing dots or spaces.
- Work relative to handles: `NtCreateFile` with a root directory, `openat` with `O_NOFOLLOW` one
  component at a time. Pin the target root. When reopening a parent, check it is the same
  object [P+].
- Mount crossing needs its own check; neither `O_NOFOLLOW` nor `RESOLVE_BENEATH` prevents it [I, P+].
- `Foo` (a link) and `foo` (a directory) pass a byte-order check. Exclusive creation catches the
  clash for new objects. It cannot tell whether two snapshot names mean one *existing* object, so
  preflight must detect that too [P*].

History [V, P]: restic had a Linux to Windows traversal through `..\test.txt`. rustic fixed traversal
in #590 but still accepts separators in names and follows links in parent directories.

## 5. ls, find, diff, dump

### ls

- List a snapshot or path, recursively on request, long and JSON.
- Exit nonzero when a requested path is missing. Restic exits 0 for a missing path filter, though it
  does fail for a missing `snapshot:subfolder` [P*].
- Show raw bytes escaped, link kind, and uncaptured markers. Drop ncdu output.

### find

- Patterns over many snapshots with host, path, tag and time filters. Reject impossible time ranges
  (issue-5280) [V, P].
- Group equal results, as rustic's `find_matching_nodes` does, but keep **presence intervals**. The
  sequence A, A, absent, A must stay visible, or the question "when did it vanish?" cannot be
  answered [P+].
- Distinguish absent, not captured, outside the roots, and unreadable [P+].
- Cache by tree id and pattern state, with a bound. rustic's is unbounded [V, P].
- Any unreadable tree gives a nonzero exit. Restic skips trees that fail to load, but some structural
  errors do propagate [P*].
- Blob and pack searches belong to repair tooling.

### diff

- Compare snapshots or subpaths, skipping equal subtrees. Report added, removed, type, content and
  named metadata changes.
- **Byte statistics are opt-in.** Distinct-blob totals need lengths from the new index and must also
  visit equal subtrees, or shared blobs look new. Restic does this in `collectDir` [P*].
- Flag content that changed while all other metadata stayed the same. That is what restic's `?`
  means; not only size and mtime [V, P*].
- Do not use `Node::cmp`. It would report differences in JSON spelling and EA order [P+].
- Errors must reach the exit status. Restic suppresses several nested errors and can dereference a
  nil subtree [V, P*].

### dump

- One file to stdout or to a file; a directory as tar.
- Publish file output through a temporary and rename. Restic truncates the target early and ignores
  the close error [V, P].
- The tar trailer is written only after every producer succeeded. A missing trailer helps, but some
  readers accept it, so the exit status is what counts [P*].
- Check content length against the entry size. Link targets must be entries actually emitted. Use
  PAX for long names and xattrs, and define a policy for non-Unicode names [P+].
- rustic writes raw Go mode bits and wrong device numbers [V, P].
- Keep diagnostics off stdout. Refuse binary output to a terminal.
- Drop zip. Document that tar carries no Windows ACLs.

## 6. Take, change, drop

The partner agreed with every row after the corrections above.

| From | Lesson | Verdict |
|---|---|---|
| restic | Pack-ordered coalesced reads with fallback to other copies | Take |
| restic | Per-file error isolation | Take as a goal; its code has gaps |
| restic | Tree order enforcement | Take, in the walker |
| restic | Directory metadata last | Take, with an early phase for storage policy |
| restic | In-place writes | Change: private staging and rename |
| restic | Path-based calls | Change: handle-relative |
| restic | Silent metadata fallbacks | Change: reported failures |
| restic | Removal of unlisted xattrs | Change: only when captured and absent |
| restic | Content-only `--verify` | Change: metadata, links and names too |
| restic | `--delete` guards | Change: positive coverage, separate final walk |
| restic | Trusting size and mtime | Change: hash |
| restic | Exit 0 on missing paths and skipped trees | Change |
| restic | `--ownership-by-name` | Drop until names are captured |
| restic | `if-newer`, zip, ncdu, FUSE | Drop |
| rustic | Comparing destination and snapshot | Take the idea, with the destination's name rules |
| rustic | Grouped `find` | Take, bounded, with presence intervals |
| rustic | Diff against a local path | Take, through the verifier |
| rustic | `SNAPSHOT:PATH` | Take; split at the first colon |
| rustic | Restore code as a base | Drop |
| rustic | Cold storage warm-up | Drop |

Why rustic is a weak base [V, P*]: on Windows it restores times but nothing else, since ownership,
permission and EA functions are stubs; most metadata failures are only warnings; the first content
error stops the restore; deletion runs during planning and its failures are only logged. Commit
7df591b (#493) claims to protect unrelated files from `--delete`, but the code does not.

## 7. What I need from shared pieces

1. **Walker.** Raw names first, host conversion later. One bad entry must not lose its tree. Order
   and name checks, pruning, per-subtree errors, cancellation, bounded prefetch, a two-sided form
   for diff.
2. **Content reader**, as in section 3.
3. **Path type** of raw components with host-independent parsing.
4. **Snapshot selector**, using ids and surfacing unreadable snapshots. Specialised selection exists
   in `supervisor.rs::select_parent`.
5. **Pattern set** with per-platform rules and pruning.
6. **Windows attribute codec** shared by capture and restore, with three metadata states: present,
   absent, unknown.
7. **Quoting** for terminal and JSON.
8. **Locking or index reload** against a concurrent prune.
9. **Recovery policy** for damaged indexes, packs marked for deletion, and intact ranges of damaged
   packs.

## 8. Splitting the work

| Unit | Owns | Depends on |
|---|---|---|
| A. Location index, content reader | hodd-repo index, new content module | |
| B. Walker, path type, name rules, selector | new hodd-repo modules | |
| C. Windows destination | `crates/hodd-restore/src/dest/windows.rs` | destination trait, codec |
| D. Unix destination | `crates/hodd-restore/src/dest/unix.rs` | destination trait |
| E. Preflight, engine, link table, report, verifier | rest of `hodd-restore` | A, B, trait |
| F. ls, find, structural diff | `crates/hodd/src/commands/{ls,find,diff}.rs` | B |
| G. dump; diff byte statistics after F | `commands/dump.rs` | A, B |
| H. Capture: coverage, xattrs, links, ancestors | hodd-source, `archiver.rs`, `archiver/tree.rs`, `tree_archiver.rs`, `file_archiver.rs`, `snapshotfile.rs` | codec |

- Settle the codec, coverage model, destination trait and content API first. A, B, C, D and H can
  then run in parallel; E can start against fakes.
- H is larger than my draft assumed, because omissions must flow through the archive pipeline.
- Give `cli.rs`, `commands.rs`, `exit.rs`, `Cargo.toml` and the README one owner.

## 9. Tests

- Interop both ways, including metadata, and a stock restic rewrite of a marked snapshot.
- Port restic's cases: `TestRestorerSparseOverwrite`, `TestRestoreToFile`,
  `TestRestorerOverwriteHardlinkedPartial`, `TestRestorerRestoreEmptyHardlinkedFields`,
  `TestErrorRestoreFiles`, `TestFatalDownloadError`, `TestStreamPack`, `TestStreamPackFallback`,
  `TestTreeIteratorNullNodes`, `TestRestoreSecurityDescriptorInheritance`; plus duplicate and
  unordered names, traversal, and deletion with an unloadable tree. rustic_core's #585, #589, #603,
  #730, #732 and #746 are worth reading too [P+].
- Hostile trees: `..`, separators, `a:b`, `Foo` and `foo`, a file as a parent, a missing subtree.
- Races: a parent swapped for a link, a file created between preflight and execution.
- Faults: corrupt blob with and without a copy, short range, full disk, interruption at each step,
  repository lost before the final walk.
- Hard links: disagreement in the third name of a group, partial selection, names outside the
  selection, independent files already linked at the destination.
- Windows matrix, for what source reading cannot settle: SD setters and inheritance under different
  parents, propagation to unselected children, sharing during publication, ChangeTime after rename,
  compression and EFS inheritance, FAT and SMB targets.
- `Compare-SmokeTree` already compares owner, group and DACL in full. I first called that weak, which
  was wrong [V, P*]. It lacks SACLs, link metadata, EAs, streams and varied inheritance.

## 10. Questions for the user

1. **Alternate data streams:** is a warning enough until the new format, or should small streams be
   stored inline?
2. **Existing files:** is refusing by default right?
3. **ACLs when restoring elsewhere:** recorded ACLs by default, with inheritance from the new parent
   as an option?
4. **Deleting extras:** is it wanted at all? It is the main reason coverage must be exact, though
   coverage also protects placeholders and helps `find`.
5. **EFS:** is failing the entry by default acceptable?

## 11. Lateral findings

### hodd

- **L1 [V, P\*].** `parse_link` can store `Volume{guid}\` or `UNC\server\share`, which read as
  relative paths. This happens when the substitute name is used; a good print name hides it. The test
  `documented_link_layouts` pins the volume form.
- **L2 [V, P].** `parse_link` prefers the print name, which is display text. Go uses the substitute
  name.
- **L3 [I, P].** Synthesised ancestors carry no mtime, so a stock restore probably dates them 1754. In
  place on Linux it also resets live ancestors to mode 0755 and the backup user's ownership, and
  removes their xattrs.
- **L4 [I, P].** An overwriting stock restore can truncate a live cloud file, because its placeholder
  is stored as an empty file.
- **L5 [V, P].** Alternate data streams are dropped without a run note. `notes/todo.md` says the format
  has no place for them; small ones would fit.
- **L6 [V, P\*]. More serious than I first reported.** Linux xattrs are not captured, and stock restic
  treats the empty list as the wanted state. `nodeRestoreExtendedAttributes` removes every xattr not
  listed, and the default filter allows all names. A privileged restore over a live tree can
  therefore strip ACLs and capabilities from files whose content did not change. On SELinux systems
  the attempt to remove labels may instead fail per file [I, not reviewed by the partner].
- **L7 [V, P\*].** `NodeType` lacks restic's `irregular`, written by 0.17.1 (pull-5057). Restic calls such
  nodes invalid, so these are damaged historical trees, but one still makes its whole tree
  unreadable.
- **L8 [V, P].** On Windows, one Linux name that is not valid WTF-8 makes its whole tree unreadable.
- **L9 [V, P\*].** Tree decoding checks name escaping but not order or duplicates. Parent lookup
  binary-searches the result.
- **L10 [V, P\*].** One damaged index file blocks everything that needs the index. Listing snapshots
  still works.
- **L11 [V, P\*].** An uncached blob that arrives corrupt is not refetched from the same copy, unless a
  duplicate index entry repeats the read. Restic tries again.
- **L12 [V, P].** `notes/todo.md` M6 calls rustic's restore a starting point. For Windows it is not.
- **L13 [V, P].** To revise when restore lands: hodd-repo's README, the `Repository::get_tree` comment,
  `passed_over_keys_warning`, `docs/windows-pilot.md`, `ps/server-smoke.ps1`,
  `scripts/windows-e2e.ps1`, `scripts/windows-sql.ps1`. Keep a stock restore in the tests.
- **L14 [V, P\*].** Restic now writes the config before the key in `init`, because concurrent inits over
  REST could leave a stray key (issue-5717). hodd writes the key first. It documents that callers must
  serialise `init` and relists keys afterwards, which narrows the race without closing it.
- **L15 [V, P\*].** EA names are converted lossily, which can merge two names. EA flags are dropped.
- **L24 [V, P+].** `archiver/parent.rs::reusable_node` checks that a parent's blobs exist, not that their
  lengths add up to the file size. It accepts a zero-size file with content. An inconsistent parent
  node can be copied into every later backup. The index with lengths makes a proper check possible.
- **L25 [P+].** `worker.rs::check_artifacts` checks presence, type and declared size only. The content
  reader could make it check the content.
- **L26 [V, P+].** SACL loss through access denied gives no `SaclDropped` note (section 2.1).

### Upstream restic, for anyone restoring hodd snapshots with it

- **L16 [I, P].** A file whose download failed can be skipped by a later `--overwrite if-changed`.
- **L17 [I, P\*].** `--delete` guards `/` but not a drive root. Restoring a full hodd snapshot to `C:\`
  creates `C:\C\...`, and everything else in `C:\` becomes a candidate for deletion. Warn against it.
- **L18 [I, P].** `--overwrite never` can link a second name to a different, kept file, and then change
  that file's metadata.
- **L19 [I, P].** Restoring a symlink's creation time can change its target instead.
- **L20 [V, P\*].** In tar output, a special node at the top level becomes an empty regular file, and
  nested ones are dropped. Hard links are written as separate files.
- **L27 [V, P+].** An out-of-order tree entry is skipped without disabling `--delete`, so its live
  counterpart can be removed.

### Upstream rustic

- **L21 [I, P].** Writing over an existing file also changes its other hard-linked names.
- **L22 [V, P\*].** The tar device major is always 0. Reversing the shift would not fix it; Linux device
  numbers need proper decoding.
- **L23 [I, P].** On a case-insensitive filesystem, `--delete` can remove `foo` when the snapshot has
  `Foo`.
- **L28 [V, P+].** A dry-run restore creates the destination directory.

## 12. Partner review

Partner: codex, profile `write-l4`, model `gpt-6.3-astra`. Read-only by instruction. Three exchanges.

Session: `01a2a973-f4f6-7052-a375-17bdf2465b57`

Launch ids:

- `research-restore-partner-k7q2vx9m4tbz`: checked the draft claims and attacked the design.
- `research-restore-partner-r2-w8h3np5cjd61`: argued my revised positions P1 to P10.
- `research-restore-partner-r3-f6t1yb7gsk40`: settled the remaining objections.

### Factual claims of mine that were wrong

| Draft claim | Correction |
|---|---|
| Restic protects existing hard-linked files everywhere | Not on Windows, and not for metadata-only updates |
| rustic restores no Windows metadata | It restores times |
| rustic #454 fixed a fallback to uid 0 | It replaced a panic; the fallback is the recorded id |
| rustic #650 covered xattrs | Only chmod |
| Restic replaced links with directories in 0.15 (issue-2578) | That issue is about restoring symlinks; the directory change is in 0.17.0 |
| Restic's `?` compares size and mtime | It compares all remaining metadata |
| Restic issue-2469 was about counting blobs | It was an integer type overflow |
| issue-5003 and issue-5005 were restore bugs | They concern backup and lock retry; dropped here |
| Empty node types are valid history | Only `irregular` is established |
| `Compare-SmokeTree` compares ACLs weakly | It compares owner, group and DACL in full |
| Diff needs only the walker | Not for exact byte statistics |

I checked the hard link, rustic times, #454, 0.17.0 tag, `?`, issue-2469 and `Compare-SmokeTree`
corrections in source. The others rest on the partner's reading.

### Recommendations that changed

| Draft | Now | Why |
|---|---|---|
| Temporary beside the target | Private staging directory | Tampering before setgid or capabilities |
| Resume by size and mtime | Hash and reconcile | Damaged files can match |
| Remove leftovers by prefix | Only in owned, locked staging | User files can share the prefix |
| Deletion allowed if no errors recorded | Refused without positive coverage | Omissions often record no error |
| Coverage marker | Bound to the subtree id | Restic rewrite keeps stale markers |
| Unlink, then link | Temporary link, then rename | A failure lost the old file |
| `NtSetSecurityObject` is verbatim | Candidate, proven by read-back | Not established by source |
| Encrypt before writing | Fail EFS entries by default | Path-based, wrong keys |
| Omit atime | Keep it | Zero time in restic |

### Where the partner changed its position

It first asked for rollback copies, a durable restore manifest, a disk-backed plan, a separate
whole-tree staging operation, and full file ids as a gate for hard links. It withdrew all five.
Hashing on every rerun meets the promised guarantee without a manifest, two walks replace a stored
plan, and matching all shared metadata makes an accidental id collision negligible.

### Disputed

Nothing remains disputed. Its last four corrections are included: the inheritance option publishes
restricted, the timestamp guard is best effort, failure to list streams is a conflict, and memory
limits cover decoded nodes and concurrent work.

Both sides agree that Windows behaviour is unproven until tested. Agreement between two readers of
source is not evidence of how Windows acts.
