# Bugs

Defects turned up by hygiene hunts (an earlier six-scope hunt, and the eight-scope hunt of
2026-12-12 whose entries start at BUG-200). Hunt reports are work documents: an entry may
be wrong, and the fix pass verifies before acting. The raw reports are in git history
(`notes/hunt-*.md`, removed in the commits that filed them). **Rec:** lines are the
orchestrator's recommendation from the session's context, not a ruling.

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
already in flight is not cancelled, though: ureq runs it to its timeout (cut to the
remaining budget, at most the configured `timeout`). A first Ctrl-C therefore waits up
to that long, and a console close during it loses status. Fixing it needs cancellable HTTP
waits; whether ureq's `Agent::shutdown` can serve is unchecked. The close path (reap, report, VSS
release, the 4 s grace and the repeat-Ctrl-C fallthrough) has not run on Windows.
(hodd-run)

## BUG-058 - Local repository writes are not made durable on Windows

Files `hodd-repo` publishes on Windows now go through a write-through rename
(`hodd_repo::durable`), but `layout::sync_dir` is still a no-op there, so nothing makes
durable: `LocalBackend::create`'s type and shard directories and the root's ancestors, a type
or shard directory a write creates lazily, and, on the `AlreadyExists` path, the entry of an
identical file another writer (possibly restic, without write-through) published, which the
local backend accepts and reports as written. Windows documents no directory-handle flush.
Documented candidates: an admin-only volume `FlushFileBuffers` (volume-wide, heavy per write),
or creating directories under a staging name and publishing them with a write-through
no-replace rename top-down from a durable ancestor (leaves pre-existing directories of unknown
provenance). None of it has run on Windows, nor has the write-through rename's long-path
destination (verbatim disk and UNC forms, unrun on mapped drives and shares). The Windows
workflow's NTFS atomic-write tests pass, but power-loss durability is still untested. (spar
of the status write, storage)

## BUG-057 - A rename between planning and the snapshot misses a planned mount

If an ancestor of a planned mount folder is renamed between planning and the snapshot, the
walker's spelling misses the edge. The mount is then recorded as a link with a warning, and the
child volume, although shadowed, is not walked. A case-only rename can pass `verify_edges`, because
it opens the old spelling, and still misses.

Settled design, needing `resolve.rs` and `source.rs` in hodd-source together with hodd-vss:
stop locating mount folders in advance. The walker meets every mount point in the shadow with its
target in hand. At a volume mount (`is_volume_mount`; `target` is already in Win32 spelling), it
asks `ShadowMap` for the captured volume of that name, ignoring ASCII case, and reads that shadow's
root. No captured volume: a link with today's warning. The recall veto stays. A volume already
active on the traversal branch is not entered again, and the warning names what was not read; no
global visited set, or a diamond loses an arm. The rule also skips reachable data: from root
`C:\Data`, a mount to `V:` that mounts `C:` again leaves out `C:\Other` (planning already refuses
such a cycle when it sees one). `validate` rejects duplicate volume names. `MountEdge`,
`EdgeState`, `BlockReason`, `verify_edges`, `edge_spellings` and the crossing loop in `resolve` go.
`verify_root` and the walker keep opening a root by the same stored `rel`.

Refused: re-spelling or relocating planned folders by path or file id. One planned folder can be in
two places in the shadow, a stale blocked edge can hide an unplanned junction, and it rests on
unproven `OpenFileById` behaviour.

Outstanding on Windows: a run that confirms the mount-folder normalization and the scope proof for
folders that cannot be opened. (vss-tooling)

## BUG-204 - Status and journal publication after a console close are unbounded

`platform.rs` keeps `CLOSE_RESERVE = 1 s` of `CLOSE_GRACE = 4 s` "for the journal and status
writes": cleanup waits end at the close deadline (`at + 3 s`). The status lock wait already ends
there too (it tries the lock once more, then gives up), so it cannot overrun the reserve. What
can is the synchronous work after it: the final journal append (fsync of file and possibly
directory), the status temporary write, its rename and directory sync. None of it can be cut,
and Windows ends the process about 5 s after the event, so on a slow or wedged disk status is
lost. Nothing measures whether 1 s covers it. Fix needs either a measured reserve or writes that
can give up, which plain file I/O cannot. (supervisor)
