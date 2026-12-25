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

## DEF-010 - Parent tree reads run inside the ordered_map input lock

`Parent::process`, including parent tree reads from the backend, runs inside the
`ordered_map` input lock, so every parent tree read stalls all file readers. On a slow NAS this
serialises the start of every directory. The hunter suggests prefetching parent trees in their
own stage. Not a claim break. (repo-pipeline)

## DEF-025 - Fixture::walk takes metadata from the manifest, not from stat

`Fixture::walk` takes all directory and file metadata from `fixture.json` instead of `stat`.
That matches the generator today, but a generator change to modes or mtimes not reflected in
the manifest would go unnoticed, because the verifier feeds those same nodes to the archiver.
(repo-verify)

The 2026-12-13 verification hunt adds: node metadata in the verifier is tautological. Its
`Source` hands the archiver the very `Node` values `Fixture::walk` built from `fixture.json`, and
`check_tree` expects those same nodes back; the verifier never touches hodd-source and never
stats anything. Mode, mtime and size go from the manifest back to the manifest (a stock restic
restore now proves restic reads them back as written); owner is set to the restoring user only so
that restore's lchown is a no-op; ctime, inode, ACLs and `generic_attributes` are never set, so
never checked. It proves the archiver does not mangle nodes it is handed, nothing about metadata
capture. (repo-verify)

## DEF-033 - The Windows EA read stops at 1 MiB

`extended_attributes` stops doubling its buffer at 1 MiB and then turns
`STATUS_BUFFER_OVERFLOW` into an error. NTFS caps EAs at 64 KiB, so this is unreachable on NTFS;
on ReFS or another filesystem it is a warning, not silent loss. The hunter considers it fine as
is. (source)

## DEF-034 - Walker frames hold each ancestor's whole sorted listing

As documented, each active ancestor `Frame` keeps its whole sorted listing, so a single directory
with millions of entries is held fully in memory, twice over during the sort. The source hunter
notes this is documented as a choice, not a defect. (source)

The earlier hygiene account (growth bounded only by the input) listed the same thing: hodd-source
frames hold each active ancestor's whole sorted listing; its proposal for that list was caps
with a counted overflow. (pipeline, operator, repocore, source, vss, storage, tooling)

## DEF-035 - Parent matching across a reparse-class change depends on unproven filter bytes

A file that moves between `File` and `FilterFile` (for example when dedup optimises it) keeps
its size and mtime and is matched to the parent's content. That is correct because the logical
bytes are the same, but it depends on the filter serving identical bytes, which `sys/windows.rs`
calls unproven until run on Windows. (source)

## DEF-041 - Post-complete writer statuses are rarely seen near the deadline

In `complete`, `Budget::until(deadline)` sets the per-phase limit equal to the whole budget, so a
slow BackupComplete can consume all of it and the following writer-status gather is then always
`Unavailable`. This matches the documented "both share the remaining time", so the hunter does
not call it a defect, but post-complete writer statuses are rarely seen near the deadline. (vss)

## DEF-042 - no-start-after does not keep a backup out of the prune window

Admission now refuses (exit 23) when `max-runtime` plus the task margin reaches the
`no-start-after` window, but nothing excludes a backup from a prune. Work that cannot be cut can
outlast the allowance, and a suspended client can resume after the window. It then holds an index
from before the prune, and its unindexed packs may be gone. It can save an index that names
deleted packs, and publish a snapshot with missing data as a success. The next maintenance check
then fails. `docs/maintenance.md` tells the operator to confirm that every client has exited.
(binary-control)

The fix is M4 in `todo.md`: a shared restic lock, taken before the index is loaded and released
after the last write. Stock restic's check, forget and prune open exclusively and refuse any other
lock whatever its age, so an abandoned lock blocks maintenance until someone removes it. The
supervisor has to own the lock, since it can kill the worker. It also needs lock removal in
`rest.rs`, a refusal when the lock found is exclusive, and a documented recovery: before removing a
lock, establish that its holder and any write in flight cannot resume. Stopping on an observed lost
lock is only an extra defence, since rest-server accepts writes without one, and a refresh also
replaces the lock file. Listing the index and packs before publishing the snapshot is not enough:
index batches are saved during the walk, and the client can sleep between the listing and the upload.

## DEF-063 - last_success.time may not be the newest good time

`journal::last_success` takes the last good run that is not known to be gone, in the
first-appearance order of `Journal::latest`, not the one with the greatest time. A run whose
`started` line is older but whose commit was reconciled later sorts by its start, so
`last_success.time` may not be the maximum time among good entries. Harmless while runs are
serialised by the run lock. (binary-reporting)

## DEF-066 - Event message sizing measures the pretty JSON first

`eventlog::message` measures the pretty JSON first and then the compact JSON. The pretty form
always loses, so the first check only saves a parse for small statuses; the trimming arithmetic is
done on the compact form, which is what is sent. Noted as fine by the hunter. (binary-reporting)

## DEF-214 - The hard stop on a second Ctrl-C has not run on Windows

A second Ctrl-C or Ctrl-Break now ends hodd with 130 through `TerminateProcess`, as the README
says. The case `cleanup-interrupt-twice` in `windows-lifecycle.ps1` checks the exit code, the
missing status and that the hook is gone, but it has not run yet: the Windows workflow starts
by hand. Remove this entry once that run is green. (operator)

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

Windows run 51465912829 skipped the SQL job, so it gives no evidence for the two SQL cases below.

## DEF-069 - Artifact path resolution is unproven on Windows

`windows-sql.ps1` now passes a differently cased `-Stage` for the root and a directory below it
and checks the exact recorded path, and `server-smoke.ps1` restores with `--include`. None of it
has run on Windows yet, and short-name and link spellings of `-Stage` are still not exercised.
(windows-scripts)

## DEF-077 - The SQL history assertion has not run, and SYSTEM stays unproven

`windows-sql.ps1` now asserts the snapshot adds no msdb backup history row, or exactly one with
`is_copy_only = 1`. The assertion has not run on Windows yet, log-chain continuity is not
checked, and the hook still runs as the runner's admin, so the SYSTEM login with the documented database permissions is
unproven. (vss, windows-scripts)
