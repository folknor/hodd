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

## VAL-001 - The `Exit` classification is restated in three matches with wildcards

`Exit::code()` owns the numbers. `eventlog::event_for` (1000/1001/1003, `_ => 1002`),
`supervisor::finish` (`HODD_RESULT` ok/partial/timeout, `_ => "failed"`) and
`status.exit_code` (a bare `u8`) each re-derive from it. A new variant silently falls into
"failed"/1002. Design §6.3 is a third copy of the numbers. The `HODD_RESULT` values are
spelled only in `finish` and design §4. For before-snapshot hooks the value is `""`, which
is undocumented. Proposed fix: `Exit::outcome()`, from which `event()` and `hook_result()`
(an `Option`, unset before the snapshot) derive, using exhaustive matches.
**Enforce:** no `_` arms (`wildcard_enum_match_arm` on the module), plus a test that renders
the design table from `Exit`. (hodd-operator, hodd-run)

## VAL-002 - `FatalKind` ↔ `Exit` mapping written three times

`worker::fatal`, the open-error arm of `worker::execute` and the end of
`supervisor::run_worker` each carry the same `match`. **Enforce:** `impl From<FatalKind>
for Exit` and `FatalKind::from_exit`, plus a round-trip test. (hodd-run)

## VAL-005 - Hook environment variable names

`HODD_RUN_ID`, `HODD_PHASE`, `HODD_RESULT` and `HODD_MANIFEST` are literals in
`hooks.rs:81-85`, in its module doc, in design §4, and in `sql-backup.ps1:30-31`. The
cross-language copy is forced by the boundary. The unit test covers only `HODD_PHASE`.
**Enforce:** `const`s, a unix test that every variable is set, and a test that reads
`hooks/*.ps1` and checks each `$env:HODD_*` against the const list. (hodd-operator)

## VAL-006 - `register-task.ps1` restates the max-runtime default, the duration grammar and TOML parsing

