# Hygiene: per-site policy, ambient dependencies, shared state, unbounded growth

From the hygiene hunt (six scopes, one Opus hunter each), questions 5-8. Hunt reports are
work documents: an entry may be wrong, and the fix pass verifies before acting. The raw
reports are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene.md` (the 2026-12-12 hunt), `bugs.md`.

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

## POL-020 - State that grows without bound

- `sql-backup.ps1` removes its own `<db>.<run>.bak.partial` when the server reported the
  statement over (a 3013 with nothing above severity 16) or the promotion rename failed;
  that path is unproven until run against SQL Server. A killed hook or a lost connection
  still leaves one per attempt, so a database whose hook keeps getting killed grows the
  stage per run. Removing those needs evidence that no BACKUP still writes the file:
  visibility of every request on the instance (`sys.dm_exec_requests` needs VIEW SERVER
  STATE, or VIEW SERVER PERFORMANCE STATE from SQL Server 2022), a way to tie a request to
  the candidate file, and a guarantee nothing reopens it after the check.

(hodd-run, hodd-operator)

The 2026-12-12 hunt adds: the hook documents its bounded growth (one `.bak` per database ever
seen, partials only from killed runs) as deliberate. The SQL job in the Windows workflow now
exercises the hook, so the partial-cleanup path is no longer unproven, though a killed hook was
not among its cases. (tooling)

## POL-140 - The rule that only typed config keys are operator settings has no durable home

Commit ab70138 refused a per-crate tunables struct with a ruling that landed in `docs/design.md`
section 4: operator-adjustable runtime settings are typed hodd config keys, checked at load, and
nothing else is a setting; every other limit (reap and close bounds, poll intervals, retry
backoff, buffer sizes, flush thresholds, the parallelism caps) is a fixed value beside the code
that enforces it; injecting clocks or sleeps for tests is a separate concern from where a limit
lives. e8712ac dissolved `docs/design.md`, and no crate README, module doc or code comment now
states the rule. Fixes still lean on it: the refusal of an operator override for the archive
widths cites it only by commit, while `crates/hodd-repo/src/parallelism.rs` says the caps are
internal without saying they are deliberately not settable, and `hooks.rs` restates the
fixed-value half for one constant only. A finding that proposes an operator knob (the archive
widths, the REST backoff, the status lock wait) has nothing in the tree to be checked against,
so it gets hunted again. Fix: state the rule once where the config keys are defined
(`crates/hodd/src/config.rs` module doc) and at `Parallelism`, so both a change that conforms
and one that reverses it have a site to cite or update.
