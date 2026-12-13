# Design hunt: repo-storage

Scope: hodd-repo's backend stack (`backend.rs`, `backend/*`, `backends/local.rs`),
`durable.rs`, `repository.rs` and `repository/*`, `commands/{init,key,config}.rs`,
`crypto/`, `repofile/*`, `id.rs`, `hex.rs`, `error.rs`, `randomness.rs`. I followed values
into `crates/hodd/src/{repo,rest,status,journal,password}.rs` where the far end mattered.

The short version: the storage layer still has rustic's shape. Every layer is a
"backend" that implements the full read/write trait surface and forwards to the one
below. Cross-cutting policy (verification, read ceilings, cache admission, replace vs
no-replace) is spread over those layers and their callers, and passed around as flags
and sentinel values. hodd needs a narrower thing: it publishes new content-addressed
files once, reads a few of them back with verification, and keeps an optional verified
cache. The right shape is a small transport trait plus concrete layers with one owner
for each policy.

---

## 1. Everything is a `WriteBackend`: the decorator stack does not fit

**What it is now.** `ReadBackend` has seven methods (`location`, `list_with_size`, `list`,
`read_partial`, `read_full_at_most`, `read_full_verified_at_most`, `read_full_into`,
`read_partial_checked`) and `WriteBackend` adds four (`create`, `write_bytes`,
`write_new`, `remove`). Every layer implements all of them:

- `LocalBackend`, `RestBackend` (in the binary): the real transports.
- `CachedBackend`: wraps `Arc<dyn WriteBackend>` and overrides some reads.
- `DecryptBackend<C>`: wraps `Arc<dyn WriteBackend>`, implements `ReadBackend` and
  `WriteBackend` by forwarding every method, then adds `DecryptReadBackend` /
  `DecryptWriteBackend` on top.
- `DryRunBackend<BE>`: wraps a `DecryptFullBackend` and forwards all of them again, with
  an `if self.dry_run` in every write.
- `impl ReadBackend/WriteBackend for Arc<dyn WriteBackend>`: a third full forwarding
  impl, which exists only so generics accept the trait object.
- Test doubles: `ScriptedBackend`, `PackStore` (packer), `FailingPacks` (archiver),
  `Sink` (bench), `Store` (verify). Each implements the whole surface.

`Repository` holds `be` (the cached backend after `open_raw` swaps it in) and
`status.dbe`, which holds the same `be` again. So callers can reach storage two ways:
through the decrypt layer or past it.

**What it costs.**
- The verification contract depends on which layer you call. `read_full_at_most` is
  unverified on Local/REST, verified-on-hit-and-fill on the cache (`read_full_cached(...,
  false)` still checks the cache copy and the store copy before publishing), and
  forwarded on Decrypt. `read_full_verified_at_most` is a default method on the trait
  and is overridden by the cache. A caller has to know the stack to know what it got.
- `read_partial_checked` takes a closure that "may run more than once" and "must not
  depend on where the data came from". The cache needs that rule. It is a contract every
  transport has to carry even though only the cache uses it.
- Adding a read flavour means editing every forwarding impl and every test double. The
  README records several rounds of this (`read_full_into`, `read_partial_checked`,
  `BackendFile`).
- `DecryptBackend` "is a" backend, so encryption sits in the same trait hierarchy as
  transport. Nothing stops code from calling `dbe.write_bytes` with plaintext.

**Right shape.**
- A narrow `Store` trait that only moves bytes, implemented by Local, REST and the test
  doubles: `list(kind) -> Vec<(Id, u32)>`, `read(kind, id, range-or-whole, limit)`,
  `read_into(kind, id, sink)`, `put_new(kind, id, bytes)`, plus `create` and the config
  singleton (see section 2). No verification, no cache hints.
- One concrete `Vault` (or `RepoFiles`) struct that owns the id check, read ceilings and
  the optional cache, and exposes "read file verified" and "read blob range checked".
  It is a struct, not a trait impl.
- A concrete crypto/codec struct (key plus compression level plus extra-verify) used by
  typed file I/O: `save_index`, `save_snapshot`, `read_snapshot`, `stream_indexes`,
  `read_blob`.
- Dry run becomes a `Store` that discards `put_new`, chosen at construction. It is not a
  bool checked in every method of a layer that today wraps every backup, dry or not.

