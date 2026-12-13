# Hygiene: values with more than one owner, and values nobody can find or trust

From the hygiene hunt (six scopes, one Opus hunter each), questions 1-2. Hunt reports are
work documents: an entry may be wrong, and the fix pass verifies before acting. The raw
reports are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-policy.md`,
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

## VAL-106 - A filter-backed file whose read length differs from its stat is only a warning

A stat size that differs from the bytes read reaches status as the sampled "files changed
while being read" warning (`BackupDiagnostics::file_size_changed`, asserted by the archiver
and worker tests). Through a shadow copy nothing changes mid-backup, so a filter-backed file
(Dedup, WOF) whose read length differs from its stat'ed logical size points at the filter
reopen instead, and should become a counted file error once a Windows run shows the metadata
handle's logical EOF is trustworthy there. Waits on a Windows run. (VAL-050 implementer)
