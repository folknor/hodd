# Hunt: hodd-repo data path and commands

Scope read in full: `archiver.rs`, `archiver/{file_archiver,parent,tree,tree_archiver}.rs`,
`blob.rs`, `blob/{packer,tree}.rs`, `chunker.rs`, `chunker/{fixed_size,rabin}.rs`,
`commands.rs`, `commands/{backup,config,init,key}.rs`. Followed out of scope into
`repofile/configfile.rs`, `repository.rs`, `backend/dry_run.rs`, `hodd/src/worker.rs`,
`hodd/src/commands.rs`, `hodd-source/src/roots.rs` and `crates/hodd-repo/Cargo.toml`.

Existing enforcement that applies to this crate: the upstream rustic_core lint set in
`crates/hodd-repo/Cargo.toml` (clippy pedantic/nursery, `unused_results`, `dead_code`,
`missing_docs`, `unsafe_code = forbid`). There is no `clippy.toml`, so no
`disallowed_methods` / `disallowed_types`. Several fixes below say "a `disallowed_methods`
entry": that would be the first one, and it is the cheapest enforcement this build could add.
`dead_code` does not fire on `pub` items, so it cannot see the dead public knobs in §10.

---

## 1. One value, one owner

**1.1 KB/MB are defined three times, and the chunk defaults spell their sizes a fourth way.**
`blob/packer.rs` `constants::{KB, MB}` (u32), `repofile/configfile.rs` `constants::{KB, MB}`
(u32), and `chunker/rabin.rs` `constants::KB` (usize, plus a test-only `MB`). In
`configfile.rs` itself, `DEFAULT_CHUNK_SIZE = 1024 * 1024` and its neighbours skip the `MB`
defined a few lines above. The copies agree today. Fix: one `units` module, or use
`bytesize::ByteSize` constants, which the crate already depends on. Enforce with a text
rule in `brokkr check` that bans `const KB`/`const MB` outside that module. A lint cannot
express this.

**1.2 The pack-size ceiling has two owners.** `packer::constants::MAX_SIZE = 4076 MiB`
("including headers it should not exceed 4 GB") and `configfile::constants::DEFAULT_SIZE_LIMIT
= u32::MAX`. `PackSizer::pack_size` reconciles them with `size_limit.min(MAX_SIZE)`. The
`ConfigOptions` docs state a third version ("approximately `4 GiB`"). Today the configured
default limit is effectively dead, because `MAX_SIZE` always wins. Fix: one constant in
configfile with the 4 GB reasoning, and `packsize()` returns the clamped value so
`PackSizer` has no clamp. A type could hold this: a `PackSize` newtype whose constructor
clamps.

