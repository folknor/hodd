# Defects

From the defect hunt of 2026-12-13: eight scopes (repo-storage, repo-pipeline, repo-verify,
source, vss, binary-control, binary-reporting, windows-scripts), one Opus hunter each. Hunt
reports are work documents: an entry may be wrong, and the fix pass verifies before acting.
The raw reports are in git history as `notes/hunt-<scope>.md`, removed in the commit that
filed this. Findings that repeat an entry in `bugs.md` are recorded there as addenda; entries
that had been filed as hygiene and are the same mechanism were moved here with their whole
account. Defects demonstrated by the design hunt of the same day (`design.md`) are filed here
too and say so. Sibling documents: `bugs.md`, `hygiene.md`, `hygiene-policy.md`,
`hygiene-values.md`, `design.md`.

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

## DEF-035 - Parent matching across a reparse-class change depends on unproven filter bytes

A file that moves between `File` and `FilterFile` (for example when dedup optimises it) keeps
its size and mtime and is matched to the parent's content. That is correct because the logical
bytes are the same, but it depends on the filter serving identical bytes, which `sys/windows.rs`
calls unproven until run on Windows. (source)

## DEF-071 - Registration's quote and trailing-backslash branches are unexercised

The scheduled backstop and outgrown-registration refusal cases in `windows-e2e.ps1` now pass on
Windows CI. The quote and trailing-backslash branches of `ConvertTo-WindowsCommandLineArgument` stay
unexercised, because registration resolves the config argument to a Windows file path first.
(windows-scripts)

## DEF-072 - The PowerShell 7.2 floor is unproven on Windows

`brokkr check` parses every script and runs the mock tests at 7.2 on Linux. On Windows only CI's newer
release runs, so what needs Windows is never exercised at 7.2; the smoke and e2e stderr redirections
rely on 7.2 behaviour. (windows-scripts)

## DEF-094 - Directories hodd creates on Windows are not made durable

Status, password, lock and repository writes now share one ancestor sync on Unix. On Windows,
directories `password set` or the status write create can still be lost in a crash, since the
write-through rename covers only the file and Windows documents no directory flush; the README
now says to provision those directories beforehand. (found with the shared temporary-file writer)

## DEF-069 - Short-name and link spellings of an artifact path are unproven on Windows

The SQL job passes with a differently cased `-Stage` for the root and a directory below it, and
the recorded path is the on-disk one. Short-name and link spellings of `-Stage` are still not
exercised. (windows-scripts)

## DEF-077 - The SQL log chain and the hook's SYSTEM login are unproven

The SQL job passes its msdb history assertion: the snapshot added no backup row for the test database.
Log-chain continuity is not checked, and the hook still runs as the runner's admin, so the SYSTEM login
with the documented database permissions is unproven. (vss, windows-scripts)
