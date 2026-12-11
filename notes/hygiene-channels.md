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

## CHN-012 - Unmatched guidance placeholders print literally, and some paths feed formatted text into the template

Substitution is now a single pass, and context values are copied verbatim. Two gaps remain:
- A `{key}` with no matching context still prints literally, and nothing checks the source.
- Cache and local-backend errors (`cache.rs` around line 292, `local.rs` around line 493)
  prepend already-formatted text to the guidance, so braces in an interpolated value still
  enter the template and can match attached context.

**Enforce:** a source-walking test or a builder macro. (repo-storage)

## CHN-005 - The packer's clock warning bypasses the diagnostics channel, and no lint keeps it so

Archiver and parent warnings now reach status through the worker's result or early warnings,
and they are logged once by the supervisor. Two gaps remain:
- The `SystemTime::elapsed` warning in `blob/packer.rs` still logs directly.
- No scoped `disallowed_macros` rule keeps `log::warn!` out of the data path.

Scan errors also still depend on the source attaching an optional `path` context.
(repo-datapath)