**Reach.** Large: backend.rs, decrypt.rs, cache.rs, dry_run.rs, local.rs, rest.rs in the
binary, every test double, and the call sites in index/, blob/packer.rs,
archiver, commands/backup.rs. The payoff is that each policy below gets exactly one owner.

## 2. The config is forced into the id-addressed file model

**What it is now.** `FileType::Config` sits next to `Index`, `Key`, `Snapshot` and `Pack`.
Every API takes an `Id` for it, and the id means nothing:

- `LocalBackend::list_with_size_inner` and `RestBackend::list_with_size` return
  `Id::default()` as the config's "id". REST also reports size 0.
- `Repository::config_id` turns that sentinel into a `ConfigId`. It errors on "more than
  one config", which no backend can produce.
- `init` writes the config as `write_new(FileType::Config, &hash(&config_data), ...)`. The
  hash is computed and then ignored by both backends' path functions.
- Special cases follow the sentinel around: `verify_file_id` and `verify_file_id_list`
  exempt `Config`; `stored_file_limit` gives it its own ceiling; `stream_all` substitutes
  `MAX_STORED_CONFIG` because "the REST config listing reports existence without a
  size"; `RepoLayout::{type_dir, filename}` special-case `Local && Config`; `LocalBackend`
  creates no type dir for it; `RestBackend::url` and `write_new` both special-case it
  (`Ok(()) if tpe == FileType::Config`).
- `ConfigFile` implements `RepoFile` with a `ConfigId` through `impl_repofile!`, but the
  config is never read or written through the generic `RepoFile` path. `open` decrypts it
  by hand and `init` encrypts it by hand.
- `LocalBackend::write_bytes` passes `replace = tpe == FileType::Config`. That is the only
  replacing write in the repository. Its only purpose was config rewrite, which the README
  says was removed. So replacement is a live code path with no caller.

**What it costs.** Every new file operation has to remember the config exemption. A
missed exemption is either a false C004 or a check that silently skips. The sentinel id
also leaks into the binary (`repo.rs` probes with `list(FileType::Config)`).

**Right shape.** Make the config a singleton in the `Store` API:
`config_exists() -> bool`, `read_config(limit)` and `put_config_new(bytes)`. Then `FileKind`
covers only the four id-addressed kinds. `ConfigId`, the config's `RepoFile` impl,
`config_id()`, the `verify_file_id` exemption and the replacing local write all go away.
`durable`'s by-handle `publish_file(replace=true)` stays only if something else needs it.

**Reach.** Medium: backend.rs, layout.rs, local.rs, rest.rs, repository.rs, init.rs,
decrypt.rs, configfile.rs, repo.rs in the binary.

## 3. The write contract differs between backends and is not stated in one place

**What it is now.** There are two write calls:
- `write_new` is documented as "create only if free; accept a taken name only with
  identical bytes". Local does a no-replace rename plus a byte compare. REST POSTs and
  then reads back.
- `write_bytes` has no documented contract. Local implements it as `write_new` (no-replace
  plus compare) for everything except config. REST implements it as a plain POST: no
  readback, and rest-server's refusal of an existing name surfaces as an error. (I did not
  run this. Going by `append_only_403_on_write_is_not_retried`, a 403 is a hard
  failure.)

So a pack write retried after a lost reply succeeds on Local and fails on REST. The
"identical bytes are fine" rule is the important one for a client that retries, and it
lives in only one of the two backends' `write_bytes`.

`remove` is part of `WriteBackend`, and the cache and dry-run layers implement it, but no
backup-path code calls it. hodd does not prune. It is a rustic remnant that every store
has to implement.

**Right shape.** Have one publish operation, `put_new(kind, id, bytes)`, with the
idempotent-identical contract written on the trait. Each backend chooses how to honour it
(a REST readback for metadata, and for packs either a readback or a documented reliance
on rest-server refusing overwrites plus an id-verified readback on conflict). Drop `remove`
from the store trait. Cache eviction is the cache's own business (section 5).

**Reach.** Medium: trait, local.rs, rest.rs, the cache, the packer and indexer call
sites.

## 4. `ConfigFile` is validated, not parsed, and the one rule has a hole

