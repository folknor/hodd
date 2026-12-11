# Hygiene: host assumptions and writes outside owned locations

From the hygiene hunt (six scopes, one Opus hunter each), question 11. Hunt reports are work
documents: an entry may be wrong, and the fix pass verifies before acting. The raw reports
are in git history (`notes/hunt-*.md`). Sibling documents: `hygiene-values.md`,
`hygiene-channels.md`, `hygiene-policy.md`, `hygiene-dead.md`, `bugs.md`.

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

## HOST-001 - `brokkr.toml` hard-codes one checkout's absolute path

`AR_x86_64_pc_windows_msvc` is still an absolute path into one checkout, so another clone
fails in the cc-rs build scripts or silently runs the first checkout's stub. Verified: brokkr
expands `{root}` only in fixture_lint env (tried in the lint sweep, cc-rs got the literal
text); AR cannot be `true` (cc-rs needs the archive file); a relative path fails because build
scripts run in the dependency's directory. A cargo `[env]` relative variable fed through
`sh -c` would work but is a workaround of brokkr, rejected. Blocked on brokkr#253; once it
lands, switch to `{root}`-relative. (vss-tooling, hodd-operator, repo-storage)

## HOST-003 - Tree blobs depend on the host time zone

`RusticTime` serialises node times with `TimeZone::system()` (`repofile.rs:170`), so the same
files produce different tree bytes on hosts with different TZ settings or across a DST
change, which costs dedupe. This is restic-compatible. hodd-source's
`restic_windows_node.rs::with_times_of` exists to mask it. Proposed fix: hand the zone in, or
write UTC (restic parses either). **Enforce:** `disallowed-methods` on
`TimeZone::system`. (repo-storage, hodd-source)

## HOST-005 - Parallelism sized by the core count, three times over

The rayon global pool drives `stream_sized` and `list_all`, so the number of concurrent NAS
requests equals the number of logical cores (possibly 64 or more against a small
rest-server). pariter's default threads are used in the archiver and in both packers, so on a
64-core box that is three pools of 64, each holding up to 8 MiB chunks. Nothing caps this or
logs it. Proposed fix: values in the tunables structs, logged once at start. The hunter could
not open pariter's source to confirm its default. (repo-storage, repo-datapath)
