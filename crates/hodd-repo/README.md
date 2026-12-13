# hodd-repo

Restic-format repository access for hodd. hodd hard-forked rustic: this crate is ours and
does not track upstream.

## Provenance

- `src/` except `src/backends*`: `rustic_core` 0.14.0 as published on crates.io (upstream
  monorepo `rustic-rs/rustic_core`, path `crates/core`, commit
  `bf1de630bd2e9b3bc82b0b481c12a009f9e07874`).
- `src/backends/{choose,local,util}.rs`: `rustic_backend` 0.8.0 as published on crates.io
  (same commit, path `crates/backend`), without the rclone, REST and OpenDAL backends.

Copyright the rustic-rs team, licensed Apache-2.0 OR MIT (`LICENSE-APACHE`, `LICENSE-MIT`
in this directory, copied from upstream). hodd's changes are under the same terms.

## Changes from upstream

- The hodd binary owns run identifiers. Repository randomness stays internal to hodd-repo.

- The backup pipeline has one observation seam (`src/observe.rs`), always compiled: an
  observer attached to one archive, carried in the archive's `Cancel`, sees items enter
  and leave the ordered file map, the compression maps and the pack writers, the stop
  being recorded and seen, stage joins, source file opens and chunk reads, the tree
  assembler's input, the end of the walk and the archive's return. An unobserved backup
  pays an `Option` check per hook; the code path is the same whatever features are on.
  `BackupOptions::source_work` attaches a `SourceWork` counter (files opened, chunks
  read) through the public API.

- The optional `verify-pipelines` feature adds the parity cases the `hodd-verify` tool
  runs; each archive is watched by its own observer.

- The optional `bench-harness` feature adds the pipeline benchmark driver: a synthetic
  source and a counting backend drive the production archive path, observed per run.

- `Node::generic_attributes` (`src/backend/node.rs`): restic's `generic_attributes` node
  field (Windows security descriptors, file attributes), placed between `meta` and
  `content` as restic writes it, with `PartialEq`/`Eq`/`PartialOrd`/`Ord` in field order.
  The `vfs.rs` node constructors and the `archiver::tree` golden fixtures carry it, and
  `serde_json` is built with `raw_value`.
- Crate renamed. Derive imports come from `serde`, so the crate no longer depends
  directly on `serde_derive`. The workspace also drops reqwest's `json` feature
  because hodd decodes REST responses with `serde_json`.
- Replaced `rstest` with named cases and ordinary test tables, `mockall` with a
  scripted backend that records calls in arrival order and runs callbacks independently,
  and `insta` with plain-text tree and chunk fixtures. Removed unused snapshots.
- Replaced `serde_with` with plain serde attributes and in-tree adapters for the
  existing restic JSON representation, including time strings and base64.
- Replaced `enum-map` with two indexed blob slots in tree-then-data order and
  `itertools` with standard library iteration and joins.
- Replaced `bytesize` with an in-tree byte count and IEC formatting, and `ecow`
  with owned standard library strings and vectors in repository errors.
- No ambient defaults in snapshot creation: `SnapshotFile::from_options` leaves an unset
  host or command empty instead of reading `gethostname()` or the process argv (the
  `gethostname` dependency is gone). Snapshot, summary and pack times come from one
  crate-private `now_utc`, the wall clock in UTC rather than `ZonedDateTime::now`'s system
  zone, and `SnapshotSummary::default` samples it once for both start and end.
- `rustic_backend`'s URL dispatch lost its feature-gated backends.
- Removed the upstream repository maintenance, reporting, restore and VFS operations and
  their supporting tree, pack and index code. Removed local source scanning, stdin and
  command sources, hot/cold and warm-up support, and CLI-only features and dependencies.
  The archive path still writes the same format. It retains both chunkers, parent
  resolution, tree lookup, and the node attribute fields.
- The repository has one indexed state, `IndexedIdsStatus`: trees with their locations,
  data blobs by id alone. The upstream full-index state (`IndexedFull`, data blob
  locations and a `quick_cache` blob cache) is gone with the `quick_cache` dependency, as
  are the transitions that dropped data or the whole index (`IndexedTreesStatus`,
  `drop_index`, `drop_data_from_index`, `GlobalIndex::into_index`, which slept and then
  panicked if the index was still shared), `IndexType`, `ReadIndex::get_id`,
  `ReadIndex::blob_from_backend` and `Repository::node_from_path`. A restore builds the
  full index it needs when it is designed.
- Removed the upstream backend selector and rustic's local post-create and post-delete
  hooks. hodd chooses REST or local storage directly.
