# Design hunt: repo-pipeline

Scope: `crates/hodd-repo` archiver, blob/packer, chunker, index, pipeline, commands/backup,
parallelism, progress, units. Followed values out to `hodd-source` (entry order), `hodd`
worker (parent outcome, progress sink) and `backend/dry_run.rs`.

The short version: the pipeline is still rustic's shape (Archiver -> FileArchiver +
TreeArchiver, each owning a Packer that owns a thread that owns a nested pipeline that owns
an Actor thread), with hodd's correctness work (Cancel, live-read repair, admission sets,
ordered_map) bolted into every layer of it. Each addition is careful, but the shape makes
the backup's lifecycle, its stop semantics and its summary each spread over five or six
types. The right move is a rewrite of the archive core into one scoped pipeline with one
owner for each concern, not more patching.

---

## 1. One backup, four thread lifetimes and three stop mechanisms

**Shape now.** `Archiver::walk` runs a `pipeline::run` scope (source readahead, file
readers). Each `Packer::new` does `std::thread::spawn` (unscoped) and runs a second
`pipeline::run` inside it (readahead, early filter, compressors, readahead). Each
`RawPacker` spawns an `Actor`, a third unscoped thread with its own channel. Stopping is
done by: `Cancel` (backup-wide flag plus cause), `aborted: Arc<AtomicBool>` (packer dropped
without `finalize`), and channel disconnection, with `Stop` in `pipeline.rs` OR-ing the
first two. `Packer` and `Actor` each have a `Drop` that joins and conditionally resumes a
panic; `Packer::finalize` and `RawPacker::{finalize, collect_writer, writer_gone}` each
encode a slightly different "is this error mine or the stop's" decision.

**Cost.** The semantics of a stop are distributed across `Packer::new`'s closure (four
separate post-run checks), `RawPacker::writer_gone`, `Actor::new`'s admission check,
`Archiver::run`'s `stopped()` closure called after every phase, and `Archiver::archive`'s
`take_cause().unwrap_or(err)`. The `aborted` flag exists only because packers are
unscoped and must be torn down from `Drop`; it duplicates what `Cancel` plus scope exit
would give. Every new stage has to learn all three mechanisms. The README devotes two long
bullets to explaining these interactions, which is a sign the shape, not the docs, is the
problem. Testing a stop requires a whole repository (`assert_backup_stops`), because no
seam exists below `Archiver`.

**Right shape.** One `thread::scope` for the entire backup, built in one function: source
readahead -> parent match -> file readers -> tree builder, with the data and tree
blob sinks (dedupe -> compress -> pack assemble -> write+index) as further stages of the
same scope, fed by channels the file and tree stages hold. Then:
- `aborted` disappears (scope exit plus dropping senders tears everything down).
- `Packer`/`Actor` `Drop` joins disappear (scope joins; `pipeline::run` already resumes
  original panic payloads).
- `Cancel` becomes the only stop signal, and "finalize" becomes "drop the sender and let
  the stage drain", with one place deciding whether the drained result is committed.
- The tree compressor (fixed at 1 worker) need not be an `ordered_map` at all.

Reach: `archiver.rs`, `blob/packer.rs` (`Packer`, `RawPacker`, `Actor`), `pipeline.rs`,
`index/indexer.rs`. `BasicPacker` (pure assembly) survives as-is and becomes the unit-test
seam it already almost is.

## 2. `Cancel` lives in `blob/packer.rs`

`Cancel`, `Cancelled` and `Cancel::stopped` are the backup's stop/cause object, used by
`pipeline.rs`, `archiver.rs`, `file_archiver.rs`, `tree_archiver.rs`. `pipeline.rs`
imports it from `blob::packer`, so the generic stage machinery depends on the packer
module. It belongs with `pipeline.rs` (or its own `stop.rs`); `ErrorKind::Stopped` and the
`record`/`fail`/`stopped` trio are the pipeline's error protocol, not the packer's. Small
move, but it is the dependency arrow pointing the wrong way and it hides that `Cancel` is
the backbone of the whole backup.

## 3. Dedupe is decided in four places by three different structures

For a data blob: `FileArchiver::backup_reader` checks `index.has_data` (pre-backup global
index); the packer's early `filter` checks `RawPacker::has` under a `RwLock` read;
`BasicPacker::add_raw` checks `ids` again under the write lock (the real decision). For a
tree blob: `TreeArchiver::backup_tree` checks `failures`, `rewritten`, `index.has_tree`,
and manages `skipped` retention, then the packer repeats its own two checks.

