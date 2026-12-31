# hodd-repo

Restic-format repository access for hodd. hodd hard-forked rustic: this crate is ours and
does not track upstream.

## Provenance

- The repository core is based on `rustic_core` 0.14.0 as published on crates.io (upstream
  monorepo `rustic-rs/rustic_core`, path `crates/core`, commit
  `bf1de630bd2e9b3bc82b0b481c12a009f9e07874`).
- The local backend in `src/backends/local.rs` is based on `rustic_backend` 0.8.0
  as published on crates.io (same commit, path `crates/backend`).
- The Rabin rolling hash and polynomial code in `src/chunker/rolling.rs` come from
  `rustic_cdc` 0.3.1 (MIT, `LICENSE-rustic_cdc`).

Copyright the rustic-rs team, licensed Apache-2.0 OR MIT (`LICENSE-APACHE`, `LICENSE-MIT`
in this directory, copied from upstream). hodd's changes are under the same terms.

## Scope and verification

- The crate writes backups, lists snapshots and provides tree lookup. Stock restic
  handles restore and maintenance. The caller supplies the backup source and chooses
  the local backend or its own backend implementation. `Repository::new` takes the
  shared write-backend handle directly.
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

- The optional `bench-harness` feature drives the production archiver and packers with
  a synthetic source and a counting backend. Each run starts with an empty index
  and no parent, and calls the archiver directly; the `unchanged` scenario then archives
  the source again over the index it wrote. Every run fails if the pipeline held more
  payload or pending index entries than `parallelism/budget.rs` allows, and `stalled`
  checks each queue slot the budget counts.

- Tests use named cases, ordinary tables, a scripted backend that records calls in
  arrival order and runs callbacks independently, and plain-text tree and chunk
  fixtures. The workspace's `hodd-test-fixture` crate provides owned scratch directories
  under `data/test-scratch`. Deterministic byte vectors report the seed and length on
  failure.
- Stock restic inspects private fixtures with `cat` and `list` between writes.
  The helper omits the lock wait for those reads. The rewrite test reads each
  ancestor once per snapshot and checks its metadata and subtree together.

## Nodes and snapshot metadata

- The source gives every directory, those above the selected backup paths included.
  `TreeIterator` no longer makes up missing ones: an entry whose directory is not open
  stops the backup with an internal error.

- `ReadSourceEntry::synthesised_directory` is the entry for a directory the source could not
  read. It has mode 0755 and no times. Unix backups record the backup process's effective
  user and group IDs for it so stock restic can restore it where UID and GID 0 are unmapped. It
  carries no user or group name. It has no inode, and that is the record: a nonzero inode
  means that a directory's metadata was read from a real one. Without one that is not known, so a
  restore must leave the metadata of an existing directory alone. A real
  directory whose id is recorded as zero loses out by this. An attribute that said it outright
  would make stock restic warn on every restore.

- `Node::generic_attributes` carries restic's generic attributes, including Windows
  security descriptors and file attributes. Node comparisons include it between `meta`
  and `content`.

- Trees are written with the bytes stock restic would write for the same nodes:
  restic's field order and defaults, its zero time for a missing timestamp (which reads
  back as missing), dates before the year 0 moved into it, and Go's quoting of names and
  JSON strings. `restic rewrite` refuses a snapshot otherwise, and `restic repair
  snapshots` replaces it. Which characters Go quotes depends on its Unicode version, so
  `scripts/go-printable.py` reads them from the pinned restic. The `restic_rewrite` test
  checks all of this against that release.

- Restic JSON uses serde attributes and in-tree adapters for time strings and base64.
  The base64 adapter writes padding and accepts input with or without padding.

- Byte counts use in-tree IEC formatting. Repository errors own their strings and
  vectors.

- Snapshot creation accepts a host, command and tags and takes its time from the clock.
  Stored label, description, time and retention metadata still decode from existing
  snapshots. `SnapshotFile::from_options` leaves an unset host or command empty. It
  never fills in the user name and ids, which restic takes from the user running the
  backup.
  `SnapshotFile` has no equality or order: upstream's compared only the time, which two
  snapshots can share.
  Snapshot, summary and pack times come from one
  crate-private `now_utc`, the wall clock in UTC rather than `ZonedDateTime::now`'s system
  zone, and `SnapshotSummary::default` samples it once for both start and end.