- Passwords are bytes: `Credentials::password` and `Repository::init` take
  `AsRef<[u8]>`, so plain password files preserve non-UTF-8 password bytes after
  restic-style trimming and BOM handling (done by hodd). Repository password credentials
  preserve the supplied bytes, redact them in Debug output, and zeroize each owned
  password buffer on drop. Key material is redacted in debug output too, including
  `DecryptBackend` whatever its key type. The AES key type has no all-zero default.
- `Credentials::Masterkey` holds a `Key`, constructed by `Credentials::master_key` from
  64 raw bytes, replacing the restic `MasterKey` JSON shape for credentials.
  `Key::validate` (`crypto/aespoly1305.rs`) rejects an all-zero AES key, MAC `k` or
  MAC `r`. `Repository::master_key()` returns a handle to the repository's key so a
  caller can reopen the repository without reading key files or running the KDF; the
  open still authenticates the config. `Key::copy_bytes_to` exports the bytes into a
  caller's zeroizing buffer for the worker handoff.
- `Key` is not `Copy`. Repository handles and credentials share one redacted allocation
  that is zeroized when its last owner drops; key generation and scrypt write straight
  into it. Key-file plaintext and base64 buffers are zeroized, and AES, CTR and Poly1305
  state is scoped to each operation. The on-disk key format is unchanged.
- Retained `ConfigFile::is_hot` for existing repositories and reject hot-only configs on
  open. Retained the `jiff` re-export for hodd's existing callers.
- The stored `ConfigFile` is only the wire form. `RepoConfig::parse` is the one rule for
  a usable config and the only way to the settings the crate uses (`Repository::config`
  returns a `RepoConfig`): not hot-only, version 1 or 2, a version 2 compression level
  zstd accepts (version 1 compresses nothing whatever the field says), a chunker
  polynomial stock restic's `LoadConfig` accepts (irreducible), of degree 8 to 56 for the
  Rabin chunker, chunk sizes the chunker can use, and nonzero pack sizes and size limits.
  Every default is resolved there once. `open` refuses a config failing it, and `init`
  parses the config `ConfigOptions::apply` built before writing anything, so it never
  publishes one `open` would refuse. `chunker_polynomial` is a `u64`, read from its hex
  string with Go's `ParseUint` rules (no sign or prefix); `poly()` is infallible.
- The Rabin iterator constructs the rolling hash from the same window definition used
  for validation and prefill. The window stays at 64 bytes for existing chunk boundaries.
- Pack and chunk sizes use the typed binary units in `src/units.rs`. Keep binary unit
  definitions there and import the constant matching the byte count's integer type.
- Fixed limits live beside the code that enforces them, not in a crate-wide limits or
  tunables module: buffer sizes, decode ceilings, the decode budget, the stale-temp age
  and pack and index flush thresholds each have their own reason. Equal values with
  independent reasons stay separate; paths that enforce one invariant share one check.
  The stored-size ceiling of whole repository files is one such invariant, so it has one
  owner, `FileType::max_stored`.
- `ConfigFile` drops the `append_only`, `min_packsize_tolerate_percent` and
  `max_packsize_tolerate_percent` fields: hodd never rewrites a config it read, so they
  are ignored on read and never written.
- Both chunker iterators take checked sizes. The fixed-size iterator requires a
  nonzero size, and the Rabin iterator takes validated sizes and their derived split mask.
  Repository chunker parameters are checked once, when the config is parsed, and cancellation
  checks before source and chunk reads are shared.
- Backups refuse repository maximum chunk sizes above 64 MiB (`MAX_BACKUP_CHUNK`).
  Opening and listing those repositories still work. The limit bounds each data chunk
  held by the file readers and compressors. Trees and pack assembly have separate sizing.
- Windows names and symlink targets containing unpaired UTF-16 surrogates are preserved
  using restic's WTF-8 representation. Backup trees are written in decoded name byte
  order and duplicate names are rejected.
- The archiver refuses Windows paths with a verbatim, device-namespace or UNC prefix, both
  for backup roots before they enter snapshot metadata and for source entries.
- `Parent::is_parent` (`src/archiver/parent.rs`) requires equal `device_id` values,
  including zero, for every node type. Upstream ignores `device_id`. A different device
  id prevents reusing the parent node, even when file ids, sizes and timestamps match.
- A read file node's size is the number of bytes read (`src/archiver/file_archiver.rs`),
  as in restic. Upstream kept the source's stat size, which disagrees with the content
  when the file changes between stat and read.
- `NodeType::to_link` returns `None` for a node that is not a symlink instead of
  panicking.
- Config size options share a checked conversion with field-specific diagnostics,
  reported as invalid input.
  Packed blob statistics widen the stored length already checked for the index.
- The hodd worker sets the snapshot's producer version from the executable package version.
  The library leaves the producer field empty by default. Error text identifies hodd and
  carries no default upstream documentation or issue destination.
