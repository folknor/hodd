# Design

From the design hunt of 2026-12-13: eight scopes (repo-storage, repo-pipeline, repo-verify,
source, vss, binary-control, binary-reporting, windows-scripts), one Opus hunter each, asking
what in each scope is in the wrong shape or in the wrong place. Hunt reports are work
documents: an entry may be wrong, and the work pass judges before acting. The raw reports are
in git history as `notes/hunt-design-<scope>.md`, removed in the commit that filed this.
Findings that describe the same mechanism as an entry in `bugs-defect.md`, `bugs.md`,
`hygiene.md`, `hygiene-policy.md` or `hygiene-values.md` are recorded there as addenda;
concrete defects the hunters demonstrated are filed in `bugs-defect.md`.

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

## DES-001 - Every storage layer is a full WriteBackend, and the decorator stack does not fit

The storage hunter's headline: the storage layer still has rustic's shape, where every layer
is a "backend" implementing the whole read and write trait surface and forwarding to the one
below, with cross-cutting policy (verification, read ceilings, cache admission, replace versus
no-replace) spread over the layers and their callers as flags and sentinel values. hodd needs
something narrower: publish new content-addressed files once, read a few back with
verification, keep an optional verified cache.

Shape now. `ReadBackend` has `location`, `list_with_size`, `list`, `read_partial`,
`read_full_at_most`, `read_full_verified_at_most`, `read_full_into` and
`read_partial_checked`; `WriteBackend` adds `create`, `write_bytes`, `write_new` and
`remove`. Every layer implements all of them: the transports `LocalBackend` and the binary's
`RestBackend`; `CachedBackend`, wrapping `Arc<dyn WriteBackend>` and overriding some reads;
`DecryptBackend<C>`, wrapping `Arc<dyn WriteBackend>`, forwarding every method and adding
`DecryptReadBackend`/`DecryptWriteBackend`; `DryRunBackend<BE>`, wrapping a
`DecryptFullBackend`, forwarding again with an `if self.dry_run` in every write; a third full
forwarding impl for `Arc<dyn WriteBackend>` that exists only so generics accept the trait
object; and the test doubles `ScriptedBackend`, `PackStore` (packer), `FailingPacks`
(archiver), `Sink` (bench) and `Store` (verify), each implementing the whole surface.
`Repository` holds `be` (the cached backend after `open_raw` swaps it in) and `status.dbe`,
which holds the same `be` again, so callers can reach storage through the decrypt layer or
past it.

Cost. The verification contract depends on which layer is called: `read_full_at_most` is
unverified on Local and REST, verified on hit and fill in the cache (`read_full_cached(...,
false)` still checks the cache copy and the store copy before publishing), and forwarded on
Decrypt; `read_full_verified_at_most` is a trait default overridden by the cache. A caller has
to know the stack to know what it got. Lateral, same symptom: `CachedBackend::read_full_cached`
with `verify_store = false` verifies the store copy before publishing it to the cache, but
returns an unverified store read when the type is not cacheable, so one method gives different
guarantees by type. `read_partial_checked` takes a closure that "may run more than once" and
"must not depend on where the data came from"; only the cache needs that rule, but every
transport carries it. Adding a read flavour means editing every forwarding impl and test
double; the hodd-repo README records several rounds of this (`read_full_into`,
`read_partial_checked`, `BackendFile`). Because `DecryptBackend` is a backend, encryption sits
in the transport trait hierarchy and nothing stops `dbe.write_bytes` with plaintext.

Right shape. A narrow `Store` trait that only moves bytes, implemented by Local, REST and the
test doubles: `list(kind) -> Vec<(Id, u32)>`, `read(kind, id, range-or-whole, limit)`,
`read_into(kind, id, sink)`, `put_new(kind, id, bytes)`, plus `create` and the config singleton
(DES-002); no verification, no cache hints. One concrete struct (`Vault` or `RepoFiles`), not a
trait impl, owning the id check, read ceilings and the optional cache, exposing "read file
verified" and "read blob range checked". A concrete crypto/codec struct (key, compression
level, extra-verify) used by typed file I/O: `save_index`, `save_snapshot`, `read_snapshot`,
`stream_indexes`, `read_blob`. Dry run becomes a `Store` that discards `put_new`, chosen at
construction, not a bool checked in every method of a layer that wraps every backup, dry or
not.

Reach: large. `backend.rs`, `decrypt.rs`, `cache.rs`, `dry_run.rs`, `local.rs`, the binary's
`rest.rs`, every test double, and the call sites in `index/`, `blob/packer.rs`, the archiver
and `commands/backup.rs`. The payoff is that each policy gets exactly one owner.
(repo-storage)

## DES-002 - The repository config is forced into the id-addressed file model

Shape now. `FileType::Config` sits beside `Index`, `Key`, `Snapshot` and `Pack`, and every API
takes an `Id` for it that means nothing. `LocalBackend::list_with_size_inner` and
`RestBackend::list_with_size` return `Id::default()` as the config's id (REST also reports size
0). `Repository::config_id` turns that sentinel into a `ConfigId` and errors on "more than one
config", which no backend can produce. `init` writes the config with
`write_new(FileType::Config, &hash(&config_data), ...)`; both backends' path functions ignore
the hash. Special cases follow the sentinel: `verify_file_id` and `verify_file_id_list` exempt
`Config`; `stored_file_limit` gives it its own ceiling; `stream_all` substitutes
`MAX_STORED_CONFIG` because the REST config listing reports existence without a size;
`RepoLayout::type_dir` and `filename` special-case Local plus Config; `LocalBackend` creates no
type directory for it; `RestBackend::url` and `write_new` special-case it (`Ok(()) if tpe ==
FileType::Config`). `ConfigFile` implements `RepoFile` with a `ConfigId` through
`impl_repofile!`, but the config is never read or written through the generic path: `open`
decrypts it by hand, `init` encrypts it by hand. `LocalBackend::write_bytes` passes `replace =
tpe == FileType::Config`, the only replacing write in the repository; its only purpose was
config rewrite, which the README says was removed, so replacement is a live code path with no
caller.

Cost. Every new file operation has to remember the config exemption; a missed one is either a
false C004 or a check that silently skips. The sentinel id leaks into the binary (`repo.rs`
probes with `list(FileType::Config)`).

Right shape. The config as a singleton in the `Store` API: `config_exists() -> bool`,
`read_config(limit)`, `put_config_new(bytes)`. `FileKind` then covers only the four
id-addressed kinds, and `ConfigId`, the config's `RepoFile` impl, `config_id()`, the
`verify_file_id` exemption and the replacing local write all go. `durable`'s by-handle
`publish_file(replace = true)` stays only if something else needs it. The hodd-repo README
entry "Local content-addressed writes ... explicit config updates still support replacement"
describes a capability with no caller; the code path should go, and the sentence with it.

Reach: medium. `backend.rs`, `layout.rs`, `local.rs`, `rest.rs`, `repository.rs`, `init.rs`,
`decrypt.rs`, `configfile.rs`, the binary's `repo.rs`. (repo-storage)

## DES-003 - The write contract differs between backends and is stated nowhere as one rule

Shape now. Two write calls. `write_new` is documented as "create only if free; accept a taken
name only with identical bytes": Local does a no-replace rename plus a byte compare, REST POSTs
and reads back. `write_bytes` has no documented contract: Local implements it as `write_new`
(no-replace plus compare) except for config, REST as a plain POST with no readback, where
rest-server's refusal of an existing name surfaces as an error. The hunter did not run this;
going by `append_only_403_on_write_is_not_retried`, a 403 is a hard failure. So a pack write
retried after a lost reply succeeds on Local and, as far as the hunter can read `rest.rs`,
fails on REST. The "identical bytes are fine" rule, the important one for a client that
retries, lives in only one of the two backends' `write_bytes`. `remove` is part of
`WriteBackend` and the cache and dry-run layers implement it, but no backup-path code calls it:
hodd does not prune, so it is a rustic remnant every store has to implement.

Right shape. One publish operation, `put_new(kind, id, bytes)`, with the idempotent-identical
contract written on the trait. Each backend chooses how to honour it: a REST readback for
metadata, and for packs either a readback or a documented reliance on rest-server refusing
overwrites plus an id-verified readback on conflict. Drop `remove` from the store trait; cache
eviction is the cache's own business (DES-004).

Reach: medium. The trait, `local.rs`, `rest.rs`, the cache, the packer and indexer call sites.
(repo-storage)

The 2026-12-13 verification hunt adds: `lost_snapshot_reply_is_reconciled` rests on snapshots
going through `write_bytes`, which on REST gets 403 from the append-only server after a lost reply.
The hunter asks why snapshots skip the readback `write_new` gives every other file: with readback,
the `commit = unknown` path would not arise for the common lost-reply case. (binary-reporting)

## DES-004 - Cache policy is split across four places, and one of them is a side effect of listing

Shape now. Admission: `FileType::may_be_cached` and `BackendFile::admits_cache` in
`backend.rs`, both consulted by `CachedBackend`. Classification: `BackendFile` (with
`Pack(BlobType)` and `UnclassifiedPack`) is threaded through
`ReadBackend::read_partial_checked` and `WriteBackend::write_bytes` on every backend; only the
cache reads it, and Local and REST immediately call `.file_type()`. Eviction A:
`CachedBackend::list_with_size` calls `cache.remove_not_in_list`, so listing indexes or
snapshots deletes cache files. Eviction B: `Repository::to_indexed_ids` lists cached packs
before loading the index and removes those no index named, reaching the cache through
`OpenStatus.cache`, a second handle beside the one inside `CachedBackend`.

Cost. Nothing at a call site says `list_with_size` mutates disk. The two eviction mechanisms
have different rules (size-mismatch eviction for metadata, index-reference eviction for packs).
`OpenStatus` carries the cache only for eviction B. The transport traits carry a type
(`BackendFile`) that exists only for the cache. (The cache's documented "nothing is deleted"
guarantee, which these two eviction paths contradict, is filed as a defect in
`bugs-defect.md`.)

Right shape. The cache is a field of the concrete vault from DES-001 and owns admission,
classification and eviction. Callers reading tree blobs call `vault.read_tree_blob(...)`, so
"this is a tree pack" is in the method name, not an enum passed through transports. Eviction
is explicit: one `cache.reconcile(kind, listing)` called where the repository lists, plus the
post-index pack sweep, both in repository open and index load, where they are decided. Listing
becomes pure.

Reach: medium, and it collapses into DES-001 if that is done. (repo-storage)

## DES-005 - Repository typestate: three traits for two states, and a wrapper that earns nothing

Shape now. `Repository<S>` with `S` in `()`, `OpenStatus` and `IndexedIdsStatus`; traits
`Open`, `IndexedTree: Open` and `IndexedIds: IndexedTree`, each with one or two impls.
`IndexedIds` is an empty marker whose doc says "this is the only indexed state".
`Repository<()>` carries `opts` only so `open_raw` can build the cache, and `pb` for progress.
`new_with_progress` returns `RusticResult` but cannot fail. `RepositoryBackends` is a one-field
wrapper around `Arc<dyn WriteBackend>` whose comment says it is "retained for hodd-source
integration tests". `archive` repeats `where S: IndexedIds` on top of the impl bound.

Cost. Generic noise wherever a repository is passed. A `passed_over` field starts empty and is
patched after `open_raw`. `config_id` and `init` are reachable on any `S`, including an open
repository.

Right shape. Concrete types: `Repository::open(store, &Credentials, OpenOptions) -> OpenRepo`
and `Repository::init(store, password, InitOptions) -> OpenRepo`, then
`OpenRepo::load_index(self) -> IndexedRepo`, a struct holding an `OpenRepo` and the index. Drop
the `Open`/`IndexedTree`/`IndexedIds` traits, `Repository<()>` and `RepositoryBackends`. The
progress provider becomes an open option.

Reach: medium. `repository.rs`, `status.rs`, the binary's call sites (`repo.rs`, `worker.rs`),
hodd-source tests and the archiver tests. (repo-storage)

## DES-006 - Error codes on a string-template error are used as control flow

Shape now. Program decisions match on the `ErrorCode` attached to `RusticError`:
`listed_result` turns `FILE_ID_MISMATCH` and `FILE_UNDECODABLE` into `ListedFile::Unreadable`
and propagates everything else; `read_key_file` turns `FILE_ID_MISMATCH` and `FILE_TOO_LARGE`
into "unusable key" strings; the binary's `repo.rs` branches on `is_incorrect_password()`.
Whether a failure means "bad bytes" or "could not fetch" is therefore decided by whether some
layer remembered `.attach_error_code(...)`. `undecodable_file` re-wraps decrypt errors to add
C009, and the cache's `with_cached_failure` re-wraps errors and keeps the code only because it
appends rather than replaces. `ErrorKind` has 15 variants (`ExternalCommand` and `Other` are
rustic remnants). The `error.rs` module doc prescribes local error types for `pub(crate)`
functions and nothing in the crate follows it (the stale doc itself is also recorded with the
stale-doctrine entry in `hygiene.md`).

Right shape. At the storage layer, return a typed outcome, for example `enum FileReadError {
Fetch(RusticError), TooLarge{..}, IdMismatch{..}, Undecodable{..} }`; listing and key search
match on variants. Stable C-codes are assigned once, when converting to the user-facing error.
Rewrite or delete the module doc.