## Initialization and credentials

- `Repository::init` takes a password and validates the new config before publishing
  the key, then the config. It refuses an existing config or snapshot files. An
  interrupted init can resume with the same password if exactly one usable key
  remains and there are no index or pack files. Both publications use
  `WriteBackend::write_new`, which accepts an existing file only when its bytes
  match. The key comes first because a config whose key was never stored can be neither
  opened nor resumed. Restic's development tree writes the config first, so that of two
  inits at once the loser leaves no stray key. Here `init` lists the keys again before and
  after writing its own, which narrows that race and does not close it. Run one initializer
  at a time per repository.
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
  into it. scrypt is hodd's own (`scrypt/`, the package `hodd-scrypt`) instead of the
  `scrypt` crate, which frees its work memory unwiped and aborts the process if it cannot
  reserve it. hodd's wipes that memory, and if it cannot reserve it, the key search ends
  with an error. A process runs one derivation at a time. Key-file plaintext and base64
  buffers are zeroized, and AES, CTR and Poly1305 state is scoped to each operation. The on-disk key format is unchanged.
- `open` reads the config once and tries up to 16 listed key files until one holds
  the master key the config authenticates under. If none of those does and the limit
  left keys untried, the search reports C006 and the untried count. Key files that
  cannot be used whatever the password (misnamed, not JSON, a key derivation function other than scrypt, a salt other than 64 bytes, `N` not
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
  limits, which are in `hodd_scrypt::Params`.
  Append-only protection depends on the backend (for example rest-server with
  `--append-only`), not on any config field. Local content-addressed writes publish
  without replacing existing files: an identical regular file under the expected name
  makes a retry succeed, a conflicting occupant returns FILE_EXISTS. On hodd's
  REST backend a failed `write_bytes` also succeeds if the file reads back identical,
  unless the server reported a failure of its own, and different bytes are an error
  without that code. Only a 200 confirms a write there. Any other reply that is not an
  error status, such as a 202, fails it without a retry or a read-back.
- Keys, nonces, salts, random IDs and Rabin polynomials draw from the OS CSPRNG
  through `getrandom`. Entropy failures are returned to the caller. Rabin polynomial
  selection follows restic's degree-53 irreducibility rule.
- Encryption is in-tree AES-256-CTR plus Poly1305-AES (`crypto/aespoly1305.rs`) on the
  maintained `aes`, `ctr` and `poly1305` crates, replacing `aes256ctr_poly1305aes`. The
  counter is 128-bit big-endian like Go's `cipher.NewCTR`; the old crate's 64-bit counter
  wrapped without carrying and diverged from restic when a nonce's low 64 bits overflowed
  within a blob. restic's own test vectors pin the output.

## Repository configuration and chunking

- Retained `ConfigFile::is_hot` for existing repositories and reject hot-only configs on
  open. Retained the `jiff` re-export for hodd's existing callers.
- `ConfigOptions` is the typed init API. Init creates a version 2 repository. hodd uses
  the defaults. Verification and interop tests can override compression and data-pack
  sizing, and crate tests can override chunking. Open still decodes supported settings
  from existing configs. Key files still decode username and creation time.
- The stored `ConfigFile` is only the wire form. `RepoConfig::parse` is the one rule for
  a usable config and the only way to the settings the crate uses (`Repository::config`
  returns a `RepoConfig`): not hot-only, version 1 or 2, a version 2 compression level
  zstd accepts (version 1 compresses nothing whatever the field says), a chunker
  polynomial stock restic's `LoadConfig` accepts (irreducible), of degree 8 to 56 for the
  Rabin chunker, chunk sizes the chunker can use, and nonzero pack sizes and size limits.
  Every default is resolved there once. `open` refuses a config failing it, and `init`
  parses the config `ConfigOptions::apply` built before writing anything, so it never
  publishes one `open` would refuse. `chunker_polynomial` is a `u64`, read from its hex
  string with Go's `ParseUint` rules (no sign or prefix).
- The Rabin rolling hash uses a fixed window to preserve restic chunk boundaries.
  Golden chunk fixtures pin those boundaries.
- The Rabin iterator constructs the rolling hash from the same window definition used
  for validation and prefill. The window stays at 64 bytes for existing chunk boundaries.
- `ChunkerParams::for_backup` makes the one `DataChunker` of a backup, which owns the Rabin
  tables of the repository polynomial and lends them to every file. Upstream builds them
  again for each file, which takes longer than chunking a small file.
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
- Trees are read as `StoredTree`, apart from the `Tree` that backups write. Upstream
  decodes a tree in one call, so one node it does not understand loses the directory.
  Here each entry is decoded on its own, and one of an unknown type, with a damaged field
  or with a name the host cannot represent is rejected alone. Entries that share a native
  name are all rejected, since nothing says which one is meant. Unique names in another
  order than restic's are accepted: hodd only looks entries up by name.
- `NodeType::to_link` returns `None` for a node that is not a symlink instead of
  panicking.
- Config size options share a checked conversion with field-specific diagnostics,
  reported as invalid input.
  Packed blob statistics widen the stored length already checked for the index.
- The hodd worker sets the snapshot's producer version from the executable package version.
  The library leaves the producer field empty by default. Error text identifies hodd and
  carries no default upstream documentation or issue destination.

## Verified reads and diagnostics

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
- Crypto framing sizes are shared through `crypto::{NONCE_LEN, MAC_LEN, OVERHEAD}` across
  encryption, decryption, and pack accounting. Short-input diagnostics refer to the
  missing nonce or framing overhead without embedding a second numeric size.
- Reads are checked against ids, as restic does: every repository file except the config
  must hash to its id (error code C004), and every blob's plaintext to the blob id (C005).
  Bytes from the store that fail are read once more, whole files and blobs alike, in case
  they were damaged on the way: the backends' own retries cover only failed transfers. A
  second read that succeeds is reported as a recovered read. A failed fetch is not
  repeated, nor is a range of a pack that matched its id. The config has no id to check
  and is read once. After a pack failed both whole reads of a cache fill, later fills
  read it once each until one succeeds.
  A whole encrypted file (internal `get_file_at_most`, `read_encrypted_full`) that was read but cannot be
  decrypted, decompressed or parsed is C009, and its errors name the file. A blob that
  cannot be decrypted, or decompressed to the length its index entry gives, is C013, as is
  an entry too short to hold an encrypted blob. The cause below it can carry C001.
- Blob reads do not trust the index's sizes before the id check: the local backend and
  the cache refuse a range past the end of the file before allocating for it (a cache
  copy that is too short is replaced from the store), and a compressed blob decodes only
  up to one byte past its `uncompressed_length`, without reserving that length up front.
- Compression uses the Rust zstd implementation from `mzstd`. The parsed config
  carries the checked `mzstd::Level`. Compressor and decompressor state is reused per
  thread.
- A compressed whole file (index, snapshot, config) decodes to at most 16 GiB, restic's
  own zstd decoder limit; past it the read fails (C009 through `read_encrypted_full`), and
  writing a compressed file larger than that is refused.
- Concurrent metadata decoding has a budget: each enumeration may hold 512 MiB of
  decompressed buffers at once, through JSON parsing. A file that fills its reader's
  share discards its partial output and retries alone, under the unchanged per-file
  format ceiling. Stored input, codec scratch and parsed objects are outside the budget.
  Closing an enumeration cancels readers waiting for budget, including those queued for
  an exclusive retry, so they decode nothing more.
- Repository decoding errors distinguish damaged stored data (`ErrorKind::RepositoryDamage`)
  from internal failures while preserving stable operator error codes. A range past the
  end of its file is such damage (C012), not a backend failure: the file is cut short or
  the index is wrong. hodd's REST backend reports it when a `206` or `416` reply states a
  file length that ends before the last byte asked for. Index loading requires every
  listed index to be readable.
- `get_all_snapshots` returns a `SnapshotListing`: readable snapshots alongside files whose
  bytes failed verification or decoding (C004, C009), reported in `unreadable` with their
  errors instead of failing the listing, while a file the backend cannot deliver still
  fails it. Lookups by id stay strict. The
  filtered and incremental listing variants (`get_matching_snapshots`,
  `update_all_snapshots`, `update_matching_snapshots`) are removed.
- Removed prefix-ID resolution, snapshot batch lookup and incremental refresh, and the
  generic repository listing, reading and streaming wrappers. Exact snapshot reads
  and bounded index streaming remain in use.
- Removed spinner progress and deprecated ID, time and string-list helpers. Pack IDs
  use the same incremental SHA-256 over the same byte sequence as whole-file
  verification. Backends now implement `WriteBackend::create` explicitly.

## Local storage and cache

- `LocalBackend::new` accepts native paths through `Into<PathBuf>`, including
  non-Unicode paths. The backend's location string is for diagnostics.

- `Repository::open_with_read_warnings` takes a per-open, thread-safe `ReadWarningSink`.
  Successful fallback to another indexed pack copy or from an unusable cached copy to
  the store sends a warning to that sink. A configured cache that fails to initialize
  sends its path and cause to the sink, and the repository proceeds without a cache.
  Best-effort cache-write failures log the file and error and send a countable event
  through the same sink. The plain `open` logs recovered reads and cache initialization
  failures.
- The cache serves a copy only if it passes the read check; a failing copy is replaced by
  a checked read from the store and is not deleted by that read. Listing and index-based
  eviction can still remove a copy another process published concurrently, and a file
  already missing at removal counts as removed. `CachedBackend::write_bytes` verifies a
  content-addressed file against its id before the store write, and caches an eligible
  file only after the store write succeeded. Unchecked partial reads
  bypass the cache. A cached range miss (`read_partial_checked`) streams the whole pack
  through its hash into a temporary cache file via `ReadBackend::read_full_into`, keeping
  only the requested range in memory with the local and REST backends. The file is
  published only if the pack hashes to its id. Buffered full reads require a stored-size
  ceiling. Each file type has one stored-size ceiling, `FileType::max_stored`, and every
  whole-file read of a typed file is bounded by it: opening the config, exact snapshot
  reads (`get_snapshot` takes no ceiling from its caller), index and snapshot
  enumeration and the password key search. A listed size can only tighten it.
  Enumeration lists sizes and bounds each read by them; a file over its bound is
  reported as unreadable rather than ending a snapshot listing. Snapshot listing
  uses the metadata decode budget, keeps every readable snapshot, and retains up to
  20 unreadable-file diagnostics with a count of the remainder. Metadata saves and
  `init`'s key and config enforce the same ceiling before publishing, so whatever hodd
  writes it also reads back. The key search reports keys over either bound through
  the same path as other unusable keys. The default `read_full_into` buffers a bounded
  amount; local and REST stream directly.
- Centralized local repository and cache paths (`backend::layout::RepoLayout`) while
  preserving the restic on-disk layout and existing cache directory structure. The disk
  cache defaults to off and is enabled with the `RepositoryOptions::cache_dir` builder.
  `RepositoryOptions` is not serializable: nothing stores or transmits it. Buffered full reads can reuse verified cached packs, and
  pack listings evict stale cached copies.
- Checked range reads and buffered writes carry a typed file request. Indexes,
  snapshots and packs requested with a tree blob type can fill the cache.
  Buffered whole-pack reads can reuse an existing verified copy. Streaming whole
  reads and unchecked ranges bypass the cache, and removal evicts any eligible copy.
- Local and cached range reads share the same bounds check. The decrypt backend takes
  its compression and write-verification settings from the repository config at
  construction. `extra_verify` checks prepared bytes before upload. Even a successful
  `write_new` can rest on a server acknowledgement if read-back failed. Neither
  establishes that a replacement can be read from storage. Opening the config decrypts it directly with the key.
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
- On Unix a local write syncs its directory after the rename. Before a backend's first
  write into a directory it checks the directory and syncs each one above it up to the
  repository root, whoever created them. It repeats that only if the directory goes
  missing. The cache remembers its checked shards the same way
  (`backend::layout::PreparedDirs`). `create` syncs the new layout and the root's
  ancestors. So a written file survives a power loss provided the repository root's own entry is durable,
  as it is after `create`. A local write no longer creates the
  repository root, only a missing type or shard directory. On Windows the local backend
  and the cache publish with a rename issued on a write-through handle reopened from the
  temporary file's own handle in `durable`, which NTFS documents as
  flushed before returning. Windows documents no directory flush, so there nothing makes a
  newly created directory durable, nor the entry of an identical file another writer
  published that a no-replace write accepts. Windows tests exercise NTFS file visibility,
  including a destination beyond MAX_PATH. They do not simulate power loss or
  establish crash durability for mapped drives or shares.
  `LocalBackend::remove` unlinks without a directory sync. A released lock can return
  after a crash, so removal has no durability guarantee.
  Matching parent files relies on the source serving the same logical bytes
  across transparent compression and deduplication changes.
  The cache does not sync directories: a lost cache file is fetched again.
  The crate denies unsafe code by default, with scoped allowances for platform calls
  in `durable`, cache cleanup in `backend::layout` and the Windows opens relative to a
  directory handle in `relative`, which `hodd-source` uses too.
- `hodd_repo::durable::TempFile` handles temporary-file creation, cleanup and
  publication. It creates a file exclusively beside its destination, using a caller
  prefix followed by 32 lowercase hex digits, and retries collisions. The default
  Unix mode is `0666` subject to the umask. Dropping an unpublished temporary closes
  and removes it. The cache reports a failure of that to its warning sink; elsewhere it
  is logged. The local backend and cache use
  `AtomicFile` as a wrapper over `TempFile` with names of the form
  `<stem>-tmp-<random>`. They publish through `TempFile::commit`,
  which syncs the file and supports publishing without replacing an existing target.
- Status, journal and password writes use `TempFile::replace_durably`. The password
  uses `TempFile::create_with` for private access. `replace_durably` syncs the file
  before renaming, then syncs the parent on Unix or uses a write-through rename by
  handle on Windows. It requires a plain destination name outside the temporary
  prefix and distinguishes publication failure from a Unix directory sync failure
  after publication. These writers call `durable::remove_leftovers` under their
  respective locks to sweep regular files with the exact temporary name pattern.
- On Unix, `durable::sync_dir` and `durable::sync_up_to` sync the local backend's
  directories directly. An empty path syncs the current directory.
- A cache root that is a symlink or reparse point is refused, and stale-temp cleanup
  works from open directory handles. Links above the cache root are followed, as by every
  cache access. Below it the cleanup never follows a link and (on Linux, through
  `openat2`) never crosses a mount, so it cannot reach a local repository's files through
  an alias. Where `openat2` is missing it is skipped with a warning. On Windows it holds
  no directory against other processes' renames.
- Opening the cache evicts, best effort, temporary files of killed writers older than a
  day (`<id>-tmp-*` in the shard folders of its type folders, skipping folders that are
  symbolic links and never removing a link). It does not coordinate with writers: one
  idle on its temporary file that long loses that cache fill. This is eviction of
  unpublished temporaries, distinct from the rule above that a failed check never deletes
  a cache entry. A backup never removes temporary files from a repository.
  `LocalBackend::leftover_uploads` finds those that killed hodd, restic and rest-server
  uploads left, and `hodd maintenance --apply` deletes them in its offline window.
  Cache writes create the type folder then use the same shard check as the local backend, so they reject shard links and uppercase shard spellings that strict listing
  rejects. Cache purges attempt every file removal and return the collected failures after
  the pass, so one undeletable cache file does not prevent later evictions. Atomic cache
  temp-file writing and stale-temp recognition share the same infix and id-hex length;
  the recognizer test uses a filename produced by `AtomicFile`.
- `BytesList::reader` borrows the list and is public. Each call reads the content from its
  start, so hodd's REST backend sends a pack again after a lost reply or a redirect without
  a copy of it in one piece. A read fills its buffer across the blobs, and
  `BytesListReader::next_is` compares a read-back with them in place.
- `Repository::lock` takes a shared restic lock (`FileType::Lock`, `LockFile`), which upstream
  does not have. `RepositoryLock` refreshes, confirms and releases it, and can prove that the repository was
  locked without a gap: a new lock file takes over only after one listing showed both, and each file is sent
  once, so a removed one does not return. It needs a backend that does not retry. As in
  restic, an exclusive lock of any age refuses, an empty lock file is ignored, and one that
  cannot be read is an error. Locks of others are never deleted.
- After a successful index load, `Repository::to_indexed_ids` evicts packs cached before
  the load that no index file names, as restic does. Live, delete-marked and recover-marked
  references all preserve cache entries. `OpenStatus` retains the disk cache for this
  best-effort eviction. Cache directories for other repository IDs are kept because
  several repositories can share a cache root and may be in use concurrently.
- The worker's manifest check reloads the index on its existing repository with
  `Repository::to_indexed_ids` after archiving, using the already authenticated config.

## Index loading and blob lookup

- Index streams deliver results in completion order through a rendezvous.
  Dropping a stream stops new claims, disconnects blocked sends and joins
  the outstanding reads and their coordinator. A worker panic terminates
  the stream with its payload, which the index reader resumes. Snapshot
  listings preserve listing order and stop claiming new reads after the
  first backend read failure is recorded.
- Blob storage uses two indexed slots in tree-then-data order.
- `IndexedIdsStatus` holds tree locations, and data blob IDs with plaintext lengths. Tree
  lookup uses the locations, and parent reuse adds up the lengths. Data deduplication
  decides by ID alone. A chunk whose length the index has wrong is still not stored again,
  since a reader may take the wrong entry first. `BackupDiagnostics::index_length_mismatch`
  reports each file with such chunks.
- Tree blobs of packs a pruner marked (`packs_to_delete`, `packs_to_recover`) are kept
  apart from the index and serve only to read a backup's parent trees
  (`ReadIndex::get_marked_trees`, tried after every live copy failed), so a pack rustic
  prune marked does not force a full re-read below it. `get_ids` and `has` stay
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

## Archiving and parent reuse

- `Parent::is_parent` (`src/archiver/parent.rs`) requires equal `device_id` values,
  including zero, for every node type. Upstream ignores `device_id`. A different device
  id prevents reusing the parent node, even when file ids, sizes and timestamps match.
- A parent-matched directory is no longer assumed present: `backup_tree` still writes the
  rebuilt tree when the index lacks it. When a backup fails to read every live copy of a
  parent tree, each later emission of that id is written again although the index lists it.
  Backups retain up to 64 MiB of rebuilt tree payloads to repair trees found unreadable
  later in the same run: an emission skipped before the failure was met is written
  from its retained bytes, or else from a marked-pack copy's bytes if one read;
  the snapshot records any trees left unrepaired, and the backup warns that its tree
  still references them. Trees never read during the backup are trusted to the index, like
  data blobs; finding those is a repository check's job. A matched directory node
  without a subtree counts as new instead of panicking.
- `ListedTrees` (`src/archiver/listed_trees.rs`) owns this. It keeps one bit for each tree
  entry of the loaded index, set while the snapshot relies on a listed copy, since a live
  read can fail after the tree was skipped. A failed lookup travels with the directory whose
  parent search met it, so a repair depends only on the order of the walk. The bytes of a
  marked copy are used or dropped when that directory reaches the tree archiver, because any
  later emission of a failed tree is written from its rebuilt bytes.
- Backups record the number of distinct unrepaired tree references in
  `summary.unrepaired_trees` and mark affected snapshots with `hodd-unrepaired-trees`. The
  count is omitted when zero.
- `BackupOptions::expected_files` names files by tree path and size. The tree archiver
  ticks off those it adds, and the summary records `expected_files` and
  `expected_files_missing`, each omitted when zero. Restic drops both in a rewrite, like
  hodd's other counts.
- `Repository::prepare_archive` loads the comparison parent's root tree before anything is
  written, and `PreparedArchive::run` archives. Its `ParentOutcome` says whether the root
  could be read and holds the two counts below, also when the archive fails.
  `PreparedArchive::parent_counts` lets the caller read them while it runs. Snapshot
  summaries count parent tree lookups that could
  not read and decode a live copy (including lookups recovered from a marked pack) and
  parent nodes that could not be used: entries rejected in each parent tree loaded,
  directories without a subtree, and files whose content list is absent, names a blob the
  index lacks or does not add up to the file size. hodd reports these as recovery warnings.
  A tree below the root that was read but does not decode is also reported by directory
  through `BackupDiagnostics::parent_tree_undecodable`. Unrepaired tree references are
  the separate count above and keep the `hodd-unrepaired-trees` tag.
- `Repository::archive` requires at least one backup root; the `as_path` and `no_scan`
  options and the backup size pre-scan were removed, as was `ReadSource::size`, which
  only the scan used.
- The backup roots come from the source: `ReadSource::roots` declares the logical roots
  its entries walk, and the archive takes the snapshot's `paths` from it rather than from
  a separate argument, so the two cannot differ.
- The index entry of an uncompressed blob omits `uncompressed_length`, as restic's does.
  Upstream writes `null`, which restic's development index decoder refuses. A missing,
  `null` or zero value reads as uncompressed. A private flat record in `indexfile.rs` states
  the fields of a blob entry, where upstream flattens `BlobLocation` into it: serde buffers a
  flattened record, which slowed index parsing. Hexadecimal IDs decode through a lookup
  table, which also sped up parsing an index, with an ID for every blob.
- `BlobLocation` ordering compares offset, stored length and uncompressed length, matching
  equality.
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
  queued for writing, and waits for a write already in progress and its registration
  with the shared indexer. On a stopped backup the archiver joins both pack writers and
  attempts to save the pending index entries for packs already written before it
  returns the original error; if that save fails, the returned error says so.
  Both worker threads are joined (`finalize` and drop), so no pack write outlives its
  packer. `Packer` and `FileArchiver` are no longer `Clone`, and the pack id is hashed by
  the packer thread, not the writer. Packer and archiver construction can fail if a
  worker thread cannot start. Packer and shared-indexer locks recover poisoned guards. Each packer
  alone decides whether a blob is already stored in this backup: a set of every id it admitted,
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
  snapshot after a stop (it does save the index, as above). Reads already under way finish before the archive returns the
  fatal error. Cancellation uses a typed stopped error (`ErrorKind::Stopped`).
  `BackupOptions::cancellation` takes a public `ArchiveCancellation` handle that sets
  the same flag from outside, checked before the archive starts and again after the
  index is saved, before the snapshot write.
- The pipeline uses scoped threads and standard library channels. Each channel is bounded,
  or what enters it is.
  In `pipeline.rs`, each file reader or compressor
  reserves a place before pulling input and announces it in input order.
  The place stays occupied until ordered yield, even if later results finish
  first. The compressors have one place each, in common, since a result is a stored blob. The file
  readers share a window of many (`FILE_WINDOW_ITEMS`, `FILE_WINDOW_BYTES`): their results
  hold no content, so a reader leaves one there and goes on past directory markers, reused
  files and short files behind a long file, until the window is full.
  Yield proceeds independently of further input. Each readahead runs its
  input on a thread of its own and stops on cancellation or a failed handoff.
  The source walk and the match against the parent, which reads the parent's trees,
  each run in one with a short queue (`WALK_QUEUE`), so that they overlap each other and
  the file reads. `MAX_UNOPENED_ENTRIES` is the most entries of a source that wait to
  be opened. Every other readahead holds one item at a rendezvous.
  Packer ingress also uses a rendezvous. The pack writer queues one pack.
  Worker panics stop sibling stages and propagate with their original payload
  through the joins.
- `parallelism.rs` sets the caps for file readers, data and tree compressors,
  and concurrent index and snapshot reads. The process logs the effective counts
  once. Each enumeration has its own read workers, so a paused stream leaves
  another enumeration free to proceed.
- The parallelism caps apply within each process. NAS-wide request limits belong to
  server admission control, which can account for other clients and work still running
  after a client times out.
- The caller supplies the parent snapshot by exact id or passes none. Upstream's
  parent selection, grouping and `latest`/`latest~N` syntax are absent. Parent matching
  compares mtime and ctime, including whether each timestamp is present, and compares
  inodes when both are nonzero. Processed bytes count regular files only. A successful
  backup writes a snapshot even when its tree matches the parent. Dry runs suppress
  repository writes.
- A backup records its parent in `parent`/`parents` only if the parent's root tree was
  read. If the root cannot be loaded, the backup reads every file and records no parent.
  Directories without a parent tree still take part in the walk's frame stack. A walk
  that closes a directory it never opened, or ends within one, stops the backup with an
  internal error. The test compares the error kind and the full log message so that
  enabling backtraces does not make the result depend on the call site.
  A file that fails keeps its place in the stream, so it cannot take the beginning or
  end of a directory with it.
- Pack age uses a monotonic timer so wall-clock changes do not affect pack rotation.
  The pack and index ages are checked on admission, not by a timer. The summary's
  `backup_duration` (from `Archiver::with_cancel`) and `total_duration` (from
  `Repository::prepare_archive`, a new `started` argument of `Archiver::with_cancel`) are monotonic elapsed
  times, not differences of wall-clock readings; `total_duration` is no longer measured
  from the snapshot `time`.
  Source iterators return scan failures with a required logical path, which the
  archiver passes to the backup diagnostics.
- The timestamp adapter writes `Timestamp`s (node `mtime`/`atime`/`ctime`, index `time`) in UTC
  instead of the system zone, so tree bytes and ids do not depend on the host's zone or
  DST. restic writes the local offset but reads any. `ZonedDateTime` fields (snapshot
  times, key `created`) still carry the offset they were built with.
- A read file node's size is the number of bytes read (`src/archiver/file_archiver.rs`),
  as in restic. Upstream kept the source's stat size, which disagrees with the content
  when the file changes between stat and read.
- A successful read whose byte count differs from the stat size (the file changed while
  being read) is reported through the backup diagnostics; the node records the bytes
  read, as before.
- Per-entry backup diagnostics have their own sink, `BackupDiagnostics`, a required
  argument of every archive entry point: a skipped entry (scan or archival stage, under
  the file's own path rather than its directory), a changed file length, a wrong chunk
  length in the index and a parent tree that does not decode. Each sink must
  implement all four methods. The progress layer that used to carry the first two is gone entirely (`Progress`, `RusticProgress`, `ProgressBars`, `NoProgressBars`,
  `Repository::new_with_progress`); hodd showed no progress, and `Repository::new`
  cannot fail. A file
  entry without a reader, or whose path does not end in its node's name, stops the
  backup with an internal error instead of being counted as a skipped file, even when
  its parent matches.
- The library writes no `info!`: its trace lines (password check, cache location,
  parent choice, init, parallelism) are `debug!`. What an operator
  needs is returned or reported through a sink.
- `ExtendedAttribute` is re-exported from `hodd_repo::repofile`, so a source can build
  node attributes from raw bytes; the serializer keeps restic's base64 form.
- Removed `derive_more`, `strum`, `derive_setters`, `hex` and `serde-aux`. `Display`,
  `Deref`, `From`, `FromStr` and the constructor for `Id`, the id newtypes, `BlobType`,
  `FileType`, `NodeType` and `Chunker` are written by hand with the same output. `Id`
  encodes and decodes hex itself (`hex.rs`), accepting either case, and serializes as
  before. Only the setters hodd uses remain (`KeyOptions::hostname`,
  `SnapshotOptions::host` and `command`, `BackupOptions::dry_run`). A local helper in
  `node.rs` maps null node fields to their default.
- Index sorting uses single-threaded `sort_unstable`. The cache writes
  `CACHEDIR.TAG` and coordinates access with an in-tree keyed lock
  (`backend/keyed_lock.rs`).
- The pack header encoder writes restic's entry tags, little-endian lengths and
  raw 32-byte IDs. The crate locates blobs through the index.
- The snapshot summary test checks that zero unrepaired tree counts are omitted
  and default to zero when read back.
- The Windows node tests round-trip the raw nodes of a stock restic tree captured
  on Server 2022, alongside a transcribed fixture with non-UTC timestamps.