- `ErrorCode` registers the stable operator-facing codes, C001 onward. Attaching and
  comparing codes uses the enum, and display and log output use the existing code strings.
  An open whose config listing is empty carries `RepositoryConfigMissing` (C011), which the
  binary maps to its "repository config missing" exit.
- Error display and log output substitute guidance placeholders in one pass over the
  template. Inserted context values are copied verbatim and unmatched placeholders
  remain literal.
- Removed the dormant documentation and issue URLs, severity and status metadata,
  unused error constructors and setters, and unused error kinds.
- `format_passed_over_keys` formats the full ids and reasons for skipped key files.
  Repository open errors use it and callers can use it for warnings.
- Reads are checked against ids, as restic does: every repository file except the config
  must hash to its id (error code C004), and every blob's plaintext to the blob id (C005).
  A whole encrypted file (internal `get_file_at_most`, `read_encrypted_full`) that was read but cannot be
  decrypted, decompressed or parsed is C009, and its errors name the file.
- Blob reads do not trust the index's sizes before the id check: the local backend and
  the cache refuse a range past the end of the file before allocating for it (a cache
  copy that is too short is replaced from the store), and a compressed blob decodes only
  up to one byte past its `uncompressed_length`, without reserving that length up front.
- A compressed whole file (index, snapshot, config) decodes to at most 16 GiB, restic's
  own zstd decoder limit; past it the read fails (C009 through `read_encrypted_full`), and
  writing a compressed file larger than that is refused.
- Repository decoding errors distinguish damaged stored data (`ErrorKind::RepositoryDamage`)
  from internal failures while preserving stable operator error codes. Index loading
  requires every listed index to be readable.
- `get_all_snapshots` returns a `SnapshotListing`: readable snapshots alongside files whose
  bytes failed verification or decoding (C004, C009), reported in `unreadable` with their
  errors instead of failing the listing, while a file the backend cannot deliver still
  fails it. Lookups by id stay strict. The
  filtered and incremental listing variants (`get_matching_snapshots`,
  `update_all_snapshots`, `update_matching_snapshots`) are removed.
- Removed prefix-ID resolution, snapshot batch lookup and incremental refresh, and the
  generic repository listing, reading and streaming wrappers. Exact snapshot reads
  and bounded index streaming remain in use.
- Removed key-management and config-rewrite commands, repository key accessors and
  unused key creation options. Key files still decode username and creation time.
  Init still applies typed `ConfigOptions`, which no longer deserialize and set neither
  the version (init always writes version 2) nor `append_only`.
- Removed spinner progress and deprecated ID, time and string-list helpers. Pack IDs
  use the same incremental SHA-256 over the same byte sequence as whole-file
  verification. Backends now implement `WriteBackend::create` explicitly.
- `init` takes a password only (no master-key-only init, which wrote no key file) and
  writes like restic: everything is built and checked first, the repository must hold
  no config, key or snapshot files, and the key is published before the config. Both go
  through `WriteBackend::write_new`, which creates a file only under a free name and
  accepts a taken one only if it holds identical bytes (C008 otherwise), so a losing
  concurrent init leaves no stray key and a lost reply is recognised on retry. The local
  backend uses a no-replace rename; the hodd REST backend reads back. A crash between the
  two writes leaves a key without a config, which a retry with the same password resumes.
- `open` reads the config once and tries every key file the password opens until one
  holds the master key the config authenticates under, instead of the first key the
  password opens. Key files that cannot be used whatever the password (misnamed, not
  JSON, a key derivation function other than scrypt, a salt other than 64 bytes, `N` not
  a power of two above 1, scrypt parameters beyond hodd's limits, data too short or with
  a zero nonce, or a master key whose parts have the wrong length or are all zero) are
  skipped and reported, not fatal and not panics. If none opens: C007 when the password
  opened keys but the config authenticates under none, C006 when there are no key files
  or some were unusable, C002 (wrong password) only when every key file was well-formed
  and rejected it. Key files passed over on the way to the right one are not logged; the
  open repository returns them (full id and reason) from `passed_over_keys`, for the
  caller to report. They are observations of one open only: files listed after the key
  that opened are never examined, and an `init` or master-key open has none, so an empty
  list does not mean the key directory is clean. `find_key_in_backend`'s unused key hint is gone,
  as are the public `KeyFile::kdf_key`, `key_from_data` and `key_from_password`.
- New key files use fixed scrypt parameters (N = 2^17, r = 8, p = 1), below the reader
  limits. `ConfigOptions` is a typed init API; the on-disk config keeps its JSON format.
  Append-only protection depends on the backend (for example rest-server with
  `--append-only`), not on any config field. Local content-addressed writes publish
  without replacing existing files: an identical regular file under the expected name
  makes a retry succeed, a conflicting occupant returns FILE_EXISTS.
