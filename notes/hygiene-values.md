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

## VAL-042 - Design docs: intent questions the code cannot answer

Still open, waiting on the owner:
- Whether the block-mount, contention and msdb Windows tests are still planned. The docs
  describe only current coverage.
- The `tests/windows.rs` header mentions a SQL host fixture, but no SQL test exists.

(vss-tooling, hodd-source, wave-2 docs pass)

The 2026-12-12 hunt confirms the second point: `tests/windows.rs`'s header still mentions a
SQL fixture it does not have. (vss)

**Rec:** the msdb question is answered (the Windows workflow's SQL job, `-f sql=true`, found
no msdb history for hodd's non-component snapshot and is recorded in `todo.md`), and SQL
coverage now lives in `scripts/windows-sql.ps1`. Reword the header to point there and close
this entry.

## VAL-106 - A stat size that differs from the bytes read is silent

`FileArchiver::backup_reader` (`hodd-repo/src/archiver/file_archiver.rs`) stores the
bytes read as the node's size, but says nothing when they differ from the walker's stat
size. On a live read that is a file changed mid-backup, worth a status warning;
`FileArchiver` has no per-file warning channel, so it needs one through the archive
outcome into the worker's status. Through a shadow copy, a filter-backed file (Dedup,
WOF) whose read length differs from its stat'ed logical size points at the filter
reopen, and should become a counted file error once a Windows run shows the metadata
handle's logical EOF is trustworthy there. (VAL-050 implementer)

**Rec:** resolved for the live case by d91db84 (a counted, sampled status warning with path,
stat size and bytes read). The filter-backed shadow case still waits on a Windows run; narrow
the entry to that and keep it, or close it if the owner treats the warning as enough.

The 2026-12-13 verification hunt adds: per-file stat size against read size is tested
(`a_file_node_records_the_bytes_read_as_its_size`), but the `p.file_size_changed` reporting is not
asserted by any test. (repo-pipeline)