**What it is now.** `ConfigFile` is the raw serde struct: every tunable is an `Option`,
and getters (`zstd()`, `chunker()`, `chunk_size()`, `packsize()`, `extra_verify()`) re-derive
the defaults on every call. The README calls `ConfigFile::validate` "the one rule for a
usable config", but:

- `validate` calls `zstd()`, which checks only the version. It does not check that the
  level is in `compression_level_range()`. That range check exists only in
  `ConfigOptions::apply_unchecked`. A stored config with `"compression": 99` (written by
  another tool or by hand) passes `open`. The first compressed write then fails inside
  `zstd_encode_into` (`Level::try_from`) in the middle of the backup. **This is a
  concrete bug.** The doc's claim is the right one, and the code should move the
  range check into `validate`.
- `validate` builds `ChunkerParams::from_config` and throws it away. Archive setup builds
  it again ("validated once at archive setup").
- `DecryptBackend::new` is fallible only because it calls `config.zstd()?` again after
  `validate` has already passed.
- `ConfigOptions` mirrors every field with a `set_` prefix and handles downgrades
  ("Downgrading config version is unsupported"). That is the shape of rustic's `config`
  rewrite command. hodd only uses it once, at init, on a fresh config.
- `has_same_chunker` looks like a remnant of rustic's `copy` command. I found no caller in
  the files I searched.

**Right shape.** Keep `ConfigFile` as the byte-faithful wire struct, including the unknown
and compatibility fields such as `append_only`, `is_hot` and the tolerate percents.
Parse it once into a validated `RepoConfig { version, id, compression: Option<Level>,
chunker: ChunkerParams, pack sizing, extra_verify }`. `open` and `init` produce
`RepoConfig`, and the codec, chunker and packer take its typed fields. `ConfigOptions`
becomes an init builder that produces a `ConfigFile` and must pass the same parse. Then
"the one rule" is enforced by construction, and `validate` cannot drift from
`ConfigOptions`.

**Reach.** Medium: configfile.rs, config.rs, decrypt.rs, the chunker and packer
construction sites, repository.rs.

## 5. Cache policy is split across four places, and one of them is a side effect of listing

**What it is now.**
- Admission: `FileType::may_be_cached` and `BackendFile::admits_cache` live in
  `backend.rs`. `CachedBackend` consults both.
- Classification: `BackendFile` (with `Pack(BlobType)` and `UnclassifiedPack`) is threaded
  through `ReadBackend::read_partial_checked` and `WriteBackend::write_bytes` on every
  backend. Only the cache reads it. Local and REST immediately call `.file_type()`.
- Eviction A: `CachedBackend::list_with_size` calls `cache.remove_not_in_list` as a side
  effect. Listing indexes or snapshots deletes cache files.
- Eviction B: `Repository::to_indexed_ids` lists cached packs before loading the index,
  then removes the ones no index named. It reaches the cache through
  `OpenStatus.cache`, a second handle beside the one inside `CachedBackend`.

**What it costs.** A reader cannot tell from a call site that `list_with_size` mutates
disk. The two eviction mechanisms have different rules: size-mismatch eviction for
metadata, index-reference eviction for packs. `OpenStatus` carries the cache only for
eviction B. The transport traits carry a type (`BackendFile`) that exists only for the
cache.

**Right shape.** The cache is a field of the concrete `Vault` from section 1, and it owns
admission, classification and eviction. Callers that read tree blobs call
`vault.read_tree_blob(...)`, so the "this is a tree pack" knowledge sits at the method
name, not in an enum passed through transports. Eviction is explicit: one
`cache.reconcile(kind, listing)` called where the repository lists, plus the post-index
pack sweep, both in the repository open and index load, which is where they are decided.
Listing becomes pure.

**Reach.** Medium, and it collapses into section 1 if that is done.

## 6. Repository typestate: three traits for two states, plus a wrapper that earns nothing

**What it is now.** `Repository<S>` with `S` in `()`, `OpenStatus` and `IndexedIdsStatus`.
The traits are `Open`, `IndexedTree: Open` and `IndexedIds: IndexedTree`, each with exactly
one or two impls. `IndexedIds` is an empty marker whose doc says "this is the only indexed
state". `Repository<()>` carries `opts` only so `open_raw` can build the cache, and `pb`
for progress. `new_with_progress` returns `RusticResult` but cannot fail.
`RepositoryBackends` is a one-field wrapper around `Arc<dyn WriteBackend>`. Its comment
says it is "retained for hodd-source integration tests". `archive` repeats `where S:
IndexedIds` on top of the impl bound.