**1.3 The Rabin window size is spelled twice, as `64` and as `6`.**
`rabin::constants::WINDOW_SIZE = 64` drives `check_rabin_params` and
`reset_and_prefill_window(&vec[len-64..])`. `chunker.rs` builds
`Rabin64::new_with_polynom(6, &poly)` with the log2 of that value, and so do both rabin
tests. If one changes without the other, the prefill slice and the hash window disagree
silently, and chunk boundaries move. That breaks dedup against every existing snapshot and
no test fails (the insta snapshot would catch it only if the test's own `6` changed too).
Fix: `const WINDOW_BITS: u32 = 6; const WINDOW_SIZE: usize = 1 << WINDOW_BITS;` and a
single `rabin::new_hasher(poly)` constructor. Enforce by making `ChunkIter::new` take the
poly and build the `Rabin64` itself, so no other site can name the window.

**1.4 The config defaults are restated in prose in `ConfigOptions` docs**
(`commands/config.rs`: "Defaults to `1 MiB`", "`512 kiB`", "`8 MiB`", "`4 MiB`", "`32
MiB`", "`32`"). These are copies of `configfile::constants`. They agree today, with one
copy-paste divergence: the doc on `set_datapack_size_limit` says "Set upper limit for
default packsize for **tree** packs". Fix: per the documentation rule, reword to "see
`ConfigFile` defaults" rather than hard-code. This cannot be enforced mechanically beyond
rustdoc intra-doc links to the constants.

**1.5 The extra-verify default is decided in two places.** `ConfigFile::extra_verify()`
defaults to `true`. `DecryptBackend::new` initialises `extra_verify: false` and relies on
`Repository` calling `set_extra_verify(config.extra_verify())` (`repository.rs:322`). Any
`DecryptBackend` built without that call silently skips verification.
`commands/config.rs::save_config` builds one with `DecryptBackend::new` for a single
uncompressed write, which is harmless there, but the default lives in two places and
disagrees. Fix: a constructor that takes the `ConfigFile` (or a required `extra_verify`
argument), so the unverified state cannot be constructed by accident. A signature enforces
this.

**1.6 Parent-lineage warning: two owners, already diverged.** `commands/backup.rs:146`
warns "the tree of parent snapshot {} could not be read; backing up without a parent" using
`SnapshotId`'s Display, which is the 8-character short form. `hodd/src/worker.rs:207-211`
re-derives the same fact (`parent.is_some() && snap.parent.is_none()`), formats its own
sentence with the full hex id and `log::warn!`s it again. One event gives two log lines
with differently formatted ids. Fix: `archive` returns the outcome (e.g. a
`ParentOutcome` in the result), the worker owns the operator text, and the library stays
silent or logs at debug. Enforceable structurally: if the outcome is in the return type,
the worker has nothing to re-derive.

**1.7 The dedup decision "is this blob already stored?" has three owners with different
staleness.** `FileArchiver::backup_reader` checks `index.has_data` (the pre-backup index).
The packer's filter stage checks `indexer.has` (packs this backup has written and indexed).
`RawPacker::has` / `BasicPacker::has` cover the pack being assembled. A pack that has been
sent to the writer but not yet indexed is visible to none of them, which is the known `TODO:
We may still save duplicate blobs` at `packer.rs:291`. The `TreeArchiver` has its own
fourth variant: `index.has_tree` plus the `LiveReadFailures` override. Fix: one "blob
admission" owner that the indexer updates at send time rather than after the write
completes, i.e. an in-flight set. Testable: a test that sends two identical blobs across a
pack boundary while the writer is slow.

## 2. Values nobody can find, change, or trust

**2.1 This scope's tunables have no single home.** Behaviour-shaping constants are each
defined where first needed:
- `packer::constants::{MAX_COUNT = 10_000, MAX_AGE = 5 min, MAX_SIZE}`.
- `Actor::new(.., 1, ..)`: a writer queue length of 1, as a literal argument.
- `bounded(0)`: the rendezvous channel into the packer.
- `rabin::constants::BUF_SIZE = 4 KiB` ("TODO: Find out optimal size").
- `RAND_POLY_MAX_TRIES`.
- `is_zero`'s 4096 block.
- `unrepaired.iter().take(5)`: the sample size in the unrepaired warning.
- pariter's default thread counts for `parallel_map_scoped` in both the archiver and each
  packer (see §11).

Nothing answers "what are the knobs of the data path". Fix: a `DataPathTuning` struct
(defaults in one place) handed to `Archiver::new`. This also gives tests the injection
point that §2.2 lacks. Enforceable only by review, plus a text rule against `const` in
`archiver/` and `blob/`.

**2.2 `MAX_AGE` and the pack clock cannot be injected, so the age flush is untested.**
`BasicPacker` uses `SystemTime::now()` / `.elapsed()`, with a `warn!` when the clock goes
backwards. No test covers the 5-minute flush, because a test would have to wait 5 minutes.
The packer tests that do exist poll with real `sleep`s and deadlines of up to 30 s
(`a_failed_pack_write_stops_the_packer`,
`dropping_a_packer_finishes_the_write_in_progress_and_skips_queued_ones`, which sleeps
1.5 s), and `archiver.rs` tests poll with a 10 s deadline. Use `Instant` (monotonic: a
wall-clock jump on a Windows server, such as an NTP step or a DST misconfiguration, then
cannot cause an early flush or a log line) and take the age limit from §2.1's tuning struct.

**2.3 Configuration validated at open is checked again at use, and a failure there is
misclassified.** `ConfigFile::validate` (at open, and in `ConfigOptions::apply`) already
runs `check_rabin_params`. `rabin::ChunkIter::new` runs it again for every file. If that
second check ever failed (a config mutated after open, or a validate path missed), the
error would come out of `FileArchiver::backup_reader` via `?` as `FileError::Source`. It
would be counted as a per-file source error and the backup would continue, failing every
file and publishing a snapshot of empty directories with `error_count = N`. A config error
must be fatal. Fix: `ChunkIter::new` takes a pre-validated `ChunkerParams` (built once by
`validate`) and is infallible. A type makes the bad state unrepresentable.

**2.4 A zero fixed chunk size depends on validation alone.** `fixed_size::ChunkIter` with
`size == 0` returns `None` at once without setting `finished`, so every file would archive
as empty content with no error. `validate` currently refuses it ("needs a chunk size above
zero"), so this is safe today, but only because one check upstream exists. The
`ChunkerParams` type from §2.3 (`NonZeroUsize`) closes it structurally.

## 3. One channel, one implementation

**3.1 Two channels for diagnostics, split arbitrarily.** Per-file source errors go through
`Progress::error` (`report_source_error`), which hodd turns into status journal entries.
Every other data-path event goes straight to the `log` crate (`warn!`), and the
journal and summary never see it:
- `parent.rs:89`: no live copy of a parent tree.
- `parent.rs:95`: ignoring a parent tree load error.
- `parent.rs:233`: "ignoring parent node {}: is no tree!".
- `parent.rs:301`: "missing blobs in index for unchanged file … re-reading".
- `archiver.rs:201`: size-scan error.
- `archiver.rs:358`: unrepaired trees.
- `packer.rs:747`: clock went backwards.

The most serious is `archiver.rs:358`: a snapshot is published whose tree references trees
that every live read failed on, with no replacement written. It is a `warn!` saying "run a
repository check". It is not in `SnapshotSummary` and not in the result, so the hodd
supervisor reports success. Fix: a structured `BackupWarnings` (or an
`unrepaired_trees` / `parent_degraded` count) in the summary or the return value, rendered
by hodd. Enforceable with a `disallowed_macros` rule for `log::warn` in `archiver/` and
`blob/`, which forces everything through `Progress`/result.

**3.2 Lines that omit the identifiers needed to act.**
- `parent.rs:89/95` names the tree id but not the directory path being walked. The id
  alone cannot tell an operator which part of the backup lost its parent.
- `parent.rs:233` names the node but not its path.
- `report_source_error` uses `err.context_value("path")`. Scan errors from the source may
  not attach `path`, so whether the entry is identified depends on the source
  implementation.
- `Packer::add`'s send failure names the blob id but not the blob type or the file.

**3.3 Levels are used inconsistently for the same class of event.** A missing parent tree
is `warn!` (`parent.rs`), a missing parent root is `warn!` in backup.rs and then `warn!`
again in the worker (§1.6), while "using parent X" is `info!`. Per-file
new/changed/unchanged lines are `debug!`, per-tree lines are `debug!`, and
entering/finishing a tree is `trace!`. That part is consistent. "missing blobs in index for
unchanged file" is emitted once per file. On a repository that lost an index file, that is
one warn line per affected file, possibly millions, which is unbounded log volume (§8).
Aggregate instead: count, plus a sample.

**3.4 Ad-hoc operator text with placeholders that are never filled.** RusticError messages
use `{path}`-style templates filled from attached context. In `file_archiver.rs:168/174`,
`prepend_guidance_line("Failed to open ReadSourceOpen at `{path}`")` names an internal type
(`ReadSourceOpen`) in operator-facing text. `ErrorKind::Internal` "Failed to unpack tree
type optional …" with `ask_report()` points a Windows admin at the rustic issue tracker.
Worth checking whether `ask_report` text still names upstream: it is upstream wording in a
hard fork.

## 4. Errors

**4.1 Panics on caller-controlled input in a public API.**
- `commands/backup.rs:163`: `&backup_paths[0]` panics on an empty slice.
  `Repository::archive` is public, and only hodd's `parse_roots` guarantees non-empty.
- `archiver.rs:226`: `path.strip_prefix(backup_path).unwrap()` with `as_path` set panics
  for any entry that is not under `backup_paths[0]`, i.e. any multi-root backup with
  `as_path`.
- `archiver.rs:236`: `.expect("file path should have a parent!")`.

Any of these panics in the worker process. Fix: `archive` takes a `NonEmpty` root list, and
`as_path` with more than one root is refused at the top of `commands::backup::archive`.
Enforced by the type, plus a test.

**4.2 `Cancel::fail` identifies "a stop, not a new error" by string matching.**
`err.to_string().contains(STOPPED)`. Any wrapping that changes the Display (a prepended
guidance line still contains it, but a future rewording, or localisation of the template,
does not) silently turns secondary stops into recorded causes, or the reverse. Fix: a
dedicated `ErrorKind::Stopped` (or a typed marker), checked with `is_kind`. A type enforces
it.

**4.3 Fallible signatures that cannot fail, with stale `# Errors` docs.** `Packer::new` is
`#[allow(clippy::unnecessary_wraps)]` and never fails. That makes `FileArchiver::new`,
`TreeArchiver::new` and `Archiver::new` `RusticResult` for nothing. Their docs list "If
sending the message to the raw packer fails" and "If converting the data length to u64
fails", and neither can happen. Other stale docs: `PackerStats::apply` "Panics if the blob
type is invalid", `PackSizer::add_size` "Panics if the size is too large", `RawPacker::new`
documents `config`/`total_size` parameters that do not exist, and `BasicPacker::take_data`
carries `save`'s docs. Dead error paths are read as live (§10). Clippy's
`unnecessary_wraps` already flags the first one; deleting the `allow` enforces it.

**4.4 Context lost.**
- `archiver.rs:253`: `parent.process(..).ok()` discards `TreeStackEmptyError` and replaces
  it with a fresh Internal error naming no directory.
- `tree_archiver.rs:224/231/258`: `.map_err(|_| Cancel::stopped())` is correct by the
  Cancel design (the cause is recorded elsewhere), but it depends on `Packer::add` having
  recorded something first. When the send fails, it does record.
- `construct_size_too_large_error` (`config.rs:310`) says "convert ByteSize to u64" when
  it converts to `u32`/`usize`, and it is `ErrorKind::Internal` for what is operator input
  (`InvalidInput`).

**4.5 `PoisonError` handling is inconsistent.** `Cancel` recovers from poison
(`unwrap_or_else(PoisonError::into_inner)`). Elsewhere `LiveReadFailures`, `indexer.read()`
/ `.write().unwrap()` (packer filter stages, `FileWriterHandle::index`, `archiver.rs:337`)
and `raw_packer.read().unwrap()` panic on poison. A panic in one pariter worker then
cascades into panics on other threads, which buries the original panic. Pick one policy.
Enforceable with a `disallowed_methods` entry on `RwLock::read`/`write` + `unwrap`, or by
wrapping the locks in a type that applies the policy.

## 5. Policy invented per call site

**5.1 Stop checks.** The "is the backup stopped" check is spelled at seven sites:
- the source iterator `from_fn`
- `try_for_each` in walk
- `stopped()` closure, four times in `run`
- `FileArchiver::process` and `backup_reader` (twice)
- `Packer::add`
- the packer `try_for_each`, plus a check after finalize
- the Actor admission point

The design is documented in `Cancel`'s doc comment, and that is good. But whether a new
stage checks it is entirely by convention. A structural alternative: stages receive work
through a `Cancel`-aware channel/iterator adaptor (`cancel.guard(iter)`), so a stage
cannot forget the check.

**5.2 Value-off-storage validation in `Parent`.** `parent.rs` handles damaged parent data
three different ways:
- A matched dir node without a subtree becomes `NotFound`, with a comment.
- A non-dir parent node where a dir is expected gets `warn!` + None.
- Missing data blobs give a per-file `warn!` + `NotFound`.

The tree archiver has a fourth way (`Matched` with a different id becomes "changed"). Each
is reasonable, but there is no single "parent node is trustworthy" predicate, and no count
of degraded matches reaches the summary (§3.1).

**5.3 Size conversions with errors per site.** `config.rs` repeats `.as_u64().try_into()
.map_err(construct_size_too_large_error)` eight times. `BasicPacker::add_raw` converts
`data.len()` usize→u64 with a `map_err` (this cannot fail on any supported target), then
converts usize→u32 again in `write_data` through a separate `PackerErrorKind`. A
`ConfigOptions` built on typed fields (`ByteSize` → a validated `PackSize`/`ChunkSize`)
removes all of them.

## 6. Ambient dependencies

- `archiver.rs:104`: `ZonedDateTime::now()` for `backup_start` (and `summary.finalize`
  uses the clock too, out of scope).
- `packer.rs:652,835`: `SystemTime::now()` for pack age (§2.2).
- `packer.rs:872`: `Timestamp::now()` for the index pack time.
- `rabin.rs:239`: `rng()` in `random_poly`.
- `init.rs:49,55`: `Id::random()`, `Key::new()`. `KeyFile::generate` reads the clock for
  `with_created`.
- `snapshotfile.rs`: `gethostname()` when no host is given (out of scope, but reached from
  this path).

None of these can be injected. As a result init cannot be golden-tested, and pack timing
cannot be tested (§2.2). Fix: a `Clock` + `Rng` pair on `Repository` (or passed into
`Archiver::new`/`init`). A `disallowed_methods` rule on `SystemTime::now`,
`Timestamp::now`, `ZonedDateTime::now` and `rand::rng` outside one module would hold it.

## 7. Shared state and locking

**7.1 `LiveReadFailures` has two writers who have never been introduced.** `Parent`
(on the walk thread, inside `map_while`) records failures. `TreeArchiver` (on the
`try_for_each` consumer) reads `contains` and, at finalize, `take`s. Correctness rests on
ordering. A failure recorded for tree X after the tree archiver already emitted X is caught
only through the `skipped` set and `repair_skipped_failures`, and this works only because
`finalize` runs after the walk has fully drained. The doc comments explain it, but the
safety is temporal, not structural. If `Parent` lookups ever moved onto parallel workers
(as `file_archiver.process` already is), `record` after `take` would be silently lost.
Fix: make `take` consume the handle (`fn into_inner(self)` after the walk joins), so a
late record is a compile error.

**7.2 `Packer` holds `RwLock<RawPacker>` across a blocking send.** In the packer
`try_for_each`, `raw_packer.write().unwrap().add_raw(..)` can call `save()`, which hashes
the whole pack and then does `writer.send(..)` into a `bounded(1)` channel. That send
blocks until the writer finishes the previous pack, which is a network write to the NAS.
The write lock is held for that whole time, so the upstream filter stage
(`raw_packer.read().unwrap().has(id)`) stalls behind a network write. There is no deadlock
(the writer never takes this lock), but every blob dedup check in the data path waits on
the NAS. Fix: take the finished pack out under the lock and send after releasing it.

**7.3 One `SharedIndexer` is shared by the data packer writer, the tree packer writer and
`Archiver::run`'s final `finalize`.** Safety rests on `run` calling `finalize` only after
both packers are joined. The comment says so ("both packers are joined"), but the type does
not enforce it. Fix: the packers return their index contributions on finalize, or the
indexer is owned and handed back. Then no shared lock is needed.

## 8. Unbounded growth

- `TreeArchiver::skipped: HashSet<TreeId>` keeps every tree id that was not written because
  the index had it. On an unchanged file server that is every directory (millions), held
  for the whole backup only to support the rare repair. Bound it: record skips only for ids
  that `LiveReadFailures` could still name, or check the failures at finalize against the
  index instead.
- `LiveReadFailures` holds the full marked-tree `Bytes` for every failure. With a
  badly damaged repository that is unbounded memory.
- Per-file `warn!` floods (§3.3).
- `backup_reader`'s `chunks: Vec<(DataId, u64)>` grows with file size (about 40 B per
  MiB, which is fine). `node.content` for a multi-TB VHDX is large but intrinsic to the
  format.
- In-flight chunk memory is roughly `chunk_max_size × (pariter workers + readahead
  buffers)` across two pipeline layers. It has no explicit bound and depends on core count
  (§11).
- `BasicPacker::has` is a linear scan over up to 10 000 blobs per call, under the lock
  from §7.2. That is O(n²) per pack. It is a perf note, not growth, and a `HashSet` beside
  `IndexPack` fixes it.

## 9. Secrets or personal data in diagnostics

- No secret reaches a log in scope. `key_file` takes the password and the `Key`, and
  neither is formatted.
- `KeyOptions::hostname` is set by hodd to `cfg.host` (`hodd/src/commands.rs:128`). It is
  written in clear into the key file (standard restic behaviour), so it is personal or host
  data stored in the repository rather than in a log.
- File paths, at debug/trace level (`tree_archiver.rs`) and in warn lines
  (`parent.rs:301`), are the user's data paths in logs. That is expected for a backup tool,
  but worth stating as policy.

## 10. Code that is no longer load-bearing

The evidence is that the only consumer is `crates/hodd`. `worker.rs:195` builds
`BackupOptions::default().no_scan(true).dry_run(job.dry_run)` and sets nothing else, and
grep finds no other construction outside tests.

- `BackupOptions::as_path`: never set. Its only effects are the panicking `strip_prefix`
  (§4.1) and `parse_dot`. Delete, together with the `as_path` parameter threaded through
  `archive`/`walk`/`run`.
- `BackupOptions::no_scan`: always `true` in production. The whole size-scan thread in
  `walk` (`src.size()`, `p.set_length`, the warn) is dead in production and only reachable
  from tests that also set `no_scan(true)`. Either delete it, or decide that hodd wants an
  ETA and turn it on.
- `ParentOptions::{skip_if_unchanged, ignore_ctime, ignore_inode}`: never set by hodd.
  `skip_if_unchanged` is exercised only by an archiver test. `ignore_*` are switches that
  have had one value (`false`) since they were added. Delete, or wire them to hodd config
  deliberately.
- `Repository::apply_config` → `commands::config::apply_config`: no caller in hodd. It
  carries a real bug: `apply_unchecked` ends with `config.extra_verify =
  self.set_extra_verify;` unconditionally, so applying any option set without
  `set_extra_verify` resets an explicit `extra_verify: false` back to `None` (= true). It
  also makes `new_config != config` true, which forces a config rewrite. It is latent only
  because nothing calls it. Note too that `init` relies on it being unconditional only
  trivially.
- `Repository::add_key` → `add_current_key_to_repo` / `add_key_to_repo`: no caller in hodd.
  `KeyOptions::{username, with_created}` are never set.
- `Tree::node_from_path` / `Repository::node_from_path` (two public wrappers at
  `repository.rs:708,746`): no caller in hodd per grep. Verify against the artifacts path
  before deleting.
- `PackerErrorKind`: one variant, used by one function, converting a usize that a `u32`
  pack could never exceed. `TreeErrorKind::PathIsNotUtf8Conform` can only come from
  `str::from_utf8(&[drive_letter])`.
- `PackSizer`'s `pub` methods, `PackerStats`'s `pub`, and the `impl_blobid!`
  `#[macro_export]` are a public surface of a crate with one consumer. `pub(crate)` would
  let `dead_code` see them. That is the mechanical enforcement for this whole section: make
  hodd-repo's API surface exactly what hodd uses, and the existing `dead_code = "warn"` lint
  starts reporting.
- `rabin::random_poly` is `pub`, and so is `chunker::rabin`. Only `init` uses it.
- `deserialize_null_default` carries a TODO about RON integration tests that do not exist
  in this fork.

## 11. Host assumptions and writes

- **Core count.** `parallel_map_scoped` with no explicit thread count runs in the
  archiver's file stage and in each of the two packers' compression stages, giving three
  pools sized by pariter's default. I could not open the pariter source to confirm it is
  `available_parallelism`, but that is its documented behaviour. On a 64-core file server
  that means three × 64 workers, each holding up to an 8 MiB chunk plus readahead buffers.
  On a 2-vCPU VM it means little parallelism. Nothing detects or caps this, and nothing
  logs the chosen count. Degradation is silent, as memory pressure or slow backups.
  Belongs in §2.1's tuning struct, logged once at start.
- **Case sensitivity.** `Parent::p_node` compares names byte-wise (`OsStr::cmp`).
  `hodd-source::parse_roots` upper-cases only the drive letter. A config change from
  `C:\Data` to `C:\data`, on a case-insensitive NTFS volume, produces a different tree path
  component. The parent then matches nothing beneath it, and every file is re-read and
  re-hashed with no message. The result is correct but silently degraded. Fix: canonicalise
  root case from the filesystem in hodd-source (a `GetFinalPathNameByHandle` spelling), or
  log "parent had no entry for root X".
- **Sort order is a cross-crate invariant with no owner.** `Parent::p_node`'s forward-only
  cursor and restic's own `check` ("nodes are not sorted") both require tree nodes in
  `OsStr` order. `Tree::add` just pushes. Sorting is assumed of the `ReadSource`, i.e. of
  hodd-source on Windows, where `OsStr` is WTF-8 and the source's ordering must match that
  byte order exactly, not NTFS collation. If they disagree, parent matching silently misses,
  and stock restic `check` flags the snapshot. Fix: `TreeArchiver` asserts (or sorts) on
  `add`, with a test against a Windows-like name set (case variants, non-BMP). This can be
  enforced by a debug assertion plus the existing interop test if it runs `restic check`.
- **UNC / verbatim prefixes in `comp_to_osstr`.** `\\server\share` maps to the tree name
  `share` and drops the server, and `\\?\GLOBALROOT\…` maps to `GLOBALROOT`. hodd-source
  rejects UNC roots today, so this is unreachable. If VSS shadow paths ever reach the
  archiver un-mapped, the snapshot tree is named after the shadow device. The safety rests
  on hodd-source's path mapping. A test in hodd-source that the archiver never sees a
  `\\?\` path would pin it.
- **Synthesised directories get Unix `mode 0o755`** (`tree.rs:104`), with no mtime, for
  `C` and every intermediate directory of a Windows snapshot. This matches restic and is
  harmless, but it is a Unix assumption written into Windows snapshots.
- **Wall clock** for pack age (§2.2): a step in the wall clock changes when packs are cut.
- **Writes.** In scope, the only writes go through the backend into the repository.
  Tests use `tempfile::tempdir()`, which is the system temp directory and so the host's
  `/tmp`, owned by the OS. That is acceptable for the crate's own tests, though the
  project-level rule against `/tmp` would argue for a cargo-owned `CARGO_TARGET_TMPDIR`.
  `insta` snapshots live in `src/**/snapshots/`, which is version-controlled and correct.
  I found no writes into build output or another tool's directory.

## Other things noticed

- `TreeArchiver::finalize` passes the parent root as `Matched(p_id)` for the root tree. A
  rebuilt root that equals it counts `dirs_unmodified`, and the code correctly falls
  through to the index check. This is good, and is documented in the comment.
- `Archiver::run` saves the snapshot even if `unrepaired` is non-empty. That is arguably
  right (the data is there), but the published snapshot is known-incomplete and nothing
  marks it. A snapshot tag or summary field would let `hodd status` and restic users see it.
- `file_archiver.rs`: when a read fails mid-file, the blobs already packed for that file
  stay in the repository and are referenced by no snapshot until prune. That is expected,
  but it is not counted anywhere.
- `Tree::serialize` maps a `serde_json` error to `ask_report` "Internal". Serialising a
  `Node` with a non-UTF-8 name goes through restic's custom encoding, out of scope, so this
  should be unreachable.
- `ConfigOptions` is `Copy` + `Deserialize` with `deny_unknown_fields`, but hodd never
  deserialises it. The serde derive is dead weight, like the options in §10.
