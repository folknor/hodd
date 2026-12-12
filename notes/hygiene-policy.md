# Hygiene: per-site policy, ambient dependencies, shared state, unbounded growth

From the hygiene hunt (six scopes, one Opus hunter each), questions 5-8. Hunt reports are
work documents: an entry may be wrong, and the fix pass verifies before acting. The raw
reports are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene-channels.md`, `hygiene-dead.md`, `hygiene-host.md`, `bugs.md`.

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

- `sql-backup.ps1` leaves a run-id-named `<db>.<run>.bak.partial` for every failed or killed
  attempt, so a database that keeps failing grows the stage per run. Removing one needs
  evidence from SQL Server that no BACKUP still writes it: visibility of every request on
  the instance (`sys.dm_exec_requests` needs VIEW SERVER STATE, or VIEW SERVER PERFORMANCE
  STATE from SQL Server 2022), a way to tie a request to the candidate file, and a
  guarantee nothing reopens it after the check. Untestable without SQL Server.
- `Journal::latest` builds one string per unreadable line before any compaction decision
  (the compaction threshold grows with retained history, and compaction can be skipped or
  fail). The preflight read-warning sink queues every repository warning, `RestRetry` and
  `CacheWriteFailed` included, through probe, open and snapshot listing before
  `Diagnostics` caps them. Fix shape: a bounded sample plus count in `latest`; counts
  aggregated at the sink and the string-bearing warnings kept to a sample. A blocking
  bounded channel there would deadlock (the receiver drains only after the calls return).

(hodd-run, hodd-operator)