Reach: medium. `decrypt.rs`, `cache.rs`, `keyfile.rs`, the `backend.rs` helpers, plus a
mapping function. (repo-storage)

## DES-007 - Generic abstractions with a single instance in the storage layer

- `CryptoKey` has one implementor (`Key`). `DecryptBackend<C: CryptoKey>`,
  `DecryptWriteBackend::Key`, `DryRunBackend<BE: DecryptFullBackend>` and the blanket
  `DecryptFullBackend` all exist to abstract over that one key type and could be concrete.
- `RepoFile::ENCRYPTED` is `false` only for `KeyFile`, yet key files never go through
  `get_file_at_most`, `save_file` or `MetadataBudget::read` (they have their own
  `read_key_file` and `key_file`), while all three generic paths branch on `F::ENCRYPTED`. With
  the config also bespoke (DES-002), `RepoFile` really serves only `IndexFile` and
  `SnapshotFile`. Drop `ENCRYPTED` and the `KeyFile`/`ConfigFile` impls.
- `ReadWarningSink`'s `RepositoryWarning::RestRetry` names an event only the binary's REST
  backend emits: the library's enum knows about a binary transport. If the store trait is the
  binary's extension point, the binary can carry its own warning channel, or the variant can be
  generic ("transport retry").

Reach: small each; most of it falls out of DES-001. (The fourth item in the hunter's list, the
public `MasterKey` name clash, is recorded with the master-key entry in `hygiene.md`.)
(repo-storage)

## DES-008 - commands/ in hodd-repo is a CLI-shaped remnant

`commands/init.rs`, `key.rs` and `config.rs` are not commands. `init` takes `&Repository<S>`
for any `S` only to reach `repo.be` and `repo.name`. `key.rs` is one function (`key_file`) and
a one-field `KeyOptions`. Key-file creation and search (`keyfile.rs::find_key`,
`read_key_file`, `key_file`) together with init's resume logic are one concern, "the key
directory and the config singleton", and belong in one `repository/keys.rs` module beside
`open`. (The hunter's note that `KeyFile::generate` writes `created: None` and `username: None`
is recorded with the small one-offs entry in `hygiene.md`.) (repo-storage)

## DES-009 - One backup has four thread lifetimes and three stop mechanisms

The pipeline hunter's headline: the pipeline is still rustic's shape (Archiver to FileArchiver
plus TreeArchiver, each owning a Packer that owns a thread that owns a nested pipeline that
owns an Actor thread), with hodd's correctness work (Cancel, live-read repair, admission sets,
`ordered_map`) bolted into every layer. Each addition is careful, but the shape spreads the
backup's lifecycle, stop semantics and summary over five or six types. The hunter argues for a
rewrite of the archive core into one scoped pipeline with one owner per concern, not more
patching.

Shape now. `Archiver::walk` runs a `pipeline::run` scope (source readahead, file readers). Each
`Packer::new` does an unscoped `std::thread::spawn` and runs a second `pipeline::run` inside it
(readahead, early filter, compressors, readahead). Each `RawPacker` spawns an `Actor`, a third
unscoped thread with its own channel. Stopping uses `Cancel` (backup-wide flag plus cause),
`aborted: Arc<AtomicBool>` (packer dropped without `finalize`), and channel disconnection, with
`Stop` in `pipeline.rs` OR-ing the first two. `Packer` and `Actor` each have a `Drop` that joins
and conditionally resumes a panic; `Packer::finalize` and `RawPacker::finalize`,
`collect_writer` and `writer_gone` each encode a slightly different "is this error mine or the
stop's" decision. `Archiver` stores `be`, `index` and `indexer` and also hands clones to both
sub-archivers, and `Archiver::archive` versus `run` versus `walk` is a three-function split that
exists to route errors through `Cancel`.

Cost. Stop semantics are spread across `Packer::new`'s closure (four separate post-run
checks), `RawPacker::writer_gone`, `Actor::new`'s admission check, `Archiver::run`'s
`stopped()` closure called after every phase, and `Archiver::archive`'s
`take_cause().unwrap_or(err)`. The `aborted` flag exists only because packers are unscoped and
must be torn down from `Drop`; it duplicates what `Cancel` plus scope exit would give. Every new
stage has to learn all three mechanisms. The hodd-repo README spends two long bullets
explaining these interactions, which the hunter reads as the shape, not the docs, being the
problem. Testing a stop needs a whole repository (`assert_backup_stops`), because there is no
seam below `Archiver`.

Right shape. One `thread::scope` for the whole backup, built in one function: source readahead,
parent match, file readers, tree builder, with the data and tree blob sinks (dedupe, compress,
pack assemble, write plus index) as further stages of the same scope, fed by channels the file
and tree stages hold. `aborted` disappears (scope exit plus dropped senders tear everything
down); the `Packer`/`Actor` `Drop` joins disappear (the scope joins, and `pipeline::run` already
resumes original panic payloads); `Cancel` is the only stop signal, and "finalize" becomes
"drop the sender and let the stage drain", with one place deciding whether the drained result
is committed. The tree compressor (fixed at one worker) need not be an `ordered_map`. The
archive/run/walk split becomes one function.

Reach: `archiver.rs`, `blob/packer.rs` (`Packer`, `RawPacker`, `Actor`), `pipeline.rs`,
`index/indexer.rs`. `BasicPacker` (pure assembly) survives as is and becomes the unit-test seam
it already almost is. (repo-pipeline)

## DES-010 - Cancel lives in blob/packer.rs

`Cancel`, `Cancelled` and `Cancel::stopped` are the backup's stop and cause object, used by
`pipeline.rs`, `archiver.rs`, `file_archiver.rs` and `tree_archiver.rs`. `pipeline.rs` imports
it from `blob::packer`, so the generic stage machinery depends on the packer module. It belongs
with `pipeline.rs` or in its own `stop.rs`: `ErrorKind::Stopped` and the `record`/`fail`/
`stopped` trio are the pipeline's error protocol, not the packer's. A small move, but the
dependency arrow points the wrong way and hides that `Cancel` is the backbone of the whole
backup. (repo-pipeline)

## DES-011 - Dedupe is decided in four places by three different structures

For a data blob: `FileArchiver::backup_reader` checks `index.has_data` (the pre-backup global
index); the packer's early `filter` checks `RawPacker::has` under a `RwLock` read;
`BasicPacker::add_raw` checks `ids` again under the write lock (the real decision). For a tree
blob: `TreeArchiver::backup_tree` checks `failures`, `rewritten` and `index.has_tree` and
manages `skipped` retention, then the packer repeats its own two checks. The
`RwLock<RawPacker>` exists only so the early filter can read `ids`, so the lock also wraps the
writer actor and the pack being assembled.

Right shape. "Is this blob already stored, by type" is one question: global index (live) or
admitted this run. It should be one object per blob type (`BlobSink` or `Deduper`) owning the
`ids` set and the index handle, answering once before compression, with admission atomic (a
`Mutex<HashSet>` insert-if-absent, or a single-threaded admission stage, since admission order
is already serialized). `BasicPacker` then never sees a duplicate, the `has` filter and the
`add_raw -> bool` return go, and `RawPacker` needs no lock. The tree-specific rule ("the index
lists it but this run failed to read every live copy, so write it anyway") is a policy over the
same question and belongs in the same sink, not the tree archiver (DES-012). (repo-pipeline)

## DES-012 - Live-read repair is smeared across Parent, Tree, TreeArchiver and the index

The invariant "a listed tree we could not read must be rewritten" is implemented by
`Tree::parent_from_backend` plus `LiveRead` (`blob/tree.rs`, which therefore knows about marked
packs and backup parents), `load_parent_tree` plus `LiveReadFailures` (`parent.rs`, shared via
`Arc<Mutex>` into the tree archiver), `TreeArchiver::{failures, rewritten, skipped,
skipped_bytes, repair_skipped_failures}` with the 64 MiB retention budget, the `unrepaired` list
returned through `finalize`, and `Archiver::run` turning it into a tag and a summary count: one
feature in five types across three modules. The tree archiver, whose job is building directory
trees in order, is mostly this feature by line count.

Right shape. A single `TreeStore` (or the tree `BlobSink` from DES-011) that is the only thing
reading and writing tree blobs during a backup. Parent reads go through it, so it records
failed live reads itself; tree writes go through it, so it decides write, skip or retain and
does the end-of-run repair itself; it returns the unrepaired set. `Parent` then only walks
trees, `TreeArchiver` only assembles them, and `blob/tree.rs` goes back to being the tree format
(serialize, deserialize, sort order). `LiveRead`, `LiveReadFailures` and the `Arc<Mutex>`
sharing disappear into one owner. (repo-pipeline)

## DES-013 - The marked-pack read path is a rustic-prune remnant

`packs_to_delete`/`packs_to_recover` are a rustic index extension; stock restic never writes
them, and hodd leaves prune to stock restic. So `MarkedTrees`, `IndexCollector::extend_marked`,
`ReadIndex::get_marked_trees`, the second `read_first` in `parent_from_backend`,
`LiveRead::Failed { marked }`, and the "marked bytes" half of `LiveReadFailures` and
`repair_skipped_failures` exist to serve a repository a rustic prune touched, which is outside
what hodd is (one repository per server, pruned by restic). The hodd-repo README bullet on tree
blobs of marked packs presents this as a feature; the hunter reads the document as recording a
carry-over that should be cut, along with the
`skipped_without_retained_bytes_is_written_from_marked_bytes` test. Keeping the index files'
fields for parsing (and for unreferenced-pack cache eviction) is fine; holding their trees in
memory and reading from them is not. Reach: `index.rs`, `binarysorted.rs`, `blob/tree.rs`,
`parent.rs`, `tree_archiver.rs`. (repo-pipeline)

## DES-014 - SnapshotSummary is assembled by six hands

File and directory counters are incremented inside `TreeArchiver`, which owns the summary
through the whole walk although file counts are not a tree concern. `PackerStats::apply` is
called on it from both `TreeArchiver::finalize` and `Archiver::run`; it adds to `data_added`
from both packers and the per-type fields, and that doubled accounting lives in a stats type in
the packer module rather than in the summary. `error_count` comes from an `AtomicU64` threaded
through `walk`; the parent counters are read off `Parent` fields (`tree_read_failures`,
`nodes_rejected`, `pub(crate)`); `unrepaired_trees` from the tree archiver's return; timings from
`Archiver::started`/`backup_started` plus a `started` argument passed down from
`commands/backup.rs`; `backup_start` is set in `Archiver::new` by `take()`ing the caller's
summary. `snap.summary` is taken out in `new` and put back at the end.

Right shape. A `BackupStats` value owned by the final (consumer) stage, fed by typed events
(`FileDone { parent: Matched|Changed|New, bytes }`, `DirDone {..}`, `SourceError`,
`PackWritten {..}`), converted to `SnapshotSummary` once in one function. This also gives the
per-entry error path (the progress-as-diagnostics entry in `hygiene.md`) a single home.
(repo-pipeline)

## DES-015 - The parent baseline is re-derived in four places, and the worker re-derives it again

`Parent::new` does I/O in its constructor and stashes `root_error` as a `pub(crate)` field.
`commands/backup.rs` reads `loaded_root()` to compute lineage, `take()`s `root_error` to build
`ParentOutcome`, and sets `snap.parent`/`parents`. `Archiver::run` compares
`self.parent.loaded_root()` for `skip_identical_parent`, and `TreeArchiver::finalize` takes it
again for the root's `ParentResult`. Across the process boundary, `hodd/src/worker.rs` has its
own "parent snapshot unreadable" path before calling archive, then a second one from
`ParentOutcome::unreadable_root`, and then has to `saturating_sub(1)` from
`parent_tree_read_failures` because the root failure is counted both in the outcome and in the
summary.

Right shape. A `Baseline` enum returned by one loader: `None | Unreadable { snapshot, error } |
Loaded { snapshot_id, root: TreeId, tree }`, built before the archive and consumed by the walk.
Lineage, skip-if-identical, the root `ParentResult` and the outcome all read the same value; the
root failure is not also a summary count. The worker's snapshot-file read could be folded in
(load snapshot to baseline in one call), so both failure kinds come back as one enum and the
worker stops stitching two warnings and a subtraction. (repo-pipeline)

## DES-016 - Pipeline stage interfaces are anonymous tuples in a generic enum

`TreeType<T, U>` has `NewTree((PathBuf, Node, U))` and `Other((PathBuf, Node, T))`; the stage
types run `TreeType<O, OsString>` to `ItemWithParent<O> = TreeType<(O, ParentResult<()>),
ParentResult<TreeId>>` to `TreeItem = TreeType<(ParentResult<()>, u64), ParentResult<TreeId>>`.
Every stage destructures nested tuples. The `PathBuf` in `Other` is the containing directory
while in `NewTree` it is the directory itself (the walk in `archiver.rs` converts, and
`file_archiver.rs` has a comment reminding readers). States these types admit and the code
then checks at runtime: a file with `open: None` (an Internal error with `ask_report` in
`FileArchiver::process`); a non-file with `open: Some`; `ParentResult::Matched(())` for a file
whose content was not copied (only `Parent` guarantees the pairing); `EndTree` with no open
tree (`TreeStackEmptyError` in Parent and a second "Tree stack is empty" error in
TreeArchiver).

Right shape. Concrete per-stage structs (`DirOpen { path, node, baseline }`, `FileEntry { dir,
node, kind }` where `kind` is `Regular { reader } | Reused { content } | Special`).
`ReadSourceEntry.open: Option<O>` upstream in `backend` should likewise be an enum keyed by
node kind. (The hunter's companion point, that Parent's frame stack and TreeArchiver's tree
stack are two stacks tracking one nesting and should be one frame type, is recorded with the
nesting-invariant entry in `hygiene.md`.) (repo-pipeline)

## DES-017 - Ancestor directories of a root are invented by the tree iterator

`TreeIterator` synthesizes a `Dir` node with `mode: 0o755` and nothing else for every path
component above a root (`C:` and `C:\Users` for root `C:\Users\x`). On Windows the ancestors of
every root are therefore recorded without ACLs, attributes or times, and a restic restore
recreates them that way. Whether ancestor metadata is wanted is a source decision (the source
has the real directories through the shadow copy); the archiver manufacturing POSIX-mode
placeholders is the wrong layer. Right shape: hodd-source emits real ancestor entries (it
already knows the roots) and the iterator only opens and closes. Related:
`check_path_prefix` is a hodd-source invariant (shadow paths are resolved to logical drive
paths) enforced in hodd-repo, and `comp_to_osstr` still maps `Verbatim`/`UNC`/`DeviceNS`
prefixes the guard has already rejected; those branches are dead. (repo-pipeline)

## DES-018 - The index's in-memory representation picks its shape at runtime

`EntriesVariants::{Ids, FullEntries}` is chosen per `BlobType` at construction and matched on
every `has` and `get_ids`; `get_ids(BlobType::Data, ..)` silently returns empty. `ReadIndex` is
a trait with one real implementation (`Index`, wrapped by `GlobalIndex`, wrapped again by
`ReadGlobalIndex: Clone + Send + Sync + 'static`), and every pipeline type is generic over `I:
ReadGlobalIndex` and `BE: DecryptFullBackend` for that. Right shape: `struct Index { trees:
Vec<TreeEntry>, tree_packs: Vec<PackId>, data: Vec<BlobId>, sizes: BlobTypeMap<u64> }` with
`has_tree`, `tree_locations`, `has_data`, and no `has(tpe, ..)` or `get_ids(tpe, ..)`. Drop the
`ReadIndex`/`ReadGlobalIndex` generics in the pipeline in favour of `&Index` (or `Arc<Index>`),
removing a type parameter from `Archiver`, `FileArchiver`, `TreeArchiver` and `Parent`.
`read_first`/`IndexEntry::read_data` (blob reading with fallback and warnings) is a repository
read concern living in the index module and belongs beside the backend read path.
(repo-pipeline)

## DES-019 - Smaller pipeline shape items

- `SharedIndexer` is `Arc<RwLock>` but only ever takes the write lock outside tests.
- `units.rs` mixes `ByteSize` (a public config and display type) with crate-internal unit
  constants; `ByteSize` is used for one debug log in the tree archiver and in config options.
  Harmless, but it is the config layer's type.

(repo-pipeline)

## DES-020 - The pipeline fault cases are not part of brokkr check

The repo-verify hunter's headline: the scope holds three test harnesses that grew
independently and now overlap (a fault-injection verifier, a pipeline benchmark, a CLI
benchmark), each with its own synthetic source, instrumented backend, scenario enum and
instrumentation channel into production code. The right end state is one in-crate
instrumentation seam, one test backend, one fixture model, fault cases that run under `brokkr
check`, and a stock-restic oracle applied to every repository any harness produces (the oracle
half is recorded with the verifier-divergence defect in `bugs-defect.md`).

Shape now. The cases are a library module behind the `verify-pipelines` feature, driven by a
separate binary (`tools/hodd-verify`) that re-execs itself per case with a 60 s watchdog,
exposed as `brokkr run verify` (`brokkr.d/programs.toml`). `brokkr check` runs tests, not this
program, so the archive pipeline's most important concurrency properties (first-cause
preservation, no pack write after failure, no live threads after return, panic propagation)
are gated on someone remembering a separate command. It is shaped this way because the cases
need `pub(crate)` internals (`Packer`, `Indexer`, `PackSizer`, `Cancel`, `DecryptBackend`,
`TreeItem`, `GlobalIndex`), so they cannot be integration tests, and need process isolation for
the `/proc/self/task` thread-leak check and the watchdog. The answer chosen was a feature that
turns a test module into `#[doc(hidden)] pub mod verify`, plus a 97-line supervisor crate.

