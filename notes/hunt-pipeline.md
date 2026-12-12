# Hunt: archive pipeline

Scope: `crates/hodd-repo/src/` `archiver.rs`, `archiver/`, `blob.rs`, `blob/`,
`pipeline.rs`, `parallelism.rs`, `chunker.rs`, `chunker/`, `index.rs`, `index/`.
Read-only. Findings are grouped by the template's question numbers and are not ranked.

## 4. Errors

### 4.1 File errors name the directory, not the file (bug)

In the walk (`archiver.rs`, `Archiver::walk`), a non-directory entry is turned into
`(directory, node, open)` where `directory` is `path.parent()`. `TreeIterator` and
`Parent::process` pass that through, so in `FileArchiver::process` the `path` of a
`TreeType::Other` item is the containing directory. The code knows this at one site
(`p.file_size_changed(&path.join(&*node.name()), ...)`, with the comment "The tree
iterator carries the containing directory for files"), and `TreeArchiver::add_file`
joins the name too. But every error site in the same function does not:

- `"Backup traversal did not provide a reader for source file `{path}`."` with
  `attach_context("path", path.display())`
- `"Failed to open source file `{path}`"` with the same context
- `"Error while backing up `{path}`"` with the same context, wrapping every chunker
  read error

`report_source_error` then takes `err.context_value("path")` as the path it hands to
`Progress::error`. So the operator-facing per-file error for an unreadable or
locked file names its directory. On a Windows server where the usual failure is one
locked file in a directory of thousands, the line is not actionable. Same defect in
`parent.rs` (`"parent file {} has unusable content references; re-reading file"`
logs the directory).

Fix: carry the entry's full path (or name it `dir` and make the file path a method of
the item) so the wrong spelling is not available. Enforceable by type: make the
`Other` payload a struct with `dir: PathBuf` and a `fn file_path(&self)`, and have the
error helpers take only the latter. A test asserting the context of an open failure
(`MisstatedSource`-style source whose `open()` fails) would hold it.

### 4.2 `TreeStackEmptyError` exists to be thrown away

`Parent::finish_dir` returns `TreeStackEmptyError`; its only caller,
`Archiver::walk`, does `parent.process(be, index, item).ok()` and replaces it with a
freshly worded `ErrorKind::Internal` "closed a directory it had not opened". The
`TreeArchiver` has its own, third spelling of the same condition ("Tree stack is
empty.", `ask_report`). Two stacks track the same nesting (`Parent::stack`,
`TreeArchiver::stack`) and each reports its own underflow differently. Either let
`Parent::process` return the `RusticError` it means, or derive both stacks' depth
from one walker so underflow is checked once (see 7.3).

### 4.3 `pipeline::ordered_map` asserts `workers > 0`

`assert!(workers > 0)` panics the backup. Today every caller passes a `Parallelism`
value that is at least 1, so it holds by arithmetic in `for_cores`, not by type.
Enforceable by type: make the `Parallelism` fields and the `workers` parameter
`NonZeroUsize`.

### 4.4 Stale error and panic docs

Doc sections that no longer describe the code (they are read as contract):

- `FileArchiver::finalize`: "Panics: If the channel could not be dropped" - it
  returns the packer's result; no such panic.
- `TreeArchiver::finalize`: "Panics: If the channel of the tree packer is not
  dropped" - same.
- `TreeArchiver::backup_tree` / `add`: "Errors: If sending the message to the raw
  packer fails" and `// TODO: Add more errors!` - it also fails on duplicate node
  names (`sort_tree_nodes`, operator-controlled input) and serialization, and a
  packer send failure is mapped to `Cancel::stopped()`, not reported as such.
- `Archiver` field `index`: doc says "The backend to write to." (copy of `be`).
- `PackerStats`, `FileWriterHandle`, `FileWriterHandle::process`: `TODO: add
  documentation`.

Not mechanically enforceable beyond deleting the empty `# Panics` sections; clippy's
`missing_panics_doc` only checks the other direction.

### 4.5 Duplicate tree node names abort the backup

`sort_tree_nodes` returns `InvalidInput` for two nodes with equal decoded name bytes,
and `TreeArchiver::add` turns that into a fatal `cancel.fail`. The trigger is source
content (names that collide after the escape decoding `name_bytes` applies, or a
walker bug) rather than a repository or programming failure. One odd directory kills
the whole backup with no snapshot. Whether a refusal per directory (drop the later
node, count it in `error_count`, report through `Progress::error`) is owed is a
policy decision; today it is the opposite of how every other per-entry source problem
is handled in the same loop.

