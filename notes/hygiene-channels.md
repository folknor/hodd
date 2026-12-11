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

## CHN-024 - Best-effort cache writes and REST retries are log-only

Recovered reads now reach status.json through `ReadWarningSink`. Two classes of event still only
`log::warn!`: a best-effort cache-write failure (`backend/cache.rs` around line 291) and each
REST retry (`crates/hodd/src/rest.rs` around line 854). A run that limped through many retries
shows nothing in status. Decide which of these belong in status, for example a retry count, and
route them through the same sink. (wave-8 lateral finding)

## CHN-025 - An unmapped mount is recorded as a link with no walk note

When the resolver has no mapping for a mount folder, the walker emits a link node
(`crates/hodd-source/src/source.rs` around line 489) and says nothing. The operator cannot tell
from status that a mounted volume's contents were not backed up. Emit a typed walk note for it.
(wave-8 lateral finding)