- `Repository::open_with_read_warnings` takes a per-open, thread-safe `ReadWarningSink`.
  Successful fallback to another indexed pack copy or from an unusable cached copy to
  the store sends a warning to that sink. A configured cache that fails to initialize
  sends its path and cause to the sink, and the repository proceeds without a cache.
  Best-effort cache-write failures log the file and error and send a countable event
  through the same sink. The plain `open` logs recovered reads and cache initialization
  failures.
- The cache serves a copy only if it passes that check; a failing copy is replaced by a
  checked read from the store, never deleted. Only checked data enters the cache, and a
  written file is cached only after the store write succeeded. Unchecked partial reads
  bypass the cache. A cached range miss (`read_partial_checked`) streams the whole pack
  through its hash into a temporary cache file via `ReadBackend::read_full_into`, keeping
  only the requested range in memory with the local and REST backends. The file is
  published only if the pack hashes to its id. Buffered full reads require a stored-size
  ceiling. Each file type has one stored-size ceiling, `FileType::max_stored`, and every
  whole-file read of a typed file is bounded by it: opening the config, exact snapshot
  reads (`get_snapshot` takes no ceiling from its caller), index and snapshot
  enumeration and the password key search. A listed size can only tighten it.
  Enumeration lists sizes and bounds each read by them; a file over its bound is
  reported as unreadable rather than ending a snapshot listing. Metadata saves and
  `init`'s key and config enforce the same ceiling before publishing, so whatever hodd
  writes it also reads back. The key search reports keys over either bound through
  the same path as other unusable keys. The default `read_full_into` buffers a bounded
  amount; local and REST stream directly.
- The local backend and the cache write through a uniquely named, synced temporary file
  (`tempfile`), so concurrent writers of one file no longer share a temporary name.
- Centralized local repository and cache paths (`backend::layout::RepoLayout`) while
  preserving the restic on-disk layout and existing cache directory structure. The disk
  cache defaults to off and is enabled with the `RepositoryOptions::cache_dir` builder.
  Existing serialized options still accept `cache-dir` and `no-cache`, with `no-cache`
  taking precedence on input. Buffered full reads can reuse verified cached packs, and
  pack listings evict stale cached copies.
- Local and cached range reads share the same bounds check. The decrypt backend takes
  its compression and write-verification settings from the repository config at
  construction. Opening the config decrypts it directly with the key.
- The local backend and the cache list strictly (`backend::layout::RepoLayout::list`): a type
  folder that is missing lists empty, but one that cannot be read, a shard that is not a
  directory, a file in the wrong shard, or a size that cannot be read or does not fit `u32`
  is an error, never a short list or a size of 0. Only files under their canonical name
  (lowercase hex id) in their own shard are listed, the path they are read from. A type
  folder may be a symbolic link (it is followed); a shard or file that is a link is not
  (a shard link is an error, as is a shard spelled in uppercase; a file link is ignored),
  and a local write or `create`
  refuses a shard that is not a real directory. The config must be a regular file (or a
  link to one); a dangling link counts as no config, any other error is an error. The walk
  no longer uses `walkdir`.
- On Unix a local write syncs its directory and each one above it up to the repository
  root after the rename, and `create` syncs the new layout and the root's ancestors. So a
  written file survives a power loss provided the repository root's own entry is durable,
  as it is after `create`. A local write no longer creates the
  repository root, only a missing type or shard directory. On Windows the local backend
  and the cache publish with a rename issued on a write-through handle reopened from the
  temporary file's own handle (`durable`, the crate's only unsafe code; `unsafe_code` is
  `deny` rather than `forbid` so that module can allow it), which NTFS documents as
  flushed before returning. Windows documents no directory flush, so there nothing makes a
  newly created directory durable, nor the entry of an identical file another writer
  published that a no-replace write accepts (open limitations; not yet run on Windows).
  The cache does not sync directories: a lost cache file is fetched again.
- `hodd_repo::durable::TempFile` handles temporary-file creation, cleanup and
  publication. It creates a file exclusively beside its destination, using a caller
  prefix followed by 32 lowercase hex digits, and retries collisions. The default
  Unix mode is `0666` subject to the umask. Dropping an unpublished temporary closes
  and removes it and logs cleanup failures. The local backend and cache use
  `AtomicFile` as a wrapper over `TempFile` and publish through `TempFile::commit`,
  which syncs the file and supports publishing without replacing an existing target.
