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

## BUG-092 - Windows file identity uses the 64-bit file index

`sys::windows::file_id` builds `FileId` from `BY_HANDLE_FILE_INFORMATION`'s volume serial
and `nFileIndexHigh/Low`. Microsoft documents that on ReFS the 64-bit index may not be
unique; the 128-bit id comes from `FileIdInfo` (`FILE_ID_INFO`). Every identity check
(`open_dir`, `open_dir_at`, `check_file`, the root alias chain) compares that index, so on
ReFS a swapped entry could pass as the stat'ed one. Fix: take `FILE_ID_INFO` (with its
64-bit volume serial) for `FileId`, falling back to the index where the query is not
supported. Unproven until run on Windows. (hodd-source)

## BUG-093 - An explicit root at a mount folder skips the mount's recall veto

A recall attribute on a mount point vetoes crossing it when the walker meets it as a
child (`visit_stat`, `Kind::MountPoint { recall }`). `ShadowWalk::root` resolves a
selected root before any stat, so a root that is itself a mount folder is stat'ed and
listed at the mapped target, and the source mount entry's tag and recall state are never
seen. Fix: stat the source entry of a root that resolves across a mount and apply the
same veto before reading the mapped target. (hodd-source)

## BUG-088 - Overlapping shadow-map keys can select the wrong edge

When the shadow map holds overlapping mount keys `M` and `M\J` and the walker has crossed
`M`, a fresh lookup for a path under `M\J` can pick the longer key rather than the edge the
walk actually took. Raised by the codex partner while fixing the replaced-mount walk; it
is independent of that fix and not verified on Windows. Sites: the shadow-map lookup in
`crates/hodd-vss/src/path.rs` (`ShadowMap::resolve`) and its caller in
`crates/hodd-source/src/resolve.rs`. Fix: resolve against the edge the walk crossed (by
volume and location) rather than a longest-prefix lookup, or prove the two cannot differ.
(vss-tooling)

## BUG-098 - An interrupt after the run's exit is chosen does not change it

`supervisor::run` picks the exit in `main()`, then releases VSS and runs `finish(exit)`.
A Ctrl-C or console close that arrives after `main()` returns (during the VSS release or
the after hooks) is seen by the release wait and hook launch, but the exit stays what
`main()` chose: a committed run reports exit 0 with `vss_release = "unfinished"` or
killed after hooks, not 130. This holds whether or not the release then succeeds within
the grace. Decide whether a late interrupt makes the run exit 130 (and skips after hooks
it has not started), independent of the release outcome, and make design §6.2 say so.
(hodd-run)