## 2. Values nobody can find, change or trust

### 2.1 The pipeline's tunables are scattered across five owners

`parallelism.rs` presents itself as the place that explains the memory and NAS-load
budget, then says "Trees and pack assembly have their own sizing". The full set of
knobs that decide what a backup holds in memory and when it flushes:

| Value | Where |
|---|---|
| `file_readers`, `data_compressors`, `tree_compressors`, `metadata_reads` | `parallelism.rs` |
| `MAX_BACKUP_CHUNK` (64 MiB) | `chunker.rs` |
| pack `MAX_COUNT` (10 000 blobs), `MAX_AGE` (5 min) | `blob/packer.rs` `constants` |
| `PackSizeLimit::MAX` (4076 MiB) | `blob/packer.rs`, read again by `configfile.rs` |
| pack writer queue length `1` | literal argument in `RawPacker::new` |
| the `sync_channel(0)` handoffs and readahead stages | `pipeline.rs`, `Packer::new` |
| `MAX_SKIPPED_TREE_BYTES` (64 MiB) | `archiver/tree_archiver.rs` |
| index `MAX_COUNT` (50 000 blobs), `MAX_AGE` (5 min) | `index/indexer.rs` `constants` |
| default pack and chunk sizes, grow factor | `repofile/configfile.rs` `constants` |

Nothing answers "what can this backup hold in flight". A person tuning memory on a
small Windows VM has to know all nine places. Suggest one `limits` (or
`pipeline::budget`) module that owns every constant above, with the memory equation
written once beside them; `parallelism.rs` becomes part of it. Enforceable in part: a
textlint rule forbidding `const .*: (usize|u32|Duration) =` outside that module in the
scoped paths (tests excluded), and a unit test that computes the worst-case in-flight
bytes from the module's values and asserts it against a stated ceiling, so the
equation cannot silently drift from the numbers.

### 2.2 The pack and index `MAX_AGE` are two copies of one decision

Both are `Duration::from_mins(5)` and each carries a comment explaining the other.
They are deliberately separate (one bounds unwritten blobs, one bounds unindexed
packs), but their sum is the real number an operator cares about: how much work a
crash can lose before an index lands. Defining both next to each other in the module
from 2.1, with that sum stated, keeps them in step. Same for the two unrelated
`MAX_COUNT`s, whose identical name in two `constants` modules invites confusion.

### 2.3 `Parallelism` has no injection point

`Parallelism::get()` is a process-global `OnceLock` computed from
`available_parallelism()`. Consequences:

- No test can run the archiver, the packers, or the metadata enumerations
  (`backend/decrypt.rs`, `repofile/snapshotfile.rs`) at a chosen width. Concurrency
  tests get whatever the CI host has; on a 1-2 core runner `file_readers` is 1 or 2
  and the ordered-map interleavings the archiver tests rely on barely occur.
  `verify.rs` branches on `Parallelism::get().file_readers > 1`, so its own
  assertion set depends on the host.
- No operator override. If `available_parallelism` is wrong (a container quota, a
  Windows processor group, a VM that reports more vCPUs than it gets), there is no
  knob; the only trace is one `info!` line.
- `decrypt.rs` tests assert `most <= Parallelism::get().metadata_reads`, reading the
  value under test from the global they are testing.