- Status, journal and password writes use `TempFile::replace_durably`. The password
  uses `TempFile::create_with` for private access. `replace_durably` syncs the file
  before renaming, then syncs the parent on Unix or uses a write-through rename by
  handle on Windows. It requires a plain destination name outside the temporary
  prefix and distinguishes publication failure from a Unix directory sync failure
  after publication. These writers call `durable::remove_leftovers` under their
  respective locks to sweep regular files with the exact temporary name pattern.
- On Unix, `durable::sync_dir` also backs the local backend's `layout::sync_dir`.
  An empty path syncs the current directory.
- Opening the cache evicts, best effort, temporary files of killed writers older than a
  day (`<id>-tmp-*` in the shard folders of its type folders, skipping folders that are
  symbolic links and never removing a link). It does not coordinate with writers: one
  idle on its temporary file that long loses that cache fill. This is eviction of
  unpublished temporaries, distinct from the rule above that a failed check never deletes
  a cache entry. Temporary files of killed writers in a local repository are not removed
  by hodd. Cache writes create the type folder then use the same shard check as the local
  backend, so they reject shard links and uppercase shard spellings that strict listing
  rejects. Cache purges attempt every file removal and return the collected failures after
  the pass, so one undeletable cache file does not prevent later evictions. Atomic cache
  temp-file writing and stale-temp recognition share the same infix and id-hex length;
  the recognizer test uses a filename produced by `AtomicFile`.
- After a successful index load, `Repository::to_indexed_ids` evicts packs cached before
  the load that no index file names, as restic does. Live, delete-marked and recover-marked
  references all preserve cache entries. `OpenStatus` retains the disk cache for this
  best-effort eviction. Cache directories for other repository IDs are kept because
  several repositories can share a cache root and may be in use concurrently.
- The worker's manifest check reloads the index on its existing repository with
  `Repository::to_indexed_ids` after archiving, using the already authenticated config.
- Tree blobs of packs a pruner marked (`packs_to_delete`, `packs_to_recover`) are kept
  apart from the index and serve only to read a backup's parent trees
  (`ReadIndex::get_marked_trees`, tried after every live copy failed), so a pack rustic
  prune marked does not force a full re-read below it. `get_id`, `get_ids` and `has` stay
  live-only, so nothing dedupes against or verifies a snapshot through a marked pack.
  Unlike upstream, marked data blobs are not loaded. The unused `PackIndexes` iterator is
  removed.
- Indexed reads try every copy the index lists (`ReadIndex::get_ids`) until one passes its
  id check, as restic does, instead of one arbitrary entry. `ReadIndex::get_tree` is gone.
- The live index files each blob under its own type, as restic does, not a whole pack under
  its first blob's type, so a mixed pack from a foreign repository loses no tree and fakes
  no data blob. The per-type sizes feeding the pack sizer come from the blob records (an
  index `size` is ignored), with the fixed pack overhead charged to Data for a mixed or
  empty pack. Stored lengths are widened before entry overhead is added, index totals use
  saturating `u64` arithmetic, and a computed size that cannot fit the legacy `u32` pack
  sizer is clamped instead of wrapping. `IndexBlob` ordering compares all fields, so
  sorting and deduplication do not merge distinct records at one location. These are
  in-memory changes; repository bytes are unchanged. `IndexPack::blob_type` is removed.
- Crypto framing sizes are shared through `crypto::{NONCE_LEN, MAC_LEN, OVERHEAD}` across
  encryption, decryption, and pack accounting. Short-input diagnostics refer to the
  missing nonce or framing overhead without embedding a second numeric size.
- A parent-matched directory is no longer assumed present: `backup_tree` still writes the
  rebuilt tree when the index lacks it. When a backup fails to read every live copy of a
  parent tree, each later emission of that id is written again regardless of `has_tree`.
  Backups retain up to 64 MiB of rebuilt tree payloads to repair trees found unreadable
  later in the same run: an emission skipped before the failure was seen is written at
  the end from its retained bytes, or else from a marked-pack copy's bytes if one read;
  the snapshot records any trees left unrepaired, and the backup warns that its tree
  still references them. Trees never read during the backup are trusted to the index, like
  data blobs; finding those is a repository check's job. A matched directory node
  without a subtree counts as new instead of panicking.
- `TreeArchiver::skipped` tracks every distinct skipped tree for the backup, since a
  live read can fail after the tree was skipped. `LiveReadFailures` keeps whole marked
  tree payloads without a byte cap so they remain available for repair when every live
  copy fails.
- Backups record the number of distinct unrepaired tree references in
  `summary.unrepaired_trees` and mark affected snapshots with `hodd-unrepaired-trees`; the
  count is omitted when zero; affected snapshots are saved even when the tree matches the
  parent and `skip_if_unchanged` is set.