Cost. A third workspace member and a public-but-hidden API whose only purpose is letting a test
reach internals; feature-gated hooks in `archiver.rs` and `tree_archiver.rs`; cases that can
rot unnoticed. The tool's thread-leak check is Linux-only and bails elsewhere, so the cases do
not compile into anything useful on the platform hodd exists for.

Right shape. `#[cfg(test)]` unit tests inside hodd-repo. Process isolation from a normal test:
each case re-execs the current test binary with `--exact <name> --nocapture` and an env var
marking the child, and the parent applies the timeout. That removes the `verify-pipelines`
feature, `pub mod verify`, `tools/hodd-verify` and the `program.verify` brokkr entry, and puts
every case in the gate. A case too slow for every check can be `#[ignore]` so `brokkr test`
(which passes `--include-ignored`) still runs it. Reach: moderate; the case code moves nearly
verbatim and the supervisor loop becomes a twenty-line test helper. (repo-verify)

The 2026-12-13 verification hunt adds, from two scopes. Repo-verify: `hodd-verify` runs only
through `brokkr run verify`; neither `brokkr check` nor the Windows workflow has a step for it,
and `run_case` bails on non-Linux (`threads()`), so none of its eleven cases protects anything
continuously and its README is unverified. The cases take seconds (128 files of 16 KiB, plus 2048
for incremental), so a Linux-only test wrapper in `brokkr check` would cost very little.
Repo-pipeline: it needs Python 3.11 and procfs, is wired into neither `brokkr check`, the brokkr
test config nor CI, and nothing records a last pass. `pack-write-failure`, `final-pack-write-failure`
and `dropped-packer` re-prove what `archiver.rs::a_failed_pack_write_stops_the_backup`,
`a_failed_last_pack_write_stops_the_backup` and the packer tests already prove, so the repository
carries two harnesses for the same properties and only the weaker one runs. Either move the unique
cases (incremental, slow-head ordering, the thread-leak check, same-input-different-pack-size root
equality) into `brokkr check` as ordinary integration tests and delete the rest, or make
hodd-verify a CI step. (repo-verify, repo-pipeline)

## DES-021 - The verifier's hook mutates production state

`verify::archive_returning(&cancel)` is called by `Archiver::archive` just before it returns
and, if `Cancel` is set, calls `cancel.fail(...)` with a "verifier secondary failure" to prove
the first cause wins: a test reaching into the production object at a point chosen by
production code, under a feature flag. The production archiver has a call whose only purpose
is letting a test corrupt its state, and it tests a second failure at only one moment (after
all joins), not the realistic race of a second stage failing concurrently with the first.

Right shape. First-cause semantics belong to `Cancel` and can be unit-tested on `Cancel`
directly. The pipeline-level property ("a later stage failure does not displace the pack-write
error") is better provoked from outside through the test backend or source (fail a tree-pack
write or a second data write after the first), which needs no hook. With an observer seam (the
instrumentation entry in `hygiene.md`), an observer callback could still provoke it, but
observers that mutate should be avoided. (repo-verify)

## DES-022 - Two synthetic sources, two instrumented backends, two scenario vocabularies

Shape now. The verifier has `verify::Source` over fixture entries read from disk, a
`verify::storage::Store` wrapping `LocalBackend` with arm/disarm faults, the `Fault` enum
(SlowHead, SlowWriter, PackWrite, ...), a `Probe::wait` condvar gate with timeout, and enters
through `Repository::archive`. The pipeline bench has `bench::pipeline::Source` over a
generated xorshift template, `bench::pipeline::Sink` that counts and drops bytes with a gated
fault, the `Scenario` enum (SlowHead, SlowSink, Cancel, Steady), `edges::writer_backlogged`
polling every 250 us, and enters through `Archiver::new` directly with a hand-built
`ConfigFile` and `Key::new()`. "slow-head" and "slow-writer"/"slow-sink" are the same
experiment in both; the bench's cancel scenario and the verifier's pack-write-failure case are
the same fault.

Cost. Every pipeline change that affects gating (for instance the pack-queue depth of one,
which both harnesses depend on) must be re-reasoned in two places with two gate mechanisms.
The bench's `Archiver::new` path skips `Repository::archive`'s setup (config validation path,
index load, parent resolution through the repository), and the verifier uses
`Repository::archive` while the worker uses `archive_with_parent_outcome`: three entry points
into archiving across harnesses and production, so neither harness exercises exactly the
production call.

Right shape. One `test_support` module (cfg(test) plus whatever the bench binary needs) with a
scriptable source (entries from a fixture model or a generator, with per-file read delays and
failures), a scriptable backend wrapper (pass-through to `LocalBackend` or to a counting null
sink, with per-file-type delay, fail and panic rules), and one gate primitive built on the
observer seam. Verify cases and bench scenarios become configurations of the same parts, and
both enter through `archive_with_parent_outcome`, the call the worker makes. (The scenario
names written three times and the fixture recipe dispatched by name are recorded with the
PowerShell and tooling entry in `hygiene.md`.) (repo-verify)

## DES-023 - The verifier depends on the CLI benchmark's Python generator and forges hodd's status.json

Shape now. `verify/fixture.rs` shells out to `python3 benches/fixtures/backup-v1.py`, locating
it with `env!("CARGO_MANIFEST_DIR")` joined to `../../benches/fixtures` (a build-machine
absolute path compiled into the binary). It then re-derives node metadata from a summary
manifest (`mtime_unix`, `file_mode`, `directory_mode`, `mutation.regions`) and from the file
naming convention (`strip_prefix('f')` then parse), duplicating the generator's knowledge of
which files it edited. For the incremental case it writes `state/status.json` with
`{"snapshot_id": ...}` only because the generator's `mutate` subcommand reads hodd's
binary-level status file to confirm a seed exists (`mutate` and `summarize` read
`state/status.json` and the repository layout).

Cost. A repository-library test depends on a CLI-benchmark script, on Python 3.11 at test time,
on the hodd binary's status.json schema (explicitly not stable) and on a filename convention.
Changing `status.json` breaks the verifier through a Python script. The generator is a bench
artifact versioned with `brokkr.d` changelogs, and the verifier silently rides on it.

Right shape. The generator's contract is a full manifest, not a summary: one record per entry
(path, kind, mode, mtime, size, content hash, edited flag). Consumers load it; nobody
re-derives. For hodd-repo tests, a Rust generator in the test-support module produces the same
model in memory (no Python, no disk walk), and the bench keeps its Python script for the CLI
benchmark only. `mutate` takes the seed snapshot id (or nothing) as an argument rather than
reading `status.json`. (repo-verify)

The 2026-12-13 verification hunt adds, from two scopes. Repo-pipeline: `check_incremental` writes
a fake `state/status.json` holding the parent snapshot id before calling the generator's `mutate`;
either the generator reads hodd's status file format (a hodd-binary contract leaking into a
hodd-repo verifier) or the write is dead, and it is worth resolving. Repo-verify: both the verifier
and the benches shell out to `python3` (3.11 or later) for fixtures, a host dependency for a Rust
tool; porting `backup-v1.py` to a Rust fixture crate (the deterministic SHAKE-256 streams are
trivial) would remove Python from the verifier and let the interop test reuse the same fixtures.
(repo-pipeline, repo-verify)

## DES-024 - guidance_placeholders.rs is a workspace lint compensating for a stringly typed API

Shape now. A hodd-repo integration test tokenizes every `crates/*/src/**.rs` with a
hand-written Rust lexer, finds `RusticError::new`/`with_source`/`*_guidance_line` calls with
literal templates, and checks that each `{key}` has a matching literal `attach_context("key",
...)` on the same builder chain. It hard-codes an exemption for one test in `error.rs`. Its own
doc comment admits helper calls, computed arguments and detached attachments are not checked,
and it does not scan `tools/`.

Cost. The invalid state (a template naming a key never attached) is representable and is
caught only by a heuristic lexer that must keep pace with Rust syntax and with the builder's
method names (the allow-list of chain methods is duplicated from `error.rs`). A test in one
crate polices sibling crates' sources by walking `..`. Runtime display leaves unmatched
placeholders literal, so a miss ships silently.

Right shape. Make it unrepresentable: a `rustic_error!(kind, "template {path}", path = value,
...)` macro (or a `const fn`/proc-macro check) validating placeholders against named arguments
at compile time, as `format!` does. Guidance and context are then attached in one expression,
and the test, its tokenizer and its exemption go. If a macro is unwanted, at least move the
check into brokkr's lint stage (beside gremlins and textlint), where workspace-wide source scans
belong, and cover `tools/`. (repo-verify)

The 2026-12-13 verification hunt adds: because the test scans every `crates/*/src` (hodd,
hodd-source, hodd-vss), a hodd-vss edit can fail `brokkr check -p hodd-repo`, and `-p hodd-vss`
never runs the check. It skips `tools/*/src` (though `verify.rs` lives in hodd-repo and is
covered) and hard-codes one exemption by file path and exact template. It is sound for what its
module doc says (direct literal chains only); it belongs in a workspace-level lint or test, or in
brokkr's textlint if that can express it. (repo-verify)

