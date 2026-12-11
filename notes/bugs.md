# Bugs

Defects turned up by the hygiene hunt (six scopes, one Opus hunter each). Hunt reports
are work documents: an entry may be wrong, and the fix pass verifies before acting. The
raw reports are in git history (`notes/hunt-*.md`, removed in the commit that filed this).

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

## BUG-001 - Unknown reparse tags back up as empty files (Data Deduplication, WOF, HSM)

`reparse::classify` maps every tag other than symlink, mount point and cloud to
`ReparseClass::Other`. `sys/windows.rs:297` turns that into `Kind::MetadataOnly`, and
`source.rs:388-392` writes it as an empty file node. The unit test uses `0x8000_0013`
(`IO_REPARSE_TAG_DEDUP`) as its example of "Other" (`reparse.rs:201`). On a file server with
Data Deduplication most large files carry that tag. `IO_REPARSE_TAG_WOF` (CompactOS),
`APPEXECLINK`, `HSM*` and `WCI*` behave the same way. For dedup and WOF the filter driver
serves the data on an ordinary read. Past 100 entries the warning shrinks to a count in the
capped `Notes`. Proposed fix: an allow-list of data-transparent tags that are read as normal
files, pinned by a `classify` table test. Whether a dedup file reads correctly with
`FILE_OPEN_REPARSE_POINT`, which every open passes, needs proving on Windows. (hodd-source)

## BUG-002 - Cloud-tagged and unknown-tag directories are stored as file nodes

In `stat_basic` (`windows.rs:293-304`), `ReparseClass::Placeholder` always gets
`ModeKind::File`. An `Other` directory gets `ModeKind::Dir`, but both become
`Kind::MetadataOnly`, which `source.rs:392` writes as `NodeType::File`. The result is a
`"type":"file"` node with `ModeDir|0o777`, which restic never writes. A hydrated OneDrive
folder keeps its cloud tag, so with Files-On-Demand the whole tree, local content included,
is stored as empty files. Design §2 does not cover placeholder or unknown-tag directories.
Proposed fix: carry "is directory" through `Kind`, or descend into cloud directories. Move
the `(attrs, tag) -> (Kind, ModeKind)` mapping into a portable function next to `classify`
so that Linux can test it. (hodd-source)

## BUG-011 - The supervisor can overrun max-runtime without bound, and Ctrl-C cannot stop it

Before the worker starts, `repo::probe`, `repo::open` and `get_all_snapshots` run over REST.
Each request goes through `retry`: 6 attempts × 600 s client timeout + 31 s of backoff, about
61 minutes per request, with a blocking `thread::sleep` between attempts. A NAS that accepts
connections and then stalls holds the supervisor far past the soft deadline. SIGINT only sets
a flag nobody reads there, and there is no second-signal escalation, so repeated Ctrl-C does
nothing. The only bound is Task Scheduler's hard kill, with no status written. Proposed fix:
a budget derived from the soft deadline, passed to `RestBackend`; `retry` checks the deadline
and the interrupt flag before each sleep; a second interrupt exits. (hodd-run)

## BUG-013 - Console close/shutdown grace (4 s) is shorter than the VSS release bound

`interrupt.rs` (Windows) waits at most 4 s for `done()`. After an interrupt the supervisor
kills and reaps the worker, then calls `release_vss`, which is bounded by
`vss-cleanup-timeout` (default 5 min). On close, logoff or shutdown the process is therefore
terminated mid-release and status is never written. Proposed fix: the handler records the
event class, and a pure "budget for stop reason" function shortens or skips the release.
(hodd-run)

## BUG-019 - Reconciled runs report reconciliation time as `last_success.time`

`Entry::new` stamps `now`. A run that committed days ago but is reconciled today gets
today's time, so `status --max-age` reports it as fresh. Proposed fix: take the time from the
snapshot (`s.time`) when reconciling. A future-dated `last_success` (clock skew) also gives a
negative age, which passes the check. (hodd-operator)

## BUG-024 - Plain password files with invalid UTF-8 are rejected, while restic accepts them

Whitespace trimming, BOM stripping and UTF-16 decoding now match restic. hodd still rejects a
plain password file containing invalid UTF-8 bytes, which restic passes through as raw bytes,
because hodd's password API is `String`. Such a repository opens in restic and not in hodd.
(hodd-run)

## BUG-032 - On Windows, names with unpaired surrogates collapse to the same node name

