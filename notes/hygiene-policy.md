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

## POL-087 - A crashed password store leaves its temporary file

- `password::store` writes `.hodd-password.tmp-<uuid>` beside the password file and removes
  it only when the replace reports NotPublished. A process death or power loss between
  creating the temporary and the rename leaves it, and nothing sweeps it. With the plain
  format the leftover holds the password in clear text (a DPAPI leftover holds the
  protected blob), so each crash leaves a second copy of the secret that no later store
  removes. Sites: `crates/hodd/src/password.rs` (`store`). Proposed fix: sweep
  `.hodd-password.tmp-` files, as the status temporaries are swept, under a lock that
  every password writer holds, or reserve a namespace and write under one lock file in
  the password directory.

(hodd-operator)

The 2026-12-12 hunt adds: `password::store` also retries without a cap on `AlreadyExists` and
discards the removal error with `_ = remove_file(&tmp)`, so a failed cleanup is hidden too; the
leftovers sit outside any reserved namespace and survive `password set` being re-run. It is
one of four hand-rolled "temp, sweep, rename" implementations (the temp-write entry in
`hygiene.md`). (operator, storage)

**Rec:** fix through that shared helper rather than a fourth sweep of its own.