## DES-025 - hodd-repo's lib.rs public surface and docs are upstream-shaped

The crate doc still describes rustic: "high-level actions ... like listing snapshots and
archiving data", and "`*Option` types ... implement `serde::Serialize` and
`serde::Deserialize`" (the README says `ConfigOptions` no longer deserializes). The doc
example's showcase is `get_all_snapshots`, while hodd's job is to write. Under features the
surface grows `pub mod bench` and `#[doc(hidden)] pub mod verify`, which are test seams, not
API. `pub use jiff` is kept "for hodd's existing callers", a backwards-compatibility reason the
project says it does not honour; the callers (`journal.rs`, `supervisor.rs`, `commands.rs`,
`cli.rs`, hodd-source) could depend on `jiff` directly at the pinned workspace version. Right
shape: rewrite the crate doc for what hodd-repo is (init, open, archive, exact snapshot read,
the listing hodd's status command uses), drop the serde claim, remove the feature-gated modules
from the public surface (DES-020 and the instrumentation and hodd-bench entries in
`hygiene.md`), and drop the `jiff` re-export for a workspace dependency. The code is fine; the
doc is stale. (repo-verify)

## DES-026 - The verifier's Reader::drop turns a missing first read into a gate timeout

`verify`'s `Reader::drop` marks `SecondRead` only if file 1 was fully read, so a regression
where file 1 is never opened shows up as a gate timeout ("second reader did not finish") rather
than a direct diagnosis. (repo-verify)

## DES-027 - The bench Sink::remove reports a misleading message

The bench `Sink::remove` returns "benchmark sink stores no payloads" through `unexpected_read`,
a misleading message for a remove. (repo-verify)

## DES-028 - The verifier refuses to run on Windows

`threads()` bails on non-Linux, so the whole verifier refuses to run on Windows, the platform
where the `#[cfg(windows)]` pipeline paths are otherwise unproven. (repo-verify)

## DES-029 - Entry policy in hodd-source is split across sys, reparse and the walker

The source hunter's overall reading: the low layers (dirinfo, le_cursor, reparse parsing,
winattrs encoding, FileId) are pure, small and tested on Linux; the structural problems sit in
the middle, where the walker's decision logic is spread over three layers driven by loose
parameter tuples, the resolver's interface does not match the two questions the walker asks,
roots and excludes are untyped values validated at several hops, and `excludes.rs` is three
modules under one name.

Shape now. What hodd does with an entry is decided in three places. `reparse::classify` turns
attributes and tag into an `EntryClass` (Windows only, called from `sys/windows.rs`).
`sys/windows.rs::stat_full` then makes recording policy: which kinds get a security descriptor
and EAs (`with_sd`), and which kinds have `PROVIDER_STATE` masked out of the recorded
attributes; `stat_basic` decides `size` is zero for non-files. `sys/mod.rs::Stat::blocked_mount`
repeats the `PROVIDER_STATE` mask and rewrites `mode` for a mount recorded as an empty
directory. `source.rs::visit_stat` maps `Kind` to `NodeType`, decides descend, cross,
emit-empty or error-for-root, and emits notes. `EntryClass` and `Kind` are nearly the same enum
translated one to one in `stat_basic` (`Kind` also carries the link target). The rule "this
restores as a plain object, so strip provider state" exists twice, in two files, applied at two
times (stat versus mount fallback).

Cost. Changing how an unread or filter-backed entry is recorded means finding all three places.
The Unix build never runs the `stat_full` half, so the Linux tests of `visit_stat` (which
hand-construct `Stat` with a doctored `kind`) never see the recording policy. A new kind (say a
future placeholder class) needs edits in reparse, sys, sys/mod and source.

Right shape. The OS layer returns a raw observation: attributes, tag, link buffer, recall hint,
ids, times, SD and EA results. One portable function, `plan(observation, origin) -> Plan`, owns
classification and recording: `Plan::{Descend, Cross, Emit { node_type, attrs_to_record,
with_sd, open }, Unread { as_dir, why }, Fail }`. `EntryClass` and `Kind` collapse into it,
`blocked_mount` disappears into the same function, and `visit_stat` becomes a small interpreter
of `Plan`. Everything but the syscalls becomes Linux-testable, including the SD/EA and attribute
masking that today is unproven until run on Windows. Reach: `reparse.rs`, `sys/mod.rs`,
`sys/windows.rs`, `source.rs`; nothing outside the crate. (source)

The 2026-12-13 verification hunt adds: `sys::Kind::{FilterFile, OpaqueDir, MountPoint}`,
`Stat::blocked_mount`, `resolve_mount`, `ShadowWalk::mount`, `WinMeta::notes` and
`Notes::windows_metadata` are all `#[cfg(any(windows, test))]`. The `source.rs` unit tests
`mount_points_use_the_mapping_and_keep_their_original_paths`, `recall_vetoes_crossing_a_mount` and
`unread_entries_keep_their_kind` take a real Unix `stat` of a plain directory or symlink, overwrite
`st.kind` with a hand-built `Kind::MountPoint`, `OpaqueDir` or `FilterFile`, and call `visit_stat`
directly. They claim that mount points use the mapping, that recall vetoes crossing and that unread
entries keep their kind, but prove only that the `match` in `visit_stat` dispatches given those
kinds; nothing produces them from a real filesystem in any test. The `classify()` to `Kind`
mapping and the mode and size choices in `sys/windows.rs::stat_basic` are untested anywhere
(`reparse::classify` is tested alone, the glue turning `EntryClass` into `Kind` and `ModeKind`
and choosing `size` is not). `blocked_mount()` rewrites `kind` and `mode` and strips
`PROVIDER_STATE` from `file_attributes`, but the `Blocked { at_entry: true }` case asserts only
`node_type == Dir`, and on Unix `win.attrs.file_attributes` is `None`, so the strip and the mode
rewrite are never observed. The filter tag check on open (`sys/windows.rs::check_file` and
`content`) is all that gives `FilterFile` its safety, and the Unix `open` ignores `_filter`, so the
`FilterFile` test proves the file is opened, not that the tag is checked. The unit tests and the
integration test also exercise two different `Kind` enums, since the Linux `lib` built for
`tests/walk.rs` has no such variants. The hunter's structural fix: replace the cfg variant trick
with a `sys` backend trait (stat_at, open_at, read_dir, open_dir) plus a scripted in-memory "NTFS"
backend returning raw `FILE_BASIC_INFO`-style attributes, reparse tags, reparse buffers and EA
buffers, so the real `stat_basic`, `stat_full`, `classify` and masking code runs on Linux and only
the thin syscall layer stays Windows-only. The portable logic trapped in `sys/windows.rs` today
(the classify-to-Kind mapping, the `PROVIDER_STATE` mask in `stat_full`, the `with_sd` kind list,
the High/Low/None SD fallback in `open_meta`, the `SdPolicy` one-shot report, the EA buffer-growth
loop) has no test and is logic, not syscalls. The `source.rs` module doc describes handle-relative
traversal, verified mount crossings and a replaced mount folder read from its parent volume, all
Windows behaviour whose only evidence is the Linux simulation; the hunter thinks the code is
probably right and the tests do not show it. (source)

## DES-030 - is_root and At encode an entry's origin as loose, partly invalid tuples