**What it costs.** Generic noise everywhere a repository is passed. There is a
`passed_over` field that is empty and then patched after `open_raw`. `config_id` and
`init` are reachable on any `S`, including an open repository.

**Right shape.** Use concrete types: `Repository::open(store, &Credentials, OpenOptions) ->
OpenRepo` and `Repository::init(store, password, InitOptions) -> OpenRepo`, then
`OpenRepo::load_index(self) -> IndexedRepo`, a struct holding an `OpenRepo` and the index.
Drop the `Open`/`IndexedTree`/`IndexedIds` traits, `Repository<()>` and
`RepositoryBackends`. The progress provider becomes an open option.

**Reach.** Medium: repository.rs, status.rs, and the call sites in the binary
(`repo.rs`, `worker.rs`), hodd-source tests and the archiver tests.

## 7. Error codes on a string-template error are used as control flow

**What it is now.** Program decisions match on `ErrorCode` attached to `RusticError`:
- `listed_result` turns `FILE_ID_MISMATCH` and `FILE_UNDECODABLE` into
  `ListedFile::Unreadable` and propagates everything else.
- `read_key_file` turns `FILE_ID_MISMATCH` and `FILE_TOO_LARGE` into "unusable key" strings.
- `repo.rs` in the binary branches on `is_incorrect_password()`.

Whether a failure means "bad bytes" or "could not fetch" is therefore decided by whether
some layer remembered `.attach_error_code(...)`. `undecodable_file` re-wraps decrypt errors
to add C009, and the cache's `with_cached_failure` re-wraps errors and keeps the code only
because it appends rather than replaces. `ErrorKind` has 15 variants
(`ExternalCommand` and `Other` are rustic remnants). The `error.rs` module doc prescribes
local error types for `pub(crate)` functions, and nothing in the crate follows it. That
doc is stale.

**Right shape.** At the storage layer, return a typed outcome, for example
`enum FileReadError { Fetch(RusticError), TooLarge{..}, IdMismatch{..}, Undecodable{..} }`.
Listing and key search then match on variants. Stable C-codes are assigned once, when
converting to the user-facing error. Rewrite or delete the module doc.

**Reach.** Medium: decrypt.rs, cache.rs, keyfile.rs, backend.rs helpers, plus a mapping
function.

## 8. `durable` and `RunId` are in the wrong crate, and the binary reimplements atomic writes

**What it is now.** `hodd_repo::durable` (`replace_file`, `sync_dir`, `ReplaceError`) is
used by the binary for `status.json`, the journal, the password file and the run lock.
For each of those the binary hand-rolls the temp file: `File::create_new`, write, sync,
`replace_file(&tmp, path)`, and remove on error. Meanwhile hodd-repo has `AtomicFile`
(`backend.rs`) doing the same thing better: random name, drop-removes, and a by-handle
Windows publish through `ReOpenFile`, so the file published is the one written. So there
are two Windows publish paths in `durable.rs`: `win::replace_by_path`, which reopens by
name, and `win::publish`, which goes by handle. The binary's files get the weaker one.
`RunId` (UUID v4 run identifiers, a binary-protocol concept) lives in hodd-repo's
`randomness.rs` and is re-exported only for the binary.

The README says `durable` is "the crate's only unsafe code". `layout.rs`
(`CleanupDir::open`, `openat2`) is also `#[allow(unsafe_code)]`. The code is right and the
README sentence is stale.

**Right shape.** Create a small workspace crate (for example `hodd-fs`) that owns
`AtomicFile` (create, write, commit with replace or no-replace, drop-removes), the
directory sync chain, and the Windows write-through publish. Both the local backend and
cache in hodd-repo and the binary's status, journal and password writers would use it.
`RunId` moves to the binary or to that crate. hodd-repo stops being the binary's
filesystem utility library.

**Reach.** Small to medium: durable.rs, backend.rs `AtomicFile`, layout.rs `sync_dir`, and
four binary modules.

## 9. Generic abstractions with a single instance