Line 63 copies the `'6h'` default from `config::d_max_runtime`. `ConvertTo-Minutes`
re-implements `units::parse_duration` as a regex, and a line regex parses `[backup]`. The
copies have diverged (see the bugs document's `register-task` header entry). The `+30` min
backstop margin is known only to the script and design §6.5. Proposed fix: `check-config`
emits the effective `max-runtime` in seconds (or `--json`), and the script reads that.
**Enforce:** structural, since the script then holds no copy. (hodd-operator)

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

## VAL-012 - REST option resolution has three rules for one map

`rest::client_with` warns on and ignores an unparsable `timeout`/`http-connect-timeout`, and
warns on unknown keys. `RestBackend::new` hard-errors on a bad `retry` and parses `timeout`
a second time, silently falling back to `DEFAULT_TIMEOUT`. `LocalBackend::new` has an
entirely different key set (`post-create-command`, `post-delete-command`) and warns on
everything else, so an option meant for REST is "not supported" on local and the reverse.
The unknown-key warning prints once per client built, about 7 times per run. A bad `retry`
aborts after the journal entry is written. None of this is checked by `check-config`.
Proposed fix: typed `RestOptions`/`LocalOptions`, parsed at config load with unknown keys an
error, and passed through the `Job`. **Enforce:** type with `deny_unknown_fields`.
(hodd-run, repo-storage, hodd-operator)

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

## VAL-017 - Repository layout names and the shard rule have several owners

`FileType::dirname()` is meant to own the names, but `"data"` is spelled at
`local.rs:95,554,560`, and `"config"` at `local.rs:102,214`, `hodd/src/rest.rs:118,865` and
`hodd/src/repo.rs:43`. The `hex[0..2]` shard rule is in `cache.rs:535,549`, `local.rs:95` and
`layout.rs:200`. Its predicate exists twice (`layout.rs:76` loose, `:163` strict). Which
types are sharded is decided separately: local shards only packs, the cache lists every type
as sharded. **Enforce:** a `RepoLayout` type as the only path producer and `Id::shard()`,
plus a text rule against the literals. (repo-storage)

## VAL-022 - Cache admission is decided per call site

`FileType::is_cacheable` and `BlobType::is_cacheable` are combined differently:
`cache.rs:84,115,157` use the file type only, while `:207,396,428` use
`cacheable || tpe.is_cacheable()`. That gives three policies for one cache. Consequences:
`list_with_size` never purges cached packs, and a full read of a tree pack bypasses the
cache. The loose `bool` is ignored by most implementations (`_cacheable`). **Enforce:** one
predicate, or cacheability carried in the request type (`Pack(BlobType)`). (repo-storage)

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

## VAL-026 - Binary size units are spelled locally again

The KB/MB definitions in `packer.rs`, `configfile.rs` and `rabin.rs` were replaced with
`bytesize::{KIB, MIB}`. Those are `u64`, though, and casting them to `u32`/`usize` trips
`clippy::cast_possible_truncation`. To clear the lint, the gate fix reintroduced local
`usize` `KIB`/`MIB` constants in `repofile/configfile.rs` and in the `chunker/rabin.rs` test
module, and spelled other sizes as shifts (`4076 << 20` in `packer.rs`, `4 << 20`, `32 << 20`,
`4 << 10`). One home for binary units of the right integer types is still owed. One option is
a small crate-level `units` module with typed `const`s. **Enforce:** a text rule against local
`const KIB`/`MIB` declarations outside it. (repo-datapath)

## VAL-027 - The pack-size ceiling has two owners

`packer::MAX_SIZE = 4076 MiB` and `configfile::DEFAULT_SIZE_LIMIT = u32::MAX` are reconciled
by `size_limit.min(MAX_SIZE)`. The `ConfigOptions` doc says "approximately 4 GiB", so the
configured default is effectively dead. **Enforce:** a `PackSize` newtype that clamps.
(repo-datapath)

## VAL-029 - `ConfigOptions` docs restate the defaults in prose

The docs say "1 MiB", "512 kiB", "8 MiB" and so on. One has already diverged:
`set_datapack_size_limit` says "tree packs". Reword to point at the `ConfigFile` defaults
via intra-doc links. **Enforce:** not mechanically. (repo-datapath)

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

## VAL-032 - Chunker parameters validated at open and again per file, with a misclassified failure

`ConfigFile::validate` runs `check_rabin_params`, and `ChunkIter::new` runs it again for
every file. A failure there would surface as a per-file `FileError::Source`, and the backup
would publish a snapshot of empty directories instead of failing. `fixed_size::ChunkIter`
with `size == 0` archives empty content, and only `validate` prevents it. **Enforce:** a
pre-validated `ChunkerParams` (`NonZeroUsize`) makes `ChunkIter::new` infallible.
(repo-datapath)

## VAL-035 - Preset names: list and match kept in step by hand; `"windows-system"` has three owners

`PRESET_NAMES` and the `match` in `preset()` duplicate each other. `"windows-system"` is in
`excludes.rs`, `supervisor.rs:284` (gating FNTB) and design, so renaming the preset silently
turns off FNTB. **Enforce:** one table; a `pub const`, or fold FNTB into the preset's own
expansion with the registry read injected. (hodd-source)

## VAL-037 - Windows attribute, tag and reparse-layout constants re-declared

`reparse.rs` and `mode.rs` re-declare `FILE_ATTRIBUTE_*` (in two homes) and
`IO_REPARSE_TAG_*`. `windows.rs` re-declares `ACCESS_SYSTEM_SECURITY`. The portability
reason is real, but nothing keeps the copies in step. `IO_REPARSE_TAG_MOUNT_POINT` is
defined three times (bindings, hodd-source, a hodd-vss test literal). `REPARSE_DATA_BUFFER`
is decoded twice (`hodd-vss/src/path.rs:527` and `hodd-source/src/reparse.rs:87`), and
hodd-source already depends on hodd-vss, so no cycle forces it. **Enforce:**
`const _: () = assert!(X == windows_sys::X)` in `windows.rs` (the sweep compiles it), and one
portable reparse decoder. (hodd-source, vss-tooling)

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

## VAL-041 - HRESULTs and writer states restated next to generated tables

`error.rs::codes` hand-writes two `VSS_E_*` values, kept in step by
`codes_match_generated_table`. The `is_vss_error` range and `0x8000_4003`/`0x8000_4005`
(E_POINTER/E_FAIL, absent from `NAMES`, so they display as bare hex) are unnamed.
`WriterState::from_raw` hard-codes 0..15 against `VSS_WS_*`, with no comparing test. That
copy is forced by the portable/Windows boundary. Proposed fix: the generator emits portable
named constants and a `VSS_WS_*` table. (vss-tooling)

## VAL-043 - rustfmt settings and the lint package list restated

`vss-bindgen` passes `--edition 2024` (a copy of the workspace edition) and
`max_width=100` (rustfmt's default, matching only by coincidence). A future `rustfmt.toml`
would make `bindings_are_current` fail with no pointer to the cause. `brokkr.toml`'s
`packages` lists every member except `vss-bindgen` by hand. **Enforce:** run rustfmt with the
workspace config; use an exclude form if brokkr has one. (vss-tooling)

## VAL-046 - `HODD_FAKE_VSS*` names and resolution rule

The names are spelled in `vss.rs`, `e2e.rs` and design. That copy is forced (tests cannot
import bin constants), and a rename fails the e2e tests. Unset, empty and any unknown value
all mean "unavailable", which hides a typo. `note()` re-reads `HODD_FAKE_VSS_LOG` per event.
Proposed fix: parse once into a `FakeSpec` and refuse unknown modes. (hodd-run)

## VAL-047 - `state_name` derives status strings from `Debug`

`vss::state_name` kebab-cases `format!("{s:?}")` of `WriterState`, so a variant rename
changes `status.json`. The test covers two variants. **Enforce:** an explicit table or serde
names in hodd-vss, plus an exhaustive test. See also the `Display` entry in
`hygiene-channels.md`. (hodd-run, vss-tooling)

## VAL-048 - `privileges` and `cache_dir` protocol fields have one value

The supervisor always sends the same two privilege names and always `Some(cache_dir)`.
`Job` and `Msg` carry `serde(default)` on four fields, a compatibility path for build skew
that should be refused. The protocol has no version, and `current_exe()` can be a different
build after an in-place upgrade. Proposed fix: a version plus build id in `Job`,
`deny_unknown_fields`, and no defaults. **Enforce:** a round-trip test. (hodd-run)

## VAL-049 - Timeout budgets of the VSS finish phase have two owners

`complete()` applies `phase_timeout` twice (for `BackupComplete`, then afresh for
`GatherWriterStatus`) and ignores `timeout`. hodd bounds the same phase with
`vss-cleanup-timeout`. If that is below 2 × phase, hodd abandons a worker still inside its
budget. hodd also clamps `phase_timeout.min(timeout)` itself (`vss.rs:330`), restating a
rule `SnapshotOptions` should own. **Enforce:** private `SnapshotOptions` fields with a
validating builder, a single `Budget` constructor, and hodd's bound derived from it.
(vss-tooling)

## VAL-007 - The event source name is still spelled in the registration script

`eventlog.rs` owns the binary's event source name as `const SOURCE`. `ps/register-task.ps1`
still has its own `hodd` literals, and the install paths are still restated there (see the
`register-task.ps1` entry on max-runtime). Cross-language ownership needs a way for the script
to ask the binary, for example via `check-config` output. (hodd-operator)

## VAL-014 - `check-config` does not check that the password file is readable

Durations now load as positive `Duration`s, and blank writer selectors and empty hook commands
are refused at load. The static timeout comparisons were declined with reasons: hooks already
use the remaining budget. The remaining gap: `check-config` does not check that the password
file exists and is readable. That check belongs in `check-config` rather than in shared
loading, because `password set` must be able to create the file. (hodd-operator)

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
- The exact brokkr invocation for regenerating bindings (`brokkr run -p vss-bindgen` versus
  `brokkr run vss-bindgen`). Both spellings were omitted.
- Whether the block-mount, contention and msdb Windows tests are still planned. The docs
  describe only current coverage.
- design.md still describes `systemstate.ps1` (only `sql-backup.ps1` exists), and its
  repository-probe text references `rustic_backend` (the probe is in `crates/hodd/src/repo.rs`
  and `rest.rs`).
- The `tests/windows.rs` header mentions a SQL host fixture, but no SQL test exists.

(vss-tooling, hodd-source, wave-2 docs pass)