Shape now. The walker threads `(original, read, at: Option<(&Dir, &Entry)>, is_root: bool)`
through `visit`, `visit_stat`, `file` and `dir`, and `list` takes `at: Option<(&Dir, &OsStr)>`
plus `expect: Option<FileId>` plus `is_root`. `None` for `at` means either a root or a crossed
mount target, and `is_root` disambiguates. `list` matches `(Some(at), Some(expect))` and sends
every other combination to the path open, so the representable state `(Some(parent), None)`
silently opens a child by path, exactly what the handle-relative design exists to avoid.
Nothing produces it today, and nothing prevents it. The root exemption ("explicit roots are
exempt from child rules", "an unread root is an error") is re-implemented at six sites: glob
exclusion, `if-present`, `larger-than`, `OpaqueDir`, `MetadataOnly` and `Blocked`, each building
its own `RusticError`, three of them the same "root `{path}` is not read" message.

Right shape. One enum, `Origin::{Root, Child { parent: &Dir, entry: &Entry }, MountTarget}`,
from which the open method and the strictness both follow, and one `fn unread(origin, why) ->
Outcome` that becomes an error for `Root` and a note otherwise. `list` takes `Origin` plus a
non-optional `FileId`, except for the synthesised volume root, which gets its own constructor.
Reach: `source.rs` only. (source)

## DES-031 - The resolver answers a general question the walker never asks, and its answer is re-derived by the consumer

Both the source and the VSS hunter report this, from the two ends of the contract.

Shape now (source). `Resolver::resolve(&Path) -> Resolved` maps any original path, but the
walker asks exactly two things: where to read a root, and whether to cross a mount point. For
the second, the answer is post-processed by `resolve::resolve_mount`, which compares the
mapped path with the read path ("unchanged means no mapping") and consults `Resolved::Blocked {
at_entry }`. `at_entry` exists only so a block on an ancestor does not apply to a mount below
it. `PrefixResolver::block` documents that a block on an ordinary directory "has no effect
there", so the interface promises more than the walker honours. `Resolved::Outside` is a bug
signal every caller must handle.

Shape now (vss). `ShadowMap::resolve` returns `Resolution::Blocked { mount, reason }`. The only
consumer, `hodd-source/src/resolve.rs`, needs to know whether the block sits at the queried
path or at an ancestor, and reconstructs that by counting backslash-separated names in both
strings (`depth(&mount) == depth(&wide)`), with a special case skipping the `?` of a verbatim
prefix. It also renders `reason` with `{reason:?}` into a `String`, discarding the enum.
Separately, `win_path::ResolvedPath`/`resolve_path` is a second, `PathBuf`-flavoured copy of
`Resolution` that only `tests/windows.rs` uses, and hodd-source's `Resolved` is a third shape
of the same answer.

Cost. The crossing rule is reconstructed from string equality and depth arithmetic in two
crates: the map knows exactly how many components it consumed at the edge (it computes
`consumed` and `rel_len`) but forgets it, and the walker re-derives it from spelling, fragile in
the way the comment admits (it depends on `mount` differing from the query only in drive-letter
case, and on the verbatim `?` rule). The fake resolvers in tests and the production `ShadowMap`
can disagree about what `at_entry` means with nothing failing. Three types for one answer, one
test-only. The stringly `reason` means status and journal can never branch on why something was
blocked.

Right shape. The source hunter: two methods matching the two questions, `root(&Path) ->
RootRead` (`Read(p) | Blocked(reason)`) and `mount(original: &Path, read_here: &Path) ->
Crossing` (`Stay | Cross(p) | Blocked(reason)`); the topology owner (`ShadowMap` in hodd-vss)
answers `mount` directly from its mount-edge table, where the "is there an edge at exactly this
folder" fact lives; `at_entry`, `depth` and `resolve_mount` go; `Outside` becomes an error from
`root` only. Reach: `resolve.rs`, `source.rs`, hodd-vss `path` (`ShadowMap` gains an edge
lookup), `worker.rs` `AnyResolver`. The VSS hunter: at minimum `Resolution::Blocked { mount,
reason, at_entry: bool }` (or a depth) computed inside `resolve`, delete
`ResolvedPath`/`resolve_path` (the test can convert), and have hodd-source's `Resolved::Blocked`
carry `BlockReason` (behind a source-owned enum if hodd-source should not name a VSS type);
better, invert ownership: define the resolver result type in hodd-source (it is the walker's
contract: read here, do not descend, outside) and have `ShadowMap` produce it directly, so there
is one type. Reach: `path.rs` resolve, `resolve.rs`, `tests/windows.rs`.

(The source hunter's related point, that `ResolverSpec::Prefix` puts a test fake into the
production worker protocol, is recorded with the test-seams entry in `hygiene.md`.)
(source, vss)

## DES-032 - Exclude rules: one file holds three concerns, and the rule set is assembled in several places

Both the source and the binary-control hunter report this, from the module and from the
supervisor.

Shape now (source). `excludes.rs` is 1400 lines: a hand-written glob parser and Thompson NFA
with a last-byte index; the serde wire and config model `ExcludeRules` (user fields mixed with
supervisor-resolved `system_globs` and `host_paths`); the preset catalogue with host-path
expansion; `ValidatedExcludes` for the protocol; and `if_present` and `larger_than`, which are
not globs but ride in `ExcludeSet` and are enforced by the walker (`source.rs` implements the
size rule, `ExcludeSet::excluded_by_marker` the marker rule). The compile lifecycle spans
processes: `config.rs` compiles with empty `host_paths` (so host-dependent presets validate as
nothing); `supervisor.rs` clones the rules, fills host paths and compiles again, and for
FilesNotToBackup compiles the whole set once and then each glob singly on failure; the worker
deserialises and compiles a third time. The `ExcludeSet` inside `ValidatedExcludes` built at
config time is never used for matching.

Shape now (binary-control). The job's excludes come from `supervisor::excludes` plus
`add_files_not_to_backup` (registry read, expansion, compile-each-glob fallback),
`platform::exclude_host_paths`, `platform::files_not_to_backup`, `hodd_source::fntb` and
`supervisor::lost_host_patterns`, which is `pub` only so `commands::check_config` can call it.
check-config rebuilds part of the pipeline itself and leaves out FilesNotToBackup, while its
comment says the report "matches the real run".

Cost. User config and host-derived state share one struct with `deny_unknown_fields` and serde
defaults, so the type does not say which fields a user may set; the split is held by
`config.rs` constructing it field by field. Validation at config time cannot see the globs that
will run. The engine is the riskiest code in the file (it reproduces historical globset
byte-class quirks) and is hard to review next to preset lists. There are two implementations of
"which rules does a backup on this host use", and the operator's check tool shows a different
set from what the backup applies. The per-glob fallback is policy that belongs to the fntb
converter.

Right shape. The source hunter: three modules, `glob` (parser and matcher, no hodd knowledge),
`presets` (catalogue and host expansion, plus `fntb`, which is the same kind of thing), and the
rule model split into `UserExcludes` (config) and `ResolvedExcludes { user, host_paths,
system_globs }` built once in the supervisor and sent to the worker; `fntb::to_globs` returns
validated globs (it already has the compiler at hand), so the supervisor's compile-all-then-each
loop disappears; rename `fntb` to `files_not_to_backup`, since it is a public module and the
abbreviation is opaque. Reach: `excludes.rs`, `fntb.rs`, `config.rs`, `supervisor.rs`,
`protocol.rs`, `commands.rs`, `report.rs`. The binary-control hunter: one `fn
host_excludes(cfg_rules, host: &HostInputs) -> (ValidatedExcludes, Vec<String>)` (the second
element being warnings) that both commands call, possibly living in hodd-source with host inputs
(registry values, host paths) passed in; fold the compile-each-glob fallback into
`fntb::to_globs`; check-config should read FilesNotToBackup too, since the registry read has no
side effects. (source, binary-control)

## DES-033 - cfg-shaped types in hodd-source

`Kind` has variants gated `cfg(any(windows, test))` and `cfg(not(windows))`; `WinMeta::notes` is
gated; the `mode` constants are gated per OS; `Stat::blocked_mount` is gated. The type therefore
differs between the Linux test build, the Linux release build and the Windows build, and the
`windows-msvc` clippy sweep sees a third variant of the match in `visit_stat`. Making the
portable enums unconditional (the OS layer simply never produces some variants) removes most of
the `cfg` sprinkle and the `allow(dead_code)` attributes, and lets one set of tests cover every
arm. Falls out of DES-029. (source)

## DES-034 - Unix sys is path-based, so the walk tests prove a different traversal

`sys/unix.rs`'s `Dir` is a path and every `*_at` is a `join`. The Windows contract the walker is
designed around (children opened relative to a validated handle, no path re-lookup) is never
exercised on the platform where the walk is tested; the Unix side only checks ids after the
fact. A real `openat`/`fstatat`/`O_NOFOLLOW` implementation (rustix) would make Linux runs as
swap-safe as Windows is meant to be and let the identity tests mean the same thing on both.
Reach: `sys/unix.rs` only. (source)

## DES-035 - The Windows path grammar lives in the VSS crate

Both the source and the VSS hunter report this.

Shape now. `hodd_vss::path` holds the path grammar (`parse`, `ParsedPath`, `PathError`,
`has_drive_prefix`, `is_drive_absolute`, `verbatim_disk_path`), the reparse-buffer decoder
(`parse_reparse_link`, `IO_REPARSE_TAG_*`) and the `ShadowMap`; `types.rs` holds
`filetime_to_system_time`. hodd-source imports these for reasons unrelated to VSS: `fntb.rs` and
`excludes.rs` use the drive-prefix helpers, `reparse.rs` decodes every reparse point the walker
meets with `parse_reparse_link`, `sys/windows.rs` converts every file time with
`filetime_to_system_time` and verbatim-prefixes every open with `verbatim_disk_path`, and
`roots.rs` validates config roots with `parse`. `config.rs` and the excludes reach the same
grammar through hodd-source. `hodd-repo/src/durable.rs` carries a comment admitting it lacks
the long-path prefix helper because "the path-prefix helpers live in `hodd_vss::path`, which
this crate does not depend on", a known long-path limitation that exists only because the
helper is in the wrong crate.

Cost. The walker's notion of a valid Windows path and of reading a reparse buffer is owned by
the snapshot requester. On Windows, hodd-source pulls `windows-core` and the generated COM
bindings to get a UTF-16 drive-letter check. Anyone changing the grammar for the walker (it is
used for walker paths, not only roots: `parse`'s doc says "source root or walker path") edits
the VSS crate, and the VSS crate's root grammar (`VolumeGuid` refused "in v1", `GlobalRoot`
refused) is silently also the walker's and the exclude compiler's grammar. hodd-repo cannot
share it at all. The source hunter adds that the dependency of the source walker on the VSS
requester is incidental, not semantic, and that the reparse buffer parser is split between
`hodd_vss::path` and `reparse.rs`.

Right shape. A small portable crate (`hodd-winpath`) with no Windows dependencies:
`ParsedPath`/`parse`/`PathError`, verbatim prefixing, drive-prefix predicates, reparse buffer
decoding (in one place), FILETIME conversion, the ASCII-case helpers, `split_volume_path`.
hodd-vss, hodd-source and hodd-repo all depend on it; hodd-vss keeps the requester, planning,
writer policy and the `ShadowMap`, and hodd-source depends on hodd-vss only for the `ShadowMap`
type (DES-031 asks whether even that should stay). Reach: mechanical moves across three crates,
import churn, no behaviour change; `durable.rs` gets its long-path fix for free. (The spelling
of the grammar in several places is the path-grammar entry in `hygiene.md`; the long-path
durability defect is in `bugs.md`.) (source, vss)

## DES-036 - restic's Windows node encoding sits in the source, not the repository crate

`winattrs.rs` encodes restic's `generic_attributes` (key names, Go JSON shapes, base64 SD) and
builds `ExtendedAttribute`s. That is repository format, the central contract, and hodd-repo
already owns `Node`; today the source produces raw JSON blobs and hodd-repo treats them as
opaque. A typed `WindowsAttributes` on hodd-repo's `Node`, serialised there, puts the format next
to the rest of the node format and its snapshot tests; the source fills typed fields. The restic
fixture test (`tests/restic_windows_node.rs`) would move with it. (source)

The 2026-12-13 verification hunt adds: the byte-for-byte round trip in `restic_windows_node.rs`
tests hodd-repo's `Node` serde, not hodd-source, and is the only reason hodd-source has a
`serde`/`base64` dev surface there; it belongs in hodd-repo. The fixture's provenance (hand-built,
not written by restic) is filed as a verification finding. (source)

## DES-037 - The recorded device id under VSS may differ per snapshot

`node()` records `device_id: st.id.volume`. Under VSS this is the shadow volume's serial as seen
through the handle. If that differs per snapshot and hodd-repo's parent matching or stock
restic's change detection consults `device_id`, unchanged files would look changed on every
run. The hunter asks to confirm which serial the shadow handle reports and whether any
comparison uses it. (source)

## DES-038 - A child name's single-component rule is checked twice

`ShadowWalk::next` validates that each enumerated name is a single component, and
`open_relative` checks for a backslash again; one place (the `Entry` constructor in sys) would
do. (source)

## DES-039 - Root identity is discovered three times, in two crates, with three algorithms

Shape now. `hodd-source/src/roots.rs` parses config roots with `hodd_vss::path::parse`, corrects
casing (`canonical_spelling`) and detects aliases by file-id chains (`check_aliases`).
`SnapshotSet::for_paths` takes `&[impl AsRef<Path>]`, re-encodes to UTF-16 and runs `parse`
again on the worker thread, after the caller already parsed. `win/volume.rs::discover` opens
each root no-follow, rejects reparse roots and remote drives, and derives (volume GUID, rel) from
`GetFinalPathNameByHandleW`. `ShadowMap::resolve` parses every walker query again and re-selects
the root by longest matching original on every call.

Cost. Each layer has its own idea of the root: hodd-source's alias detection uses file ids,
hodd-vss's uses handle-derived volume paths, the map uses textual originals; they agree only by
convention. A root hodd-source canonicalised to one spelling and hodd-vss discovered under
another produces a map whose `original` components do not match what the walker queries, and
the symptom is `Resolution::Outside` ("treated as a bug") at run time. The reparse-root and
remote-drive checks live only in the VSS path, so `vss = "off"` and `preferred` fallback runs
never perform them (the link-root defect in `bugs-defect.md` is one consequence).