- `Repository::archive_with_parent_outcome` returns the snapshot and the result of
  loading its comparison parent. Snapshot summaries count parent tree lookups that could
  not use a live copy (including lookups recovered from a marked pack) and parent nodes
  rejected for unusable subtree or file references; hodd reports these as recovery
  warnings. Unrepaired tree references are the separate count above and keep the
  `hodd-unrepaired-trees` tag.
- `Repository::archive` requires at least one backup root; the `as_path` and `no_scan`
  options and the backup size pre-scan were removed, as was `ReadSource::size`, which
  only the scan used.
- The backup roots come from the source: `ReadSource::roots` declares the logical roots
  its entries walk, and the archive takes the snapshot's `paths` from it rather than from
  a separate argument, so the two cannot differ.
- `BlobLocation` ordering compares offset, stored length and uncompressed length, matching
  equality; `BlobLocation::data_length` uses the shared `OVERHEAD` constant.
- `PackSizer` computes target sizes with saturating `u64` arithmetic, capped before
  narrowing to `u32`. `RepoConfig::parse` uses `PackSizing::resolve` to cap the
  stored limit at `PACK_TARGET_CEILING` (128 MiB, also the default limit). A stored
  limit gives writers permission to grow up to it. Smaller writes respect that
  limit, so clamping preserves access to valid repositories created by other tools.
  A pack can exceed its target by one blob plus its header.

  The ceiling bounds hodd's own memory use. `BasicPacker` assembles a pack in a
  `BytesList`, so a target approaching 4 GiB would let one pack hold that much
  memory. The ceiling matches `MaxPackSize`, the largest writer target that
  `New` in restic v0.20.0's `internal/repository/repository.go` accepts for
  `--pack-size`. This keeps hodd within the range stock restic writes and bounds
  the whole-pack reads of hodd's output.

  Stock restic can read larger packs. Its `Config` in `internal/restic/config.go`
  has only `version`, `id` and `chunker_polynomial`, so it ignores the pack sizing
  fields rustic and hodd store. The format limits are 32-bit blob offsets and
  lengths (`Index.store` in `internal/repository/index/index.go`) and a 16 MiB
  encrypted header (`readRecords` in `internal/repository/pack/pack.go`).

  For `check --read-data`, `Checker.ReadPacks` and `checkPackInner` in
  `internal/repository/checker.go` stream through a hashing reader and a 4 MiB
  buffered reader, decoding one blob at a time. Prune's `repack` in
  `internal/repository/repack.go` and restore's `fileRestorer.downloadBlobs` in
  `internal/restorer/filerestorer.go` use `streamPack` and `streamPackPart` in
  `internal/repository/repository.go`. They split ranges before adding a blob
  would make a range reach 32 MiB (twice `DefaultPackSize`), with at least one
  blob per range. Whole-pack reads through `Repository.LoadRaw` in
  `internal/repository/raw.go` are used by `cat pack` (`runCat` in
  `cmd/restic/cmd_cat.go`), `repair packs` (`runRepairPacks` in
  `cmd/restic/cmd_repair_packs.go`) and the debug-only `ExaminePack` in
  `internal/repository/debug.go`.
- The packer's pack writer (`blob/packer.rs`) writes and indexes one pack at a time and
  stops at the first error, so no pack write starts after one failed (upstream's readahead
  stages kept writing every queued pack). Only `Packer::finalize` saves the unfinished pack: a packer dropped without
  it (a backup failing elsewhere) discards the blobs still in its pipeline and the packs
  queued for writing, and waits for a write already in progress and its index entry.
  Both worker threads are joined (`finalize` and drop), so no pack write outlives its
  packer. `Packer` and `FileArchiver` are no longer `Clone`, and the pack id is hashed by
  the packer thread, not the writer. Packer and archiver construction is infallible, and
  packer and shared-indexer locks recover poisoned guards. Each packer alone decides
  whether a blob is already stored in this backup: a hash set of every id it admitted,
  kept across pack boundaries, replaces upstream's check of the current pack plus the
  shared indexer's set of written ids. Upstream left a window (a pack handed to the
  writer but not yet indexed) where a blob was stored twice, and its indexer set ignored
  the blob type, so a data blob with a tree blob's bytes (or the reverse) could be
  skipped although the index looks blobs up by type. A duplicate no longer triggers the
  pack-age flush, and an empty pack is never saved.
- A fatal error stops the backup promptly instead of after the whole source was read.
  One stop signal per archive (`Cancel`, `blob/packer.rs`) records the first fatal error
  where it happens (a pack write or indexing a written pack, compression, building the
  trees, the final index and snapshot writes) and is checked before every source entry
  is pulled, before each file is opened and each chunk read, by `Packer::add`, and at
  pack-write admission. Files stopped this way are not counted as source errors, and
  `Archiver::archive` returns the recorded error once every stage is joined; it saves no
  snapshot after a stop. Reads already under way finish before the archive returns the
  fatal error. Cancellation uses a typed stopped error (`ErrorKind::Stopped`).