The `RwLock<RawPacker>` exists only so the early filter can read `ids`, which means the
lock also wraps the writer actor and the pack being assembled. "Is this blob already
stored, by type" is one question: `global index (live) OR admitted this run`. It should
be one object per blob type (`BlobSink` / `Deduper`) that owns the `ids` set and the index
handle and answers once, before compression, with the admission atomic (a `Mutex<HashSet>`
insert-if-absent, or a single-threaded admission stage, since admission order is already
serialized). `BasicPacker` then never sees a duplicate, the `has` filter and the
`add_raw -> bool` return go away, and `RawPacker` no longer needs a lock at all.

The tree-specific rule ("index lists it but this run failed to read every live copy, so
write it anyway") is a policy over that same question and belongs in the same sink, not in
the tree archiver (see 4).

## 4. Live-read repair is smeared across Parent, Tree, TreeArchiver and the index

The "a listed tree we could not read must be rewritten" invariant is implemented by:
`Tree::parent_from_backend` + `LiveRead` (blob/tree.rs, which therefore knows about
marked packs and backup parents), `load_parent_tree` + `LiveReadFailures` (parent.rs,
shared via `Arc<Mutex>` into the tree archiver), `TreeArchiver::{failures, rewritten,
skipped, skipped_bytes, repair_skipped_failures}` with the 64 MiB retention budget, the
`unrepaired` list returned through `finalize`, and `Archiver::run` turning it into a tag
and a summary count. That is one feature implemented in five types across three modules,
and the tree archiver, whose job is "build directory trees in order", is mostly this
feature by line count.

Right shape: a single `TreeStore` (or the tree `BlobSink` from 3) that is the only thing
that reads and writes tree blobs during a backup. Parent reads go through it, so it
records failed live reads itself; tree writes go through it, so it decides
write/skip/retain and does the end-of-run repair itself; it returns the unrepaired set.
`Parent` then just walks trees, `TreeArchiver` just assembles them, and `blob/tree.rs`
goes back to being the tree format (serialize, deserialize, sort order). `LiveRead`,
`LiveReadFailures` and the `Arc<Mutex>` sharing all disappear into one owner.

## 5. The marked-pack read path is a rustic-prune remnant

`packs_to_delete`/`packs_to_recover` are a rustic index extension. Stock restic never
writes them, and hodd deliberately leaves prune to stock restic. So `MarkedTrees`,
`IndexCollector::extend_marked`, `ReadIndex::get_marked_trees`, the second `read_first`
in `parent_from_backend`, `LiveRead::Failed { marked }`, and the "marked bytes" half of
`LiveReadFailures` and `repair_skipped_failures` exist to serve a repository that a rustic
prune touched. That is outside what hodd is (one repository per server, pruned by
restic). The README (the bullet on tree blobs of marked packs) presents it as a feature;
I think the document is recording a carry-over that should be cut, along with the
`skipped_without_retained_bytes_is_written_from_marked_bytes` test. Reach: index.rs,
binarysorted.rs, blob/tree.rs, parent.rs, tree_archiver.rs. Keeping the index files'
fields for parsing (and for the unreferenced-pack cache eviction) is fine; holding their
trees in memory and reading from them is not.

## 6. `SnapshotSummary` is assembled by six hands

File and dir counters are incremented inside `TreeArchiver` (which owns the summary
through the whole walk, though file counts are not a tree concern); `PackerStats::apply`
is called on it from both `TreeArchiver::finalize` and `Archiver::run`; `error_count`
comes from an `AtomicU64` threaded through `walk`; the parent counters are read off
`Parent` fields (`tree_read_failures`, `nodes_rejected`, `pub(crate)`); `unrepaired_trees`
from the tree archiver's return; timings from `Archiver::started`/`backup_started` plus a
`started` argument passed down from `commands/backup.rs`; `backup_start` is set in
`Archiver::new` by `take()`ing the caller's summary. `snap.summary` is taken out in `new`
and put back at the end.

Right shape: a `BackupStats` value owned by the final (consumer) stage, fed by typed
events (`FileDone { parent: Matched|Changed|New, bytes }`, `DirDone {..}`, `SourceError`,
`PackWritten {..}`), converted to `SnapshotSummary` once in one function. This also gives
the per-entry error path (see 9) a single home.

## 7. "The parent baseline" is re-derived in four places, and the worker re-derives it again

`Parent::new` does I/O in its constructor and stashes `root_error` as a `pub(crate)`
field. `commands/backup.rs` then reads `loaded_root()` to compute lineage, `take()`s
`root_error` to build `ParentOutcome`, and sets `snap.parent/parents`. `Archiver::run`
compares `self.parent.loaded_root()` for `skip_identical_parent`, and
`TreeArchiver::finalize` takes it again for the root's `ParentResult`. Over the process
boundary, `hodd/src/worker.rs` has its own "parent snapshot unreadable" path before
calling archive, then a second one from `ParentOutcome::unreadable_root`, and then has to
`saturating_sub(1)` from `parent_tree_read_failures` because the root failure is counted
both in the outcome and in the summary.

Right shape: a `Baseline` enum returned by one loader:
`None | Unreadable { snapshot, error } | Loaded { snapshot_id, root: TreeId, tree }`,
built before the archive, consumed by the walk. Lineage, skip-if-identical, the root
`ParentResult` and the outcome all read the same value; the root failure is not also a
summary count. The worker's snapshot-file read could be folded in (load snapshot ->
baseline in one call) so both failure kinds come back as one enum and the worker stops
stitching two warnings and a subtraction.