Right shape. One root-discovery step, run once in the supervisor before the VSS mode is
decided, producing a `DiscoveredRoot { original: ParsedPath, volume, rel, file_id }` list. The
alias check, the reparse and remote checks, and the VSS planner all consume it;
`SnapshotSet::for_paths` takes `&[DiscoveredRoot]` (or the planner's `SourceRoot`) instead of
raw paths. The discovery code is Win32, not COM, so it belongs with the path crate of DES-035 or
in hodd-source, not in the requester. Caveat to keep: hodd-vss re-discovers inside the worker
after COM setup, immediately before planning, which narrows the window for a namespace change;
a single discovery plus the existing post-snapshot edge verification (`verify_edges`) and the
root-at-mount check in `resolve` keeps that safety. If this is not taken, `for_paths` should at
least take `&[ParsedPath]` so the two crates cannot disagree on grammar. (vss)

## DES-040 - The VSS requester sequence is not testable off Windows, though everything around it is

Planning (the `Topology` trait), retry and writer verdicts are portable and tested.
`requester::steps` (InitializeForBackup, inventory, plan, StartSnapshotSet, AddToSnapshotSet,
Prepare arming abort, status check, DoSnapshotSet arming deletion, status check, properties,
edge verification) and `worker::complete` call COM directly. The parts with the most failure
paths (which cleanup is armed at which step, what a timed-out Prepare leaves, whether a
writer-verdict failure after DoSnapshotSet deletes the set) are exactly those with no tests that
run. `tests/windows.rs` has one fault hook (`fail_after_prepare`), compiled behind a feature into
the production crate.

Right shape. A narrow trait over the requester calls hodd makes (about a dozen methods,
returning `HResult` and `WaitOutcome`), implemented for `IVssBackupComponents` in `win/`, with
`steps`, `complete`, `teardown` and `delete_set` moved into portable code generic over it. A
scripted fake then replaces the `fault-injection` feature entirely and covers every arming point
on Linux. `com::wait`'s outcome classification is pure over three HRESULTs and can move with it.
Reach: most of `win/requester.rs`, `win/worker.rs`, `win/com.rs`; `fault.rs` deleted. The
session-state typestate this enables is the VSS session entry in `hygiene.md`. (vss)

The 2026-12-13 verification hunt adds: `failure_after_prepare_aborts` cannot see the failure it is
named for. The fault fires after `PrepareForBackup` and before `DoSnapshotSet`
(`win/requester.rs`), when `session.creation == NotAttempted`, so no shadow copy exists and
`teardown` never calls `delete_set`. The test asserts only that the error kind is the injected one
and that `err.cleanup.is_empty()` (AbortBackup returned success); it does not prove abort reached
the writers and cannot detect a leaked shadow, since none can exist. Never exercised on Windows:
failure after `DoSnapshotSet` (`Creation::Succeeded`: a Snapshot-phase writer verdict,
`verify_edges`, `GetSnapshotProperties`, `BadTimestamp`, the `FinishCreate` budget), where
`delete_set` runs inside `attempt` teardown; unresolved creation after a timeout; and the retry
loop's real teardown-then-retry, which needs a retryable injected error. The one hook covers the
cheapest branch. If fault injection stays, it should fail at each step boundary (after Prepare,
after DoSnapshotSet, after properties) and inject `VSS_E_SNAPSHOT_SET_IN_PROGRESS` so the real
retry path runs, each test asserting absence of the snapshot ids through VSS, not through
`fs::metadata`. (vss)

## DES-041 - VSS writer verdicts are computed, then partially recomputed and stamped back on

`decide` returns `Verdict { fatal, warnings }` of `WriterFinding`. The requester applies it twice
through `apply_status` and once inline for `Phase::Inventory` (a duplicate of `apply_status`
with `NotCollected`). After both phases it calls `warned_instances` to collect GUIDs from the
warnings and mutates each `WriterStatus.consistency_unverified`; both a public
`Verdict::warned_instances` and a crate `warned_instances` exist. `WriterStatus` therefore has a
field that is false when gathered and only becomes meaningful after a later pass. hodd then
filters `set.writers()` through `phase_is_creation`, although `writers()` only ever holds Prepare
and Snapshot statuses (inventory yields none, Complete comes back separately), so the filter is a
no-op. `raw_state` duplicates what `WriterState::Other(i32)` already carries. The fact "this
writer's data may be inconsistent" is known inside `decide` and reconstructed by GUID lookup
outside it, and `decide` and `Verdict` are public API nothing outside the crate calls.

Right shape. `decide` returns annotated statuses (status plus its finding, if any) along with the
fatal list; `consistency_unverified` is set where the decision is made, or dropped from
`WriterStatus` and derived by status.json from the finding. Make `decide`/`Verdict`
crate-private; drop `raw_state`, `phase_is_creation` and the inline Inventory branch. Reach:
`writer.rs`, `requester.rs`, hodd's `vss.rs`. (vss)

## DES-042 - The ShadowMap wire form is unreadable

Every `ShadowMap` component is serialized as a JSON array of `u16`. It is lossless and validated
on deserialize, but makes the job file and `vss-test` output unreadable. A WTF-8 or
escaped-string encoding of each component would be equally lossless. (vss)

## DES-043 - edge_spellings is a second traversal twinned with resolve

`edge_spellings` re-implements `resolve`'s root selection and prefix walk to recover the operator
spelling of a mount for one warning message, a second traversal that must stay in lockstep with
`resolve` (its own comment says so). Recording the operator spelling on the edge during planning
(the planner walks from roots and knows it) removes the twin. (vss)

## DES-044 - Retry bookkeeping rides on every hodd-vss Error

`Error` carries `attempts`, `prior_failures` and `retry_skipped_for_budget` on every error,
including errors that never went through the retry loop (cleanup errors, worker lost). A
`CreateError { last: Error, history: RetryHistory }` returned only from `for_paths` would keep
retry bookkeeping out of the general error type. (vss)

## DES-045 - The VSS walker contract is specified only in a rustdoc header

README.md says almost nothing about VSS behaviour (only the `vss = "required"` config line); the
crate-level doc in `hodd-vss/src/lib.rs` is the real specification of the walker contract. That
contract binds hodd-source, so it belongs in `reference/` (or the crate README), not only in a
rustdoc header. The code is right and the documents are missing. (vss)

## DES-046 - The supervisor's Run is a 30-field bag of phase state that admits invalid states

The binary-control hunter's headline: `supervisor.rs` is one 2000-line `Run` struct that grew one
phase at a time, each phase leaving its state as loose `Option`s and flags, and the struct
carries the journal's semantics, the exclude assembly, the worker transport and the run verdict
together. The hunter argues for a rewrite of the supervisor into typed phases, with a few modules
(worker session, lineage, history, process) taking over the jobs it does now.

Shape now. `struct Run` holds every fact any phase produces: `roots` (empty until `main` fills
it, per the comment "Filled in by `main`"), `host: Option`, `commit`, `quality: Option`,
`snapshot_id: Option`, `parent_id`, `result: Option<WorkerResult>`, `artifacts`, `hooks`, `vss`,
`vss_set: Option<Box<dyn ShadowSet>>`, `vss_release: Option`, `writers`, `writer_findings`,
`worker`, `entries`, `repositories: Vec<String>`, `history_clean`, `journal_intact`,
`listed_runs`, `diagnostics`. Every method reads and writes whatever it needs.

Cost. Invalid combinations are representable and kept out only by convention: `commit ==
Committed` with `snapshot_id == None`, `quality` set while `commit == Not`, `vss == Used` with no
`vss_set` and no `vss_release`, `result` present while `commit` disagrees with
`result.snapshot_id`; `drain` patches the last case by hand ("a lost `committed` line does not
hide the commit"). `repositories: Vec<String>` stands for "none, one, or a conflict", and the job
is built with `repository_id: self.repositories.concat()`, correct only because `check_binding`
ran first; if that order breaks, concatenated ids go to the worker. `roots` is a placeholder until
`main` runs, so a refused run publishes status with empty roots, and `select_parent`/
`root_strings` depend on call order. The `backup_inner` doc comment accepts that "no step is
unit-testable" as the rationale for reading ambient state directly; that follows from this shape
and is not a law of the problem.

Right shape. A pipeline of phase functions with typed handoffs, each consuming the previous
phase's output: `Admission { lock, run_id, clocks }` (lock, window check, task-limit check);
`History { binding: Binding, entries, intact }` with `enum Binding { Unbound { clean: bool },
Bound(RepoId), Conflicted(Vec<RepoId>) }`; `Preflight { repo_id: RepoId, master_key, listing:
Option<Listing>, parent: Option<SnapshotId> }`; `Prepared { roots: ValidatedRoots, excludes,
artifacts }`; a snapshot guard (VSS set plus its release policy) owned by one value with a `Drop`
story, replacing the four fields `vss_set`, `vss_release`, `vss` and `writers`; then
`WorkerTranscript` (DES-048), `Verdict` (DES-047) and `Publication`. `Run` shrinks to the
diagnostics accumulator plus what is truly cross-cutting. Every decision function (`settle`,
`release_action`, binding, parent selection) is already pure; with typed inputs the wiring is
too, and the clock, VSS provider, spawner and interrupt source can be passed as a small `Env`
struct, which also removes the environment-variable test fakes (the test-seams entry in
`hygiene.md`). Reach: `supervisor.rs` rewritten, plus journal and status signatures.
(binary-control)

## DES-047 - One run's outcome is spread over several overlapping types, and status admits invalid combinations

Both the binary-control and the binary-reporting hunter report this.

Shape now (binary-control). One run's ending is described by `status::Commit` (Committed, Not,
Unknown), `journal::State` (Started, Committed, Not, Unknown), `Quality` (separate, an
`Option`), `Exit` (ten variants), `exit::Outcome` (Complete, Partial, Failed, Timeout, used only
for `HODD_RESULT`), `supervisor::Ending` and `Settled { commit, ending, partial }`. `publish`
maps `Commit` to `State` by a manual `match`. The "complete or partial" rule is written twice:
in `run_worker` (`error_count > 0 || unrepaired > 0`, plus artifact checks) and in `reconcile`
(`error_count == 0 && unrepaired_trees == 0 && !tags.contains(UNREPAIRED_TREES_TAG)`), and they
differ, since reconcile also checks the tag; dry-run has a third version. A snapshot with the tag
but zero `unrepaired_trees` in its summary would be Complete live and Partial on reconcile;
whether that can happen depends on the archiver, and one function would remove the question.

Shape now (binary-reporting). `journal::Quality` is defined in the journal but is mainly a status
field (`Status.quality: Option<journal::Quality>`). `Status` is a flat bag: `exit_code: u8`,
`commit: Commit`, `quality: Option<Quality>`, `snapshot_id: Option<String>`, `parent_id:
Option<String>`, `vss: Vss`, `vss_release: Option<VssRelease>`, `writers`, `writer_findings`,
`cleanup`. Nothing ties them together; representable are `commit: Not` with a `snapshot_id`,
`commit: Committed` with none, `quality: Some(..)` with no commit, `vss: Off` with a
`vss_release` or writers, and `exit_code: 0` with `commit: Unknown`. `Entry` has the same
problem: `is_good()` needs both `state == Committed` and `quality == Complete`, and
`LastSuccess.snapshot_id` is an `Option`, so a "last success" without a snapshot can exist.
`Status::new` takes six positional arguments, three of them `String` (the tests pass `"a"` and
`"b"` for timestamps), and every other field is assigned one by one in `publish_status`.

Cost. A new ending (for example "committed but VSS left") needs edits across all these types,
and drift between the two quality rules is already visible. The supervisor alone keeps the
status fields consistent, through mutable fields (`self.commit`, `self.snapshot_id`,
`self.quality`) that several message handlers update independently (`Committed` with an id is
set in two places around worker-message handling). Every consumer re-derives what counts as a
good run: `Entry::is_good`, `compact`'s `newest_good`, `publish_status`'s `last_success`.
`run_id`, `started`, `finished` and `time` are `String`, so `status --max-age` re-parses
`last_success.time` at read time and can fail with a parse error (exit 1 through `anyhow`) on a
file hodd wrote itself.

Right shape. One outcome type, owned by neither status nor journal (a small `outcome.rs`):
`enum Commit { Committed { snapshot: SnapshotId, quality: Quality }, Not, Unknown }`, plus an
`Ending`. `Exit`, the journal `Entry`, `Status`'s commit, quality and snapshot id, and
`HODD_RESULT` are all projections of it, written once. Quality-from-summary is one function on
the snapshot summary, used by the live path and reconciliation. The journal's `State` becomes
`Started | Settled(Commit)`. `Status` embeds `Commit` and drops its separate `snapshot_id` and
`quality`. VSS becomes `enum Vss { Off, Fallback{..}, Used { release, writers, findings } }`, so
the release state exists only when a set did. Times are `jiff::Timestamp` (serde supports it) and
ids `RunId`/`Id`. `LastSuccess` carries a required snapshot id. Serde shapes can stay close to
today's (tagged enums flatten fine); no compatibility is owed. The reporting hunter calls it a
medium-sized rewrite that removes a class of bugs instead of guarding against them. Reach:
`exit.rs`, `status.rs`, `journal.rs`, the supervisor's state fields and
`publish`/`publish_status`, `report::status`, and the e2e assertions on `status.json`. (The
`Exit::Interrupted` to `Outcome::Failed` mapping, which the two hunts read differently, is
recorded with the exit-code entry in `hygiene.md`.) (binary-control, binary-reporting)

## DES-048 - run_worker mixes transport, supervision and verdict, and the transcript is scattered

`run_worker` (about 260 lines) encodes the job, spawns, starts a handoff thread for stdin and a
reader thread for stdout, runs the supervision loop, runs a second join and drain loop, then
interprets the result. What the worker said is stored partly in locals (`started`, `fatal`,
`exit_status`, `stop`, `report_complete`) and partly on `self` (`commit`, `snapshot_id`,
`result`, `diagnostics`), because `drain` writes into `Run` directly; `settle` then gets a
`WorkerOutcome` rebuilt from both. The protocol's central rule ("`not` needs a complete
transcript without `started`") is spread over the reader, `drain`, the join loop and `settle`;
the transport cannot be tested without a `Run`; `drain` taking `&mut started, &mut fatal` out
parameters shows the seam is in the wrong place.

Right shape. A `worker_session` module: `fn run(job, limits, env) -> WorkerTranscript { started,
committed: Option<SnapshotId>, result, fatal, warnings, complete: bool, exit:
Option<ExitStatus>, stop: Option<Stop>, gone: Result<ChildGone, Unconfirmed> }`. Warnings
collect into the transcript (or a sink passed in) and do not mutate `Run`. `settle(&transcript)`
stays pure. `read_worker_output` and the protocol constants (`FRAME_MAX`, `QUEUE`) move there,
beside `protocol.rs`. (binary-control)

## DES-049 - The worker protocol carries rendered English, duplicated facts and misplaced helpers

- Presentation in the worker. `WorkerResult.warnings: Vec<String>` and `Msg::Warning` carry
  text the worker already rendered (`render_notes`, `render_warning`, the parent-tree
  messages), which the supervisor adds to diagnostics. Walk notes are structured in hodd-source
  (`WalkNoteGroup`, `WalkNoteKind`) and lose that structure at the process boundary, so status
  cannot count or classify them, and wording changes happen in the wrong process. Send
  structured notes and render them in one place, in the supervisor or diagnostics.
- `Summary` copies `SnapshotSummary` by hand. `build_result` copies the fields one by one, and
  the same struct is also the status.json schema, so adding a counter means three edits. Either
  serialize the repository's summary type (or a projection defined next to it), or make the
  `From` impl the only place listing the fields.
- Duplicated commit signal. `Result.snapshot_id` repeats `Committed`, and `drain` reconciles the
  two. Keep `Committed` as the commit signal and drop the field from `Result`, or make the result
  the authority and stop sending `Committed`; not both.
- Stringly ids. `Job.repository_id: String`, `Job.parent: Option<String>`, the `snapshot_id`
  strings, and `run_id: String` everywhere, although `hodd_repo::RunId` exists. The worker
  parses `parent` and treats a parse failure as fatal, and the repository-id check compares hex
  strings. Use `RepoId`/`SnapshotId`/`RunId` on the wire.
- `protocol::tags` is in the wrong module. `HODD_TAG`, `run_tag` and `run_id_of` define snapshot
  lineage, not the supervisor-worker wire; `config.rs` imports them from `protocol` to validate
  user tags. They belong in a lineage module (DES-050).

(The hunter's two further bullets, the double version gate and the compatibility leftovers, are
recorded with the version-string and wire-type entries in `hygiene.md`.) (binary-control)

## DES-050 - Lineage and run-history semantics live in the supervisor, not the journal

Both the binary-control and the binary-reporting hunter report this.

Shape now (binary-control). `check_binding`, `reconcile`, `select_parent`, `root_strings`, the
`attributable` rule, `last_success` and `unresolved_runs` in `publish_status`, and the
journal-compaction gate are all methods on `Run`, which carries `entries`, `repositories`,
`history_clean`, `journal_intact` and `listed_runs` for them. The journal module offers
primitives (`append`, `latest`, `bind`, `confirm_binding`, `compact`); the supervisor holds the
rules for what they mean.

Shape now (binary-reporting). `journal.rs` returns raw material, `JournalRead { entries,
warnings, omitted_warnings, lines, repositories }`, and `supervisor::publish_status` applies the
policy: whether the history is attributable (`repositories.len() == 1`, or a clean unbound
journal), clearing the entries if not, finding the newest good entry for `last_success`,
filtering unresolved runs minus the current one, choosing `repository_id`. `Journal::compact`
re-derives "newest good" and part of the attribution rule on its own ("an unbound journal with
an unreadable line is left as it is"). The supervisor holds a copy of the entries
(`self.entries`) and patches the current run's entry in place after appending it (`publish`), so
the journal file and the in-memory list are two sources of truth during a run.

Cost. The journal's invariants (one binding, fail closed on damaged history, attribution,
reconciliation by run tag) cannot be stated or tested in one place or without a supervisor; they
depend on the supervisor's call order and on four booleans kept in step by hand
(`journal_intact` is cleared in four places). The attribution rule is the journal's invariant
(its module doc defines it) but is enforced partly in `compact` and partly in the supervisor, and
the two can drift: compact keeps an unbound damaged journal for one reason, status refuses to
attribute it for a slightly different one. `history_clean` and `repositories` travel as separate
supervisor fields.

Right shape. The binary-control hunter: a `History` value owned by the journal module (or a
`lineage` module over it) exposing `bind_or_check(repo_id) -> Result<Bound, Refusal>`,
`reconcile(&listing) -> Vec<Entry>`, `parent_for(host, roots, &listing) -> Option<SnapshotId>`,
`record(verdict)` and `summary() -> (last_success, unresolved)`, with `intact` and the binding
internal and the run-tag helpers moved there. The binary-reporting hunter: the journal owns a
`History` built from one read, `enum Attribution { Bound(RepoId), Unbound, Unattributable }` and
`struct History { attribution: Attribution, runs: Vec<Entry> }`, with `last_success()`,
`unresolved(except: RunId)` and `compaction_plan(listed, current)`; `append` updates the
`History` it returns or holds, so the supervisor never patches a copy; `bind` and
`confirm_binding` become transitions on `Attribution`; `JournalRead`'s diagnostics (warnings and
the omitted count) stay as they are. Reach: `journal.rs` and the supervisor's history fields
(`entries`, `repositories`, `history_clean`, `listed_runs`) and the code around
`check_binding`; contained.