`escape_filename` under `cfg(windows)` is a lossy identity: an unpaired UTF-16 surrogate
becomes U+FFFD, so two such names in one directory produce the same node name.
`NodeType::from_link` is lossy the same way (`node.rs:220-230`). The Windows path has no
test, because the test module is `cfg(not(windows))`, while Linux tests exercise escaping
that production never runs. Proposed fix: decide the Windows encoding deliberately (match
restic's Windows client), and make it a portable, tested function. (repo-storage)

## BUG-039 - windows-bindgen 0.103 output runs against windows-core 0.101

The workspace pins `windows-bindgen = "=0.103.1"` and `windows-core = "0.101.0"`, and
Cargo.lock agrees. `bindings.rs` calls `windows_core::imp::*` macros, which are a private,
unversioned surface. design-vss §2.1/§8 say both are `=0.101.0` "because all windows-rs
crates share the number", and the Rust-1.95 note refers to a version nobody uses. The code
type-checks in the lint sweep but has never been linked or run. Proposed fix: a check that
both crates share a release number. (vss-tooling)

## BUG-043 - Mount folders inside a root are never crossed, even under VSS

`ReparseClass::MountPoint` and the `Kind::Symlink` docs say M2 lets the resolver cross
verified mount folders. The walker stats a child mount point as `Symlink` and records it,
and never asks the resolver about it, so under `MountPolicy::Include` a mount folder inside a
root is always a symlink node. Either the doc claim is stale or crossing is not wired. The
hunter did not check this against `ShadowMap`. (hodd-source)

## BUG-014 - Hook containment beyond the direct child is unproven or partial

On Windows, hooks now run in a kill-on-close job, with a bounded reap after termination. Three
gaps remain:
- Descendants started before job assignment can escape.
- Off Windows, termination covers only the direct child.
- Closing the job cannot cancel work already handed to SQL Server (a running
  `BACKUP DATABASE`).

Job assignment under Task Scheduler, descendant termination and pending-I/O behaviour are
unproven until run on Windows. (hodd-operator)

## BUG-049 - Rebuilt tree bytes are discarded when the index claims the tree exists

`crates/hodd-repo/src/archiver/tree_archiver.rs` (around line 218) drops the rebuilt bytes of a
tree the index says is stored. If every live copy of that tree then fails to read later in the
same backup, the bytes are no longer available for repair, unless the tree was emitted again or
a marked-pack copy happened to read. (wave-2 lateral finding)

## BUG-003 - Profile presets assume every profile sits directly under the profiles directory

The `user-caches` and `onedrive` presets and the FNTB `$UserProfile$` mapping now anchor to the
resolved `ProfilesDirectory`, which supersedes the old `Users\*` match at any depth. They still
assume one directory per profile directly beneath that root, so a profile relocated
individually through `ProfileList\<SID>\ProfileImagePath` is not matched. (hodd-source)

## BUG-037 - `status.json` replacement has no directory-durability step on Windows

Status writes now use a unique temporary file, clean it up on failure, and fsync the parent
directory on Unix. On Windows the atomic replacement has no equivalent durability step for the
directory entry. (hodd-operator)

## BUG-050 - The alias check misses a root that links into a subdirectory of another root

Both identity implementations (`hodd-source/src/sys/unix.rs` around line 61, `sys/windows.rs`
around line 564) resolve each lexical ancestor independently. Take roots `/data` and `/alias`,
where `/alias` points directly at `/data/sub`. The chain for `/alias` holds the identities of
`/data/sub` and `/`, but not `/data`. The overlap escapes detection even though both chains
resolve successfully. (wave-3 lateral finding)

## BUG-051 - REST whole-file reads and publish read-back accept a clean EOF after the body deadline

In `crates/hodd/src/rest.rs`, the whole-file read (around line 477) and the publish read-back
(around line 738) return on a clean EOF before checking the body deadline. A response that
finishes late is accepted rather than refused as a timeout. (wave-3 lateral finding)

## BUG-052 - Relative `windows-system` patterns can still match customer data at any depth

The remaining relative patterns in the `windows-system` preset (`excludes.rs` around line 90),
for example `pagefile.sys`, become `**/...` globs. They match at any depth, so they can exclude
something like `D:\Shares\pagefile.sys` on a file server. Anchor them to the volume roots or the
system root the way the host-rooted patterns now are. (wave-3 lateral finding)

## BUG-054 - The preset key-matching test passes vacuously for host-rooted patterns

`matching_and_is_excluded_share_the_key_for_presets` in `crates/hodd-source/src/excludes.rs`
uses host paths like `E:\Win[Server]`. The compiled patterns then contain glob escapes (`[[]`),
and turning them back into a sample path by text replacement yields a path that matches
nothing. So for host-rooted patterns the assertion holds only trivially. Use host paths free of
glob metacharacters, or build the sample paths from the host paths directly. (wave-3 review)

## BUG-053 - `register-task.ps1`: a short `-MaxRuntime` and relative config paths

An explicit `-MaxRuntime` shorter than the config's `max-runtime` makes Task Scheduler stop
hodd before hodd's own deadline. The script also passes a relative config path through to the
scheduled action without setting the action's working directory. Validation at registration
and the scheduled run can therefore resolve it differently. (wave-3 lateral finding)