## 8. Stage interfaces are anonymous tuples in a generic enum

`TreeType<T, U>` with `NewTree((PathBuf, Node, U))`/`Other((PathBuf, Node, T))`, and the
stage types `TreeType<O, OsString>` -> `ItemWithParent<O> = TreeType<(O,
ParentResult<()>), ParentResult<TreeId>>` -> `TreeItem = TreeType<(ParentResult<()>, u64),
ParentResult<TreeId>>`. Every stage destructures nested tuples; the `PathBuf` in `Other`
is the containing directory while in `NewTree` it is the directory itself (the walk in
`archiver.rs` converts, `file_archiver.rs` has a comment reminding readers of it). Invalid
states that these types admit and the code then checks at runtime:
- a file with `open: None` (Internal error with `ask_report` in `FileArchiver::process`);
- a non-file with `open: Some`;
- `ParentResult::Matched(())` for a file whose content was not copied (only `Parent`
  guarantees the pairing);
- `EndTree` with no open tree (`TreeStackEmptyError` in Parent, a second "Tree stack is
  empty" error in TreeArchiver: two stacks tracking the same nesting).

Right shape: concrete per-stage structs (`DirOpen { path, node, baseline }`, `FileEntry {
dir, node, kind }` where `kind` is `Regular { reader } | Reused { content } | Special`),
and one directory stack rather than two (Parent's frame stack and TreeArchiver's tree
stack advance in lockstep on the same events; they can be one frame type holding the
parent cursor and the tree under construction, at the cost of moving tree assembly
before the file readers, or carrying a frame id). `ReadSourceEntry.open: Option<O>`
upstream in `backend` should likewise be an enum keyed by node kind.

## 9. `Progress` doubles as the backup's diagnostic channel

Per-entry source errors (`Progress::error`) and size-changed warnings
(`Progress::file_size_changed`) are reported through the progress-bar trait, and the hodd
worker's implementation (`worker.rs`) is where those become status warnings. The trait
also carries `set_length`, `set_title`, `is_hidden`, `ProgressBars`, `ProgressType`, and
`NoProgress`/`HiddenProgress`, mostly rustic CLI furniture; hodd has no progress bar. So
the one consumer uses the "progress" type for its diagnostics and ignores the progress.
Right shape: a `BackupEvents` sink trait (source error, file changed while read, maybe
bytes processed) that the worker implements, and drop the progress-bar abstraction from
the pipeline (index loading's `set_title` is the other user; it can log). Reach:
progress.rs, archiver.rs, file_archiver.rs, index.rs, repository.rs, hodd worker.

## 10. Entry order is a three-party contract nobody checks

`hodd-source` sorts siblings by `OsString` (`names.sort()`); `Parent::p_node`'s forward
cursor requires entries in that order and `load_parent_tree` re-sorts parent trees into it;
`TreeIterator` needs path-prefix nesting order; `sort_tree_nodes` re-sorts again into
restic's decoded-name-byte order before serializing. A source that emits out of order
does not fail: parent matching silently degrades to "new file" (full re-read) for
everything after the first inversion. Right shape: the archiver either asserts the order
it depends on at the stage boundary (cheap: compare to previous sibling), or `Parent`
looks up by name in a map/binary search and stops depending on source order at all,
which also removes the re-sort in `load_parent_tree`. I would do the latter; the cursor is
an optimization that turned into a contract.

## 11. Ancestor directories are invented by the tree iterator

`TreeIterator` synthesizes a `Dir` node with `mode: 0o755` and nothing else for every
path component above a root (`C:`, `C:\Users` for root `C:\Users\x`). On Windows that
means the ancestors of every root are recorded without ACLs, attributes or times, and a
restic restore recreates them that way. Whether ancestor metadata is wanted is a source
decision (the source has the real directories through the shadow copy); the archiver
manufacturing POSIX-mode placeholders is the wrong layer. Right shape: `hodd-source` emits
real ancestor entries (it already knows the roots), and the iterator only opens/closes.
Related: `check_path_prefix` is a hodd-source invariant (shadow paths are resolved to
logical drive paths) enforced in hodd-repo, and `comp_to_osstr` still maps
`Verbatim`/`UNC`/`DeviceNS` prefixes that the guard has already rejected; those branches
are dead.

## 12. Index in-memory representation picks its shape at runtime

`EntriesVariants::{Ids, FullEntries}` is chosen per `BlobType` at construction and then
matched on every `has`/`get_ids`; `get_ids(BlobType::Data, ..)` silently returns empty.
`ReadIndex` is a trait with one real implementation (`Index`, wrapped by `GlobalIndex`,
wrapped again by `ReadGlobalIndex: Clone + Send + Sync + 'static`), and every pipeline
type is generic over `I: ReadGlobalIndex` and `BE: DecryptFullBackend` for that. Right
shape: `struct Index { trees: Vec<TreeEntry>, tree_packs: Vec<PackId>, data: Vec<BlobId>,
sizes: BlobTypeMap<u64> }` with `has_tree`, `tree_locations`, `has_data`; no `has(tpe,
..)`, no `get_ids(tpe, ..)`. Drop `ReadIndex`/`ReadGlobalIndex` generics in the pipeline
in favour of `&Index` (or `Arc<Index>`), which removes a type parameter from `Archiver`,
`FileArchiver`, `TreeArchiver`, `Parent`. `read_first`/`IndexEntry::read_data` (blob reading
with fallback and warnings) is a repository read concern living in the index module; it
belongs beside the backend read path.

## 13. Options that exist for tests

`ParentOptions` says so itself: `skip_if_unchanged`, `ignore_ctime`, `ignore_inode` are
"deliberately retained because tests exercise distinct behaviors"; the worker never sets
them. They thread through `BackupOptions` -> `backup.rs` -> `Parent::new` -> `is_parent`,
and `skip_if_unchanged` produces the snapshot-with-null-id case that callers must know
about. If hodd's policy is fixed, the options should be fixed and the tests should test
that policy; an option no product path sets is an untested product path waiting to happen
(the null-id snapshot returned as success is exactly that). `BackupOptions` then collapses
to `dry_run`, which itself is a backend wrapper (`DryRunBackend`) threaded as the `BE`
type through every packer; it could be a flag on the final write stage.

## 14. Smaller items noticed on the way

- `Archiver` stores `be`, `index`, `indexer` and also hands clones to both sub-archivers;
  `Archiver::archive` vs `run` vs `walk` is a three-function split that exists to route
  errors through `Cancel`. With 1 this becomes one function.
- `Indexer` flushes by count or 5-minute age, checked only on `add`; with `MAX_AGE` on
  both packer and indexer, a slow backup can leave written packs unindexed for up to the
  pack age plus the index age, and those packs are invisible to restic if the process
  dies (orphan packs, not corruption). Fine for the contract, worth knowing.
- `SharedIndexer` is `Arc<RwLock>` but only ever takes the write lock outside tests.
- `PackerStats::apply` adds to `data_added` from both packers and the per-type fields;
  the doubled accounting lives in a stats type in the packer module rather than in the
  summary.
- `FileArchiver::process` treats a parent-matched node of any type as having size
  `node.meta.size` and counts it into `total_bytes_processed`; a matched directory never
  reaches here, but a matched symlink or device with a nonzero size would be counted.
- `units.rs` mixes `ByteSize` (a public config/display type) with crate-internal unit
  constants; `ByteSize` is used for one debug log in the tree archiver and config options.
  Harmless, but it is the config layer's type.
- `parallelism.rs` doc documents `metadata_reads`, an index-loading concern, in the
  pipeline's parallelism module; fine, but `Parallelism::get()` being a global
  `OnceLock` read deep inside `Packer::new` and `Archiver::walk` means tests cannot vary
  worker counts per backup. Passing it in would make the stage-count tests possible
  without a process per configuration.
