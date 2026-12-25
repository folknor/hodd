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

## BUG-011 - An interrupt still waits for the roots and local files before the worker

The probe, the open and the snapshot listing no longer hold up a first Ctrl-C, a console close
or the soft deadline: the supervisor stops waiting for them. Before and between them it still
works on its own thread: validating the roots (which touches each root, so a root on a share
that does not answer blocks there), reading the password files, and writing the journal's
binding. An interrupt in that time is noticed only once the call returns, and a console close
can then lose the status. The giving up itself is tested on Linux only. No Windows run has
interrupted a repository request. (hodd-run)

## BUG-058 - Local repository writes are not made durable on Windows

Files `hodd-repo` publishes on Windows now go through a write-through rename
(`hodd_repo::durable`), but `durable::sync_dir` is still a no-op there, so nothing makes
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

## BUG-057 - Mount planning and crossing have not run on Windows

The walker now crosses a volume mount by looking up the captured volume that its target names, so a
rename between planning and the snapshot no longer loses it. The Windows code is only linted. A
Windows run must confirm the mount-folder normalization, the scope proof for folders that cannot be
opened, and the two walk tests whose fixture lets `mklink /j` store the name of a volume that does
not exist. On a host with a mount fixture: a mount below a folder renamed after planning, two
sibling mounts of one volume, and a mount back to the volume of the root, whose warning must name
the root. (vss-tooling)

