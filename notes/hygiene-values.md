# Hygiene: values with more than one owner, and values nobody can find or trust

From the hygiene hunt (six scopes, one Opus hunter each), questions 1-2. Hunt reports are
work documents: an entry may be wrong, and the fix pass verifies before acting. The raw
reports are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-channels.md`,
`hygiene-policy.md`, `hygiene-dead.md`, `hygiene-host.md`, `bugs.md`.

Several hunters noted the same baseline. No `clippy.toml` exists and there is no
`[workspace.lints]`, so no `disallowed-methods`/`-types`/`-macros` rule exists. Only
hodd-repo carries a `[lints]` table (upstream's). The sweep already runs clippy on both
targets, so adding that config is the cheapest enforcement available.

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
- design.md still describes `systemstate.ps1` (only `sql-backup.ps1` exists), and its
  repository-probe text references `rustic_backend` (the probe is in `crates/hodd/src/repo.rs`
  and `rest.rs`).
- The `tests/windows.rs` header mentions a SQL host fixture, but no SQL test exists.

(vss-tooling, hodd-source, wave-2 docs pass)

## VAL-050 - A file node's size has two owners: the stat and the bytes read

`FileArchiver` (`hodd-repo/src/archiver/file_archiver.rs`) sums the chunk lengths it read
into `filesize`, but the node keeps `node.meta.size` from the walker's stat. If a live
file shrinks or grows between stat and read, or a filter-backed read (Data Deduplication,
WOF) returns fewer bytes than the logical size, the stored node's size disagrees with its
content, which restic does not write. Nothing reconciles the two. **Enforce:** one owner:
the archiver sets the size from the bytes read (with a change warning on live reads), or
rejects a mismatch. (hodd-source reparse work)
