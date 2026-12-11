# Hygiene: channels, errors, and secrets in diagnostics

From the hygiene hunt (six scopes, one Opus hunter each), questions 3, 4 and 9. Hunt reports
are work documents: an entry may be wrong, and the fix pass verifies before acting. The raw
reports are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene-policy.md`, `hygiene-dead.md`, `hygiene-host.md`, `bugs.md`.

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

## CHN-002 - The worker protocol shares stdout with every linked crate

Any `println!` in hodd-repo, hodd-source or a dependency corrupts the channel, and the
supervisor's response is to `warn!` the whole line back. Proposed fix: a dedicated pipe
(an inherited handle or fd 3). **Enforce:** at minimum, `disallowed-macros` on
`print!`/`println!` in the worker-linked crates. (hodd-run)

## CHN-026 - A configured cache that fails to initialise degrades silently

`Repository` open (`crates/hodd-repo/src/repository.rs` around line 368) turns a cache
initialisation error into `.ok()`. hodd always configures a cache directory, so permission
denied or a full disk on the cache root leaves only the generic `using no cache` info line, and
every run then refetches tree packs over the network. A cache that was configured explicitly and
cannot be opened should at least reach status as a warning through the existing
`ReadWarningSink`, with its cause. (wave-9 lateral finding)

## CHN-027 - The link-fallback mount note also fires for ordinary junctions

The walker now adds a `BlockedMount` walk note ("recorded as a link; target contents not read")
when a mount point falls back to a link node. `IO_REPARSE_TAG_MOUNT_POINT` covers ordinary
directory junctions as well as volume mount folders (`sys/windows.rs` around line 314), so every
unredirected junction now adds the note. That includes the standard Windows profile
compatibility junctions ("Application Data", "Documents and Settings"), so the note will appear
on nearly every Windows run, under the same "mount points not read" label (`worker.rs` around
line 359) as volumes that were genuinely not read. Two things to do:
- Tell a volume mount folder (its target is a volume GUID path) from a plain junction, and give
  junctions their own note kind or none at all.
- Update the reparse-points section of `docs/design.md` (around lines 91-93 and 151-156), which
  still says an unredirected junction is simply recorded as a link.

(wave-9 review)