Related dependency direction (binary-control): `config.rs` imports `protocol::tags`,
`status::is_reserved_name` and `hooks::HookCommand`. The first should come from lineage; the
last is fine but shows the validated `Hook` type belongs with hooks. (binary-control,
binary-reporting)

## DES-051 - platform.rs is a catch-all, and the process layer reads interrupt state globally

`platform.rs` (about 2100 lines) holds child containment (`ContainedChild`, job objects, process
groups), the wake primitives, `ProcessWait`, the whole interrupt state machine and console
handler, DPAPI and private-file ACL code for passwords, the event log writer, privilege
enabling, the FilesNotToBackup registry read, host paths and the machine host name.
`interrupt.rs` is a 22-line `pub use` of `platform::interrupt_*`; `password.rs` calls
`platform::protect`/`unprotect`/`write_private`. Unrelated Windows surfaces share one file and
one `#![allow(unsafe_code)]`, and the interrupt module documents behaviour it does not contain.
The process layer depends on interrupt policy: `ContainedChild::supervise_with_output` calls
`interrupt_requested()` and `terminate_and_reap` clamps to `interrupt_close_deadline()`, so the
cancellation source is global and implicit, hooks and the worker cannot be supervised under
different cancellation rules, and this is part of why nothing here can be unit tested.

Right shape. Split by subject: `process` (containment, wake, wait; it takes a `&dyn Cancel` or
close-deadline provider as a parameter), `interrupt` (the real state machine; only the OS
registration is cfg'd), `password` with its own `os` submodule (DPAPI, ACL'd write), `eventlog`
with its own writer, and `host` (host name, privileges, FNTB, host paths), each with its own
narrowly scoped `unsafe` allowance. Also unify the spawn API: `hooks.rs` branches on cfg between
`platform::spawn_hook(&cmd, &stdout, &log)` on Windows and `platform::spawn_contained(&mut cmd,
HOOK_REAP_TIMEOUT)` elsewhere, with different signatures, and `spawn_worker` hides the same split
internally; one `spawn_contained(cmd, stdio)` should cover both. (The interrupt re-export and the
two supervise functions are also in the platform-code entry in `hygiene.md`.) (binary-control)

## DES-052 - Machine-readable facts are exposed through check-config mode flags, and the rest is scraped

Both the binary-control and the windows-scripts hunter report this.

Shape now. `--task-time-limit` and `--event-source` are booleans with `conflicts_with`/
`requires`, mapped by hand to `enum Report`, each printing one bare value. Both modes run the
full check (config load, host lookup, the root alias check against the filesystem, a password
file read, an exclude compile) to print a pure function of `max_runtime` or a constant event
source name (`eventlog::SOURCE = "hodd"`). Scripts need more facts than the flags give:
`server-smoke.ps1` regex-scrapes the status file path out of the human `check-config` report
(`^status\s+(.+)$`) and regex-parses the TOML itself for roots and repository URL (the
smoke-profile entry in `hygiene.md`). `task_time_limit_minutes` belongs to scheduling but lives in
`supervisor.rs`.

Cost. Flags that emulate subcommands, invalid flag combinations rejected by hand, and every new
script need adds a flag and a `Report` variant. `register-task.ps1` depends on the host being
fully provisioned before it can register, so task registration fails for reasons unrelated to
the task. The human report's layout (`CONFIG_LABEL_WIDTH` alignment) is an unacknowledged
machine interface: change the label and the smoke script silently stops collecting production
status. Because `--event-source` loads and fully validates the config, in `server-smoke.ps1`'s
diagnostics `finally` block a broken config also loses the event export, exactly when the events
matter.

Right shape. The binary-control hunter: hidden subcommands (`hodd task-time-limit`, `hodd
event-source`) or one `--print <what>` value enum, each doing only the work its answer needs;
move `task_time_limit_minutes` and the admission check into a small scheduling module shared by
both ends of that round trip. The windows-scripts hunter: one `check-config --json` emitting the
validated, resolved facts in one document (host, roots in on-disk casing, state dir, status
file, required task limit, event source, repository URL, hook names, compiled excludes), which
scripts read by field; the event source name, a constant, needs no config at all, and if
scheduling moves into hodd (DES-059) the scripts stop needing it. Reach: `commands.rs`,
`commands/report.rs`, `cli.rs`; `register-task.ps1`, `server-smoke.ps1`, `windows-e2e.ps1`.
(binary-control, windows-scripts)

## DES-053 - Smaller supervisor shape issues

- `hooks::run` returns `Option<Outcome>`, with `None` meaning "interrupted before spawn", reached
  by downcasting a private `NotStarted` error type out of `anyhow`; a three-way enum
  (`Skipped`/`Ran(Outcome)`) is clearer. Hook failure policy is split too: `hooks.rs` builds
  `HookStatus` (a status type) while the supervisor decides severity, budget per phase, and abort
  versus cleanup warning. Moving the policy into hooks as `run_phase(when, ...) -> PhaseOutcome`
  leaves the supervisor one call per phase.
- `supervisor::Args` carries `no_vss`, which `start_vss` merges with `cfg.vss`. Resolve the
  effective VSS mode once at dispatch, so later code need not remember the flag.

(binary-control)

## DES-054 - The event log message is produced by re-parsing serialized JSON

Shape now. `status::write` returns the pretty JSON text "for the event log". `eventlog::message`
takes that string and, if it is too long, parses it back into a `serde_json::Value`, compacts it,
and pops entries from the `"warnings"` and `"errors"` arrays by field name, matched as strings.
When the status write fails, `publish_status` changes `st.exit_code`, pushes an error and
serializes again with `to_string_pretty` for the event. `write` takes `exit: Exit` separately from
the JSON, which carries its own `exit_code`; nothing ties them, and the status-write-failure path
keeps them in step by hand (`st.exit_code = exit.code()`).

Cost. Renaming `errors` or `warnings` in `Status` silently disables truncation, with no type
error and only the oversized-message test to notice. The status-write path and the event-log path
are fused (the writer returns bytes for a different sink), and the "event agrees with the final
exit" rule lives at the call site.

Right shape. `eventlog::write(&Status)` derives the id and level from the status's own exit and
outcome and truncates on the typed value (`st.errors.truncate(..)`, `st.warnings.truncate(..)`)
before serializing compactly; `status::write` returns `()`; `publish_status` builds the final
`Status` (adjusted for a write failure), writes the file, then emits the event from the same
value. The "truncation does not redact" note at the top of `status.rs` belongs to the event log.
Reach: `eventlog.rs`, `status::write`'s signature, the end of `publish_status`; small. (The
truncation-order and overflow-notice defects are in `bugs-defect.md` and `bugs.md`.)
(binary-reporting)

## DES-055 - The repository existence probe is a separate client stack, and repository glue picks exit codes

Shape now. `rest::probe_config` builds its own `Client` and `Endpoint`, runs its own HEAD, and
classifies on its own (`Probe::{Exists, Missing, Denied, Other}`).
`RestBackend::list_with_size(FileType::Config)` runs the same HEAD on a different client and
collapses everything except 404 into an error. The local probe in `repo.rs` builds a
`LocalBackend` and lists `Config`. `supervisor::main` probes, then calls `repo::open`, which builds
a new `RestBackend`: two more clients, the TLS provider check, the URL parse and the endpoint.
`repo::probe` converts `Probe` into `(Exit, String)`, and `repo::open` returns `Err((Exit,
String))`, so the repository adapter picks process exit codes (RepoMissing, WrongPassword) and
flattens the error to a string; exit-code mapping is split between `repo::probe`'s arms and
`repo::classify` (wrong password).

Cost. Two definitions of "config exists" with different classification, so a change to one (for
example treating 410 as missing) misses the other. The REST stack is built twice per run.
Exit-code decisions are made in the repository glue instead of where the run decides its
outcome, and the supervisor cannot branch on cause: `preflight_stopped` re-checks the budget and
the clock to work out whether a failure was really a timeout.

Right shape. Build the backend once and give it a classified probe (for example `fn
probe(&self) -> Probe` on hodd's own backend enum, or a `ReadBackend` extension), with
`list_with_size(Config)` using the same request and classification. `repo` returns a typed
`OpenError { Missing, Denied(u16), WrongPassword, Other(..) }`, and the supervisor and commands
map it to `Exit` in one place (an `impl From<&OpenError> for Exit` in `exit.rs`). Probe then open
becomes `Repo::connect(..) -> Backends`, `backends.probe()`, then `Repository::open(backends)`.
Reach: `rest.rs` (`probe_config` folds into `RestBackend`), `repo.rs`, the supervisor preflight;
pairs with the repository-location entry in `hygiene.md`. (binary-reporting, binary-control)

## DES-056 - rest.rs is a repository backend living in the binary, and it reads the binary's global interrupt flag

Shape now. `rest.rs` (about 2000 lines, most of them hardening against hostile replies)
implements `hodd_repo::ReadBackend`/`WriteBackend` and uses hodd-repo internals such as
`check_at_most`, `check_existing`, `FILE_TOO_LARGE` and `RepositoryWarning::RestRetry`, while the
local backend, the other implementation of the same traits, lives in `hodd_repo::backends`.
`retry` and `backoff` call `crate::interrupt::requested()` directly whenever a `Budget` is
present, so "budget present" doubles as "interruptible". `Budget` is a supervisor concept (the
soft deadline before the worker) defined in the transport module, and the supervisor imports
`crate::rest::Budget` for its own preflight logic (`preflight_stopped`).

Cost. The repository crate's backend contract (what `write_new` must prove, bounded reads, the
`FileSink::restart` semantics) is implemented and tested across a crate boundary; the tests
pinning it for REST live in the binary, away from the trait they test. The transport cannot be
reused or tested without the binary's global interrupt state. Interruptibility is tied to having
a deadline: right for the supervisor, accidental elsewhere, since `snapshots` runs with no budget
and so with uninterruptible backoff sleeps of up to 60 s, tolerable only because Ctrl-C kills the
process.

Right shape. Move the REST backend into `hodd-repo::backends::rest`, or a `hodd-rest` crate if
reqwest and rustls should stay out of hodd-repo. Replace the global read with a `Cancel` handle
(deadline plus cancel flag) passed into the backend; today's `Budget` is half of that already.
The binary supplies a `Cancel` wired to `interrupt`. `RestOptions` stays a plain config struct.
Reach: a file move, `Budget` becoming a `Cancel` type in the backend crate, and the call sites in
`repo.rs` and the supervisor; the hodd-repo README records the fork, and the REST adaptation note
at the top of `rest.rs` moves with it. (binary-reporting)

## DES-057 - commands/report.rs is a grab-bag that also decides exit codes

`report.rs` renders `status` and `snapshots`, and also `check_config`, `task_time_limit`,
`event_source`, `vss_created`, `vss_failure` and `vss_release`. `vss_release` returns
`Result<Exit>`: the renderer decides the command's exit code from the `Release` variant.
`vss_failure` writes to the log, not stdout, so the module is not even uniformly stdout
rendering. `task_time_limit_minutes` is imported from `supervisor` into a renderer; it is
scheduling arithmetic shared by `check-config` and the supervisor, the wrong home in either. The
place a reader looks for "why did vss-test exit 1" is the printing code. Right shape: commands
decide `Exit` and `report` only formats; the VSS rendering sits with the vss-test command;
`task_time_limit_minutes` moves next to `max_runtime` in config or to a scheduling module.
Reach: small. (binary-reporting)

## DES-058 - Smaller reporting shape notes

- `Status.version` is private while every other field is public. `Status::new` is the only way to
  set it, which is why the constructor exists with six positional arguments. A builder without
  `Default`, or a struct literal with `version` stamped by `write` at serialization time (a
  `#[serde(serialize_with)]` constant), would be cleaner, and the field would no longer exist on
  the in-memory value.