- Replaced `pariter` and `crossbeam-channel` with scoped threads and bounded
  standard library channels. In `pipeline.rs`, each file reader or compressor
  reserves one slot before pulling input and announces it in input order.
  The slot stays occupied until ordered yield, even if later results finish
  first. Yield proceeds independently of further input. Each readahead holds
  one item at a rendezvous and stops on cancellation or a failed handoff.
  Packer ingress also uses a rendezvous. The pack writer queues one pack.
  Worker panics stop sibling stages and propagate with their original payload
  through the joins.
- Every parallel stage has a cap (`parallelism.rs`). The process logs the
  effective counts once. On hosts with at least four logical cores, up to
  three file readers and three data compressors run, a combined cap of six
  payload slots (fewer cores give fewer of each), plus one tree compressor.
  Each index stream or snapshot listing has up to four concurrent reads.
  A paused stream cannot starve another enumeration.
- Index streams deliver results in completion order through a rendezvous.
  Dropping a stream stops new claims, disconnects blocked sends and joins
  the outstanding reads and their coordinator. A worker panic terminates
  the stream with its payload, which the index reader resumes. Snapshot
  listings preserve listing order and stop claiming new reads after the
  first backend read failure is recorded.
- The parallelism caps apply within each process. NAS-wide request limits belong to
  server admission control, which can account for other clients and work still running
  after a client times out.
- No parent selection: the caller picks the parent. `Repository::archive` takes the
  parent snapshot (already read, e.g. by exact id with `Repository::get_snapshot`) or
  none. `ParentOptions` keeps only `skip_if_unchanged`, `ignore_ctime` and
  `ignore_inode`; its `group_by`, `parents` and `force`, `Repository::archive_with_parent`,
  `get_snapshot_from_str`, `get_snapshots_from_strs`, the `latest`/`latest~N` syntax and
  `SnapshotGroup`/`SnapshotGroupCriterion` are removed. (Upstream's selection silently
  skipped snapshot files it could not read, could return a placeholder snapshot or panic
  for a mixed list with `latest`, and dropped a named parent it could not read.)
- A backup has at most one parent, and records it in `parent`/`parents` only if its root
  tree was read: a parent whose root fails to load compared nothing, so the snapshot
  names no parent, every file is read, and `skip_if_unchanged` never skips it. (Upstream
  recorded the chosen parents whatever loaded, and with several parents compared
  `skip_if_unchanged` against the first root that loaded.) Directories without a parent
  tree still take part in the walk's frame stack, and a walk that closes a directory it
  never opened stops the backup with an internal error instead of dropping the entry.
- `serde_with` is built with its macros only; base64 fields (key files, node link targets
  and extended attributes) use our own adapter over `base64`, written padded and read with
  or without padding as before. This keeps chrono, which `serde_with`'s `alloc` feature
  names, out of `Cargo.lock`.
- Checked range reads and buffered writes carry a typed file request. Indexes,
  snapshots and packs requested with a tree blob type can fill the cache.
  Buffered whole-pack reads can reuse an existing verified copy. Streaming whole
  reads and unchecked ranges bypass the cache, and removal evicts any eligible copy.
- Pack age uses a monotonic timer so wall-clock changes do not affect pack rotation.
  The pack and index ages are checked on admission, not by a timer. The summary's
  `backup_duration` (from `Archiver::new`) and `total_duration` (from the start of the
  archive operation, a new `started` argument of `Archiver::new`) are monotonic elapsed
  times, not differences of wall-clock readings; `total_duration` is no longer measured
  from the snapshot `time`.
  Source iterators return scan failures with a required logical path, which the
  archiver passes to the backup diagnostics.
- `RusticTime` writes `Timestamp`s (node `mtime`/`atime`/`ctime`, index `time`) in UTC
  instead of the system zone, so tree bytes and ids do not depend on the host's zone or
  DST. restic writes the local offset but reads any. `ZonedDateTime` fields (snapshot
  times, key `created`) still carry the offset they were built with.
- Updated to jiff 1.0's `ZonedDateTime` API for zoned timestamps and bumped `enum-map`
  to 3.1.0 and `rstest` to 0.29.1.
- zstd comes from `mzstd`, a safe Rust port whose single-threaded encoder writes the
  bytes of zstd 1.6.0, instead of the `zstd` bindings to the C library. No C is compiled
  for compression. The parsed config carries the checked `mzstd::Level`, so writes never
  validate a level.
  Compressor and decompressor state is reused per thread instead of built per call and
  per frame.
