# Bugs

Defects turned up by the hygiene hunt (six scopes, one Opus hunter each). Hunt reports
are work documents: an entry may be wrong, and the fix pass verifies before acting. The
raw reports are in git history (`notes/hunt-*.md`, removed in the commit that filed this).

```
1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.
```

## BUG-001 - Unknown reparse tags back up as empty files (Data Deduplication, WOF, HSM)

`reparse::classify` maps every tag other than symlink, mount point and cloud to
`ReparseClass::Other`. `sys/windows.rs:297` turns that into `Kind::MetadataOnly`, and
`source.rs:388-392` writes it as an empty file node. The unit test uses `0x8000_0013`
(`IO_REPARSE_TAG_DEDUP`) as its example of "Other" (`reparse.rs:201`). On a file server with
Data Deduplication most large files carry that tag. `IO_REPARSE_TAG_WOF` (CompactOS),
`APPEXECLINK`, `HSM*` and `WCI*` behave the same way. For dedup and WOF the filter driver
serves the data on an ordinary read. Past 100 entries the warning shrinks to a count in the
capped `Notes`. Proposed fix: an allow-list of data-transparent tags that are read as normal
files, pinned by a `classify` table test. Whether a dedup file reads correctly with
`FILE_OPEN_REPARSE_POINT`, which every open passes, needs proving on Windows. (hodd-source)

## BUG-002 - Cloud-tagged and unknown-tag directories are stored as file nodes

In `stat_basic` (`windows.rs:293-304`), `ReparseClass::Placeholder` always gets
`ModeKind::File`. An `Other` directory gets `ModeKind::Dir`, but both become
`Kind::MetadataOnly`, which `source.rs:392` writes as `NodeType::File`. The result is a
`"type":"file"` node with `ModeDir|0o777`, which restic never writes. A hydrated OneDrive
folder keeps its cloud tag, so with Files-On-Demand the whole tree, local content included,
is stored as empty files. Design §2 does not cover placeholder or unknown-tag directories.
Proposed fix: carry "is directory" through `Kind`, or descend into cloud directories. Move
the `(attrs, tag) -> (Kind, ModeKind)` mapping into a portable function next to `classify`
so that Linux can test it. (hodd-source)

## BUG-011 - The supervisor can overrun max-runtime without bound, and Ctrl-C cannot stop it

Before the worker starts, `repo::probe`, `repo::open` and `get_all_snapshots` run over REST.
Each request goes through `retry`: 6 attempts × 600 s client timeout + 31 s of backoff, about
61 minutes per request, with a blocking `thread::sleep` between attempts. A NAS that accepts
connections and then stalls holds the supervisor far past the soft deadline. SIGINT only sets
a flag nobody reads there, and there is no second-signal escalation, so repeated Ctrl-C does
nothing. The only bound is Task Scheduler's hard kill, with no status written. Proposed fix:
a budget derived from the soft deadline, passed to `RestBackend`; `retry` checks the deadline
and the interrupt flag before each sleep; a second interrupt exits. (hodd-run)

## BUG-013 - Console close/shutdown grace (4 s) is shorter than the VSS release bound

`interrupt.rs` (Windows) waits at most 4 s for `done()`. After an interrupt the supervisor
kills and reaps the worker, then calls `release_vss`, which is bounded by
`vss-cleanup-timeout` (default 5 min). On close, logoff or shutdown the process is therefore
terminated mid-release and status is never written. Proposed fix: the handler records the
event class, and a pure "budget for stop reason" function shortens or skips the release.
(hodd-run)

## BUG-014 - Hook containment beyond the direct child is unproven or partial

On Windows, hooks now run in a kill-on-close job, with a bounded reap after termination. Three
gaps remain:
- Descendants started before job assignment can escape.
- Off Windows, termination covers only the direct child.
- Closing the job cannot cancel work already handed to SQL Server (a running
  `BACKUP DATABASE`).

Job assignment under Task Scheduler, descendant termination and pending-I/O behaviour are
unproven until run on Windows. (hodd-operator)

## BUG-037 - `status.json` replacement has no directory-durability step on Windows

Status writes now use a unique temporary file, clean it up on failure, and fsync the parent
directory on Unix. On Windows the atomic replacement has no equivalent durability step for the
directory entry. (hodd-operator)

## BUG-057 - `ShadowMap` matches mount-folder components case-sensitively

`crates/hodd-vss/src/path.rs` (mount lookup, around line 544) compares mount-folder path
components exactly. If topology discovery and directory enumeration spell a mount folder with
different case, which NTFS allows, the edge is missed. The walker then records the mount as an
unmapped junction instead of crossing it. Compare components case-insensitively, as the volume
GUID names already are. (wave-6 lateral finding)

## BUG-058 - FNTB registry values are decoded lossily

`crates/hodd-source/src/fntb.rs` (around line 53) decodes FilesNotToBackup values with
`String::from_utf16_lossy`. An unpaired surrogate becomes U+FFFD, so the exclusion can match a
different file whose name really contains U+FFFD, and miss the intended one. Skip such entries
with a warning, or carry them as WTF-8 the way node names now are. (wave-6 lateral finding)