- The status module acts as the shared domain-type module: `hooks.rs` imports
  `status::HookStatus`, `vss.rs` imports `status::WriterStatus`, and `Summary` and
  `ArtifactCheck` come from `protocol`. Either name it as such (`model.rs`) or let each domain own
  its type and let `status` compose them.
- `units.rs` holds config value parsers. `parse_duration` is also used by the CLI, where `cli.rs`
  wraps it into `SignedDuration`. `TimeWindow::contains(hour, minute)` takes loose integers; it
  could take a `jiff::civil::Time` and let the type carry the range checks. Minor; the module is
  otherwise fine.
- `eventlog::write` on non-Windows only logs at debug level, while `cfg.event_log` can still be
  set on Linux with no effect. Config load could reject or warn, so the setting cannot silently
  do nothing.
- Status lock versus run lock. `status.rs` takes a directory lock with a 5 s wait that also
  respects the console-close deadline, though the only writer is the supervisor, which already
  holds the run lock. The status lock exists only for status files shared between state
  directories (separate configs pointing at one status directory), a legitimate case documented
  nowhere outside the module comment, with the config-side `is_reserved_name` check its only
  other trace. If one status file per state directory were enforced (status lives under the state
  directory, or two configs may not share a status directory), the lock, the temp sweep's
  lock-based safety argument and the reserved-prefix check in config could all go.

(The hunter's `WriterStatus` and logging notes are recorded with the VSS-strings and log entries
in `hygiene.md`.) (binary-reporting)

## DES-059 - Scheduling is owned by a PowerShell script while the binary owns every fact it needs

The windows-scripts hunter's headline: hodd's operational surface on Windows (scheduling, event
source, smoke-test profile derivation, machine probes, argv quoting) is split between the binary
and PowerShell, with the split running through the middle of several responsibilities. The
binary owns the facts (task limit formula, event source name, config semantics, status path);
PowerShell owns the actions and re-derives or scrapes the facts back out through a growing set of
one-off probes and regex parsing.

Shape now. `ps/register-task.ps1` registers the task, but every value it needs comes from hodd:
`check-config --task-time-limit` (optionally `--task-max-runtime`) for the limit and
`check-config --event-source` for the source name. It hand-quotes the config path with its own
`Quote-WindowsCommandLineArgument` (a reimplementation of the MSVCRT argv rules that Rust's
`std::process` already implements and that `platform::spawn_hook` on Windows must also get right),
builds the action string, and registers the event source through .NET
`EventLog.CreateEventSource`. The task limit then exists in three places: the formula in
`supervisor::task_time_limit_minutes`, the task's `ExecutionTimeLimit`, and the
`--task-time-limit-minutes` argument on the task's command line; admission in
`supervisor::backup` compares the formula against the argument, not the task.

Cost. The admission check trusts a copy: editing the task's limit in Task Scheduler (or
re-registering with a hand-edited action) desynchronises the argument from the real limit, and
hodd cannot see it; the comment in `register-task.ps1` and the README ("until then, backups
refuse to start") describe a guarantee that holds only while nobody touches the task. "Lowering
max-runtime leaves the old, looser backstop in place" is an accepted imprecision existing only
because the limit is frozen at registration. Three CLI flags (`--task-time-limit`,
`--task-max-runtime`, `--event-source`) and the `Report` enum in `commands.rs` exist purely to
feed this script; `--task-max-runtime` is an override whose only validation ("at least
max-runtime") lives in `check_config`, far from the formula. The event source registration
depends on the PowerShell install's message file (the script itself warns a PowerShell upgrade
can break rendering, and `eventlog.rs` documents the dependency on the script), so the Rust event
writer and the registration deciding how its messages render are in different languages and
processes. None of it is testable off Windows, and the quoting function has no test at all.
`-LogDirectory` changes the production action shape (recorded with the `-LogDirectory` task
action defect in `bugs-defect.md`).

Right shape. `hodd schedule install --at 22:00 [--config ...]` and `hodd schedule remove`,
implemented in Rust through the Task Scheduler COM API (the project already generates COM
bindings for VSS with `windows-bindgen`, and `ITaskService` fits the same tool), plus the
registry or `RegisterEventSource` path for the event source. The action is built with the argv
encoder the rest of hodd uses, and the limit comes from the same function. At backup start hodd
reads its own registered task (`ITaskService`, folder, task, `Settings.ExecutionTimeLimit`)
instead of trusting `--task-time-limit-minutes`, which can be deleted; admission becomes "the
task's real limit is too small", and `check-config` can report the real limit rather than "at
least N". For the event source, register an `EventMessageFile` hodd controls (a message-table
resource embedded in `hodd.exe`, or the stable `%SystemRoot%` .NET `EventLogMessages.dll`)
instead of whatever PowerShell's runtime points at. The PowerShell script shrinks to nothing or a
one-line wrapper. Reach: a new `schedule` subcommand and a Windows module beside `platform`;
delete `--task-time-limit`, `--task-max-runtime`, `--task-time-limit-minutes`,
`Report::TaskTimeLimit` and most of `register-task.ps1`; update the `eventlog.rs` docs, the README
"Schedule" section and `windows-e2e.ps1`'s scheduled-task case. (windows-scripts)

## DES-060 - The hook manifest contract is half-typed and checked at the wrong time

Both the windows-scripts and the binary-control hunter report this.

Shape now. The hook writes `{run_id, files: [{path, size, kind, db}]}`. `hooks::read_manifest`
deserializes `path: String, size: u64` (unknown fields silently ignored), requires an absolute
path under a configured root using a case-insensitive component comparison on Windows, and ships
`Artifact { path: String, size }` to the worker. After commit, `worker::check_artifacts` looks
each path up with `Tree::node_from_path` and compares size; a miss grades the run Partial. The
binary-control hunter: the verification contract is split three ways (path within roots in
hooks, type and size in the worker, a count check in the supervisor), and the supervisor's count
check exists only because the protocol allows a result without per-artifact answers; if each
check were echoed back keyed to its request, that case could not occur. `Vec<Artifact>` in the
worker `Job` is a hook-manifest type defined in `protocol.rs` and produced by `hooks.rs`, which is
acceptable.

Cost. Excludes are not applied at admission: a manifest artifact that `[exclude]` drops (the
README example's `larger-than = "50GiB"`, which a large `.bak` can exceed, or any user glob over
the stage) is admitted, backed up as absent, and found missing only after the snapshot is
committed, although the supervisor has the compiled rules and could refuse before VSS.
`Artifact.path` is a `String` whose meaning (original Windows path, to be mapped into a snapshot
path by `node_from_path`'s component handling) is implicit. (The case mismatch between admission
and lookup is the artifact-casing defect in `bugs-defect.md`; the discarded `kind` and `db`
fields and the missing `deny_unknown_fields` are with the wire-type entry in `hygiene.md`; the
Windows-to-restic path mapping re-derived in the scripts is with the PowerShell entry there.)

Right shape. At manifest read, hodd canonicalizes each path against the filesystem (resolving
the on-disk casing the walk will record and refusing reparse points on the way, the same
resolution `validated_roots` does for roots), stats it, compares the stated size against the
file now, runs it through the compiled `ExcludeSet`, and refuses the manifest before VSS if any
check fails. The type sent to the worker is an already-resolved snapshot path (a newtype, not
`String`), so the post-commit check is a pure lookup that cannot disagree with admission, and
each check is echoed back keyed to its request. Expose the snapshot-path mapping in `check-config
--json` or a small `hodd path` helper so scripts stop re-deriving it. Reach: `hooks.rs`,
`protocol.rs` (`Artifact`, `ArtifactCheck`), `worker.rs` `check_artifacts`, the `supervisor.rs`
hook phase, `status.rs`; the `sql-backup.ps1` manifest shape. (windows-scripts, binary-control)

## DES-061 - The SQL hook's central promises are not what CI proves

`sql-backup.ps1` states it runs as SYSTEM, requires SYSTEM to be sysadmin, and relies on the SQL
service account writing `-Stage`. The SQL CI job (`windows-e2e.ps1 -Sql` dot-sourcing
`windows-sql.ps1`) runs `hodd backup` from the runner's elevated interactive account, not SYSTEM,
with a 2 minute timeout, one database, and Express, so the `COMPRESSION` branch never runs. It
also skips the scheduled-task case entirely, because that sits in the non-SQL `else` branch. The
privilege model the hook documents (SYSTEM sysadmin, service-account write on the stage) is the
most likely first-deployment failure and is untested, while the README presents the hook as if
proven; the compression branch and the multi-database loop (including partial cleanup on a
mid-loop failure) are unexercised. Right shape: run the SQL hook case through the scheduled
SYSTEM task (with DES-059, `hodd schedule install` plus a start), with two databases and a forced
failure on the second to exercise `Remove-OwnPartial`; treat Express as a known gap in the README
rather than an implicit proof of the compression path. Reach: `windows-sql.ps1`,
`windows-e2e.ps1` branching. (windows-scripts)

## DES-062 - The e2e script selects Rust tests by string filter

`windows-e2e.ps1` ends by running `cargo test -p hodd-repo --lib <filter>` for
`atomic_file_tests`, `backend::cache::tests` and `backend::layout::tests`, labelled "NTFS";
`windows-vss.ps1` runs `cargo test -p hodd-vss --test windows -- --ignored` twice. The three
hodd-repo filters are not `#[ignore]`d, so the "Native workspace tests" step (`cargo test
--workspace --all-features`) already ran them on the same runner and NTFS volume; the rerun proves
nothing new and costs a debug build of hodd-repo's test binary. A module path filter matching zero
tests makes `cargo test` exit 0, so renaming or moving `backend::cache::tests` keeps the case
passing with no tests run, and module paths in a PowerShell string are invisible to a Rust
refactor. The e2e script, nominally a black-box test of `hodd.exe`, depends on a Rust toolchain
and source tree; the SQL job (which has neither built) is where that would break, and it avoids
it only by branch. Right shape: drop the hodd-repo reruns from e2e; tests that truly need a
particular volume or privilege get `#[ignore = "needs ..."]` and run from the workflow step
explicitly, as `windows-vss.ps1` does, with `--exact` names or by test binary rather than
substring module path, asserting a nonzero test count. Reach: `windows-e2e.ps1`,
`.github/workflows/windows.yml`. (windows-scripts)

The 2026-12-13 verification hunt adds, from two scopes. Windows-scripts: `notes/todo.md` counts
"the NTFS atomic write tests" as proven by this loop; the rerun uses a different feature set from
the workspace run (no `--all-features`), so it triggers a fresh debug compile of `hodd-repo` and
its dependents, and it sits inside the `if (-not $Sql)` e2e block where nothing about the e2e state
(repository, cache, elevation) matters to these unit tests. Proposed: delete the loop; the
workspace step covers it. Binary-control: running `cargo test -p hodd-repo` inside the elevated e2e
step rebuilds the test profile in the middle of e2e and belongs to another scope's step.
(windows-scripts, binary-control)

## DES-063 - hodd snapshots is a listing command that exists as a probe and a cache driver

The brief says listing is left to stock restic, yet `cli.rs` has `Snapshots`, the README's
"Check" section recommends it, `server-smoke.ps1`'s CheckSystem uses it to prove SYSTEM can
decrypt the DPAPI password and reach the repository, and `windows-cache.ps1` uses it as the
vehicle for cache repair and stale-temp traversal tests. A command outside hodd's stated job is
load-bearing for two proofs; its real purpose (open the repository with the configured
credentials as this account, touch the cache) is incidental to its name, so a cleanup removing
"listing" removes the SYSTEM proof with it. Right shape: name the real job, a `check-config
--connect` (or `hodd check-repo`) that decrypts the password, opens the repository, loads the
snapshot list into the cache and prints a one-line verdict (key id, snapshot count), used by the
cache tests and CheckSystem. Whether `snapshots` then stays is a separate call: the README and the
brief disagree, and the hunter thinks the brief is right that listing is restic's. Reach:
`cli.rs`, `commands.rs`, `server-smoke.ps1`, `windows-cache.ps1`, README. (The cache-without-lock
defect of the same command is in `bugs.md`.) (windows-scripts)

## DES-064 - server-smoke.ps1's default run is computed, not declared

`server-smoke.ps1`'s default `Through` is `CheckSystem` while `StartAt` defaults to
`CheckConfig`; with `-StartAt VssTest` and no `-Through`, `$Through` becomes `steps[max(2,1)]`,
that is, just VssTest. Coherent, but the default run's behaviour is computed rather than declared.
(windows-scripts)

## DES-065 - sql-backup.ps1 does not enforce its own phase

`sql-backup.ps1` ignores `HODD_PHASE`. Configured as `after-success` by mistake it would run a
full SQL backup after the snapshot, produce a manifest only if `manifest = true`, and hodd would
accept it. A one-line `if ($env:HODD_PHASE -ne 'before-snapshot') { throw }` makes the hook
enforce its contract; or hodd could reject `manifest = true` on after-phase hooks at config load,
if it does not already. (windows-scripts)

## DES-066 - register-task.ps1 does not check the start time against no-start-after

`register-task.ps1` does not check `-At` against `no-start-after`, so a task registered to start
inside the maintenance window refuses every night. hodd knows the window; with DES-059 (or
`check-config --json`) the registration can refuse it. (windows-scripts)
