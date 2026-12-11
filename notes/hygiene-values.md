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

## VAL-008 - Run-tag vocabulary spelled at four or more sites

`"hodd"` and `"hodd-run="` appear in `supervisor.rs` `main` (format and the `*t != "hodd"`
filter), in `reconcile`, in `select_parent` (`contains("hodd")`, `strip_prefix`), in
`config.rs` validation, and in `rest_server.rs`. Proposed fix: a `tags` module with
`HODD_TAG`, `run_tag(id)` and `run_id_of(tag)`. **Enforce:** a text rule against
`"hodd-run="` outside it. (hodd-run)

## VAL-009 - `MAX_ERRORS` restated as prose and applied in two processes

`protocol.rs` documents `errors` as "at most 20". The cap is applied by the worker at
insertion and by the supervisor's `truncate` after concatenation, with different meanings.
The supervisor's warnings have no cap at all. hodd-source's `MAX_NOTES = 100` is a third,
unrelated cap on the same status document, set inside the library. Proposed fix: status owns
every cap; `Notes` takes its cap from hodd; one bounded collection type with an overflow
count. See the bugs document for the truncation defect. **Enforce:** the type.
(hodd-operator, hodd-run, hodd-source)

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

## VAL-023 - scrypt generator parameters and reader limits are separate owners

`KeyFile::generate` uses `scrypt::Params::RECOMMENDED`, while the reader refuses above
`MAX_SCRYPT_MEMORY`/`MAX_SCRYPT_WORK`. If the crate raises RECOMMENDED, hodd writes keys it
then refuses (C006). **Enforce:** a unit test that a freshly generated key has no
`envelope_problem()`, or hodd's own fixed parameters. (repo-storage)

## VAL-024 - Option defaults live in getters

`ConfigFile::extra_verify()` returns `unwrap_or(true)`, and the same holds for `chunk_size`,
`packsize` and `zstd`. This copy is forced by restic's format. What keeps the copies in step
is only that every reader goes through a getter. **Enforce:** `pub(crate)` fields.
(repo-storage)

## VAL-025 - `extra_verify` and `zstd` default to off in `DecryptBackend` and are set afterwards by mutation

`DecryptBackend::new` sets `zstd: None, extra_verify: false`, and `open_raw` sets the real
values (`repository.rs:321-322`). Any other construction site (tests, the config-decrypt
backend at `repository.rs:240`, `commands/config.rs::save_config`) runs without verification.
`DryRunBackend::set_zstd`/`set_extra_verify` decide nothing. **Enforce:** constructor
arguments (taking the `ConfigFile`), not setters. (repo-storage, repo-datapath)

## VAL-030 - Parent-lineage warning has two owners, and they have diverged

`commands/backup.rs:146` warns with the short id, and `hodd/src/worker.rs:207-211`
re-derives the same fact and warns with the full id. One event gives two lines. **Enforce:**
`archive` returns a `ParentOutcome`, and the worker owns the text. (repo-datapath)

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

## VAL-043 - rustfmt settings and the lint package list restated

`vss-bindgen` passes `--edition 2024` (a copy of the workspace edition) and
`max_width=100` (rustfmt's default, matching only by coincidence). A future `rustfmt.toml`
would make `bindings_are_current` fail with no pointer to the cause. `brokkr.toml`'s
`packages` lists every member except `vss-bindgen` by hand. **Enforce:** run rustfmt with the
workspace config; use an exclude form if brokkr has one. (vss-tooling)

## VAL-033 - The drive-absolute helper has one owner, but no rule keeps it so

VSS parsing, FNTB, excludes and roots now share `is_drive_absolute`/`has_drive_prefix` in
hodd-vss `path.rs`. The proposed text rule against re-implementing the byte pattern elsewhere
is not in place. (hodd-source)

## VAL-036 - The `\\?\` prefix has one owner, but no rule keeps it so

hodd-vss `path.rs` owns verbatim-prefix construction, and `resolve::verbatim` returns
`Option` to represent rejection. The proposed text rule against spelling the prefix outside
hodd-vss is not in place. (hodd-source)

## VAL-042 - Design docs: intent questions the code cannot answer

The copied code and config blocks are gone, and the docs now point at the owning files. Still
open:
- The brokkr invocation for regenerating bindings is now known: `brokkr run vss-bindgen`
  works (verified in wave 4). The docs and the drift test's message should say so; the docs
  currently omit it, and the drift test message may still carry the `-p` form.
- Whether the block-mount, contention and msdb Windows tests are still planned. The docs
  describe only current coverage.
- design.md still describes `systemstate.ps1` (only `sql-backup.ps1` exists), and its
  repository-probe text references `rustic_backend` (the probe is in `crates/hodd/src/repo.rs`
  and `rest.rs`).
- The `tests/windows.rs` header mentions a SQL host fixture, but no SQL test exists.

(vss-tooling, hodd-source, wave-2 docs pass)

## VAL-048 - The protocol check has no build identity

`Job` now carries a protocol `VERSION` and the package `RELEASE`, and mismatches are refused.
Two rebuilds with the same protocol and package versions but different code can still
interoperate, because there is no embedded build id. The reason is noted at the constants in
`protocol.rs`. (hodd-run)

## VAL-017 - Repository layout names have one owner, but no rule keeps them so

`RepoLayout` (hodd-repo `backend/layout.rs`) now builds every local and cache path, `Id::shard()`
owns the shard rule, and hodd uses `FileType::CONFIG_NAME`. The proposed text rule against
spelling the layout names (`"data"`, `"config"`, `"keys"`, ...) outside the layout owner is not
in place. (repo-storage)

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
