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

## BUG-011 - A first Ctrl-C or console close waits out an in-flight REST request

The supervisor's REST work before the worker is now bounded by the soft deadline and
checks the interrupt flag between retries, and a second Ctrl-C is a hard stop. A request
already in flight is not cancellable, though: blocking reqwest runs it to its timeout (cut to
the remaining budget, at most the configured `timeout`). A first Ctrl-C therefore waits up
to that long, and a console close during it loses status. Fixing it needs cancellable HTTP
waits (async reqwest with a cancellation signal). The close path (reap, report, VSS
release, the 4 s grace and the repeat-Ctrl-C fallthrough) has not run on Windows.
(hodd-run)

## BUG-014 - Windows suspended-spawn containment is unproven

Workers and hooks are created suspended, assigned to a kill-on-close job, then resumed
(`platform::spawn_contained`); on Unix they lead a process group, tested for hook
descendants. None of the Windows side has run: the Toolhelp lookup and `ResumeThread` of the
primary thread, nested-job assignment under Task Scheduler, descendant termination with
pending I/O, and whether a supervisor killed between suspended creation and assignment
leaves the scheduled task `Running` (the suspended orphan stays in Task Scheduler's job) or
blocks its next trigger. (hodd-operator)

## BUG-058 - Local repository writes are not made durable on Windows

`hodd-repo`'s `layout::sync_dir` is a no-op on Windows, and `AtomicFile::commit` publishes with
`tempfile`'s `persist`/`persist_noclobber` (`MoveFileExW` without `MOVEFILE_WRITE_THROUGH`). So
on Windows nothing makes durable: a newly published repository or cache file; the
`AlreadyExists` path, where the local backend accepts an existing matching file and returns
success without any rename of its own; and `LocalBackend::create`'s type and shard
directories and the root's ancestors. `hodd`'s `platform::replace_file` (write-through handle,
`FileRenameInfoEx`) covers renames only; directory creation needs a flush primitive Windows
does not document for directory handles. (spar of the status write)

## BUG-057 - A rename between planning and the snapshot misses a planned mount

Exact matching stays (see `ShadowMap::resolve`). If an ancestor of a planned mount folder is
renamed between planning and the snapshot, the walker's spelling misses the edge. The mount is
then recorded as a link with a warning, and the child volume, although shadowed, is not walked.
A case-only rename can still pass `verify_edges`, because it opens the old spelling. One fix is
to re-spell the edge from the shadow handle in `verify_edges`. That needs `VOLUME_NAME_NT`
checked against the parent shadow's device, ancestor reparse points on the route ruled out, the
root's `rel` refreshed when the root itself was renamed, and duplicate keys rejected (in
`validate` too). A path renamed away needs rediscovery in the shadow, or file ids. Separately,
`mount_folders` normalizes every folder on the volume before the planner filters by scope, so a
folder outside the scope that fails to open fails planning. Discovering mounts by walking down
from the scope roots would avoid that. A Windows run to confirm the normalization is still
outstanding. (vss-tooling)

## BUG-068 - A mount replaced by a directory before the snapshot is backed up empty

If a planned mount folder is replaced by an ordinary directory before the snapshot,
`verify_edges` blocks the edge as `MountChanged`. The walker still resolves ordinary
directories through the map, so it records the directory as empty, with a warning. The
directory's real contents in the parent shadow are never read. Fixing this would mean the
walker reading a blocked edge that is no longer a mount point from the parent shadow.
(vss-tooling)

## BUG-070 - A failed repository probe or open writes a status without run history

`supervisor.rs` `main()` returns on a failed `probe` or `repo::open` before it calls
`journal.latest()`, so `self.entries` is still empty when `finish()` builds the status. The
status then has no `last_success` and no `unresolved_runs`, though the journal still holds
them: a NAS outage makes a host look as if it never backed up. Fix: load journal history
before the REST preflight, and reconcile only with a valid listing. Any early return added
for a preflight deadline or interrupt has the same defect. (spar on supervisor preflight)

## BUG-066 - The cloud recall check reads `RECALL_ON_OPEN` from handle attributes

`reparse::classify` treats `FILE_ATTRIBUTE_RECALL_ON_OPEN` (0x40000) as a placeholder
veto, and `stat_basic` feeds it the attributes from `FileBasicInfo` on the entry's handle.
Windows documents that attribute as reported by enumeration only, and the same value is
`FILE_ATTRIBUTE_EA`. If a handle query reports 0x40000 for an EA-bearing entry, that entry
is recorded metadata-only (file) or unread (directory). A recall hint that enumeration
shows and the handle does not is missed. `dirinfo::parse_names` keeps only names, so
the walker has no enumeration attributes to use. Fix: carry the enumeration attributes
per child as a veto hint that can skip a read but never authorize one, and stop reading
0x40000 from the handle. Needs a Windows run to see which query reports what. (hodd-source)

## BUG-067 - Path-fallback directory opens drop the stat'ed file id

`ShadowWalk::list` opens a directory with `open_dir_at(parent, name, expect)` only when
the read path is "parent read path + name". Otherwise (roots, crossed mounts) it calls
`sys::open_dir(read)`, which checks that the handle is a directory but not that it is the
one stat'ed, even where `dir()` holds a `Stat` with an id. A directory swapped between stat
and open on those paths is listed without an identity error. Fix: pass the expected id
into the path open wherever a stat exists. (hodd-source)
