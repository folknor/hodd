# Hygiene

From the hygiene hunt of 2026-12-12: eight scopes (supervisor, operator surface, storage,
archive pipeline, repository core, source walker, VSS requester, tooling), one Opus hunter
each, all eleven questions. Hunt reports are work documents: an entry may be wrong, and the
fix pass verifies before acting. The raw reports are in git history (`notes/hunt-*.md`,
removed in the commit that filed this). Defects the hunters found are in `bugs.md`.

Each entry names the scopes that reported it. Where hunters disagreed, both readings are
kept. **Rec:** lines are the orchestrator's recommendation from the session's context, not a
ruling; the fix pass decides.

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

## HYG-011 - Exit codes are restated and the classification differs per command

Residue: run all steps of `ps/server-smoke.ps1` on Windows. CI passes the lifecycle and E2E
scripts, but runs the smoke only with `-FixtureOnly` (small backup and restore). The lifecycle
assertions now read the named `exit_codes` from `check-config --json`. The two Windows
task results that mean unfinished are named once, in `ps/HoddSmoke.psm1`.
(supervisor, operator, tooling)

## HYG-044 - The handle-relative Windows cache cleanup has not run

Stale-temp cleanup on Windows now opens, checks and deletes everything below the cache root relative to
directory handles and holds no directory against other processes. It is only linted from Linux. A run of the
Windows workflow settles it: `stale_cache_cleanup_holds_nothing_against_other_processes` and
`only_stale_cache_temps_are_removed` in `backend/layout.rs`, the link cases of `scripts/windows-cache.ps1`,
and the walk tests of `hodd-source`, whose relative open moved to `hodd_repo::relative`. (storage)

## HYG-006 - The pipeline memory budget is unmeasured

`parallelism/budget.rs` now owns the in-flight memory equation and a test against a stated
ceiling. It is workload-specific (serialized trees have no size ceiling, and a cap would refuse
backups stock restic accepts) and has not been checked against measured peaks: a bench that
stalls the ordered head and the pack writers and records payload bytes per stage, pack bytes in
assembly, queue and write, retained skipped-tree bytes, pending index entries and peak RSS would
validate it. The packer and index five-minute age checks are admission-driven, so idle time and
slow I/O can push index publication past ten minutes. (pipeline, tooling)

## HYG-043 - Archiver state grows with the backup

Status samples, snapshot-listing diagnostics, the key search and profile deduplication are now
bounded; journal compaction keeps unresolved runs and the per-repository cache directories stay,
both for reasons recorded at the code. What remains is in the archiver: `BasicPacker::ids` holds
one id per new blob for the whole backup, `TreeArchiver::skipped` holds the ids of every skipped
tree, and `LiveReadFailures` holds marked bytes. Options recorded by the fix pass: a bounded exact
cache of published ids that may allow a redundant write, a disk-backed set for skipped-tree
membership, and marked bytes kept under a byte budget with spill or a locator for a verified
reread. (pipeline)

## HYG-232 - Extended attribute test fixtures hold raw NUL bytes in the source

The tests of the Linux extended attribute listing in `crates/hodd-source/src/sys/unix.rs` write some name
lists with raw NUL bytes inside byte string literals, in `a_failed_value_keeps_the_others_and_marks_the_list`
and `only_an_unlisted_name_counts_as_removed`, while `attributes_an_ordinary_user_may_set_come_first` writes
`\0` escapes. A viewer may show the raw bytes as spaces, so an edit that retypes such a line changes the test
data, and `rg` takes the whole file for binary. (swarm work on interop coverage)
