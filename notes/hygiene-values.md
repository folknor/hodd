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

## VAL-015 - The set of tunables has no home in any crate

Every scope reported fixed policy values defined where first needed, with no inventory and
no injection point:
- **hodd:** `REAP_TIMEOUT` 120 s (design §6.2 copies it as "2 min"), `POLL`, the
  interrupt handler's 4 s/50 ms, `DEFAULT_RETRY`, `DEFAULT_TIMEOUT`, the backoff of 1 s
  capped at 60 s, `64 * 1024` four times, `MAX_INITIAL_CAPACITY` defined twice with
  different types, `MAX_LISTING*`, the registry buffer sizes, `MAX_MESSAGE` 31,000, the
  hodd_repo log floor, and the +30 min backstop.
- **hodd-repo storage:** the blob cache capacity (with a TODO), indexer
  `MAX_COUNT`/`MAX_AGE`, `STALE_TEMP_AGE`, `MAX_DECODED_FILE`, the scrypt ceilings and the
  `bounded(0)` stream, each in its own private `mod constants` beside format constants.
- **hodd-repo data path:** packer `MAX_COUNT`/`MAX_AGE`/`MAX_SIZE`, the writer queue `1`
  literal, `bounded(0)`, rabin `BUF_SIZE` ("TODO: optimal size"), `RAND_POLY_MAX_TRIES`, the
  4096 `is_zero` block, the `take(5)` sample size, and pariter thread counts.
- **hodd-source:** `MAX_NOTES`, the 64 KiB enumeration buffer and the EA buffer
  1 KiB → 1 MiB.
- **hodd-vss:** the 5-15 s jitter backoff (not in `SnapshotOptions`, not injectable, so the
  retry tests must wait), `complete()`'s phase budget, the volume buffers, and the test's
  60 × 1 s poll.

`check-config` prints neither the durations nor `vss`, `vss-writers`, `tags`,
`no-start-after`, `event-log` or the URL. Proposed fix: a tunables struct per crate
(`run::Tuning`, `RepoTunables`, `DataPathTuning`, `SnapshotOptions` extended), handed down,
and `check-config --json` dumping the validated `Config` via `Serialize`. **Enforce:**
partly; a text rule that `Duration`/size `const`s and `Duration::from_*` live only in those
modules. The hunters differ on whether that is too noisy (hodd-run says it is, repo-storage
and vss-tooling propose it). (all six scopes)

## VAL-016 - Index and packer flush cadence have separate owners

`index/indexer.rs:20-22` (50,000, 5 min) and `blob/packer.rs:57-59` (10,000, 5 min) share
the "flush every 5 minutes" idea and agree by coincidence. Whether they should be tied is an
intent question. (repo-storage, repo-datapath)

## VAL-031 - "Is this blob already stored?" has four owners with different staleness

The owners are `index.has_data` (pre-backup), `indexer.has` (written and indexed), the
packer's `has` (the current pack), and the tree archiver's `has_tree` plus
`LiveReadFailures`. A pack that is sent but not yet indexed is seen by none of them, which is
the `TODO: duplicate blobs` at `packer.rs:291`. Proposed fix: one admission owner with an
in-flight set. **Enforce:** a test across a pack boundary with a slow writer.
(repo-datapath)

## VAL-039 - `ExcludeRules` compiled three times; the wire type is unvalidated

Config load compiles and discards (`config.rs:253`), the supervisor compiles each FNTB glob
alone (`supervisor.rs:298-307`), and the worker compiles again (`worker.rs:133`) and has to
treat failure as fatal. **Enforce:** a `ValidatedExcludes` newtype. (hodd-source)

## VAL-040 - Two Win32 binding stacks for the same calls

hodd-vss generates `CreateFileW`, `DeviceIoControl`, `FSCTL_GET_REPARSE_POINT`, `CloseHandle`
and others through windows-bindgen. hodd and hodd-source import the same calls from
windows-sys. That gives two `HANDLE`s and two constant types (`as u32` everywhere in
`volume.rs`). The design's reason (published-crate footprint) does not apply to an
unpublished pre-1.0 crate. **Enforce:** a dependency or text rule once one owner is chosen.
(vss-tooling)