- `CryptoKey` trait: one implementor (`Key`). `DecryptBackend<C: CryptoKey>`,
  `DecryptWriteBackend::Key`, `DryRunBackend<BE: DecryptFullBackend>` and the blanket
  `DecryptFullBackend` all exist to abstract over that one key type. They could all be
  concrete.
- `RepoFile::ENCRYPTED`: `false` only for `KeyFile`. Key files never go through
  `get_file_at_most`, `save_file` or `MetadataBudget::read`. They have their own
  `read_key_file` and `key_file`. Yet all three generic paths branch on `F::ENCRYPTED`.
  With the config also bespoke (section 2), `RepoFile` really serves only `IndexFile` and
  `SnapshotFile`. Drop `ENCRYPTED` and the `KeyFile`/`ConfigFile` impls.
- `ReadWarningSink`'s `RepositoryWarning::RestRetry` names an event only the binary's REST
  backend emits. That is the library's enum knowing about a binary transport. If the
  store trait is the binary's extension point, the binary can carry its own warning
  channel, or the variant can be generic ("transport retry").
- The public `MasterKey`/`Mac` in `keyfile.rs` (with `MasterKey::new`) shares a name with
  the binary's `protocol::MasterKey`. The repofile one only needs to be a private wire
  struct.

**Reach.** Small each. Most of it falls out of section 1.

## 10. Read ceilings: one policy, five homes

`MAX_STORED_CONFIG` (backend.rs), `MAX_BUFFERED_STREAM_FALLBACK` (backend.rs),
`MAX_STORED_METADATA` and `MAX_DECODED_FILE` and `stored_file_limit()` (decrypt.rs),
`MAX_KEY_FILE_SIZE` (keyfile.rs), and the per-call `limit` the caller passes to
`get_snapshot`. `read_listed` and `MetadataBudget::read` both apply
`limit.min(stored_file_limit(..))`. Writes check the same table in `hash_write_full` and in
`save_file`. A per-kind ceiling belongs on the file-kind type (`FileKind::max_stored()`),
applied once inside the vault's read and write. Callers would pass only the tighter
listing size.

## 11. `commands/` is a CLI-shaped remnant

`commands/init.rs`, `key.rs` and `config.rs` are not commands. `init` takes
`&Repository<S>` for any `S` only to reach `repo.be` and `repo.name`. `key.rs` is one
function (`key_file`) and a one-field `KeyOptions`. Key-file creation and search
(`keyfile.rs::find_key`, `read_key_file`, `key_file`) together with init's resume logic
are one concern: "the key directory and the config singleton". They belong in one
`repository/keys.rs` module beside `open`. `KeyFile::generate` also writes `created: None`
and `username: None`, where restic fills them in. That is harmless, but it is a choice
worth making deliberately.

## Document disagreements

- `crates/hodd-repo/README.md` contradicts itself on init order. The entry starting
  "`init` takes a password only" says "the config is published before the key ... A
  crash between the two writes leaves a config without a key, which init refuses to
  reuse". The later entry "`init` writes the key before the config" agrees with
  `commands/init.rs` and `Repository::init`'s doc (key first, resumable). The earlier
  entry is stale and the code is right. The earlier entry's claim that "a losing
  concurrent init leaves no stray key" also no longer matches the later "Run one
  initializer at a time".
- The same README's "`durable`, the crate's only unsafe code" is false (`layout.rs`
  openat2). The code is right.
- The "Local content-addressed writes ... explicit config updates still support
  replacement" entry describes a capability with no caller (section 2). The code path
  should go, and the sentence with it.
- `error.rs` module doc: see section 7.

## Lateral findings

- **Bug:** an out-of-range `compression` in a stored config passes `open` and fails the
  first write (section 4).
- **Divergence:** a retried `write_bytes` of an already-stored pack succeeds on Local and,
  as far as I can read `rest.rs`, fails on REST (section 3). Not run.
- `CachedBackend::read_full_cached` with `verify_store = false` still verifies the store
  copy before publishing it to the cache, but returns an unverified store read when the
  type is not cacheable. Same method, different guarantees by type. This is one more
  symptom of section 1.
- `RusticTime::parse`, snapshot-option setters and similar parsing helpers in
  `repofile.rs` serve the removed snapshot-selection syntax. They are worth an
  unused-code sweep outside this scope.
