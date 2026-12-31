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

## HYG-234 - AGENTS.md says `brokkr check` passes libtest arguments, which its test lane refuses

The Commands section says that arguments after a second `--` go to the test binary. The check sweep in `brokkr.toml`
uses `harness = "nextest"`, and `brokkr man test-lanes` says that this lane refuses trailing libtest arguments. Read,
not run. (swarm work on test synchronization)

## HYG-044 - The handle-relative Windows cache cleanup has not run

Stale-temp cleanup on Windows now opens, checks and deletes everything below the cache root relative to
directory handles and holds no directory against other processes. It is only linted from Linux. A run of the
Windows workflow settles it: `stale_cache_cleanup_holds_nothing_against_other_processes` and
`only_stale_cache_temps_are_removed` in `backend/layout.rs`, the link cases of `scripts/windows-cache.ps1`,
and the walk tests of `hodd-source`, whose relative open moved to `hodd_repo::relative`. (storage)