## VAL-048 - The protocol check has no build identity

`Job` now carries a protocol `VERSION` and the package `RELEASE`, and mismatches are refused.
Two rebuilds with the same protocol and package versions but different code can still
interoperate, because there is no embedded build id. The reason is noted at the constants in
`protocol.rs`. (hodd-run)

## VAL-022 - Cache admission still rides on a loose `bool` hint

One admission predicate now governs cache fills, buffered full reads reuse verified cached
packs, and pack listings evict stale copies. The backend traits still pass cacheability as a
`bool` that most implementations ignore. New pack fills need a tree-pack hint, and streaming
full reads and unchecked range reads bypass the cache. Carrying cacheability in the request
type (`Pack(BlobType)`) would remove the loose flag. (repo-storage)

## VAL-032 - Chunker parameters are still validated per file

The chunker iterators now take checked `ChunkerParams` (with `NonZeroUsize` for fixed-size
chunks). `FileArchiver::backup_reader` still calls the fallible config wrapper for every file,
so a failure there is still classified as a per-file source error. Build the params once at
archive setup and pass them down. (repo-datapath)

## VAL-037 - Two reparse-buffer decoders, neither checking `ReparseDataLength`

The constants are now compile-checked against `windows-sys`, and `ACCESS_SYSTEM_SECURITY` comes
from it directly. `REPARSE_DATA_BUFFER` is still decoded twice: in hodd-source `reparse.rs`
and in hodd-vss `path.rs`. Neither checks the declared `ReparseDataLength` against what it
reads. Merging them needs a portable hodd-vss API that exposes the raw substitute name, the
print name and the symlink flags. VSS uses the raw substitute name for mount verification,
while the walker prefers the print name. (hodd-source, vss-tooling)

## VAL-008 - The run-tag vocabulary has one owner, but no rule keeps it so

`"hodd"` and `"hodd-run="` now live in `crates/hodd/src/protocol.rs`, and snapshot creation,
reconciliation, parent selection and config validation use them. No textlint rule in
`brokkr.toml` flags the literal elsewhere yet. The interop test in `rest_server.rs` keeps the
literal on purpose, as a compatibility assertion, so the rule needs that exception. (hodd-run)

## VAL-043 - The lint package lists are restated because brokkr cannot exclude a package

vss-bindgen now formats with the workspace rustfmt config. `brokkr.toml`'s `[[lint_sweep]]`
entries still list every member except `vss-bindgen` by hand, because brokkr's lint-sweep schema
has no package-exclusion key. A new Windows-bearing crate is not linted until someone adds it.
That needs a brokkr capability (a workspace-minus-exclusions form), or a comment in
`brokkr.toml` saying the list is manual. (vss-tooling)

## VAL-042 - Design docs: intent questions the code cannot answer

Still open, waiting on the owner:
- Whether the block-mount, contention and msdb Windows tests are still planned. The docs
  describe only current coverage.
- design.md still describes `systemstate.ps1` (only `sql-backup.ps1` exists), and its
  repository-probe text references `rustic_backend` (the probe is in `crates/hodd/src/repo.rs`
  and `rest.rs`).
- The `tests/windows.rs` header mentions a SQL host fixture, but no SQL test exists.
- design.md §11 M1 mentions `interop-bin/` while AGENTS.md may still say `research/bin/`.
  Check which is current.

(vss-tooling, hodd-source, wave-2 docs pass)

## VAL-057 - Two pack-size tolerance fields are stored but never read

`min_packsize_tolerate_percent` and `max_packsize_tolerate_percent` are kept in the config
JSON (`repofile/configfile.rs` around line 127), but nothing in the workspace reads them. They
must stay in the format for restic compatibility. Either honour them in pack sizing or say in
the hodd-repo README that they are preserved and ignored. (wave-5 lateral finding)
