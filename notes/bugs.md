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

Files `hodd-repo` publishes on Windows now go through a write-through rename
(`hodd_repo::durable`), but `layout::sync_dir` is still a no-op there, so nothing makes
durable: `LocalBackend::create`'s type and shard directories and the root's ancestors, a type
or shard directory a write creates lazily, and, on the `AlreadyExists` path, the entry of an
identical file another writer (possibly restic, without write-through) published, which the
local backend accepts and reports as written. Windows documents no directory-handle flush.
Documented candidates: an admin-only volume `FlushFileBuffers` (volume-wide, heavy per write),
or creating directories under a staging name and publishing them with a write-through
no-replace rename top-down from a durable ancestor (leaves pre-existing directories of unknown
provenance). Separately, the write-through rename passes an absolute path without the
long-path prefix, so a target past `MAX_PATH` relies on system long-path support. None of it
has run on Windows. (spar of the status write)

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

## BUG-093 - A root's ancestry can change into an unplanned reparse point unnoticed

`ShadowMap::resolve` now fails a root (`Blocked(MountChanged)`) when any mount edge of its
volume sits at or above its handle-derived `rel`. What no edge check can see is an
ancestor of a root (or the root itself) that became a junction, symlink or mount folder
after discovery when no scope planned it as an edge: the shadow path `device + rel` is
then followed by the OS in the snapshot to wherever the new reparse point leads. Catching
it needs shadow-path validation in hodd-vss (open `device + rel` in the shadow and check
it is not a reparse point and has the discovered file id), not more resolver logic.
(vss-tooling)

## BUG-124 - Journal entries name no repository, but a state directory can serve several

Nothing binds a state directory to one repository: configs that share a status file must
share a state directory (config.rs `StatusConfig::file`), and each config names its own
repository. `runs.jsonl` entries carry no repository identity, so a run against repository B
reconciles A's `started`/`unknown` runs against B's complete listing and records them `not`
(supervisor.rs `reconcile`); B's good runs satisfy A's `last_success` freshness; and parent
selection mixes both. The same gap is why journal compaction must keep every good entry
forever (one line per successful run). Fix: either bind the state directory to one repository
id and refuse another, or record the repository id on every entry once the repository is open
(a `started` entry predates the open, so it needs an "identity unknown" form). (hodd-run)