Fix: build a `Parallelism` once at repository open (from `for_cores` or an explicit
override in `RepositoryOptions`/hodd's config) and hand it to `Archiver::new`,
`Packer::new` and the enumerations. Enforceable structurally: delete `get()` and the
global so the only way to obtain one is to be handed it.

### 2.4 Zero-chunk length is derived from raw config, not the validated chunker

`chunk_len_zeroes(config)` reads `config.chunk_min_size()` / `config.chunk_size()`
again, while the chunker itself uses the validated `ChunkerParams` built by
`ChunkerParams::for_backup` from the same config. Two derivations of "what the
chunker will cut". They agree today because `RabinParams::new` does not normalise.
If it ever does (rounding, a floor), the zero shortcut silently stops matching and
sparse files go back to being hashed. Fix: make it a method on `ChunkerParams`.
Enforceable by signature: take `ChunkerParams`, not `&ConfigFile`.

### 2.5 `PackSizeLimit::MAX` read by two files

`configfile.rs` uses it as the default ceiling and `PackSizeLimit::new` clamps to it
again, and the config doc restates "4076 MiB" in prose. The prose is the copy that
will drift; reword to name the constant.

## 7. Shared state and locking

### 7.1 The indexer saves an index file while holding its write lock

`SharedIndexer::add` takes `RwLock::write` and `Indexer::add` calls `save()` (a full
`save_file` upload to the rest-server) inside it when the count or age trips. Both
pack writers (data and tree) call `indexer.add` after every pack write, so the
other writer blocks on the lock for the duration of an index upload, and a slow NAS
stalls both. Same in `finalize`. Fix: swap the full `IndexFile` out under the lock
and upload after releasing it. Not lint-enforceable; a test with a slow `write_new`
and a second writer could hold it.

### 7.2 `RawPacker` write lock held across a blocking channel send

The compression consumer calls `raw_packer.write().add_raw(...)`, which on a full
pack calls `save()`, which does `file_writer.send(...)` on a `sync_channel(1)` that
blocks while the writer is uploading the previous pack. During that block the
early-skip `filter` (on its own readahead thread) waits on `raw_packer.read()`. The
stall is harmless today because downstream is blocked anyway, but the safety rests on
that coincidence. Hashing the pack (`file.hash()`) is also done under the lock. Fix:
take the finished pack out under the lock, send after releasing; or drop the lock
entirely by giving the filter its own copy of the admitted-ids set.

### 7.3 Two stacks, two writers of the walk's nesting invariant

`Parent::stack` and `TreeArchiver::stack` each push on `NewTree` and pop on
`EndTree`, separated by the parallel `ordered_map`. They stay in step only because
`ordered_map` preserves order and nothing between them drops an item. `walk`'s
`filter_map` after the map does drop items: `FileError::Source` and
`FileError::Cancelled` are filtered out. Only `Other` items can produce them today
(`NewTree`/`EndTree` pass through `process` unconditionally), so the stacks agree,
but that is a property of `FileArchiver::process`'s body, not of a type. Making
`process` infallible for tree markers (split the enum before the map) would make it
structural.

### 7.4 `Indexer::finalize` does not reset

`finalize(&self)` saves but leaves `file` in place, so a second call (or a `finalize`
after an `add` that already saved and reset, then more adds) re-uploads the same
packs as a second index file under a new id. One caller today. Make it consume or
reset.

## 8. Unbounded growth

- `BasicPacker::ids` (`blob/packer.rs`): one `BlobId` per distinct new blob for the
  whole backup, never cleared by design. A first backup of a multi-terabyte volume
  means millions of entries per data packer, on top of the index already in memory.
  The doc explains why it cannot be cleared on pack handoff; it could be cleared once
  the blob's pack is indexed and visible through a shared "written this backup"
  lookup, which the indexer already has the data for.
- `TreeArchiver::skipped` (`archiver/tree_archiver.rs`): one entry per distinct
  skipped tree, documented as backup-sized on purpose. Only its retained bytes are
  capped.
- `LiveReadFailures` marked bytes: documented as uncapped, bounded by the parent's
  tree count. On a badly damaged repository that is the whole parent's metadata.
- In-flight pack memory: per packer, one pack being assembled, one queued
  (`queue_len 1`) and one being written. With grow factor 32 the target pack size
  grows with `sqrt(total repository size)`, up to `PackSizeLimit::MAX` (4076 MiB),
  so three packs of the repository's current target size per type. Bounded by
  config, but the bound is not stated next to the `parallelism.rs` budget that says
  it is the memory story.

## 3. Channel and log quality

### 3.1 Significant parent failures are `debug!` only

`Parent::set_dir` logs "could not load parent tree {id} at {path}: {err}" at
`debug!`; the summary counts it (`parent_tree_read_failures`) but the only line that
names the tree and path is invisible at default level. Likewise "using a marked copy
of parent tree", "parent directory has no subtree", and in `Archiver::run`
"unrepaired tree IDs (sample)". The `backup-write-warnings` textlint rule forbids
`warn!` in these paths and routes warnings to "the backup diagnostics", but these
sites took `debug!` as the escape instead. Either they belong on the diagnostics
channel (`Progress` or `RepositoryWarning`, as `index::read_first` uses
`read_warnings` for the very similar "recovered read" case) or they are noise. The
rule could be extended to require that `debug!` in these files not take an error
argument (`display_log()` inside `debug!`), which is the signature of a demoted
warning.

### 3.2 Unchanged/changed/new file and tree lines

`TreeArchiver::add_file`/`backup_tree` emit one `debug!` per file and directory with
hand-aligned padding ("new       file:"). For a multi-million-file volume at debug
level this is the bulk of the log. Not wrong, but the alignment is ad hoc formatting
of operator text at the site.

### 3.3 `Cancel::fail` logs secondary errors at debug

Fine as a choice; noted so it is a choice: every error after the first in a failed
backup is visible only at debug.

## 6. Ambient dependencies

- `Archiver::new` takes `started: Instant` (injected) but reads `now_utc()` and
  `Instant::now()` itself for `backup_start`/`backup_started`, and `run` reads both
  again for the end. Half-injected.
- `FileWriterHandle::process` stamps `index.time` with `now_utc()`.
- `BasicPacker` and `Indexer` read `Instant::now()` for `MAX_AGE`; the comments say
  the clock is deliberately not injected. As a result neither age flush has a test.
- `Parallelism::get()` reads host core count (2.3).

A `Clock` handed to the archiver would let summary-duration and age-flush tests exist
without sleeping five minutes. Enforceable by textlint: forbid `Instant::now` and
`now_utc()` in the scoped production paths outside the clock owner.

## 5. Policy invented per call site

- Cancellation checks: `until_cancelled`, `Stop::requested`, explicit `is_set()`
  checks in `FileArchiver::process`, `backup_reader`, `walk`'s `try_for_each`, the
  packer consumer, the writer loop, and `Archiver::run`'s `stopped()` closure. The
  protocol is documented on `Cancel`, but where to check is decided per site.
- "Send failed, so stopped" is spelled three ways: `Packer::add` records an Internal
  error unless already cancelled; `TreeArchiver` maps any `add` failure to
  `Cancel::stopped()`; `RawPacker::writer_gone` distinguishes aborted/cancelled from
  an Internal error. One helper on `Cancel` would cover all three.
- Size-hint conversion: `usize::try_from(node.meta.size).unwrap_or(usize::MAX)` in
  `backup_reader` feeds `Vec::with_capacity(size_hint.min(min_size))`; safe because of
  the `min`, but the saturation rule lives at the call site.

## 10. Code that is no longer load-bearing

- `GlobalIndex::only_full_trees` (`index.rs`): `pub`, no caller anywhere in the
  workspace (only its doc link from `only_full_trees_with_unreferenced`). The
  `collector` parameter of `new_from_collector` is always `IndexCollector::new()`.
  The "only full trees" name is upstream's (rustic had partial-index variants); there
  is no other kind here. Rename to what it does and inline the collector.
- `#[allow(missing_debug_implementations)]` on `BasicPacker`, which derives `Debug`.
- `TreeStackEmptyError` is public only to be discarded (4.2).
- The `bench-harness` `#[cfg]` arms inside `walk`, `Packer::new`, `Actor` and the
  `ordered_map` signature (an extra `yielded` parameter every caller and test must
  spell under cfg). Live, but the cost is that every pipeline change is written
  twice. A `Stage` hook trait with a no-op default would remove the cfg pairs.

## 11. Host assumptions and writes

- Core count (2.3). On a host where `available_parallelism` misreports, widths are
  wrong silently; the `info!` line is the only signal.
- `Parent` cursor ordering: `load_parent_tree` sorts parent nodes by `OsStr` order
  and `p_node` walks forward only, relying on the walker emitting siblings in the same
  order (`hodd-source` sorts by `Path`/`OsString`). On Windows `OsStr` order is WTF-8
  order, which the walker's `names.sort()` also uses, so they agree; but the contract
  is stated only in comments in two crates. If either side changes order (for
  example case-insensitive sort), every file silently becomes "new" and is reread: a
  silent degradation that only shows as backup time. A debug assertion in
  `Parent::process` that names arrive in non-decreasing order would hold it.
- No writes outside owned locations found in scope. Tests use
  `hodd_test_fixture::TestDir`.

## 1. One value, one owner (test layout)

`archiver.rs` and `archiver/tree_archiver.rs` tests both hand-build the pack path
`dir.join("data").join(&pack[..2]).join(&*pack)`, and each needs its own exception in
the `repository-layout-name-owner` textlint rule (`brokkr.toml`). A test helper on
`RepoLayout` (or `LocalBackend`) for "path of pack id" would delete both exceptions
and the shard-width knowledge from the tests.

## Other

- `archiver.rs` walk: an entry with no parent directory calls `path_cancel.fail` and
  aborts the backup. Only reachable for a non-directory root, which `hodd-source`
  cannot emit; fine as internal, but its kind is `InvalidInput`, which reads as an
  operator error.
- `PackSizer::add_size` panics on overflow in debug builds; `saturating_add` would
  match the rest of the sizer.