- Concurrent metadata decoding has a budget: each enumeration may hold 512 MiB of
  decompressed buffers at once, through JSON parsing. A file that fills its reader's
  share discards its partial output and retries alone, under the unchanged per-file
  format ceiling. Stored input, codec scratch and parsed objects are outside the budget.
  Closing an enumeration cancels readers waiting for budget, including those queued for
  an exclusive retry, so they decode nothing more.
- `init` writes the key before the config, restic's order, so an interrupted init can be
  retried: with the same password it reuses the key already written. Run one initializer
  at a time per repository.
- A cache root that is a symlink or reparse point is refused, and stale-temp cleanup
  walks pinned directories, never follows links and (on Linux) never crosses a mount,
  so it cannot reach a local repository's files through an alias.
- Removed `rand`. Keys, nonces, salts, random IDs and Rabin polynomials draw from one
  OS CSPRNG through `getrandom`, and an entropy failure is an error returned to the
  caller. Rabin polynomial selection keeps restic's degree-53 irreducibility rule.
  Chunker tests use a deterministic in-tree generator with a fixed byte order.
- Removed `tempfile` and `proptest`. The local backend and the cache write atomically
  through same-directory `<stem>-tmp-<random>` files with 128 bits of OS randomness,
  created exclusively, synced before publication and cleaned up on failure; local writes
  keep the Unix directory-chain sync and Windows write-through publication. Cache startup
  removes `<id>-tmp-*` leftovers in cache shards after 24 hours. Leftovers in a local
  repository are left alone, since the same prefix can belong to a live restic writer.
  Tests use owned scratch directories from the workspace's `hodd-test-fixture` crate
  (under the checkout's gitignored `data/test-scratch`), and the former property tests are explicit edge cases plus deterministic byte
  vectors that report their seed and length on failure.
- A successful read whose byte count differs from the stat size (the file changed while
  being read) is reported through the backup diagnostics; the node records the bytes
  read, as before.
- Per-entry backup diagnostics have their own sink, `BackupDiagnostics`, a required
  argument of every archive entry point with no default method bodies: a skipped entry
  (scan or archival stage, under the file's own path rather than its directory) and a
  changed file length. They no longer travel through the progress traits, whose default
  bodies logged them; `RusticProgress` keeps only progress, `ProgressType`,
  `HiddenProgress` and `is_hidden` are gone, and the archiver takes no progress. A file
  entry without a reader, or whose path does not end in its node's name, stops the
  backup with an internal error instead of being counted as a skipped file, even when
  its parent matches.
- The library writes no `info!`: its trace lines (password check, cache location,
  parent choice, init, parallelism, progress titles) are `debug!`. What an operator
  needs is returned or reported through a sink.
- `ExtendedAttribute` is re-exported from `hodd_repo::repofile`, so a source can build
  node attributes from raw bytes; the serializer keeps restic's base64 form.
- Encryption is in-tree AES-256-CTR plus Poly1305-AES (`crypto/aespoly1305.rs`) on the
  maintained `aes`, `ctr` and `poly1305` crates, replacing `aes256ctr_poly1305aes`. The
  counter is 128-bit big-endian like Go's `cipher.NewCTR`; the old crate's 64-bit counter
  wrapped without carrying and diverged from restic when a nonce's low 64 bits overflowed
  within a blob. restic's own test vectors pin the output.
- The `rustic_cdc` 0.3.1 Rabin rolling hash and polynomial code is in-tree
  (`chunker/rolling.rs`, MIT, `LICENSE-rustic_cdc`) with a fixed 64-byte window. The
  arithmetic is unchanged, and the chunker snapshot tests pin the boundaries.
- Removed `derive_more`, `strum`, `derive_setters`, `hex` and `serde-aux`. `Display`,
  `Deref`, `From`, `FromStr` and the constructor for `Id`, the id newtypes, `BlobType`,
  `FileType`, `NodeType` and `Chunker` are written by hand with the same output. `Id`
  encodes and decodes hex itself (`hex.rs`), accepting either case, and serializes as
  before. Only the setters hodd uses remain (`KeyOptions::hostname`,
  `SnapshotOptions::host` and `command`, `BackupOptions::dry_run`). A local helper in
  `node.rs` maps null node fields to their default.
- Removed `integer-sqrt`, `rayon`, `cachedir` and `lockable`: std `isqrt` and
  `sort_unstable`, an in-tree `CACHEDIR.TAG` writer, and an in-tree keyed lock
  (`backend/keyed_lock.rs`). Index sorting is now single-threaded, so no stage runs on an
  uncapped thread pool.
- Removed `binrw` and its derive macros. The hand-written pack header codec keeps
  restic's entry tags, little-endian lengths and raw 32-byte IDs, and cannot fail.
  Pack headers are only ever written, so there is no decoder.
